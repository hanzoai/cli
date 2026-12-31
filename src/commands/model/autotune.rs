//! `hanzo model autotune` — Pure-Rust Wave-7 native `hanzo-engine autotune` hardware
//! discovery and closed-loop autotuner profile inspection/calibration.

use anyhow::{anyhow, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::commands::launch;
use crate::commands::science::{dispatch_gpu_queue, GpuQueueDispatchOptions};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::config::Config;
use crate::runtime::{self, ExecFlags};

const ENGINE_ENV: &str = "HANZO_ENGINE_BIN";
const ENGINE_BINS: &[&str] = &["hanzo-engine"];

#[derive(Args, Debug, Clone)]
#[command(args_conflicts_with_subcommands = true)]
pub struct AutotuneArgs {
    #[command(subcommand)]
    pub command: Option<AutotuneCommand>,

    /// Model ID, alias, or local checkpoint path (shorthand for `calibrate`)
    #[arg(short = 'm', long = "model", value_name = "MODEL")]
    pub model: Option<String>,

    /// Target autotuner profile path (load/save)
    #[arg(long, value_name = "FILE")]
    pub profile: Option<PathBuf>,

    /// Emit structured JSON output
    #[arg(long)]
    pub json: bool,

    /// Print the Wave-7 `hanzo-engine autotune` plan without executing
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Extra arguments passed through to `hanzo-engine autotune`
    #[arg(last = true, allow_hyphen_values = true)]
    pub passthrough: Vec<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum AutotuneCommand {
    /// Discover local accelerator topology, memory bandwidth, and Wave-7 autotuner capabilities
    Discover {
        /// Emit structured JSON output
        #[arg(long)]
        json: bool,
        /// Print resolved command without invoking `hanzo-engine`
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Extra arguments passed through to `hanzo-engine autotune discover`
        #[arg(last = true, allow_hyphen_values = true)]
        passthrough: Vec<String>,
    },
    /// Inspect cached or specified Wave-7 autotuner profiles (`~/.hanzo/autotune/`)
    Inspect {
        /// Specific profile JSON path to inspect (defaults to scanning `~/.hanzo/autotune/`)
        #[arg(long, value_name = "FILE")]
        profile: Option<PathBuf>,
        /// Delegate inspection to `hanzo-engine autotune inspect` instead of reading local profile JSON
        #[arg(long)]
        engine: bool,
        /// Emit structured JSON output
        #[arg(long)]
        json: bool,
        /// Print resolved command without executing
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Run Wave-7 closed-loop autotuner calibration for a model checkpoint
    Calibrate {
        /// Model ID, alias, or local checkpoint path
        #[arg(id = "calibrate_target", value_name = "MODEL")]
        model: Option<String>,
        /// Output profile path for calibrated kernel/batch/context parameters
        #[arg(long, value_name = "FILE")]
        profile: Option<PathBuf>,
        /// Calibration time budget in seconds
        #[arg(long = "budget-secs")]
        budget_secs: Option<u64>,
        /// Optional optimization target (`throughput`, `latency`, `memory`, `balanced`)
        #[arg(long)]
        target: Option<String>,
        /// Dispatch calibration remotely on Science idle-only GPU pool
        #[arg(long)]
        remote: bool,
        /// Unified execution, resource, and placement flags
        #[command(flatten)]
        exec: Box<ExecFlags>,
        /// Extra arguments forwarded verbatim to `hanzo-engine autotune calibrate`
        #[arg(last = true, allow_hyphen_values = true)]
        passthrough: Vec<String>,
    },
}

/// Planned Wave-7 `hanzo-engine autotune` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutotunePlan {
    /// Inspect local autotuner profile files in pure Rust.
    LocalProfileInspect {
        profile: Option<PathBuf>,
        json: bool,
    },
    /// Invoke native `hanzo-engine` with exact argv.
    ExecEngine { argv: Vec<String>, json: bool },
}

pub fn default_profile_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![crate::paths::hanzo_home().join("autotune")];
    if let Some(cache) = dirs::cache_dir() {
        dirs.push(cache.join("hanzo").join("autotune"));
    }
    dirs
}

/// Plan a local `hanzo model autotune` invocation cleanly for testing and execution.
pub fn plan_autotune(args: &AutotuneArgs) -> Result<AutotunePlan> {
    match &args.command {
        Some(AutotuneCommand::Discover {
            json, passthrough, ..
        }) => {
            let mut argv = vec!["autotune".to_string(), "discover".to_string()];
            if *json {
                argv.push("--json".to_string());
            }
            argv.extend(passthrough.iter().cloned());
            Ok(AutotunePlan::ExecEngine { argv, json: *json })
        }
        Some(AutotuneCommand::Inspect {
            profile,
            engine,
            json,
            ..
        }) => {
            if *engine {
                let mut argv = vec!["autotune".to_string(), "inspect".to_string()];
                if let Some(p) = profile {
                    argv.push("--profile".to_string());
                    argv.push(p.display().to_string());
                }
                if *json {
                    argv.push("--json".to_string());
                }
                Ok(AutotunePlan::ExecEngine { argv, json: *json })
            } else {
                Ok(AutotunePlan::LocalProfileInspect {
                    profile: profile.clone(),
                    json: *json,
                })
            }
        }
        Some(AutotuneCommand::Calibrate {
            model,
            profile,
            budget_secs,
            target,
            exec,
            passthrough,
            ..
        }) => {
            let resolved_model = model
                .clone()
                .or_else(|| exec.model.clone())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "model ID or checkpoint path is required for `hanzo model autotune calibrate`"
                    )
                })?;
            let mut argv = vec![
                "autotune".to_string(),
                "calibrate".to_string(),
                "--model".to_string(),
                resolved_model,
            ];
            if let Some(p) = profile {
                argv.push("--profile".to_string());
                argv.push(p.display().to_string());
            }
            if let Some(secs) = budget_secs {
                argv.push("--budget-secs".to_string());
                argv.push(secs.to_string());
            }
            if let Some(t) = target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--target".to_string());
                argv.push(t.to_string());
            }
            if exec.json {
                argv.push("--json".to_string());
            }
            argv.extend(passthrough.iter().cloned());
            Ok(AutotunePlan::ExecEngine {
                argv,
                json: exec.json,
            })
        }
        None => {
            let mut argv = vec!["autotune".to_string()];
            if let Some(ref m) = args.model {
                argv.push("calibrate".to_string());
                argv.push("--model".to_string());
                argv.push(m.trim().to_string());
            } else {
                argv.push("discover".to_string());
            }
            if let Some(ref p) = args.profile {
                argv.push("--profile".to_string());
                argv.push(p.display().to_string());
            }
            if args.json {
                argv.push("--json".to_string());
            }
            argv.extend(args.passthrough.iter().cloned());
            Ok(AutotunePlan::ExecEngine {
                argv,
                json: args.json,
            })
        }
    }
}

/// Inspect autotuner profile JSON files from a specific path or search directories.
pub fn load_autotune_profiles(
    specific: Option<&Path>,
    search_dirs: &[PathBuf],
) -> Result<Vec<Value>> {
    let mut files = Vec::new();
    if let Some(p) = specific {
        if !p.is_file() {
            anyhow::bail!("autotuner profile `{}` does not exist", p.display());
        }
        files.push(p.to_path_buf());
    } else {
        for dir in search_dirs {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file()
                        && path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                    {
                        files.push(path);
                    }
                }
            }
        }
        files.sort();
    }

    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let raw = std::fs::read_to_string(&f)
            .with_context(|| format!("reading autotune profile {}", f.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .with_context(|| format!("parsing autotune profile JSON {}", f.display()))?;
        out.push(json!({
            "path": f.display().to_string(),
            "profile": parsed,
        }));
    }
    Ok(out)
}

fn calibration_command(
    model: &str,
    profile: Option<&Path>,
    budget_secs: Option<u64>,
    target: Option<&str>,
) -> Result<String> {
    let mut argv = vec![
        "hanzo".into(),
        "model".into(),
        "autotune".into(),
        "calibrate".into(),
        "--on".into(),
        "local".into(),
        format!("--model={model}"),
    ];
    if let Some(p) = profile {
        let path = p
            .to_str()
            .context("managed calibration needs a UTF-8 profile path")?;
        argv.push(format!("--profile={path}"));
    }
    if let Some(seconds) = budget_secs {
        argv.push(format!("--budget-secs={seconds}"));
    }
    if let Some(t) = target.map(str::trim).filter(|s| !s.is_empty()) {
        argv.push(format!("--target={t}"));
    }
    crate::commands::gpu::format_shell_command(&argv)
}

pub async fn run(cfg: &mut Config, args: AutotuneArgs) -> Result<()> {
    // Handle remote calibration dispatch via Science idle-only GPU queue if requested.
    if let Some(AutotuneCommand::Calibrate {
        ref model,
        ref profile,
        budget_secs,
        ref target,
        remote,
        ref exec,
        ref passthrough,
    }) = args.command
    {
        let eff_exec = super::bench::benchmark_exec(exec, remote)?;
        if eff_exec.has_placement_override() {
            let resolved_model = model
                .clone()
                .or_else(|| eff_exec.model.clone())
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty())
                .ok_or_else(|| anyhow!("model ID is required for remote autotune calibration"))?;
            let req = eff_exec.to_request("model.autotune", Some(resolved_model.clone()), false)?;
            let (plan, seam) = runtime::resolve_placement_live(cfg, &req).await?;
            if super::bench::uses_worker(&eff_exec, remote, &plan)? {
                anyhow::ensure!(
                    passthrough.is_empty(),
                    "managed calibration cannot use engine passthrough"
                );
                let cmd = calibration_command(
                    &resolved_model,
                    profile.as_deref(),
                    budget_secs,
                    target.as_deref(),
                )?;
                if eff_exec.dry_run {
                    if eff_exec.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "when_idle_only": true,
                                "command": cmd,
                                "placement": plan,
                            }))?
                        );
                        return Ok(());
                    }
                    return runtime::emit_plan(&plan, false);
                }
                let seam = seam.context("remote calibration requires authenticated placement")?;
                let out = dispatch_gpu_queue(
                    &seam,
                    &GpuQueueDispatchOptions {
                        command: cmd,
                        target: plan.dispatch_target(),
                        min_memory_gb: req.vram_gib.map(|v| v as f64),
                        allow_when_busy: false,
                        max_compute_seconds: plan.timeout_secs,
                        activity_type: Some("research.bench".to_string()),
                        namespace: Some(DEFAULT_FLOW_NAMESPACE.to_string()),
                        wait: plan.watch && !plan.detach,
                        wait_timeout_seconds: plan.timeout_secs,
                        reproducibility: plan.reproducibility.clone(),
                        ..Default::default()
                    },
                )
                .await?;
                let receipt = runtime::receipt_from_dispatch(&plan, &out);
                return runtime::emit_receipt(&receipt, eff_exec.json);
            }
        }
    }

    let dry_run = match &args.command {
        Some(AutotuneCommand::Discover { dry_run, .. })
        | Some(AutotuneCommand::Inspect { dry_run, .. }) => *dry_run,
        Some(AutotuneCommand::Calibrate { exec, .. }) => exec.dry_run,
        None => args.dry_run,
    };

    match plan_autotune(&args)? {
        AutotunePlan::LocalProfileInspect { profile, json } => {
            let dirs = default_profile_dirs();
            let profiles = load_autotune_profiles(profile.as_deref(), &dirs)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "profiles": profiles,
                        "search_dirs": dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>(),
                    }))?
                );
            } else if profiles.is_empty() {
                println!(
                    "No cached Wave-7 autotuner profiles found (searched {}). Run `hanzo model autotune calibrate <MODEL>` to generate one.",
                    dirs.iter()
                        .map(|d| d.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            } else {
                println!("Found {} Wave-7 autotuner profile(s):", profiles.len());
                for item in &profiles {
                    let path = item["path"].as_str().unwrap_or("-");
                    let model = item
                        .pointer("/profile/model")
                        .or_else(|| item.pointer("/profile/model_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("-");
                    let hw = item
                        .pointer("/profile/hardware")
                        .or_else(|| item.pointer("/profile/device"))
                        .and_then(Value::as_str)
                        .unwrap_or("-");
                    println!("  • {path}  (model={model}, hardware={hw})");
                }
            }
            Ok(())
        }
        AutotunePlan::ExecEngine { argv, json } => {
            if dry_run {
                let doc = json!({
                    "binary": "hanzo-engine",
                    "argv": argv,
                });
                if json {
                    println!("{}", serde_json::to_string_pretty(&doc)?);
                } else {
                    println!("dry-run -> hanzo-engine {}", argv.join(" "));
                }
                return Ok(());
            }
            let bin = launch::resolve_sibling(ENGINE_ENV, ENGINE_BINS).ok_or_else(|| {
                anyhow!(
                    "required native binary `hanzo-engine` not found; install Wave-7 `hanzo-engine` or set `HANZO_ENGINE_BIN`"
                )
            })?;
            launch::exec(&bin, &argv).with_context(|| "executing `hanzo-engine autotune`")
        }
    }
}

#[cfg(test)]
#[test]
fn managed_calibration_stays_on_the_leased_host() -> Result<()> {
    use clap::Parser;
    let command = calibration_command("zen7", None, Some(90), Some("throughput"))?;
    let cli = crate::Cli::try_parse_from(command.split_whitespace())?;
    let Some(crate::Commands::Model {
        command: super::ModelCommands::Autotune(args),
    }) = cli.command
    else {
        anyhow::bail!("expected model autotune");
    };
    let Some(AutotuneCommand::Calibrate {
        ref exec,
        remote,
        budget_secs,
        ..
    }) = args.command
    else {
        anyhow::bail!("expected calibration");
    };
    assert!(!remote);
    assert_eq!(budget_secs, Some(90));
    let flags = super::bench::benchmark_exec(exec, remote)?;
    assert_eq!(flags.on, Some(runtime::ExecTarget::Local));
    assert_eq!(flags.model.as_deref(), Some("zen7"));
    Ok(())
}
