//! `hanzo science curve` — 6-checkpoint curve, matched 4-suite eval, native ZAP v2 orchestration.
//! One verb per operation (zero aliases): `status`, `eval`, `resume-rung1`.
//! Live event streaming lives exclusively on top-level `hanzo watch`.

use anyhow::{bail, Result};
use clap::{Args, Subcommand};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use crate::commands::product::Seam;
use crate::runtime::flow_stream::{stream_flow_events_zap, FlowStreamOptions};
use crate::runtime::jobs::{self, activity_pages as pages};

#[path = "science_curve_eval.rs"]
mod eval;
pub use eval::CurveEvalArgs;
use eval::{eval_curve, fetch_promotion_gate, jrows, jstr};

pub const CURVE_SUITES: &[&str] = &["aime_2025", "ifbench", "gpqa_diamond", "oss_40_replication"];
pub const MAX_CANARY_DRIFT_PP: f64 = 1.0;
pub const EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
pub const DEFAULT_JOBS_NAMESPACE: &str = "runs";
const QWEN4_REF: &str = "Qwen/Qwen4-35B-A3B@c93e56b88723044caa5fb44d752795e41f7a0cc8";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct CurveCheckpoint {
    pub id: &'static str,
    pub model_ref: &'static str,
    pub role: &'static str,
    pub order: u8,
    pub gated_by_10k: bool,
}

impl CurveCheckpoint {
    fn verify_model(&self, model: &str) -> Result<()> {
        if model != self.model_ref && model != self.id {
            bail!("served model does not match checkpoint {}", self.id);
        }
        Ok(())
    }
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
                "promotion gate blocked for {}: no qualified zen7_10k evaluation",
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
                "promotion gate blocked for {}: Science has not verified protected canary drift for the evaluated checkpoint",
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
    /// Measure one diagnostic panel on an authorized Engine and file a private report
    Eval(Box<CurveEvalArgs>),
    /// Reconcile Rung-1 against Science and follow existing assignments to completion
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
    #[arg(long)]
    pub target: Option<String>,
    #[arg(long = "timeout-secs", default_value_t = 3600)]
    pub timeout_secs: u64,
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    #[arg(long = "no-wait")]
    pub no_wait: bool,
    #[arg(long)]
    pub json: bool,
}

async fn status_curve(seam: &Seam, args: &CurveStatusArgs) -> Result<Value> {
    let gate = fetch_promotion_gate(seam, &args.study, None).await?;
    let mut active = 0usize;
    let namespaces = pages::read_namespaces(&args.namespace);
    for ns in &namespaces {
        jobs::scan_queue(seam, ns, |row| {
            pages::verify_status(&row)?;
            let (label, is_active) = pages::lifecycle(pages::status(&row));
            if label == "Unknown" {
                bail!("unknown activity state in curve queue");
            }
            if is_active {
                active += 1;
            }
            Ok(())
        })
        .await?;
    }
    let gate_err = gate.check("zen7_100k").err().map(|e| e.to_string());
    Ok(json!({
        "study": args.study,
        "namespace": args.namespace,
        "suites": CURVE_SUITES,
        "checkpoints": CURVE_CHECKPOINTS,
        "active_activities": active,
        "workflow_namespaces":namespaces,
        "promotion_gate_100k": { "passed": gate_err.is_none(), "reason": gate_err, "gate": gate },
    }))
}

// Rung names identify work to follow. They do not specify a worker lease,
// model revision, evaluator panel, or prerequisites for creating new work.
pub(crate) async fn resume_rung1(seam: &Seam, args: &ResumeRung1Args) -> Result<Value> {
    let study = args.study.trim();
    if study.is_empty()
        || study != args.study
        || study.contains(['/', '\\'])
        || study.chars().any(char::is_control)
    {
        bail!("expected one study ID");
    }
    let target = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("any"))
        .map(|s| pages::queue_target(s).ok_or_else(|| anyhow::anyhow!("invalid curve target")))
        .transpose()?;
    let prefix = format!("{study}-rung1-10k-");
    let planned: Vec<_> = std::iter::once(format!("{prefix}train"))
        .chain(CURVE_SUITES.iter().map(|s| format!("{prefix}eval-{s}")))
        .collect();
    let mut states = BTreeMap::new();
    for ns in pages::read_namespaces(&args.namespace) {
        jobs::scan_queue(seam, ns, |row| {
            let (job, run) = pages::execution(&row)?;
            if !planned.iter().any(|id| id == job) {
                return Ok(());
            }
            pages::verify_status(&row)?;
            if let Some(wanted) = target {
                let queue = jstr(&row, &["taskQueue", "task_queue", "queue"]);
                if pages::queue_target(queue) != Some(wanted) {
                    bail!("cannot establish the requested worker assignment for {job}");
                }
            }
            let state = pages::lifecycle(pages::status(&row));
            if state.0 == "Unknown"
                || states
                    .insert(job.to_owned(), (ns.to_owned(), run.to_owned(), state))
                    .is_some()
            {
                bail!("unknown or ambiguous execution for {job}. Reconcile the exact run ID");
            }
            Ok(())
        })
        .await?;
    }

    let (mut completed, mut active, mut missing, mut failed) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut pending = BTreeMap::<String, HashSet<String>>::new();
    for job in &planned {
        match states.get(job) {
            None => missing.push(job),
            Some((_, _, ("Completed", false))) => completed.push(job),
            Some((ns, run, (_, true))) => {
                if !pending.entry(ns.clone()).or_default().insert(run.clone()) {
                    bail!("ambiguous curve run ID");
                }
                active.push(job);
            }
            Some((_, _, (state, false))) => failed.push(json!({"job":job,"state":state})),
        }
    }
    let blocked = !missing.is_empty() || !failed.is_empty();
    let mut verified = Vec::new();
    let mut events = Vec::new();
    if !args.dry_run && !blocked && !args.no_wait && !active.is_empty() {
        let deadline = std::time::Instant::now()
            .checked_add(Duration::from_secs(args.timeout_secs))
            .ok_or_else(|| anyhow::anyhow!("timeout exceeds the clock range"))?;
        for (namespace, runs) in pending {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out before observing all curve runs")
            }
            // A stream can end early or replay a terminal event for an older
            // execution. Check the exact job and run against the queue.
            let seen = stream_flow_events_zap(
                seam,
                &namespace,
                &runs,
                remaining,
                FlowStreamOptions::default(),
                |_| {},
            )
            .await?;
            let mut reported = HashSet::new();
            for ev in seen.into_iter().filter(|e| e.is_terminal()) {
                if states
                    .get(&ev.workflow_id)
                    .is_some_and(|(ns, id, _)| ns == &namespace && id == &ev.run_id)
                    && runs.contains(&ev.run_id)
                    && (ev.namespace.is_empty() || ev.namespace == namespace)
                    && reported.insert(ev.run_id.clone())
                {
                    events.push(
                        json!({"workflow_id":ev.workflow_id,"run_id":ev.run_id,"kind":ev.kind}),
                    );
                }
            }
        }
        for job in &active {
            let (ns, run, _) = &states[*job];
            let row = jobs::describe_activity(seam, ns, job, run).await?;
            let status = pages::lifecycle(pages::status(&row)).0;
            if status != "Completed" {
                bail!("curve job {job} did not complete successfully ({status})")
            }
            verified.push(json!({"workflow_id":job,"run_id":run,"state":status}));
        }
    }
    Ok(json!({
        "study": study,
        "namespace": args.namespace,
        "exclusion_manifest":EXCLUSION_MANIFEST,
        "skipped_completed":completed,
        "skipped_active":active,
        "missing":missing,
        "failed":failed,
        "blocked":blocked,
        "dispatched":[],
        "terminal_events":events,
        "verified_completed":verified,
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
                .ok_or_else(|| anyhow::anyhow!("no private home directory for curve evidence"))?
                .join(".hanzo/research/wal");
            let out = eval_curve(seam, &opts, &wal).await?;
            let msg = format!(
                "{}/{} local diagnostic {}/{} passed. {}. Cloud Eval required for qualification. Evidence {}",
                opts.checkpoint, opts.suite, out["run"]["passed"], out["run"]["n"],
                if out["report_filed"] == true { "Private report verified" }
                else { out["error"].as_str().unwrap_or("Report delivery unconfirmed") },
                out["local_file"].as_str().unwrap_or_default()
            );
            emit(&out, opts.json || as_json, msg)?;
            if out["report_filed"] != true {
                bail!("private curve report delivery unverified. Local evidence retained");
            }
            Ok(())
        }
        CurveCommand::ResumeRung1(opts) => {
            let out = resume_rung1(seam, &opts).await?;
            let msg = format!(
                "Rung-1 {}: completed={}, active at scan={}, missing={}, failed={}, verified after scan={}",
                opts.study, jrows(&out,&["skipped_completed"]).len(), jrows(&out,&["skipped_active"]).len(),
                jrows(&out,&["missing"]).len(), jrows(&out,&["failed"]).len(),jrows(&out,&["verified_completed"]).len(),
            );
            emit(&out, opts.json || as_json, msg)?;
            if !opts.dry_run && out["blocked"] == true {
                bail!("rung incomplete. Reconcile failed attempts and schedule missing work through managed Science with a pinned checkpoint, panel and resource budget");
            }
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
