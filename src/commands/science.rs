//! `hanzo science` — unified Hanzo Science CLI backed by `/v1/science`
//! with graceful fallback to `/v1/research` and `/v1/benchmark`.
//!
//! Enforces epistemic discipline client-side and server-side:
//! - Distinct `study_id` and `benchmark_id` (never conflating both from study)
//! - Explicit `StudyMode` enum (`exploratory`, `confirmatory`, `replication`, `qualification`, `monitoring`)
//! - Pre-registration of expected runs before Factory dispatch
//! - Fail-closed qualification review and public publication gates

use std::collections::{BTreeSet, HashMap};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use clap::{Args, Subcommand};
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands::product::{enc, HttpStatusError, Seam};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

pub const DEFAULT_WORKFLOW_NAMESPACE: &str = "gpu-jobs";
const FLEET_WORKERS_PATH: &str = "/v1/compute/fleet/workers";
const AGENT_TARGETS_PATH: &str = "/v1/agent/targets";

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
        /// Maximum number of programs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// List or create research studies with explicit StudyMode (`GET/POST /v1/science/studies`)
    #[command(visible_alias = "studies")]
    Study {
        #[command(subcommand)]
        action: Option<StudyAction>,
        /// Maximum number of studies to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// List or pre-register falsifiable hypotheses (`GET/POST /v1/science/hypotheses`)
    #[command(visible_alias = "hypotheses")]
    Hypothesis {
        #[command(subcommand)]
        action: Option<HypothesisAction>,
        /// Maximum number of hypotheses to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Inspect or validate the HIP-1400/Science epistemic protocol contract
    Protocol {
        #[command(subcommand)]
        action: Option<ProtocolAction>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// List, record, or Factory-dispatch benchmark runs (`GET/POST /v1/science/runs`)
    #[command(visible_alias = "runs")]
    Run {
        #[command(subcommand)]
        action: Option<RunAction>,
        /// Maximum number of runs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Discover linked compute machines (`hanzod` / `hanzo link` fleet workers & targets)
    #[command(visible_alias = "machine")]
    Machines {
        /// Filter by worker capability (e.g. `research.bench`, `hanzod.run`)
        #[arg(long)]
        capability: Option<String>,
        /// Filter by execution backend (`CUDA`, `METAL`, `ROCM`, `VULKAN`, `CPU`)
        #[arg(long)]
        backend: Option<String>,
        /// Include offline machines
        #[arg(long)]
        include_offline: bool,
        /// Exclude currently busy machines
        #[arg(long)]
        exclude_busy: bool,
        /// Maximum number of machines to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Inspect and cancel queued or running Science jobs (`hanzoai/tasks`, defaults to `list`)
    #[command(visible_alias = "job")]
    Jobs {
        #[command(subcommand)]
        action: Option<JobsAction>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Show only non-terminal (queued/running) jobs
        #[arg(long)]
        active: bool,
        /// Filter by target machine ID (e.g. `dgx`, `evo`)
        #[arg(long, alias = "gpu")]
        target: Option<String>,
        /// Maximum number of jobs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Show status for any Science run, study, or job ID (resolves run -> study -> job)
    Status {
        /// Run ID, study ID, or workflow job/activity ID
        id: String,
        /// Workflow namespace checked when falling back to job lookup (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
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
pub enum ProgramAction {
    /// List canonical and org research programs
    #[command(visible_alias = "ls")]
    List {
        /// Maximum number of programs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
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
        /// Maximum number of studies to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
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
        /// Maximum number of hypotheses to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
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
        /// Maximum number of runs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Pre-register, record, or Factory-dispatch a benchmark run
    Create(Box<RunCreateArgs>),
}

#[derive(Subcommand, Debug, Clone)]
pub enum JobsAction {
    /// List queued and running jobs (`GET /v1/workflow/namespaces/<ns>/activities`)
    #[command(visible_alias = "ls")]
    List {
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Show only non-terminal (queued/running) jobs
        #[arg(long)]
        active: bool,
        /// Filter by target machine ID (e.g. `dgx`, `evo`)
        #[arg(long, alias = "gpu")]
        target: Option<String>,
        /// Maximum number of jobs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Inspect one job's live status and result
    #[command(visible_alias = "describe", visible_alias = "show")]
    Get {
        /// Job / activity ID
        id: String,
        /// Optional workflow run ID (resolved from queue or defaulted to `id` when omitted)
        #[arg(long = "run-id")]
        run_id: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running job
    Cancel {
        /// Job / activity or dispatch ID to cancel
        id: String,
        /// Optional workflow run ID (resolved from queue or defaulted to `id` when omitted)
        #[arg(long = "run-id")]
        run_id: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Audit reason recorded on cancellation
        #[arg(long)]
        reason: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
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

fn apply_limit(mut val: Value, limit: Option<u64>) -> Value {
    let Some(max) = limit.map(|n| n as usize) else {
        return val;
    };
    if let Some(arr) = val.as_array_mut() {
        arr.truncate(max);
        return val;
    }
    if let Some(obj) = val.as_object_mut() {
        for key in [
            "data",
            "items",
            "runs",
            "studies",
            "programs",
            "hypotheses",
            "activities",
            "jobs",
            "machines",
            "workers",
        ] {
            if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                arr.truncate(max);
                break;
            }
        }
    }
    val
}

fn push_limit(query: &mut Vec<(String, String)>, limit: Option<u64>) {
    if let Some(n) = limit {
        query.push(("limit".to_string(), n.to_string()));
    }
}

pub fn validate_workflow_name<'a>(raw: &'a str, label: &str) -> Result<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.starts_with(':')
        || trimmed.contains('/')
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        bail!("invalid {label} {raw:?}");
    }
    Ok(trimmed)
}

fn is_auth_error(err: &anyhow::Error) -> bool {
    if err
        .downcast_ref::<HttpStatusError>()
        .is_some_and(|e| matches!(e.status, 401 | 403))
    {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("not signed in") || msg.contains("sign in again") || msg.contains("hanzo auth login")
}

fn json_str<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
}

fn first_non_empty<'a>(fields: &[&'a str]) -> &'a str {
    fields
        .iter()
        .copied()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn rows_from_envelope(body: &Value, key: &str) -> Vec<Value> {
    let primary = body.as_array().or_else(|| body.get(key).and_then(Value::as_array));
    primary
        .filter(|a| !a.is_empty())
        .or_else(|| body.get("data").and_then(Value::as_array))
        .or(primary)
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
        .cloned()
        .collect()
}

fn extract_busy(row: &Value) -> Option<(bool, String)> {
    let reason = first_non_empty(&[
        json_str(row, "busyReason"),
        json_str(row, "busy_reason"),
        json_str(row, "lastBusyReason"),
    ]);
    if let Some(flag) = row.get("busy").and_then(Value::as_bool) {
        return Some((flag, reason.to_owned()));
    }
    if let Some(n) = row.get("running").and_then(Value::as_u64).filter(|n| *n > 0) {
        let msg = if reason.is_empty() {
            format!("active_sessions:{n}")
        } else {
            reason.to_owned()
        };
        return Some((true, msg));
    }
    let status = first_non_empty(&[json_str(row, "status"), json_str(row, "state")]);
    (status.eq_ignore_ascii_case("busy") || !reason.is_empty()).then(|| (true, reason.to_owned()))
}

fn extract_presence_busy(row: &Value) -> Option<(bool, String)> {
    [
        Some(row),
        row.get("input"),
        row.get("details"),
        row.get("result"),
    ]
    .into_iter()
    .flatten()
    .find_map(extract_busy)
}

fn parse_mem_bytes(s: &str) -> u64 {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let num_end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    if num_end == 0 {
        return 0;
    }
    let Ok(num) = trimmed[..num_end].parse::<f64>() else {
        return 0;
    };
    if !num.is_finite() || num < 0.0 {
        return 0;
    }
    let unit = trimmed[num_end..].trim().to_ascii_lowercase();
    let mult: u64 = match unit.as_str() {
        "" => 1,
        "kib" | "kb" | "k" => 1 << 10,
        "mib" | "mb" | "m" => 1 << 20,
        "gib" | "gb" | "g" => 1 << 30,
        "tib" | "tb" | "t" => 1 << 40,
        _ => return 0,
    };
    (num * mult as f64) as u64
}

fn parse_mem_value(value: Option<&Value>) -> u64 {
    let Some(v) = value else {
        return 0;
    };
    v.as_u64()
        .or_else(|| v.as_f64().filter(|x| x.is_finite() && *x >= 0.0).map(|x| x as u64))
        .unwrap_or_else(|| parse_mem_bytes(v.as_str().unwrap_or_default()))
}

fn is_mem_unit(unit: &str) -> bool {
    matches!(
        unit.to_ascii_lowercase().as_str(),
        "k" | "kb" | "kib" | "m" | "mb" | "mib" | "g" | "gb" | "gib" | "t" | "tb" | "tib"
    )
}

fn parse_capacity_hint(capacity: &str) -> (u64, u64) {
    let tokens: Vec<&str> = capacity
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | ',' | '|'))
        .filter(|s| !s.is_empty())
        .collect();
    let mut cpus = 0u64;
    let mut mem = 0u64;
    for (idx, tok) in tokens.iter().enumerate() {
        let lower = tok.to_ascii_lowercase();
        if cpus == 0 {
            for suffix in ["vcpus", "vcpu", "cpus", "cpu", "cores", "core"] {
                if let Some(prefix) = lower.strip_suffix(suffix) {
                    if let Ok(n) = prefix.parse::<u64>() {
                        cpus = n;
                        break;
                    }
                }
            }
            if cpus == 0 {
                if let (Ok(n), Some(next)) = (tok.parse::<u64>(), tokens.get(idx + 1)) {
                    let nl = next.to_ascii_lowercase();
                    if matches!(nl.as_str(), "vcpu" | "vcpus" | "cpu" | "cpus" | "core" | "cores") {
                        cpus = n;
                    }
                }
            }
        }
        if mem == 0 {
            let num_end = tok
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(tok.len());
            if num_end > 0 && num_end < tok.len() && is_mem_unit(&tok[num_end..]) {
                mem = parse_mem_bytes(tok);
            } else if num_end == tok.len() {
                if let Some(next) = tokens.get(idx + 1).filter(|u| is_mem_unit(u)) {
                    mem = parse_mem_bytes(&format!("{tok} {next}"));
                }
            }
        }
    }
    (cpus, mem)
}

fn infer_machine_backends(row: &Value) -> Vec<String> {
    let mut found: BTreeSet<String> = row
        .get("backends")
        .map(string_list)
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.to_ascii_uppercase())
        .collect();
    found.insert("CPU".to_owned());
    let spec = row.get("spec").unwrap_or(&Value::Null);
    let os = first_non_empty(&[json_str(row, "os"), json_str(spec, "os")]).to_ascii_lowercase();
    let caps = row
        .get("capabilities")
        .map(string_list)
        .unwrap_or_default()
        .join(" ");
    let hint = [
        caps.as_str(),
        json_str(row, "capacity"),
        json_str(row, "label"),
        json_str(row, "cpuModel"),
    ]
    .join(" ")
    .to_ascii_lowercase();
    let gpu = [row.get("gpus"), spec.get("gpus")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .find(|arr| !arr.is_empty())
        .into_iter()
        .flatten()
        .flat_map(|g| [json_str(g, "name"), json_str(g, "arch"), json_str(g, "vendor")])
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let has = |s: &str, keys: &[&str]| keys.iter().any(|key| s.contains(*key));
    let cuda = [
        "cuda", "nvidia", "gb10", "gh200", "h100", "h200", "a100", "b200", "rtx",
    ];
    if has(&hint, &cuda) || has(&gpu, &cuda) || has(&gpu, &["geforce", "tesla", "sm_"]) {
        found.insert("CUDA".to_owned());
    }
    if matches!(os.as_str(), "darwin" | "macos" | "ios")
        || has(
            &hint,
            &[
                "metal",
                "apple m1",
                "apple m2",
                "apple m3",
                "apple m4",
                "m1 max",
                "m4 max",
            ],
        )
        || has(&gpu, &["apple", "metal", "m1", "m2", "m3", "m4"])
    {
        found.insert("METAL".to_owned());
    }
    if has(
        &hint,
        &[
            "rocm",
            "hip",
            "strix",
            "gfx11",
            "radeon",
            "instinct",
            "ryzen ai max",
        ],
    ) || has(
        &gpu,
        &[
            "amd", "radeon", "instinct", "rocm", "gfx", "mi2", "mi3", "strix",
        ],
    ) {
        found.insert("ROCM".to_owned());
    }
    if has(
        &hint,
        &["vulkan", "strix", "gfx11", "radeon", "ryzen ai max"],
    ) || has(&gpu, &["vulkan", "radeon", "gfx", "strix"])
    {
        found.insert("VULKAN".to_owned());
    }
    let mut result = Vec::with_capacity(found.len());
    for preferred in ["CUDA", "ROCM", "METAL", "VULKAN", "CPU"] {
        if found.remove(preferred) {
            result.push(preferred.to_owned());
        }
    }
    result.extend(found);
    result
}

#[derive(Debug, Clone, Default)]
pub struct MachineFilter {
    pub capability: Option<String>,
    pub backend: Option<String>,
    pub include_offline: bool,
    pub exclude_busy: bool,
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LinkedMachine {
    pub id: String,
    pub hostname: String,
    pub status: String,
    pub os: String,
    pub arch: String,
    pub cpus: u64,
    pub memory_bytes: u64,
    pub memory_gb: f64,
    pub capacity: String,
    pub gpus: Vec<Value>,
    pub capabilities: Vec<String>,
    pub backends: Vec<String>,
    pub job_queue: String,
    pub task_queue: String,
    pub busy: bool,
    pub busy_reason: String,
}

impl LinkedMachine {
    fn from_row(row: &Value, is_target: bool) -> Option<Self> {
        let label = json_str(row, "label");
        let raw_id = json_str(row, "id");
        let host = json_str(row, "host");
        let hostname = json_str(row, "hostname");
        let id = if !is_target {
            first_non_empty(&[raw_id, hostname])
        } else if !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            label
        } else {
            first_non_empty(&[host, hostname, raw_id, label])
        };
        if id.is_empty() {
            return None;
        }
        let spec = if is_target {
            row.get("spec").unwrap_or(&Value::Null)
        } else {
            row
        };
        let capacity = json_str(row, "capacity");
        let (cap_cpu, cap_mem) = if is_target {
            parse_capacity_hint(capacity)
        } else {
            (0, 0)
        };
        let cpus = [spec.get("cpus"), row.get("cpus")]
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .find(|&n| n > 0)
            .unwrap_or(cap_cpu);
        let extract_gpus = |src: &Value| -> Vec<Value> {
            src.get("gpus")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|v| v.is_object())
                .cloned()
                .collect()
        };
        let mut devices = extract_gpus(spec);
        if is_target && devices.is_empty() {
            devices = extract_gpus(row);
        }
        let mut mem = parse_mem_value(spec.get("memory"));
        if mem == 0 {
            mem = cap_mem;
        }
        if mem == 0 {
            mem = devices
                .iter()
                .map(|g| parse_mem_value(g.get("memoryTotal")))
                .max()
                .unwrap_or_default();
        }
        let mut capabilities = row.get("capabilities").map(string_list).unwrap_or_default();
        if is_target && capabilities.is_empty() {
            capabilities = ["research.bench", "research.tick", "hanzod.run"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        }
        let mut queue = format!("gpu:{id}");
        if !is_target {
            let advertised = first_non_empty(&[json_str(row, "jobQueue"), json_str(row, "taskQueue")]);
            if !advertised.is_empty() {
                queue = advertised.to_owned();
            }
        }
        let (busy, busy_reason) = extract_busy(row).unwrap_or_default();
        Some(Self {
            id: id.to_owned(),
            hostname: first_non_empty(&[if is_target { host } else { hostname }, id]).to_owned(),
            status: first_non_empty(&[
                json_str(row, "status"),
                if is_target { "offline" } else { "unknown" },
            ])
            .to_owned(),
            os: first_non_empty(&[json_str(spec, "os"), json_str(row, "os")]).to_owned(),
            arch: first_non_empty(&[json_str(spec, "arch"), json_str(row, "arch")]).to_owned(),
            cpus,
            memory_bytes: mem,
            memory_gb: ((mem as f64 / 1_073_741_824.0) * 100.0).round() / 100.0,
            capacity: capacity.to_owned(),
            gpus: devices,
            capabilities,
            backends: infer_machine_backends(row),
            task_queue: queue.clone(),
            job_queue: queue,
            busy,
            busy_reason,
        })
    }

    fn supplement(&mut self, other: Self) {
        if self.capacity.is_empty() {
            self.capacity = other.capacity;
        }
        if self.cpus == 0 {
            self.cpus = other.cpus;
        }
        if self.memory_bytes == 0 {
            self.memory_bytes = other.memory_bytes;
            self.memory_gb = other.memory_gb;
        }
        if self.gpus.is_empty() {
            self.gpus = other.gpus;
        }
        for b in other.backends {
            if !self.backends.contains(&b) {
                self.backends.push(b);
            }
        }
        if !self.busy && other.busy {
            self.busy = true;
            self.busy_reason = other.busy_reason;
        }
    }

    fn matches(&self, filter: &MachineFilter) -> bool {
        let online = matches!(
            self.status.to_ascii_lowercase().as_str(),
            "online" | "ready" | "idle" | "busy" | "running" | "active"
        );
        if !online && !filter.include_offline {
            return false;
        }
        if self.busy && filter.exclude_busy {
            return false;
        }
        if let Some(b) = filter
            .backend
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !self.backends.iter().any(|s| s.eq_ignore_ascii_case(b)) {
                return false;
            }
        }
        if let Some(c) = filter
            .capability
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !self.capabilities.iter().any(|s| s.eq_ignore_ascii_case(c)) {
                return false;
            }
        }
        true
    }
}

pub fn discover_machines(
    workers: &[Value],
    targets: &[Value],
    filter: &MachineFilter,
) -> Vec<LinkedMachine> {
    let mut machines: Vec<LinkedMachine> = Vec::new();
    let mut aliases: HashMap<String, usize> = HashMap::new();
    for (is_target, rows) in [(false, workers), (true, targets)] {
        for row in rows {
            let Some(m) = LinkedMachine::from_row(row, is_target) else {
                continue;
            };
            let id = m.id.to_ascii_lowercase();
            let host = m.hostname.to_ascii_lowercase();
            let raw = json_str(row, "id").to_ascii_lowercase();
            if is_target {
                if let Some(&idx) = aliases
                    .get(&id)
                    .or_else(|| aliases.get(&host))
                    .or_else(|| aliases.get(&raw))
                {
                    machines[idx].supplement(m);
                    continue;
                }
            }
            let idx = aliases
                .get(&id)
                .copied()
                .filter(|&i| machines[i].id.eq_ignore_ascii_case(&id))
                .unwrap_or(machines.len());
            if !is_target {
                if let Some(short) = id.strip_suffix("-hanzod") {
                    aliases.insert(short.to_owned(), idx);
                }
            } else if !raw.is_empty() {
                aliases.insert(raw, idx);
            }
            aliases.insert(id, idx);
            aliases.insert(host, idx);
            if idx == machines.len() {
                machines.push(m);
            } else {
                machines[idx] = m;
            }
        }
    }
    machines.retain(|m| m.matches(filter));
    if let Some(max) = filter.limit {
        machines.truncate(max as usize);
    }
    machines
}

pub(crate) async fn list_machines(seam: &Seam, filter: &MachineFilter) -> Result<Value> {
    let (fleet_res, targets_res) = tokio::join!(
        seam.send_json(
            Method::GET,
            FLEET_WORKERS_PATH,
            &[],
            None,
            "list fleet workers",
        ),
        seam.send_json(
            Method::GET,
            AGENT_TARGETS_PATH,
            &[],
            None,
            "list agent targets",
        ),
    );
    let mut unavailable: Vec<&str> = Vec::new();
    for (source, res) in [("workers", &fleet_res), ("targets", &targets_res)] {
        if let Err(err) = res {
            if is_auth_error(err) {
                return Err(anyhow::anyhow!("{err:#}"));
            }
            unavailable.push(source);
        }
    }
    if let (Err(e1), Err(_)) = (&fleet_res, &targets_res) {
        return Err(anyhow::anyhow!("{e1:#}"));
    }

    let mut workers = fleet_res
        .map(|v| rows_from_envelope(&v, "workers"))
        .unwrap_or_default();
    let targets = targets_res
        .map(|v| rows_from_envelope(&v, "targets"))
        .unwrap_or_default();

    for row in &mut workers {
        if extract_busy(row).is_some() {
            continue;
        }
        let id = first_non_empty(&[json_str(row, "id"), json_str(row, "hostname")]);
        if validate_workflow_name(id, "worker id").is_err() {
            continue;
        }
        let probe = format!(
            "/v1/workflow/namespaces/fleet/activities/{}/{}",
            enc(id),
            enc(id)
        );
        if let Ok(body) = seam
            .send_json(Method::GET, &probe, &[], None, "probe worker presence")
            .await
        {
            if let Some((flag, reason)) = extract_presence_busy(&body) {
                row["busy"] = json!(flag);
                row["busyReason"] = json!(reason);
            }
        }
    }

    let machines = discover_machines(&workers, &targets, filter);
    let mut out = json!({
        "data": machines,
        "count": machines.len(),
    });
    if !unavailable.is_empty() {
        out["unavailable"] = json!(unavailable);
    }
    Ok(out)
}

fn is_terminal_activity_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_uppercase().as_str(),
        "ACTIVITY_TASK_STATE_COMPLETED"
            | "ACTIVITY_TASK_STATE_FAILED"
            | "ACTIVITY_TASK_STATE_CANCELED"
            | "ACTIVITY_TASK_STATE_TIMED_OUT"
            | "COMPLETED"
            | "FAILED"
            | "CANCELED"
            | "CANCELLED"
            | "TIMED_OUT"
    )
}

fn resolve_target_queue(target: &str) -> Option<String> {
    let cleaned = target.trim();
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("any") || cleaned == "gpu-jobs" {
        return None;
    }
    if cleaned.starts_with("gpu:") {
        Some(cleaned.to_owned())
    } else {
        Some(format!("gpu:{cleaned}"))
    }
}

fn normalize_activity(mut val: Value, fallback_id: Option<&str>) -> Value {
    if !val.is_object() {
        val = json!({});
    }
    let exec_wf = val
        .get("execution")
        .and_then(|e| e.get("workflowId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let exec_run = val
        .get("execution")
        .and_then(|e| e.get("runId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let aid = first_non_empty(&[
        exec_wf.as_str(),
        json_str(&val, "activityId"),
        json_str(&val, "id"),
        fallback_id.unwrap_or_default(),
    ])
    .to_owned();
    let rid = first_non_empty(&[
        exec_run.as_str(),
        json_str(&val, "runId"),
        json_str(&val, "run_id"),
        aid.as_str(),
    ])
    .to_owned();
    let state = first_non_empty(&[json_str(&val, "status"), json_str(&val, "state")]).to_owned();

    if let Some(map) = val.as_object_mut() {
        if !aid.is_empty() {
            map.entry("id").or_insert_with(|| json!(aid));
            map.entry("activityId").or_insert_with(|| json!(aid));
        }
        if !rid.is_empty() {
            map.entry("runId").or_insert_with(|| json!(rid));
        }
        if !state.is_empty() {
            map.entry("status").or_insert_with(|| json!(state));
            map.entry("state").or_insert_with(|| json!(state));
        }
    }
    val
}

pub(crate) async fn list_workflow_jobs(
    seam: &Seam,
    namespace: &str,
    active_only: bool,
    target: Option<&str>,
    limit: Option<u64>,
) -> Result<Value> {
    let ns = validate_workflow_name(namespace, "namespace")?;
    let path = format!("/v1/workflow/namespaces/{}/activities", enc(ns));
    let want_queue = target.and_then(resolve_target_queue);
    let page_size = if active_only || want_queue.is_some() {
        100
    } else {
        limit.map(|n| n.min(100)).unwrap_or(50)
    };
    let q = encode_query(&[("pageSize".to_string(), page_size.to_string())]);
    let resp = seam
        .send_json(Method::GET, &path, &q, None, "list science workflow jobs")
        .await?;
    let mut rows: Vec<Value> = rows_from_envelope(&resp, "activities")
        .into_iter()
        .map(|row| normalize_activity(row, None))
        .filter(|row| {
            if active_only {
                let st = first_non_empty(&[json_str(row, "status"), json_str(row, "state")]);
                if is_terminal_activity_state(st) {
                    return false;
                }
            }
            if let Some(ref queue) = want_queue {
                let tq = first_non_empty(&[json_str(row, "taskQueue"), json_str(row, "task_queue")]);
                let tm = row
                    .get("input")
                    .map(|i| json_str(i, "target_machine"))
                    .unwrap_or_default();
                let short = queue.strip_prefix("gpu:").unwrap_or(queue);
                if !tq.eq_ignore_ascii_case(queue) && !tm.eq_ignore_ascii_case(short) {
                    return false;
                }
            }
            true
        })
        .collect();
    if let Some(max) = limit {
        rows.truncate(max as usize);
    }
    Ok(json!({
        "namespace": ns,
        "data": rows,
        "count": rows.len(),
    }))
}

async fn resolve_workflow_run_id(seam: &Seam, ns: &str, id: &str) -> Option<String> {
    let list = list_workflow_jobs(seam, ns, false, None, Some(100)).await.ok()?;
    let rows = list.get("data").and_then(Value::as_array)?;
    for row in rows {
        let matched = ["id", "activityId", "activity_id"]
            .into_iter()
            .any(|k| json_str(row, k) == id);
        if matched {
            let rid = first_non_empty(&[json_str(row, "runId"), json_str(row, "run_id")]);
            if !rid.is_empty() {
                return Some(rid.to_owned());
            }
        }
    }
    None
}

pub(crate) async fn get_workflow_job(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run_id: Option<&str>,
) -> Result<Value> {
    let ns = validate_workflow_name(namespace, "namespace")?;
    let aid = validate_workflow_name(id, "job id")?;
    if let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
        let rid = validate_workflow_name(rid, "run id")?;
        let path = format!(
            "/v1/workflow/namespaces/{}/activities/{}/{}",
            enc(ns),
            enc(aid),
            enc(rid)
        );
        let body = seam
            .send_json(Method::GET, &path, &[], None, "get science workflow job")
            .await?;
        return Ok(normalize_activity(body, Some(aid)));
    }

    let direct = format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}",
        enc(ns),
        enc(aid),
        enc(aid)
    );
    match seam
        .send_json(Method::GET, &direct, &[], None, "get science workflow job")
        .await
    {
        Ok(body) => Ok(normalize_activity(body, Some(aid))),
        Err(err) if is_science_unavailable_error(&err) => {
            if let Some(resolved_rid) = resolve_workflow_run_id(seam, ns, aid).await {
                if resolved_rid != aid {
                    let path = format!(
                        "/v1/workflow/namespaces/{}/activities/{}/{}",
                        enc(ns),
                        enc(aid),
                        enc(&resolved_rid)
                    );
                    let body = seam
                        .send_json(Method::GET, &path, &[], None, "get science workflow job")
                        .await?;
                    return Ok(normalize_activity(body, Some(aid)));
                }
            }
            Err(err)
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
    let live_token = seam.current_token()?;
    if confined_science_route(&live_token, "/v1/research/dispatch") {
        return cancel_research_dispatch(seam, aid).await;
    }

    let resolved_rid = match run_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => validate_workflow_name(r, "run id")?.to_owned(),
        None => resolve_workflow_run_id(seam, ns, aid)
            .await
            .unwrap_or_else(|| aid.to_owned()),
    };
    let path = format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}/cancel",
        enc(ns),
        enc(aid),
        enc(&resolved_rid)
    );
    let cancel_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cancelled via hanzo cli");
    match seam
        .send_json(
            Method::POST,
            &path,
            &[],
            Some(json!({ "reason": cancel_reason })),
            "cancel science workflow job",
        )
        .await
    {
        Ok(mut val) => {
            if let Some(map) = val.as_object_mut() {
                map.entry("id").or_insert_with(|| json!(aid));
                map.entry("runId").or_insert_with(|| json!(resolved_rid));
                map.entry("canceled").or_insert_with(|| json!(true));
            }
            Ok(val)
        }
        Err(err) if is_science_unavailable_error(&err) => cancel_research_dispatch(seam, aid).await,
        Err(err) => Err(err),
    }
}

fn item_matches_id(item: &Value, id: &str) -> bool {
    ["id", "run_id", "study_id", "activityId", "activity_id"]
        .into_iter()
        .any(|k| json_str(item, k) == id)
}

pub fn extract_matching_item(val: &Value, id: &str, keys: &[&str]) -> Option<Value> {
    if let Some(arr) = val.as_array() {
        return arr.iter().find(|item| item_matches_id(item, id)).cloned();
    }
    if let Some(obj) = val.as_object() {
        for key in keys {
            if let Some(nested) = obj.get(*key) {
                if let Some(arr) = nested.as_array() {
                    if let Some(found) = arr.iter().find(|item| item_matches_id(item, id)) {
                        return Some(found.clone());
                    }
                } else if nested.is_object() && item_matches_id(nested, id) {
                    return Some(nested.clone());
                }
            }
        }
        if item_matches_id(val, id) {
            return Some(val.clone());
        }
    }
    None
}

/// Resolve status for any Science identifier in order: run -> study -> job.
pub(crate) async fn resolve_science_status(
    seam: &Seam,
    id: &str,
    namespace: &str,
) -> Result<Value> {
    let target = id.trim();
    if target.is_empty() {
        bail!("status requires a non-empty run, study, or job ID");
    }
    let id_q = vec![("id".to_string(), target.to_owned())];

    // 1. Run
    match send_with_fallback(
        seam,
        Method::GET,
        "/v1/science/runs",
        &id_q,
        None,
        "/v1/research/runs",
        &id_q,
        None,
        "lookup science run status",
    )
    .await
    {
        Ok(val) => {
            if let Some(item) = extract_matching_item(&val, target, &["data", "runs"]) {
                return Ok(json!({
                    "kind": "run",
                    "id": target,
                    "data": item,
                }));
            }
        }
        Err(err) if is_science_unavailable_error(&err) => {}
        Err(err) => return Err(err),
    }

    // 2. Study
    match send_with_fallback(
        seam,
        Method::GET,
        "/v1/science/studies",
        &id_q,
        None,
        "/v1/research/studies",
        &id_q,
        None,
        "lookup science study status",
    )
    .await
    {
        Ok(val) => {
            if let Some(item) = extract_matching_item(&val, target, &["data", "studies"]) {
                return Ok(json!({
                    "kind": "study",
                    "id": target,
                    "data": item,
                }));
            }
        }
        Err(err) if is_science_unavailable_error(&err) => {}
        Err(err) => return Err(err),
    }

    // 3. Job (workflow activity)
    let live_token = seam.current_token()?;
    if !confined_science_route(&live_token, "/v1/research")
        && validate_workflow_name(target, "job id").is_ok()
    {
        match get_workflow_job(seam, namespace, target, None).await {
            Ok(job) => {
                return Ok(json!({
                    "kind": "job",
                    "id": target,
                    "namespace": namespace,
                    "data": job,
                }));
            }
            Err(err) if is_science_unavailable_error(&err) => {}
            Err(err) => return Err(err),
        }
    }

    bail!(
        "no science run, study, or job found with id {target:?} (checked runs, studies, and workflow namespace {namespace:?})"
    )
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
                    let mut q = Vec::new();
                    push_limit(&mut q, limit);
                    let val = match seam
                        .send_json(
                            Method::GET,
                            "/v1/science/programs",
                            &encode_query(&q),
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
                    let mut q = Vec::new();
                    push_limit(&mut q, eff_limit);
                    let val = match seam
                        .send_json(
                            Method::GET,
                            "/v1/science/programs",
                            &encode_query(&q),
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
                    push_limit(&mut q, limit);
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
                    push_limit(&mut q, eff_limit);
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
                    push_limit(&mut q, limit);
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
                    push_limit(&mut q, eff_limit);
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
                    push_limit(&mut q, limit);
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
                    push_limit(&mut q, eff_limit);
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
        Some(ScienceCommand::Machines {
            capability,
            backend,
            include_offline,
            exclude_busy,
            limit,
            json,
        }) => {
            let filter = MachineFilter {
                capability,
                backend,
                include_offline,
                exclude_busy,
                limit,
            };
            let val = list_machines(&seam, &filter).await?;
            emit(&val, json || default_json)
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
                    let ns = namespace.as_deref().unwrap_or(DEFAULT_WORKFLOW_NAMESPACE);
                    let val =
                        list_workflow_jobs(&seam, ns, active, target.as_deref(), limit).await?;
                    emit(&val, as_json)
                }
                Some(JobsAction::List {
                    namespace: sub_ns,
                    active: sub_active,
                    target: sub_target,
                    limit: sub_limit,
                    json: j,
                }) => {
                    let ns = sub_ns
                        .as_deref()
                        .or(namespace.as_deref())
                        .unwrap_or(DEFAULT_WORKFLOW_NAMESPACE);
                    let eff_target = sub_target.or(target);
                    let eff_limit = sub_limit.or(limit);
                    let val = list_workflow_jobs(
                        &seam,
                        ns,
                        active || sub_active,
                        eff_target.as_deref(),
                        eff_limit,
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobsAction::Get {
                    id,
                    run_id,
                    namespace: sub_ns,
                    json: j,
                }) => {
                    let ns = sub_ns
                        .as_deref()
                        .or(namespace.as_deref())
                        .unwrap_or(DEFAULT_WORKFLOW_NAMESPACE);
                    let val = get_workflow_job(&seam, ns, &id, run_id.as_deref()).await?;
                    emit(&val, as_json || j)
                }
                Some(JobsAction::Cancel {
                    id,
                    run_id,
                    namespace: sub_ns,
                    reason,
                    json: j,
                }) => {
                    let ns = sub_ns
                        .as_deref()
                        .or(namespace.as_deref())
                        .unwrap_or(DEFAULT_WORKFLOW_NAMESPACE);
                    let val =
                        cancel_workflow_job(&seam, ns, &id, run_id.as_deref(), reason.as_deref())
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
            let ns = namespace.as_deref().unwrap_or(DEFAULT_WORKFLOW_NAMESPACE);
            let val = resolve_science_status(&seam, &id, ns).await?;
            emit(&val, json || default_json)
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
    fn parses_science_parity_aliases_machines_jobs_status_and_limits() {
        let cases: &[&[&str]] = &[
            &["hanzo", "programs", "--limit", "5", "--json"],
            &["hanzo", "program", "list", "--limit", "5", "--json"],
            &["hanzo", "studies", "--limit", "10", "--json"],
            &["hanzo", "study", "list", "--program", "zen", "--limit", "3", "--json"],
            &["hanzo", "hypotheses", "--limit", "4", "--json"],
            &["hanzo", "hypothesis", "list", "--limit", "4", "--json"],
            &["hanzo", "runs", "--limit", "15", "--json"],
            &["hanzo", "run", "list", "--study", "s1", "--limit", "15", "--json"],
            &["hanzo", "machines", "--backend", "CUDA", "--exclude-busy", "--limit", "2", "--json"],
            &["hanzo", "machines", "--include-offline", "--capability", "research.bench"],
            &["hanzo", "jobs"],
            &["hanzo", "jobs", "--active", "--target", "dgx", "--limit", "10", "--json"],
            &["hanzo", "jobs", "list", "--namespace", "gpu-jobs", "--limit", "5", "--json"],
            &["hanzo", "jobs", "get", "job-123", "--json"],
            &["hanzo", "jobs", "get", "job-123", "--run-id", "run-456", "--namespace", "gpu-jobs"],
            &["hanzo", "jobs", "cancel", "job-123", "--reason", "superseded", "--json"],
            &["hanzo", "status", "run-123", "--json"],
            &["hanzo", "status", "job-123", "--namespace", "gpu-jobs", "--json"],
        ];
        for argv in cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse {:?}: {err}", argv);
            }
        }

        // --limit 0 must fail closed at parse time everywhere
        for bad in [
            ["hanzo", "programs", "--limit", "0"].as_slice(),
            ["hanzo", "studies", "--limit", "0"].as_slice(),
            ["hanzo", "hypotheses", "--limit", "0"].as_slice(),
            ["hanzo", "runs", "--limit", "0"].as_slice(),
            ["hanzo", "jobs", "--limit", "0"].as_slice(),
            ["hanzo", "machines", "--limit", "0"].as_slice(),
        ] {
            assert!(
                TestCli::try_parse_from(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn apply_limit_and_discover_machines_enforce_bounds_and_merges() {
        let limited = apply_limit(json!({"data": [1, 2, 3, 4]}), Some(2));
        assert_eq!(limited, json!({"data": [1, 2]}));

        let bare = apply_limit(json!([1, 2, 3]), Some(1));
        assert_eq!(bare, json!([1]));

        let workers = [json!({
            "id": "dgx-hanzod",
            "hostname": "dgx",
            "status": "online",
            "jobQueue": "gpu:dgx",
            "capabilities": ["research.bench"],
            "busy": false
        })];
        let targets = [
            json!({
                "label": "DGX",
                "id": "t1",
                "capacity": "20 vCPU / 128G",
                "spec": {"gpus": [{"name": "NVIDIA GB10"}]}
            }),
            json!({
                "label": "evo",
                "status": "ready",
                "spec": {"gpus": [{"name": "AMD gfx1151", "memoryTotal": "104448 MiB"}]}
            }),
        ];
        let all = discover_machines(&workers, &targets, &MachineFilter::default());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "dgx-hanzod");
        assert_eq!(all[0].cpus, 20);
        assert_eq!(all[0].memory_gb, 128.0);
        assert!(all[0].backends.contains(&"CUDA".to_string()));
        assert_eq!(all[1].id, "evo");
        assert!(all[1].backends.contains(&"ROCM".to_string()));

        let cuda_only = discover_machines(
            &workers,
            &targets,
            &MachineFilter {
                backend: Some("cuda".into()),
                limit: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(cuda_only.len(), 1);
        assert_eq!(cuda_only[0].id, "dgx-hanzod");
    }

    #[tokio::test]
    async fn science_status_resolves_run_then_study_then_job_and_jobs_machines_work() {
        let (base_url, reqs) = spawn_mock_dispatch_server(|req| {
            let (path, query) = req.path.split_once('?').unwrap_or((req.path.as_str(), ""));
            match (req.method.as_str(), path) {
                ("GET", "/v1/science/runs") if query == "id=run-1" => {
                    (200, json!({"data": [{"id": "run-1", "status": "complete"}]}))
                }
                ("GET", "/v1/science/runs") => (200, json!({"data": []})),
                ("GET", "/v1/science/studies") if query == "id=study-1" => {
                    (200, json!({"data": [{"id": "study-1", "title": "Zen Study"}]}))
                }
                ("GET", "/v1/science/studies") => (200, json!({"data": []})),
                ("GET", "/v1/workflow/namespaces/gpu-jobs/activities") => (
                    200,
                    json!({
                        "activities": [
                            {
                                "activityId": "job-1",
                                "runId": "run-sched-9",
                                "taskQueue": "gpu:dgx",
                                "status": "ACTIVITY_TASK_STATE_RUNNING"
                            },
                            {
                                "activityId": "job-done",
                                "runId": "job-done",
                                "taskQueue": "gpu:evo",
                                "status": "ACTIVITY_TASK_STATE_COMPLETED"
                            }
                        ]
                    }),
                ),
                ("GET", "/v1/workflow/namespaces/gpu-jobs/activities/job-1/run-sched-9") => (
                    200,
                    json!({
                        "activityId": "job-1",
                        "runId": "run-sched-9",
                        "status": "ACTIVITY_TASK_STATE_RUNNING"
                    }),
                ),
                (
                    "POST",
                    "/v1/workflow/namespaces/gpu-jobs/activities/job-1/run-sched-9/cancel",
                ) => (200, json!({"status": "ACTIVITY_TASK_STATE_CANCELED"})),
                ("POST", "/v1/research/dispatch/disp-77/cancel") => {
                    (200, json!({"id": "disp-77", "status": "cancelled"}))
                }
                ("GET", "/v1/compute/fleet/workers") => (
                    200,
                    json!({
                        "workers": [{
                            "id": "dgx-hanzod",
                            "hostname": "dgx",
                            "status": "online",
                            "busy": false,
                            "capabilities": ["research.bench"]
                        }]
                    }),
                ),
                ("GET", "/v1/agent/targets") => (
                    200,
                    json!({
                        "targets": [{
                            "label": "dgx",
                            "capacity": "20 vCPU / 128G",
                            "spec": {"gpus": [{"name": "NVIDIA GB10"}]}
                        }]
                    }),
                ),
                _ => (404, json!({"error": "not found"})),
            }
        })
        .await;

        let seam = Seam::for_http_test(&base_url, "personal-token", None);

        // 1. status resolves run first (single lookup)
        let r = resolve_science_status(&seam, "run-1", DEFAULT_WORKFLOW_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(r["kind"], json!("run"));
        assert_eq!(r["data"]["status"], json!("complete"));

        // 2. status falls through empty runs -> resolves study
        let s = resolve_science_status(&seam, "study-1", DEFAULT_WORKFLOW_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(s["kind"], json!("study"));
        assert_eq!(s["data"]["title"], json!("Zen Study"));

        // 3. status falls through empty runs + studies -> resolves workflow job with distinct runId
        let j = resolve_science_status(&seam, "job-1", DEFAULT_WORKFLOW_NAMESPACE)
            .await
            .unwrap();
        assert_eq!(j["kind"], json!("job"));
        assert_eq!(j["data"]["runId"], json!("run-sched-9"));

        // 4. status errors cleanly when none matches
        let missing = resolve_science_status(&seam, "unknown-id", DEFAULT_WORKFLOW_NAMESPACE)
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("no science run, study, or job"));

        // 5. jobs list filters active + target + limit
        let active_dgx = list_workflow_jobs(&seam, "gpu-jobs", true, Some("dgx"), Some(1))
            .await
            .unwrap();
        assert_eq!(active_dgx["count"], json!(1));
        assert_eq!(active_dgx["data"][0]["id"], json!("job-1"));

        // 6. jobs cancel resolves distinct runId and cancels workflow activity
        let canceled = cancel_workflow_job(&seam, "gpu-jobs", "job-1", None, Some("done"))
            .await
            .unwrap();
        assert_eq!(canceled["canceled"], json!(true));

        // 7. jobs cancel falls back to /v1/research/dispatch/{id}/cancel on 404
        let disp_canceled = cancel_workflow_job(&seam, "gpu-jobs", "disp-77", None, None)
            .await
            .unwrap();
        assert_eq!(disp_canceled["status"], json!("cancelled"));

        // 8. machines merges workers + targets and enforces limit
        let machines = list_machines(
            &seam,
            &MachineFilter {
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(machines["count"], json!(1));
        assert_eq!(machines["data"][0]["id"], json!("dgx-hanzod"));
        assert_eq!(machines["data"][0]["cpus"], json!(20));
        assert!(!reqs.lock().unwrap().is_empty());
    }
}
