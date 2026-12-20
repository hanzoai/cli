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
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};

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
    /// Discover linked fleet machines and GPU workers (`GET /v1/compute/fleet/workers` + `/v1/agent/targets`)
    #[command(visible_alias = "machine", alias = "fleet")]
    Machines {
        /// Filter machines by compute backend (e.g. `CUDA`, `ROCM`, `METAL`, `CPU`)
        #[arg(long)]
        backend: Option<String>,
        /// Filter machines by worker capability (e.g. `research.bench`)
        #[arg(long)]
        capability: Option<String>,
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
    /// Inspect, prioritize, pause, resume, retry, cancel, or drain Science/GPU fleet jobs
    #[command(visible_alias = "job")]
    Jobs {
        #[command(subcommand)]
        action: Option<JobAction>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Show only non-terminal (queued/running) jobs when listing
        #[arg(long)]
        active: bool,
        /// Pagination cursor when listing jobs
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum number of jobs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Inspect status of a Science run, study, or fleet job by ID (resolves run -> study -> job)
    Status {
        /// Run, study, or job ID to inspect
        id: String,
        /// Optional project sub-scope
        #[arg(long)]
        project: Option<String>,
        /// Workflow namespace for job fallback (default: `gpu-jobs`)
        #[arg(long, default_value = "gpu-jobs")]
        namespace: String,
        /// Optional workflow runId override when resolving a job
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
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
        /// Emit raw JSON output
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
        /// Maximum number of correlated entries to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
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
        #[arg(long)]
        json: bool,
    },
    /// Pre-register, record, or Factory-dispatch a benchmark run
    Create(Box<RunCreateArgs>),
}

#[derive(Subcommand, Debug, Clone)]
pub enum JobAction {
    /// List queued and recent fleet jobs (`GET /v1/workflow/namespaces/{ns}/activities`)
    #[command(visible_alias = "ls")]
    List {
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Show only non-terminal (queued/running) jobs
        #[arg(long)]
        active: bool,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum number of jobs to return
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Describe one fleet job by ID (`GET /v1/workflow/namespaces/{ns}/activities/{id}/{run}`)
    #[command(visible_aliases = ["describe", "show"])]
    Get {
        /// Job / activity ID
        id: String,
        /// Optional workflow runId override
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running fleet job (`POST /v1/workflow/namespaces/{ns}/activities/{id}/{run}/cancel`)
    Cancel {
        /// Job / activity ID
        id: String,
        /// Optional workflow runId override
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
        /// Cancellation reason
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Update a job's priority tier (`p1`..`p4`), exact priority, or relative delta
    #[command(visible_alias = "reprioritize")]
    Priority {
        /// Job / activity ID
        id: String,
        /// Optional workflow runId override
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
        /// Priority tier (`p1`, `p2`, `p3`, `p4`, or `urgent`/`high`/`normal`/`low`)
        #[arg(long, alias = "class")]
        tier: Option<String>,
        /// Exact numeric priority (higher wins)
        #[arg(long)]
        priority: Option<i64>,
        /// Relative priority step (e.g. `+1` higher, `-1` lower)
        #[arg(long, allow_hyphen_values = true)]
        delta: Option<i64>,
        /// Audit reason for the priority change
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Pause a queued or running fleet job (`POST /v1/compute/fleet/jobs/{id}/pause`)
    Pause {
        /// Job / activity ID
        id: String,
        /// Optional workflow runId override
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
        /// Reason for pausing the job
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Resume a paused fleet job (`POST /v1/compute/fleet/jobs/{id}/resume`)
    Resume {
        /// Job / activity ID
        id: String,
        /// Optional workflow runId override
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
        /// Reason for resuming the job
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Retry a failed or canceled fleet job (`POST /v1/compute/fleet/jobs/{id}/retry`)
    Retry {
        /// Job / activity ID
        id: String,
        /// Optional workflow runId override
        #[arg(long = "run-id", alias = "run")]
        run_id: Option<String>,
        /// Reason for retrying the job
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
    },
    /// Drain (pause claims on) or resume a linked fleet worker (`POST /v1/compute/fleet/workers/{worker}/pause|resume`)
    Drain {
        /// Linked machine / worker ID (e.g. `dgx`, `evo`)
        worker: String,
        /// Resume accepting jobs on this worker instead of draining
        #[arg(long)]
        resume: bool,
        /// Audit reason for draining/resuming the worker
        #[arg(long)]
        reason: Option<String>,
        /// Workflow namespace (default: `gpu-jobs`)
        #[arg(long)]
        namespace: Option<String>,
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

fn encode_query(pairs: &[(String, String)]) -> Vec<String> {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect()
}

fn push_limit(q: &mut Vec<(String, String)>, limit: Option<u64>) {
    if let Some(n) = limit {
        q.push(("limit".to_string(), n.to_string()));
    }
}

fn apply_limit(mut val: Value, limit: Option<u64>) -> Value {
    let Some(lim) = limit.map(|n| n as usize) else {
        return val;
    };
    if let Some(arr) = val.as_array_mut() {
        arr.truncate(lim);
        return val;
    }
    if let Some(obj) = val.as_object_mut() {
        for key in [
            "data",
            "activities",
            "jobs",
            "runs",
            "studies",
            "programs",
            "hypotheses",
            "machines",
            "workers",
            "leaderboard",
            "rankings",
        ] {
            if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                arr.truncate(lim);
                break;
            }
        }
    }
    val
}

fn is_not_found_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpStatusError>()
        .is_some_and(|e| e.status == 404)
}

fn is_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpStatusError>()
        .is_some_and(|e| matches!(e.status, 401 | 403))
}

fn validate_workflow_segment<'a>(label: &str, raw: &'a str) -> Result<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.starts_with(':')
        || trimmed.contains('/')
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        bail!("invalid {label} {raw:?}");
    }
    Ok(trimmed)
}

fn tier_to_priority(tier: &str) -> Option<(i64, &'static str)> {
    match tier.trim().to_ascii_lowercase().as_str() {
        "p1" | "urgent" | "critical" => Some((100, "p1")),
        "p2" | "high" => Some((75, "p2")),
        "p3" | "normal" | "default" => Some((50, "p3")),
        "p4" | "low" | "background" => Some((25, "p4")),
        _ => None,
    }
}

fn workflow_activities_path(namespace: &str) -> Result<String> {
    let ns = validate_workflow_segment("namespace", namespace)?;
    Ok(format!("/v1/workflow/namespaces/{}/activities", enc(ns)))
}

fn extract_job_run_id(resp: &Value, activity_id: &str) -> Option<String> {
    let items = resp
        .get("activities")
        .and_then(Value::as_array)
        .or_else(|| {
            resp.get("data")
                .and_then(|d| d.get("activities"))
                .and_then(Value::as_array)
        })
        .or_else(|| resp.get("data").and_then(Value::as_array))
        .or_else(|| resp.as_array())?;

    for item in items {
        let matched = ["activityId", "activity_id", "id"]
            .iter()
            .filter_map(|k| item.get(*k).and_then(Value::as_str))
            .any(|v| v == activity_id);
        if matched {
            if let Some(run_id) = ["runId", "run_id"]
                .iter()
                .filter_map(|k| item.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .find(|s| !s.is_empty())
            {
                return Some(run_id.to_string());
            }
        }
    }
    None
}

async fn resolve_job_run_id(
    seam: &Seam,
    namespace: &str,
    id: &str,
    explicit: Option<&str>,
) -> Result<String> {
    if let Some(run_id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(validate_workflow_segment("run_id", run_id)?.to_string());
    }
    let path = workflow_activities_path(namespace)?;
    let list = seam
        .send_json(Method::GET, &path, &[], None, "resolve fleet job run_id")
        .await;
    match list {
        Ok(val) => Ok(extract_job_run_id(&val, id).unwrap_or_else(|| id.to_string())),
        Err(e) if is_auth_error(&e) => Err(e),
        Err(_) => Ok(id.to_string()),
    }
}

fn normalize_job_record(mut val: Value, id: &str) -> Value {
    if !val.is_object() {
        val = json!({});
    }
    let state = val
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| val.get("state").and_then(Value::as_str))
        .map(str::to_owned);
    if let Some(map) = val.as_object_mut() {
        map.entry("id".to_string()).or_insert_with(|| json!(id));
        if let Some(s) = state {
            map.entry("status".to_string()).or_insert_with(|| json!(s));
            map.entry("state".to_string()).or_insert_with(|| json!(s));
        }
    }
    val
}

fn is_active_job(item: &Value) -> bool {
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| item.get("state").and_then(Value::as_str))
        .unwrap_or("")
        .to_ascii_uppercase();
    !status.contains("COMPLETED")
        && !status.contains("FAILED")
        && !status.contains("CANCELED")
        && !status.contains("CANCELLED")
        && !status.contains("TIMED_OUT")
}

pub(crate) async fn list_science_jobs(
    seam: &Seam,
    namespace: &str,
    active: bool,
    cursor: Option<&str>,
    limit: Option<u64>,
) -> Result<Value> {
    let path = workflow_activities_path(namespace)?;
    let mut q = Vec::new();
    if let Some(c) = cursor.map(str::trim).filter(|s| !s.is_empty()) {
        q.push(("cursor".to_string(), c.to_string()));
    }
    if !active {
        if let Some(n) = limit {
            q.push(("pageSize".to_string(), n.to_string()));
        }
    }
    let mut val = seam
        .send_json(
            Method::GET,
            &path,
            &encode_query(&q),
            None,
            "list science fleet jobs",
        )
        .await?;
    if active {
        if let Some(arr) = val.as_array_mut() {
            arr.retain(is_active_job);
        } else if let Some(obj) = val.as_object_mut() {
            for key in ["activities", "jobs", "data"] {
                if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                    arr.retain(is_active_job);
                    break;
                }
            }
        }
    }
    Ok(apply_limit(val, limit))
}

pub(crate) async fn get_science_job(
    seam: &Seam,
    namespace: &str,
    id: &str,
    explicit_run_id: Option<&str>,
) -> Result<Value> {
    let id = validate_workflow_segment("job id", id)?;
    let base = workflow_activities_path(namespace)?;
    let run_id = resolve_job_run_id(seam, namespace, id, explicit_run_id).await?;
    let path = format!("{base}/{}/{}", enc(id), enc(&run_id));
    let val = seam
        .send_json(Method::GET, &path, &[], None, "describe science fleet job")
        .await?;
    Ok(normalize_job_record(val, id))
}

pub(crate) async fn cancel_science_job(
    seam: &Seam,
    namespace: &str,
    id: &str,
    explicit_run_id: Option<&str>,
    reason: Option<&str>,
) -> Result<Value> {
    let id = validate_workflow_segment("job id", id)?;
    let base = workflow_activities_path(namespace)?;
    let run_id = resolve_job_run_id(seam, namespace, id, explicit_run_id).await?;
    let path = format!("{base}/{}/{}/cancel", enc(id), enc(&run_id));
    let reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cancelled via cli");
    seam.send_json(
        Method::POST,
        &path,
        &[],
        Some(json!({ "reason": reason })),
        "cancel science fleet job",
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_science_job_priority(
    seam: &Seam,
    namespace: &str,
    id: &str,
    explicit_run_id: Option<&str>,
    tier: Option<&str>,
    priority: Option<i64>,
    delta: Option<i64>,
    reason: Option<&str>,
) -> Result<Value> {
    let id = validate_workflow_segment("job id", id)?;
    let normalized_tier = match tier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let Some((p, canon)) = tier_to_priority(raw) else {
                bail!("invalid priority tier {raw:?}; must be one of: p1, p2, p3, p4 (or urgent, high, normal, low)");
            };
            Some((p, canon))
        }
        None => None,
    };
    if normalized_tier.is_none() && priority.is_none() && delta.is_none() {
        bail!("jobs priority requires at least one of --tier, --priority, or --delta");
    }

    let mut payload = Map::new();
    if let Some(run) = explicit_run_id.map(str::trim).filter(|s| !s.is_empty()) {
        payload.insert("run".into(), json!(validate_workflow_segment("run_id", run)?));
    }
    if let Some((_, canon)) = normalized_tier {
        payload.insert("tier".into(), json!(canon));
    }
    if let Some(p) = priority {
        payload.insert("priority".into(), json!(p));
    }
    if let Some(d) = delta {
        payload.insert("delta".into(), json!(d));
    }
    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        payload.insert("reason".into(), json!(r));
    }

    let fleet_path = format!("/v1/compute/fleet/jobs/{}/priority", enc(id));
    match seam
        .send_json(
            Method::POST,
            &fleet_path,
            &[],
            Some(Value::Object(payload)),
            "update science fleet job priority",
        )
        .await
    {
        Ok(val) => Ok(val),
        Err(e) if is_science_unavailable_error(&e) => {
            let Some(num) = priority.or_else(|| normalized_tier.map(|(p, _)| p)) else {
                return Err(e);
            };
            let base = workflow_activities_path(namespace)?;
            let run_id = resolve_job_run_id(seam, namespace, id, explicit_run_id).await?;
            let fb_path = format!("{base}/{}/{}/priority", enc(id), enc(&run_id));
            let mut fb = json!({ "priority": num });
            if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
                fb["reason"] = json!(r);
            }
            seam.send_json(
                Method::POST,
                &fb_path,
                &[],
                Some(fb),
                "update science activity priority (fallback)",
            )
            .await
        }
        Err(e) => Err(e),
    }
}

pub(crate) async fn control_science_job(
    seam: &Seam,
    namespace: &str,
    id: &str,
    explicit_run_id: Option<&str>,
    verb: &str,
    reason: Option<&str>,
) -> Result<Value> {
    let id = validate_workflow_segment("job id", id)?;
    let run_id = match explicit_run_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => validate_workflow_segment("run_id", r)?.to_string(),
        None => id.to_string(),
    };
    let reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("updated via cli");
    let fleet_path = format!("/v1/compute/fleet/jobs/{}/{verb}", enc(id));
    match seam
        .send_json(
            Method::POST,
            &fleet_path,
            &[],
            Some(json!({ "run": run_id, "reason": reason })),
            &format!("{verb} science fleet job"),
        )
        .await
    {
        Ok(val) => Ok(val),
        Err(e) if is_science_unavailable_error(&e) => {
            let base = workflow_activities_path(namespace)?;
            let resolved_run = resolve_job_run_id(seam, namespace, id, explicit_run_id).await?;
            let fb_path = format!("{base}/{}/{}/{verb}", enc(id), enc(&resolved_run));
            seam.send_json(
                Method::POST,
                &fb_path,
                &[],
                Some(json!({ "reason": reason })),
                &format!("{verb} science activity (fallback)"),
            )
            .await
        }
        Err(e) => Err(e),
    }
}

pub(crate) async fn drain_science_worker(
    seam: &Seam,
    namespace: &str,
    worker: &str,
    resume: bool,
    reason: Option<&str>,
) -> Result<Value> {
    let worker = validate_workflow_segment("worker", worker)?;
    let verb = if resume { "resume" } else { "pause" };
    let reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("updated via cli");
    let fleet_path = format!("/v1/compute/fleet/workers/{}/{verb}", enc(worker));
    match seam
        .send_json(
            Method::POST,
            &fleet_path,
            &[],
            Some(json!({ "reason": reason })),
            if resume {
                "resume fleet worker"
            } else {
                "drain fleet worker"
            },
        )
        .await
    {
        Ok(val) => Ok(val),
        Err(e) if is_science_unavailable_error(&e) => {
            let ns = validate_workflow_segment("namespace", namespace)?;
            let queue = format!("worker:{worker}");
            let fb_path = format!(
                "/v1/workflow/namespaces/{}/task-queues/{}/{verb}",
                enc(ns),
                enc(&queue)
            );
            seam.send_json(
                Method::POST,
                &fb_path,
                &[],
                Some(json!({ "reason": reason })),
                "pause/resume worker task queue (fallback)",
            )
            .await
        }
        Err(e) => Err(e),
    }
}

fn machine_rows(body: &Value, key: &str) -> Option<Vec<Value>> {
    let primary = body.as_array().or_else(|| body[key].as_array());
    primary
        .filter(|a| !a.is_empty())
        .or_else(|| body["data"].as_array())
        .or(primary)
        .map(|list| list.iter().filter(|v| v.is_object()).cloned().collect())
}

fn row_text<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

fn pick_str<'a>(fields: &[&'a str]) -> &'a str {
    fields
        .iter()
        .copied()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

fn row_strings(value: &Value) -> Vec<String> {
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

fn row_busy(row: &Value) -> Option<(bool, String)> {
    let reason = pick_str(&[
        row_text(row, "busyReason"),
        row_text(row, "busy_reason"),
        row_text(row, "lastBusyReason"),
    ]);
    if let Some(flag) = row.get("busy").and_then(Value::as_bool) {
        return Some((flag, reason.to_owned()));
    }
    if let Some(n) = row.get("running").and_then(Value::as_u64).filter(|n| *n > 0) {
        return Some((true, format!("active_sessions:{n}")));
    }
    let status = pick_str(&[row_text(row, "status"), row_text(row, "state")]);
    (status.eq_ignore_ascii_case("busy") || !reason.is_empty())
        .then(|| (true, reason.to_owned()))
}

fn row_presence(row: &Value) -> Option<(bool, String)> {
    [
        row,
        row.get("input").unwrap_or(&Value::Null),
        row.get("details").unwrap_or(&Value::Null),
        row.get("result").unwrap_or(&Value::Null),
    ]
    .into_iter()
    .find_map(row_busy)
}

fn parse_size_bytes(raw: &str) -> u64 {
    let s = raw.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num_str = &s[..split];
    if num_str.is_empty() {
        return 0;
    }
    let Ok(num) = num_str.parse::<f64>() else {
        return 0;
    };
    let unit: u64 = match s[split..].trim().to_ascii_lowercase().as_str() {
        "tib" | "tb" => 1 << 40,
        "gib" | "gb" | "g" => 1 << 30,
        "mib" | "mb" | "m" => 1 << 20,
        "kib" | "kb" | "k" => 1 << 10,
        "" => 1,
        _ => return 0,
    };
    (num * unit as f64) as u64
}

fn parse_memory_value(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|x| x as u64))
        .unwrap_or_else(|| parse_size_bytes(value.as_str().unwrap_or_default()))
}

fn parse_capacity_hint(capacity: &str) -> (u64, u64) {
    let tokens: Vec<&str> = capacity
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | ',' | '(' | ')'))
        .filter(|t| !t.is_empty())
        .collect();
    let mut cpus = 0u64;
    let mut mem = 0u64;
    for i in 0..tokens.len() {
        let tok = tokens[i];
        let lower = tok.to_ascii_lowercase();
        if cpus == 0 {
            if let Some(next) = tokens.get(i + 1) {
                let nl = next.to_ascii_lowercase();
                if matches!(nl.as_str(), "vcpu" | "vcpus" | "cpu" | "cpus" | "core" | "cores") {
                    if let Ok(n) = tok.parse::<u64>() {
                        cpus = n;
                    }
                }
            }
            if cpus == 0 {
                if let Some(prefix) = lower
                    .strip_suffix("vcpus")
                    .or_else(|| lower.strip_suffix("vcpu"))
                    .or_else(|| lower.strip_suffix("cpus"))
                    .or_else(|| lower.strip_suffix("cpu"))
                    .or_else(|| lower.strip_suffix("cores"))
                    .or_else(|| lower.strip_suffix("core"))
                {
                    if let Ok(n) = prefix.parse::<u64>() {
                        cpus = n;
                    }
                }
            }
        }
        if mem == 0 {
            let has_unit_suffix = ["tib", "tb", "gib", "gb", "mib", "mb", "g", "m"]
                .iter()
                .any(|u| lower.ends_with(u) && lower.len() > u.len());
            if has_unit_suffix {
                mem = parse_size_bytes(tok);
            } else if let Some(next) = tokens.get(i + 1) {
                let nl = next.to_ascii_lowercase();
                if matches!(nl.as_str(), "tib" | "tb" | "gib" | "gb" | "mib" | "mb") {
                    mem = parse_size_bytes(&format!("{tok}{next}"));
                }
            }
        }
    }
    (cpus, mem)
}

fn infer_backends(row: &Value) -> Vec<String> {
    let mut found: BTreeSet<String> = row_strings(&row["backends"])
        .into_iter()
        .map(|b| b.to_ascii_uppercase())
        .collect();
    found.insert("CPU".to_owned());
    let os = pick_str(&[row_text(row, "os"), row_text(&row["spec"], "os")]).to_ascii_lowercase();
    let hint = [
        row_strings(&row["capabilities"]).join(" "),
        row_text(row, "capacity").to_owned(),
        row_text(row, "label").to_owned(),
        row_text(row, "cpuModel").to_owned(),
    ]
    .join(" ")
    .to_ascii_lowercase();
    let gpu = [&row["gpus"], &row["spec"]["gpus"]]
        .into_iter()
        .filter_map(Value::as_array)
        .find(|arr| !arr.is_empty())
        .into_iter()
        .flatten()
        .flat_map(|g| [row_text(g, "name"), row_text(g, "arch"), row_text(g, "vendor")])
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let has = |s: &str, keys: &[&str]| keys.iter().any(|k| s.contains(k));
    let cuda = ["cuda", "nvidia", "gb10", "gh200", "h100", "h200", "a100", "b200", "rtx"];
    if has(&hint, &cuda) || has(&gpu, &cuda) || has(&gpu, &["geforce", "tesla", "sm_"]) {
        found.insert("CUDA".to_owned());
    }
    if matches!(os.as_str(), "darwin" | "macos" | "ios")
        || has(
            &hint,
            &["metal", "apple m1", "apple m2", "apple m3", "apple m4", "m1 max", "m4 max"],
        )
        || has(&gpu, &["apple", "metal", "m1", "m2", "m3", "m4"])
    {
        found.insert("METAL".to_owned());
    }
    if has(&hint, &["rocm", "hip", "strix", "gfx11", "radeon", "instinct", "ryzen ai max"])
        || has(&gpu, &["amd", "radeon", "instinct", "rocm", "gfx", "mi2", "mi3", "strix"])
    {
        found.insert("ROCM".to_owned());
    }
    if has(&hint, &["vulkan", "strix", "gfx11", "radeon", "ryzen ai max"])
        || has(&gpu, &["vulkan", "radeon", "gfx", "strix"])
    {
        found.insert("VULKAN".to_owned());
    }
    let mut result: Vec<String> = ["CUDA", "ROCM", "METAL", "VULKAN", "CPU"]
        .into_iter()
        .filter_map(|b| found.take(b))
        .collect();
    result.extend(found);
    result
}

#[derive(Debug, Clone, Serialize)]
struct DiscoveredMachine {
    id: String,
    hostname: String,
    status: String,
    os: String,
    arch: String,
    cpus: u64,
    memory_bytes: u64,
    memory_gb: f64,
    capacity: String,
    gpus: Vec<Value>,
    capabilities: Vec<String>,
    backends: Vec<String>,
    job_queue: String,
    task_queue: String,
    busy: bool,
    busy_reason: String,
}

impl DiscoveredMachine {
    fn from_row(row: &Value, target: bool) -> Option<Self> {
        let label = row_text(row, "label");
        let raw_id = row_text(row, "id");
        let host = row_text(row, "host");
        let hostname = row_text(row, "hostname");
        let id = if !target {
            pick_str(&[raw_id, hostname])
        } else if !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            label
        } else {
            pick_str(&[host, hostname, raw_id, label])
        };
        if id.is_empty() {
            return None;
        }
        let spec = if target { &row["spec"] } else { row };
        let capacity = row_text(row, "capacity");
        let (cap_cpu, cap_mem) = if target {
            parse_capacity_hint(capacity)
        } else {
            (0, 0)
        };
        let cpus = [&spec["cpus"], &row["cpus"]]
            .into_iter()
            .filter_map(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .find(|&n| n > 0)
            .unwrap_or(cap_cpu);
        let extract_gpus = |v: &Value| -> Vec<Value> {
            v.get("gpus")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|g| g.is_object())
                .cloned()
                .collect()
        };
        let mut devices = extract_gpus(spec);
        if target && devices.is_empty() {
            devices = extract_gpus(row);
        }
        let mut mem = parse_memory_value(&spec["memory"]);
        if mem == 0 {
            mem = cap_mem;
        }
        if mem == 0 {
            mem = devices
                .iter()
                .map(|g| parse_memory_value(&g["memoryTotal"]))
                .max()
                .unwrap_or_default();
        }
        let mut capabilities = row_strings(&row["capabilities"]);
        if target && capabilities.is_empty() {
            capabilities = ["research.bench", "research.tick", "hanzod.run"]
                .map(str::to_owned)
                .to_vec();
        }
        let mut queue = format!("gpu:{id}");
        if !target {
            let advertised = pick_str(&[row_text(row, "jobQueue"), row_text(row, "taskQueue")]);
            if !advertised.is_empty() {
                queue = advertised.to_owned();
            }
        }
        let (busy, busy_reason) = row_busy(row).unwrap_or_default();
        Some(Self {
            id: id.to_owned(),
            hostname: pick_str(&[if target { host } else { hostname }, id]).to_owned(),
            status: pick_str(&[
                row_text(row, "status"),
                if target { "offline" } else { "unknown" },
            ])
            .to_owned(),
            os: pick_str(&[row_text(spec, "os"), row_text(row, "os")]).to_owned(),
            arch: pick_str(&[row_text(spec, "arch"), row_text(row, "arch")]).to_owned(),
            cpus,
            memory_bytes: mem,
            memory_gb: ((mem as f64 / 1_073_741_824.0) * 100.0).round() / 100.0,
            capacity: capacity.to_owned(),
            gpus: devices,
            capabilities,
            backends: infer_backends(row),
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

    fn matches(
        &self,
        backend: Option<&str>,
        capability: Option<&str>,
        include_offline: bool,
        exclude_busy: bool,
    ) -> bool {
        let online = matches!(
            self.status.to_ascii_lowercase().as_str(),
            "online" | "ready" | "idle" | "busy" | "running" | "active"
        );
        (online || include_offline)
            && (!self.busy || !exclude_busy)
            && backend.is_none_or(|b| self.backends.iter().any(|s| s.eq_ignore_ascii_case(b)))
            && capability
                .is_none_or(|c| self.capabilities.iter().any(|s| s.eq_ignore_ascii_case(c)))
    }
}

fn discover_machines(
    workers: &[Value],
    targets: &[Value],
    backend: Option<&str>,
    capability: Option<&str>,
    include_offline: bool,
    exclude_busy: bool,
    limit: Option<u64>,
) -> Value {
    let mut machines: Vec<DiscoveredMachine> = Vec::new();
    let mut aliases: HashMap<String, usize> = HashMap::new();
    for (target, rows) in [(false, workers), (true, targets)] {
        for row in rows {
            let Some(m) = DiscoveredMachine::from_row(row, target) else {
                continue;
            };
            let id = m.id.to_lowercase();
            let host = m.hostname.to_lowercase();
            let raw = row_text(row, "id").to_lowercase();
            if target {
                if let Some(&i) = aliases
                    .get(&id)
                    .or_else(|| aliases.get(&host))
                    .or_else(|| aliases.get(&raw))
                {
                    machines[i].supplement(m);
                    continue;
                }
            }
            let idx = aliases
                .get(&id)
                .copied()
                .filter(|&i| machines[i].id.eq_ignore_ascii_case(&id))
                .unwrap_or(machines.len());
            if !target {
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
    let backend = backend.map(str::trim).filter(|s| !s.is_empty());
    let capability = capability.map(str::trim).filter(|s| !s.is_empty());
    machines.retain(|m| m.matches(backend, capability, include_offline, exclude_busy));
    if let Some(n) = limit {
        machines.truncate(n as usize);
    }
    json!(machines)
}

pub(crate) async fn fetch_science_machines(
    seam: &Seam,
    backend: Option<&str>,
    capability: Option<&str>,
    include_offline: bool,
    exclude_busy: bool,
    limit: Option<u64>,
) -> Result<Value> {
    let (fleet_res, targets_res) = tokio::join!(
        seam.send_json(
            Method::GET,
            "/v1/compute/fleet/workers",
            &[],
            None,
            "list fleet workers",
        ),
        seam.send_json(
            Method::GET,
            "/v1/agent/targets",
            &[],
            None,
            "list agent targets",
        ),
    );
    let fleet_res = match fleet_res {
        Err(e) if is_auth_error(&e) => return Err(e),
        other => other,
    };
    let targets_res = match targets_res {
        Err(e) if is_auth_error(&e) => return Err(e),
        other => other,
    };
    if fleet_res.is_err() && targets_res.is_err() {
        return Err(fleet_res.unwrap_err());
    }
    let mut workers = fleet_res
        .ok()
        .and_then(|v| machine_rows(&v, "workers"))
        .unwrap_or_default();
    let targets = targets_res
        .ok()
        .and_then(|v| machine_rows(&v, "targets"))
        .unwrap_or_default();

    for row in &mut workers {
        let id = pick_str(&[row_text(row, "id"), row_text(row, "hostname")]).to_owned();
        if id.is_empty() || matches!(id.as_str(), "." | "..") || row_busy(row).is_some() {
            continue;
        }
        let path = format!(
            "/v1/workflow/namespaces/fleet/activities/{}/{}",
            enc(&id),
            enc(&id)
        );
        if let Ok(body) = seam
            .send_json(Method::GET, &path, &[], None, "probe fleet worker presence")
            .await
        {
            if let Some((flag, reason)) = row_presence(&body) {
                row["busy"] = json!(flag);
                row["busyReason"] = json!(reason);
            }
        }
    }

    Ok(discover_machines(
        &workers,
        &targets,
        backend,
        capability,
        include_offline,
        exclude_busy,
        limit,
    ))
}

fn record_matches_id(item: &Value, id: &str) -> bool {
    ["id", "run_id", "study_id", "activityId", "activity_id"]
        .iter()
        .filter_map(|k| item.get(*k).and_then(Value::as_str))
        .any(|v| v == id)
}

fn extract_matched_record(val: &Value, id: &str) -> Option<Value> {
    if let Some(arr) = val.as_array() {
        return arr.iter().find(|item| record_matches_id(item, id)).cloned();
    }
    let obj = val.as_object()?;
    for key in ["data", "runs", "studies", "items"] {
        if let Some(container) = obj.get(key) {
            if let Some(arr) = container.as_array() {
                return arr.iter().find(|item| record_matches_id(item, id)).cloned();
            }
            if container.is_object() {
                let has_any_id = ["id", "run_id", "study_id"]
                    .iter()
                    .any(|k| container.get(*k).and_then(Value::as_str).is_some());
                return (!has_any_id || record_matches_id(container, id))
                    .then(|| container.clone());
            }
            return None;
        }
    }
    if obj.is_empty() || obj.contains_key("error") {
        return None;
    }
    let has_any_id = ["id", "run_id", "study_id"]
        .iter()
        .any(|k| obj.get(*k).and_then(Value::as_str).is_some());
    (!has_any_id || record_matches_id(val, id)).then(|| val.clone())
}

/// Resolve `hanzo science status <id>` in order: run -> study -> job.
pub(crate) async fn resolve_science_status(
    seam: &Seam,
    id: &str,
    project: Option<&str>,
    namespace: &str,
    run_id: Option<&str>,
) -> Result<Value> {
    let id = validate_workflow_segment("id", id)?;
    let mut q = vec![("id".to_string(), id.to_string())];
    if let Some(p) = project.map(str::trim).filter(|s| !s.is_empty()) {
        q.push(("project".to_string(), p.to_string()));
    }

    // 1. Run
    match send_with_fallback(
        seam,
        Method::GET,
        "/v1/science/runs",
        &q,
        None,
        "/v1/research/runs",
        &q,
        None,
        "fetch science run status",
    )
    .await
    {
        Ok(val) => {
            if let Some(record) = extract_matched_record(&val, id) {
                return Ok(json!({ "id": id, "kind": "run", "result": record }));
            }
        }
        Err(e) if is_science_unavailable_error(&e) => {}
        Err(e) => return Err(e),
    }

    // 2. Study
    match send_with_fallback(
        seam,
        Method::GET,
        "/v1/science/studies",
        &q,
        None,
        "/v1/research/studies",
        &q,
        None,
        "fetch science study status",
    )
    .await
    {
        Ok(val) => {
            if let Some(record) = extract_matched_record(&val, id) {
                return Ok(json!({ "id": id, "kind": "study", "result": record }));
            }
        }
        Err(e) if is_science_unavailable_error(&e) => {}
        Err(e) => return Err(e),
    }

    // 3. Job
    match get_science_job(seam, namespace, id, run_id).await {
        Ok(job) => Ok(json!({ "id": id, "kind": "job", "result": job })),
        Err(e) if is_not_found_error(&e) => {
            bail!("no science run, study, or job found with id {id:?}")
        }
        Err(e) => Err(e),
    }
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
            backend,
            capability,
            include_offline,
            exclude_busy,
            limit,
            json,
        }) => {
            let val = fetch_science_machines(
                &seam,
                backend.as_deref(),
                capability.as_deref(),
                include_offline,
                exclude_busy,
                limit,
            )
            .await?;
            emit(&val, json || default_json)
        }
        Some(ScienceCommand::Jobs {
            action,
            namespace: parent_ns,
            active: parent_active,
            cursor: parent_cursor,
            limit: parent_limit,
            json,
        }) => {
            let as_json = json || default_json;
            let resolve_ns = |sub_ns: Option<String>| {
                sub_ns
                    .or_else(|| parent_ns.clone())
                    .unwrap_or_else(|| "gpu-jobs".to_string())
            };
            match action {
                None => {
                    let ns = resolve_ns(None);
                    let val = list_science_jobs(
                        &seam,
                        &ns,
                        parent_active,
                        parent_cursor.as_deref(),
                        parent_limit,
                    )
                    .await?;
                    emit(&val, as_json)
                }
                Some(JobAction::List {
                    namespace,
                    active,
                    cursor,
                    limit,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = list_science_jobs(
                        &seam,
                        &ns,
                        active || parent_active,
                        cursor.as_deref().or(parent_cursor.as_deref()),
                        limit.or(parent_limit),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Get {
                    id,
                    run_id,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = get_science_job(&seam, &ns, &id, run_id.as_deref()).await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Cancel {
                    id,
                    run_id,
                    reason,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = cancel_science_job(
                        &seam,
                        &ns,
                        &id,
                        run_id.as_deref(),
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Priority {
                    id,
                    run_id,
                    tier,
                    priority,
                    delta,
                    reason,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = update_science_job_priority(
                        &seam,
                        &ns,
                        &id,
                        run_id.as_deref(),
                        tier.as_deref(),
                        priority,
                        delta,
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Pause {
                    id,
                    run_id,
                    reason,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = control_science_job(
                        &seam,
                        &ns,
                        &id,
                        run_id.as_deref(),
                        "pause",
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Resume {
                    id,
                    run_id,
                    reason,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = control_science_job(
                        &seam,
                        &ns,
                        &id,
                        run_id.as_deref(),
                        "resume",
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Retry {
                    id,
                    run_id,
                    reason,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = control_science_job(
                        &seam,
                        &ns,
                        &id,
                        run_id.as_deref(),
                        "retry",
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
                Some(JobAction::Drain {
                    worker,
                    resume,
                    reason,
                    namespace,
                    json: j,
                }) => {
                    let ns = resolve_ns(namespace);
                    let val = drain_science_worker(
                        &seam,
                        &ns,
                        &worker,
                        resume,
                        reason.as_deref(),
                    )
                    .await?;
                    emit(&val, as_json || j)
                }
            }
        }
        Some(ScienceCommand::Status {
            id,
            project,
            namespace,
            run_id,
            json,
        }) => {
            let val = resolve_science_status(
                &seam,
                &id,
                project.as_deref(),
                &namespace,
                run_id.as_deref(),
            )
            .await?;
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
            limit,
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
            push_limit(&mut q, limit);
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
            emit(&apply_limit(val, limit), json || default_json)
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
    fn parses_science_parity_subcommands_plural_aliases_and_limit_flags() {
        let cases: &[&[&str]] = &[
            // Plural aliases with --limit and --json (both direct and with `list`)
            &["hanzo", "programs", "--limit", "5", "--json"],
            &["hanzo", "programs", "list", "--limit", "3", "--json"],
            &["hanzo", "studies", "--limit", "10", "--json"],
            &["hanzo", "studies", "list", "--program", "zen", "--limit", "4"],
            &["hanzo", "hypotheses", "--limit", "7", "--json"],
            &["hanzo", "hypotheses", "list", "--limit", "2"],
            &["hanzo", "runs", "--limit", "20", "--json"],
            &["hanzo", "runs", "list", "--study", "s1", "--limit", "15", "--json"],
            &["hanzo", "correlate", "--benchmark", "gpqa", "--limit", "8", "--json"],
            // Machines
            &["hanzo", "machines"],
            &[
                "hanzo",
                "machines",
                "--backend",
                "CUDA",
                "--capability",
                "research.bench",
                "--include-offline",
                "--exclude-busy",
                "--limit",
                "5",
                "--json",
            ],
            &["hanzo", "fleet", "--json"],
            // Jobs (default + all 8 subcommands)
            &["hanzo", "jobs"],
            &["hanzo", "jobs", "--active", "--limit", "10", "--json"],
            &["hanzo", "jobs", "list", "--namespace", "gpu-jobs", "--limit", "25", "--json"],
            &["hanzo", "jobs", "ls", "--active"],
            &["hanzo", "jobs", "get", "job-1", "--json"],
            &["hanzo", "jobs", "describe", "job-1", "--run-id", "run-9"],
            &["hanzo", "jobs", "cancel", "job-1", "--reason", "superseded", "--json"],
            &["hanzo", "jobs", "priority", "job-1", "--tier", "p1", "--reason", "urgent", "--json"],
            &["hanzo", "jobs", "priority", "job-1", "--delta", "-1"],
            &["hanzo", "jobs", "priority", "job-1", "--priority", "90"],
            &["hanzo", "jobs", "pause", "job-1", "--reason", "maint", "--json"],
            &["hanzo", "jobs", "resume", "job-1", "--json"],
            &["hanzo", "jobs", "retry", "job-1", "--reason", "rerun", "--json"],
            &["hanzo", "jobs", "drain", "dgx", "--reason", "upgrade", "--json"],
            &["hanzo", "jobs", "drain", "dgx", "--resume", "--json"],
            // Status
            &["hanzo", "status", "run-123"],
            &["hanzo", "status", "study-1", "--project", "zen", "--namespace", "gpu-jobs", "--json"],
        ];
        for argv in cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse {argv:?}: {err}");
            }
        }

        // Verify --limit 0 is rejected fail-closed
        for bad in [
            vec!["hanzo", "runs", "--limit", "0"],
            vec!["hanzo", "studies", "list", "--limit", "0"],
            vec!["hanzo", "jobs", "--limit", "0"],
            vec!["hanzo", "machines", "--limit", "0"],
        ] {
            assert!(
                TestCli::try_parse_from(&bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn apply_limit_truncates_arrays_and_wrapped_collections() {
        let wrapped = json!({"data": [1, 2, 3, 4], "total": 4});
        assert_eq!(apply_limit(wrapped, Some(2))["data"], json!([1, 2]));
        let acts = json!({"activities": [{"id": "a"}, {"id": "b"}, {"id": "c"}]});
        assert_eq!(
            apply_limit(acts, Some(1))["activities"],
            json!([{"id": "a"}])
        );
        let bare = json!([10, 20, 30]);
        assert_eq!(apply_limit(bare, Some(2)), json!([10, 20]));
    }

    #[test]
    fn discover_machines_merges_aliases_filters_and_applies_limit() {
        let workers = [
            json!({
                "id": "dgx-hanzod",
                "hostname": "dgx",
                "status": "online",
                "jobQueue": "gpu:dgx",
                "capabilities": ["research.bench", "research.tick"],
                "busy": false
            }),
            json!({
                "id": "evo-hanzod",
                "hostname": "evo",
                "status": "online",
                "jobQueue": "gpu:evo",
                "capabilities": ["research.bench"],
                "busy": true,
                "busyReason": "training"
            }),
        ];
        let targets = [
            json!({
                "label": "dgx",
                "capacity": "20 vCPU / 128G",
                "spec": {"gpus": [{"name": "NVIDIA GB10"}]}
            }),
            json!({
                "label": "evo",
                "spec": {"gpus": [{"name": "AMD gfx1151", "memoryTotal": "104448 MiB"}]}
            }),
            json!({
                "label": "offline-box",
                "status": "offline",
                "spec": {"os": "darwin"}
            }),
        ];

        let all_online = discover_machines(&workers, &targets, None, None, false, false, None);
        assert_eq!(all_online.as_array().unwrap().len(), 2);
        assert_eq!(all_online[0]["id"], json!("dgx-hanzod"));
        assert_eq!(all_online[0]["cpus"], json!(20));
        assert_eq!(all_online[0]["memory_gb"], json!(128.0));
        assert_eq!(all_online[0]["backends"], json!(["CUDA", "CPU"]));
        assert_eq!(all_online[1]["memory_gb"], json!(102.0));
        assert_eq!(all_online[1]["backends"], json!(["ROCM", "VULKAN", "CPU"]));

        let idle_only = discover_machines(&workers, &targets, Some("cuda"), None, false, true, None);
        assert_eq!(idle_only.as_array().unwrap().len(), 1);
        assert_eq!(idle_only[0]["id"], json!("dgx-hanzod"));

        let limited = discover_machines(&workers, &targets, None, None, true, false, Some(1));
        assert_eq!(limited.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn status_resolves_run_then_study_then_job_and_fails_closed_on_403() {
        let (base_url, reqs) = spawn_mock_dispatch_server(|req| {
            let p = req.path.as_str();
            if p == "/v1/science/runs?id=run-1" {
                return (200, json!({"data": [{"id": "run-1", "completion": "complete"}]}));
            }
            if p.starts_with("/v1/science/runs?id=") {
                return (200, json!({"data": []}));
            }
            if p == "/v1/science/studies?id=study-1" {
                return (200, json!({"data": [{"id": "study-1", "title": "Parity Study"}]}));
            }
            if p == "/v1/science/studies?id=forbidden-id" {
                return (403, json!({"error": "forbidden"}));
            }
            if p.starts_with("/v1/science/studies?id=") {
                return (200, json!({"data": []}));
            }
            if p == "/v1/workflow/namespaces/gpu-jobs/activities" {
                return (
                    200,
                    json!({"activities": [{"activityId": "job-42", "runId": "run-real-42", "status": "RUNNING"}]}),
                );
            }
            if p == "/v1/workflow/namespaces/gpu-jobs/activities/job-42/run-real-42" {
                return (
                    200,
                    json!({"activityId": "job-42", "runId": "run-real-42", "status": "RUNNING"}),
                );
            }
            (404, json!({"error": "not found"}))
        })
        .await;

        let seam = Seam::for_http_test(&base_url, "personal-tok", None);

        // 1. Resolves as run
        let r = resolve_science_status(&seam, "run-1", None, "gpu-jobs", None)
            .await
            .unwrap();
        assert_eq!(r["kind"], json!("run"));
        assert_eq!(r["result"]["id"], json!("run-1"));

        // 2. Falls through empty runs -> resolves as study
        let s = resolve_science_status(&seam, "study-1", None, "gpu-jobs", None)
            .await
            .unwrap();
        assert_eq!(s["kind"], json!("study"));
        assert_eq!(s["result"]["title"], json!("Parity Study"));

        // 3. Falls through runs + studies -> resolves as job (with runId lookup)
        let j = resolve_science_status(&seam, "job-42", None, "gpu-jobs", None)
            .await
            .unwrap();
        assert_eq!(j["kind"], json!("job"));
        assert_eq!(j["result"]["id"], json!("job-42"));
        assert_eq!(j["result"]["state"], json!("RUNNING"));

        // 4. Not found anywhere returns clean error
        let err = resolve_science_status(&seam, "missing-99", None, "gpu-jobs", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no science run, study, or job found"), "{err}");

        // 5. 403 on study does not fall through to job
        let err = resolve_science_status(&seam, "forbidden-id", None, "gpu-jobs", None)
            .await
            .unwrap_err();
        assert_eq!(err.downcast_ref::<HttpStatusError>().unwrap().status, 403);
        assert!(!reqs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn jobs_controls_hit_canonical_workflow_and_fleet_endpoints() {
        let (base_url, reqs) = spawn_mock_dispatch_server(|req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/workflow/namespaces/gpu-jobs/activities") => (
                    200,
                    json!({
                        "activities": [
                            {"activityId": "j-active", "runId": "r-active", "status": "RUNNING"},
                            {"activityId": "j-done", "runId": "r-done", "status": "ACTIVITY_TASK_STATE_COMPLETED"},
                            {"activityId": "j-queued", "runId": "r-queued", "status": "SCHEDULED"}
                        ]
                    }),
                ),
                ("POST", "/v1/workflow/namespaces/gpu-jobs/activities/j-active/r-active/cancel") => {
                    (200, json!({"id": "j-active", "status": "CANCELED"}))
                }
                ("POST", "/v1/compute/fleet/jobs/j-active/priority") => {
                    (200, json!({"id": "j-active", "tier": "p1", "priority": 100}))
                }
                ("POST", "/v1/compute/fleet/jobs/j-active/pause") => {
                    (200, json!({"id": "j-active", "status": "PAUSED"}))
                }
                ("POST", "/v1/compute/fleet/jobs/j-active/resume") => {
                    (200, json!({"id": "j-active", "status": "SCHEDULED"}))
                }
                ("POST", "/v1/compute/fleet/jobs/j-done/retry") => {
                    (200, json!({"id": "j-done", "status": "SCHEDULED"}))
                }
                ("POST", "/v1/compute/fleet/workers/dgx/pause") => {
                    (200, json!({"worker": "dgx", "paused": true}))
                }
                ("POST", "/v1/compute/fleet/workers/dgx/resume") => {
                    (200, json!({"worker": "dgx", "paused": false}))
                }
                _ => (404, json!({"error": "unexpected route"})),
            }
        })
        .await;

        let seam = Seam::for_http_test(&base_url, "personal-tok", None);

        // Active + limit filtering
        let listed = list_science_jobs(&seam, "gpu-jobs", true, None, Some(1))
            .await
            .unwrap();
        assert_eq!(listed["activities"].as_array().unwrap().len(), 1);
        assert_eq!(listed["activities"][0]["activityId"], json!("j-active"));

        // Cancel resolves runId and posts reason
        let cancelled = cancel_science_job(&seam, "gpu-jobs", "j-active", None, Some("stop"))
            .await
            .unwrap();
        assert_eq!(cancelled["status"], json!("CANCELED"));

        // Priority, pause, resume, retry, drain, and drain --resume
        let prio = update_science_job_priority(
            &seam,
            "gpu-jobs",
            "j-active",
            Some("r-active"),
            Some("p1"),
            None,
            None,
            Some("urgent"),
        )
        .await
        .unwrap();
        assert_eq!(prio["tier"], json!("p1"));

        assert_eq!(
            control_science_job(&seam, "gpu-jobs", "j-active", None, "pause", Some("hold"))
                .await
                .unwrap()["status"],
            json!("PAUSED")
        );
        assert_eq!(
            control_science_job(&seam, "gpu-jobs", "j-active", None, "resume", None)
                .await
                .unwrap()["status"],
            json!("SCHEDULED")
        );
        assert_eq!(
            control_science_job(&seam, "gpu-jobs", "j-done", None, "retry", None)
                .await
                .unwrap()["status"],
            json!("SCHEDULED")
        );
        assert_eq!(
            drain_science_worker(&seam, "gpu-jobs", "dgx", false, Some("maint"))
                .await
                .unwrap()["paused"],
            json!(true)
        );
        assert_eq!(
            drain_science_worker(&seam, "gpu-jobs", "dgx", true, None)
                .await
                .unwrap()["paused"],
            json!(false)
        );

        // Invalid priority fails closed before any HTTP call
        assert!(
            update_science_job_priority(&seam, "gpu-jobs", "j-active", None, None, None, None, None)
                .await
                .is_err()
        );
        assert!(update_science_job_priority(
            &seam,
            "gpu-jobs",
            "j-active",
            None,
            Some("p9"),
            None,
            None,
            None
        )
        .await
        .is_err());

        let log = reqs.lock().unwrap();
        assert!(log
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/compute/fleet/jobs/j-active/priority"));
        assert!(log
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/compute/fleet/workers/dgx/pause"));
        assert!(log
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/compute/fleet/workers/dgx/resume"));
    }
}
