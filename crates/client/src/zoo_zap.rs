//! Typed `/v1/zoo` adapter over the shared binary ZAP v2 stream client
//! ([`crate::zap_stream`]). Zero duplicated wire framing.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Error;
pub use crate::zap_stream::{
    decode_event_push, decode_length_prefixed_envelopes, decode_subscribe_ack, decode_zap_response,
    encode_ack_payload, encode_event_push, encode_length_prefixed_envelopes,
    encode_subscribe_payload, encode_unsubscribe_payload, encode_zap_request, encode_zap_response,
    scoped_topic, ws_url_for, zap_url_for, ZapEvent, ZapEventPush, ZapResponse, ZapStream,
    ZapSubscribeAck, CANONICAL_WS_PATH, CANONICAL_ZAP_PATH, METHOD_ACK, METHOD_AUTH,
    METHOD_EVENT_PUSH, METHOD_PING, METHOD_SUBSCRIBE, METHOD_UNSUBSCRIBE, TOPIC_ZOO_PRIVATE,
    TOPIC_ZOO_PUBLIC, ZAP_CONTENT_TYPE, ZAP_FRAME_ROUTER, ZAP_MAGIC, ZAP_VERSION, ZAP_WIRE_V1,
};
use crate::zoo_types::{ZooStreamQuery, ZooZapEvent};

impl<'a> ZapEventPush<'a> {
    /// Convert raw binary EventPush bytes into a typed [`ZooZapEvent`].
    pub fn to_zoo_event(&self) -> ZooZapEvent {
        let raw_payload = String::from_utf8_lossy(self.payload).into_owned();
        let parsed: Value = serde_json::from_slice(self.payload)
            .unwrap_or_else(|_| Value::String(raw_payload.clone()));
        let event = parsed["event"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("message")
            .to_string();
        let org = parsed["org"].as_str().unwrap_or_default().to_string();
        let family = parsed["family"].as_str().unwrap_or_default().to_string();
        let species = parsed["species"].as_str().unwrap_or_default().to_string();
        let generation = parsed["generation"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let visibility = parsed["visibility"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let timestamp = parsed["timestamp"].as_str().unwrap_or_default().to_string();
        let data = match parsed.get("data") {
            Some(v) => v.clone(),
            None => parsed,
        };
        ZooZapEvent {
            seq: self.seq,
            sub_id: self.sub_id,
            topic: self.topic.to_string(),
            event,
            org,
            family,
            species,
            generation,
            visibility,
            timestamp,
            data,
            raw_payload,
        }
    }
}

/// Result of a one-shot `POST /v1/zap` `0x0010` Subscribe replay call for Zoo.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ZooZapReplay {
    pub sub_id: u32,
    pub latest_seq: u64,
    pub cursor_seq: u64,
    pub topic: String,
    pub events: Vec<ZooZapEvent>,
}

/// Canonical Zoo ZAP pubsub subject for an org & visibility selector.
///
/// - Public (`!include_private`): `t-<org>-zoo.public` (or `zoo.public` when `org` is empty)
/// - Private (`include_private`): `t-<org>-zoo.private` (or `zoo.private` when `org` is empty)
pub fn zoo_subject(org: Option<&str>, include_private: bool) -> String {
    let base_topic = if include_private {
        TOPIC_ZOO_PRIVATE
    } else {
        TOPIC_ZOO_PUBLIC
    };
    scoped_topic(org, base_topic)
}

use crate::zap_stream::decode_zap_http_envelopes;
fn invalid_notice(reason: &str) -> Error {
    Error::Wire {
        url: "/v1/zoo".into(),
        cause: reason.to_owned(),
    }
}

// Mirror zapmux.isCleanOrgToken so malformed physical subjects never
// silently resolve to a different topic.
fn org_token(org: &str) -> bool {
    (1..=64).contains(&org.len())
        && org
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn subscription(
    token: Option<&str>,
    org: Option<&str>,
    query: &ZooStreamQuery,
) -> Result<String, Error> {
    if query.include_private && (token.is_none_or(|t| t.trim().is_empty()) || org.is_none()) {
        return Err(invalid_notice(
            "Private Zoo subscription requires Hanzo IAM and an active organization",
        ));
    }
    if org.is_some_and(|o| !org_token(o)) || query.org.as_deref().is_some_and(|o| Some(o) != org) {
        return Err(invalid_notice(
            "Invalid or mismatched Zoo subscription organization",
        ));
    }
    if query.family.is_some() || query.species.is_some() {
        return Err(invalid_notice(
            "Native Zoo notices cover the entire catalog. Use zoo watch to filter snapshots.",
        ));
    }
    Ok(zoo_subject(org, query.include_private))
}

// Cloud publishes only moderated invalidations on both native topics.
// A subsequent scoped API read supplies the authorized data.
fn publication(
    push: ZapEventPush<'_>,
    subject: &str,
    sub_id: u32,
    cursor: u64,
) -> Result<ZooZapEvent, Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Notice {
        event: String,
        org: String,
        visibility: String,
        timestamp: String,
        data: serde_json::Map<String, Value>,
    }
    let bad = || invalid_notice("Unscoped or malformed Zoo publication notice");
    let notice: Notice = serde_json::from_slice(push.payload).map_err(|_| bad())?;
    let private = subject == TOPIC_ZOO_PRIVATE || subject.ends_with("-zoo.private");
    let logical = if private {
        TOPIC_ZOO_PRIVATE
    } else {
        TOPIC_ZOO_PUBLIC
    };
    let physical = zoo_subject(Some(&notice.org), private);
    if push.sub_id != sub_id
        || push.seq <= cursor
        || !org_token(&notice.org)
        || (subject != logical && subject != physical)
        || (push.topic != logical && push.topic != physical)
        || notice.event != "publication_changed"
        || notice.visibility != "public"
        || !notice.data.is_empty()
        || notice.timestamp.is_empty()
        || notice.timestamp.len() > 40
        || !notice
            .timestamp
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b':' | b'.' | b'T' | b'Z' | b'+'))
    {
        return Err(bad());
    }
    Ok(push.to_zoo_event())
}

fn status_error(status: u32) -> Error {
    Error::Api {
        status: status.min(u16::MAX as u32) as u16,
        body: Value::String("Zoo subscription failed".into()),
    }
}

fn decode_replay(
    raw: &[u8],
    topic: String,
    cursor: u64,
    sub_id: u32,
    promise: u32,
) -> Result<ZooZapReplay, Error> {
    let bad = || invalid_notice("Invalid Zoo replay response");
    let frames = decode_zap_http_envelopes(raw).map_err(|_| bad())?;
    let mut ack = None;
    let mut events = Vec::new();
    let mut last = cursor;
    for frame in frames {
        let body = if frame.starts_with(ZAP_MAGIC) {
            let decoded = decode_zap_response(frame).map_err(|_| bad())?;
            if decoded.promise_id != promise {
                return Err(bad());
            }
            if !(200..300).contains(&decoded.status) {
                return Err(status_error(decoded.status));
            }
            decoded.body
        } else {
            frame
        };
        if ack.is_none() && frame.starts_with(ZAP_MAGIC) {
            let response = decode_subscribe_ack(body).map_err(|_| bad())?;
            if response.sub_id != sub_id || response.latest_seq < cursor {
                return Err(bad());
            }
            ack = Some(response.latest_seq);
        } else {
            let push = decode_event_push(body).map_err(|_| bad())?;
            let event = publication(push, &topic, sub_id, last)?;
            last = event.seq;
            events.push(event);
        }
    }
    let latest_seq = ack.ok_or_else(bad)?.max(last);
    Ok(ZooZapReplay {
        sub_id,
        latest_seq,
        cursor_seq: cursor,
        topic,
        events,
    })
}

fn stream_error(err: Error) -> Error {
    match err {
        Error::Api { status, .. } => status_error(u32::from(status)),
        _ => invalid_notice("Zoo stream unavailable or invalid"),
    }
}

/// One-shot binary `POST /v1/zap` `0x0010` Subscribe replay for Zoo cursor catch-up.
pub async fn subscribe_zap_replay(
    base: &str,
    token: Option<&str>,
    org: Option<&str>,
    query: &ZooStreamQuery,
    timeout: Duration,
) -> Result<ZooZapReplay, Error> {
    let topic = subscription(token, org, query)?;
    let raw = crate::zap_stream::request_replay(base, token, org, &topic, query.cursor, timeout)
        .await
        .map_err(stream_error)?;
    decode_replay(&raw, topic, query.cursor, 1, 1)
}

/// Full-duplex binary WebSocket ZAP v2 Zoo event stream over `GET /v1/ws`.
pub struct ZooZapStream {
    inner: ZapStream,
}

impl ZooZapStream {
    /// Open a binary WebSocket to `/v1/ws`, send `0x0010` Subscribe, and await
    /// the server's Subscribe acknowledgement before returning.
    pub async fn connect(
        base: &str,
        token: Option<&str>,
        org: Option<&str>,
        query: ZooStreamQuery,
        connect_timeout: Duration,
    ) -> Result<Self, Error> {
        let topic = subscription(token, org, &query)?;
        let inner = ZapStream::connect(base, token, org, &topic, query.cursor, connect_timeout)
            .await
            .map_err(stream_error)?;
        Ok(Self { inner })
    }

    pub fn topic(&self) -> &str {
        self.inner.topic()
    }

    pub fn sub_id(&self) -> u32 {
        self.inner.sub_id()
    }

    pub fn latest_seq(&self) -> u64 {
        self.inner.latest_seq()
    }

    /// Highest durable bus sequence number seen on this stream.
    pub fn last_seq(&self) -> u64 {
        self.inner.last_seq()
    }

    /// Receive the next matching `0x0013` EventPush from `/v1/ws`, updating the
    /// durable `seq` cursor and sending a binary `0x0012` Ack frame for each event.
    pub async fn next_event(&mut self) -> Result<Option<ZooZapEvent>, Error> {
        self.inner
            .next_checked(publication)
            .await
            .map_err(stream_error)
    }

    /// Best-effort `0x0011` Unsubscribe and WebSocket close handshake.
    pub async fn close(&mut self) -> Result<(), Error> {
        self.inner.close().await
    }
}

#[cfg(test)]
#[path = "zoo_zap_tests.rs"]
mod tests;
