//! Typed pure-Rust SDK client (`ZooClient`) for the full `/v1/zoo/*` Global
//! AI Zoo API (all 10 canonical species: `zen` 1–8, `kai`, `enso`, `sekai`,
//! `jin`, `satori`, `zoo`, `search`, `guard`, `agents`).
//!
//! Supports both anonymous public reads and authenticated Bearer + `X-Org-Id`
//! reads/writes, loopback `.no_proxy()`, SSE catalog watches and native ZAP subscriptions.

use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::Error;
use crate::http::{tls_builder, Http, Method, Request, Transport};
use crate::zoo_types::{
    AuditOut, ChainOut, ClaimLeaseRequest, CommonsArtifact, CommonsOut, CommonsQuery,
    ConfirmAuditRequest, DatasetsOut, DatasetsQuery, FamiliesOut, FamiliesQuery, FamilyDetailOut,
    FederatedOut, GenerationDetailOut, HealthOut, LeaseOut, MemoryBank, MemoryBanksOut,
    MemoryBanksQuery, ModelDetailOut, ModelsOut, ModelsQuery, OverviewOut, PostUpdateOut,
    PostUpdateRequest, RecordAuditRequest, ReleaseIndexOut, ReleaseIndexQuery, ReleaseLeaseRequest,
    RenewLeaseRequest, RunsOut, RunsQuery, ScopeQuery, UpdateGenerationRequest, UpdatesOut,
    UpdatesQuery, ZooSseEvent, ZooSseParser, ZooStreamQuery,
};
use crate::API;

#[path = "zoo_audit.rs"]
mod audit;
#[path = "zoo_lease.rs"]
mod lease;
#[path = "zoo_native.rs"]
mod native;
#[path = "zoo_publication.rs"]
pub mod publication;
#[path = "zoo_research.rs"]
pub mod research;

fn private_note(visibility: Option<&str>) -> Result<(), Error> {
    if visibility.is_some_and(|v| v != "private") {
        return Err(research::invalid(
            "publication requires independent review. Save a private Zoo update instead",
        ));
    }
    Ok(())
}

fn private_generation(req: &UpdateGenerationRequest) -> Result<(), Error> {
    private_note(req.visibility.as_deref())?;
    lease::fence(req)?;
    if req.stage.as_deref().is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "certified" | "published" | "public"
        )
    }) {
        return Err(research::invalid(
            "certification and publication require verified evidence and independent review",
        ));
    }
    if req.sha256_verified.is_some()
        || req.bf16_gates_passed.is_some()
        || req.quant_gates_passed.is_some()
        || req.gate_total.is_some()
        || req.gate_program.is_some()
        || req.receipt_refs.is_some()
        || req.formats.is_some()
    {
        return Err(research::invalid("generation edits cannot assert qualification. Attach evidence through the model gates or artifact audit"));
    }
    Ok(())
}

/// Typed client for all `/v1/zoo/*` endpoints.
pub struct ZooClient<T: Transport = Http> {
    wire: Arc<T>,
    base: String,
    token: Option<String>,
    org: Option<String>,
}

impl ZooClient<Http> {
    /// Create a public (anonymous) client pointing at `https://api.hanzo.ai`.
    pub fn new() -> Self {
        Self::over(Http::default(), API)
    }

    /// Create an authenticated client pointing at `https://api.hanzo.ai`.
    pub fn with_token(token: impl Into<String>) -> Self {
        Self::new().token(token)
    }

    /// Override the API origin. Automatically disables ambient HTTP proxies for
    /// loopback origins (`127.0.0.1`, `localhost`, `[::1]`).
    pub fn base(mut self, url: impl Into<String>) -> Self {
        let base = url.into().trim_end_matches('/').to_string();
        if is_loopback_url(&base) {
            if let Ok(client) = reqwest::Client::builder().no_proxy().build() {
                self.wire = Arc::new(Http::new(client));
            }
        }
        self.base = base;
        self
    }

    /// Open a live event-driven SSE stream (`GET /v1/zoo/stream`) with zero
    /// polling. Returns the underlying streaming [`reqwest::Response`] once the
    /// server answers `200` with the SSE content type.
    pub async fn open_stream(
        &self,
        query: &ZooStreamQuery,
        connect_timeout: Duration,
    ) -> Result<reqwest::Response, Error> {
        if query.cursor != 0 {
            return Err(research::invalid(
                "A durable bus cursor requires a native Zoo subscription",
            ));
        }
        if query.include_private {
            self.require_iam()?;
        }
        let url = self.stream_url(query);
        let mut builder = if is_loopback_url(&self.base) {
            reqwest::Client::builder().no_proxy()
        } else {
            tls_builder()
        };
        builder = builder
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        let client = builder.build().map_err(|e| Error::Wire {
            url: url.clone(),
            cause: e.to_string(),
        })?;
        let mut req = client
            .get(&url)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache");
        if let Some(tok) = self.token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        if let Some(org) = self.effective_org(query.org.as_deref()) {
            req = req.header("X-Org-Id", org);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| interrupted(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        if status != 200 {
            let text = resp.text().await.unwrap_or_default();
            let body = if text.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&text).unwrap_or(Value::String(text))
            };
            return Err(Error::Api { status, body });
        }
        if !resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(Error::Wire {
                url,
                cause: "Zoo did not return an event stream".into(),
            });
        }
        Ok(resp)
    }

    /// Read one authorized Zoo session. Only a callback that returns false
    /// closes successfully. On disconnect obtain a new snapshot, as event
    /// sequence numbers are local to each connection.
    pub async fn watch_events(
        &self,
        query: &ZooStreamQuery,
        connect_timeout: Duration,
        mut on_event: impl FnMut(ZooSseEvent) -> bool,
    ) -> Result<(), Error> {
        use tokio::time::{timeout_at, Instant};

        let deadline = Instant::now() + connect_timeout;
        let mut resp = timeout_at(deadline, self.open_stream(query, connect_timeout))
            .await
            .map_err(|_| interrupted("Zoo stream connection timed out"))??;
        let mut frames = StreamFrames::new(query.include_private);
        loop {
            let idle = if frames.next == 0 {
                deadline
            } else {
                Instant::now() + STREAM_IDLE
            };
            let Some(chunk) = timeout_at(idle, resp.chunk())
                .await
                .map_err(|_| interrupted("Zoo stream stopped responding"))?
                .map_err(|e| interrupted(e.without_url().to_string()))?
            else {
                return Err(frames.end());
            };
            if !frames.feed(&chunk, &mut on_event)? {
                return Ok(());
            }
        }
    }
}

const STREAM_PATH: &str = "/v1/zoo/stream";
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
// The server emits comments every 25 seconds, including quiet sessions.
const STREAM_IDLE: Duration = Duration::from_secs(75);

fn interrupted(cause: impl Into<String>) -> Error {
    Error::Wire {
        url: STREAM_PATH.into(),
        cause: cause.into(),
    }
}

fn invalid_frame(cause: &str) -> Error {
    Error::Decode {
        status: 200,
        source: serde::de::Error::custom(cause),
    }
}

// Each connection is independently authorized. Zoo starts with a complete
// snapshot, then emits empty change notifications numbered from one. A
// notification never carries a result, a gate decision or a fleet update.
struct StreamFrames {
    private: bool,
    next: u64,
    parser: ZooSseParser,
    pending: Vec<u8>,
    size: usize,
}

impl StreamFrames {
    fn new(private: bool) -> Self {
        Self {
            private,
            next: 0,
            parser: ZooSseParser::default(),
            pending: Vec::new(),
            size: 0,
        }
    }

    fn accept(&mut self, event: &ZooSseEvent) -> Result<(), Error> {
        let payload = &event.data;
        if self.next == 0 {
            let visibility = if self.private {
                "private_included"
            } else {
                "public"
            };
            if event.event != "snapshot"
                || event.id.is_some()
                || !payload.as_object().is_some_and(|map| {
                    map.keys().all(|k| {
                        matches!(
                            k.as_str(),
                            "timestamp" | "visibility" | "families" | "summary" | "updates"
                        )
                    })
                })
                || payload.get("visibility").and_then(Value::as_str) != Some(visibility)
                || !["families", "updates"].into_iter().all(|key| {
                    payload
                        .get(key)
                        .and_then(Value::as_array)
                        .is_some_and(|records| records.iter().all(Value::is_object))
                })
                || !payload.get("summary").is_some_and(Value::is_object)
                || !payload
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                return Err(invalid_frame(
                    "Zoo stream requires a complete snapshot in the requested scope",
                ));
            }
        } else {
            let allowed = event.event == "publication_changed"
                || self.private
                    && matches!(
                        event.event.as_str(),
                        "generation_updated"
                            | "status_update"
                            | "revision_saved"
                            | "update_posted"
                            | "model_updated"
                            | "gate_updated"
                            | "lease_claimed"
                            | "lease_renewed"
                            | "lease_released"
                            | "audit_updated"
                            | "audit_confirmed"
                    );
            if !allowed || !payload.as_object().is_some_and(|data| data.is_empty()) {
                return Err(invalid_frame("unexpected Zoo change notification"));
            }
            if event.id.as_deref().and_then(|s| s.parse::<u64>().ok()) != Some(self.next) {
                return Err(interrupted(
                    "Zoo event sequence changed, a fresh snapshot is required",
                ));
            }
        }
        self.next += 1;
        Ok(())
    }

    fn feed(
        &mut self,
        chunk: &[u8],
        on_event: &mut impl FnMut(ZooSseEvent) -> bool,
    ) -> Result<bool, Error> {
        for bytes in chunk.split_inclusive(|b| *b == b'\n') {
            self.size += bytes.len();
            if self.size > MAX_FRAME_BYTES {
                return Err(invalid_frame("SSE frame exceeds 4 MiB"));
            }
            self.pending.extend_from_slice(bytes);
            if bytes.last() != Some(&b'\n') {
                continue;
            }
            let line = std::str::from_utf8(&self.pending)
                .map_err(|_| invalid_frame("invalid UTF-8 in Zoo stream"))?
                .trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                self.size = 0;
            }
            let event = self.parser.feed_line(line);
            self.pending.clear();
            if let Some(event) = event {
                self.accept(&event)?;
                if !on_event(event) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn end(&self) -> Error {
        interrupted(if self.next == 0 {
            "Zoo stream closed before an authorized snapshot"
        } else if self.size != 0 {
            "Zoo stream closed with an incomplete event"
        } else {
            "Zoo stream ended, a fresh snapshot is required"
        })
    }
}

impl Default for ZooClient<Http> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Transport> ZooClient<T> {
    /// Construct a `ZooClient` over a configured transport.
    pub fn over(wire: T, base: impl Into<String>) -> Self {
        Self {
            wire: Arc::new(wire),
            base: base.into().trim_end_matches('/').to_string(),
            token: None,
            org: None,
        }
    }

    pub(crate) fn from_shared(
        wire: Arc<T>,
        base: String,
        token: Option<String>,
        org: Option<String>,
    ) -> Self {
        Self {
            wire,
            base: base.trim_end_matches('/').to_string(),
            token: token.filter(|t| !t.trim().is_empty()),
            org: org.filter(|o| !o.trim().is_empty()),
        }
    }

    /// Set the bearer token forwarded as `Authorization: Bearer <token>`.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        let s = token.into();
        self.token = (!s.trim().is_empty()).then_some(s);
        self
    }

    /// Set the acting organization forwarded as `X-Org-Id` (and default `org` query fallback).
    pub fn org(mut self, org: impl Into<String>) -> Self {
        let s = org.into();
        self.org = (!s.trim().is_empty()).then_some(s);
        self
    }

    /// Current API base URL (without trailing slash).
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Canonical interactive Zoo dashboard URL (`{base}/v1/zoo/dashboard`).
    pub fn dashboard_url(&self) -> String {
        format!("{}/v1/zoo/dashboard", self.base)
    }

    /// Canonical SSE stream URL (`{base}/v1/zoo/stream[?...]`).
    pub fn stream_url(&self, query: &ZooStreamQuery) -> String {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "species", query.species.as_deref());
        push_opt(&mut pairs, "family", query.family.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.build_url("/v1/zoo/stream", &pairs)
    }

    // ── Read Endpoints ───────────────────────────────────────────────────────

    /// `GET /v1/zoo/health`
    pub async fn health(&self) -> Result<HealthOut, Error> {
        self.get_json("/v1/zoo/health", &[], None).await
    }

    /// `GET /v1/zoo/overview`
    pub async fn overview(&self, scope: &ScopeQuery) -> Result<OverviewOut, Error> {
        let pairs = self.scope_pairs(scope);
        self.get_json("/v1/zoo/overview", &pairs, scope.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/families`
    pub async fn families(&self, query: &FamiliesQuery) -> Result<FamiliesOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "species", query.species.as_deref());
        push_opt(&mut pairs, "family", query.family.as_deref());
        push_opt(&mut pairs, "q", query.q.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/families", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/families/{family}`
    pub async fn family(&self, family: &str, scope: &ScopeQuery) -> Result<FamilyDetailOut, Error> {
        let path = format!("/v1/zoo/families/{}", encode_segment(family));
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/families/{family}/generations/{gen}`
    pub async fn generation(
        &self,
        family: &str,
        gen: &str,
        scope: &ScopeQuery,
    ) -> Result<GenerationDetailOut, Error> {
        self.generation_track(family, gen, None, scope).await
    }

    pub async fn generation_track(
        &self,
        family: &str,
        gen: &str,
        track: Option<&str>,
        scope: &ScopeQuery,
    ) -> Result<GenerationDetailOut, Error> {
        let path = format!(
            "/v1/zoo/families/{}/generations/{}",
            research::segment(family)?,
            research::segment(gen)?
        );
        let mut pairs = self.scope_pairs(scope);
        if let Some(track) = track {
            if !scope.include_private || track.trim().is_empty() {
                return Err(research::invalid(
                    "a named generation track requires an authorized private read",
                ));
            }
            pairs.push(("track", track.trim().to_owned()));
        }
        let result: GenerationDetailOut =
            self.get_json(&path, &pairs, scope.org.as_deref()).await?;
        if !scope.include_private
            && (!result.audits.is_empty()
                || result.lease.is_some()
                || !result.leases.is_empty()
                || result.generation.lease.is_some()
                || !result.generation.leases.is_empty())
        {
            return Err(research::invalid(
                "private generation metadata on a public read",
            ));
        }
        if scope.include_private && result.visibility != "private_included" {
            return Err(research::invalid("private generation unavailable"));
        }
        Ok(result)
    }

    /// `GET /v1/zoo/updates`
    pub async fn updates(&self, query: &UpdatesQuery) -> Result<UpdatesOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "species", query.species.as_deref());
        push_opt(&mut pairs, "family", query.family.as_deref());
        push_opt(&mut pairs, "generation", query.generation.as_deref());
        push_opt(&mut pairs, "kind", query.kind.as_deref());
        if let Some(limit) = query.limit {
            pairs.push(("limit", limit.to_string()));
        }
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/updates", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/models`
    pub async fn models(&self, query: &ModelsQuery) -> Result<ModelsOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "family", query.family.as_deref());
        push_opt(&mut pairs, "status", query.status.as_deref());
        push_opt(&mut pairs, "q", query.q.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/models", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/models/{id}`
    pub async fn model(&self, id: &str, scope: &ScopeQuery) -> Result<ModelDetailOut, Error> {
        let path = format!("/v1/zoo/models/{}", encode_segment(id));
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/runs`
    pub async fn runs(&self, query: &RunsQuery) -> Result<RunsOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "domain", query.domain.as_deref());
        push_opt(
            &mut pairs,
            "model",
            query.model.as_deref().or(query.system.as_deref()),
        );
        push_opt(&mut pairs, "study", query.study.as_deref());
        push_opt(&mut pairs, "benchmark", query.benchmark.as_deref());
        push_opt(&mut pairs, "scientist", query.scientist.as_deref());
        push_opt(&mut pairs, "outcome", query.outcome.as_deref());
        push_opt(&mut pairs, "q", query.q.as_deref());
        if let Some(limit) = query.limit {
            pairs.push(("limit", limit.to_string()));
        }
        push_opt(&mut pairs, "cursor", query.cursor.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/runs", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/datasets`
    pub async fn datasets(&self, query: &DatasetsQuery) -> Result<DatasetsOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "domain", query.domain.as_deref());
        push_opt(&mut pairs, "q", query.q.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/datasets", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/commons`
    pub async fn commons(&self, query: &CommonsQuery) -> Result<CommonsOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "kind", query.kind.as_deref());
        push_opt(
            &mut pairs,
            "compatible_model",
            query.compatible_model.as_deref(),
        );
        push_opt(&mut pairs, "q", query.q.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/commons", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/commons/{id}`
    pub async fn commons_by_id(
        &self,
        id: &str,
        scope: &ScopeQuery,
    ) -> Result<CommonsArtifact, Error> {
        let path = format!("/v1/zoo/commons/{}", encode_segment(id));
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/memory-banks`
    pub async fn memory_banks(&self, query: &MemoryBanksQuery) -> Result<MemoryBanksOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "kind", query.kind.as_deref());
        push_opt(
            &mut pairs,
            "compatible_model",
            query.compatible_model.as_deref(),
        );
        push_opt(&mut pairs, "q", query.q.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json("/v1/zoo/memory-banks", &pairs, query.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/memory-banks/{id}`
    pub async fn memory_bank(&self, id: &str, scope: &ScopeQuery) -> Result<MemoryBank, Error> {
        let path = format!("/v1/zoo/memory-banks/{}", encode_segment(id));
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/federated`
    pub async fn federated(&self, scope: &ScopeQuery) -> Result<FederatedOut, Error> {
        let pairs = self.scope_pairs(scope);
        self.get_json("/v1/zoo/federated", &pairs, scope.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/chain`
    pub async fn chain(&self) -> Result<ChainOut, Error> {
        self.get_json("/v1/zoo/chain", &[], None).await
    }

    /// `GET /v1/zoo/release-index`
    pub async fn release_index(&self, query: &ReleaseIndexQuery) -> Result<ReleaseIndexOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "species", query.species.as_deref());
        push_opt(&mut pairs, "family", query.family.as_deref());
        if let Some(confirmed) = query.confirmed {
            pairs.push(("confirmed", confirmed.to_string()));
        }
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        let mut index: ReleaseIndexOut = self
            .get_json("/v1/zoo/release-index", &pairs, query.org.as_deref())
            .await?;
        let expected = if query.include_private {
            "private_included"
        } else {
            "public"
        };
        if index.visibility != expected
            || index.total != index.data.len()
            || (!query.include_private
                && index
                    .data
                    .iter()
                    .any(|r| r.visibility == "private" || !r.evidence_digest.is_empty()))
        {
            return Err(research::invalid("invalid release index scope or count"));
        }
        index.summary.unconfirmed = index.total.saturating_sub(index.summary.confirmed);
        index.summary.hf_matched = index
            .data
            .iter()
            .filter(|a| a.hf_match == Some(true))
            .count();
        Ok(index)
    }

    // ── Write / Management Endpoints (Bearer Auth) ───────────────────────────

    /// `PUT /v1/zoo/families/{family}/generations/{gen}`
    pub async fn update_generation(
        &self,
        family: &str,
        gen: &str,
        req: &UpdateGenerationRequest,
    ) -> Result<GenerationDetailOut, Error> {
        private_generation(req)?;
        let path = format!(
            "/v1/zoo/families/{}/generations/{}",
            encode_segment(family),
            encode_segment(gen)
        );
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::PUT, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/updates`
    pub async fn post_update(
        &self,
        family: &str,
        gen: &str,
        req: &PostUpdateRequest,
    ) -> Result<PostUpdateOut, Error> {
        private_note(req.visibility.as_deref())?;
        let path = format!(
            "/v1/zoo/families/{}/generations/{}/updates",
            encode_segment(family),
            encode_segment(gen)
        );
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/claim`
    pub async fn claim_lease(
        &self,
        family: &str,
        gen: &str,
        req: &ClaimLeaseRequest,
    ) -> Result<LeaseOut, Error> {
        let path = format!(
            "/v1/zoo/families/{}/generations/{}/claim",
            research::segment(family)?,
            research::segment(gen)?
        );
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.lease_change(&path, family, gen, body, "claim", payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/renew`
    pub async fn renew_lease(
        &self,
        family: &str,
        gen: &str,
        req: &RenewLeaseRequest,
    ) -> Result<LeaseOut, Error> {
        let path = format!(
            "/v1/zoo/families/{}/generations/{}/renew",
            research::segment(family)?,
            research::segment(gen)?
        );
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.lease_change(&path, family, gen, body, "renew", payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/release`
    pub async fn release_lease(
        &self,
        family: &str,
        gen: &str,
        req: &ReleaseLeaseRequest,
    ) -> Result<LeaseOut, Error> {
        let path = format!(
            "/v1/zoo/families/{}/generations/{}/release",
            research::segment(family)?,
            research::segment(gen)?
        );
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.lease_change(&path, family, gen, body, "release", payload.org.as_deref())
            .await
    }

    async fn lease_change(
        &self,
        path: &str,
        family: &str,
        gen: &str,
        body: Value,
        action: &str,
        org: Option<&str>,
    ) -> Result<LeaseOut, Error> {
        lease::request(&body, action)?;
        let result: Value = self
            .send_json(Method::POST, path, &[], Some(body.clone()), org)
            .await?;
        if result
            .get("lease")
            .is_some_and(|l| !l.is_null() && !l["active"].is_boolean())
            || result.get("ok").is_some_and(|flag| flag != true)
        {
            return Err(research::invalid(
                "incomplete lease result. Read the private generation before retrying",
            ));
        }
        let out =
            serde_json::from_value(result).map_err(|source| Error::Decode { status: 0, source })?;
        lease::reconcile(out, family, gen, &body, action)
    }

    // ── Internal Wire Helpers ────────────────────────────────────────────────

    fn effective_org<'a>(&'a self, override_org: Option<&'a str>) -> Option<&'a str> {
        override_org
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.org.as_deref().map(str::trim).filter(|s| !s.is_empty()))
    }

    fn scope_pairs<'a>(&'a self, scope: &'a ScopeQuery) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "org", self.effective_org(scope.org.as_deref()));
        if scope.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        pairs
    }

    fn build_url(&self, path: &str, query: &[(&str, String)]) -> String {
        let mut url = format!("{}{}", self.base, path);
        if !query.is_empty() {
            url.push('?');
            for (idx, (k, v)) in query.iter().enumerate() {
                if idx > 0 {
                    url.push('&');
                }
                url.push_str(&encode_query(k));
                url.push('=');
                url.push_str(&encode_query(v));
            }
        }
        url
    }

    async fn get_json<R: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        org_override: Option<&str>,
    ) -> Result<R, Error> {
        self.send_json(Method::GET, path, query, None, org_override)
            .await
    }

    async fn send_json<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
        org_override: Option<&str>,
    ) -> Result<R, Error> {
        // The scientist-only fleet read is IAM private even without managed
        // queue access. Never add include_private to this narrower request.
        let include_private = query.iter().any(|(key, value)| {
            value == "true"
                && (*key == "include_private"
                    || (path == "/v1/zoo/fleet" && *key == "include_scientists"))
        });
        if method != Method::GET || include_private {
            self.require_iam()?;
        }
        let url = self.build_url(path, query);
        let body_is_read = method == Method::GET;
        let mut req = Request::new(method, url);
        if let Some(tok) = self.token.as_deref().filter(|s| !s.is_empty()) {
            req = req.token(tok);
        }
        if let Some(org) = self.effective_org(org_override) {
            req = req.org(org);
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        let reply = self.wire.send(req).await?;
        let status = reply.status;
        let value = reply.ok()?;
        if !value.is_object() || value.get("operations").is_some() && value.get("stage").is_some() {
            return Err(Error::Wire {
                url: "/v1/zoo".into(),
                cause: "Invalid Zoo response".into(),
            });
        }
        if let Some(visibility) = value.get("visibility").and_then(Value::as_str) {
            if body_is_read && !include_private && visibility != "public" {
                return Err(Error::Wire {
                    url: "/v1/zoo".into(),
                    cause: "Unexpected Zoo visibility".into(),
                });
            }
        }
        serde_json::from_value(value).map_err(|source| Error::Decode { status, source })
    }
}

impl<T: Transport> Clone for ZooClient<T> {
    fn clone(&self) -> Self {
        Self {
            wire: self.wire.clone(),
            base: self.base.clone(),
            token: self.token.clone(),
            org: self.org.clone(),
        }
    }
}

/// Returns true for local loopback HTTP origins (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_url(base: &str) -> bool {
    reqwest::Url::parse(base.trim()).is_ok_and(|url| {
        url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    })
}

fn push_opt(pairs: &mut Vec<(&'static str, String)>, key: &'static str, val: Option<&str>) {
    if let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) {
        pairs.push((key, v.to_string()));
    }
}

fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn encode_query(s: &str) -> String {
    encode_segment(s)
}

#[cfg(test)]
#[path = "zoo_tests.rs"]
mod tests;
