//! `hanzo science curve` — 6-checkpoint curve, matched 4-suite eval, native ZAP v2 orchestration.
//! Rung-1 reconciles existing Science jobs through the shared Tasks lifecycle.

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::commands::{product::Seam, science};
use crate::runtime::jobs::{self, activity};

#[path = "science_curve_eval.rs"]
mod eval;
pub use eval::CurveEvalArgs;
use eval::{eval_curve, fetch_promotion_gate, jrows, jstr};

pub const CURVE_SUITES: &[&str] = &["aime_2025", "ifbench", "gpqa_diamond", "oss_40_replication"];
pub const MAX_CANARY_DRIFT_PP: f64 = 1.0;
pub const EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
pub const DEFAULT_JOBS_NAMESPACE: &str = jobs::DEFAULT_FLOW_NAMESPACE;
const QWEN4_REF: &str = "Qwen/Qwen4-35B-A3B@c93e56b88723044caa5fb44d752795e41f7a0cc8";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct CurveCheckpoint {
    pub id: &'static str,
    pub model_ref: &'static str,
    pub role: &'static str,
    pub order: u8,
    pub gated_by_10k: bool,
}

macro_rules! cp {
    ($id:expr, $m:expr, $r:expr, $o:expr, $g:expr) => {
        CurveCheckpoint {
            id: $id,
            model_ref: $m,
            role: $r,
            order: $o,
            gated_by_10k: $g,
        }
    };
}

pub const CURVE_CHECKPOINTS: &[CurveCheckpoint] = &[
    cp!("qwen4_35b", QWEN4_REF, "Foundation baseline", 0, false),
    cp!(
        "zen7_current",
        "zenlm/zen7-current",
        "Pre-training baseline",
        1,
        false
    ),
    cp!(
        "zen7_10k",
        "zenlm/zen7-rung1-10k",
        "First measured gain (Rung-1 10K)",
        2,
        false
    ),
    cp!(
        "zen7_100k",
        "zenlm/zen7-rung2-100k",
        "Scaling efficiency",
        3,
        true
    ),
    cp!("zen7_1m", "zenlm/zen7-rung3-1m", "Generalization", 4, true),
    cp!(
        "zen8_adaptive",
        "zenlm/zen8-adaptive",
        "Continual-learning advantage",
        5,
        true
    ),
];

pub fn find_checkpoint(id: &str) -> Result<&'static CurveCheckpoint> {
    let k = id.trim();
    CURVE_CHECKPOINTS
        .iter()
        .find(|c| c.id == k)
        .ok_or_else(|| anyhow::anyhow!("unknown checkpoint {id:?}"))
}

pub fn validate_suite(suite: &str) -> Result<&'static str> {
    let k = suite.trim();
    CURVE_SUITES
        .iter()
        .copied()
        .find(|s| *s == k)
        .ok_or_else(|| anyhow::anyhow!("unknown suite {suite:?}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromotionGate {
    pub zen7_10k_evaluated: bool,
    pub evaluated_suites: Vec<String>,
    pub protected_canary_drift_pp: Option<f64>,
}

impl PromotionGate {
    pub fn check(&self, target_checkpoint: &str) -> Result<()> {
        let target = find_checkpoint(target_checkpoint)?;
        if !target.gated_by_10k {
            return Ok(());
        }
        if !self.zen7_10k_evaluated {
            bail!(
                "promotion gate blocked for {}: zen7_10k not evaluated",
                target.id
            );
        }
        let miss: Vec<&str> = CURVE_SUITES
            .iter()
            .copied()
            .filter(|s| !self.evaluated_suites.iter().any(|e| e == s))
            .collect();
        if !miss.is_empty() {
            bail!(
                "promotion gate blocked for {}: missing zen7_10k suites {}",
                target.id,
                miss.join(", ")
            );
        }
        let Some(drift) = self.protected_canary_drift_pp else {
            bail!(
                "promotion gate blocked for {}: canary drift not measured",
                target.id
            );
        };
        if !drift.is_finite() || drift.abs() > MAX_CANARY_DRIFT_PP {
            bail!(
                "promotion gate blocked for {}: canary drift {drift:.3} pp > {MAX_CANARY_DRIFT_PP:.1} pp",
                target.id
            );
        }
        Ok(())
    }
}

#[derive(Args, Debug, Clone)]
#[command(args_conflicts_with_subcommands = true)]
pub struct CurveArgs {
    #[command(subcommand)]
    pub command: Option<CurveCommand>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CurveCommand {
    /// Show 6-checkpoint curve registry, active jobs, and 10K -> 100K promotion gate
    Status(CurveStatusArgs),
    /// Run a fail-closed matched 4-suite benchmark directly against a serving engine
    Eval(Box<CurveEvalArgs>),
    /// Reconcile Rung-1 and follow a fully visible set of jobs. Never submit or retry
    ResumeRung1(Box<ResumeRung1Args>),
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Args, Debug, Clone)]
pub struct CurveStatusArgs {
    #[arg(long, default_value = "zen-sota-curve")]
    pub study: String,
    #[arg(long, default_value = DEFAULT_JOBS_NAMESPACE)]
    pub namespace: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ResumeRung1Args {
    #[arg(long, default_value = DEFAULT_JOBS_NAMESPACE)]
    pub namespace: String,
    #[arg(long, default_value = "zen-sota-curve")]
    pub study: String,
    /// Require existing jobs to match this target
    #[arg(long)]
    pub target: Option<String>,
    #[arg(long = "timeout-secs", default_value_t = 3600)]
    pub timeout_secs: u64,
    /// Report unresolved work without waiting or submitting
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Return the current observations immediately
    #[arg(long = "no-wait")]
    pub no_wait: bool,
    #[arg(long)]
    pub json: bool,
}

async fn status_curve(seam: &Seam, args: &CurveStatusArgs) -> Result<Value> {
    let gate = fetch_promotion_gate(seam, &args.study, None).await?;
    let mut active = 0usize;
    let complete = jobs::scan_workflow_history(seam, &args.namespace, |row| {
        if !activity::is_terminal_activity(&row) {
            active += 1;
        }
        Ok(true)
    })
    .await?;
    ensure!(complete, "incomplete Science activity listing");
    let gate_err = gate.check("zen7_100k").err().map(|e| e.to_string());
    Ok(json!({
        "study": args.study,
        "namespace": args.namespace,
        "suites": CURVE_SUITES,
        "checkpoints": CURVE_CHECKPOINTS,
        "active_activities": active,
        "promotion_gate_100k": { "passed": gate_err.is_none(), "reason": gate_err, "gate": gate },
    }))
}

// The original producer set both Tasks identifiers to the same stable value.
// Keep these identities for reconciliation, even across namespace upgrades.
fn rung_ids(study: &str) -> Result<Vec<String>> {
    activity::segment(study)?;
    let prefix = format!("{study}-rung1-10k");
    Ok(std::iter::once(format!("{prefix}-train"))
        .chain(CURVE_SUITES.iter().map(|s| format!("{prefix}-eval-{s}")))
        .collect())
}

#[derive(Serialize)]
struct RungObservation<'a> {
    namespace: &'a str,
    workflow_id: &'a str,
    run_id: &'a str,
    attempt: u64,
    status: String,
}

fn validate_rung(row: &Value, args: &ResumeRung1Args, train: bool, attempt: u64) -> Result<()> {
    let kind = if row["type"].is_string() {
        activity::required(row, &["/type", "/activityType/name"])?
    } else {
        activity::required(row, &["/type/name", "/activityType/name"])?
    };
    let expected_kind = if train {
        "research.train"
    } else {
        "research.bench"
    };
    let input = &row["input"];
    ensure!(
        row["attempt"].as_u64() == Some(attempt)
            && kind == expected_kind
            && input["study_id"] == args.study
            && input["checkpoint"] == "zen7_10k"
            && input["trainable"] == train
            && input["exclusion_manifest"] == EXCLUSION_MANIFEST
            && input["sealed_benchmarks_excluded"] == json!(CURVE_SUITES),
        "Rung-1 attempt or study declaration changed, inspect the exact Science job"
    );
    if let Some(target) = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("any"))
    {
        let queue = activity::required(row, &["/taskQueue", "/task_queue"])?;
        ensure!(
            queue == science::resolve_task_queue(Some(target)),
            "Rung-1 job does not match the requested target"
        );
    }
    Ok(())
}

const MISSING_INPUTS: &str = "Some Rung-1 jobs are not visible. Reconcile their original IDs. New work requires an approved training plan or a bound evaluation (engine URL, checkpoint digest, model and items), plus peak memory and a compute budget. No work submitted.";
const FAILED_RUNG: &str = "A Rung-1 attempt failed, timed out or was canceled. Inspect the original Science job before any retry.";

fn rung_blockers(not_visible: &[&str], failed: &[&str]) -> Vec<&'static str> {
    let mut blockers = Vec::new();
    if !not_visible.is_empty() {
        blockers.push(MISSING_INPUTS);
    }
    if !failed.is_empty() {
        blockers.push(FAILED_RUNG);
    }
    blockers
}

pub(crate) async fn resume_rung1(seam: &Seam, args: &ResumeRung1Args) -> Result<Value> {
    let ns = args.namespace.trim();
    let ids = rung_ids(&args.study)?;
    let mut found = BTreeMap::new();
    let complete = jobs::scan_workflow_history(seam, ns, |row| {
        let (id, run) = activity::execution(&row)?;
        if ids.iter().any(|wanted| wanted == id) {
            let source = activity::required(&row, &["/namespace"])?;
            let attempt = row["attempt"].as_u64().context("unknown Rung-1 attempt")?;
            ensure!(
                id == run
                    && found
                        .insert(id.to_owned(), (source.to_owned(), attempt))
                        .is_none(),
                "ambiguous Rung-1 execution, inspect the exact Science job"
            );
        }
        Ok(true)
    })
    .await?;
    ensure!(complete, "incomplete Science activity listing");

    let mut skipped_completed = Vec::new();
    let mut skipped_active = Vec::new();
    let mut failed = Vec::new();
    let mut not_visible = Vec::new();
    let mut observed = Vec::new();
    for (index, id) in ids.iter().map(String::as_str).enumerate() {
        let Some((source, attempt)) = found.get(id) else {
            not_visible.push(id);
            continue;
        };
        let row = jobs::describe_activity(seam, source, id, id).await?;
        validate_rung(&row, args, index == 0, *attempt)?;
        if !activity::is_terminal_activity(&row) {
            skipped_active.push(id);
        } else if activity::activity_state(&row) == "ACTIVITY_TASK_STATE_COMPLETED" {
            skipped_completed.push(id);
        } else {
            failed.push(id);
        }
        observed.push(RungObservation {
            namespace: source,
            workflow_id: id,
            run_id: id,
            attempt: *attempt,
            status: activity::activity_state(&row).to_owned(),
        });
    }

    // A study name alone cannot identify the training inputs, evaluation
    // panels or approved resource budget. Never infer or re-enqueue them.
    let mut terminal_events = Vec::new();
    if !args.dry_run && !args.no_wait && not_visible.is_empty() && failed.is_empty() {
        let timeout = Duration::from_secs(args.timeout_secs.max(1));
        let start = Instant::now();
        ensure!(
            start.checked_add(timeout.saturating_mul(3)).is_some(),
            "--timeout-secs is too large"
        );
        for job in &mut observed {
            let id = job.workflow_id;
            if !skipped_active.contains(&id) {
                continue;
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            let row = tokio::time::timeout(
                remaining,
                science::wait_gpu_job(seam, job.namespace, id, job.run_id, remaining),
            )
            .await
            .context("Rung-1 observation timed out, check the existing Science jobs")??;
            validate_rung(&row, args, id == ids[0], job.attempt)?;
            job.status = activity::activity_state(&row).to_owned();
            if let Some(kind) = row["terminal_event"].as_str() {
                terminal_events.push(json!({
                    "namespace": job.namespace, "workflow_id": id, "run_id": job.run_id, "kind": kind
                }));
            }
            if job.status != "ACTIVITY_TASK_STATE_COMPLETED" {
                failed.push(id);
                break;
            }
        }
    }
    Ok(json!({
        "study": args.study,
        "namespace": ns,
        "exclusion_manifest": EXCLUSION_MANIFEST,
        "skipped_completed": skipped_completed,
        "skipped_active": skipped_active,
        "dispatched": [],
        "dry_run": args.dry_run,
        "not_visible": not_visible,
        "failed": failed,
        "blockers": rung_blockers(&not_visible, &failed),
        "jobs": observed,
        "terminal_events": terminal_events,
    }))
}

fn emit(val: &Value, as_json: bool, summary: String) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(val)?);
    } else {
        println!("{summary}");
    }
    Ok(())
}

pub async fn run(seam: &Seam, args: CurveArgs, default_json: bool) -> Result<()> {
    let as_json = args.json || default_json;
    let cmd = args
        .command
        .unwrap_or(CurveCommand::Status(CurveStatusArgs {
            study: "zen-sota-curve".into(),
            namespace: DEFAULT_JOBS_NAMESPACE.into(),
            json: as_json,
        }));
    match cmd {
        CurveCommand::Status(opts) => {
            let out = status_curve(seam, &opts).await?;
            emit(&out, opts.json || as_json, format_status(&out))
        }
        CurveCommand::Eval(opts) => {
            let wal = dirs::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(".hanzo/research/wal");
            let out = eval_curve(seam, &opts, &wal).await?;
            let msg = format!(
                "{}/{} passed ({}/{}, filed={})",
                opts.checkpoint, opts.suite, out["run"]["passed"], out["run"]["n"], out["filed"]
            );
            emit(&out, opts.json || as_json, msg)
        }
        CurveCommand::ResumeRung1(opts) => {
            let out = resume_rung1(seam, &opts).await?;
            let blockers = jrows(&out, &["blockers"])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let mut msg = format!(
                "Rung-1 {}: dispatched=0, visible={}, not_visible={}, failed={}",
                opts.study,
                jrows(&out, &["jobs"]).len(),
                jrows(&out, &["not_visible"]).len(),
                jrows(&out, &["failed"]).len(),
            );
            for job in jrows(&out, &["jobs"]) {
                msg.push_str(&format!(
                    "\n{} {}",
                    jstr(job, &["workflow_id"]),
                    jstr(job, &["status"])
                ));
            }
            for id in jrows(&out, &["not_visible"])
                .iter()
                .filter_map(Value::as_str)
            {
                msg.push_str(&format!("\n{id} not visible"));
            }
            if opts.dry_run && !blockers.is_empty() {
                msg.push_str(&format!("\n{blockers}"));
            }
            emit(&out, opts.json || as_json, msg)?;
            ensure!(opts.dry_run || blockers.is_empty(), "{blockers}");
            Ok(())
        }
        CurveCommand::Other(words) => {
            let w = words.first().map(String::as_str).unwrap_or_default();
            bail!("hanzo science curve: no verb `{w}`. Verbs: status, eval, resume-rung1 (use `hanzo watch` for live events)");
        }
    }
}

fn format_status(val: &Value) -> String {
    let gate_ok = val
        .pointer("/promotion_gate_100k/passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reason = val
        .pointer("/promotion_gate_100k/reason")
        .and_then(Value::as_str)
        .unwrap_or("ready");
    format!(
        "Curve {} ({} checkpoints, active_activities={}, gate_100k={}: {reason})",
        jstr(val, &["study"]),
        CURVE_CHECKPOINTS.len(),
        val.get("active_activities")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        if gate_ok { "PASS" } else { "BLOCKED" }
    )
}

#[cfg(test)]
#[path = "science_curve_tests.rs"]
mod tests;
