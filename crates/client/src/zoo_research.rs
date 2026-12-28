//! Research operations exposed by Hanzo Zoo. All scores and gate decisions
//! come from the service. The client never computes a new cross-cohort ranking.

use super::{encode_segment, push_opt, Error, Method, ScopeQuery, Transport, ZooClient};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

type Attributes = Map<String, Value>;
type Pairs = Vec<(&'static str, String)>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GateSpec {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub receipt_key: String,
    pub required: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Status {
    pub visibility: String,
    pub gate_specs: Vec<GateSpec>,
    pub kpis: Attributes,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Gates {
    pub visibility: String,
    pub sources: Attributes,
    pub gate_specs: Vec<GateSpec>,
    pub model: Release,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Release {
    pub id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates_summary: Option<GateSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formats: Option<Vec<Format>>,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GateSummary {
    pub paired_certified: bool,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Format {
    pub format: String,
    pub role: String,
    pub gates_passed: usize,
    pub gates_total: usize,
    pub certified: bool,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Generations {
    pub visibility: String,
    pub core: Vec<Attributes>,
    pub specialists: Vec<Attributes>,
    pub total: usize,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EvidencePage<T = Attributes> {
    pub visibility: String,
    pub sources: Attributes,
    pub data: Vec<T>,
    pub total: usize,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Benchmark {
    pub model: String,
    pub benchmark: String,
    pub value: f64,
    pub metric: String,
    pub track: String,
    pub cohort: String,
    #[serde(flatten)]
    pub details: Attributes,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Revisions {
    pub page: usize,
    pub pages: usize,
    pub total: usize,
    pub data: Vec<Revision>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Revision {
    pub digest: String,
    pub recorded: String,
    pub card: ModelCard,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Design,
    Training,
    Evaluation,
    Review,
    Archived,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCard {
    pub model: String,
    pub family: String,
    pub phase: Phase,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default)]
    pub visibility: String,
}

/// Fields are optional so absent values leave existing project state intact.
/// An explicit empty list or string clears blockers, job association or notes.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StatusUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blockers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatePatch {
    pub gate: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A reported pass has no release effect without verified Science evidence.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GateUpdate {
    pub format: String,
    pub gates: Vec<GatePatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenizer_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_checkpoint_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_binary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hf_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum Collection {
    Hypotheses,
    Experiments,
    Evaluations,
    Papers,
    Claims,
    Replications,
    Releases,
    Receipts,
    Optimizations,
    Network,
    Contributions,
    Challenges,
    Verifications,
    Rewards,
}

impl Collection {
    fn path(self) -> &'static str {
        match self {
            Self::Hypotheses => "/v1/zoo/hypotheses",
            Self::Experiments => "/v1/zoo/experiments",
            Self::Evaluations => "/v1/zoo/evaluations",
            Self::Papers => "/v1/zoo/papers",
            Self::Claims => "/v1/zoo/claims",
            Self::Replications => "/v1/zoo/replications",
            Self::Releases => "/v1/zoo/releases",
            Self::Receipts => "/v1/zoo/receipts",
            Self::Optimizations => "/v1/zoo/optimizations",
            Self::Network => "/v1/zoo/network",
            Self::Contributions => "/v1/zoo/contributions",
            Self::Challenges => "/v1/zoo/challenges",
            Self::Verifications => "/v1/zoo/verifications",
            Self::Rewards => "/v1/zoo/rewards",
        }
    }
}

/// Current Research declarations. A reported controller is independent of a worker claim.
#[derive(Clone, Debug, Deserialize)]
pub struct ScientistDeclaration {
    pub project: String,
    pub source: String,
    pub agent_id: String,
    pub host: String,
    pub model: Option<String>,
    pub model_revision: Option<String>,
    pub harness: Option<String>,
    pub autonomous: Option<bool>,
    pub status: String,
    pub last_seen: String,
    pub expires_at: String,
}

/// No managed jobs, machine inventory or user metadata are projected here.
#[derive(Clone, Debug, Deserialize)]
pub struct ScientistRoster {
    pub visibility: String,
    pub org: String,
    pub project: String,
    pub generated_at: String,
    pub scientist_source: Option<String>,
    pub scientist_scope: Option<String>,
    pub scientists: Option<Vec<ScientistDeclaration>>,
}

#[derive(Clone, Debug, Default)]
pub struct FleetQuery {
    pub model: Option<String>,
    pub status: Option<String>,
    pub since: Option<String>,
    pub history: bool,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Filters {
    pub model: Option<String>,
    pub domain: Option<String>,
    pub benchmark: Option<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

impl Filters {
    fn append(&self, pairs: &mut Pairs) {
        push_opt(pairs, "model", self.model.as_deref());
        push_opt(pairs, "domain", self.domain.as_deref());
        push_opt(pairs, "benchmark", self.benchmark.as_deref());
        push_opt(pairs, "cursor", self.cursor.as_deref());
        if let Some(n) = self.limit {
            pairs.push(("limit", n.to_string()));
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum View {
    #[default]
    Results,
    Compare(Vec<String>),
    Leaderboard,
    Pareto(Axis),
}

#[derive(Clone, Copy, Debug)]
pub enum Axis {
    Latency,
    Memory,
    Cost,
    ActiveParameters,
}

#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub view: View,
    pub filters: Filters,
    pub metric: Option<String>,
    pub track: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum Resource {
    Lineage,
    Artifacts,
    Specimen,
    Ancestors,
    Descendants,
    Generation,
}

pub(super) fn invalid(cause: &str) -> Error {
    Error::Wire {
        url: "/v1/zoo".into(),
        cause: cause.into(),
    }
}

pub(super) fn segment(raw: &str) -> Result<String, Error> {
    let id = raw.trim();
    if id.is_empty()
        || id.len() > 256
        || id == "."
        || id.contains("..")
        || id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "/\\?#".contains(c))
    {
        return Err(invalid("expected a single resource identifier"));
    }
    Ok(encode_segment(id))
}

fn body<T: Serialize>(value: &T) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(|source| Error::Decode { status: 0, source })
}

fn check_scope(scope: &ScopeQuery, visibility: &str) -> Result<(), Error> {
    let expected = if scope.include_private {
        "private_included"
    } else {
        "public"
    };
    if visibility != expected {
        return Err(invalid(
            "Zoo response visibility differs from the requested scope",
        ));
    }
    Ok(())
}

impl<T: Transport> ZooClient<T> {
    pub(super) fn require_iam(&self) -> Result<(), Error> {
        if self.token.as_deref().is_none_or(|s| s.trim().is_empty()) {
            return Err(invalid("Hanzo IAM sign-in required"));
        }
        Ok(())
    }

    async fn scoped<R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        scope: &ScopeQuery,
        extra: Pairs,
    ) -> Result<R, Error> {
        if scope.include_private {
            self.require_iam()?;
        }
        let mut pairs = self.scope_pairs(scope);
        pairs.extend(extra);
        self.get_json(path, &pairs, scope.org.as_deref()).await
    }

    pub async fn status(&self, scope: &ScopeQuery) -> Result<Status, Error> {
        let result: Status = self.scoped("/v1/zoo", scope, vec![]).await?;
        check_scope(scope, &result.visibility)?;
        if result.gate_specs.is_empty() {
            return Err(invalid("gate policy unavailable"));
        }
        Ok(result)
    }

    pub async fn generations(&self, scope: &ScopeQuery) -> Result<Generations, Error> {
        let result: Generations = self.scoped("/v1/zoo/generations", scope, vec![]).await?;
        check_scope(scope, &result.visibility)?;
        Ok(result)
    }

    pub async fn portfolio(&self, scope: &ScopeQuery) -> Result<EvidencePage, Error> {
        let result: EvidencePage = self.scoped("/v1/zoo/portfolio", scope, vec![]).await?;
        check_scope(scope, &result.visibility)?;
        Ok(result)
    }

    /// Read the active IAM project's declared controllers without requesting the task queue.
    pub async fn scientists(&self, scope: &ScopeQuery) -> Result<ScientistRoster, Error> {
        self.require_iam()?;
        let org = self.effective_org(scope.org.as_deref());
        let mut pairs = vec![("include_scientists", "true".to_owned())];
        push_opt(&mut pairs, "org", org);
        let mut roster: ScientistRoster = self.get_json("/v1/zoo/fleet", &pairs, org).await?;
        if roster.visibility != "private_included"
            || roster.org.trim().is_empty()
            || org.is_some_and(|o| o != roster.org)
            || roster.project.trim().is_empty()
            || roster
                .scientists
                .iter()
                .flatten()
                .any(|r| r.source != "declared" || r.project != roster.project)
        {
            return Err(invalid("invalid private scientist roster scope"));
        }
        if roster.scientist_source.as_deref() != Some("ready") {
            roster.scientists = None;
        }
        Ok(roster)
    }

    pub async fn fleet(&self, scope: &ScopeQuery) -> Result<Attributes, Error> {
        let page = self.fleet_page(&FleetQuery::default(), scope).await?;
        body(&page)?
            .as_object()
            .cloned()
            .ok_or_else(|| invalid("invalid fleet page"))
    }

    /// The server derives authorized projects from the Hanzo IAM principal.
    pub async fn fleet_page(
        &self,
        query: &FleetQuery,
        scope: &ScopeQuery,
    ) -> Result<EvidencePage, Error> {
        self.require_iam()?;
        if query.limit.is_some_and(|n| !(1..=200).contains(&n)) {
            return Err(invalid("fleet limit must be 1–200"));
        }
        let private = scope.clone().include_private(true);
        let mut pairs = vec![];
        for (key, field) in [
            ("model", &query.model),
            ("status", &query.status),
            ("since", &query.since),
            ("cursor", &query.cursor),
        ] {
            if let Some(value) = field {
                if value.trim().is_empty() {
                    return Err(invalid("empty fleet filter"));
                }
                pairs.push((key, value.trim().to_owned()));
            }
        }
        if let Some(limit) = query.limit {
            pairs.push(("limit", limit.to_string()));
        }
        if query.history {
            pairs.push(("history", "true".to_owned()));
        }
        let result: EvidencePage = self.scoped("/v1/zoo/fleet", &private, pairs).await?;
        check_scope(&private, &result.visibility)?;
        let org = result.details.get("org").and_then(Value::as_str);
        let project = result.details.get("project").and_then(Value::as_str);
        if !org.is_some_and(|o| !o.trim().is_empty())
            || self
                .effective_org(scope.org.as_deref())
                .is_some_and(|o| Some(o) != org)
            || !project.is_some_and(|p| !p.trim().is_empty())
        {
            return Err(invalid("invalid managed fleet scope"));
        }
        if result.data.len() > result.total
            || result.data.len() > query.limit.unwrap_or(200) as usize
            || !result.data.iter().all(|row| {
                matches!(
                    row.get("kind").and_then(Value::as_str),
                    Some("worker" | "job")
                )
            })
        {
            return Err(invalid("invalid fleet page"));
        }
        Ok(result)
    }

    pub async fn evidence(
        &self,
        kind: Collection,
        filters: &Filters,
        scope: &ScopeQuery,
    ) -> Result<EvidencePage, Error> {
        let mut pairs = vec![];
        filters.append(&mut pairs);
        let result: EvidencePage = self.scoped(kind.path(), scope, pairs).await?;
        check_scope(scope, &result.visibility)?;
        Ok(result)
    }

    pub async fn benchmarks(
        &self,
        query: &Selection,
        scope: &ScopeQuery,
    ) -> Result<EvidencePage<Benchmark>, Error> {
        let mut pairs = vec![];
        query.filters.append(&mut pairs);
        push_opt(&mut pairs, "track", query.track.as_deref());
        push_opt(&mut pairs, "metric", query.metric.as_deref());
        match &query.view {
            View::Results => (),
            View::Compare(ids) => {
                if ids.len() < 2 || query.filters.model.is_some() {
                    return Err(invalid("compare requires at least two model IDs"));
                }
                let mut values = vec![];
                for raw in ids {
                    let id = raw.trim();
                    segment(id)?;
                    if id.contains(',') || values.contains(&id) {
                        return Err(invalid("use distinct model IDs without commas"));
                    }
                    values.push(id);
                }
                pairs.push(("view", "compare".into()));
                pairs.push(("models", values.join(",")));
            }
            View::Leaderboard => pairs.push(("view", "leaderboard".into())),
            View::Pareto(axis) => {
                let name = match axis {
                    Axis::Latency => "latency",
                    Axis::Memory => "memory",
                    Axis::Cost => "cost",
                    Axis::ActiveParameters => "active_parameters",
                };
                pairs.push(("view", "pareto".into()));
                pairs.push(("axis", name.into()));
            }
        }
        let result: EvidencePage<Benchmark> =
            self.scoped("/v1/zoo/benchmarks", scope, pairs).await?;
        check_scope(scope, &result.visibility)?;
        Ok(result)
    }

    pub async fn resource(
        &self,
        kind: Resource,
        id: &str,
        scope: &ScopeQuery,
    ) -> Result<Attributes, Error> {
        let id = segment(id)?;
        let path = match kind {
            Resource::Lineage => format!("/v1/zoo/models/{id}/lineage"),
            Resource::Artifacts => format!("/v1/zoo/models/{id}/artifacts"),
            Resource::Specimen => format!("/v1/zoo/specimens/{id}"),
            Resource::Ancestors => format!("/v1/zoo/specimens/{id}/ancestors"),
            Resource::Descendants => format!("/v1/zoo/specimens/{id}/descendants"),
            Resource::Generation => format!("/v1/zoo/generations/{id}"),
        };
        let result: Attributes = self.scoped(&path, scope, vec![]).await?;
        check_scope(
            scope,
            result
                .get("visibility")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )?;
        Ok(result)
    }

    pub async fn gates(&self, id: &str, scope: &ScopeQuery) -> Result<Gates, Error> {
        let path = format!("/v1/zoo/models/{}/gates", segment(id)?);
        let result: Gates = self.scoped(&path, scope, vec![]).await?;
        check_scope(scope, &result.visibility)?;
        if result.gate_specs.is_empty() || !result.model.id.eq_ignore_ascii_case(id.trim()) {
            return Err(invalid("missing gate definitions or mismatched model"));
        }
        Ok(result)
    }

    pub async fn revisions(
        &self,
        model: Option<&str>,
        page: u32,
        scope: &ScopeQuery,
    ) -> Result<Revisions, Error> {
        self.require_iam()?;
        if page == 0 {
            return Err(invalid("pages start at 1"));
        }
        let mut pairs = vec![("page", page.to_string())];
        push_opt(&mut pairs, "model", model);
        push_opt(&mut pairs, "org", self.effective_org(scope.org.as_deref()));
        let result: Revisions = self
            .get_json("/v1/zoo/revisions", &pairs, scope.org.as_deref())
            .await?;
        if result
            .data
            .iter()
            .any(|r| r.digest.is_empty() || r.card.visibility != "private")
        {
            return Err(invalid("invalid project history"));
        }
        Ok(result)
    }

    pub async fn add_revision(
        &self,
        card: &ModelCard,
        scope: &ScopeQuery,
    ) -> Result<Revision, Error> {
        self.require_iam()?;
        if !card.visibility.is_empty() && card.visibility != "private"
            || card.base_repository.is_some() != card.base_revision.is_some()
            || (card.parent.is_some() && card.base_repository.is_some())
            || card.checkpoint_sha256.is_some() != card.format.is_some()
            || (matches!(card.phase, Phase::Review)
                && (card.run_id.is_none() || card.checkpoint_sha256.is_none()))
        {
            return Err(invalid("invalid private revision or incomplete evidence"));
        }
        let mut doc = body(card)?;
        doc["visibility"] = Value::String("private".into());
        if let Some(org) = self.effective_org(scope.org.as_deref()) {
            doc["org"] = Value::String(org.into());
        }
        let result: Revision = self
            .send_json(
                Method::POST,
                "/v1/zoo/revisions",
                &[],
                Some(doc),
                scope.org.as_deref(),
            )
            .await?;
        if result.card.visibility != "private"
            || result.digest.is_empty()
            || !result.card.model.eq_ignore_ascii_case(&card.model)
        {
            return Err(invalid("Zoo could not confirm this revision"));
        }
        Ok(result)
    }

    async fn write_model(
        &self,
        id: &str,
        path: &str,
        update: &impl Serialize,
        scope: &ScopeQuery,
    ) -> Result<crate::zoo_types::ModelDetailOut, Error> {
        let result: crate::zoo_types::ModelDetailOut = self
            .send_json(
                Method::POST,
                path,
                &[],
                Some(body(update)?),
                scope.org.as_deref(),
            )
            .await?;
        if result.visibility != "private_included"
            || !result.model.id.eq_ignore_ascii_case(id.trim())
        {
            return Err(invalid("Zoo could not confirm the requested model"));
        }
        Ok(result)
    }

    pub async fn update_model(
        &self,
        id: &str,
        update: &StatusUpdate,
        scope: &ScopeQuery,
    ) -> Result<crate::zoo_types::ModelDetailOut, Error> {
        self.require_iam()?;
        if update.status.as_deref().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "certified" | "published"
            )
        }) {
            return Err(invalid(
                "certification and publication require verified evidence",
            ));
        }
        let path = format!("/v1/zoo/models/{}/status", segment(id)?);
        self.write_model(id, &path, update, scope).await
    }

    pub async fn update_gate(
        &self,
        id: &str,
        update: &GateUpdate,
        scope: &ScopeQuery,
    ) -> Result<crate::zoo_types::ModelDetailOut, Error> {
        self.require_iam()?;
        if update.gates.is_empty() || update.format.trim().is_empty() {
            return Err(invalid("supply the format and its gate evidence"));
        }
        let path = format!("/v1/zoo/models/{}/gates", segment(id)?);
        self.write_model(id, &path, update, scope).await
    }
}
