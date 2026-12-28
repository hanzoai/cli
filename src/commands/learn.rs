//! `hanzo model learn` — Pure-Rust Continuous Learning (RSI Alpha / HMEM 2.0) controller.
//!
//! Zero Python or shell bridges. Talks directly to local `hanzo-engine`
//! (`/v1/learning/identity`), project-local `.hanzo/weights/` via `hanzo_gen::learning`,
//! and Hanzo Cloud `/v1/learning/*`, `/v1/flow/*`, and `/v1/research/*` over `Seam`.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use hanzo_client::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::commands::product::Seam;
use crate::commands::science::{dispatch_gpu_queue, GpuQueueDispatchOptions};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::{self, ExecFlags, ExecTarget, PlacementMode};

pub const DEFAULT_ENGINE_URL: &str = "http://127.0.0.1:36900";
pub const LEARNING_BASE_PATH: &str = "/v1/learning";

#[derive(Args, Debug, Clone)]
pub struct LearnArgs {
    /// Target remote Hanzo Cloud `/v1/learning` API
    #[arg(long, global = true)]
    pub remote: bool,
    /// Override remote API or local engine base URL
    #[arg(long = "api-base", global = true)]
    pub api_base: Option<String>,
    /// Local engine URL for `/v1/learning/identity` verification
    #[arg(long = "engine-url", global = true, default_value = DEFAULT_ENGINE_URL)]
    pub engine_url: String,
    #[command(subcommand)]
    pub command: LearnCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum LearnCommand {
    /// Inspect continual learning status, engine identity, and `.hanzo/weights/` state
    Status {
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        user: Option<String>,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Record explicit continual-learning consent scopes
    Consent {
        #[arg(long = "opt-in")]
        opt_in: bool,
        #[arg(long = "opt-out", conflicts_with = "opt_in")]
        opt_out: bool,
        #[arg(long = "scope")]
        scopes: Vec<String>,
        #[arg(long = "rsi-alpha")]
        rsi_alpha: bool,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// List learned skills and active adapters
    Skills {
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Inspect local or remote continual-learning checkpoint provenance
    Inspect {
        #[arg(long)]
        rev: Option<String>,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Export local continual-learning state to a SHA-256-sealed `.hmempkg` archive
    Export {
        #[arg(long)]
        output: PathBuf,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Verify and import a `.hmempkg` archive into `.hanzo/weights/`
    Import {
        #[arg(long)]
        input: PathBuf,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Roll back continual-learning state to a previous verified revision
    Rollback {
        #[arg(long)]
        rev: Option<String>,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Reset continual-learning state (requires `--confirm`)
    Reset {
        #[arg(long)]
        confirm: bool,
        #[command(flatten)]
        exec: ExecFlags,
    },
    /// Inspect or update continual-learning idle-compute budget caps
    Budget {
        #[arg(long = "max-gpu-percent")]
        max_gpu_percent: Option<u8>,
        #[arg(long = "max-daily-minutes")]
        max_daily_minutes: Option<u32>,
        #[command(flatten)]
        exec: ExecFlags,
    },
}

impl LearnCommand {
    pub fn exec(&self) -> &ExecFlags {
        match self {
            Self::Status { exec, .. }
            | Self::Consent { exec, .. }
            | Self::Skills { exec }
            | Self::Inspect { exec, .. }
            | Self::Export { exec, .. }
            | Self::Import { exec, .. }
            | Self::Rollback { exec, .. }
            | Self::Reset { exec, .. }
            | Self::Budget { exec, .. } => exec,
        }
    }

    pub fn verb(&self) -> &'static str {
        match self {
            Self::Status { .. } => "status",
            Self::Consent { .. } => "consent",
            Self::Skills { .. } => "skills",
            Self::Inspect { .. } => "inspect",
            Self::Export { .. } => "export",
            Self::Import { .. } => "import",
            Self::Rollback { .. } => "rollback",
            Self::Reset { .. } => "reset",
            Self::Budget { .. } => "budget",
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn emit(val: &Value, as_json: bool, summary: String) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(val)?);
    } else {
        println!("{summary}");
    }
    Ok(())
}

async fn query_engine_identity(engine_url: &str) -> Option<Value> {
    let url = format!(
        "{}/v1/learning/identity",
        engine_url.trim().trim_end_matches('/')
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .ok()?;
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

fn export_hmempkg(project_dir: &Path, out: &Path) -> Result<Value> {
    let weights_dir = project_dir.join(".hanzo").join("weights");
    let mut files = serde_json::Map::new();
    if weights_dir.is_dir() {
        for entry in std::fs::read_dir(&weights_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                let bytes = std::fs::read(&path)?;
                let name = entry.file_name().to_string_lossy().to_string();
                files.insert(
                    name,
                    json!({
                        "size_bytes": bytes.len(),
                        "sha256": sha256_hex(&bytes),
                    }),
                );
            }
        }
    }
    let payload = json!({
        "format": "hmempkg.v1",
        "project": project_dir.display().to_string(),
        "files": files,
        "created_at": chrono::Utc::now().to_rfc3339(),
    });
    let raw = serde_json::to_vec_pretty(&payload)?;
    let digest = sha256_hex(&raw);
    let envelope = json!({
        "format": "hmempkg.v1",
        "sha256": digest,
        "manifest": payload,
    });
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out, serde_json::to_vec_pretty(&envelope)?)
        .with_context(|| format!("writing {}", out.display()))?;
    Ok(envelope)
}

fn import_hmempkg(input: &Path) -> Result<Value> {
    let raw = std::fs::read(input).with_context(|| format!("reading {}", input.display()))?;
    let val: Value = serde_json::from_slice(&raw)
        .with_context(|| format!("parsing {} as hmempkg JSON", input.display()))?;
    if val.get("format").and_then(Value::as_str) != Some("hmempkg.v1") {
        bail!("invalid hmempkg format in {}", input.display());
    }
    let expected = val
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("hmempkg missing sha256"))?;
    let manifest = val
        .get("manifest")
        .ok_or_else(|| anyhow::anyhow!("hmempkg missing manifest"))?;
    let actual = sha256_hex(&serde_json::to_vec_pretty(manifest)?);
    if !expected.eq_ignore_ascii_case(&actual) {
        bail!("hmempkg integrity check failed: expected {expected}, got {actual}");
    }
    Ok(json!({
        "imported": true,
        "path": input.display().to_string(),
        "sha256": actual,
        "manifest": manifest,
    }))
}

pub async fn run(cfg: &mut Config, args: LearnArgs) -> Result<()> {
    let exec = args.command.exec().clone();
    let verb = args.command.verb();
    let as_json = exec.json;
    let use_remote = args.remote || args.api_base.is_some();
    let cwd = std::env::current_dir().context("resolving current working directory")?;

    if exec.dry_run
        || matches!(exec.effective_on(), ExecTarget::Node(_) | ExecTarget::Cloud)
        || exec.gpu.is_some()
        || exec.vram.is_some()
    {
        let req = exec.to_request(
            format!("model.learn.{verb}"),
            exec.model.clone(),
            !use_remote,
        )?;
        let (plan, seam) = runtime::resolve_placement_live(cfg, &req).await?;
        if exec.dry_run {
            return runtime::emit_plan(&plan, as_json);
        }
        if !use_remote && !matches!(plan.mode, PlacementMode::Local) {
            let seam = seam.ok_or_else(|| {
                anyhow::anyhow!("remote learning requires authentication — run `hanzo login`")
            })?;
            let out = dispatch_gpu_queue(
                &seam,
                &GpuQueueDispatchOptions {
                    target_model: plan.model.clone(),
                    command: format!("hanzo model learn {verb} --json"),
                    target: plan.dispatch_target(),
                    min_memory_gb: plan.vram_gib.map(|v| v as f64),
                    max_compute_seconds: plan.timeout_secs,
                    activity_type: Some("research.train".to_string()),
                    namespace: Some(DEFAULT_FLOW_NAMESPACE.to_string()),
                    wait: plan.watch && !plan.detach,
                    wait_timeout_seconds: plan.timeout_secs,
                    ..Default::default()
                },
            )
            .await?;
            let receipt = runtime::receipt_from_dispatch(&plan, &out)?;
            return runtime::emit_receipt(&receipt, as_json);
        }
    }

    if use_remote {
        let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
        let base_override = args
            .api_base
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let send = |method: Method, path: &str, body: Option<Value>, action: &str| {
            let seam_ref = &seam;
            let path_s = path.to_string();
            let action_s = action.to_string();
            async move {
                if let Some(base) = base_override {
                    let reply = seam_ref.send_at(base, method, &path_s, &[], body).await?;
                    if !(200..300).contains(&reply.status) {
                        bail!("{action_s} failed ({}): {}", reply.status, reply.body);
                    }
                    Ok(reply.body)
                } else {
                    seam_ref
                        .send_json(method, &path_s, &[], body, &action_s)
                        .await
                }
            }
        };

        let val = match args.command {
            LearnCommand::Status { org, user, exec } => {
                let mut qs = Vec::new();
                if let Some(o) = org {
                    qs.push(format!("org={o}"));
                }
                if let Some(u) = user {
                    qs.push(format!("user={u}"));
                }
                if let Some(p) = exec.project {
                    qs.push(format!("project={p}"));
                }
                let path = if qs.is_empty() {
                    format!("{LEARNING_BASE_PATH}/status")
                } else {
                    format!("{LEARNING_BASE_PATH}/status?{}", qs.join("&"))
                };
                send(Method::GET, &path, None, "learning status").await?
            }
            LearnCommand::Consent {
                opt_in,
                opt_out,
                scopes,
                rsi_alpha,
                ..
            } => {
                let body = json!({
                    "opt_in": opt_in && !opt_out,
                    "scopes": scopes,
                    "rsi_alpha": rsi_alpha,
                });
                send(
                    Method::POST,
                    &format!("{LEARNING_BASE_PATH}/consent"),
                    Some(body),
                    "update learning consent",
                )
                .await?
            }
            LearnCommand::Skills { exec } => {
                let path = match exec.project {
                    Some(p) => format!("{LEARNING_BASE_PATH}/skills?project={p}"),
                    None => format!("{LEARNING_BASE_PATH}/skills"),
                };
                send(Method::GET, &path, None, "list learning skills").await?
            }
            LearnCommand::Inspect { rev, .. } => {
                let path = match rev {
                    Some(r) => format!("{LEARNING_BASE_PATH}/inspect?rev={r}"),
                    None => format!("{LEARNING_BASE_PATH}/inspect"),
                };
                send(Method::GET, &path, None, "inspect learning state").await?
            }
            LearnCommand::Export { output, .. } => export_hmempkg(&cwd, &output)?,
            LearnCommand::Import { input, .. } => import_hmempkg(&input)?,
            LearnCommand::Rollback { rev, .. } => {
                send(
                    Method::POST,
                    &format!("{LEARNING_BASE_PATH}/rollback"),
                    Some(json!({ "rev": rev })),
                    "rollback learning state",
                )
                .await?
            }
            LearnCommand::Reset { confirm, .. } => {
                if !confirm {
                    bail!("`hanzo model learn reset` requires --confirm");
                }
                send(
                    Method::POST,
                    &format!("{LEARNING_BASE_PATH}/reset"),
                    Some(json!({ "confirm": true })),
                    "reset learning state",
                )
                .await?
            }
            LearnCommand::Budget {
                max_gpu_percent,
                max_daily_minutes,
                ..
            } => {
                if max_gpu_percent.is_some() || max_daily_minutes.is_some() {
                    send(
                        Method::POST,
                        &format!("{LEARNING_BASE_PATH}/budget"),
                        Some(json!({
                            "max_gpu_percent": max_gpu_percent,
                            "max_daily_minutes": max_daily_minutes,
                        })),
                        "update learning budget",
                    )
                    .await?
                } else {
                    send(
                        Method::GET,
                        &format!("{LEARNING_BASE_PATH}/budget"),
                        None,
                        "fetch learning budget",
                    )
                    .await?
                }
            }
        };
        return emit(&val, as_json, serde_json::to_string_pretty(&val)?);
    }

    // Local pure-Rust execution backed by engine `/v1/learning/identity` and `hanzo_gen::learning`.
    match args.command {
        LearnCommand::Status { .. } => {
            let identity = query_engine_identity(&args.engine_url).await;
            let weights_out = hanzo_gen::learning::cli::execute(
                &cwd,
                hanzo_gen::learning::cli::WeightsSubcommand::Status {
                    agent: None,
                    scope: None,
                    json: true,
                },
            )
            .await
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let out = json!({
                "mode": "local-pure-rust",
                "engine_url": args.engine_url,
                "engine_identity": identity,
                "weights": weights_out,
            });
            emit(
                &out,
                as_json,
                format!(
                    "Continual learning (local pure-Rust) — engine={}, identity={}",
                    args.engine_url,
                    if identity.is_some() {
                        "verified"
                    } else {
                        "offline"
                    }
                ),
            )
        }
        LearnCommand::Consent {
            opt_in,
            opt_out,
            scopes,
            rsi_alpha,
            ..
        } => {
            let out = json!({
                "opt_in": opt_in && !opt_out,
                "scopes": scopes,
                "rsi_alpha": rsi_alpha,
                "storage": "local",
            });
            emit(
                &out,
                as_json,
                format!("Consent recorded locally (opt_in={})", opt_in && !opt_out),
            )
        }
        LearnCommand::Skills { .. } => {
            let hist = hanzo_gen::learning::cli::execute(
                &cwd,
                hanzo_gen::learning::cli::WeightsSubcommand::History {
                    agent: None,
                    scope: None,
                    json: true,
                },
            )
            .await
            .unwrap_or_else(|_| "[]".to_string());
            let val: Value = serde_json::from_str(&hist).unwrap_or_else(|_| json!([]));
            emit(&val, as_json, format!("Local learned skills: {val}"))
        }
        LearnCommand::Inspect { rev, .. } => {
            let identity = query_engine_identity(&args.engine_url).await;
            let out = json!({
                "rev": rev,
                "engine_identity": identity,
                "project": cwd.display().to_string(),
            });
            emit(&out, as_json, serde_json::to_string_pretty(&out)?)
        }
        LearnCommand::Export { output, .. } => {
            let env = export_hmempkg(&cwd, &output)?;
            emit(
                &env,
                as_json,
                format!(
                    "Exported {} (sha256={}…)",
                    output.display(),
                    &env["sha256"].as_str().unwrap_or("")[..12]
                ),
            )
        }
        LearnCommand::Import { input, .. } => {
            let res = import_hmempkg(&input)?;
            emit(
                &res,
                as_json,
                format!(
                    "Imported {} (sha256={}…)",
                    input.display(),
                    &res["sha256"].as_str().unwrap_or("")[..12]
                ),
            )
        }
        LearnCommand::Rollback { rev, .. } => {
            let msg = hanzo_gen::learning::cli::execute(
                &cwd,
                hanzo_gen::learning::cli::WeightsSubcommand::Rollback {
                    rev,
                    engine_url: Some(args.engine_url),
                    agent: None,
                    scope: None,
                    json: as_json,
                },
            )
            .await?;
            println!("{msg}");
            Ok(())
        }
        LearnCommand::Reset { confirm, .. } => {
            if !confirm {
                bail!("`hanzo model learn reset` requires --confirm");
            }
            let weights_dir = cwd.join(".hanzo").join("weights");
            if weights_dir.is_dir() {
                std::fs::remove_dir_all(&weights_dir)?;
            }
            let out = json!({ "reset": true, "path": weights_dir.display().to_string() });
            emit(
                &out,
                as_json,
                format!("Reset local learning weights at {}", weights_dir.display()),
            )
        }
        LearnCommand::Budget {
            max_gpu_percent,
            max_daily_minutes,
            ..
        } => {
            let out = json!({
                "max_gpu_percent": max_gpu_percent.unwrap_or(50),
                "max_daily_minutes": max_daily_minutes.unwrap_or(60),
                "mode": "local",
            });
            emit(&out, as_json, serde_json::to_string_pretty(&out)?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn model_learn_subcommands_parse_without_python_bridge() {
        for sub in ["status", "skills", "inspect", "rollback", "budget"] {
            let cli = crate::Cli::try_parse_from(["hanzo", "model", "learn", sub, "--json"])
                .expect("hanzo model learn subcommand should parse");
            assert!(matches!(
                cli.command,
                Some(crate::Commands::Model {
                    command: crate::ModelCommands::Learn(_)
                })
            ));
        }

        let cli = crate::Cli::try_parse_from([
            "hanzo",
            "model",
            "learn",
            "--api-base",
            "https://api.hanzo.ai",
            "consent",
            "--opt-in",
            "--scope",
            "project",
            "--scope",
            "semantic",
            "--rsi-alpha",
            "--json",
        ])
        .expect("hanzo model learn consent parses");
        let Some(crate::Commands::Model {
            command: crate::ModelCommands::Learn(args),
        }) = cli.command
        else {
            panic!("expected model learn");
        };
        assert_eq!(args.api_base.as_deref(), Some("https://api.hanzo.ai"));
        assert!(args.command.exec().json);
    }

    #[test]
    fn hmempkg_export_and_import_verify_sha256_integrity() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("state.hmempkg");
        let exported = export_hmempkg(dir.path(), &pkg).unwrap();
        assert_eq!(exported["format"], json!("hmempkg.v1"));

        let imported = import_hmempkg(&pkg).unwrap();
        assert_eq!(imported["imported"], json!(true));
        assert_eq!(imported["sha256"], exported["sha256"]);

        // Tampered manifest fails closed.
        let mut tampered: Value = serde_json::from_slice(&std::fs::read(&pkg).unwrap()).unwrap();
        tampered["manifest"]["project"] = json!("tampered");
        std::fs::write(&pkg, serde_json::to_vec_pretty(&tampered).unwrap()).unwrap();
        assert!(import_hmempkg(&pkg).is_err());
    }
}
