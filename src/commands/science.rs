//! `hanzo science` — unified Hanzo Science CLI backed by `/v1/science`
//! with graceful fallback to `/v1/research` and `/v1/benchmark`.
//!
//! Enforces epistemic discipline client-side and server-side:
//! - Distinct `study_id` and `benchmark_id` (never conflating both from study)
//! - Explicit `StudyMode` enum (`exploratory`, `confirmatory`, `replication`, `qualification`, `monitoring`)
//! - Pre-registration of expected runs before Factory dispatch
//! - Fail-closed qualification review and public publication gates

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use clap::{Args, Subcommand};
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands::product::{enc, HttpStatusError, Seam};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

pub const STUDY_MODES: &[&str] = &[
    "exploratory",
    "confirmatory",
    "replication",
    "qualification",
    "monitoring",
];

pub const DISPATCH_KINDS: &[&str] = &["build", "test", "train", "bench"];

fn parse_non_empty_idempotency_key(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("idempotency_key must not be empty".to_string());
    }
    Ok(trimmed.to_owned())
}

#[derive(Args, Debug, Clone)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ScienceArgs {
    #[command(subcommand)]
    pub command: Option<ScienceCommand>,

    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ScienceCommand {
    /// List or register Hanzo Science research programs (`GET/POST /v1/science/programs`)
    #[command(visible_alias = "programs")]
    Program {
        #[command(subcommand)]
        action: Option<ProgramAction>,
        /// Maximum items to return when listing
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// List or create research studies with explicit StudyMode (`GET/POST /v1/science/studies`)
    #[command(visible_alias = "studies")]
    Study {
        #[command(subcommand)]
        action: Option<StudyAction>,
        /// Maximum items to return when listing
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// List or pre-register falsifiable hypotheses (`GET/POST /v1/science/hypotheses`)
    #[command(visible_alias = "hypotheses")]
    Hypothesis {
        #[command(subcommand)]
        action: Option<HypothesisAction>,
        /// Maximum items to return when listing
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect or validate the HIP-1400/Science epistemic protocol contract
    Protocol {
        #[command(subcommand)]
        action: Option<ProtocolAction>,
        #[arg(long)]
        json: bool,
    },
    /// List, record, or Factory-dispatch benchmark runs (`GET/POST /v1/science/runs`)
    #[command(visible_aliases = ["runs", "ledger"])]
    Run {
        #[command(subcommand)]
        action: Option<RunAction>,
        /// Maximum items to return when listing
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Dispatch or cancel narrowly authorized managed Science jobs (`POST /v1/research/dispatch`)
    #[command(args_conflicts_with_subcommands = true)]
    Dispatch {
        #[command(subcommand)]
        action: Option<DispatchAction>,
        #[command(flatten)]
        spec: DispatchJobArgs,
    },
    /// Discover linked compute fleet machines (`GET /v1/compute/fleet/workers`)
    Machines {
        #[arg(long)]
        json: bool,
    },
    /// Inspect and manage queued/running workflow jobs (`GET/POST /v1/workflow/namespaces/{ns}/activities`)
    Jobs {
        #[command(subcommand)]
        action: Option<JobsAction>,
        /// Workflow namespace
        #[arg(long, default_value = "gpu-jobs", global = true)]
        namespace: String,
        /// Show only non-terminal (queued/running) jobs
        #[arg(long)]
        active: bool,
        /// Filter by target machine ID (e.g. `dgx`, `van`, or `gpu:dgx`)
        #[arg(long)]
        target: Option<String>,
        /// Maximum jobs to return
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Resolve status of a research run, study, or workflow job by ID
    Status {
        /// Run ID, study ID, or workflow job ID
        id: String,
        /// Workflow namespace to check if not found in research (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Compare baseline vs candidate runs or paired benchmark arms (`GET /v1/science/compare`)
    Compare {
        #[arg(long)]
        study: Option<String>,
        #[arg(long)]
        baseline: Option<String>,
        #[arg(long)]
        candidate: Option<String>,
        #[arg(long)]
        benchmark: Option<String>,
        #[arg(long = "model-a")]
        model_a: Option<String>,
        #[arg(long = "model-b")]
        model_b: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Correlate and rank agent models & harnesses head-to-head (`GET /v1/science/correlate`, fallback `/v1/research/correlate`)
    Correlate {
        #[arg(long = "experiment-group")]
        experiment_group: Option<String>,
        #[arg(long)]
        benchmark: Option<String>,
        #[arg(long)]
        study: Option<String>,
        #[arg(long)]
        metric: Option<String>,
        #[arg(long = "agent-model")]
        agent_model: Option<String>,
        #[arg(long = "agent-harness")]
        agent_harness: Option<String>,
        #[arg(long = "mcp-client")]
        mcp_client: Option<String>,
        #[arg(long = "baseline-model")]
        baseline_model: Option<String>,
        #[arg(long = "baseline-harness")]
        baseline_harness: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Record an independent replication against a ResearchClaim (`POST /v1/research/claims/{id}/replicate`)
    Replicate {
        /// Claim ID (`sha256:...`) to replicate
        #[arg(long = "claim")]
        claim_id: String,
        /// Independent supporting run ID
        #[arg(long = "run")]
        run_id: String,
        /// Measured replication value
        #[arg(long)]
        value: f64,
        /// Whether the independent replication agrees with the claim
        #[arg(long, default_value_t = true)]
        agreed: bool,
        #[arg(long)]
        json: bool,
    },
    /// Fail-closed qualification review reconciling expected benchmarks (`POST /v1/science/review`)
    Review {
        #[arg(long)]
        study: String,
        #[arg(long)]
        candidate: String,
        /// Comma-separated required benchmark IDs (all must be complete and distinct from study_id)
        #[arg(long = "benchmarks", value_delimiter = ',')]
        benchmarks: Vec<String>,
        #[arg(long, default_value = "qualification")]
        mode: String,
        /// Optional action when review passes: `qualify` or `promote`
        #[arg(long)]
        action: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Publish a verified complete run via `/v1/science/publish` (fallback `/v1/research/grants`)
    Publish {
        #[arg(long)]
        study: Option<String>,
        #[arg(long)]
        run: String,
        #[arg(long, default_value = "private")]
        visibility: String,
        #[arg(long)]
        publishable: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum JobsAction {
    /// List queued and recent workflow activities
    #[command(visible_alias = "ls")]
    List {
        /// Show only non-terminal (queued/running) jobs
        #[arg(long)]
        active: bool,
        /// Filter by target machine ID (e.g. `dgx`, `van`, or `gpu:dgx`)
        #[arg(long)]
        target: Option<String>,
        /// Maximum jobs to return
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Describe one workflow activity by ID
    #[command(visible_alias = "describe")]
    Get {
        /// Job / activity ID
        id: String,
        /// Optional workflow run ID (defaults to `id`)
        #[arg(long = "run-id")]
        run_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running workflow activity
    Cancel {
        /// Job / activity ID
        id: String,
        /// Optional workflow run ID (defaults to `id`)
        #[arg(long = "run-id")]
        run_id: Option<String>,
        /// Audit reason recorded on cancel
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProgramAction {
    /// List canonical and org research programs
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Register or update a research program charter
    Create {
        #[arg(long)]
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        lead: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum StudyAction {
    /// List recorded studies
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        program: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Create a study with an explicit StudyMode
    Create {
        #[arg(long)]
        id: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        question: String,
        #[arg(long, default_value = "exploratory")]
        mode: String,
        #[arg(long)]
        program: Option<String>,
        #[arg(long)]
        finding: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum HypothesisAction {
    /// List pre-registered hypotheses
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Pre-register a falsifiable hypothesis
    Create {
        #[arg(long)]
        statement: String,
        #[arg(long = "null")]
        null_hypothesis: String,
        #[arg(long = "gate")]
        gate_ref: String,
        #[arg(long = "dataset", value_delimiter = ',')]
        datasets: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProtocolAction {
    /// Show the HIP-1400/Science conformance manifest
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Validate a (study_id, benchmark_id, mode) tuple locally
    Validate {
        #[arg(long)]
        study: String,
        #[arg(long)]
        benchmark: String,
        #[arg(long, default_value = "confirmatory")]
        mode: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RunAction {
    /// List recorded runs
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        study: Option<String>,
        #[arg(long)]
        benchmark: Option<String>,
        #[arg(long)]
        candidate: Option<String>,
        #[arg(long = "agent-model")]
        agent_model: Option<String>,
        #[arg(long = "agent-harness")]
        agent_harness: Option<String>,
        #[arg(long = "mcp-client")]
        mcp_client: Option<String>,
        #[arg(long = "experiment-group")]
        experiment_group: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Pre-register, record, or Factory-dispatch a benchmark run
    Create(Box<RunCreateArgs>),
}

#[derive(Args, Debug, Clone)]
pub struct RunCreateArgs {
    #[arg(long)]
    pub id: Option<String>,
    #[arg(long)]
    pub study: String,
    #[arg(long)]
    pub benchmark: String,
    #[arg(long)]
    pub candidate: Option<String>,
    #[arg(long, default_value = "confirmatory")]
    pub mode: String,
    #[arg(long, default_value = "all")]
    pub split: String,
    #[arg(long = "questions", default_value_t = 0)]
    pub expected_questions: i64,
    #[arg(long, default_value_t = 0)]
    pub answered: i64,
    #[arg(long = "agent-model")]
    pub agent_model: Option<String>,
    #[arg(long = "agent-harness")]
    pub agent_harness: Option<String>,
    #[arg(long = "mcp-client")]
    pub mcp_client: Option<String>,
    #[arg(long = "experiment-group")]
    pub experiment_group: Option<String>,
    /// Retry a previously dispatched run with a fresh idempotency key
    #[arg(long)]
    pub retry: bool,
    /// Queue execution on Factory (/v1/task) or confined /v1/research/dispatch
    #[arg(long)]
    pub dispatch: bool,
    /// Managed dispatch job kind when dispatching under a confined credential (`build|test|train|bench`)
    #[arg(long, value_parser = ["build", "test", "train", "bench"])]
    pub kind: Option<String>,
    /// Repository for managed Science dispatch
    #[arg(long)]
    pub repo: Option<String>,
    /// Git ref/branch/commit for managed Science dispatch
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    /// Budget cap in micro-USD for managed Science dispatch (must be > 0)
    #[arg(long = "budget-micro-usd", value_parser = clap::value_parser!(u64).range(1..))]
    pub budget_micro_usd: Option<u64>,
    /// Execution timeout in seconds for managed Science dispatch (must be > 0)
    #[arg(long = "timeout-seconds", value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_seconds: Option<u64>,
    /// Client-supplied idempotency key for managed Science dispatch
    #[arg(long = "idempotency-key", value_parser = parse_non_empty_idempotency_key)]
    pub idempotency_key: Option<String>,
    #[arg(long)]
    pub pool: Option<String>,
    #[arg(long)]
    pub command: Option<String>,
    #[arg(long)]
    pub notes: Option<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum DispatchAction {
    /// Submit a managed Science build/test/train/bench job (`POST /v1/research/dispatch`)
    #[command(visible_alias = "create", visible_alias = "run")]
    Submit(DispatchJobArgs),
    /// Cancel a dispatched Science job (`POST /v1/research/dispatch/{id}/cancel`)
    Cancel {
        /// Dispatched job ID to cancel
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Debug, Clone, Default)]
pub struct DispatchJobArgs {
    /// Workload kind (`build`, `test`, `train`, or `bench`)
    #[arg(long, value_parser = ["build", "test", "train", "bench"])]
    pub kind: Option<String>,
    /// Target repository (e.g. `hanzoai/cli`)
    #[arg(long)]
    pub repo: Option<String>,
    /// Git ref, branch, or commit SHA
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    /// Command to execute inside the managed job
    #[arg(long)]
    pub command: Option<String>,
    /// Study ID to associate with this dispatch
    #[arg(long = "study", alias = "study-id")]
    pub study_id: Option<String>,
    /// Experiment ID to associate with this dispatch
    #[arg(long = "experiment", alias = "experiment-id")]
    pub experiment_id: Option<String>,
    /// Maximum budget in micro-USD (must be > 0)
    #[arg(long = "budget-micro-usd", value_parser = clap::value_parser!(u64).range(1..))]
    pub budget_micro_usd: Option<u64>,
    /// Maximum execution timeout in seconds (must be > 0)
    #[arg(long = "timeout-seconds", value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_seconds: Option<u64>,
    /// Client-supplied idempotency key to prevent duplicate job launches
    #[arg(long = "idempotency-key", value_parser = parse_non_empty_idempotency_key)]
    pub idempotency_key: Option<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResearchDispatchRequest {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_micro_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResearchDispatchReceipt {
    pub id: String,
    pub scheduler_id: String,
    pub ledger_receipt_id: String,
    #[serde(default)]
    pub ledger_receipt_sha256: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_micro_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub deduplicated: bool,
}

fn non_empty_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

impl DispatchJobArgs {
    pub fn into_request(self) -> Result<ResearchDispatchRequest> {
        let kind = self
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("--kind is required (one of: {})", DISPATCH_KINDS.join(", "))
            })?
            .to_string();
        let command = self
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--command is required for science dispatch"))?
            .to_string();
        let req = ResearchDispatchRequest {
            kind,
            repo: non_empty_opt(self.repo),
            git_ref: non_empty_opt(self.git_ref),
            command,
            study_id: non_empty_opt(self.study_id),
            experiment_id: non_empty_opt(self.experiment_id),
            budget_micro_usd: self.budget_micro_usd,
            timeout_seconds: self.timeout_seconds,
            idempotency_key: non_empty_opt(self.idempotency_key),
        };
        validate_dispatch_request(&req)?;
        Ok(req)
    }
}

pub fn validate_dispatch_request(req: &ResearchDispatchRequest) -> Result<()> {
    let kind = req.kind.trim();
    if !DISPATCH_KINDS.contains(&kind) {
        bail!(
            "invalid dispatch kind {kind:?}; must be one of: {}",
            DISPATCH_KINDS.join(", ")
        );
    }
    if req.command.trim().is_empty() {
        bail!("dispatch command must not be empty");
    }
    if req.budget_micro_usd == Some(0) {
        bail!("budget_micro_usd must be > 0");
    }
    if req.timeout_seconds == Some(0) {
        bail!("timeout_seconds must be > 0");
    }
    if let Some(key) = &req.idempotency_key {
        if key.trim().is_empty() {
            bail!("idempotency_key must not be empty");
        }
    }
    Ok(())
}

pub fn validate_dispatch_id(id: &str) -> Result<&str> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        bail!("invalid dispatch id {id:?}");
    }
    Ok(trimmed)
}

pub fn parse_dispatch_receipt(val: &Value) -> Result<ResearchDispatchReceipt> {
    let payload = val.get("data").filter(|v| v.is_object()).unwrap_or(val);
    let receipt: ResearchDispatchReceipt = serde_json::from_value(payload.clone())
        .context("invalid /v1/research/dispatch response")?;
    if receipt.id.trim().is_empty() {
        bail!("research dispatch failed closed: response missing dispatch id");
    }
    if receipt.scheduler_id.trim().is_empty() {
        bail!("research dispatch failed closed: response missing scheduler_id (job was not scheduled)");
    }
    if receipt.ledger_receipt_id.trim().is_empty() {
        bail!("research dispatch failed closed: response missing ledger_receipt_id (no Science Ledger receipt recorded)");
    }
    Ok(receipt)
}

/// Dispatch a narrowly authorized managed Science job through `POST /v1/research/dispatch`.
/// Always re-reads `HANZO_API_KEY_FILE` via `Seam::current_token()` (failing closed if
/// missing/empty) and never claims success without both `scheduler_id` and `ledger_receipt_id`.
pub(crate) async fn dispatch_research_job(
    seam: &Seam,
    req: &ResearchDispatchRequest,
) -> Result<ResearchDispatchReceipt> {
    validate_dispatch_request(req)?;
    let body = serde_json::to_value(req).context("serializing research dispatch request")?;
    let val = seam
        .send_json(
            Method::POST,
            "/v1/research/dispatch",
            &[],
            Some(body),
            "dispatch managed science job",
        )
        .await?;
    parse_dispatch_receipt(&val)
}

/// Cancel a dispatched Science job via `POST /v1/research/dispatch/{id}/cancel`.
pub(crate) async fn cancel_research_dispatch(seam: &Seam, id: &str) -> Result<Value> {
    let id = validate_dispatch_id(id)?;
    let path = format!("/v1/research/dispatch/{}/cancel", enc(id));
    seam.send_json(
        Method::POST,
        &path,
        &[],
        None,
        "cancel managed science dispatch",
    )
    .await
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalReviewIssue {
    pub benchmark_id: String,
    pub code: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalReviewVerdict {
    pub study_id: String,
    pub candidate_id: String,
    pub required_mode: String,
    pub passed: bool,
    pub matched_runs: Vec<String>,
    pub issues: Vec<LocalReviewIssue>,
}

/// Validates that `study_id` and `benchmark_id` are non-empty and strictly distinct,
/// and that `mode` is one of the five canonical StudyMode values.
pub fn validate_run_identity(study_id: &str, benchmark_id: &str, mode: &str) -> Result<()> {
    let s = study_id.trim();
    let b = benchmark_id.trim();
    let m = mode.trim();
    if s.is_empty() {
        bail!("study_id is required");
    }
    if b.is_empty() {
        bail!("benchmark_id is required and must not fall back to study_id");
    }
    if s == b {
        bail!(
            "benchmark_id ({b:?}) must be distinct from study_id ({s:?}); do not conflate study and benchmark identities"
        );
    }
    if !STUDY_MODES.contains(&m) {
        bail!(
            "invalid study mode {m:?}; must be one of: {}",
            STUDY_MODES.join(", ")
        );
    }
    Ok(())
}

pub fn mode_satisfies_confirmatory(mode: &str) -> bool {
    matches!(
        mode.trim(),
        "confirmatory" | "replication" | "qualification"
    )
}

pub fn is_science_unavailable_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpStatusError>()
        .is_some_and(|e| matches!(e.status, 404 | 405 | 501))
}

/// Fail-closed local reconciliation used when falling back from `/v1/science/review`
/// to raw `GET /v1/research/runs`.
pub fn reconcile_runs_locally(
    study_id: &str,
    candidate_id: &str,
    required_mode: &str,
    expected_benchmarks: &[String],
    runs: &[Value],
) -> Result<LocalReviewVerdict> {
    if expected_benchmarks.is_empty() {
        bail!("expected_benchmarks must be non-empty (fail-closed reconciliation)");
    }
    if !STUDY_MODES.contains(&required_mode.trim()) {
        bail!("invalid required_mode {required_mode:?}");
    }
    let mut matched = Vec::new();
    let mut issues = Vec::new();
    for raw_b in expected_benchmarks {
        let b = raw_b.trim();
        if b.is_empty() || b == study_id.trim() {
            issues.push(LocalReviewIssue {
                benchmark_id: b.to_string(),
                code: "invalid_benchmark_identity".to_string(),
                detail: format!("benchmark_id {b:?} must be non-empty and distinct from study_id"),
            });
            continue;
        }
        let found = runs.iter().find(|r| {
            r.get("study").and_then(Value::as_str) == Some(study_id)
                && r.get("benchmark").and_then(Value::as_str) == Some(b)
                && r.get("candidate").and_then(Value::as_str) == Some(candidate_id)
        });
        let Some(run) = found else {
            issues.push(LocalReviewIssue {
                benchmark_id: b.to_string(),
                code: "missing_run".to_string(),
                detail: format!(
                    "expected run for benchmark {b:?} and candidate {candidate_id:?} not found"
                ),
            });
            continue;
        };
        let run_id = run
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mode_str = run
            .get("mode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let notes = run
                    .get("notes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                for m in STUDY_MODES {
                    if notes.contains(&format!("mode={m}")) {
                        return (*m).to_string();
                    }
                }
                String::new()
            });
        if mode_satisfies_confirmatory(required_mode) && !mode_satisfies_confirmatory(&mode_str) {
            issues.push(LocalReviewIssue {
                benchmark_id: b.to_string(),
                code: "mode_violation".to_string(),
                detail: format!(
                    "run {run_id:?} has mode {mode_str:?} which cannot satisfy {required_mode:?}"
                ),
            });
            continue;
        }
        let completion = run.get("completion").and_then(Value::as_str).unwrap_or("");
        let questions = run.get("questions").and_then(Value::as_i64).unwrap_or(0);
        let answered = run.get("answered").and_then(Value::as_i64).unwrap_or(0);
        if completion != "complete" || questions <= 0 || answered < questions {
            issues.push(LocalReviewIssue {
                benchmark_id: b.to_string(),
                code: "incomplete_run".to_string(),
                detail: format!(
                    "run {run_id:?} is incomplete (completion={completion:?} answered={answered}/{questions})"
                ),
            });
            continue;
        }
        matched.push(run_id);
    }
    let passed = issues.is_empty() && matched.len() == expected_benchmarks.len();
    Ok(LocalReviewVerdict {
        study_id: study_id.to_string(),
        candidate_id: candidate_id.to_string(),
        required_mode: required_mode.to_string(),
        passed,
        matched_runs: matched,
        issues,
    })
}

fn canonical_programs_json() -> Value {
    json!({
        "data": [
            {"id": "zen", "name": "Zen", "canonical": true},
            {"id": "kai", "name": "Kai", "canonical": true},
            {"id": "enso", "name": "Enso", "canonical": true},
            {"id": "hanzo-engine", "name": "Hanzo Engine", "canonical": true},
            {"id": "hanzo-agents", "name": "Hanzo Agents", "canonical": true},
            {"id": "infrastructure", "name": "Infrastructure", "canonical": true},
            {"id": "product-science", "name": "Product Science", "canonical": true},
            {"id": "research-methods", "name": "Research Methods", "canonical": true}
        ]
    })
}

fn emit(val: &Value, _as_json: bool) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(val).context("serializing science response")?
    );
    Ok(())
}

fn apply_limit(mut val: Value, limit: Option<usize>) -> Value {
    let Some(n) = limit else {
        return val;
    };
    if let Some(arr) = val.as_array_mut() {
        arr.truncate(n);
        return val;
    }
    if let Some(obj) = val.as_object_mut() {
        for key in [
            "data",
            "studies",
            "runs",
            "programs",
            "hypotheses",
            "items",
            "activities",
            "workers",
        ] {
            if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                arr.truncate(n);
                break;
            }
        }
    }
    val
}

fn extract_rows(val: &Value, keys: &[&str]) -> Vec<Value> {
    if let Some(arr) = val.as_array() {
        return arr.iter().filter(|v| v.is_object()).cloned().collect();
    }
    for key in keys {
        if let Some(arr) = val.get(*key).and_then(Value::as_array) {
            return arr.iter().filter(|v| v.is_object()).cloned().collect();
        }
    }
    Vec::new()
}

fn find_row_by_id(rows: &[Value], id: &str) -> Option<Value> {
    rows.iter()
        .find(|r| {
            ["id", "run_id", "study_id", "activityId"]
                .iter()
                .any(|k| r.get(*k).and_then(Value::as_str) == Some(id))
        })
        .cloned()
}

fn validate_workflow_name<'a>(raw: &'a str, kind: &str) -> Result<&'a str> {
    let s = raw.trim();
    if s.is_empty()
        || s.starts_with('.')
        || s.starts_with(':')
        || s.contains('/')
        || s.contains("..")
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        bail!("invalid workflow {kind} {raw:?}");
    }
    Ok(s)
}

fn parse_mem_bytes(val: &Value) -> u64 {
    if let Some(n) = val.as_u64() {
        return n;
    }
    if let Some(f) = val.as_f64() {
        return if f.is_finite() && f > 0.0 { f as u64 } else { 0 };
    }
    let Some(raw) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let split = raw
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(raw.len());
    let Ok(num) = raw[..split].trim().parse::<f64>() else {
        return 0;
    };
    if !num.is_finite() || num <= 0.0 {
        return 0;
    }
    let unit: f64 = match raw[split..].trim().to_ascii_lowercase().as_str() {
        "tib" | "tb" | "t" => (1_u64 << 40) as f64,
        "gib" | "gb" | "g" => (1_u64 << 30) as f64,
        "mib" | "mb" | "m" => (1_u64 << 20) as f64,
        "kib" | "kb" | "k" => (1_u64 << 10) as f64,
        _ => 1.0,
    };
    (num * unit) as u64
}

fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.len());
        }
    }
    let format_line = |cols: &[String]| -> String {
        cols.iter()
            .enumerate()
            .map(|(i, c)| {
                if i + 1 == cols.len() {
                    c.clone()
                } else {
                    format!("{:<width$}", c, width = widths[i])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    let header_cells: Vec<String> = headers.iter().map(|h| (*h).to_string()).collect();
    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format_line(&header_cells));
    for row in rows {
        lines.push(format_line(row));
    }
    lines.join("\n")
}

fn str_field<'a>(row: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .filter_map(|k| row.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

pub fn format_machines_table(val: &Value) -> String {
    let workers = extract_rows(val, &["workers", "data"]);
    if workers.is_empty() {
        return "no fleet workers found".to_string();
    }
    let mut table_rows = Vec::with_capacity(workers.len());
    for row in &workers {
        let spec = row.get("spec").unwrap_or(&Value::Null);
        let id = str_field(row, &["id", "hostname"]);
        let id = if id.is_empty() { "-" } else { id };
        let status = str_field(row, &["status", "state"]);
        let status = if status.is_empty() { "unknown" } else { status };

        let os = {
            let s = str_field(row, &["os"]);
            if s.is_empty() { str_field(spec, &["os"]) } else { s }
        };
        let arch = {
            let s = str_field(row, &["arch"]);
            if s.is_empty() { str_field(spec, &["arch"]) } else { s }
        };
        let os_arch = match (os.is_empty(), arch.is_empty()) {
            (false, false) => format!("{os}/{arch}"),
            (false, true) => os.to_string(),
            (true, false) => arch.to_string(),
            (true, true) => "-".to_string(),
        };

        let gpus_arr = row
            .get("gpus")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .or_else(|| spec.get("gpus").and_then(Value::as_array));
        let mem_gb = row
            .get("memory_gb")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| {
                let mut bytes = parse_mem_bytes(&row["memory"]);
                if bytes == 0 {
                    bytes = parse_mem_bytes(&spec["memory"]);
                }
                if bytes == 0 {
                    bytes = gpus_arr
                        .into_iter()
                        .flatten()
                        .map(|g| parse_mem_bytes(&g["memoryTotal"]))
                        .max()
                        .unwrap_or(0);
                }
                if bytes > 0 {
                    bytes as f64 / 1_073_741_824.0
                } else {
                    0.0
                }
            });
        let mem_str = if mem_gb > 0.0 {
            format!("{mem_gb:.1}")
        } else {
            "-".to_string()
        };

        let gpu_names: Vec<String> = gpus_arr
            .into_iter()
            .flatten()
            .filter_map(|g| {
                let name = str_field(g, &["name", "model", "arch"]);
                (!name.is_empty()).then(|| name.to_string())
            })
            .collect();
        let gpu_str = if !gpu_names.is_empty() {
            gpu_names.join(", ")
        } else {
            let s = str_field(row, &["gpu"]);
            if s.is_empty() { "-".to_string() } else { s.to_string() }
        };

        let mut busy_reason = str_field(row, &["busyReason", "busy_reason", "lastBusyReason"])
            .to_string();
        let busy = if let Some(b) = row.get("busy").and_then(Value::as_bool) {
            b
        } else if let Some(n) = row.get("running").and_then(Value::as_u64).filter(|n| *n > 0) {
            if busy_reason.is_empty() {
                busy_reason = format!("active_sessions:{n}");
            }
            true
        } else {
            status.eq_ignore_ascii_case("busy") || !busy_reason.is_empty()
        };
        let busy_str = if busy { "yes" } else { "no" };
        let reason_str = if busy_reason.is_empty() {
            "-".to_string()
        } else {
            busy_reason
        };

        table_rows.push(vec![
            id.to_string(),
            status.to_string(),
            os_arch,
            mem_str,
            gpu_str,
            busy_str.to_string(),
            reason_str,
        ]);
    }
    render_table(
        &["ID", "STATUS", "OS/ARCH", "MEMORY_GB", "GPU", "BUSY", "BUSY_REASON"],
        &table_rows,
    )
}

fn is_terminal_activity_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_uppercase().as_str(),
        "ACTIVITY_TASK_STATE_COMPLETED"
            | "ACTIVITY_TASK_STATE_FAILED"
            | "ACTIVITY_TASK_STATE_CANCELED"
            | "ACTIVITY_TASK_STATE_CANCELLED"
            | "ACTIVITY_TASK_STATE_TIMED_OUT"
            | "COMPLETED"
            | "FAILED"
            | "CANCELED"
            | "CANCELLED"
            | "TIMED_OUT"
            | "TERMINATED"
    )
}

fn normalize_activity_row(raw: &Value) -> Value {
    let mut row = if raw.is_object() {
        raw.clone()
    } else {
        json!({})
    };
    let exec = raw.get("execution").unwrap_or(&Value::Null);
    let aid = {
        let s = str_field(exec, &["workflowId"]);
        if !s.is_empty() {
            s
        } else {
            str_field(raw, &["activityId", "id"])
        }
    }
    .to_string();
    let rid = {
        let s = str_field(exec, &["runId"]);
        if !s.is_empty() {
            s
        } else {
            let r = str_field(raw, &["runId"]);
            if !r.is_empty() { r } else { aid.as_str() }
        }
    }
    .to_string();
    let st = str_field(raw, &["status", "state"]).to_string();
    let map = row.as_object_mut().expect("object");
    if !aid.is_empty() {
        map.entry("id").or_insert_with(|| json!(aid));
        map.entry("activityId").or_insert_with(|| json!(aid));
    }
    if !rid.is_empty() {
        map.entry("runId").or_insert_with(|| json!(rid));
    }
    if !st.is_empty() {
        map.entry("status").or_insert_with(|| json!(st));
    }
    row
}

pub fn format_jobs_table(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no workflow jobs found".to_string();
    }
    let mut table_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let id = str_field(row, &["id", "activityId"]);
        let id = if id.is_empty() { "-" } else { id };
        let status = str_field(row, &["status", "state"]);
        let status = if status.is_empty() { "unknown" } else { status };
        let queue = str_field(row, &["taskQueue", "task_queue"]);
        let queue = if queue.is_empty() { "-" } else { queue };
        let kind = row
            .get("activityType")
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .or_else(|| row.get("type").and_then(|t| t.get("name")).and_then(Value::as_str))
            .or_else(|| row.get("type").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let started = str_field(row, &["startTime", "scheduledTime", "createdAt"]);
        let started = if started.is_empty() { "-" } else { started };
        table_rows.push(vec![
            id.to_string(),
            status.to_string(),
            queue.to_string(),
            kind.to_string(),
            started.to_string(),
        ]);
    }
    render_table(&["ID", "STATUS", "QUEUE", "TYPE", "STARTED"], &table_rows)
}

pub(crate) async fn fetch_workflow_jobs(
    seam: &Seam,
    namespace: &str,
    active_only: bool,
    target: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<Value>> {
    let ns = validate_workflow_name(namespace, "namespace")?;
    let path = format!("/v1/workflow/namespaces/{}/activities", enc(ns));
    let raw = seam
        .send_json(
            Method::GET,
            &path,
            &["pageSize=100".to_string()],
            None,
            "list workflow jobs",
        )
        .await?;
    let target_filter = target
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("any"));
    let want_queue = target_filter.map(|t| {
        if t.starts_with("gpu:") {
            t.to_string()
        } else {
            format!("gpu:{t}")
        }
    });
    let bare_target = target_filter.map(|t| t.strip_prefix("gpu:").unwrap_or(t));

    let mut out = Vec::new();
    for item in extract_rows(&raw, &["activities", "data"]) {
        let row = normalize_activity_row(&item);
        let status = str_field(&row, &["status", "state"]);
        if active_only && is_terminal_activity_state(status) {
            continue;
        }
        if let Some(ref wq) = want_queue {
            let tq = str_field(&row, &["taskQueue", "task_queue"]);
            let tm = row
                .get("input")
                .map(|inp| str_field(inp, &["target_machine"]))
                .unwrap_or("");
            let matched = tq.eq_ignore_ascii_case(wq)
                || bare_target.is_some_and(|bt| {
                    tq.eq_ignore_ascii_case(bt) || tm.eq_ignore_ascii_case(bt)
                });
            if !matched {
                continue;
            }
        }
        out.push(row);
        if limit.is_some_and(|cap| out.len() >= cap) {
            break;
        }
    }
    Ok(out)
}

pub(crate) async fn get_workflow_job(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run_id: Option<&str>,
) -> Result<Value> {
    let ns = validate_workflow_name(namespace, "namespace")?;
    let aid = validate_workflow_name(id, "job id")?;
    let rid = match run_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => validate_workflow_name(r, "run id")?,
        None => aid,
    };
    let path = format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}",
        enc(ns),
        enc(aid),
        enc(rid)
    );
    match seam
        .send_json(Method::GET, &path, &[], None, "describe workflow job")
        .await
    {
        Ok(val) => Ok(normalize_activity_row(&val)),
        Err(err) if run_id.is_none() && is_science_unavailable_error(&err) => {
            let found = fetch_workflow_jobs(seam, ns, false, None, None)
                .await
                .ok()
                .and_then(|jobs| {
                    jobs.into_iter()
                        .find(|j| str_field(j, &["id", "activityId"]) == aid)
                });
            let Some(found) = found else {
                return Err(err);
            };
            let resolved_rid = str_field(&found, &["runId"]).to_string();
            if resolved_rid.is_empty() || resolved_rid == aid {
                return Ok(found);
            }
            let resolved_path = format!(
                "/v1/workflow/namespaces/{}/activities/{}/{}",
                enc(ns),
                enc(aid),
                enc(&resolved_rid)
            );
            match seam
                .send_json(
                    Method::GET,
                    &resolved_path,
                    &[],
                    None,
                    "describe workflow job",
                )
                .await
            {
                Ok(desc) => Ok(normalize_activity_row(&desc)),
                Err(_) => Ok(found),
            }
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn cancel_workflow_job(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run_id: Option<&str>,
    reason: Option<&str>,
) -> Result<Value> {
    let ns = validate_workflow_name(namespace, "namespace")?;
    let aid = validate_workflow_name(id, "job id")?;
    let resolved_rid = match run_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => validate_workflow_name(r, "run id")?.to_string(),
        None => fetch_workflow_jobs(seam, ns, true, None, None)
            .await
            .ok()
            .and_then(|jobs| {
                jobs.into_iter()
                    .find(|j| str_field(j, &["id", "activityId"]) == aid)
                    .map(|j| str_field(&j, &["runId"]).to_string())
                    .filter(|r| !r.is_empty())
            })
            .unwrap_or_else(|| aid.to_string()),
    };
    let path = format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}/cancel",
        enc(ns),
        enc(aid),
        enc(&resolved_rid)
    );
    let body = json!({
        "reason": reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("canceled by operator"),
    });
    let mut resp = seam
        .send_json(Method::POST, &path, &[], Some(body), "cancel workflow job")
        .await?;
    if !resp.is_object() {
        resp = json!({});
    }
    let map = resp.as_object_mut().expect("object");
    map.entry("id").or_insert_with(|| json!(aid));
    map.entry("runId").or_insert_with(|| json!(resolved_rid));
    map.entry("canceled").or_insert_with(|| json!(true));
    Ok(resp)
}

pub(crate) async fn resolve_science_status(
    seam: &Seam,
    id: &str,
    namespace: Option<&str>,
) -> Result<Value> {
    let id = id.trim();
    if id.is_empty() {
        bail!("id is required");
    }
    let q = vec![format!("id={}", enc(id))];

    match seam
        .send_json(
            Method::GET,
            "/v1/research/runs",
            &q,
            None,
            "lookup research run status",
        )
        .await
    {
        Ok(val) => {
            let rows = extract_rows(&val, &["data", "runs"]);
            if let Some(run) = find_row_by_id(&rows, id) {
                return Ok(json!({
                    "kind": "run",
                    "id": id,
                    "run": run,
                }));
            }
        }
        Err(err) if is_science_unavailable_error(&err) => {}
        Err(err) => return Err(err),
    }

    match seam
        .send_json(
            Method::GET,
            "/v1/research/studies",
            &q,
            None,
            "lookup research study status",
        )
        .await
    {
        Ok(val) => {
            let rows = extract_rows(&val, &["data", "studies"]);
            if let Some(study) = find_row_by_id(&rows, id) {
                let study_runs = match seam
                    .send_json(
                        Method::GET,
                        "/v1/research/runs",
                        &[format!("study={}", enc(id))],
                        None,
                        "list runs for research study",
                    )
                    .await
                {
                    Ok(rval) => extract_rows(&rval, &["data", "runs"]),
                    Err(err) if is_science_unavailable_error(&err) => Vec::new(),
                    Err(err) => return Err(err),
                };
                return Ok(json!({
                    "kind": "study",
                    "id": id,
                    "study": study,
                    "runs": study_runs,
                }));
            }
        }
        Err(err) if is_science_unavailable_error(&err) => {}
        Err(err) => return Err(err),
    }

    let ns = namespace
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gpu-jobs");
    if validate_workflow_name(ns, "namespace").is_ok()
        && validate_workflow_name(id, "job id").is_ok()
    {
        match get_workflow_job(seam, ns, id, None).await {
            Ok(job) => {
                return Ok(json!({
                    "kind": "job",
                    "id": id,
                    "namespace": ns,
                    "job": job,
                }));
            }
            Err(err) if is_science_unavailable_error(&err) => {}
            Err(err) => return Err(err),
        }
    }

    bail!("no research run, study, or workflow job found with id {id:?} (namespace {ns})")
}

fn encode_query(pairs: &[(String, String)]) -> Vec<String> {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect()
}

// The claim is an unverified routing hint only. Cloud verifies the actual bearer
// and enforces the canonical route. Never retry a 401/403 with another identity.
fn confined_science_route(token: &str, path: &str) -> bool {
    if path != "/v1/research" && !path.starts_with("/v1/research/") {
        return false;
    }
    token
        .split('.')
        .nth(1)
        .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
        .and_then(|p| p.get("scope").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|s| s.split_whitespace().any(|v| v == "ai:inference"))
}

#[allow(clippy::too_many_arguments)]
async fn send_with_fallback(
    seam: &Seam,
    method: Method,
    science_path: &str,
    science_query: &[(String, String)],
    science_body: Option<Value>,
    fallback_path: &str,
    fallback_query: &[(String, String)],
    fallback_body: Option<Value>,
    label: &str,
) -> Result<Value> {
    // A confined caller must go straight to the existing bounded research
    // surface. The composition route is not permitted by the boundary.
    // Re-read the live token first so missing/empty HANZO_API_KEY_FILE fails closed.
    let live_token = seam.current_token()?;
    if confined_science_route(&live_token, fallback_path) {
        return seam
            .send_json(
                method,
                fallback_path,
                &encode_query(fallback_query),
                fallback_body,
                label,
            )
            .await;
    }
    let sq = encode_query(science_query);
    match seam
        .send_json(method.clone(), science_path, &sq, science_body, label)
        .await
    {
        Ok(val) => Ok(val),
        Err(err) if is_science_unavailable_error(&err) => {
            let fq = encode_query(fallback_query);
            seam.send_json(
                method,
                fallback_path,
                &fq,
                fallback_body,
                &format!("{label} (fallback {fallback_path})"),
            )
            .await
        }
        Err(err) => Err(err),
    }
}

pub async fn run(cfg: &mut Config, args: ScienceArgs) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let default_json = args.json;

    match args.command {
        None => {
            let val = send_with_fallback(
                &seam,
                Method::GET,
                "/v1/science",
                &[],
                None,
                "/v1/research",
                &[],
                None,
                "fetch Hanzo Science manifest",
            )
            .await?;
            emit(&val, default_json)
        }
        Some(ScienceCommand::Program {
            action,
            limit,
            json,
        }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let q = limit
                        .map(|n| vec![format!("limit={n}")])
                        .unwrap_or_default();
                    let val = match seam
                        .send_json(
                            Method::GET,
                            "/v1/science/programs",
                            &q,
                            None,
                            "list Hanzo Science programs",
                        )
                        .await
                    {
                        Ok(v) => v,
                        Err(e) if is_science_unavailable_error(&e) => canonical_programs_json(),
                        Err(e) => return Err(e),
                    };
                    emit(&apply_limit(val, limit), as_json)
                }
                Some(ProgramAction::List {
                    limit: list_limit,
                    json: j,
                }) => {
                    let eff_limit = list_limit.or(limit);
                    let q = eff_limit
                        .map(|n| vec![format!("limit={n}")])
                        .unwrap_or_default();
                    let val = match seam
                        .send_json(
                            Method::GET,
                            "/v1/science/programs",
                            &q,
                            None,
                            "list Hanzo Science programs",
                        )
                        .await
                    {
                        Ok(v) => v,
                        Err(e) if is_science_unavailable_error(&e) => canonical_programs_json(),
                        Err(e) => return Err(e),
                    };
                    emit(&apply_limit(val, eff_limit), as_json || j)
                }
                Some(ProgramAction::Create {
                    id,
                    name,
                    description,
                    lead,
                    json: j,
                }) => {
                    let body = json!({
                        "id": id,
                        "name": name,
                        "description": description,
                        "lead": lead,
                    });
                    let val = seam
                        .send_json(
                            Method::POST,
                            "/v1/science/programs",
                            &[],
                            Some(body),
                            "create Hanzo Science program",
                        )
                        .await?;
                    emit(&val, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Study {
            action,
            limit,
            json,
        }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let mut q = Vec::new();
                    if let Some(n) = limit {
                        q.push(("limit".to_string(), n.to_string()));
                    }
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/studies",
                        &q,
                        None,
                        "/v1/research/studies",
                        &q,
                        None,
                        "list science studies",
                    )
                    .await?;
                    emit(&apply_limit(val, limit), as_json)
                }
                Some(StudyAction::List {
                    id,
                    program,
                    limit: list_limit,
                    json: j,
                }) => {
                    let eff_limit = list_limit.or(limit);
                    let mut q = Vec::new();
                    if let Some(id) = id {
                        q.push(("id".to_string(), id));
                    }
                    if let Some(p) = program {
                        q.push(("program".to_string(), p));
                    }
                    if let Some(n) = eff_limit {
                        q.push(("limit".to_string(), n.to_string()));
                    }
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/studies",
                        &q,
                        None,
                        "/v1/research/studies",
                        &q,
                        None,
                        "list science studies",
                    )
                    .await?;
                    emit(&apply_limit(val, eff_limit), as_json || j)
                }
                Some(StudyAction::Create {
                    id,
                    title,
                    question,
                    mode,
                    program,
                    finding,
                    json: j,
                }) => {
                    if !STUDY_MODES.contains(&mode.trim()) {
                        bail!(
                            "invalid study mode {:?}; must be one of: {}",
                            mode,
                            STUDY_MODES.join(", ")
                        );
                    }
                    let science_body = json!({
                        "id": id,
                        "title": title,
                        "question": question,
                        "mode": mode,
                        "program": program,
                        "finding": finding,
                    });
                    let fallback_body = json!({
                        "studies": [{
                            "id": id,
                            "title": title,
                            "question": format!("[mode={mode}] {question}"),
                            "finding": finding.unwrap_or_default(),
                        }]
                    });
                    let val = send_with_fallback(
                        &seam,
                        Method::POST,
                        "/v1/science/studies",
                        &[],
                        Some(science_body),
                        "/v1/research/studies",
                        &[],
                        Some(fallback_body),
                        "create science study",
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Hypothesis {
            action,
            limit,
            json,
        }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let mut q = Vec::new();
                    if let Some(n) = limit {
                        q.push(("limit".to_string(), n.to_string()));
                    }
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/hypotheses",
                        &q,
                        None,
                        "/v1/research/hypotheses",
                        &q,
                        None,
                        "list science hypotheses",
                    )
                    .await?;
                    emit(&apply_limit(val, limit), as_json)
                }
                Some(HypothesisAction::List {
                    limit: list_limit,
                    json: j,
                }) => {
                    let eff_limit = list_limit.or(limit);
                    let mut q = Vec::new();
                    if let Some(n) = eff_limit {
                        q.push(("limit".to_string(), n.to_string()));
                    }
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/hypotheses",
                        &q,
                        None,
                        "/v1/research/hypotheses",
                        &q,
                        None,
                        "list science hypotheses",
                    )
                    .await?;
                    emit(&apply_limit(val, eff_limit), as_json || j)
                }
                Some(HypothesisAction::Create {
                    statement,
                    null_hypothesis,
                    gate_ref,
                    datasets,
                    json: j,
                }) => {
                    let body = json!({
                        "statement": statement,
                        "null_hypothesis": null_hypothesis,
                        "gate_ref": gate_ref,
                        "dataset_refs": datasets,
                    });
                    let val = send_with_fallback(
                        &seam,
                        Method::POST,
                        "/v1/science/hypotheses",
                        &[],
                        Some(body.clone()),
                        "/v1/research/hypotheses",
                        &[],
                        Some(body),
                        "register science hypothesis",
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Protocol { action, json }) => {
            let as_json = json || default_json;
            match action {
                None | Some(ProtocolAction::Show { .. }) => {
                    let val = seam
                        .send_json(
                            Method::GET,
                            "/v1/research/standard",
                            &[],
                            None,
                            "fetch HIP-1400 science protocol conformance manifest",
                        )
                        .await?;
                    emit(&val, as_json)
                }
                Some(ProtocolAction::Validate {
                    study,
                    benchmark,
                    mode,
                    json: j,
                }) => {
                    validate_run_identity(&study, &benchmark, &mode)?;
                    let out = json!({
                        "valid": true,
                        "study_id": study,
                        "benchmark_id": benchmark,
                        "mode": mode,
                        "satisfies_confirmatory_gate": mode_satisfies_confirmatory(&mode),
                    });
                    emit(&out, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Run {
            action,
            limit,
            json,
        }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let mut q = Vec::new();
                    if let Some(n) = limit {
                        q.push(("limit".to_string(), n.to_string()));
                    }
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/runs",
                        &q,
                        None,
                        "/v1/research/runs",
                        &q,
                        None,
                        "list science runs",
                    )
                    .await?;
                    emit(&apply_limit(val, limit), as_json)
                }
                Some(RunAction::List {
                    study,
                    benchmark,
                    candidate,
                    agent_model,
                    agent_harness,
                    mcp_client,
                    experiment_group,
                    limit: list_limit,
                    json: j,
                }) => {
                    let eff_limit = list_limit.or(limit);
                    let mut q = Vec::new();
                    if let Some(s) = study {
                        q.push(("study".to_string(), s));
                    }
                    if let Some(b) = benchmark {
                        q.push(("benchmark".to_string(), b));
                    }
                    if let Some(c) = candidate {
                        q.push(("candidate".to_string(), c));
                    }
                    if let Some(v) = agent_model {
                        q.push(("agent_model".to_string(), v));
                    }
                    if let Some(v) = agent_harness {
                        q.push(("agent_harness".to_string(), v));
                    }
                    if let Some(v) = mcp_client {
                        q.push(("mcp_client".to_string(), v));
                    }
                    if let Some(v) = experiment_group {
                        q.push(("experiment_group".to_string(), v));
                    }
                    if let Some(n) = eff_limit {
                        q.push(("limit".to_string(), n.to_string()));
                    }
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/runs",
                        &q,
                        None,
                        "/v1/research/runs",
                        &q,
                        None,
                        "list science runs",
                    )
                    .await?;
                    emit(&apply_limit(val, eff_limit), as_json || j)
                }
                Some(RunAction::Create(create_args)) => {
                    let RunCreateArgs {
                        id,
                        study,
                        benchmark,
                        candidate,
                        mode,
                        split,
                        expected_questions,
                        answered,
                        agent_model,
                        agent_harness,
                        mcp_client,
                        experiment_group,
                        retry,
                        dispatch,
                        kind,
                        repo,
                        git_ref,
                        budget_micro_usd,
                        timeout_seconds,
                        idempotency_key,
                        pool,
                        command,
                        notes,
                        json: j,
                    } = *create_args;
                    validate_run_identity(&study, &benchmark, &mode)?;
                    let env_or = |opt: Option<String>, keys: &[&str]| -> Option<String> {
                        opt.filter(|s| !s.trim().is_empty()).or_else(|| {
                            keys.iter().find_map(|k| {
                                std::env::var(k).ok().filter(|v| !v.trim().is_empty())
                            })
                        })
                    };
                    let agent_model = env_or(agent_model, &["HANZO_AGENT_MODEL", "AGENT_MODEL"]);
                    let agent_harness =
                        env_or(agent_harness, &["HANZO_AGENT_HARNESS", "AGENT_HARNESS"]);
                    let mcp_client = env_or(mcp_client, &["HANZO_MCP_CLIENT"])
                        .unwrap_or_else(|| format!("hanzo-cli@{}", env!("CARGO_PKG_VERSION")));
                    let experiment_group = env_or(experiment_group, &["HANZO_EXPERIMENT_GROUP"]);

                    let run_id = id.unwrap_or_else(|| {
                        let ts_ms = chrono::Utc::now().timestamp_millis();
                        let pid = std::process::id();
                        let model_slug = agent_model
                            .as_deref()
                            .map(|m| {
                                m.chars()
                                    .map(|c| {
                                        if c.is_ascii_alphanumeric() {
                                            c.to_ascii_lowercase()
                                        } else {
                                            '-'
                                        }
                                    })
                                    .collect::<String>()
                                    .trim_matches('-')
                                    .to_string()
                            })
                            .filter(|s| !s.is_empty());
                        match model_slug {
                            Some(ms) => format!(
                                "{}-{}-{}-{}-{}",
                                study,
                                benchmark.replace('.', "-"),
                                ms,
                                ts_ms,
                                pid
                            ),
                            None => format!(
                                "{}-{}-{}-{}",
                                study,
                                benchmark.replace('.', "-"),
                                ts_ms,
                                pid
                            ),
                        }
                    });
                    let science_body = json!({
                        "run_id": run_id,
                        "study_id": study,
                        "benchmark_id": benchmark,
                        "candidate_id": candidate,
                        "mode": mode,
                        "split": split,
                        "expected_questions": expected_questions,
                        "answered": answered,
                        "agent_model": agent_model,
                        "agent_harness": agent_harness,
                        "mcp_client": mcp_client,
                        "experiment_group": experiment_group,
                        "retry": retry,
                        "dispatch": dispatch,
                        "execution_pool": pool,
                        "command": command,
                        "notes": notes,
                    });
                    let completion = if dispatch {
                        "pending"
                    } else if expected_questions > 0 && answered >= expected_questions {
                        "complete"
                    } else {
                        "partial"
                    };
                    let mut fb_run = json!({
                        "id": run_id,
                        "study": study,
                        "benchmark": benchmark,
                        "split": split,
                        "questions": expected_questions,
                        "answered": if dispatch { 0 } else { answered },
                        "completion": completion,
                        "mcp_client": mcp_client,
                        "notes": format!("mode={mode} | {}", notes.unwrap_or_default()),
                    });
                    if let Some(c) = candidate {
                        fb_run["candidate"] = json!(c);
                    }
                    if let Some(m) = agent_model {
                        fb_run["agent_model"] = json!(m);
                    }
                    if let Some(h) = agent_harness {
                        fb_run["agent_harness"] = json!(h);
                    }
                    if let Some(g) = experiment_group {
                        fb_run["experiment_group"] = json!(g);
                    }
                    // The canonical research fallback records rows; it does NOT
                    // dispatch work. Confined science sessions dispatch through
                    // narrowly authorized POST /v1/research/dispatch and never hit
                    // /v1/science/runs or raw CI/train routes.
                    if dispatch {
                        let live_token = seam.current_token()?;
                        if confined_science_route(&live_token, "/v1/research/dispatch") {
                            let cmd = command
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "--command is required when dispatching a confined science run via /v1/research/dispatch"
                                    )
                                })?
                                .to_string();
                            let req = ResearchDispatchRequest {
                                kind: kind.unwrap_or_else(|| "bench".to_string()),
                                repo: non_empty_opt(repo),
                                git_ref: non_empty_opt(git_ref),
                                command: cmd,
                                study_id: Some(study.clone()),
                                experiment_id: Some(run_id.clone()),
                                budget_micro_usd,
                                timeout_seconds,
                                idempotency_key: non_empty_opt(idempotency_key),
                            };
                            let receipt = dispatch_research_job(&seam, &req).await?;
                            return emit(&serde_json::to_value(receipt)?, as_json || j);
                        }
                        let val = seam
                            .send_json(
                                Method::POST,
                                "/v1/science/runs",
                                &[],
                                Some(science_body),
                                "dispatch science run",
                            )
                            .await?;
                        return emit(&val, as_json || j);
                    }
                    let fallback_body = json!({ "runs": [fb_run] });
                    let val = send_with_fallback(
                        &seam,
                        Method::POST,
                        "/v1/science/runs",
                        &[],
                        Some(science_body),
                        "/v1/research/runs",
                        &[],
                        Some(fallback_body),
                        "record or dispatch science run",
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Dispatch { action, spec }) => match action {
            Some(DispatchAction::Cancel { id, json }) => {
                let val = cancel_research_dispatch(&seam, &id).await?;
                emit(&val, json || default_json)
            }
            Some(DispatchAction::Submit(args)) => {
                let as_json = args.json || default_json;
                let req = args.into_request()?;
                let receipt = dispatch_research_job(&seam, &req).await?;
                emit(&serde_json::to_value(receipt)?, as_json)
            }
            None => {
                let as_json = spec.json || default_json;
                let req = spec.into_request()?;
                let receipt = dispatch_research_job(&seam, &req).await?;
                emit(&serde_json::to_value(receipt)?, as_json)
            }
        },
        Some(ScienceCommand::Machines { json }) => {
            let val = seam
                .send_json(
                    Method::GET,
                    "/v1/compute/fleet/workers",
                    &[],
                    None,
                    "list compute fleet workers",
                )
                .await?;
            if json || default_json {
                emit(&val, true)
            } else {
                println!("{}", format_machines_table(&val));
                Ok(())
            }
        }
        Some(ScienceCommand::Jobs {
            action,
            namespace,
            active,
            target,
            limit,
            json,
        }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let jobs = fetch_workflow_jobs(
                        &seam,
                        &namespace,
                        active,
                        target.as_deref(),
                        limit,
                    )
                    .await?;
                    if as_json {
                        emit(&Value::Array(jobs), true)
                    } else {
                        println!("{}", format_jobs_table(&jobs));
                        Ok(())
                    }
                }
                Some(JobsAction::List {
                    active: list_active,
                    target: list_target,
                    limit: list_limit,
                    json: j,
                }) => {
                    let eff_target = list_target.or(target);
                    let jobs = fetch_workflow_jobs(
                        &seam,
                        &namespace,
                        active || list_active,
                        eff_target.as_deref(),
                        list_limit.or(limit),
                    )
                    .await?;
                    if as_json || j {
                        emit(&Value::Array(jobs), true)
                    } else {
                        println!("{}", format_jobs_table(&jobs));
                        Ok(())
                    }
                }
                Some(JobsAction::Get {
                    id,
                    run_id,
                    json: j,
                }) => {
                    let val =
                        get_workflow_job(&seam, &namespace, &id, run_id.as_deref()).await?;
                    emit(&val, as_json || j)
                }
                Some(JobsAction::Cancel {
                    id,
                    run_id,
                    reason,
                    json: j,
                }) => {
                    let val = cancel_workflow_job(
                        &seam,
                        &namespace,
                        &id,
                        run_id.as_deref(),
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Status {
            id,
            namespace,
            json,
        }) => {
            let val = resolve_science_status(&seam, &id, namespace.as_deref()).await?;
            emit(&val, json || default_json)
        }
        Some(ScienceCommand::Compare {
            study,
            baseline,
            candidate,
            benchmark,
            model_a,
            model_b,
            json,
        }) => {
            let mut q = Vec::new();
            if let Some(v) = &study {
                q.push(("study".to_string(), v.clone()));
            }
            if let Some(v) = &baseline {
                q.push(("baseline".to_string(), v.clone()));
            }
            if let Some(v) = &candidate {
                q.push(("candidate".to_string(), v.clone()));
            }
            if let Some(v) = &benchmark {
                q.push(("benchmark".to_string(), v.clone()));
            }
            if let Some(v) = &model_a {
                q.push(("model_a".to_string(), v.clone()));
            }
            if let Some(v) = &model_b {
                q.push(("model_b".to_string(), v.clone()));
            }
            let (fb_path, fb_q) =
                if let (Some(b), Some(a), Some(mb)) = (&benchmark, &model_a, &model_b) {
                    (
                        "/v1/benchmark/compare",
                        vec![
                            ("benchmark".to_string(), b.clone()),
                            ("a".to_string(), a.clone()),
                            ("b".to_string(), mb.clone()),
                        ],
                    )
                } else {
                    ("/v1/research/compare", q.clone())
                };
            let val = send_with_fallback(
                &seam,
                Method::GET,
                "/v1/science/compare",
                &q,
                None,
                fb_path,
                &fb_q,
                None,
                "compare science runs",
            )
            .await?;
            emit(&val, json || default_json)
        }
        Some(ScienceCommand::Correlate {
            experiment_group,
            benchmark,
            study,
            metric,
            agent_model,
            agent_harness,
            mcp_client,
            baseline_model,
            baseline_harness,
            source,
            json,
        }) => {
            let mut q = Vec::new();
            for (k, v) in [
                ("experiment_group", experiment_group),
                ("benchmark", benchmark),
                ("study", study),
                ("metric", metric),
                ("agent_model", agent_model),
                ("agent_harness", agent_harness),
                ("mcp_client", mcp_client),
                ("baseline_model", baseline_model),
                ("baseline_harness", baseline_harness),
                ("source", source),
            ] {
                if let Some(val) = v {
                    q.push((k.to_string(), val));
                }
            }
            let val = send_with_fallback(
                &seam,
                Method::GET,
                "/v1/science/correlate",
                &q,
                None,
                "/v1/research/correlate",
                &q,
                None,
                "correlate cross-agent science runs",
            )
            .await?;
            emit(&val, json || default_json)
        }
        Some(ScienceCommand::Replicate {
            claim_id,
            run_id,
            value,
            agreed,
            json,
        }) => {
            let path = format!("/v1/research/claims/{}/replicate", enc(claim_id.trim()));
            let body = json!({
                "run_id": run_id,
                "value": value,
                "agreed": agreed,
            });
            let val = seam
                .send_json(
                    Method::POST,
                    &path,
                    &[],
                    Some(body),
                    "record independent claim replication",
                )
                .await?;
            emit(&val, json || default_json)
        }
        Some(ScienceCommand::Review {
            study,
            candidate,
            benchmarks,
            mode,
            action,
            json,
        }) => {
            if benchmarks.is_empty() {
                bail!("--benchmarks must list at least one expected benchmark ID");
            }
            for b in &benchmarks {
                validate_run_identity(&study, b, &mode)?;
            }
            let body = json!({
                "study_id": study,
                "candidate_id": candidate,
                "required_mode": mode,
                "expected_benchmarks": benchmarks,
                "action": action,
            });
            let live_token = seam.current_token()?;
            let val = if confined_science_route(&live_token, "/v1/research/runs") {
                let raw = seam
                    .send_json(
                        Method::GET,
                        "/v1/research/runs",
                        &[format!("study={}", enc(&study))],
                        None,
                        "fetch study runs for local fail-closed reconciliation",
                    )
                    .await?;
                let runs = raw
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let verdict =
                    reconcile_runs_locally(&study, &candidate, &mode, &benchmarks, &runs)?;
                serde_json::to_value(verdict)?
            } else {
                match seam
                    .send_json(
                        Method::POST,
                        "/v1/science/review",
                        &[],
                        Some(body),
                        "run fail-closed science qualification review",
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(e) if is_science_unavailable_error(&e) => {
                        let raw = seam
                            .send_json(
                                Method::GET,
                                "/v1/research/runs",
                                &[format!("study={}", enc(&study))],
                                None,
                                "fetch study runs for local fail-closed reconciliation",
                            )
                            .await?;
                        let runs = raw
                            .get("data")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let verdict =
                            reconcile_runs_locally(&study, &candidate, &mode, &benchmarks, &runs)?;
                        serde_json::to_value(verdict)?
                    }
                    Err(e) => return Err(e),
                }
            };
            emit(&val, json || default_json)
        }
        Some(ScienceCommand::Publish {
            study,
            run,
            visibility,
            publishable,
            json,
        }) => {
            let science_body = json!({
                "study_id": study,
                "run_id": run,
                "visibility": visibility,
                "publishable": publishable,
            });
            let fallback_body = json!({
                "id": run,
                "visibility": visibility,
                "publishable": publishable,
            });
            let val = send_with_fallback(
                &seam,
                Method::POST,
                "/v1/science/publish",
                &[],
                Some(science_body),
                "/v1/research/grants",
                &[],
                Some(fallback_body),
                "publish science run",
            )
            .await?;
            emit(&val, json || default_json)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        science: ScienceArgs,
    }

    #[test]
    fn parses_all_nine_science_subcommands() {
        let cases: &[&[&str]] = &[
            &["hanzo", "program", "list"],
            &[
                "hanzo",
                "study",
                "create",
                "--id",
                "s1",
                "--title",
                "T",
                "--question",
                "Q",
                "--mode",
                "confirmatory",
            ],
            &["hanzo", "hypothesis", "list"],
            &[
                "hanzo",
                "protocol",
                "validate",
                "--study",
                "s1",
                "--benchmark",
                "zen.aime_2025",
                "--mode",
                "qualification",
            ],
            &[
                "hanzo",
                "run",
                "create",
                "--study",
                "s1",
                "--benchmark",
                "zen.aime_2025",
                "--mode",
                "qualification",
                "--agent-model",
                "gpt6.3-astra",
                "--agent-harness",
                "codex",
                "--experiment-group",
                "arena-q4",
                "--retry",
                "--dispatch",
            ],
            &[
                "hanzo",
                "compare",
                "--study",
                "s1",
                "--benchmark",
                "aime_2025",
                "--model-a",
                "v2f",
                "--model-b",
                "v2g",
            ],
            &[
                "hanzo",
                "correlate",
                "--experiment-group",
                "arena-q4",
                "--benchmark",
                "swe_bench_verified",
                "--baseline-model",
                "zen7",
            ],
            &[
                "hanzo",
                "replicate",
                "--claim",
                "sha256:abc",
                "--run",
                "r1",
                "--value",
                "90.0",
            ],
            &[
                "hanzo",
                "review",
                "--study",
                "s1",
                "--candidate",
                "sha256:cand",
                "--benchmarks",
                "zen.aime_2025,enso.gpqa_diamond",
            ],
            &["hanzo", "publish", "--run", "r1", "--visibility", "public"],
            &[
                "hanzo",
                "dispatch",
                "--kind",
                "bench",
                "--repo",
                "hanzoai/cli",
                "--ref",
                "main",
                "--command",
                "cargo test",
                "--study",
                "s1",
                "--experiment",
                "e1",
                "--budget-micro-usd",
                "500000",
                "--timeout-seconds",
                "900",
                "--idempotency-key",
                "idem-1",
            ],
            &[
                "hanzo",
                "dispatch",
                "submit",
                "--kind",
                "build",
                "--command",
                "cargo build",
                "--budget-micro-usd",
                "100000",
            ],
            &["hanzo", "dispatch", "cancel", "disp-123"],
        ];
        for argv in cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse {:?}: {err}", argv);
            }
        }

        // Invalid dispatch flags fail closed at CLI parse time
        for bad in [
            vec!["hanzo", "dispatch", "--kind", "yolo", "--command", "true"],
            vec![
                "hanzo",
                "dispatch",
                "--kind",
                "test",
                "--command",
                "true",
                "--budget-micro-usd",
                "0",
            ],
            vec![
                "hanzo",
                "dispatch",
                "--kind",
                "test",
                "--command",
                "true",
                "--timeout-seconds",
                "0",
            ],
            vec![
                "hanzo",
                "dispatch",
                "--kind",
                "test",
                "--command",
                "true",
                "--idempotency-key",
                "",
            ],
        ] {
            assert!(
                TestCli::try_parse_from(&bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_conflated_study_and_benchmark_ids_and_invalid_modes() {
        assert!(validate_run_identity("zen7-stage2", "zen7-stage2", "confirmatory").is_err());
        assert!(validate_run_identity("zen7-stage2", "", "confirmatory").is_err());
        assert!(validate_run_identity("zen7-stage2", "zen.aime_2025", "yolo").is_err());
        assert!(validate_run_identity("zen7-stage2", "zen.aime_2025", "qualification").is_ok());
    }

    #[test]
    fn local_fallback_reconciliation_fails_closed_on_missing_partial_and_exploratory() {
        let runs = vec![
            json!({"id": "r-aime", "study": "s2", "benchmark": "zen.aime_2025", "candidate": "c1", "questions": 30, "answered": 30, "completion": "complete", "notes": "mode=qualification"}),
            json!({"id": "r-gpqa", "study": "s2", "benchmark": "enso.gpqa_diamond", "candidate": "c1", "questions": 198, "answered": 88, "completion": "partial", "notes": "mode=qualification"}),
            json!({"id": "r-prop", "study": "s2", "benchmark": "zen.propaganda_eval_803", "candidate": "c1", "questions": 803, "answered": 803, "completion": "complete", "notes": "mode=exploratory"}),
        ];
        let expected = vec![
            "zen.aime_2025".to_string(),
            "enso.gpqa_diamond".to_string(),
            "zen.propaganda_eval_803".to_string(),
            "enso.livecodebench".to_string(),
        ];
        let v = reconcile_runs_locally("s2", "c1", "qualification", &expected, &runs).unwrap();
        assert!(!v.passed);
        assert_eq!(v.matched_runs, vec!["r-aime"]);
        assert_eq!(v.issues.len(), 3);
        let codes: Vec<&str> = v.issues.iter().map(|i| i.code.as_str()).collect();
        assert!(codes.contains(&"incomplete_run"));
        assert!(codes.contains(&"mode_violation"));
        assert!(codes.contains(&"missing_run"));
    }

    #[test]
    fn detects_science_fallback_http_errors() {
        let error = |status| {
            anyhow::Error::new(HttpStatusError {
                path: "/v1/science/runs".into(),
                status,
                detail: "404 not found".into(),
                hint: None,
            })
        };
        for status in [404, 405, 501] {
            assert!(is_science_unavailable_error(&error(status)));
        }
        for status in [401, 403, 422, 500] {
            assert!(!is_science_unavailable_error(&error(status)));
        }
        assert!(!is_science_unavailable_error(&anyhow::anyhow!(
            "404 not found"
        )));
    }

    #[test]
    fn confined_routes_use_only_canonical_research_addresses() {
        let bearer = format!(
            "header.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"scope":"ai:inference research workflow:gpu"}"#)
        );
        assert!(confined_science_route(&bearer, "/v1/research"));
        assert!(confined_science_route(&bearer, "/v1/research/runs"));
        assert!(confined_science_route(&bearer, "/v1/research/dispatch"));
        assert!(!confined_science_route(&bearer, "/v1/benchmark/compare"));
        assert!(!confined_science_route("sk-key", "/v1/research/runs"));
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        authorization: Option<String>,
        body: Value,
    }

    async fn spawn_mock_dispatch_server<F>(
        handler: F,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    )
    where
        F: Fn(&RecordedRequest) -> (u16, Value) + Send + Sync + 'static,
    {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded_bg);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let header_end = loop {
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break None;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                    };
                    let Some(header_end) = header_end else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                    let content_len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while raw.len() < header_end + content_len {
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                    }
                    let mut lines = head.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let authorization = head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("authorization")
                            .then(|| v.trim().to_string())
                    });
                    let body_bytes = &raw[header_end..raw.len().min(header_end + content_len)];
                    let body = if body_bytes.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(body_bytes).unwrap_or(Value::Null)
                    };
                    let rec = RecordedRequest {
                        method,
                        path,
                        authorization,
                        body,
                    };
                    let (status, resp_body) = handler(&rec);
                    recorded.lock().unwrap().push(rec);
                    let text = resp_body.to_string();
                    let reason = match status {
                        200 => "OK",
                        202 => "Accepted",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        text.len(),
                        text
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        (format!("http://127.0.0.1:{}", addr.port()), recorded)
    }

    #[tokio::test]
    async fn research_dispatch_sends_wire_contract_rotates_credential_fails_closed_dedupes_and_cancels(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cred_file = dir.path().join("run.cred");
        let confined_jwt_v1 = format!(
            "hdr.{}.sig1",
            URL_SAFE_NO_PAD.encode(br#"{"scope":"ai:inference research","gen":1}"#)
        );
        let confined_jwt_v2 = format!(
            "hdr.{}.sig2",
            URL_SAFE_NO_PAD.encode(br#"{"scope":"ai:inference research","gen":2}"#)
        );
        std::fs::write(&cred_file, &confined_jwt_v1).unwrap();

        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_bg = std::sync::Arc::clone(&call_count);
        let (base_url, reqs) = spawn_mock_dispatch_server(move |req| {
            if req.method == "POST" && req.path == "/v1/research/dispatch" {
                let n = count_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if req.body.get("idempotency_key").and_then(Value::as_str)
                    == Some("idem-missing-sched")
                {
                    return (
                        200,
                        json!({
                            "id": "disp-bad",
                            "scheduler_id": "",
                            "ledger_receipt_id": "rcpt-1",
                            "ledger_receipt_sha256": "sha256:abc",
                            "status": "queued",
                            "deduplicated": false
                        }),
                    );
                }
                if req.body.get("idempotency_key").and_then(Value::as_str)
                    == Some("idem-missing-rcpt")
                {
                    return (
                        200,
                        json!({
                            "id": "disp-bad2",
                            "scheduler_id": "sched-1",
                            "ledger_receipt_id": "",
                            "status": "queued",
                            "deduplicated": false
                        }),
                    );
                }
                let dedup = n >= 1
                    && req.body.get("idempotency_key").and_then(Value::as_str)
                        == Some("idem-bench-1");
                return (
                    200,
                    json!({
                        "id": "disp-001",
                        "scheduler_id": "sched-gpu-42",
                        "ledger_receipt_id": "rcpt-999",
                        "ledger_receipt_sha256": "sha256:deadbeefcafebabe",
                        "status": "queued",
                        "budget_micro_usd": 500000,
                        "timeout_seconds": 900,
                        "deduplicated": dedup
                    }),
                );
            }
            if req.method == "POST" && req.path == "/v1/research/dispatch/disp-001/cancel" {
                return (
                    200,
                    json!({
                        "id": "disp-001",
                        "status": "cancelled"
                    }),
                );
            }
            (404, json!({"error": "unexpected route"}))
        })
        .await;

        let seam = Seam::for_http_test(&base_url, "stale-should-never-be-sent", None)
            .with_credential_file(&cred_file);

        // 1. Dispatch sends exact JSON contract and reads fresh HANZO_API_KEY_FILE
        let req = ResearchDispatchRequest {
            kind: "bench".to_string(),
            repo: Some("hanzoai/cli".to_string()),
            git_ref: Some("main".to_string()),
            command: "cargo test -j 4".to_string(),
            study_id: Some("study-zen7".to_string()),
            experiment_id: Some("exp-001".to_string()),
            budget_micro_usd: Some(500_000),
            timeout_seconds: Some(900),
            idempotency_key: Some("idem-bench-1".to_string()),
        };
        let receipt = dispatch_research_job(&seam, &req).await.unwrap();
        assert_eq!(receipt.id, "disp-001");
        assert_eq!(receipt.scheduler_id, "sched-gpu-42");
        assert_eq!(receipt.ledger_receipt_id, "rcpt-999");
        assert_eq!(receipt.ledger_receipt_sha256, "sha256:deadbeefcafebabe");
        assert_eq!(receipt.budget_micro_usd, Some(500_000));
        assert_eq!(receipt.timeout_seconds, Some(900));
        assert!(!receipt.deduplicated);

        {
            let log = reqs.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0].method, "POST");
            assert_eq!(log[0].path, "/v1/research/dispatch");
            assert_eq!(
                log[0].authorization.as_deref(),
                Some(format!("Bearer {confined_jwt_v1}").as_str())
            );
            assert_eq!(log[0].body["kind"], json!("bench"));
            assert_eq!(log[0].body["repo"], json!("hanzoai/cli"));
            assert_eq!(log[0].body["ref"], json!("main"));
            assert_eq!(log[0].body["command"], json!("cargo test -j 4"));
            assert_eq!(log[0].body["study_id"], json!("study-zen7"));
            assert_eq!(log[0].body["experiment_id"], json!("exp-001"));
            assert_eq!(log[0].body["budget_micro_usd"], json!(500_000));
            assert_eq!(log[0].body["timeout_seconds"], json!(900));
            assert_eq!(log[0].body["idempotency_key"], json!("idem-bench-1"));
        }

        // 2. Atomic rotation + duplicate idempotency_key returns deduplicated: true in 1 request
        let tmp_cred = dir.path().join("run.cred.next");
        std::fs::write(&tmp_cred, format!("{confined_jwt_v2}\n")).unwrap();
        std::fs::rename(&tmp_cred, &cred_file).unwrap();

        let before_dedup = reqs.lock().unwrap().len();
        let dedup_receipt = dispatch_research_job(&seam, &req).await.unwrap();
        assert!(dedup_receipt.deduplicated);
        assert_eq!(dedup_receipt.id, "disp-001");
        assert_eq!(dedup_receipt.scheduler_id, "sched-gpu-42");
        assert_eq!(dedup_receipt.ledger_receipt_id, "rcpt-999");
        {
            let log = reqs.lock().unwrap();
            // Exactly 1 HTTP call for the deduplicated submit (never launches a second job)
            assert_eq!(log.len(), before_dedup + 1);
            assert_eq!(
                log.last().unwrap().authorization.as_deref(),
                Some(format!("Bearer {confined_jwt_v2}").as_str())
            );
        }

        // 3. Fail closed when response omits scheduler_id or ledger_receipt_id
        let mut bad_sched = req.clone();
        bad_sched.idempotency_key = Some("idem-missing-sched".to_string());
        let err = dispatch_research_job(&seam, &bad_sched).await.unwrap_err();
        assert!(err.to_string().contains("scheduler_id"), "{err}");

        let mut bad_rcpt = req.clone();
        bad_rcpt.idempotency_key = Some("idem-missing-rcpt".to_string());
        let err = dispatch_research_job(&seam, &bad_rcpt).await.unwrap_err();
        assert!(err.to_string().contains("ledger_receipt_id"), "{err}");

        // 4. Cancel command posts to /v1/research/dispatch/{id}/cancel with fresh rotated token
        let cancelled = cancel_research_dispatch(&seam, "disp-001").await.unwrap();
        assert_eq!(cancelled["status"], json!("cancelled"));
        {
            let log = reqs.lock().unwrap();
            let last = log.last().unwrap();
            assert_eq!(last.method, "POST");
            assert_eq!(last.path, "/v1/research/dispatch/disp-001/cancel");
            assert_eq!(
                last.authorization.as_deref(),
                Some(format!("Bearer {confined_jwt_v2}").as_str())
            );
        }

        // 5. Fails closed when HANZO_API_KEY_FILE disappears — zero HTTP requests sent
        let count_before_remove = reqs.lock().unwrap().len();
        std::fs::remove_file(&cred_file).unwrap();
        assert!(dispatch_research_job(&seam, &req).await.is_err());
        assert!(cancel_research_dispatch(&seam, "disp-001").await.is_err());
        assert_eq!(reqs.lock().unwrap().len(), count_before_remove);
    }

    #[tokio::test]
    async fn send_with_fallback_routes_confined_to_research_and_never_treats_403_as_404() {
        let dir = tempfile::tempdir().unwrap();
        let cred_file = dir.path().join("confined.cred");
        let confined_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"scope":"ai:inference research"}"#)
        );
        std::fs::write(&cred_file, &confined_jwt).unwrap();

        let (base_url, reqs) = spawn_mock_dispatch_server(|req| match req.path.as_str() {
            "/v1/research/runs" => (200, json!({"data": [{"id": "r1"}]})),
            "/v1/science/runs" => (403, json!({"error": "forbidden: not a 404"})),
            _ => (404, json!({"error": "not found"})),
        })
        .await;

        // Confined token skips /v1/science/runs and goes straight to /v1/research/runs
        let confined_seam =
            Seam::for_http_test(&base_url, "unused", None).with_credential_file(&cred_file);
        let val = send_with_fallback(
            &confined_seam,
            Method::GET,
            "/v1/science/runs",
            &[],
            None,
            "/v1/research/runs",
            &[],
            None,
            "list runs",
        )
        .await
        .unwrap();
        assert_eq!(val["data"][0]["id"], json!("r1"));
        assert_eq!(reqs.lock().unwrap().len(), 1);
        assert_eq!(reqs.lock().unwrap()[0].path, "/v1/research/runs");

        // Non-confined token hitting 403 on /v1/science/runs MUST NOT fall back to /v1/research/runs
        reqs.lock().unwrap().clear();
        let normal_seam = Seam::for_http_test(&base_url, "normal-personal-token", None);
        let err = send_with_fallback(
            &normal_seam,
            Method::GET,
            "/v1/science/runs",
            &[],
            None,
            "/v1/research/runs",
            &[],
            None,
            "list runs",
        )
        .await
        .unwrap_err();
        let http = err
            .downcast_ref::<HttpStatusError>()
            .expect("expected typed HttpStatusError");
        assert_eq!(http.status, 403);
        assert_eq!(reqs.lock().unwrap().len(), 1);
        assert_eq!(reqs.lock().unwrap()[0].path, "/v1/science/runs");
    }

    #[test]
    fn parses_science_parity_aliases_limits_machines_jobs_and_status() {
        let cases: &[&[&str]] = &[
            &["hanzo", "programs", "--limit", "3"],
            &["hanzo", "studies", "--limit", "5"],
            &["hanzo", "study", "list", "--limit", "5"],
            &["hanzo", "hypotheses", "--limit", "4"],
            &["hanzo", "runs", "--limit", "5"],
            &["hanzo", "ledger", "--limit", "5"],
            &["hanzo", "run", "list", "--limit", "5"],
            &["hanzo", "machines"],
            &["hanzo", "machines", "--json"],
            &["hanzo", "jobs", "--active", "--limit", "10"],
            &["hanzo", "jobs", "list", "--active", "--target", "dgx", "--limit", "10", "--json"],
            &["hanzo", "jobs", "get", "job-123"],
            &["hanzo", "jobs", "get", "job-123", "--run-id", "run-456", "--namespace", "custom"],
            &["hanzo", "jobs", "cancel", "job-123", "--reason", "superseded"],
            &["hanzo", "status", "run-abc"],
            &["hanzo", "status", "job-123", "--namespace", "gpu-jobs", "--json"],
        ];
        for argv in cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse {:?}: {err}", argv);
            }
        }
    }

    #[test]
    fn apply_limit_and_tables_format_cleanly() {
        let limited = apply_limit(json!({"data": [1, 2, 3, 4]}), Some(2));
        assert_eq!(limited, json!({"data": [1, 2]}));

        let table = format_machines_table(&json!({
            "workers": [{
                "id": "dgx",
                "status": "online",
                "os": "linux",
                "arch": "arm64",
                "memory_gb": 128.0,
                "gpus": [{"name": "NVIDIA GB10"}],
                "busy": true,
                "busyReason": "training"
            }]
        }));
        assert!(table.contains("ID") && table.contains("BUSY_REASON"), "{table}");
        assert!(table.contains("dgx") && table.contains("linux/arm64"), "{table}");
        assert!(table.contains("128.0") && table.contains("NVIDIA GB10"), "{table}");
        assert!(table.contains("yes") && table.contains("training"), "{table}");

        let jobs_table = format_jobs_table(&[json!({
            "id": "job-1",
            "status": "RUNNING",
            "taskQueue": "gpu:van",
            "activityType": {"name": "research.bench"},
            "startTime": "2026-12-20T00:00:00Z"
        })]);
        assert!(jobs_table.contains("job-1") && jobs_table.contains("gpu:van"), "{jobs_table}");
    }

    #[tokio::test]
    async fn workflow_jobs_and_status_resolution_fallback_cleanly() {
        let (base_url, reqs) = spawn_mock_dispatch_server(|req| {
            let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            match (req.method.as_str(), path) {
                ("GET", "/v1/workflow/namespaces/gpu-jobs/activities") => (
                    200,
                    json!({
                        "activities": [
                            {
                                "id": "job-active",
                                "runId": "run-act-1",
                                "status": "ACTIVITY_TASK_STATE_RUNNING",
                                "taskQueue": "gpu:van",
                                "activityType": {"name": "research.bench"}
                            },
                            {
                                "id": "job-done",
                                "runId": "job-done",
                                "status": "ACTIVITY_TASK_STATE_COMPLETED",
                                "taskQueue": "gpu:dgx"
                            }
                        ]
                    }),
                ),
                ("GET", "/v1/workflow/namespaces/gpu-jobs/activities/job-active/run-act-1") => (
                    200,
                    json!({
                        "id": "job-active",
                        "runId": "run-act-1",
                        "status": "ACTIVITY_TASK_STATE_RUNNING",
                        "taskQueue": "gpu:van"
                    }),
                ),
                ("POST", "/v1/workflow/namespaces/gpu-jobs/activities/job-active/run-act-1/cancel") => (
                    200,
                    json!({"canceled": true, "status": "CANCELED"}),
                ),
                ("GET", "/v1/research/runs") if query == "id=run-1" => {
                    (200, json!({"data": [{"id": "run-1", "study": "study-1", "completion": "complete"}]}))
                }
                ("GET", "/v1/research/runs") if query == "study=study-1" => {
                    (200, json!({"data": [{"id": "run-1", "study": "study-1"}]}))
                }
                ("GET", "/v1/research/runs") => (200, json!({"data": []})),
                ("GET", "/v1/research/studies") if query == "id=study-1" => {
                    (200, json!({"data": [{"id": "study-1", "title": "Parity Study"}]}))
                }
                ("GET", "/v1/research/studies") => (200, json!({"data": []})),
                _ => (404, json!({"error": "not found"})),
            }
        })
        .await;

        let seam = Seam::for_http_test(&base_url, "test-token", None);

        // Jobs list filters active + target + limit
        let active_van = fetch_workflow_jobs(&seam, "gpu-jobs", true, Some("van"), Some(5))
            .await
            .unwrap();
        assert_eq!(active_van.len(), 1);
        assert_eq!(active_van[0]["id"], "job-active");

        // Jobs get resolves non-matching runId on 404 fallback
        let got = get_workflow_job(&seam, "gpu-jobs", "job-active", None)
            .await
            .unwrap();
        assert_eq!(got["runId"], "run-act-1");

        // Jobs cancel resolves active runId and posts reason
        let canceled = cancel_workflow_job(
            &seam,
            "gpu-jobs",
            "job-active",
            None,
            Some("duplicate"),
        )
        .await
        .unwrap();
        assert_eq!(canceled["canceled"], true);
        assert_eq!(
            reqs.lock().unwrap().last().unwrap().body["reason"],
            json!("duplicate")
        );

        // Status resolves run -> study (+ runs) -> workflow job
        let st_run = resolve_science_status(&seam, "run-1", None).await.unwrap();
        assert_eq!(st_run["kind"], "run");
        assert_eq!(st_run["run"]["id"], "run-1");

        let st_study = resolve_science_status(&seam, "study-1", None).await.unwrap();
        assert_eq!(st_study["kind"], "study");
        assert_eq!(st_study["study"]["title"], "Parity Study");
        assert_eq!(st_study["runs"].as_array().unwrap().len(), 1);

        let st_job = resolve_science_status(&seam, "job-active", Some("gpu-jobs"))
            .await
            .unwrap();
        assert_eq!(st_job["kind"], "job");
        assert_eq!(st_job["job"]["runId"], "run-act-1");

        assert!(resolve_science_status(&seam, "missing-id", None)
            .await
            .is_err());
    }
}
