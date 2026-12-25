//! Binary Cloud subscriptions using the same HTTP pool and scoped grants as
//! ordinary calls. Each request owns one HTTP stream and one promise.
use crate::{join, Client, Error, Http, Method, Request};
use std::io;

const MAX_FRAME: usize = 8 << 20;
const SUBSCRIBE: u32 = 0x10;
const EVENT: u32 = 0x13;
const PROMISE: u32 = 42;
const SUB_ID: u32 = 1;
const HEADER: &[u8] = b"ZAP\x00\x02\x00\x00\xc8";

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn subscription(topic: &str, cursor: u64) -> io::Result<Vec<u8>> {
    if topic.is_empty() || topic.len() > u16::MAX as usize {
        return Err(invalid("invalid ZAP topic"));
    }
    let payload = 15 + topic.len();
    let size = 44 + payload;
    let mut buf = Vec::with_capacity(size);
    buf.extend_from_slice(HEADER);
    // target and capability are empty. HTTP authenticates via the scoped bearer.
    for word in [
        16,
        size as u32,
        SUBSCRIBE,
        PROMISE,
        0,
        0,
        0,
        8,
        payload as u32,
    ] {
        buf.extend_from_slice(&word.to_le_bytes());
    }
    buf.push(1);
    buf.extend_from_slice(&SUB_ID.to_le_bytes());
    buf.extend_from_slice(&cursor.to_le_bytes());
    buf.extend_from_slice(&(topic.len() as u16).to_le_bytes());
    buf.extend_from_slice(topic.as_bytes());
    Ok(buf)
}

fn take<'a>(buf: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    let (v, rest) = buf
        .split_at_checked(n)
        .ok_or_else(|| invalid("truncated ZAP data"))?;
    *buf = rest;
    Ok(v)
}
fn word(buf: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(take(buf, 4)?.try_into().unwrap()))
}
fn u64_le(buf: &mut &[u8]) -> io::Result<u64> {
    Ok(u64::from_le_bytes(take(buf, 8)?.try_into().unwrap()))
}
fn string<'a>(buf: &mut &'a [u8]) -> io::Result<&'a str> {
    let n = word(buf)? as usize;
    std::str::from_utf8(take(buf, n)?).map_err(|_| invalid("invalid ZAP string"))
}

/// One event. The envelope and payload share storage until the next read.
pub struct Event<'a> {
    pub sequence: u64,
    pub payload: &'a [u8],
}

enum Message<'a> {
    Ready,
    Done,
    Push(Event<'a>),
}
fn decode<'a>(frame: &'a [u8], topic: &str) -> io::Result<Message<'a>> {
    let mut b = frame;
    if take(&mut b, 8)? != HEADER {
        return Err(invalid("expected ZAP v2 router response"));
    }
    let root = word(&mut b)? as usize;
    if word(&mut b)? as usize != frame.len() || root < 16 {
        return Err(invalid("bad ZAP frame size"));
    }
    b = frame
        .get(root..)
        .ok_or_else(|| invalid("bad ZAP response offset"))?;
    let status = word(&mut b)?;
    if word(&mut b)? != PROMISE {
        return Err(invalid("ZAP promise mismatch"));
    }
    if status == 204 {
        return Ok(Message::Done);
    }
    if status == 501 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ZAP subscription unsupported (501)",
        ));
    }
    if status != 200 {
        return Err(io::Error::other(format!(
            "ZAP subscription refused ({status})"
        )));
    }
    // The response has a target slot at root + 8. The relative payload
    // offset and length follow it at root + 12 and root + 16.
    let _target = word(&mut b)?;
    let offset = word(&mut b)? as usize;
    let size = word(&mut b)? as usize;
    if size == 0 {
        return Ok(Message::Ready);
    }
    if offset < 8 {
        return Err(invalid("bad ZAP payload offset"));
    }
    take(&mut b, offset - 8)?;
    if b.len() != size {
        return Err(invalid("bad ZAP payload length"));
    }
    if word(&mut b)? != EVENT || take(&mut b, 1)? != [1] {
        return Err(invalid("unexpected ZAP event"));
    }
    let sequence = u64_le(&mut b)?;
    if word(&mut b)? != SUB_ID {
        return Err(invalid("ZAP subscription mismatch"));
    }
    let n = u16::from_le_bytes(take(&mut b, 2)?.try_into().unwrap()) as usize;
    if take(&mut b, n)? != topic.as_bytes() {
        return Err(invalid("ZAP topic mismatch"));
    }
    if word(&mut b)? as usize != b.len() {
        return Err(invalid("bad ZAP event length"));
    }
    Ok(Message::Push(Event {
        sequence,
        payload: b,
    }))
}

/// A binary response stream. Dropping it closes this subscription only.
pub struct Subscription {
    response: reqwest::Response,
    topic: String,
    pending: Vec<u8>,
    offset: usize,
    cursor: u64,
    done: bool,
}

impl Client<Http> {
    /// Subscribe after the given cursor. Zero asks for the initial feed.
    pub async fn subscribe_zap(&self, topic: &str, cursor: u64) -> Result<Subscription, Error> {
        let url = join(&self.base, "/v1/zap");
        let fail = |cause: String| Error::Wire {
            url: url.clone(),
            cause,
        };
        let bytes = subscription(topic, cursor).map_err(|e| fail(e.to_string()))?;
        let token = match &self.grant {
            Some(grant) => grant.token(&*self.wire, &self.key).await?,
            None => self.key.clone(),
        };
        let request = Request::new(Method::POST, &url).token(&token);
        let response = self
            .wire
            .prepared(&request)
            .header("Content-Type", "application/zap")
            .header("Accept", "application/zap")
            .body(bytes)
            .send()
            .await
            .map_err(|e| fail(e.to_string()))?;
        let status = response.status().as_u16();
        if status != 200 {
            if status == 401 {
                if let Some(grant) = &self.grant {
                    grant.invalidate()
                }
            }
            return Err(Error::Api {
                status,
                body: serde_json::Value::Null,
            });
        }
        if !response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/zap")
            })
        {
            return Err(fail("expected application/zap".into()));
        }
        Ok(Subscription {
            response,
            topic: topic.into(),
            pending: Vec::new(),
            offset: 0,
            cursor,
            done: false,
        })
    }
}

impl Subscription {
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// HTTP chunks may contain several frames or a fraction of one.
    async fn fill(&mut self, required: usize) -> io::Result<()> {
        while self.pending.len() - self.offset < required {
            if self.offset != 0 {
                self.pending.drain(..self.offset);
                self.offset = 0;
            }
            let chunk = self
                .response
                .chunk()
                .await
                .map_err(io::Error::other)?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::UnexpectedEof, "ZAP closed before completion")
                })?;
            self.pending.extend_from_slice(&chunk);
        }
        Ok(())
    }

    pub async fn next_event(&mut self) -> io::Result<Option<Event<'_>>> {
        if self.done {
            return Ok(None);
        }
        let (start, end, sequence) = loop {
            self.fill(4).await?;
            let n = word(&mut &self.pending[self.offset..])? as usize;
            if !(36..=MAX_FRAME).contains(&n) {
                return Err(invalid("bad ZAP frame length"));
            }
            self.fill(n + 4).await?;
            let start = self.offset + 4;
            self.offset = start + n;
            let frame = &self.pending[start..self.offset];
            match decode(frame, &self.topic)? {
                Message::Ready => continue,
                Message::Done => {
                    self.done = true;
                    return Ok(None);
                }
                // A snapshot is sorted by event time, independently of its
                // process-local display IDs. Sequence zero never resumes.
                Message::Push(ev)
                    if self.topic != "leaderboard.feed"
                        && ev.sequence != 0
                        && ev.sequence <= self.cursor =>
                {
                    continue
                }
                Message::Push(ev) => {
                    let i = frame.len() - ev.payload.len();
                    break (start + i, start + i + ev.payload.len(), ev.sequence);
                }
            }
        };
        if self.topic != "leaderboard.feed" && sequence != 0 {
            self.cursor = sequence;
        }
        Ok(Some(Event {
            sequence,
            payload: &self.pending[start..end],
        }))
    }
}

/// The public, masked leaderboard projection. The display ID is independent of the cursor.
#[derive(Debug, serde::Serialize)]
pub struct LeaderboardLine<'a> {
    pub id: u64,
    pub kind: &'a str,
    pub at: &'a str,
    pub handle: &'a str,
    pub detail: &'a str,
}
impl<'a> LeaderboardLine<'a> {
    pub fn parse(mut payload: &'a [u8]) -> io::Result<Self> {
        let line = Self {
            id: u64_le(&mut payload)?,
            kind: string(&mut payload)?,
            at: string(&mut payload)?,
            handle: string(&mut payload)?,
            detail: string(&mut payload)?,
        };
        if !payload.is_empty() {
            return Err(invalid("extra leaderboard bytes"));
        }
        Ok(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn node_router_vectors_and_payload_are_binary() {
        // Generated by zaphttp + hanzod's encode_subscribe_bin at 4931580fa.
        assert_eq!(subscription("leaderboard.feed",0).unwrap(),hex("5a415000020000c8100000004b000000100000002a000000000000000000000000000000080000001f0000000101000000000000000000000010006c6561646572626f6172642e66656564"));
        let ack = hex("5a415000020000c81000000024000000c80000002a000000000000000000000000000000");
        assert!(matches!(
            decode(&ack, "leaderboard.feed"),
            Ok(Message::Ready)
        ));
        let ev=hex("5a415000020000c8100000004f000000c80000002a00000000000000080000002b000000130000000107000000000000000100000010006c6561646572626f6172642e66656564040000000001f0ff");
        let Ok(Message::Push(event)) = decode(&ev, "leaderboard.feed") else {
            panic!("expected event")
        };
        assert_eq!(event.sequence, 7);
        assert_eq!(event.payload, &[0, 1, 240, 255]);
        assert!(decode(&ev, "other").is_err());
        for n in 0..ev.len() {
            assert!(decode(&ev[..n], "leaderboard.feed").is_err())
        }
    }

    #[test]
    fn display_fields_preserve_utf8_and_reject_truncation() {
        let mut data = 17u64.to_le_bytes().to_vec();
        for s in ["reward", "now", "a…b", "10 points"] {
            data.extend_from_slice(&(s.len() as u32).to_le_bytes());
            data.extend_from_slice(s.as_bytes());
        }
        let line = LeaderboardLine::parse(&data).unwrap();
        assert_eq!((line.id, line.handle), (17, "a…b"));
        for n in 0..data.len() {
            assert!(LeaderboardLine::parse(&data[..n]).is_err())
        }
    }
}
