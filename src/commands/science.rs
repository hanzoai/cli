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
    Program {
        #[command(subcommand)]
        action: Option<ProgramAction>,
        #[arg(long)]
        json: bool,
    },
    /// List or create research studies with explicit StudyMode (`GET/POST /v1/science/studies`)
    Study {
        #[command(subcommand)]
        action: Option<StudyAction>,
        #[arg(long)]
        json: bool,
    },
    /// List or pre-register falsifiable hypotheses (`GET/POST /v1/science/hypotheses`)
    Hypothesis {
        #[command(subcommand)]
        action: Option<HypothesisAction>,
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
    Run {
        #[command(subcommand)]
        action: Option<RunAction>,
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
pub enum ProgramAction {
    /// List canonical and org research programs
    #[command(visible_alias = "ls")]
    List {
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
        json: bool,
    },
    /// Pre-register, record, or Factory-dispatch a benchmark run
    Create {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        study: String,
        #[arg(long)]
        benchmark: String,
        #[arg(long)]
        candidate: Option<String>,
        #[arg(long, default_value = "confirmatory")]
        mode: String,
        #[arg(long, default_value = "all")]
        split: String,
        #[arg(long = "questions", default_value_t = 0)]
        expected_questions: i64,
        #[arg(long, default_value_t = 0)]
        answered: i64,
        #[arg(long = "agent-model")]
        agent_model: Option<String>,
        #[arg(long = "agent-harness")]
        agent_harness: Option<String>,
        #[arg(long = "mcp-client")]
        mcp_client: Option<String>,
        #[arg(long = "experiment-group")]
        experiment_group: Option<String>,
        /// Retry a previously dispatched run with a fresh idempotency key
        #[arg(long)]
        retry: bool,
        /// Queue execution on Factory (/v1/task) after pre-registering in /v1/research/runs
        #[arg(long)]
        dispatch: bool,
        #[arg(long)]
        pool: Option<String>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        json: bool,
    },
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
                detail: format!("expected run for benchmark {b:?} and candidate {candidate_id:?} not found"),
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
                detail: format!("run {run_id:?} has mode {mode_str:?} which cannot satisfy {required_mode:?}"),
            });
            continue;
        }
        let completion = run
            .get("completion")
            .and_then(Value::as_str)
            .unwrap_or("");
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
    if !path.starts_with("/v1/research/") {
        return false;
    }
    token.split('.').nth(1)
        .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
        .and_then(|p| p.get("scope").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|s| s.split_whitespace().any(|v| v == "ai:inference"))
}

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
    if confined_science_route(&seam.token, fallback_path) {
        return seam.send_json(method, fallback_path, &encode_query(fallback_query), fallback_body, label).await;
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
        Some(ScienceCommand::Program { action, json }) => {
            let as_json = json || default_json;
            match action {
                None | Some(ProgramAction::List { .. }) => {
                    let val = match seam
                        .send_json(
                            Method::GET,
                            "/v1/science/programs",
                            &[],
                            None,
                            "list Hanzo Science programs",
                        )
                        .await
                    {
                        Ok(v) => v,
                        Err(e) if is_science_unavailable_error(&e) => canonical_programs_json(),
                        Err(e) => return Err(e),
                    };
                    emit(&val, as_json)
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
        Some(ScienceCommand::Study { action, json }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/studies",
                        &[],
                        None,
                        "/v1/research/studies",
                        &[],
                        None,
                        "list science studies",
                    )
                    .await?;
                    emit(&val, as_json)
                }
                Some(StudyAction::List { id, program, json: j }) => {
                    let mut q = Vec::new();
                    if let Some(id) = id {
                        q.push(("id".to_string(), id));
                    }
                    if let Some(p) = program {
                        q.push(("program".to_string(), p));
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
                    emit(&val, as_json || j)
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
        Some(ScienceCommand::Hypothesis { action, json }) => {
            let as_json = json || default_json;
            match action {
                None | Some(HypothesisAction::List { .. }) => {
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/hypotheses",
                        &[],
                        None,
                        "/v1/research/hypotheses",
                        &[],
                        None,
                        "list science hypotheses",
                    )
                    .await?;
                    emit(&val, as_json)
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
        Some(ScienceCommand::Run { action, json }) => {
            let as_json = json || default_json;
            match action {
                None => {
                    let val = send_with_fallback(
                        &seam,
                        Method::GET,
                        "/v1/science/runs",
                        &[],
                        None,
                        "/v1/research/runs",
                        &[],
                        None,
                        "list science runs",
                    )
                    .await?;
                    emit(&val, as_json)
                }
                Some(RunAction::List {
                    study,
                    benchmark,
                    candidate,
                    agent_model,
                    agent_harness,
                    mcp_client,
                    experiment_group,
                    json: j,
                }) => {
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
                    emit(&val, as_json || j)
                }
                Some(RunAction::Create {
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
                    pool,
                    command,
                    notes,
                    json: j,
                }) => {
                    validate_run_identity(&study, &benchmark, &mode)?;
                    let env_or = |opt: Option<String>, keys: &[&str]| -> Option<String> {
                        opt.filter(|s| !s.trim().is_empty()).or_else(|| {
                            keys.iter().find_map(|k| {
                                std::env::var(k).ok().filter(|v| !v.trim().is_empty())
                            })
                        })
                    };
                    let agent_model = env_or(agent_model, &["HANZO_AGENT_MODEL", "AGENT_MODEL"]);
                    let agent_harness = env_or(agent_harness, &["HANZO_AGENT_HARNESS", "AGENT_HARNESS"]);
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
                                    .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                                    .collect::<String>()
                                    .trim_matches('-')
                                    .to_string()
                            })
                            .filter(|s| !s.is_empty());
                        match model_slug {
                            Some(ms) => format!("{}-{}-{}-{}-{}", study, benchmark.replace('.', "-"), ms, ts_ms, pid),
                            None => format!("{}-{}-{}-{}", study, benchmark.replace('.', "-"), ts_ms, pid),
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
                    // dispatch work. Never present a successful row as a queued job.
                    if dispatch {
                        if confined_science_route(&seam.token, "/v1/research/runs") {
                            bail!("a confined science run cannot dispatch through /v1/science/runs; pre-register without --dispatch and enqueue on the authorized GPU lane");
                        }
                        let val = seam.send_json(Method::POST, "/v1/science/runs", &[], Some(science_body), "dispatch science run").await?;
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
            let (fb_path, fb_q) = if let (Some(b), Some(a), Some(mb)) = (&benchmark, &model_a, &model_b) {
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
            let val = match seam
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
            &["hanzo", "study", "create", "--id", "s1", "--title", "T", "--question", "Q", "--mode", "confirmatory"],
            &["hanzo", "hypothesis", "list"],
            &["hanzo", "protocol", "validate", "--study", "s1", "--benchmark", "zen.aime_2025", "--mode", "qualification"],
            &["hanzo", "run", "create", "--study", "s1", "--benchmark", "zen.aime_2025", "--mode", "qualification", "--agent-model", "gpt6.3-astra", "--agent-harness", "codex", "--experiment-group", "arena-q4", "--retry", "--dispatch"],
            &["hanzo", "compare", "--study", "s1", "--benchmark", "aime_2025", "--model-a", "v2f", "--model-b", "v2g"],
            &["hanzo", "correlate", "--experiment-group", "arena-q4", "--benchmark", "swe_bench_verified", "--baseline-model", "zen7"],
            &["hanzo", "replicate", "--claim", "sha256:abc", "--run", "r1", "--value", "90.0"],
            &["hanzo", "review", "--study", "s1", "--candidate", "sha256:cand", "--benchmarks", "zen.aime_2025,enso.gpqa_diamond"],
            &["hanzo", "publish", "--run", "r1", "--visibility", "public"],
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
        let error = |status| anyhow::Error::new(HttpStatusError {
            path: "/v1/science/runs".into(),
            status,
            detail: "404 not found".into(),
            hint: None,
        });
        for status in [404, 405, 501] {
            assert!(is_science_unavailable_error(&error(status)));
        }
        for status in [401, 403, 422, 500] {
            assert!(!is_science_unavailable_error(&error(status)));
        }
        assert!(!is_science_unavailable_error(&anyhow::anyhow!("404 not found")));
    }

    #[test]
    fn confined_routes_use_only_canonical_research_addresses() {
        let bearer = format!("header.{}.sig", URL_SAFE_NO_PAD.encode(
            br#"{"scope":"ai:inference research workflow:gpu"}"#));
        assert!(confined_science_route(&bearer, "/v1/research/runs"));
        assert!(!confined_science_route(&bearer, "/v1/benchmark/compare"));
        assert!(!confined_science_route("sk-key", "/v1/research/runs"));
    }
}
