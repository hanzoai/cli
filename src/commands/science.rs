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
use sha2::{Digest, Sha256};

use crate::commands::product::{enc, HttpStatusError, Seam};
use crate::commands::science_runs::{self, RunSpec};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::{self, ExecFlags, PlacementMode};

pub const STUDY_MODES: &[&str] = &[
    "exploratory",
    "confirmatory",
    "replication",
    "qualification",
    "monitoring",
];

pub const GPU_BACKENDS: &[&str] = &["CUDA", "NVFP4", "METAL", "ROCM", "VULKAN", "CPU"];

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

fn parse_backend_name(raw: &str) -> std::result::Result<String, String> {
    let upper = raw.trim().to_ascii_uppercase();
    if GPU_BACKENDS.contains(&upper.as_str()) {
        Ok(upper)
    } else {
        Err(format!(
            "invalid backend {raw:?}; must be one of: {}",
            GPU_BACKENDS.join(", ")
        ))
    }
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
    /// Only runs that have not ended
    #[arg(long)]
    pub active: bool,
    /// Only runs on this machine (name or device id)
    #[arg(long)]
    pub target: Option<String>,
    /// Maximum number of runs to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct MachinesArgs {
    /// Leave out machines that are running something
    #[arg(long = "exclude-busy")]
    pub exclude_busy: bool,
    /// Show offline machines too
    #[arg(long = "include-offline")]
    pub include_offline: bool,
    /// Maximum number of machines to show (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    /// Run ID (omit to show live fleet & scientist status)
    pub id: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct LedgerArgs {
    /// Maximum number of records to return (must be > 0)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CancelArgs {
    /// Run ID to cancel
    pub id: String,
    /// Why it is cancelled
    #[arg(long)]
    pub reason: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ScienceCommand {
    /// Live fleet GPU workers, active scientist agents, GPU queue, and attribution health
    Who(crate::commands::science_who::WhoArgs),
    /// List Hanzo Science research programs (`GET /v1/science/programs`)
    Programs(ProgramListArgs),
    /// List recorded studies (`GET /v1/science/studies`)
    Studies(StudyListArgs),
    /// List pre-registered falsifiable hypotheses (`GET /v1/science/hypotheses`)
    Hypotheses(HypothesisListArgs),
    /// Inspect or validate the HIP-1400/Science epistemic protocol contract
    Protocol {
        #[command(subcommand)]
        action: Option<ProtocolAction>,
        #[arg(long)]
        json: bool,
    },
    /// List runs (`GET /v1/science/runs`)
    Runs(RunListArgs),
    /// The computers that run work (`GET /v1/science/machines`)
    Machines(MachinesArgs),
    /// What a run is doing: state, machine, who asked, why it waits
    Status(StatusArgs),
    /// The evidence ledger (`GET /v1/research/evidence`)
    Ledger(LedgerArgs),
    /// Start a run (`--kind build --target isis -- cargo build --release`), or with no command record a measured one
    Run(Box<RunCreateArgs>),
    /// Cancel a run (`POST /v1/science/runs/{id}/cancel`)
    Cancel(CancelArgs),
    /// Compare two models/runs with paired McNemar & Wilson 95% CI (`/v1/science/compare`)
    Compare {
        /// Baseline model or run ID
        a: Option<String>,
        /// Candidate model or run ID
        b: Option<String>,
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
    /// Render frontier gap vs SOTA across canonical benchmarks from `/v1/research/runs`
    Frontier(crate::commands::science_highlevel::FrontierArgs),
    /// Render N-dimensional capability radar breakdown and dataset coverage from `/v1/research/runs`
    Radar(crate::commands::science_highlevel::RadarArgs),
    /// Generate provenance-pinned scientific report with qualification tier, Wilson CI, and retracted exclusion
    Report(crate::commands::science_highlevel::ReportArgs),
    /// Fetch pinned provenance from `/v1/research/runs/{id}` and replay with exact verification
    Reproduce(Box<crate::commands::science_highlevel::ReproduceArgs>),
    /// Fail-closed candidate promotion gate (`qualified_verified`, provenance verified, zero protected regression)
    Promote(crate::commands::science_highlevel::PromoteArgs),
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
    /// 6-checkpoint improvement curve, matched 4-suite evaluator, and pure SSE orchestration
    Curve(crate::commands::science_curve::CurveArgs),
    /// Emit a live agent heartbeat (`POST /v1/zoo/agents/heartbeat`, `--done` -> `DELETE /v1/zoo/agents/<id>`)
    Heartbeat(Box<crate::commands::science_fleet::HeartbeatArgs>),
    /// Show the live Zoo Science agent fleet table and active collision/stale alerts (`GET /v1/zoo/fleet`)
    Fleet(crate::commands::science_fleet::FleetArgs),
    /// Recorded research artifacts (`artifacts get <sha256>`)
    Artifacts {
        #[command(subcommand)]
        command: ArtifactsCommand,
    },
    /// Run Hanzo Gen evals (`eval run|results|suites|wedge`), or verify a model locally (`eval zen7`)
    #[command(args_conflicts_with_subcommands = true)]
    Eval(Box<crate::commands::eval::EvalArgs>),
    /// Run a Pure-Rust Frontier Wedge evaluator (`omniscience`, `gdp-pdf-mirror`, `terminal-bench`)
    #[command(disable_help_flag = true)]
    Wedge {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// HIP-0311 HII v1.0, SEI v1.0, and RSI-I v1.0 scoring, ledger recording, verification, and leaderboard export
    #[command(disable_help_flag = true)]
    Index {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// 12-gate pure-Rust model qualification suite (`run-suite`, `run-gate`, `check-release`, `stamp-base`, `stamp-provenance`)
    #[command(disable_help_flag = true)]
    Gate {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run or queue an evolutionary optimization loop (`runs`)
    Evolve(Box<EvolveArgs>),
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand, Debug, Clone)]
pub enum ArtifactsCommand {
    /// Write one recorded artifact's bytes, exactly, to stdout or a file (`GET /v1/research/artifacts/{sha256}`)
    Get {
        /// Content hash, `sha256:<hex>` or bare hex
        sha256: String,
        /// Write to this file instead of stdout
        #[arg(long, value_name = "FILE")]
        out: Option<std::path::PathBuf>,
    },
}

// Each verb with fields is its own `Args`: clap builds the whole command tree in one call
// chain, and in a debug build every inline field of an enum lengthens that frame; the
// default 2 MiB test stack has room for little of it.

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

#[derive(Args, Debug, Clone, Default)]
pub struct EvolveArgs {
    /// Target model, checkpoint, or genome identifier (e.g. `zen7`)
    #[arg(id = "evolve_model", value_name = "MODEL")]
    pub target: Option<String>,
    /// Target optimization dimensions (comma-separated, e.g. `math,code`; required, fails closed if empty)
    #[arg(long = "target", value_delimiter = ',')]
    pub target_dims: Vec<String>,
    /// Protected dimensions enforced with zero-regression gate (comma-separated, e.g. `safety,reasoning`)
    #[arg(long = "protect", value_delimiter = ',')]
    pub protect_dims: Vec<String>,
    /// Science study ID to associate with the evolutionary loop
    #[arg(long)]
    pub study: Option<String>,
    /// Benchmark or fitness suite identifier
    #[arg(long)]
    pub benchmark: Option<String>,
    /// Maximum evolutionary generations
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    pub generations: u32,
    /// Population size per generation
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..))]
    pub population: u32,
    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,
}

#[derive(Args, Debug, Clone, Default)]
pub struct RunCreateArgs {
    /// What the run is (needed with a command)
    #[arg(long, value_parser = ["build", "test", "bench", "eval", "train", "serve"])]
    pub kind: Option<String>,
    /// Run ID (cloud names the run when omitted)
    #[arg(long)]
    pub id: Option<String>,
    /// Run `--id` again under a fresh idempotency key
    #[arg(long)]
    pub retry: bool,
    /// Items split that was measured
    #[arg(long)]
    pub split: Option<String>,
    /// Items answered, when recording
    #[arg(long)]
    pub answered: Option<i64>,
    #[arg(long)]
    pub notes: Option<String>,
    /// Print what would be sent, and send nothing
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Machine name or device id, sent to cloud as typed
    #[arg(long)]
    pub target: Option<String>,
    /// Required backend (`CUDA`, `NVFP4`, `METAL`, `ROCM`, `VULKAN`, `CPU`)
    #[arg(long, value_parser = parse_backend_name)]
    pub backend: Option<String>,
    /// Memory the run needs, in GiB
    #[arg(long = "memory-gb", value_parser = clap::value_parser!(u64).range(1..))]
    pub memory_gb: Option<u64>,
    /// Execution timeout in seconds
    #[arg(long = "timeout-seconds", value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_seconds: Option<u64>,
    /// Path to keep from the run (repeatable)
    #[arg(long = "artifact", value_name = "PATH")]
    pub artifacts: Vec<String>,
    /// Repository the command runs in
    #[arg(long)]
    pub repo: Option<String>,
    /// Git ref, branch or commit
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    /// Study (required by cloud for bench, eval and train)
    #[arg(long)]
    pub study: Option<String>,
    /// Benchmark, distinct from the study
    #[arg(long)]
    pub benchmark: Option<String>,
    /// Pre-registered hypothesis
    #[arg(long)]
    pub hypothesis: Option<String>,
    #[arg(long)]
    pub candidate: Option<String>,
    /// Study mode
    #[arg(long, value_parser = ["exploratory", "confirmatory", "replication", "qualification", "monitoring"])]
    pub mode: Option<String>,
    /// Expected number of items
    #[arg(long)]
    pub questions: Option<i64>,
    #[arg(long = "idempotency-key", value_parser = parse_non_empty_idempotency_key)]
    pub idempotency_key: Option<String>,
    #[arg(long = "agent-model")]
    pub agent_model: Option<String>,
    #[arg(long = "agent-harness")]
    pub agent_harness: Option<String>,
    #[arg(long = "mcp-client")]
    pub mcp_client: Option<String>,
    #[arg(long = "experiment-group")]
    pub experiment_group: Option<String>,
    /// Hold until the run ends
    #[arg(long)]
    pub wait: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
    /// The command to run, after `--`
    #[arg(last = true, requires = "kind", value_name = "CMD")]
    pub command: Vec<String>,
}

impl RunCreateArgs {
    /// The body this invocation sends. With a command it starts a run; without
    /// one it records a run already measured. Attribution falls back to the
    /// agent's environment.
    pub fn spec(&self) -> Result<RunSpec> {
        let text = |v: &Option<String>| non_empty_opt(v.clone());
        let attr = resolve_agent_attribution(
            self.agent_model.clone(),
            self.agent_harness.clone(),
            self.mcp_client.clone(),
            self.experiment_group.clone(),
        );
        let dispatch = !self.command.is_empty();
        let (command, mode, split) = if dispatch {
            let command = science_runs::shell_command(&self.command)?;
            (command, self.mode.clone(), text(&self.split))
        } else {
            let mode = self.mode.clone().unwrap_or_else(|| "confirmatory".into());
            let (Some(study), Some(benchmark)) = (text(&self.study), text(&self.benchmark)) else {
                bail!(
                    "give a command after `--` to start a run, or `--study` and `--benchmark` to record one"
                );
            };
            validate_run_identity(&study, &benchmark, &mode)?;
            let split = text(&self.split).unwrap_or_else(|| "all".into());
            (String::new(), Some(mode), Some(split))
        };
        Ok(RunSpec {
            dispatch,
            kind: self.kind.clone().unwrap_or_default(),
            command,
            target: self.target.clone(),
            required_backend: self.backend.clone(),
            memory_gb: self.memory_gb,
            timeout_seconds: self.timeout_seconds,
            artifact_paths: self.artifacts.clone(),
            repo: text(&self.repo),
            git_ref: text(&self.git_ref),
            study_id: text(&self.study),
            benchmark_id: text(&self.benchmark),
            hypothesis_id: text(&self.hypothesis),
            candidate_id: text(&self.candidate),
            mode,
            expected_questions: self.questions,
            run_id: text(&self.id),
            idempotency_key: text(&self.idempotency_key),
            agent_model: attr.agent_model,
            agent_harness: attr.agent_harness,
            mcp_client: Some(attr.mcp_client),
            experiment_group: attr.experiment_group,
            reproducibility: None,
            retry: self.retry,
            split,
            answered: self.answered,
            notes: text(&self.notes),
        })
    }
}

/// Point the science operation log at a study's run. Best effort.
async fn record_science_operation(seam: &Seam, run_id: &str, spec: &RunSpec, status: &str) {
    let (Some(study), Some(benchmark)) = (&spec.study_id, &spec.benchmark_id) else {
        return;
    };
    let mut run_ref = json!({ "runId": run_id, "studyId": study, "benchmarkId": benchmark });
    for (key, value) in [
        ("candidateId", &spec.candidate_id),
        ("agentModel", &spec.agent_model),
        ("agentHarness", &spec.agent_harness),
        ("mcpClient", &spec.mcp_client),
        ("experimentGroup", &spec.experiment_group),
    ] {
        if let Some(value) = value {
            run_ref[key] = json!(value);
        }
    }
    let body = json!({
        "kind": "execute",
        "surface": "/v1/eval",
        "upstreamRef": format!("/v1/research/runs?id={run_id}"),
        "runRef": run_ref,
        "status": status,
    });
    let _ = seam
        .send_json(
            Method::POST,
            "/v1/science/operations",
            &[],
            Some(body),
            "record science operation pointer",
        )
        .await;
}

/// A run, else a study, by id: `{kind, id, data}`.
pub(crate) async fn lookup_status(seam: &Seam, id: &str) -> Result<Value> {
    let id = id.trim();
    let no_run = match science_runs::get(seam, id).await {
        Ok(run) => return Ok(json!({ "kind": "run", "id": id, "data": run })),
        Err(err) => err,
    };
    let query = [("id".to_string(), id.to_string())];
    let studies = send_with_fallback(
        seam,
        Method::GET,
        "/v1/science/studies",
        &query,
        None,
        "/v1/research/studies",
        &query,
        None,
        "lookup science study",
    )
    .await
    .unwrap_or(Value::Null);
    ["data", "studies"]
        .iter()
        .find_map(|k| studies.get(*k))
        .unwrap_or(&studies)
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| {
            ["id", "study_id"]
                .iter()
                .any(|k| s.get(*k).and_then(Value::as_str) == Some(id))
        })
        .map(|study| json!({ "kind": "study", "id": id, "data": study }))
        .ok_or(no_run)
}

/// What [`lookup_status`] found, as text.
pub(crate) fn render_status(found: &Value) -> Result<String> {
    Ok(match found["kind"].as_str() {
        Some("run") => science_runs::render_run(&found["data"]),
        _ => serde_json::to_string_pretty(found)?,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ResolvedAgentAttribution {
    agent_model: Option<String>,
    agent_harness: Option<String>,
    mcp_client: String,
    experiment_group: Option<String>,
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn infer_agent_harness_from_env() -> Option<String> {
    if let Some(h) = first_non_empty_env(&["HANZO_AGENT_HARNESS", "AGENT_HARNESS"]) {
        return Some(h);
    }
    for (env_key, canonical) in [
        ("CLAUDECODE", "claude-code"),
        ("CLAUDE_CODE_ENTRYPOINT", "claude-code"),
        ("CODEX_CI", "codex"),
        ("CODEX_THREAD_ID", "codex"),
        ("ANTIGRAVITY_AGENT", "antigravity"),
        ("ANTIGRAVITY_SESSION_ID", "antigravity"),
        ("OPENCODE", "opencode"),
        ("CURSOR_TRACE_ID", "cursor"),
    ] {
        if first_non_empty_env(&[env_key]).is_some() {
            return Some(canonical.to_string());
        }
    }
    None
}

fn infer_agent_model_from_env() -> Option<String> {
    first_non_empty_env(&[
        "HANZO_AGENT_MODEL",
        "AGENT_MODEL",
        "ANTHROPIC_MODEL",
        "OPENAI_MODEL",
    ])
}

fn resolve_agent_attribution(
    agent_model: Option<String>,
    agent_harness: Option<String>,
    mcp_client: Option<String>,
    experiment_group: Option<String>,
) -> ResolvedAgentAttribution {
    let model = non_empty_opt(agent_model).or_else(infer_agent_model_from_env);
    let harness = non_empty_opt(agent_harness).or_else(infer_agent_harness_from_env);
    let mcp = non_empty_opt(mcp_client)
        .or_else(|| first_non_empty_env(&["HANZO_MCP_CLIENT"]))
        .unwrap_or_else(|| format!("hanzo-cli@{}", env!("CARGO_PKG_VERSION")));
    let group = non_empty_opt(experiment_group)
        .or_else(|| first_non_empty_env(&["HANZO_EXPERIMENT_GROUP"]));
    ResolvedAgentAttribution {
        agent_model: model,
        agent_harness: harness,
        mcp_client: mcp,
        experiment_group: group,
    }
}

fn non_empty_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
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
pub(crate) async fn send_with_fallback(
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

/// The 64 lowercase hex digits of a `sha256:<hex>` or bare hash.
fn artifact_digest_of(raw: &str) -> Result<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("expected a sha256 as 64 hex digits, optionally prefixed `sha256:` (got {raw:?})");
    }
    Ok(hex.to_ascii_lowercase())
}

const ARTIFACT_ERR_CLIP: usize = 300;

fn clip_artifact_error(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.len() <= ARTIFACT_ERR_CLIP {
        return text.to_string();
    }
    let mut end = ARTIFACT_ERR_CLIP;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &text[..end], text.len())
}

fn write_artifact_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing to write through the symlink {}", path.display());
        }
        if meta.is_dir() {
            bail!("{} is a directory", path.display());
        }
    }
    let name = path
        .file_name()
        .with_context(|| format!("{} names no file", path.display()))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => std::path::Path::new("."),
    };
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = dir.join(tmp_name);
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("failed to write {}", path.display()));
    }
    Ok(())
}

/// Fetch one recorded research artifact and verify its bytes against its SHA-256 digest.
pub async fn fetch_artifact(seam: &Seam, sha256: &str) -> Result<Vec<u8>> {
    let want = artifact_digest_of(sha256)?;
    let (status, bytes) = seam
        .fetch_bytes(&format!("/v1/research/artifacts/{}", enc(&want)))
        .await?;
    if status == 401 {
        bail!(
            "artifact {want}: {}",
            crate::commands::product::SIGNED_OUT_HINT
        );
    }
    if !(200..300).contains(&status) {
        bail!(
            "artifact {want} failed ({status}): {}",
            clip_artifact_error(&bytes)
        );
    }
    let got: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != want {
        bail!("artifact bytes hash to {got}, not the {want} that was asked for");
    }
    Ok(bytes)
}

pub async fn run(cfg: &mut Config, args: ScienceArgs) -> Result<()> {
    let default_json = args.json;
    match args.command {
        Some(ScienceCommand::Who(who_args)) => {
            return crate::commands::science_who::run(cfg, who_args, default_json).await;
        }
        Some(ScienceCommand::Status(StatusArgs { id: None, json, .. })) => {
            return crate::commands::science_who::run(
                cfg,
                crate::commands::science_who::WhoArgs {
                    json,
                    ..Default::default()
                },
                default_json,
            )
            .await;
        }
        Some(ScienceCommand::Eval(eval_args)) => {
            return crate::commands::eval::run(cfg, *eval_args).await;
        }
        Some(ScienceCommand::Wedge { args }) => {
            return crate::commands::eval::run_gen_subcommand("wedge", args).await;
        }
        Some(ScienceCommand::Index { args }) => {
            return crate::commands::native_tools::science_index(args);
        }
        Some(ScienceCommand::Gate { args }) => {
            return crate::commands::native_tools::science_gate(args);
        }
        Some(ScienceCommand::Evolve(evolve_args)) => {
            let EvolveArgs {
                target,
                target_dims,
                protect_dims,
                study,
                benchmark,
                generations,
                population,
                exec,
            } = *evolve_args;
            let as_json = exec.json || default_json;
            let project = runtime::discover_cwd_project()?;
            let effective_protect = if protect_dims.is_empty() {
                let target_lower: std::collections::BTreeSet<String> = target_dims
                    .iter()
                    .map(|d| d.trim().to_ascii_lowercase())
                    .collect();
                project
                    .as_ref()
                    .map(|p| {
                        p.config
                            .science
                            .protect
                            .iter()
                            .filter(|d| !target_lower.contains(&d.trim().to_ascii_lowercase()))
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            } else {
                protect_dims
            };
            let (clean_targets, clean_protects) =
                crate::commands::science_highlevel::validate_evolve_dimensions(
                    &target_dims,
                    &effective_protect,
                )?;
            let model_name = target
                .or_else(|| exec.model.clone())
                .or_else(|| project.as_ref().and_then(|p| p.config.model.name.clone()));
            let req = exec.to_request_with_project(
                "science.evolve",
                model_name.clone(),
                false,
                project.as_ref(),
                None,
            )?;
            let (plan, seam) = runtime::resolve_placement_live(cfg, &req).await?;
            if exec.dry_run {
                if as_json {
                    let mut v = serde_json::to_value(&plan)?;
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("target_dimensions".to_string(), json!(clean_targets));
                        obj.insert("protected_dimensions".to_string(), json!(clean_protects));
                        obj.insert("generations".to_string(), json!(generations));
                        obj.insert("population".to_string(), json!(population));
                    }
                    println!("{}", serde_json::to_string_pretty(&v)?);
                    return Ok(());
                }
                return runtime::emit_plan(&plan, false);
            }
            if matches!(plan.mode, PlacementMode::Local) {
                bail!(
                    "local evolutionary runner requires a task suite; use `hanzo agent rsi run` or specify `--on <machine>` / `--on cloud`"
                );
            }
            let seam = match seam {
                Some(s) => s,
                None => Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?,
            };
            let mut cmd = format!(
                "hanzo science evolve --target {} --generations {generations} --population {population}",
                clean_targets.join(",")
            );
            if !clean_protects.is_empty() {
                cmd.push_str(&format!(" --protect {}", clean_protects.join(",")));
            }
            if let Some(m) = model_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cmd.push_str(&format!(" {m}"));
            }
            if let Some(s) = study.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                cmd.push_str(&format!(" --study {s}"));
            }
            if let Some(b) = benchmark
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cmd.push_str(&format!(" --benchmark {b}"));
            }
            let out = science_runs::start(
                &seam,
                &RunSpec {
                    kind: "train".into(),
                    command: cmd,
                    target: plan.dispatch_target(),
                    required_backend: plan.required_backend(),
                    memory_gb: plan.vram_gib,
                    timeout_seconds: plan.timeout_secs,
                    study_id: study,
                    benchmark_id: benchmark,
                    reproducibility: plan.reproducibility.clone(),
                    ..Default::default()
                },
                plan.watch && !plan.detach,
            )
            .await?;
            let receipt = runtime::receipt_from_dispatch(&plan, &out);
            return runtime::emit_receipt(&receipt, as_json);
        }
        _ => {}
    }
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;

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
        Some(ScienceCommand::Programs(opts)) => {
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
        Some(ScienceCommand::Studies(opts)) => {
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
        Some(ScienceCommand::Hypotheses(opts)) => {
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
        Some(ScienceCommand::Runs(opts)) => {
            let mut q = Vec::new();
            for (key, value) in [
                ("study", opts.study),
                ("benchmark", opts.benchmark),
                ("candidate", opts.candidate),
                ("agent_model", opts.agent_model),
                ("agent_harness", opts.agent_harness),
                ("mcp_client", opts.mcp_client),
                ("experiment_group", opts.experiment_group),
                ("limit", opts.limit.map(|n| n.to_string())),
            ] {
                if let Some(value) = value {
                    q.push((key.to_string(), value));
                }
            }
            let mut runs = science_runs::list(&seam, &encode_query(&q)).await?;
            if opts.active {
                runs.retain(|run| !science_runs::is_terminal(run));
            }
            if let Some(ref machine) = opts.target {
                runs.retain(|run| {
                    ["machine", "machine_name"]
                        .iter()
                        .any(|k| run.get(*k).and_then(Value::as_str) == Some(machine.as_str()))
                });
            }
            if opts.json || default_json {
                emit(&json!({ "runs": runs }), true)
            } else {
                println!("{}", science_runs::render_runs(&runs));
                Ok(())
            }
        }
        Some(ScienceCommand::Run(args)) => {
            let spec = args.spec()?;
            let as_json = args.json || default_json;
            if args.dry_run {
                return emit(&serde_json::to_value(&spec)?, as_json);
            }
            let run = if spec.dispatch {
                science_runs::start(&seam, &spec, args.wait).await?
            } else {
                science_runs::record(&seam, &spec).await?
            };
            let id = match science_runs::id_of(&run) {
                "" => spec.run_id.clone().unwrap_or_default(),
                id => id.to_string(),
            };
            let kind = if spec.kind.is_empty() {
                "science.run"
            } else {
                &spec.kind
            };
            let _ = runtime::jobs::record_last_run(&id, spec.target.as_deref(), kind);
            let status = if spec.dispatch {
                "running"
            } else if spec.answered.unwrap_or(0) >= spec.expected_questions.unwrap_or(i64::MAX) {
                "complete"
            } else {
                "partial"
            };
            record_science_operation(&seam, &id, &spec, status).await;
            if as_json || !spec.dispatch {
                emit(&run, true)?;
            } else {
                println!("{}", science_runs::render_run(&run));
            }
            if spec.dispatch && args.wait && !science_runs::succeeded(&run) {
                bail!("run {id} ended {}", science_runs::state_of(&run));
            }
            Ok(())
        }
        Some(ScienceCommand::Machines(args)) => {
            let mut machines = science_runs::machines(&seam).await?;
            machines.retain(|m| {
                let offline = m.get("online").and_then(Value::as_bool) == Some(false);
                let busy = m
                    .get("runs")
                    .and_then(Value::as_array)
                    .is_some_and(|runs| !runs.is_empty());
                (args.include_offline || !offline) && !(args.exclude_busy && busy)
            });
            machines.truncate(args.limit.unwrap_or(usize::MAX));
            if args.json || default_json {
                let hanzod = crate::commands::machines::host::hanzod_worker().await;
                emit(&json!({ "machines": machines, "hanzod": hanzod }), true)
            } else {
                println!("{}", science_runs::render_machines(&machines));
                if let Some(hanzod) = crate::commands::machines::host::hanzod_worker().await {
                    println!("\n{}", hanzod.line());
                }
                Ok(())
            }
        }
        Some(ScienceCommand::Status(StatusArgs { id: Some(id), json })) => {
            let found = lookup_status(&seam, &id).await?;
            if json || default_json {
                emit(&found, true)
            } else {
                println!("{}", render_status(&found)?);
                Ok(())
            }
        }
        Some(ScienceCommand::Status(StatusArgs { id: None, .. }))
        | Some(ScienceCommand::Who(_)) => unreachable!(),
        Some(ScienceCommand::Ledger(LedgerArgs { limit, json })) => {
            let val = seam
                .send_json(
                    Method::GET,
                    "/v1/research/evidence",
                    &[],
                    None,
                    "read the evidence ledger",
                )
                .await?;
            emit(&apply_limit(val, limit), json || default_json)
        }
        Some(ScienceCommand::Cancel(CancelArgs { id, reason, json })) => {
            let run = science_runs::cancel(&seam, &id, reason.as_deref()).await?;
            if json || default_json {
                emit(&run, true)
            } else {
                println!("cancel requested for {id}");
                Ok(())
            }
        }
        Some(ScienceCommand::Curve(opts)) => {
            crate::commands::science_curve::run(&seam, opts, default_json).await
        }
        Some(ScienceCommand::Heartbeat(opts)) => {
            crate::commands::science_fleet::run_heartbeat(&seam, *opts, default_json).await
        }
        Some(ScienceCommand::Fleet(opts)) => {
            crate::commands::science_fleet::run_fleet(&seam, opts, default_json).await
        }
        Some(ScienceCommand::Artifacts {
            command: ArtifactsCommand::Get { sha256, out },
        }) => {
            use std::io::Write;
            let bytes = fetch_artifact(&seam, &sha256).await?;
            match out {
                Some(path) => write_artifact_atomic(&path, &bytes),
                None => {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&bytes)?;
                    stdout.flush()?;
                    Ok(())
                }
            }
        }
        Some(ScienceCommand::Eval(_))
        | Some(ScienceCommand::Wedge { .. })
        | Some(ScienceCommand::Index { .. })
        | Some(ScienceCommand::Gate { .. })
        | Some(ScienceCommand::Evolve(_)) => unreachable!(),
        Some(ScienceCommand::Other(words)) => Err(super::verb::refuse("science", &words)),
        Some(ScienceCommand::Compare {
            a,
            b,
            study,
            baseline,
            candidate,
            benchmark,
            model_a,
            model_b,
            json,
        }) => {
            crate::commands::science_highlevel::run_compare(
                &seam,
                a,
                b,
                study,
                baseline,
                candidate,
                benchmark,
                model_a,
                model_b,
                json || default_json,
            )
            .await
        }
        Some(ScienceCommand::Frontier(fargs)) => {
            crate::commands::science_highlevel::run_frontier(&seam, fargs, default_json).await
        }
        Some(ScienceCommand::Radar(rargs)) => {
            crate::commands::science_highlevel::run_radar(&seam, rargs, default_json).await
        }
        Some(ScienceCommand::Report(rargs)) => {
            crate::commands::science_highlevel::run_report(&seam, rargs, default_json).await
        }
        Some(ScienceCommand::Reproduce(rargs)) => {
            crate::commands::science_highlevel::run_reproduce(cfg, &seam, *rargs, default_json)
                .await
        }
        Some(ScienceCommand::Promote(pargs)) => {
            crate::commands::science_highlevel::run_promote(&seam, pargs, default_json).await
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
            &["hanzo", "programs"],
            &["hanzo", "hypotheses"],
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
                "--kind",
                "bench",
                "--study",
                "s1",
                "--benchmark",
                "zen.aime_2025",
                "--",
                "true",
            ],
            &["hanzo", "compare", "zen7", "zen7-v2"],
            &["hanzo", "frontier", "zen7", "--json"],
            &["hanzo", "radar", "zen7", "--json"],
            &["hanzo", "report", "zen7", "--json"],
            &["hanzo", "reproduce", "run-1", "--dry-run", "--json"],
            &[
                "hanzo",
                "promote",
                "zen7-cand",
                "--protect",
                "safety",
                "--json",
            ],
            &[
                "hanzo",
                "evolve",
                "zen7",
                "--target",
                "math,code",
                "--protect",
                "safety",
                "--budget",
                "10",
            ],
            &[
                "hanzo",
                "wedge",
                "gdp-pdf-mirror",
                "--suite",
                "mirror.jsonl",
                "--verify-py",
                "--resume",
                "--json",
            ],
            &["hanzo", "wedge", "--help"],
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
            &["hanzo", "cancel", "run-123"],
            &["hanzo", "runs"],
            &["hanzo", "machines"],
            &["hanzo", "status", "run-123"],
            &["hanzo", "ledger", "--limit", "5", "--json"],
            &[
                "hanzo",
                "heartbeat",
                "--agent",
                "dgx-1",
                "--phase",
                "train",
                "--step",
                "10/100",
                "--ttl",
                "300",
            ],
            &["hanzo", "heartbeat", "--agent", "dgx-1", "--done"],
            &["hanzo", "fleet", "--json"],
        ];
        for argv in cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse {:?}: {err}", argv);
            }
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
        assert!(!confined_science_route(&bearer, "/v1/benchmark/compare"));
        assert!(!confined_science_route("sk-key", "/v1/research/runs"));
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        path: String,
    }

    async fn spawn_mock_server<F>(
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
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let rec = RecordedRequest { path };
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
    async fn send_with_fallback_routes_confined_to_research_and_never_treats_403_as_404() {
        let dir = tempfile::tempdir().unwrap();
        let cred_file = dir.path().join("confined.cred");
        let confined_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"scope":"ai:inference research"}"#)
        );
        std::fs::write(&cred_file, &confined_jwt).unwrap();

        let (base_url, reqs) = spawn_mock_server(|req| match req.path.as_str() {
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
    fn parses_the_listing_verbs_with_their_defaults_and_flags() {
        let ok_cases: &[&[&str]] = &[
            &["hanzo", "studies", "--limit", "3", "--json"],
            &[
                "hanzo",
                "studies",
                "--program",
                "zen",
                "--limit",
                "5",
                "--json",
            ],
            &["hanzo", "runs", "--limit", "3", "--json"],
            &["hanzo", "runs", "--study", "s1", "--limit", "2", "--json"],
            &["hanzo", "programs", "--limit", "4", "--json"],
            &["hanzo", "hypotheses", "--limit", "2", "--json"],
            &["hanzo", "machines", "--json"],
            &["hanzo", "status", "run-123", "--json"],
        ];
        for argv in ok_cases {
            if let Err(err) = TestCli::try_parse_from(*argv) {
                panic!("failed to parse parity command {argv:?}: {err}");
            }
        }

        // Verify --limit 0 fails closed across list verbs
        for bad in [
            &["hanzo", "studies", "--limit", "0"][..],
            &["hanzo", "runs", "--limit", "0"][..],
            &["hanzo", "programs", "--limit", "0"][..],
            &["hanzo", "hypotheses", "--limit", "0"][..],
        ] {
            assert!(
                TestCli::try_parse_from(bad).is_err(),
                "expected --limit 0 to fail for {bad:?}"
            );
        }
    }

    #[test]
    fn one_verb_per_operation() {
        let word = |argv: &[&str]| match TestCli::try_parse_from(argv).unwrap().science.command {
            Some(ScienceCommand::Other(words)) => Some(words),
            _ => None,
        };
        for old in [
            "program",
            "study",
            "hypothesis",
            "start",
            "watch",
            "machine",
            "job",
            "queue",
            "jobs",
            "dispatch",
            "get",
            "list",
            "ls",
            "create",
        ] {
            assert!(word(&["hanzo", old]).is_some(), "`{old}` is no verb");
        }
        for twin in [
            &["hanzo", "studies", "list"][..],
            &["hanzo", "runs", "ls"],
            &[
                "hanzo",
                "runs",
                "create",
                "--study",
                "s",
                "--benchmark",
                "b",
            ],
            &["hanzo", "cancel", "r1", "extra"],
        ] {
            assert!(TestCli::try_parse_from(twin).is_err(), "{twin:?}");
        }
        let cmd = <TestCli as clap::CommandFactory>::command();
        for sub in cmd.get_subcommands() {
            assert_eq!(
                sub.get_visible_aliases().count(),
                0,
                "`{}` has an alias",
                sub.get_name()
            );
            assert_eq!(
                sub.get_all_aliases().count(),
                0,
                "`{}` has an alias",
                sub.get_name()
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
            apply_limit(studies, Some(1))["studies"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn science_artifact_digest_and_atomic_write_checks() {
        let h: String = Sha256::digest(b"x")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(artifact_digest_of(&format!("sha256:{h}")).unwrap(), h);
        assert_eq!(artifact_digest_of(&h.to_uppercase()).unwrap(), h);
        assert!(artifact_digest_of("sha256:abc").is_err());
        assert!(artifact_digest_of("../etc/passwd").is_err());

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.bin");
        std::fs::write(&out, b"old contents").unwrap();
        write_artifact_atomic(&out, b"\x00new").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"\x00new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
