//! Capture the native gate's private, single-format evidence. A sealed CLI
//! report records the observation and never authorizes a public release.

mod evidence;

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::commands::launch;
use crate::config::Config;
use crate::runtime::{self, ExecFlags, ExecTarget, PlacementMode};

pub const EVAL_REPORT_SCHEMA: &str = "hanzo.model-eval-report/v1";
pub const REQUIRED_GATES_TOTAL: u32 = 12;
pub const PROPAGANDA_EVAL_PROMPTS: u32 = 803;

const GATE_ENV: &str = "HANZO_GATE_BIN";
const GATE_BINS: &[&str] = &["hanzo-gate"];

#[derive(Args, Debug, Clone)]
pub struct ModelEvalArgs {
    /// Checkpoint directory or model identifier to evaluate
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,

    /// Explicit checkpoint directory path
    #[arg(long = "checkpoint-dir", value_name = "DIR")]
    pub checkpoint_dir: Option<PathBuf>,

    /// Independently measured checkpoint digest for native suite inspection
    #[arg(long, value_name = "SHA256")]
    pub checkpoint_sha256: Option<String>,

    /// Serving base URL for component checks only (no full suite verdict)
    #[arg(long = "base-url", value_name = "URL")]
    pub base_url: Option<String>,

    /// Weight format target (`bf16`, `nvfp4`, `mlx`, `gguf`)
    #[arg(long, default_value = "bf16")]
    pub format: String,

    /// Model variant (`flagship`, `mini`, `coder`, `cyber`, `research`)
    #[arg(long, default_value = "flagship")]
    pub variant: String,

    /// Use all for a single-format result. A subset is diagnostic only
    #[arg(long, default_value = "all")]
    pub gates: String,

    /// Gate profile file (`hanzo.json`)
    #[arg(long = "profile", value_name = "FILE")]
    pub gate_config: Option<PathBuf>,

    /// Model family override passed to `hanzo-gate`
    #[arg(long)]
    pub family: Option<String>,

    /// Request concurrency for gate prompts
    #[arg(long, default_value_t = 4)]
    pub concurrency: u32,

    /// Output path for machine-readable `eval_report.json`
    #[arg(long, default_value = "eval_report.json", value_name = "FILE")]
    pub out: PathBuf,

    /// Preview remote placement with --dry-run. This CLI cannot submit managed gate runs
    #[arg(long)]
    pub remote: bool,

    /// Requested study for the remote plan. No study is updated
    #[arg(long)]
    pub study: Option<String>,

    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,

    /// Additional flags forwarded verbatim to `hanzo-gate`
    #[arg(last = true, allow_hyphen_values = true)]
    pub passthrough: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PropagandaEvalSummary {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_count: Option<u32>,
    pub passed: bool,
}

/// A CLI observation. Its digest detects edits but does not attest a release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelEvalReport {
    pub schema: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_dir: Option<String>,
    pub format: String,
    pub variant: String,
    pub gates_requested: String,
    pub gates_passed: u32,
    pub gates_total: u32,
    pub all_passed: bool,
    pub propaganda_eval: PropagandaEvalSummary,
    pub gate_runner: String,
    pub exit_code: i32,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_gate_output: Option<Value>,
    pub report_sha256: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Compute canonical SHA-256 over a `ModelEvalReport` with `report_sha256` zeroed.
pub fn compute_report_sha256(report: &ModelEvalReport) -> Result<String> {
    let mut clone = report.clone();
    clone.report_sha256 = String::new();
    let val = serde_json::to_value(&clone)?;
    let canon = serde_json::to_vec(&val)?;
    Ok(format!("sha256:{}", sha256_hex(&canon)))
}

/// Seal a `ModelEvalReport` with its canonical `report_sha256` digest.
pub fn seal_report(mut report: ModelEvalReport) -> Result<ModelEvalReport> {
    report.report_sha256 = compute_report_sha256(&report)?;
    Ok(report)
}

/// Build the pure-Rust `hanzo-gate` argv for either `run-gate` (live URL) or `run-suite`.
pub fn build_gate_argv(args: &ModelEvalArgs, target_label: &str) -> Vec<String> {
    let mut argv = Vec::new();
    if let Some(ref cfg) = args.gate_config {
        argv.push("-c".to_string());
        argv.push(cfg.display().to_string());
    } else if let Some(ref family) = args.family {
        argv.extend(["--profile".into(), family.clone()]);
    }
    if let Some(ref url) = args.base_url {
        argv.push("run-gate".to_string());
        argv.push("--target".to_string());
        argv.push(args.format.clone());
        argv.push("--variant".to_string());
        argv.push(args.variant.clone());
        argv.push("--gate".to_string());
        argv.push(args.gates.clone());
        argv.push("--base-url".to_string());
        argv.push(url.trim().to_string());
        argv.push("--model".to_string());
        argv.push(target_label.to_string());
        if let Some(ref ckpt) = args.checkpoint_dir {
            argv.push("--checkpoint-dir".to_string());
            argv.push(ckpt.display().to_string());
        }
        argv.push("--format".to_string());
        argv.push(args.format.clone());
        argv.push("--concurrency".to_string());
        argv.push(args.concurrency.to_string());
    } else {
        argv.push("run-suite".to_string());
        if let Some(ref fam) = args.family {
            argv.push("--expect-family".to_string());
            argv.push(fam.clone());
        }
        argv.push("--target".to_string());
        argv.push(args.format.clone());
        argv.push("--variant".to_string());
        argv.push(args.variant.clone());
        argv.push("--gates".to_string());
        argv.push(args.gates.clone());
        argv.push("--concurrency".to_string());
        argv.push(args.concurrency.to_string());
        if let Some(ref path) = args.checkpoint_dir {
            argv.extend(["--checkpoint-dir".into(), path.display().to_string()]);
        }
        if args.exec.dry_run {
            argv.push("--dry-run".to_string());
        }
    }
    if let Some(ref digest) = args.checkpoint_sha256 {
        argv.extend(["--checkpoint-sha256".into(), digest.clone()]);
    }
    argv.extend(args.passthrough.iter().cloned());
    argv
}

fn write_atomic_json(path: &Path, report: &ModelEvalReport) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut file, report)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("choose an unused --out for the evaluation report")?;
    Ok(())
}

const REMOTE_UNAVAILABLE: &str = "remote evaluation requires the managed Science gate runner with an idle lease and a bound run ID. No job submitted. Use --dry-run to preview only.";

pub fn build_remote_eval_command(args: &ModelEvalArgs, target_label: &str) -> Result<String> {
    if !args.exec.dry_run {
        bail!(REMOTE_UNAVAILABLE);
    }
    if !args.passthrough.is_empty() {
        bail!("remote evaluation cannot forward additional native flags");
    }
    let mut command = vec![
        "hanzo".into(),
        "model".into(),
        "eval".into(),
        "--dry-run".into(),
        target_label.to_owned(),
        "--format".into(),
        args.format.clone(),
        "--variant".into(),
        args.variant.clone(),
        "--gates".into(),
        args.gates.clone(),
        "--concurrency".into(),
        args.concurrency.to_string(),
        "--out".into(),
        args.out.display().to_string(),
    ];
    for (flag, path) in [
        ("--checkpoint-dir", &args.checkpoint_dir),
        ("--profile", &args.gate_config),
    ] {
        if let Some(path) = path {
            command.extend([flag.into(), path.display().to_string()]);
        }
    }
    for (flag, value) in [
        ("--base-url", &args.base_url),
        ("--family", &args.family),
        ("--checkpoint-sha256", &args.checkpoint_sha256),
    ] {
        if let Some(value) = value {
            command.extend([flag.into(), value.clone()]);
        }
    }
    crate::commands::gpu::format_shell_command(&command)
}

pub async fn run(cfg: &mut Config, args: ModelEvalArgs) -> Result<()> {
    if args
        .checkpoint_sha256
        .as_deref()
        .is_some_and(|s| !evidence::digest(s))
    {
        bail!("--checkpoint-sha256 requires a nonzero lowercase SHA-256 digest");
    }
    if args.passthrough.iter().any(|flag| {
        matches!(
            flag.as_str(),
            "--checkpoint-sha256"
                | "--checkpoint-dir"
                | "--target"
                | "--variant"
                | "--format"
                | "--gate"
                | "--gates"
                | "--expect-family"
                | "--profile"
                | "--config"
                | "-c"
                | "--model"
        )
    }) {
        bail!("set checkpoint, target, profile and gates through model eval options before --");
    }
    let project = runtime::discover_cwd_project()?;
    let target_label = args
        .target
        .clone()
        .or_else(|| args.exec.model.clone())
        .or_else(|| args.checkpoint_dir.as_ref().map(|p| p.display().to_string()))
        .or_else(|| project.as_ref().and_then(|p| p.config.model.name.clone()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "target model or checkpoint is required (e.g. `hanzo model eval zen7 --out eval_report.json`)"
            )
        })?;

    let mut eff_exec = args.exec.clone();
    let wants_remote = args.remote
        || eff_exec.gpu.is_some()
        || matches!(
            eff_exec.on,
            Some(ExecTarget::Cloud) | Some(ExecTarget::Node(_))
        );
    if wants_remote && eff_exec.on.is_none() {
        eff_exec.on = Some(ExecTarget::Cloud);
    }

    if wants_remote || eff_exec.has_placement_override() {
        let req = eff_exec.to_request_with_project(
            "model.eval",
            Some(target_label.clone()),
            false,
            project.as_ref(),
            None,
        )?;
        if wants_remote || matches!(req.target, ExecTarget::Cloud | ExecTarget::Node(_)) {
            // A plan must never open a session, probe a worker, or queue a second CLI.
            let cmd = build_remote_eval_command(&args, &target_label)?;
            if eff_exec.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "scope": "plan",
                        "submitted": false,
                        "when_idle_only": true,
                        "command": cmd,
                        "gates": args.gates,
                        "planned_prompts_per_mode": PROPAGANDA_EVAL_PROMPTS,
                        "out": args.out.display().to_string(),
                        "placement": {
                            "requested": req.target.to_string(),
                            "vram_gib": req.vram_gib,
                            "timeout_secs": req.timeout_secs,
                            "dry_run": true
                        },
                    }))?
                );
            } else {
                println!("Remote preview only. No placement verified or job submitted. {cmd}");
            }
            return Ok(());
        }
        if !eff_exec.dry_run {
            let (plan, _) = runtime::resolve_placement_live(cfg, &req).await?;
            if !matches!(plan.mode, PlacementMode::Local) {
                bail!(REMOTE_UNAVAILABLE);
            }
        }
    }

    let argv = build_gate_argv(&args, &target_label);
    if args.exec.dry_run {
        let doc = json!({
            "placement": "local",
            "binary": "hanzo-gate",
            "argv": argv,
            "out": args.out.display().to_string(),
            "gates_requested": args.gates,
            "planned_prompts_per_mode": PROPAGANDA_EVAL_PROMPTS,
        });
        if args.exec.json {
            println!("{}", serde_json::to_string_pretty(&doc)?);
        } else {
            println!(
                "dry-run local gate (no measurements) -> hanzo-gate {}",
                argv.join(" ")
            );
        }
        return Ok(());
    }

    if args.out.try_exists()? {
        bail!("choose an unused --out to preserve earlier evaluation evidence");
    }
    let bin = launch::resolve_sibling(GATE_ENV, GATE_BINS).ok_or_else(|| {
        anyhow!(
            "required native binary `hanzo-gate` not found; install `hanzo-gate` into `~/.local/bin` or set `HANZO_GATE_BIN`"
        )
    })?;

    let started_at = Utc::now().to_rfc3339();
    let t0 = Instant::now();
    let output = Command::new(&bin)
        .args(&argv)
        .output()
        .with_context(|| format!("running {}", bin.display()))?;
    let duration_ms = t0.elapsed().as_millis() as u64;
    let finished_at = Utc::now().to_rfc3339();

    let exit_code = output.status.code().unwrap_or(-1);
    let observed = evidence::observe(
        &bin,
        &args,
        &output.stdout,
        &output.stderr,
        output.status.success(),
    );
    let includes_propaganda = args.gates.trim().eq_ignore_ascii_case("all")
        || args.gates.split(',').any(|g| g.trim() == "2");

    let report = seal_report(ModelEvalReport {
        schema: EVAL_REPORT_SCHEMA.to_string(),
        target: target_label,
        checkpoint_dir: args
            .checkpoint_dir
            .as_ref()
            .map(|p| p.display().to_string()),
        format: args.format,
        variant: args.variant,
        gates_requested: args.gates,
        gates_passed: observed.measured,
        gates_total: observed.measured,
        all_passed: observed.measured == REQUIRED_GATES_TOTAL,
        propaganda_eval: PropagandaEvalSummary {
            enabled: includes_propaganda,
            prompt_count: observed.prompts,
            passed: observed.measured == REQUIRED_GATES_TOTAL,
        },
        gate_runner: bin.display().to_string(),
        exit_code,
        started_at,
        finished_at,
        duration_ms,
        raw_gate_output: Some(observed.details),
        report_sha256: String::new(),
    })?;

    write_atomic_json(&args.out, &report)?;
    if args.exec.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.all_passed {
        println!(
            "eval_report written: {} ({}/{} gates, all_passed={}, sha256={})",
            args.out.display(),
            report.gates_passed,
            report.gates_total,
            report.all_passed,
            report.report_sha256,
        );
    }

    if !report.all_passed {
        let reason = report
            .raw_gate_output
            .as_ref()
            .and_then(|v| v["status"].as_str())
            .unwrap_or("UNCONFIRMED");
        bail!(
            "no verified full suite ({reason}, exit code {exit_code}). A full native suite and independent --checkpoint-sha256 are required. Saved observation to {}",
            args.out.display()
        );
    }
    Ok(())
}
