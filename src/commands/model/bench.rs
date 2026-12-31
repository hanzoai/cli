//! `hanzo model bench` — Pure-Rust wrapper around `hanzo-engine bench` with automatic
//! unified-memory `--pa-context-len` safety guard and SHA-256-sealed Science receipt
//! recording.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use clap::Args;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::commands::launch;
use crate::commands::product::Seam;
use crate::commands::science::{dispatch_gpu_queue, GpuQueueDispatchOptions};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::{self, ExecFlags, ExecTarget, PlacementMode};

pub const BENCH_RECEIPT_SCHEMA: &str = "hanzo.model-bench-receipt/v1";

const ENGINE_ENV: &str = "HANZO_ENGINE_BIN";
const ENGINE_BINS: &[&str] = &["hanzo-engine"];

#[derive(Args, Debug, Clone)]
pub struct ModelBenchArgs {
    /// Model ID, alias, or local checkpoint path
    #[arg(value_name = "MODEL")]
    pub target: Option<String>,

    /// Model format (`plain`, `gguf`, `ggml`)
    #[arg(long)]
    pub format: Option<String>,

    /// Quantized GGUF/GGML filename(s) (semicolon-separated)
    #[arg(short = 'f', long = "quantized-file")]
    pub quantized_file: Option<String>,

    /// Local tokenizer.json path
    #[arg(short = 't', long = "tokenizer")]
    pub tokenizer: Option<PathBuf>,

    /// Prefill prompt length(s) (default: 512)
    #[arg(long = "prompt-len", default_value_t = 512)]
    pub prompt_len: u32,

    /// Decode generation length(s) (default: 128)
    #[arg(long = "gen-len", default_value_t = 128)]
    pub gen_len: u32,

    /// Benchmark repetitions (default: 5)
    #[arg(long, default_value_t = 5)]
    pub repetitions: u32,

    /// Concurrent requests per repetition (default: 1)
    #[arg(long, default_value_t = 1)]
    pub concurrency: u32,

    /// PagedAttention context length (auto-guarded on unified-memory hosts)
    #[arg(long = "pa-context-len")]
    pub pa_context_len: Option<u64>,

    /// Override detected unified memory capacity in GiB (for safety-guard calculation)
    #[arg(long = "unified-memory-gb")]
    pub unified_memory_gb: Option<u64>,

    /// Disable automatic unified-memory `--pa-context-len` safety clamping
    #[arg(long = "no-pa-guard")]
    pub no_pa_guard: bool,

    /// Write raw `hanzo-engine bench` JSON output here
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,

    /// Write SHA-256-sealed Science benchmark receipt here (defaults to `~/.hanzo/science/receipts/`)
    #[arg(long = "receipt-out", value_name = "FILE")]
    pub receipt_out: Option<PathBuf>,

    /// Record a private receipt hash in the Science Ledger for this default-project
    /// study using your signed-in IAM identity. Local only. Measurements stay local.
    #[arg(long)]
    pub study: Option<String>,

    /// Queue benchmark remotely on the Science idle-only GPU pool
    #[arg(long)]
    pub remote: bool,

    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,

    /// Extra arguments passed through to `hanzo-engine bench`
    #[arg(last = true, allow_hyphen_values = true)]
    pub passthrough: Vec<String>,
}

/// Host unified-memory detection result used for PagedAttention safety guarding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedMemoryInfo {
    pub is_unified: bool,
    pub total_gib: Option<u64>,
    pub source: String,
}

/// Outcome of applying the unified-memory `--pa-context-len` guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaGuardOutcome {
    pub effective_pa_context_len: Option<u64>,
    pub safe_cap: Option<u64>,
    pub guarded: bool,
    pub note: Option<String>,
}

/// SHA-256-sealed Science benchmark receipt (`hanzo.model-bench-receipt/v1`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelBenchReceipt {
    pub schema: String,
    pub model: String,
    pub engine_bin: String,
    pub engine_argv: Vec<String>,
    pub unified_memory: UnifiedMemoryInfo,
    pub pa_guard: PaGuardOutcome,
    pub prompt_len: u32,
    pub gen_len: u32,
    pub repetitions: u32,
    pub concurrency: u32,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub study_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_bench_json: Option<Value>,
    pub receipt_sha256: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Compute a safe PagedAttention context-length ceiling for a unified-memory host.
pub fn safe_pa_context_cap(total_gib: u64) -> u64 {
    match total_gib {
        0..=32 => 4_096,
        33..=64 => 8_192,
        65..=128 => 16_384,
        129..=256 => 32_768,
        _ => 65_536,
    }
}

/// Detect whether this host uses unified memory (Apple Silicon, DGX Spark / GB10, Strix Halo).
pub fn detect_unified_memory(override_gib: Option<u64>) -> UnifiedMemoryInfo {
    if let Some(gib) = override_gib {
        return UnifiedMemoryInfo {
            is_unified: true,
            total_gib: Some(gib),
            source: "cli-override".to_string(),
        };
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let total_gib = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|bytes| bytes / (1024 * 1024 * 1024));
        return UnifiedMemoryInfo {
            is_unified: true,
            total_gib,
            source: "apple-silicon-sysctl".to_string(),
        };
    }

    #[cfg(target_os = "linux")]
    {
        let mem_gib = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
            s.lines().find_map(|line| {
                let rest = line.strip_prefix("MemTotal:")?;
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                Some(kb / (1024 * 1024))
            })
        });
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_unified = cfg!(target_arch = "aarch64")
            || cpuinfo.contains("strix halo")
            || cpuinfo.contains("gb10")
            || cpuinfo.contains("grace");
        return UnifiedMemoryInfo {
            is_unified,
            total_gib: mem_gib,
            source: if is_unified {
                "linux-unified-meminfo".to_string()
            } else {
                "linux-discrete".to_string()
            },
        };
    }

    #[allow(unreachable_code)]
    UnifiedMemoryInfo {
        is_unified: false,
        total_gib: None,
        source: "unknown".to_string(),
    }
}

/// Apply automatic unified-memory `--pa-context-len` safety guarding.
pub fn guard_pa_context_len(
    requested: Option<u64>,
    mem: &UnifiedMemoryInfo,
    no_pa_guard: bool,
    passthrough: &[String],
) -> PaGuardOutcome {
    let passthrough_sets_pa = passthrough
        .iter()
        .any(|a| a == "--pa-context-len" || a.starts_with("--pa-context-len="));
    if no_pa_guard || !mem.is_unified {
        return PaGuardOutcome {
            effective_pa_context_len: requested,
            safe_cap: None,
            guarded: false,
            note: None,
        };
    }
    let gib = mem.total_gib.unwrap_or(64);
    let cap = safe_pa_context_cap(gib);
    if passthrough_sets_pa && requested.is_none() {
        return PaGuardOutcome {
            effective_pa_context_len: None,
            safe_cap: Some(cap),
            guarded: false,
            note: Some(format!(
                "passthrough sets --pa-context-len directly (unified memory {gib} GiB safe cap={cap})"
            )),
        };
    }
    match requested {
        None => PaGuardOutcome {
            effective_pa_context_len: Some(cap),
            safe_cap: Some(cap),
            guarded: true,
            note: Some(format!(
                "unified-memory guard ({gib} GiB via {}): auto-set --pa-context-len {cap}",
                mem.source
            )),
        },
        Some(req) if req > cap => PaGuardOutcome {
            effective_pa_context_len: Some(cap),
            safe_cap: Some(cap),
            guarded: true,
            note: Some(format!(
                "unified-memory guard ({gib} GiB): clamped --pa-context-len {req} -> {cap} (pass --no-pa-guard to override)"
            )),
        },
        Some(req) => PaGuardOutcome {
            effective_pa_context_len: Some(req),
            safe_cap: Some(cap),
            guarded: false,
            note: None,
        },
    }
}

/// Build the pure-Rust `hanzo-engine bench` argv.
pub fn build_bench_argv(
    args: &ModelBenchArgs,
    model: &str,
    pa_guard: &PaGuardOutcome,
    json_out: &Path,
) -> Vec<String> {
    let mut argv = vec![
        "bench".to_string(),
        "-m".to_string(),
        model.to_string(),
        "--prompt-len".to_string(),
        args.prompt_len.to_string(),
        "--gen-len".to_string(),
        args.gen_len.to_string(),
        "--repetitions".to_string(),
        args.repetitions.to_string(),
        "--concurrency".to_string(),
        args.concurrency.to_string(),
        "--json".to_string(),
        json_out.display().to_string(),
    ];
    if let Some(ref fmt) = args.format {
        argv.push("--format".to_string());
        argv.push(fmt.trim().to_string());
    }
    if let Some(ref f) = args.quantized_file {
        argv.push("-f".to_string());
        argv.push(f.trim().to_string());
    }
    if let Some(ref tok) = args.tokenizer {
        argv.push("-t".to_string());
        argv.push(tok.display().to_string());
    }
    if let Some(pa_ctx) = pa_guard.effective_pa_context_len {
        argv.push("--pa-context-len".to_string());
        argv.push(pa_ctx.to_string());
    }
    argv.extend(args.passthrough.iter().cloned());
    argv
}

pub fn seal_bench_receipt(mut receipt: ModelBenchReceipt) -> Result<ModelBenchReceipt> {
    receipt.receipt_sha256 = String::new();
    let canon = serde_json::to_vec(&receipt)?;
    receipt.receipt_sha256 = format!("sha256:{}", sha256_hex(&canon));
    Ok(receipt)
}

fn default_receipt_path() -> PathBuf {
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    crate::paths::hanzo_home()
        .join("science")
        .join("receipts")
        .join(format!("bench-{ts}.json"))
}

// Benchmark and calibration share the same placement flags. A GPU count
// defaults to Cloud only when the caller did not choose a destination.
pub(super) fn benchmark_exec(exec: &ExecFlags, remote: bool) -> Result<ExecFlags> {
    let mut flags = exec.clone();
    if remote {
        flags.validate_managed_worker()?;
    }
    if flags.on.is_none() && (remote || flags.gpu.is_some()) {
        flags.on = Some(ExecTarget::Cloud);
    }
    Ok(flags)
}

pub(super) fn uses_worker(
    exec: &ExecFlags,
    remote: bool,
    plan: &runtime::target::PlacementPlan,
) -> Result<bool> {
    if matches!(plan.mode, PlacementMode::Local) {
        anyhow::ensure!(
            !remote,
            "--remote conflicts with the resolved local placement"
        );
        return Ok(false);
    }
    exec.validate_managed_worker()?;
    anyhow::ensure!(
        plan.budget_usd.is_none(),
        "Science cannot enforce a monetary budget for this workload"
    );
    Ok(true)
}

fn build_remote_bench_command(args: &ModelBenchArgs, model: &str) -> Result<String> {
    anyhow::ensure!(
        args.study.is_none(),
        "remote benchmarks cannot return a receipt to the submitting IAM session for --study"
    );
    anyhow::ensure!(
        args.tokenizer.is_none()
            && args.out.is_none()
            && args.receipt_out.is_none()
            && args.unified_memory_gb.is_none()
            && !args.no_pa_guard
            && args.passthrough.is_empty(),
        "managed benchmarks cannot use local paths, memory overrides or engine passthrough"
    );
    // Pin the child to the leased host, even when its own project prefers Cloud.
    let mut argv = vec![
        "hanzo".into(),
        "model".into(),
        "bench".into(),
        "--on".into(),
        "local".into(),
        format!("--model={model}"),
        format!("--prompt-len={}", args.prompt_len),
        format!("--gen-len={}", args.gen_len),
        format!("--repetitions={}", args.repetitions),
        format!("--concurrency={}", args.concurrency),
    ];
    if let Some(ref fmt) = args.format {
        argv.push(format!("--format={}", fmt.trim()));
    }
    if let Some(ref file) = args.quantized_file {
        argv.push(format!("--quantized-file={}", file.trim()));
    }
    if let Some(pa) = args.pa_context_len {
        argv.push(format!("--pa-context-len={pa}"));
    }
    crate::commands::gpu::format_shell_command(&argv)
}

const LEDGER: &str = "/v1/research/evidence";

fn check_registration(study: &str, project: Option<&str>) -> Result<()> {
    anyhow::ensure!(
        study
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && study
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-:".contains(&c)),
        "--study requires a study ID, not a path"
    );
    anyhow::ensure!(
        matches!(project, None | Some("default")),
        "benchmark hash registration only supports the active IAM organization's default project"
    );
    Ok(())
}

// The receipt seal identifies the local document. The evidence hash identifies
// only this link. Neither represents a Cloud run, a score or a publication.
fn receipt_link(study: &str, seal: &str) -> Result<Value> {
    anyhow::ensure!(
        seal.strip_prefix("sha256:").is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        }),
        "invalid benchmark receipt seal"
    );
    let content = json!({
        "project":"default", "study_id":study,
        "receipt_schema":BENCH_RECEIPT_SCHEMA, "receipt_sha256":seal,
    });
    let hash = sha256_hex(crate::commands::science::canonicalize_json(&content).as_bytes());
    Ok(json!({
        "uri":format!("urn:hanzo:bench:{hash}"), "hash":hash, "kind":"document",
        "source":{"system":"hanzo.model.bench"}, "visibility":"private", "content":content
    }))
}

fn check_study(response: &Value, study: &str) -> Result<()> {
    anyhow::ensure!(
        response["total"] == 1
            && response["data"].as_array().is_some_and(|rows| {
                matches!(rows.as_slice(), [row]
                    if row["id"] == study && row["project"] == "default"
                        && row["canonical"] == true
                        && matches!(row["revision"].as_str(), Some("original" | "corrected")))
            }),
        "Science did not confirm one canonical study in the default project"
    );
    Ok(())
}

fn checked_link_id<'a>(request: &Value, posted: &'a Value) -> Result<&'a str> {
    anyhow::ensure!(
        ["uri", "hash", "kind", "source", "visibility", "content"]
            .iter()
            .all(|&key| posted[key] == request[key])
            && posted["version"].as_u64().is_some_and(|v| v > 0)
            && posted["by"].as_str().is_some_and(|s| !s.trim().is_empty())
            && (posted["links"].is_null() || posted["links"].as_array().is_some_and(Vec::is_empty)),
        "Science did not acknowledge the exact private benchmark hash link"
    );
    posted["id"]
        .as_str()
        .filter(|id| {
            id.strip_prefix("ev_").is_some_and(|s| {
                s.len() == 32
                    && s.bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        })
        .context("Science did not return an evidence ID")
}

async fn record_hash(
    cfg: &mut Config,
    study: &str,
    seal: &str,
    project_org: Option<&str>,
) -> Result<String> {
    let request = receipt_link(study, seal)?;
    let seam = Seam::open(cfg, DEFAULT_BRAND)
        .await
        .map_err(|_| anyhow!("Science Ledger authentication unavailable"))?;
    // An unopened X-Org-Id can fall back to the identity's home org. Evidence
    // does not echo the org, so refuse a selection outside that identity.
    let identity = crate::iam::store::within(cfg, DEFAULT_BRAND)
        .map_err(|_| anyhow!("sign in to the selected organization to record evidence"))?
        .or_else(|| crate::iam::store::active(cfg, DEFAULT_BRAND))
        .context("recording benchmark evidence requires a signed-in IAM identity")?;
    anyhow::ensure!(
        seam.org.as_deref().is_none_or(|org| org == identity.owner)
            && project_org.is_none_or(|org| org == identity.owner),
        "the project and selected IAM organization must match the signed-in identity"
    );
    // All three operations use the same IAM organization. The write project
    // comes from the server and this client sends no X-Project-Id override.
    let studies = seam
        .send_json(
            Method::GET,
            "/v1/research/studies",
            &[format!("id={study}"), "project=default".into()],
            None,
            "verify benchmark study",
        )
        .await
        .map_err(|_| anyhow!("cannot confirm the study in the active IAM scope"))?;
    check_study(&studies, study)?;
    let posted = seam
        .send_json(
            Method::POST,
            LEDGER,
            &[],
            Some(request.clone()),
            "record benchmark receipt hash",
        )
        .await
        .map_err(|_| {
            anyhow!("Science Ledger delivery unconfirmed. Check the ledger before retrying")
        })?;
    let id = checked_link_id(&request, &posted)?;
    let readback = seam
        .send_json(
            Method::GET,
            &format!("{LEDGER}/{id}"),
            &[],
            None,
            "verify benchmark receipt hash",
        )
        .await
        .map_err(|_| anyhow!("Science Ledger readback unavailable. Reconcile evidence {id}"))?;
    anyhow::ensure!(
        readback == posted,
        "Science Ledger readback differs for {id}"
    );
    Ok(id.to_owned())
}

pub async fn run(cfg: &mut Config, args: ModelBenchArgs) -> Result<()> {
    let project = runtime::discover_cwd_project()?;
    let workspace = project.as_ref().map(|p| &p.config.project);
    if let Some(study) = &args.study {
        check_registration(
            study,
            args.exec
                .project
                .as_deref()
                .or_else(|| workspace.and_then(|p| p.name.as_deref())),
        )?;
        anyhow::ensure!(
            std::env::var_os("HANZO_ADMISSION_LEASE_ID").is_none()
                && std::env::var_os("HANZO_API_KEY_FILE").is_none()
                && std::env::var_os("HANZO_API_KEY").is_none(),
            "record benchmark evidence locally using the submitting IAM session, outside a worker or machine-key context"
        );
    }
    let model = args
        .target
        .clone()
        .or_else(|| args.exec.model.clone())
        .or_else(|| project.as_ref().and_then(|p| p.config.model.name.clone()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!("model ID or checkpoint path is required (e.g. `hanzo model bench zen7`)")
        })?;

    let eff_exec = benchmark_exec(&args.exec, args.remote)?;
    if eff_exec.has_placement_override() {
        let req = eff_exec.to_request_with_project(
            "model.bench",
            Some(model.clone()),
            false,
            project.as_ref(),
            None,
        )?;
        let (plan, seam) = runtime::resolve_placement_live(cfg, &req).await?;
        if uses_worker(&eff_exec, args.remote, &plan)? {
            let cmd = build_remote_bench_command(&args, &model)?;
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
            let seam = seam.context("remote benchmark requires authenticated placement")?;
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

    let mem = detect_unified_memory(args.unified_memory_gb);
    let pa_guard = guard_pa_context_len(
        args.pa_context_len,
        &mem,
        args.no_pa_guard,
        &args.passthrough,
    );
    if let Some(ref note) = pa_guard.note {
        if !args.exec.json {
            eprintln!("[model bench] {note}");
        }
    }

    let receipt_path = args
        .receipt_out
        .clone()
        .unwrap_or_else(default_receipt_path);
    let raw_out_path = args
        .out
        .clone()
        .unwrap_or_else(|| receipt_path.with_extension("raw.json"));
    let argv = build_bench_argv(&args, &model, &pa_guard, &raw_out_path);

    if args.exec.dry_run {
        let doc = json!({
            "placement": "local",
            "binary": "hanzo-engine",
            "argv": argv,
            "unified_memory": mem,
            "pa_guard": pa_guard,
            "receipt_out": receipt_path.display().to_string(),
        });
        if args.exec.json {
            println!("{}", serde_json::to_string_pretty(&doc)?);
        } else {
            println!("dry-run local bench -> hanzo-engine {}", argv.join(" "));
        }
        return Ok(());
    }

    if let Some(parent) = raw_out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let bin = launch::resolve_sibling(ENGINE_ENV, ENGINE_BINS).ok_or_else(|| {
        anyhow!(
            "required native binary `hanzo-engine` not found; install `hanzo-engine` or set `HANZO_ENGINE_BIN`"
        )
    })?;

    let started_at = Utc::now().to_rfc3339();
    let t0 = Instant::now();
    launch::exec(&bin, &argv).with_context(|| "executing `hanzo-engine bench`")?;
    let duration_ms = t0.elapsed().as_millis() as u64;
    let finished_at = Utc::now().to_rfc3339();

    let raw_bench_json = std::fs::read_to_string(&raw_out_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());

    let receipt = seal_bench_receipt(ModelBenchReceipt {
        schema: BENCH_RECEIPT_SCHEMA.to_string(),
        model,
        engine_bin: bin.display().to_string(),
        engine_argv: argv,
        unified_memory: mem,
        pa_guard,
        prompt_len: args.prompt_len,
        gen_len: args.gen_len,
        repetitions: args.repetitions,
        concurrency: args.concurrency,
        started_at,
        finished_at,
        duration_ms,
        study_id: args.study.clone(),
        raw_bench_json,
        receipt_sha256: String::new(),
    })?;

    if let Some(parent) = receipt_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt)?)
        .with_context(|| format!("writing bench receipt {}", receipt_path.display()))?;

    if let Some(study) = receipt.study_id.as_deref() {
        let id = record_hash(
            cfg,
            study,
            &receipt.receipt_sha256,
            workspace.and_then(|p| p.org.as_deref()),
        )
        .await
        .with_context(|| {
            format!(
                "Receipt {} saved locally. Ledger registration unconfirmed",
                receipt.receipt_sha256
            )
        })?;
        if args.exec.json {
            println!(
                "{}",
                json!({
                    "receipt": {"schema": receipt.schema, "receipt_sha256": receipt.receipt_sha256},
                    "cloud_receipt": id, "cloud_receipt_kind": "private_hash_link"
                })
            );
        } else {
            println!(
                "Benchmark receipt saved locally ({}). Private Science Ledger hash link {id}",
                receipt.receipt_sha256
            );
        }
        return Ok(());
    }
    if args.exec.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "receipt": receipt,
                "receipt_path": receipt_path.display().to_string(),
                "cloud_receipt": null,
            }))?
        );
    } else {
        println!(
            "Benchmark receipt saved locally: {} ({})",
            receipt_path.display(),
            receipt.receipt_sha256
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn benchmark_evidence_only_links_the_local_receipt_hash() -> Result<()> {
    // Exercise the serializer with a digest of real source bytes, no measured result.
    let seal = format!("sha256:{}", sha256_hex(include_bytes!("bench.rs")));
    let request = receipt_link("bench", &seal)?;
    let canonical = format!(
        r#"{{"project":"default","receipt_schema":"{BENCH_RECEIPT_SCHEMA}","receipt_sha256":"{seal}","study_id":"bench"}}"#
    );
    let hash = sha256_hex(canonical.as_bytes());
    assert_eq!(
        request,
        json!({
            "kind":"document", "source":{"system":"hanzo.model.bench"},
            "visibility":"private", "uri":format!("urn:hanzo:bench:{hash}"), "hash":hash,
            "content":serde_json::from_str::<Value>(&canonical)?
        })
    );
    assert_ne!(request["uri"], receipt_link("another", &seal)?["uri"]);
    assert!(receipt_link("bench", &seal[7..]).is_err());
    assert!(receipt_link("bench", &seal[..seal.len() - 1]).is_err());
    assert!(receipt_link("bench", "sha256:invalid").is_err());
    // Neither the original POST body, a URL nor an empty envelope is an acknowledgement.
    assert!(checked_link_id(&request, &request).is_err());
    assert!(checked_link_id(&request, &json!({"id": LEDGER})).is_err());
    assert!(checked_link_id(&request, &json!({})).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn benchmark_registration_refuses_unscoped_studies() -> Result<()> {
    check_registration("bench", None)?;
    check_registration("bench:1", Some("default"))?;
    for study in ["", " ../local", "name/path", "a&project=other", "a?query"] {
        assert!(check_registration(study, None).is_err());
    }
    assert!(check_registration("bench", Some("other")).is_err());
    let mut studies = json!({"total":1,"data":[{
        "id":"bench","project":"default","canonical":true,"revision":"original"
    }]});
    check_study(&studies, "bench")?;
    assert!(check_study(&studies, "different").is_err());
    studies["data"][0]["revision"] = json!("corrected");
    check_study(&studies, "bench")?;
    for (key, bad) in [
        ("project", json!("other")),
        ("canonical", json!(false)),
        ("revision", json!("retracted")),
    ] {
        let mut invalid = studies.clone();
        invalid["data"][0][key] = bad;
        assert!(check_study(&invalid, "bench").is_err());
    }
    studies["total"] = json!(2);
    assert!(check_study(&studies, "bench").is_err());
    assert!(check_study(&json!({"total":0,"data":[]}), "bench").is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn managed_bench_stays_on_the_leased_host() -> Result<()> {
    use clap::Parser;
    let parse = |cmd: &str| -> Result<_> {
        let cli = crate::Cli::try_parse_from(cmd.split_whitespace())?;
        let Some(crate::Commands::Model {
            command: super::ModelCommands::Bench(args),
        }) = cli.command
        else {
            anyhow::bail!("expected a model benchmark");
        };
        Ok(args)
    };
    let args = parse("hanzo model bench zen7 --remote --gpu 1 --quantized-file model.gguf")?;
    let recording = parse("hanzo model bench zen7 --remote --study benchmark")?;
    assert!(build_remote_bench_command(&recording, "zen7").is_err());
    let exec = benchmark_exec(&args.exec, args.remote)?;
    assert_eq!(exec.on, Some(ExecTarget::Cloud));
    let cpu = runtime::target::LocalCapabilities {
        available: true,
        backend: "CPU".into(),
        gpu_count: 0,
        vram_gib: 0,
    };
    let mut req = exec.to_request_with_project("model.bench", None, false, None, None)?;
    req.budget_usd = Some(1.0);
    let capped = runtime::resolve_placement(&req, &[], &cpu, true)?;
    assert!(uses_worker(&exec, args.remote, &capped).is_err());
    let command = build_remote_bench_command(&args, "zen7")?;
    let mut child = parse(&command)?;
    assert_eq!(child.exec.model.as_deref(), Some("zen7"));
    assert_eq!(child.quantized_file, args.quantized_file);
    assert!(!child.remote);
    let req = child
        .exec
        .to_request_with_project("model.bench", None, false, None, None)?;
    let plan = runtime::resolve_placement(&req, &[], &cpu, false)?;
    assert!(!uses_worker(&child.exec, false, &plan)?);
    assert!(uses_worker(&child.exec, true, &plan).is_err());
    child.exec.gpu = Some(1);
    let local = benchmark_exec(&child.exec, child.remote)?;
    assert_eq!(local.on, Some(ExecTarget::Local));
    assert!(benchmark_exec(&local, true).is_err());
    Ok(())
}
