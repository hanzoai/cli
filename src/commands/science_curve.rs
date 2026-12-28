//! `hanzo science curve` — 6-checkpoint curve, matched 4-suite eval, Science runs.
//! One verb per operation (zero aliases): `status`, `eval`, `resume-rung1`.
//! Live event streaming lives exclusively on top-level `hanzo watch`.

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

use crate::commands::product::{enc, Seam};
use crate::commands::science_runs::{self, RunSpec};

#[path = "science_curve_eval.rs"]
mod eval;
pub use eval::CurveEvalArgs;
use eval::{eval_curve, fetch_promotion_gate, jrows, jstr};

pub const CURVE_SUITES: &[&str] = &["aime_2025", "ifbench", "gpqa_diamond", "oss_40_replication"];
pub const MAX_CANARY_DRIFT_PP: f64 = 1.0;
pub const EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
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
    /// Skip running/completed Rung-1 10K runs, start missing ones, and wait until they end
    ResumeRung1(Box<ResumeRung1Args>),
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Args, Debug, Clone)]
pub struct CurveStatusArgs {
    #[arg(long, default_value = "zen-sota-curve")]
    pub study: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ResumeRung1Args {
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

/// The study's runs, as cloud lists them.
async fn study_runs(seam: &Seam, study: &str) -> Result<Vec<Value>> {
    science_runs::list(seam, &[format!("study={}", enc(study))]).await
}

async fn status_curve(seam: &Seam, args: &CurveStatusArgs) -> Result<Value> {
    let gate = fetch_promotion_gate(seam, &args.study, None).await?;
    let active = study_runs(seam, &args.study)
        .await?
        .iter()
        .filter(|r| !science_runs::is_terminal(r))
        .count();
    let gate_err = gate.check("zen7_100k").err().map(|e| e.to_string());
    Ok(json!({
        "study": args.study,
        "suites": CURVE_SUITES,
        "checkpoints": CURVE_CHECKPOINTS,
        "active_runs": active,
        "promotion_gate_100k": { "passed": gate_err.is_none(), "reason": gate_err, "gate": gate },
    }))
}

pub(crate) async fn resume_rung1(seam: &Seam, args: &ResumeRung1Args) -> Result<Value> {
    let existing: BTreeMap<String, Value> = study_runs(seam, &args.study)
        .await?
        .into_iter()
        .map(|r| (science_runs::id_of(&r).to_string(), r))
        .collect();
    let mut specs = vec![RunSpec {
        kind: "train".into(),
        command: format!(
            "hanzo model train --checkpoint zen7_10k --steps 10000 --exclusion-manifest {EXCLUSION_MANIFEST}"
        ),
        run_id: Some(format!("{}-rung1-10k-train", args.study)),
        benchmark_id: Some("rung1-10k-train".into()),
        ..Default::default()
    }];
    for s in CURVE_SUITES {
        specs.push(RunSpec {
            kind: "eval".into(),
            command: format!(
                "hanzo science curve eval --study {} --checkpoint zen7_10k --suite {s}",
                args.study
            ),
            run_id: Some(format!("{}-rung1-10k-eval-{s}", args.study)),
            benchmark_id: Some((*s).to_string()),
            ..Default::default()
        });
    }
    let (mut skipped_completed, mut skipped_active, mut dispatched, mut tracked) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for mut spec in specs {
        let id = spec.run_id.clone().unwrap_or_default();
        if let Some(run) = existing.get(&id) {
            if science_runs::succeeded(run) {
                skipped_completed.push(id);
                continue;
            }
            if !science_runs::is_terminal(run) {
                skipped_active.push(id.clone());
                tracked.push(id);
                continue;
            }
        }
        if !args.dry_run {
            spec.study_id = Some(args.study.clone());
            spec.candidate_id = Some("zen7_10k".into());
            spec.target = args.target.clone();
            let run = science_runs::submit(seam, &spec).await?;
            tracked.push(science_runs::id_of(&run).to_string());
        }
        dispatched.push(id);
    }
    let mut ended = Vec::new();
    if !args.dry_run && !args.no_wait {
        let timeout = Duration::from_secs(args.timeout_secs.max(1));
        for id in &tracked {
            let run = science_runs::wait(seam, id, timeout).await?;
            ended.push(json!({ "run_id": id, "state": science_runs::state_of(&run) }));
        }
    }
    Ok(json!({
        "study": args.study,
        "exclusion_manifest": EXCLUSION_MANIFEST,
        "skipped_completed": skipped_completed,
        "skipped_active": skipped_active,
        "dispatched": dispatched,
        "ended": ended,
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
            let msg = format!(
                "Rung-1 {}: dispatched={}, skipped_active={}, skipped_completed={}",
                opts.study,
                jrows(&out, &["dispatched"]).len(),
                jrows(&out, &["skipped_active"]).len(),
                jrows(&out, &["skipped_completed"]).len(),
            );
            emit(&out, opts.json || as_json, msg)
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
        "Curve {} ({} checkpoints, active_runs={}, gate_100k={}: {reason})",
        jstr(val, &["study"]),
        CURVE_CHECKPOINTS.len(),
        val.get("active_runs").and_then(Value::as_u64).unwrap_or(0),
        if gate_ok { "PASS" } else { "BLOCKED" }
    )
}

#[cfg(test)]
#[path = "science_curve_tests.rs"]
mod tests;
