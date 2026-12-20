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

fn parse_positive_usize(raw: &str) -> std::result::Result<usize, String> {
    let n: usize = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid positive integer {raw:?}"))?;
    if n == 0 {
        return Err("limit must be >= 1".to_string());
    }
    Ok(n)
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

const DEFAULT_JOBS_NAMESPACE: &str = "gpu-jobs";
const DEFAULT_JOBS_LIMIT: usize = 20;
const FLEET_WORKERS_PATH: &str = "/v1/compute/fleet/workers";
const AGENT_TARGETS_PATH: &str = "/v1/agent/targets";
const ONLINE_MACHINE_STATES: &[&str] = &["online", "ready", "idle", "busy", "running", "active"];
const TERMINAL_ACTIVITY_STATES: &[&str] = &[
    "ACTIVITY_TASK_STATE_COMPLETED",
    "ACTIVITY_TASK_STATE_FAILED",
    "ACTIVITY_TASK_STATE_CANCELED",
    "ACTIVITY_TASK_STATE_TIMED_OUT",
];
const GPU_BUSY_GATES: &[&str] = &["gpu_utilization_high", "local_gpu_lock_held"];

#[derive(Args, Debug, Clone, Default)]
pub struct ProgramListArgs {
    /// Maximum number of programs to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct StudyListArgs {
    #[arg(long)]
    pub id: Option<String>,
    #[arg(long)]
    pub program: Option<String>,
    /// Maximum number of studies to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct HypothesisListArgs {
    /// Maximum number of hypotheses to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct RunListArgs {
    #[arg(long)]
    pub study: Option<String>,
    #[arg(long)]
    pub benchmark: Option<String>,
    #[arg(long)]
    pub candidate: Option<String>,
    #[arg(long = "agent-model")]
    pub agent_model: Option<String>,
    #[arg(long = "agent-harness")]
    pub agent_harness: Option<String>,
    #[arg(long = "mcp-client")]
    pub mcp_client: Option<String>,
    #[arg(long = "experiment-group")]
    pub experiment_group: Option<String>,
    /// Maximum number of runs to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct JobsListArgs {
    /// Workflow namespace (defaults to `gpu-jobs`)
    #[arg(long, default_value = DEFAULT_JOBS_NAMESPACE)]
    pub namespace: String,
    /// Show only non-terminal (queued/running) jobs
    #[arg(long)]
    pub active: bool,
    /// Filter by target machine ID (e.g. `dgx`)
    #[arg(long, alias = "gpu")]
    pub target: Option<String>,
    /// Maximum number of jobs to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ProgramArgs {
    #[command(subcommand)]
    pub action: Option<ProgramAction>,
    #[command(flatten)]
    pub list: ProgramListArgs,
}

#[derive(Args, Debug, Clone, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct StudyArgs {
    #[command(subcommand)]
    pub action: Option<StudyAction>,
    #[command(flatten)]
    pub list: StudyListArgs,
}

#[derive(Args, Debug, Clone, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct HypothesisArgs {
    #[command(subcommand)]
    pub action: Option<HypothesisAction>,
    #[command(flatten)]
    pub list: HypothesisListArgs,
}

#[derive(Args, Debug, Clone, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct RunArgs {
    #[command(subcommand)]
    pub action: Option<RunAction>,
    #[command(flatten)]
    pub list: RunListArgs,
}

#[derive(Args, Debug, Clone, Default)]
pub struct MachinesArgs {
    /// Exclude machines currently reporting busy
    #[arg(long = "exclude-busy")]
    pub exclude_busy: bool,
    /// Include offline machines
    #[arg(long = "include-offline")]
    pub include_offline: bool,
    /// Filter by worker capability (e.g. `research.bench`, `hanzod.run`)
    #[arg(long)]
    pub capability: Option<String>,
    /// Filter by execution backend (`CUDA`, `ROCM`, `METAL`, `VULKAN`, `CPU`)
    #[arg(long)]
    pub backend: Option<String>,
    /// Maximum number of machines to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct JobsArgs {
    #[command(subcommand)]
    pub action: Option<JobsAction>,
    #[command(flatten)]
    pub list: JobsListArgs,
}

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    /// Run, study, or workflow job ID
    pub id: String,
    /// Optional workflow run ID when resolving a job
    #[arg(long = "run-id")]
    pub run_id: Option<String>,
    /// Workflow namespace when resolving a job (defaults to `gpu-jobs`)
    #[arg(long, default_value = DEFAULT_JOBS_NAMESPACE)]
    pub namespace: String,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ScienceCommand {
    /// List or register Hanzo Science research programs (`GET/POST /v1/science/programs`)
    #[command(visible_alias = "programs")]
    Program(ProgramArgs),
    /// List or create research studies with explicit StudyMode (`GET/POST /v1/science/studies`)
    #[command(visible_alias = "studies")]
    Study(StudyArgs),
    /// List or pre-register falsifiable hypotheses (`GET/POST /v1/science/hypotheses`)
    #[command(visible_alias = "hypotheses")]
    Hypothesis(HypothesisArgs),
    /// Inspect or validate the HIP-1400/Science epistemic protocol contract
    Protocol {
        #[command(subcommand)]
        action: Option<ProtocolAction>,
        #[arg(long)]
        json: bool,
    },
    /// List, record, or Factory-dispatch benchmark runs (`GET/POST /v1/science/runs`)
    #[command(visible_alias = "runs")]
    Run(RunArgs),
    /// Discover linked compute machines (`/v1/compute/fleet/workers`)
    #[command(visible_alias = "machine", alias = "fleet")]
    Machines(MachinesArgs),
    /// Inspect and cancel queued or running Science jobs (`/v1/workflow/namespaces/gpu-jobs/activities`)
    #[command(visible_alias = "job")]
    Jobs(JobsArgs),
    /// Inspect status of a run, study, or job by ID (resolves run -> study -> job)
    Status(StatusArgs),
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
    List(ProgramListArgs),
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
    List(StudyListArgs),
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
    List(HypothesisListArgs),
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
    List(RunListArgs),
    /// Pre-register, record, or Factory-dispatch a benchmark run
    Create(Box<RunCreateArgs>),
}

#[derive(Subcommand, Debug, Clone)]
pub enum JobsAction {
    /// List queued, running, and recent workflow jobs
    #[command(visible_alias = "ls")]
    List(JobsListArgs),
    /// Inspect one job's live status and result by ID
    Get {
        /// Job / activity ID
        id: String,
        /// Optional workflow run ID (resolved from the queue when omitted)
        #[arg(long = "run-id")]
        run_id: Option<String>,
        /// Workflow namespace (defaults to `gpu-jobs`)
        #[arg(long, default_value = DEFAULT_JOBS_NAMESPACE)]
        namespace: String,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running job by ID
    Cancel {
        /// Job / activity ID
        id: String,
        /// Optional workflow run ID (resolved from the queue when omitted)
        #[arg(long = "run-id")]
        run_id: Option<String>,
        /// Audit reason recorded on cancellation
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (defaults to `gpu-jobs`)
        #[arg(long, default_value = DEFAULT_JOBS_NAMESPACE)]
        namespace: String,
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
            "jobs",
            "workers",
            "machines",
        ] {
            if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                arr.truncate(n);
                return val;
            }
        }
    }
    val
}

fn item_matches_id(item: &Value, id: &str) -> bool {
    ["id", "run_id", "study_id", "activityId", "activity_id"]
        .iter()
        .filter_map(|k| item.get(*k).and_then(Value::as_str))
        .any(|v| v == id)
}

fn extract_matching_item(val: &Value, id: &str, keys: &[&str]) -> Option<Value> {
    if let Some(arr) = val.as_array() {
        return arr.iter().find(|item| item_matches_id(item, id)).cloned();
    }
    if let Some(obj) = val.as_object() {
        if let Some(upstream) = obj.get("upstream") {
            if let Some(found) = extract_matching_item(upstream, id, keys) {
                return Some(found);
            }
        }
        for key in keys {
            if let Some(arr) = obj.get(*key).and_then(Value::as_array) {
                return arr.iter().find(|item| item_matches_id(item, id)).cloned();
            }
        }
        if item_matches_id(val, id) {
            return Some(val.clone());
        }
    }
    None
}

fn extract_busy(obj: &serde_json::Map<String, Value>) -> (bool, String) {
    let reason = ["busyReason", "busy_reason", "lastBusyReason"]
        .iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    if let Some(busy) = obj.get("busy").and_then(Value::as_bool) {
        return (busy, reason);
    }
    if let Some(running) = obj.get("running").and_then(Value::as_i64) {
        if running > 0 {
            let r = if reason.is_empty() {
                format!("active_sessions:{running}")
            } else {
                reason
            };
            return (true, r);
        }
    }
    let status = obj
        .get("status")
        .or_else(|| obj.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if status == "busy" {
        let r = if reason.is_empty() {
            "busy".to_string()
        } else {
            reason
        };
        return (true, r);
    }
    if !reason.is_empty() {
        return (true, reason);
    }
    (false, String::new())
}

fn infer_backends(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    found.insert("CPU".to_string());
    if let Some(arr) = obj.get("backends").and_then(Value::as_array) {
        for b in arr.iter().filter_map(Value::as_str) {
            let clean = b.trim().to_ascii_uppercase();
            if !clean.is_empty() {
                found.insert(clean);
            }
        }
    }
    let spec = obj.get("spec").and_then(Value::as_object);
    let os_name = obj
        .get("os")
        .or_else(|| spec.and_then(|s| s.get("os")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let caps_blob = obj
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let hint_blob = format!(
        "{} {} {} {}",
        caps_blob,
        obj.get("capacity").and_then(Value::as_str).unwrap_or(""),
        obj.get("label").and_then(Value::as_str).unwrap_or(""),
        obj.get("cpuModel").and_then(Value::as_str).unwrap_or("")
    )
    .to_ascii_lowercase();
    if [
        "cuda", "nvidia", "gb10", "gh200", "h100", "h200", "a100", "b200", "rtx",
    ]
    .iter()
    .any(|k| hint_blob.contains(k))
    {
        found.insert("CUDA".to_string());
    }
    if hint_blob.contains("metal")
        || matches!(os_name.as_str(), "darwin" | "macos" | "ios")
        || ["apple m1", "apple m2", "apple m3", "apple m4"]
            .iter()
            .any(|k| hint_blob.contains(k))
    {
        found.insert("METAL".to_string());
    }
    if [
        "rocm",
        "hip",
        "strix",
        "gfx11",
        "radeon",
        "instinct",
        "ryzen ai max",
    ]
    .iter()
    .any(|k| hint_blob.contains(k))
    {
        found.insert("ROCM".to_string());
    }
    if ["vulkan", "strix", "gfx11", "radeon", "ryzen ai max"]
        .iter()
        .any(|k| hint_blob.contains(k))
    {
        found.insert("VULKAN".to_string());
    }
    let gpus = obj
        .get("gpus")
        .or_else(|| spec.and_then(|s| s.get("gpus")))
        .and_then(Value::as_array);
    if let Some(gpus) = gpus {
        for g in gpus.iter().filter_map(Value::as_object) {
            let blob = format!(
                "{} {} {}",
                g.get("name").and_then(Value::as_str).unwrap_or(""),
                g.get("arch").and_then(Value::as_str).unwrap_or(""),
                g.get("vendor").and_then(Value::as_str).unwrap_or("")
            )
            .to_ascii_lowercase();
            if [
                "nvidia", "cuda", "gb10", "gh200", "h100", "h200", "a100", "b200", "rtx",
                "geforce", "tesla", "sm_",
            ]
            .iter()
            .any(|k| blob.contains(k))
            {
                found.insert("CUDA".to_string());
            }
            if ["apple", "metal", "m1", "m2", "m3", "m4"]
                .iter()
                .any(|k| blob.contains(k))
            {
                found.insert("METAL".to_string());
            }
            if [
                "amd", "radeon", "instinct", "rocm", "gfx", "mi2", "mi3", "strix",
            ]
            .iter()
            .any(|k| blob.contains(k))
            {
                found.insert("ROCM".to_string());
            }
            if ["vulkan", "radeon", "gfx", "strix"]
                .iter()
                .any(|k| blob.contains(k))
            {
                found.insert("VULKAN".to_string());
            }
        }
    }
    let order = ["CUDA", "ROCM", "METAL", "VULKAN", "CPU"];
    let mut out: Vec<String> = order
        .iter()
        .filter(|b| found.contains(**b))
        .map(|b| (*b).to_string())
        .collect();
    for b in found {
        if !order.contains(&b.as_str()) {
            out.push(b);
        }
    }
    out
}

fn extract_rows<'a>(val: &'a Value, keys: &[&str]) -> Vec<&'a Value> {
    if let Some(arr) = val.as_array() {
        return arr.iter().collect();
    }
    if let Some(obj) = val.as_object() {
        for key in keys {
            if let Some(arr) = obj.get(*key).and_then(Value::as_array) {
                return arr.iter().collect();
            }
        }
    }
    Vec::new()
}

fn normalize_machines(
    fleet_resp: Option<&Value>,
    targets_resp: Option<&Value>,
    exclude_busy: bool,
    include_offline: bool,
    capability: Option<&str>,
    backend: Option<&str>,
    limit: Option<usize>,
) -> Vec<Value> {
    let mut ordered_keys: Vec<String> = Vec::new();
    let mut by_key: std::collections::HashMap<String, serde_json::Map<String, Value>> =
        std::collections::HashMap::new();
    let mut alias_to_key: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    if let Some(resp) = fleet_resp {
        for raw in extract_rows(resp, &["workers", "data", "machines"]) {
            let Some(obj) = raw.as_object() else {
                continue;
            };
            let id = obj
                .get("id")
                .or_else(|| obj.get("hostname"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let hostname = obj
                .get("hostname")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            let (busy, busy_reason) = extract_busy(obj);
            let backends = infer_backends(obj);
            let queue = obj
                .get("jobQueue")
                .or_else(|| obj.get("taskQueue"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("gpu:{id}"));

            let mut row = obj.clone();
            row.insert("id".into(), json!(id));
            row.insert("hostname".into(), json!(hostname));
            row.insert("status".into(), json!(status));
            row.insert("busy".into(), json!(busy));
            if !busy_reason.is_empty() {
                row.insert("busy_reason".into(), json!(busy_reason));
            }
            row.insert("backends".into(), json!(backends));
            row.entry("task_queue".to_string()).or_insert_with(|| json!(queue));

            let key = id.to_ascii_lowercase();
            if !by_key.contains_key(&key) {
                ordered_keys.push(key.clone());
            }
            by_key.insert(key.clone(), row);
            alias_to_key.insert(key.clone(), key.clone());
            alias_to_key.insert(hostname.to_ascii_lowercase(), key.clone());
            if let Some(stripped) = key.strip_suffix("-hanzod") {
                alias_to_key.insert(stripped.to_string(), key);
            }
        }
    }

    if let Some(resp) = targets_resp {
        for raw in extract_rows(resp, &["targets", "data", "machines"]) {
            let Some(obj) = raw.as_object() else {
                continue;
            };
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let host = obj
                .get("host")
                .or_else(|| obj.get("hostname"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let raw_id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let handle = if !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                label
            } else if !host.is_empty() {
                host
            } else if !raw_id.is_empty() {
                raw_id
            } else {
                label
            };
            if handle.is_empty() {
                continue;
            }
            let (t_busy, t_reason) = extract_busy(obj);
            let t_backends = infer_backends(obj);
            let existing = alias_to_key
                .get(&handle.to_ascii_lowercase())
                .or_else(|| alias_to_key.get(&host.to_ascii_lowercase()))
                .or_else(|| {
                    (!raw_id.is_empty())
                        .then(|| alias_to_key.get(&raw_id.to_ascii_lowercase()))
                        .flatten()
                })
                .cloned();
            if let Some(ek) = existing {
                if let Some(m) = by_key.get_mut(&ek) {
                    if !m.get("busy").and_then(Value::as_bool).unwrap_or(false) && t_busy {
                        m.insert("busy".into(), json!(true));
                        if !t_reason.is_empty() {
                            m.insert("busy_reason".into(), json!(t_reason));
                        }
                    }
                    if let Some(arr) = m.get_mut("backends").and_then(Value::as_array_mut) {
                        for b in t_backends {
                            if !arr.iter().any(|v| v.as_str() == Some(b.as_str())) {
                                arr.push(json!(b));
                            }
                        }
                    }
                }
                continue;
            }
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("offline");
            let mut row = obj.clone();
            row.insert("id".into(), json!(handle));
            row.insert(
                "hostname".into(),
                json!(if host.is_empty() { handle } else { host }),
            );
            row.insert("status".into(), json!(status));
            row.insert("busy".into(), json!(t_busy));
            if !t_reason.is_empty() {
                row.insert("busy_reason".into(), json!(t_reason));
            }
            row.insert("backends".into(), json!(t_backends));
            row.entry("task_queue".to_string())
                .or_insert_with(|| json!(format!("gpu:{handle}")));
            let key = handle.to_ascii_lowercase();
            ordered_keys.push(key.clone());
            by_key.insert(key.clone(), row);
            alias_to_key.insert(key.clone(), key.clone());
            if !host.is_empty() {
                alias_to_key.insert(host.to_ascii_lowercase(), key.clone());
            }
            if !raw_id.is_empty() {
                alias_to_key.insert(raw_id.to_ascii_lowercase(), key);
            }
        }
    }

    let want_cap = capability.map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
    let want_backend = backend.map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_uppercase);

    let mut out = Vec::new();
    for key in ordered_keys {
        let Some(row) = by_key.remove(&key) else {
            continue;
        };
        let status = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if !include_offline && !ONLINE_MACHINE_STATES.contains(&status.as_str()) {
            continue;
        }
        if exclude_busy && row.get("busy").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        if let Some(ref cap) = want_cap {
            let has_cap = row
                .get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .any(|c| c.trim().eq_ignore_ascii_case(cap))
                });
            if !has_cap {
                continue;
            }
        }
        if let Some(ref be) = want_backend {
            let has_be = row
                .get("backends")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .any(|b| b.trim().eq_ignore_ascii_case(be))
                });
            if !has_be {
                continue;
            }
        }
        out.push(Value::Object(row));
        if let Some(max) = limit {
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

async fn fetch_machines(
    seam: &Seam,
    exclude_busy: bool,
    include_offline: bool,
    capability: Option<&str>,
    backend: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<Value>> {
    let fleet = seam
        .send_json(
            Method::GET,
            FLEET_WORKERS_PATH,
            &[],
            None,
            "list linked compute machines",
        )
        .await;
    let targets = seam
        .send_json(
            Method::GET,
            AGENT_TARGETS_PATH,
            &[],
            None,
            "list linked agent targets",
        )
        .await
        .ok();
    let fleet_ok = match fleet {
        Ok(v) => Some(v),
        Err(_) if targets.is_some() => None,
        Err(e) => return Err(e),
    };
    Ok(normalize_machines(
        fleet_ok.as_ref(),
        targets.as_ref(),
        exclude_busy,
        include_offline,
        capability,
        backend,
        limit,
    ))
}

fn is_scheduled_job(row: &Value) -> bool {
    row.get("status")
        .or_else(|| row.get("state"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.ends_with("SCHEDULED"))
}

fn why_job_waiting(row: &Value, machines: &[Value]) -> Option<String> {
    let spec = row.get("input").and_then(Value::as_object);
    let backend = spec
        .and_then(|s| s.get("required_backend"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());
    let cpu_only = backend.as_deref() == Some("CPU")
        || spec
            .and_then(|s| s.get("cpu_only"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let queue = row
        .get("taskQueue")
        .or_else(|| row.get("task_queue"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let held = |m: &Value| -> Option<String> {
        let id = m.get("id").and_then(Value::as_str).unwrap_or("machine");
        let status = m
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("offline");
        if !ONLINE_MACHINE_STATES.contains(&status.to_ascii_lowercase().as_str()) {
            return Some(format!(
                "{id} is {status}; it claims nothing until it is back online"
            ));
        }
        if let Some(ref be) = backend {
            let has_be = m
                .get("backends")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .any(|b| b.eq_ignore_ascii_case(be))
                });
            if !has_be {
                let avail: Vec<&str> = m
                    .get("backends")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let list = if avail.is_empty() {
                    "none".to_string()
                } else {
                    avail.join(", ")
                };
                return Some(format!("{id} has no {be} backend (it has {list})"));
            }
        }
        let busy = m.get("busy").and_then(Value::as_bool).unwrap_or(false);
        let reason = m
            .get("busy_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if busy
            && !reason.is_empty()
            && !(cpu_only && GPU_BUSY_GATES.iter().any(|g| reason.starts_with(g)))
        {
            return Some(format!("{id} is busy: {reason}"));
        }
        None
    };

    let defer_count = row.get("deferCount").and_then(Value::as_i64).unwrap_or(0);
    let last_busy = row
        .get("lastBusyReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let seen = if defer_count > 0 && !last_busy.is_empty() {
        Some(format!(
            "released {defer_count} times by its machine, last: {last_busy}"
        ))
    } else {
        None
    };

    let why = if let Some(target) = queue.strip_prefix("gpu:") {
        let lower = target.to_ascii_lowercase();
        let found = machines.iter().find(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(&lower))
                || m.get("hostname")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case(&lower))
        });
        match found {
            Some(m) => held(m),
            None => Some(format!("no linked machine is named {lower}")),
        }
    } else {
        let online: Vec<&Value> = machines
            .iter()
            .filter(|m| {
                let st = m
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                ONLINE_MACHINE_STATES.contains(&st.as_str())
                    && backend.as_ref().is_none_or(|be| {
                        m.get("backends")
                            .and_then(Value::as_array)
                            .is_some_and(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .any(|b| b.eq_ignore_ascii_case(be))
                            })
                    })
            })
            .collect();
        if online.is_empty() {
            let suffix = backend
                .as_ref()
                .map(|b| format!(" with the {b} backend"))
                .unwrap_or_default();
            Some(format!("no machine is online{suffix}"))
        } else {
            let reasons: Vec<Option<String>> = online.iter().map(|m| held(m)).collect();
            if reasons.iter().all(Option::is_some) {
                Some(
                    reasons
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            } else {
                None
            }
        }
    };

    let parts: Vec<String> = [why, seen].into_iter().flatten().collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

async fn annotate_waiting_jobs(seam: &Seam, jobs: &mut [Value]) {
    if !jobs.iter().any(is_scheduled_job) {
        return;
    }
    let Ok(machines) = fetch_machines(seam, false, true, None, None, None).await else {
        return;
    };
    for job in jobs.iter_mut() {
        if is_scheduled_job(job) {
            if let Some(why) = why_job_waiting(job, &machines) {
                if let Some(obj) = job.as_object_mut() {
                    obj.insert("waiting_on".into(), json!(why));
                }
            }
        }
    }
}

fn job_matches_target(task_queue: &str, target: &str) -> bool {
    let clean = target.trim();
    if clean.is_empty() || clean.eq_ignore_ascii_case("any") {
        return true;
    }
    task_queue == clean
        || task_queue == format!("gpu:{clean}")
        || task_queue.starts_with(&format!("queue:{clean}."))
}

fn normalize_job_row(raw: &Value) -> Option<Value> {
    let mut obj = raw.as_object()?.clone();
    let exec_ref = obj.get("execution").and_then(Value::as_object);
    let aid = exec_ref
        .and_then(|e| e.get("workflowId"))
        .or_else(|| obj.get("activityId"))
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rid = exec_ref
        .and_then(|e| e.get("runId"))
        .or_else(|| obj.get("runId"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| aid.clone());
    let status = obj
        .get("status")
        .or_else(|| obj.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    obj.entry("id".to_string()).or_insert_with(|| json!(aid));
    obj.entry("activityId".to_string())
        .or_insert_with(|| json!(aid));
    obj.entry("runId".to_string()).or_insert_with(|| json!(rid));
    if !status.is_empty() {
        obj.entry("status".to_string())
            .or_insert_with(|| json!(status));
    }
    Some(Value::Object(obj))
}

async fn list_jobs(seam: &Seam, args: &JobsListArgs) -> Result<Value> {
    let ns = args.namespace.trim();
    let ns = if ns.is_empty() {
        DEFAULT_JOBS_NAMESPACE
    } else {
        ns
    };
    let cap = args.limit.unwrap_or(DEFAULT_JOBS_LIMIT).max(1);
    let path = format!("/v1/workflow/namespaces/{}/activities", enc(ns));
    let mut results: Vec<Value> = Vec::new();
    let mut cursor = String::new();
    let mut seen_cursors = std::collections::HashSet::new();

    for _ in 0..50 {
        let mut q = vec![("pageSize".to_string(), "100".to_string())];
        if !cursor.is_empty() {
            q.push(("cursor".to_string(), cursor.clone()));
        }
        let resp = seam
            .send_json(
                Method::GET,
                &path,
                &encode_query(&q),
                None,
                "list science jobs",
            )
            .await?;
        for raw in extract_rows(&resp, &["activities", "data", "jobs"]) {
            let Some(row) = normalize_job_row(raw) else {
                continue;
            };
            let st = row.get("status").and_then(Value::as_str).unwrap_or("");
            if args.active && TERMINAL_ACTIVITY_STATES.contains(&st) {
                continue;
            }
            if let Some(ref target) = args.target {
                let tq = row
                    .get("taskQueue")
                    .or_else(|| row.get("task_queue"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !job_matches_target(tq, target) {
                    continue;
                }
            }
            results.push(row);
            if results.len() >= cap {
                break;
            }
        }
        if results.len() >= cap {
            break;
        }
        let next = resp
            .get("nextCursor")
            .or_else(|| resp.get("nextPageToken"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if next.is_empty() || !seen_cursors.insert(next.clone()) {
            break;
        }
        cursor = next;
    }

    annotate_waiting_jobs(seam, &mut results).await;
    Ok(json!({
        "namespace": ns,
        "count": results.len(),
        "data": results,
    }))
}

async fn resolve_job_run_id(
    seam: &Seam,
    ns: &str,
    job_id: &str,
    explicit: Option<&str>,
) -> String {
    if let Some(rid) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return rid.to_string();
    }
    let path = format!("/v1/workflow/namespaces/{}/activities", enc(ns));
    if let Ok(resp) = seam
        .send_json(
            Method::GET,
            &path,
            &["pageSize=100".to_string()],
            None,
            "resolve job run id",
        )
        .await
    {
        for raw in extract_rows(&resp, &["activities", "data", "jobs"]) {
            if let Some(row) = normalize_job_row(raw) {
                if row.get("id").and_then(Value::as_str) == Some(job_id) {
                    if let Some(rid) = row
                        .get("runId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return rid.to_string();
                    }
                }
            }
        }
    }
    job_id.to_string()
}

async fn get_job(
    seam: &Seam,
    namespace: &str,
    job_id: &str,
    run_id: Option<&str>,
) -> Result<Value> {
    let job_id = validate_dispatch_id(job_id)?;
    let ns = namespace.trim();
    let ns = if ns.is_empty() {
        DEFAULT_JOBS_NAMESPACE
    } else {
        ns
    };
    let rid = resolve_job_run_id(seam, ns, job_id, run_id).await;
    let path = format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}",
        enc(ns),
        enc(job_id),
        enc(&rid)
    );
    let mut val = seam
        .send_json(Method::GET, &path, &[], None, "inspect science job")
        .await?;
    if is_scheduled_job(&val) {
        let mut slice = [val];
        annotate_waiting_jobs(seam, &mut slice).await;
        val = slice.into_iter().next().unwrap();
    }
    Ok(val)
}

async fn cancel_job(
    seam: &Seam,
    namespace: &str,
    job_id: &str,
    run_id: Option<&str>,
    reason: Option<&str>,
) -> Result<Value> {
    let job_id = validate_dispatch_id(job_id)?;
    let ns = namespace.trim();
    let ns = if ns.is_empty() {
        DEFAULT_JOBS_NAMESPACE
    } else {
        ns
    };
    let rid = resolve_job_run_id(seam, ns, job_id, run_id).await;
    let path = format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}/cancel",
        enc(ns),
        enc(job_id),
        enc(&rid)
    );
    let reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cancelled via hanzo cli");
    seam.send_json(
        Method::POST,
        &path,
        &[],
        Some(json!({ "reason": reason })),
        "cancel science job",
    )
    .await
}

async fn lookup_item_with_research_fallback(
    seam: &Seam,
    science_path: &str,
    research_path: &str,
    id: &str,
    keys: &[&str],
    label: &str,
) -> Result<Option<Value>> {
    let q = vec![("id".to_string(), id.to_string())];
    let confined = seam
        .current_token()
        .map(|tok| confined_science_route(&tok, research_path))
        .unwrap_or(false);

    match send_with_fallback(
        seam,
        Method::GET,
        science_path,
        &q,
        None,
        research_path,
        &q,
        None,
        label,
    )
    .await
    {
        Ok(val) => {
            if let Some(found) = extract_matching_item(&val, id, keys) {
                return Ok(Some(found));
            }
            // `/v1/science/*` may return HTTP 200 for a separate store (e.g.
            // science studies vs research studies) or omit query filtering;
            // query `/v1/research/*` directly when not already confined to it.
            if !confined {
                let fq = encode_query(&q);
                match seam
                    .send_json(
                        Method::GET,
                        research_path,
                        &fq,
                        None,
                        &format!("{label} (research {research_path})"),
                    )
                    .await
                {
                    Ok(rval) => {
                        if let Some(found) = extract_matching_item(&rval, id, keys) {
                            return Ok(Some(found));
                        }
                    }
                    Err(err) if is_science_unavailable_error(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(None)
        }
        Err(err) if is_science_unavailable_error(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Resolve status by ID across `run` -> `study` -> `job` in order.
pub(crate) async fn lookup_status(
    seam: &Seam,
    id: &str,
    run_id: Option<&str>,
    namespace: &str,
) -> Result<Value> {
    let id = id.trim();
    if id.is_empty() {
        bail!("status requires a non-empty id");
    }

    if let Some(found) = lookup_item_with_research_fallback(
        seam,
        "/v1/science/runs",
        "/v1/research/runs",
        id,
        &["data", "runs"],
        "lookup science run status",
    )
    .await?
    {
        return Ok(json!({ "kind": "run", "id": id, "data": found }));
    }

    if let Some(found) = lookup_item_with_research_fallback(
        seam,
        "/v1/science/studies",
        "/v1/research/studies",
        id,
        &["data", "studies"],
        "lookup science study status",
    )
    .await?
    {
        return Ok(json!({ "kind": "study", "id": id, "data": found }));
    }

    match get_job(seam, namespace, id, run_id).await {
        Ok(val) => Ok(json!({ "kind": "job", "id": id, "data": val })),
        Err(err) if is_science_unavailable_error(&err) => {
            bail!("no run, study, or job found with id {id:?}")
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
        Some(ScienceCommand::Program(ProgramArgs { action, list })) => match action {
            None | Some(ProgramAction::List(_)) => {
                let opts = match action {
                    Some(ProgramAction::List(l)) => l,
                    _ => list,
                };
                let mut q = Vec::new();
                if let Some(limit) = opts.limit {
                    q.push(("limit".to_string(), limit.to_string()));
                }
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
                emit(&apply_limit(val, opts.limit), opts.json || default_json)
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
                emit(&val, default_json || j)
            }
        },
        Some(ScienceCommand::Study(StudyArgs { action, list })) => match action {
            None | Some(StudyAction::List(_)) => {
                let opts = match action {
                    Some(StudyAction::List(l)) => l,
                    _ => list,
                };
                let mut q = Vec::new();
                if let Some(id) = opts.id {
                    q.push(("id".to_string(), id));
                }
                if let Some(p) = opts.program {
                    q.push(("program".to_string(), p));
                }
                if let Some(limit) = opts.limit {
                    q.push(("limit".to_string(), limit.to_string()));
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
                emit(&apply_limit(val, opts.limit), opts.json || default_json)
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
                emit(&val, default_json || j)
            }
        },
        Some(ScienceCommand::Hypothesis(HypothesisArgs { action, list })) => match action {
            None | Some(HypothesisAction::List(_)) => {
                let opts = match action {
                    Some(HypothesisAction::List(l)) => l,
                    _ => list,
                };
                let mut q = Vec::new();
                if let Some(limit) = opts.limit {
                    q.push(("limit".to_string(), limit.to_string()));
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
                emit(&apply_limit(val, opts.limit), opts.json || default_json)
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
                emit(&val, default_json || j)
            }
        },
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
        Some(ScienceCommand::Run(RunArgs { action, list })) => match action {
            None | Some(RunAction::List(_)) => {
                let opts = match action {
                    Some(RunAction::List(l)) => l,
                    _ => list,
                };
                let mut q = Vec::new();
                if let Some(s) = opts.study {
                    q.push(("study".to_string(), s));
                }
                if let Some(b) = opts.benchmark {
                    q.push(("benchmark".to_string(), b));
                }
                if let Some(c) = opts.candidate {
                    q.push(("candidate".to_string(), c));
                }
                if let Some(v) = opts.agent_model {
                    q.push(("agent_model".to_string(), v));
                }
                if let Some(v) = opts.agent_harness {
                    q.push(("agent_harness".to_string(), v));
                }
                if let Some(v) = opts.mcp_client {
                    q.push(("mcp_client".to_string(), v));
                }
                if let Some(v) = opts.experiment_group {
                    q.push(("experiment_group".to_string(), v));
                }
                if let Some(limit) = opts.limit {
                    q.push(("limit".to_string(), limit.to_string()));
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
                emit(&apply_limit(val, opts.limit), opts.json || default_json)
            }
            Some(RunAction::Create(create_args)) => {
                let as_json = default_json;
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
        },
        Some(ScienceCommand::Machines(MachinesArgs {
            exclude_busy,
            include_offline,
            capability,
            backend,
            limit,
            json,
        })) => {
            let machines = fetch_machines(
                &seam,
                exclude_busy,
                include_offline,
                capability.as_deref(),
                backend.as_deref(),
                limit,
            )
            .await?;
            let out = json!({
                "count": machines.len(),
                "data": machines,
            });
            emit(&out, json || default_json)
        }
        Some(ScienceCommand::Jobs(JobsArgs { action, list })) => match action {
            None | Some(JobsAction::List(_)) => {
                let opts = match action {
                    Some(JobsAction::List(l)) => l,
                    _ => list,
                };
                let val = list_jobs(&seam, &opts).await?;
                emit(&val, opts.json || default_json)
            }
            Some(JobsAction::Get {
                id,
                run_id,
                namespace,
                json,
            }) => {
                let val = get_job(&seam, &namespace, &id, run_id.as_deref()).await?;
                emit(&val, json || default_json)
            }
            Some(JobsAction::Cancel {
                id,
                run_id,
                reason,
                namespace,
                json,
            }) => {
                let val = cancel_job(
                    &seam,
                    &namespace,
                    &id,
                    run_id.as_deref(),
                    reason.as_deref(),
                )
                .await?;
                emit(&val, json || default_json)
            }
        },
        Some(ScienceCommand::Status(StatusArgs {
            id,
            run_id,
            namespace,
            json,
        })) => {
            let val = lookup_status(&seam, &id, run_id.as_deref(), &namespace).await?;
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
    fn parses_science_parity_aliases_defaults_and_flags() {
        let ok_cases: &[&[&str]] = &[
            &["hanzo", "studies", "--limit", "3", "--json"],
            &["hanzo", "studies", "--program", "zen", "--limit", "5", "--json"],
            &["hanzo", "study", "list", "--limit", "3", "--json"],
            &["hanzo", "runs", "--limit", "3", "--json"],
            &["hanzo", "runs", "--study", "s1", "--limit", "2", "--json"],
            &["hanzo", "run", "list", "--limit", "3", "--json"],
            &["hanzo", "programs", "--limit", "4", "--json"],
            &["hanzo", "program", "list", "--limit", "4", "--json"],
            &["hanzo", "hypotheses", "--limit", "2", "--json"],
            &["hanzo", "hypothesis", "list", "--limit", "2", "--json"],
            &["hanzo", "machines", "--json"],
            &["hanzo", "machines", "--exclude-busy", "--json"],
            &["hanzo", "machines", "--include-offline", "--backend", "CUDA", "--limit", "2", "--json"],
            &["hanzo", "jobs"],
            &["hanzo", "jobs", "--limit", "3", "--json"],
            &["hanzo", "jobs", "list", "--limit", "3", "--active", "--target", "dgx", "--json"],
            &["hanzo", "jobs", "get", "job-123"],
            &["hanzo", "jobs", "get", "job-123", "--json"],
            &["hanzo", "jobs", "cancel", "job-123"],
            &["hanzo", "jobs", "cancel", "job-123", "--reason", "superseded", "--json"],
            &["hanzo", "status", "run-123", "--json"],
        ];
        for argv in ok_cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse parity command {argv:?}: {err}");
            }
        }

        // Verify jobs defaults cleanly to action: None with list flags populated
        let parsed = TestCli::try_parse_from(["hanzo", "jobs", "--limit", "3", "--json"]).unwrap();
        match parsed.science.command {
            Some(ScienceCommand::Jobs(JobsArgs { action, list })) => {
                assert!(action.is_none());
                assert_eq!(list.limit, Some(3));
                assert!(list.json);
                assert_eq!(list.namespace, "gpu-jobs");
            }
            other => panic!("expected ScienceCommand::Jobs, got {other:?}"),
        }

        // Verify --limit 0 fails closed across list verbs
        for bad in [
            &["hanzo", "studies", "--limit", "0"][..],
            &["hanzo", "runs", "--limit", "0"][..],
            &["hanzo", "programs", "--limit", "0"][..],
            &["hanzo", "hypotheses", "--limit", "0"][..],
            &["hanzo", "jobs", "--limit", "0"][..],
            &["hanzo", "machines", "--limit", "0"][..],
        ] {
            assert!(
                TestCli::try_parse_from(bad).is_err(),
                "expected --limit 0 to fail for {bad:?}"
            );
        }
    }

    #[test]
    fn apply_limit_truncates_arrays_and_envelopes() {
        let raw = json!([1, 2, 3, 4, 5]);
        assert_eq!(apply_limit(raw, Some(2)), json!([1, 2]));

        let env = json!({"data": [{"id": "a"}, {"id": "b"}, {"id": "c"}], "total": 3});
        let trimmed = apply_limit(env, Some(2));
        assert_eq!(trimmed["data"].as_array().unwrap().len(), 2);
        assert_eq!(trimmed["total"], json!(3));

        let studies = json!({"studies": [{"id": "s1"}, {"id": "s2"}]});
        assert_eq!(
            apply_limit(studies, Some(1))["studies"].as_array().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn machines_jobs_and_status_hit_canonical_endpoints_and_order() {
        let (base_url, reqs) = spawn_mock_dispatch_server(|req| {
            let path = req.path.as_str();
            match (req.method.as_str(), path) {
                ("GET", "/v1/compute/fleet/workers") => (
                    200,
                    json!({
                        "workers": [
                            {"id": "dgx", "hostname": "dgx", "status": "online", "busy": false, "gpus": [{"name": "NVIDIA GB10"}]},
                            {"id": "evo", "hostname": "evo", "status": "busy", "busy": true, "busyReason": "gpu_utilization_high", "gpus": [{"name": "AMD Strix Halo"}]},
                            {"id": "offline-box", "hostname": "offline-box", "status": "offline", "busy": false}
                        ]
                    }),
                ),
                ("GET", "/v1/agent/targets") => (200, json!({"targets": []})),
                ("GET", p) if p.starts_with("/v1/workflow/namespaces/gpu-jobs/activities?") => (
                    200,
                    json!({
                        "activities": [
                            {"activityId": "job-1", "runId": "run-sched-1", "status": "ACTIVITY_TASK_STATE_SCHEDULED", "taskQueue": "gpu:evo"},
                            {"activityId": "job-2", "runId": "job-2", "status": "ACTIVITY_TASK_STATE_COMPLETED", "taskQueue": "gpu:dgx"},
                            {"activityId": "job-3", "runId": "job-3", "status": "ACTIVITY_TASK_STATE_RUNNING", "taskQueue": "gpu:dgx"}
                        ]
                    }),
                ),
                ("GET", "/v1/workflow/namespaces/gpu-jobs/activities/job-1/run-sched-1") => (
                    200,
                    json!({
                        "activityId": "job-1",
                        "runId": "run-sched-1",
                        "status": "ACTIVITY_TASK_STATE_SCHEDULED",
                        "taskQueue": "gpu:evo"
                    }),
                ),
                ("POST", "/v1/workflow/namespaces/gpu-jobs/activities/job-1/run-sched-1/cancel") => (
                    200,
                    json!({"activityId": "job-1", "runId": "run-sched-1", "canceled": true}),
                ),
                ("GET", "/v1/science/runs?id=run-hit") => (
                    200,
                    json!({"source": "/v1/research/runs", "upstream": {"data": [{"id": "run-hit", "status": "complete"}]}}),
                ),
                ("GET", "/v1/science/runs?id=study-hit") => (200, json!({"data": []})),
                ("GET", "/v1/research/runs?id=study-hit") => (200, json!({"data": []})),
                ("GET", "/v1/science/studies?id=study-hit") => (200, json!({"data": []})),
                ("GET", "/v1/research/studies?id=study-hit") => (
                    200,
                    json!({"data": [{"id": "study-hit", "title": "Study Hit"}]}),
                ),
                ("GET", "/v1/science/runs?id=job-1") => (200, json!({"data": []})),
                ("GET", "/v1/research/runs?id=job-1") => (200, json!({"data": []})),
                ("GET", "/v1/science/studies?id=job-1") => (200, json!({"data": []})),
                ("GET", "/v1/research/studies?id=job-1") => (200, json!({"data": []})),
                ("GET", "/v1/science/runs?id=missing-id") => (200, json!({"data": []})),
                ("GET", "/v1/research/runs?id=missing-id") => (200, json!({"data": []})),
                ("GET", "/v1/science/studies?id=missing-id") => (200, json!({"data": []})),
                ("GET", "/v1/research/studies?id=missing-id") => (200, json!({"data": []})),
                _ => (404, json!({"error": "not found"})),
            }
        })
        .await;

        let seam = Seam::for_http_test(&base_url, "test-token", None);

        // 1. machines excludes offline by default and respects --exclude-busy
        let all_online = fetch_machines(&seam, false, false, None, None, None)
            .await
            .unwrap();
        assert_eq!(all_online.len(), 2);
        let idle_only = fetch_machines(&seam, true, false, None, None, None)
            .await
            .unwrap();
        assert_eq!(idle_only.len(), 1);
        assert_eq!(idle_only[0]["id"], json!("dgx"));

        // 2. jobs list respects --limit and annotates waiting_on for scheduled jobs
        let jobs = list_jobs(
            &seam,
            &JobsListArgs {
                namespace: "gpu-jobs".into(),
                active: false,
                target: None,
                limit: Some(2),
                json: true,
            },
        )
        .await
        .unwrap();
        let rows = jobs["data"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], json!("job-1"));
        assert!(
            rows[0]["waiting_on"]
                .as_str()
                .unwrap_or("")
                .contains("evo is busy"),
            "expected waiting_on annotation: {:?}",
            rows[0]
        );

        // 3. jobs get and cancel resolve runId from the queue
        let got = get_job(&seam, "gpu-jobs", "job-1", None).await.unwrap();
        assert_eq!(got["runId"], json!("run-sched-1"));
        let cancelled = cancel_job(&seam, "gpu-jobs", "job-1", None, Some("stop"))
            .await
            .unwrap();
        assert_eq!(cancelled["canceled"], json!(true));

        // 4. status resolves run (including upstream-wrapped science envelope) -> study (with research fallback) -> job
        reqs.lock().unwrap().clear();
        let st_run = lookup_status(&seam, "run-hit", None, "gpu-jobs")
            .await
            .unwrap();
        assert_eq!(st_run["kind"], json!("run"));
        assert_eq!(reqs.lock().unwrap().len(), 1);

        reqs.lock().unwrap().clear();
        let st_study = lookup_status(&seam, "study-hit", None, "gpu-jobs")
            .await
            .unwrap();
        assert_eq!(st_study["kind"], json!("study"));
        assert_eq!(reqs.lock().unwrap().len(), 4);

        reqs.lock().unwrap().clear();
        let st_job = lookup_status(&seam, "job-1", None, "gpu-jobs")
            .await
            .unwrap();
        assert_eq!(st_job["kind"], json!("job"));
        assert_eq!(st_job["data"]["runId"], json!("run-sched-1"));

        // 5. status fails clearly when none of run/study/job matches
        let err = lookup_status(&seam, "missing-id", None, "gpu-jobs")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no run, study, or job found"), "{err}");
    }
}
