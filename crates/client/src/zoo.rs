//! Typed pure-Rust SDK client (`ZooClient`) for the full `/v1/zoo/*` Global
//! AI Zoo API (all 10 canonical species: `zen` 1–8, `kai`, `enso`, `sekai`,
//! `jin`, `satori`, `zoo`, `search`, `guard`, `agents`).
//!
//! Supports both anonymous public reads and authenticated Bearer + `X-Org-Id`
//! reads/writes, loopback `.no_proxy()`, and native binary ZAP v2 realtime
//! subscriptions over `POST /v1/zap` (cursor replay) and `GET /v1/ws` (full-duplex).

use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::Error;
use crate::http::{Http, Method, Request, Transport};
use crate::zoo_open_types::readback::ScopedDetail;
use crate::zoo_sse::ZooSseStream;
use crate::zoo_types::{
    AuditOut, ChainOut, ClaimLeaseRequest, CommonsArtifact, CommonsOut, CommonsQuery,
    ConfirmAuditRequest, DatasetsOut, DatasetsQuery, FamiliesOut, FamiliesQuery, FamilyDetailOut,
    FederatedOut, FrontierGenerationDetailOut, GenerationDetailOut, HealthOut, LeaseOut,
    MemoryBank, MemoryBanksOut, MemoryBanksQuery, ModelDetailOut, ModelsOut, ModelsQuery,
    OverviewOut, PostUpdateOut, PostUpdateRequest, RecordAuditRequest, ReleaseIndexOut,
    ReleaseIndexQuery, ReleaseLeaseRequest, RenewLeaseRequest, ResourceQuery, RunsOut, RunsQuery,
    ScopeQuery, UpdateGenerationRequest, UpdatesOut, UpdatesQuery, ZooAncestorsOut,
    ZooDescendantsOut, ZooFleetOut, ZooFleetQuery, ZooGenerationsOut, ZooHomeOut, ZooSpecimenOut,
    ZooSseQuery, ZooStreamQuery, ZooUpdateEntry, ZooUpdatePostRequest, ZooZapEvent,
};
use crate::zoo_zap::{self, ZooZapReplay, ZooZapStream};
use crate::API;

/// Typed client for all `/v1/zoo/*` endpoints.
pub struct ZooClient<T: Transport = Http> {
    transport: Arc<T>,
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
                self.transport = Arc::new(Http::new(client));
            }
        }
        self.base = base;
        self
    }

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

    /// Open a streaming HTTP SSE subscription on `GET /v1/zoo/stream`.
    pub async fn open_sse_stream(
        &self,
        query: &ZooSseQuery,
        connect_timeout: Duration,
    ) -> Result<ZooSseStream, Error> {
        let org = self.effective_org(query.org.as_deref());
        ZooSseStream::connect(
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

impl Default for ZooClient<Http> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Transport> ZooClient<T> {
    /// Construct a `ZooClient` over a custom transport (e.g. a mock stub).
    pub fn over(transport: T, base: impl Into<String>) -> Self {
        Self {
            transport: Arc::new(transport),
            base: base.into().trim_end_matches('/').to_string(),
            token: None,
            org: None,
        }
    }

    pub(crate) fn from_shared(
        transport: Arc<T>,
        base: String,
        token: Option<String>,
        org: Option<String>,
    ) -> Self {
        Self {
            transport,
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

    /// Returns true if a non-empty Bearer token is configured on this client.
    pub fn has_token(&self) -> bool {
        self.token
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    }

    /// Current API base URL (without trailing slash).
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Canonical interactive Zoo dashboard URL (`{base}/v1/zoo/dashboard`).
    pub fn dashboard_url(&self) -> String {
        format!("{}/v1/zoo/dashboard", self.base)
    }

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
        let family = validate_zoo_segment(family)?;
        let path = format!("/v1/zoo/families/{family}");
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
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}");
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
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

    /// `GET /v1/zoo/generations`
    pub async fn generations(&self, scope: &ScopeQuery) -> Result<ZooGenerationsOut, Error> {
        let pairs = self.scope_pairs(scope);
        self.get_json("/v1/zoo/generations", &pairs, scope.org.as_deref())
            .await
    }

    /// `GET /v1/zoo/generations/{gen}`
    pub async fn frontier_generation(
        &self,
        gen: &str,
        scope: &ScopeQuery,
    ) -> Result<FrontierGenerationDetailOut, Error> {
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/generations/{gen}");
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/specimens/{id}`
    pub async fn specimen(&self, id: &str, scope: &ScopeQuery) -> Result<ZooSpecimenOut, Error> {
        let id = validate_zoo_segment(id)?;
        let path = format!("/v1/zoo/specimens/{id}");
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/specimens/{id}/ancestors`
    pub async fn specimen_ancestors(
        &self,
        id: &str,
        scope: &ScopeQuery,
    ) -> Result<ZooAncestorsOut, Error> {
        let id = validate_zoo_segment(id)?;
        let path = format!("/v1/zoo/specimens/{id}/ancestors");
        let pairs = self.scope_pairs(scope);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/specimens/{id}/descendants`
    pub async fn specimen_descendants(
        &self,
        id: &str,
        relation: Option<&str>,
        scope: &ScopeQuery,
    ) -> Result<ZooDescendantsOut, Error> {
        let id = validate_zoo_segment(id)?;
        let path = format!("/v1/zoo/specimens/{id}/descendants");
        let mut pairs = self.scope_pairs(scope);
        push_opt(&mut pairs, "relation", relation);
        self.get_json(&path, &pairs, scope.org.as_deref()).await
    }

    /// `GET /v1/zoo/fleet` (strictly Bearer-authenticated)
    pub async fn fleet(&self, query: &ZooFleetQuery) -> Result<ZooFleetOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "status", query.status.as_deref());
        push_opt(&mut pairs, "target_model", query.target_model.as_deref());
        push_opt(&mut pairs, "machine_id", query.machine_id.as_deref());
        push_opt(&mut pairs, "phase", query.phase.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        self.get_json("/v1/zoo/fleet", &pairs, query.org.as_deref())
            .await
    }

    /// Generic live GET for Open Intelligence `/v1/zoo/*` resource endpoints
    /// (`hypotheses`, `experiments`, `evaluations`, `benchmarks`, `papers`,
    /// `network`, `contributions`, `verifications`, `rewards`, `releases`,
    /// `receipts`, `models/{id}/artifacts`, and their `/{id}` detail routes).
    pub async fn resource_get(&self, path: &str, query: &ResourceQuery) -> Result<Value, Error> {
        let path = validate_zoo_resource_path(path)?;
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "q", query.q.as_deref());
        push_opt(&mut pairs, "status", query.status.as_deref());
        push_opt(&mut pairs, "domain", query.domain.as_deref());
        push_opt(&mut pairs, "model", query.model.as_deref());
        push_opt(&mut pairs, "benchmark", query.benchmark.as_deref());
        push_opt(&mut pairs, "contributor", query.contributor.as_deref());
        push_opt(&mut pairs, "recipient", query.recipient.as_deref());
        push_opt(&mut pairs, "species", query.species.as_deref());
        push_opt(&mut pairs, "family", query.family.as_deref());
        if let Some(confirmed) = query.confirmed {
            pairs.push(("confirmed", confirmed.to_string()));
        }
        if let Some(limit) = query.limit {
            pairs.push(("limit", limit.to_string()));
        }
        push_opt(&mut pairs, "cursor", query.cursor.as_deref());
        push_opt(&mut pairs, "org", self.effective_org(query.org.as_deref()));
        if query.include_private {
            pairs.push(("include_private", "true".to_string()));
        }
        self.get_json(path, &pairs, query.org.as_deref()).await
    }

    /// `GET /v1/zoo/models`
    pub async fn models(&self, query: &ModelsQuery) -> Result<ModelsOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "family", query.family.as_deref());
        push_opt(&mut pairs, "tier", query.tier.as_deref());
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
        let id = validate_zoo_segment(id)?;
        let path = format!("/v1/zoo/models/{id}");
        let pairs = self.scope_pairs(scope);
        if scope.include_private && self.has_token() {
            self.get_json::<ScopedDetail<true>>(&path, &pairs, scope.org.as_deref())
                .await
                .map(|result| result.0)
        } else {
            self.get_json::<ScopedDetail<false>>(&path, &pairs, scope.org.as_deref())
                .await
                .map(|result| result.0)
        }
    }

    /// `GET /v1/zoo/runs`
    pub async fn runs(&self, query: &RunsQuery) -> Result<RunsOut, Error> {
        let mut pairs = Vec::new();
        push_opt(&mut pairs, "domain", query.domain.as_deref());
        push_opt(&mut pairs, "model", query.model.as_deref());
        push_opt(&mut pairs, "system", query.system.as_deref());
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
        let id = validate_zoo_segment(id)?;
        let path = format!("/v1/zoo/commons/{id}");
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
        let id = validate_zoo_segment(id)?;
        let path = format!("/v1/zoo/memory-banks/{id}");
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
        let index: ReleaseIndexOut = self
            .get_json("/v1/zoo/release-index", &pairs, query.org.as_deref())
            .await?;
        index
            .validate_scope(query)
            .map_err(|reason| Error::Decode {
                status: 0,
                source: serde::de::Error::custom(reason),
            })?;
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
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}");
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::PUT, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/updates`
    pub async fn post_zoo_update(
        &self,
        req: &ZooUpdatePostRequest,
    ) -> Result<ZooUpdateEntry, Error> {
        let body =
            serde_json::to_value(req).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, "/v1/zoo/updates", &[], Some(body), None)
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/updates`
    pub async fn post_update(
        &self,
        family: &str,
        gen: &str,
        req: &PostUpdateRequest,
    ) -> Result<PostUpdateOut, Error> {
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}/updates");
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
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}/claim");
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/renew`
    pub async fn renew_lease(
        &self,
        family: &str,
        gen: &str,
        req: &RenewLeaseRequest,
    ) -> Result<LeaseOut, Error> {
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}/renew");
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/release`
    pub async fn release_lease(
        &self,
        family: &str,
        gen: &str,
        req: &ReleaseLeaseRequest,
    ) -> Result<LeaseOut, Error> {
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}/release");
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/audits`
    pub async fn record_audit(
        &self,
        family: &str,
        gen: &str,
        req: &RecordAuditRequest,
    ) -> Result<AuditOut, Error> {
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}/audits");
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await
    }

    /// `POST /v1/zoo/families/{family}/generations/{gen}/confirm`
    pub async fn confirm_audit(
        &self,
        family: &str,
        gen: &str,
        req: &ConfirmAuditRequest,
    ) -> Result<AuditOut, Error> {
        let family = validate_zoo_segment(family)?;
        let gen = validate_zoo_segment(gen)?;
        let path = format!("/v1/zoo/families/{family}/generations/{gen}/confirm");
        let mut payload = req.clone();
        if payload.org.is_none() {
            payload.org = self.org.clone();
        }
        let body =
            serde_json::to_value(&payload).map_err(|source| Error::Decode { status: 0, source })?;
        self.send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await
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
        let url = self.build_url(path, query);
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
        let reply = self.transport.send(req).await?;
        let status = reply.status;
        let value = reply.ok()?;
        serde_json::from_value(value).map_err(|source| Error::Decode { status, source })
    }
}

impl<T: Transport> Clone for ZooClient<T> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            base: self.base.clone(),
            token: self.token.clone(),
            org: self.org.clone(),
        }
    }
}

/// Returns true for local loopback HTTP origins (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_url(base: &str) -> bool {
    let lower = base.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
}

fn push_opt(pairs: &mut Vec<(&'static str, String)>, key: &'static str, val: Option<&str>) {
    if let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) {
        pairs.push((key, v.to_string()));
    }
}

/// Strictly validate and percent-encode a single `/v1/zoo/*` URL path segment.
///
/// Rejects empty strings, dot-segments (`.` and `..`), path/URI delimiters
/// (`/`, `\`, `%`, `?`, `#`), and ASCII control characters fail-closed before
/// any URL is constructed or HTTP request is sent.
pub fn validate_zoo_segment(raw: &str) -> Result<String, Error> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(Error::Transport {
            url: format!("invalid zoo path segment {raw:?}"),
            cause: "path segment must not contain ASCII control characters".to_string(),
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', '%', '?', '#'])
    {
        return Err(Error::Transport {
            url: format!("invalid zoo path segment {raw:?}"),
            cause: "path segment must be non-empty and must not be '.', '..' or contain '/', '\\', '%', '?', or '#'".to_string(),
        });
    }
    Ok(percent_encode_unreserved(trimmed))
}

/// Strictly validate a `/v1/zoo/*` resource path passed to [`ZooClient::resource_get`].
///
/// Requires `path == "/v1/zoo"` or `path.starts_with("/v1/zoo/")` and rejects
/// dot-segments (`..` or `.`), empty segments (`//`), `\`, `?`, `#`,
/// any percent-encoded sequences (`%`), and ASCII control chars.
pub fn validate_zoo_resource_path(path: &str) -> Result<&str, Error> {
    if path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(Error::Transport {
            url: path.to_string(),
            cause: "zoo resource path must not contain ASCII control characters".to_string(),
        });
    }
    if path != "/v1/zoo" && !path.starts_with("/v1/zoo/") {
        return Err(Error::Transport {
            url: path.to_string(),
            cause: "zoo resource path must be '/v1/zoo' or start with '/v1/zoo/'".to_string(),
        });
    }
    if path.contains("..") || path.contains(['\\', '?', '#', '%']) {
        return Err(Error::Transport {
            url: path.to_string(),
            cause: "zoo resource path must not contain '..', '\\', '?', '#', or '%'".to_string(),
        });
    }
    if let Some(rest) = path.strip_prefix("/v1/zoo/") {
        if rest.is_empty()
            || rest
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(Error::Transport {
                url: path.to_string(),
                cause: "zoo resource path contains empty or dot path segments".to_string(),
            });
        }
    }
    Ok(path)
}

fn percent_encode_unreserved(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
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
    percent_encode_unreserved(s.trim())
}

#[cfg(test)]
#[path = "zoo_tests.rs"]
mod tests;
