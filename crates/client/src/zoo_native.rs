//! Typed native Zoo subscriptions and discovery. Catalog invalidations use the separate SSE watch.
use super::{Error, Http, ScopeQuery, Transport, ZooClient, ZooStreamQuery};
use crate::zoo_types::{ZooHomeOut, ZooZapEvent};
use crate::zoo_zap::{self, ZooZapReplay, ZooZapStream};
use std::time::Duration;

impl ZooClient<Http> {
    /// Perform one-shot binary `POST /v1/zap` (`0x0010` Subscribe) cursor replay
    /// catch-up from `query.cursor`, returning the server's `latest_seq` and all
    /// replayed events matching `query`.
    pub async fn subscribe_zap_replay(
        &self,
        query: &ZooStreamQuery,
    ) -> Result<ZooZapReplay, Error> {
        self.subscribe_zap_replay_with_timeout(query, Duration::from_secs(30))
            .await
    }

    /// Perform one-shot binary `POST /v1/zap` (`0x0010` Subscribe) cursor replay
    /// with an explicit request timeout.
    pub async fn subscribe_zap_replay_with_timeout(
        &self,
        query: &ZooStreamQuery,
        timeout: Duration,
    ) -> Result<ZooZapReplay, Error> {
        let org = self.effective_org(query.org.as_deref());
        zoo_zap::subscribe_zap_replay(&self.base, self.token.as_deref(), org, query, timeout).await
    }

    /// Open a full-duplex binary WebSocket ZAP v2 subscription on `GET /v1/ws`
    /// (`0x0010` Subscribe + `0x0013` EventPush + `0x0012` Ack + durable `seq` cursor).
    pub async fn open_zap_stream(
        &self,
        query: &ZooStreamQuery,
        connect_timeout: Duration,
    ) -> Result<ZooZapStream, Error> {
        let org = self.effective_org(query.org.as_deref());
        ZooZapStream::connect(
            &self.base,
            self.token.as_deref(),
            org,
            query.clone(),
            connect_timeout,
        )
        .await
    }

    /// Stream live binary ZAP v2 events over `GET /v1/ws` until EOF or until
    /// `on_event` returns `false`. Zero polling, zero sleep. Returns the highest
    /// observed durable bus sequence cursor.
    pub async fn stream_events(
        &self,
        query: &ZooStreamQuery,
        connect_timeout: Duration,
        mut on_event: impl FnMut(ZooZapEvent) -> bool,
    ) -> Result<u64, Error> {
        let mut stream = self.open_zap_stream(query, connect_timeout).await?;
        while let Some(ev) = stream.next_event().await? {
            if !on_event(ev) {
                let _ = stream.close().await;
                break;
            }
        }
        Ok(stream.last_seq())
    }
}

impl<T: Transport> ZooClient<T> {
    /// Canonical unary/replay binary ZAP URL (`{base}/v1/zap`).
    pub fn zap_url(&self) -> String {
        zoo_zap::zap_url_for(&self.base).unwrap_or_else(|_| format!("{}/v1/zap", self.base))
    }

    /// Canonical full-duplex binary WebSocket ZAP URL (`ws(s)://{host}/v1/ws`).
    pub fn ws_url(&self) -> String {
        zoo_zap::ws_url_for(&self.base).unwrap_or_else(|_| format!("{}/v1/ws", self.base))
    }

    /// Canonical Zoo ZAP pubsub subject (`t-<org>-zoo.public` / `t-<org>-zoo.private`,
    /// falling back to `zoo.public` / `zoo.private` when `org` is empty).
    pub fn zoo_subject(org: Option<&str>, include_private: bool) -> String {
        zoo_zap::zoo_subject(org, include_private)
    }

    // ── Read Endpoints ───────────────────────────────────────────────────────

    /// `GET /v1/zoo`
    pub async fn home(&self, scope: &ScopeQuery) -> Result<ZooHomeOut, Error> {
        let pairs = self.scope_pairs(scope);
        self.get_json("/v1/zoo", &pairs, scope.org.as_deref()).await
    }
}
