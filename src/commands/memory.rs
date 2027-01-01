//! `hanzo memory` — pure-Rust package-manager `.hmem` compiler, verifier,
//! local mount registry, and marketplace CLI.
//!
//! One verb per operation (zero aliases; zero Python bridges; `--json` only):
//! `build`, `mount`, `unmount`, `list`, `publish`, `inspect`, `verify`, `buy`, `earnings`, `ple`.

use anyhow::{bail, Context, Result};
use audit::compared::{Comparison, MIN_COVERAGE};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use chrono::Utc;
use clap::{Args, ValueEnum};
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sha3::Keccak256;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::cli_subcommands::MemoryCommands;
use crate::commands::decontam::{
    run_decontam, unmeasured, Check, DEFAULT_EXCLUSION_MANIFEST, DEFAULT_NGRAM_SIZE, NOT_MEASURED,
};
use crate::commands::manifest::{load_workspace_manifest, workspace_manifest_path};
use crate::commands::product::{enc, HttpStatusError, Seam};
use crate::commands::provenance::{
    detect_spdx_license, validate_license, UNKNOWN_LICENSE, UNVERIFIED_LICENSE,
};
use crate::commands::science::{
    dispatch_gpu_queue, is_science_unavailable_error, GpuQueueDispatchOptions,
};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::{self, ExecFlags, ExecTarget, PlacementMode};

mod build;
mod market;
mod mount;
mod registry;
#[cfg(test)]
mod tests;

pub(crate) use build::*;
pub(crate) use market::*;
pub(crate) use mount::*;
pub(crate) use registry::*;

pub const HMEM_MAGIC: &[u8; 4] = b"HMEM";
pub const HMEM_VERSION: u32 = 1;
pub const MAX_HMEM_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;
pub const DEFAULT_ENGINE_URL: &str = "http://127.0.0.1:36900";
pub const MEMORY_BANKS_PATH: &str = "/v1/memory/banks";
pub const RESEARCH_ARTIFACTS_PATH: &str = "/v1/science/artifacts";
pub const HANZO_CHAIN_RPC_PATH: &str = "/v1/chain/hanzo/rpc";
pub const DEFAULT_RUNS_NAMESPACE: &str = "runs";

/// Canonical `Market.sol` ABI selectors (`hanzoai/contracts` `src/Market.sol`).
#[allow(dead_code)]
pub mod market_abi {
    use super::*;
    pub const SEL_REGISTER_ASSET: &str = "0x7f342310";
    pub const SEL_BUY_ASSET: &str = "0x110d35b8";
    pub const SEL_PURCHASE_LICENSE: &str = "0xc8a028a8";
    pub const SEL_DEPOSIT_CREDIT: &str = "0x61f5151d";
    pub const SEL_WITHDRAW_UNUSED_CREDIT: &str = "0x0804da9c";
    pub const SEL_WITHDRAW: &str = "0x3ccfd60b";
    pub const SEL_HAS_ACCESS: &str = "0xced14198";
    pub const SEL_CREDIT_BALANCE: &str = "0x18b127fd";
    pub const SEL_CLAIMABLE: &str = "0x402914f5";
    pub const SEL_GET_ASSET: &str = "0xeac8f5b8";

    pub fn keccak256_hex(data: &[u8]) -> String {
        let mut out = String::with_capacity(64);
        for b in Keccak256::digest(data) {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    pub fn selector(sig: &str) -> String {
        format!("0x{}", &keccak256_hex(sig.as_bytes())[..8])
    }

    pub fn hmem_asset_kind() -> String {
        format!("0x{}", keccak256_hex(b"hmem"))
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum MemoryQuant {
    Int4,
    Int8,
    Fp16,
    F32,
}

impl MemoryQuant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Int4 => "int4",
            Self::Int8 => "int8",
            Self::Fp16 => "fp16",
            Self::F32 => "f32",
        }
    }
    pub const fn compiler_arg(self) -> &'static str {
        match self {
            Self::Int4 => "Int4",
            Self::Int8 => "Int8",
            Self::Fp16 => "Fp16",
            Self::F32 => "F32",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum PurchaseMode {
    Metered,
    License,
}

impl PurchaseMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Metered => "metered",
            Self::License => "license",
        }
    }
    pub const fn market_selector(self) -> &'static str {
        match self {
            Self::Metered => market_abi::SEL_DEPOSIT_CREDIT,
            Self::License => market_abi::SEL_PURCHASE_LICENSE,
        }
    }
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

#[derive(Args, Debug, Clone)]
pub struct BuildArgs {
    /// Share of rows that must be compared to certify the bank
    #[arg(long, default_value_t = MIN_COVERAGE)]
    pub min_coverage: f64,
    /// Text field of a JSON Lines row [default: text]
    #[arg(long = "text", value_name = "FIELD")]
    pub field: Option<String>,
    /// Package name for the compiled `.hmem` bank (e.g. `chem-kb`)
    #[arg(id = "memory_name", value_name = "NAME")]
    pub name: Option<String>,
    /// Corpus input path or `s3://` URI (omitted ingests `.hanzo/data/manifest.json`)
    #[arg(long)]
    pub from: Option<String>,
    /// Domain slug (e.g. `science.chemistry`; defaults to `general` in package mode)
    #[arg(long)]
    pub domain: Option<String>,
    /// Optional base model checkpoint SHA-256 hex digest
    #[arg(long = "base-model")]
    pub base_model: Option<String>,
    /// Output `.hmem` artifact path (defaults to `.hanzo/memory/packages/<name>.hmem`)
    #[arg(long)]
    pub out: Option<String>,
    /// Sparse row quantization (`int4`, `int8`, `fp16`, `f32`)
    #[arg(long, value_enum, default_value_t = MemoryQuant::Int4)]
    pub quant: MemoryQuant,
    /// Optional explicit SPDX license identifier (auto-detected when omitted)
    #[arg(long)]
    pub license: Option<String>,
    /// Optional exclusion manifest path (defaults to `gpqa-exclusion-manifest-v1`)
    #[arg(long)]
    pub manifest: Option<String>,
    /// Science study ID to link the compilation run
    #[arg(long)]
    pub study: Option<String>,
    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,
}

#[derive(Args, Debug, Clone)]
pub struct InspectArgs {
    /// Path to a local `.hmem` memory bank file
    #[arg(value_name = "FILE.hmem")]
    pub file: PathBuf,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct VerifyArgs {
    /// Path to a local `.hmem` memory bank file
    #[arg(value_name = "FILE.hmem")]
    pub file: PathBuf,
    /// Optional expected SHA-256 hex digest
    #[arg(long = "expected-sha256")]
    pub expected_sha256: Option<String>,
    /// Optional expected base model checkpoint SHA-256 hex digest
    #[arg(long = "base-model")]
    pub base_model: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct PublishArgs {
    /// Built memory package name or path to a local `.hmem` file
    #[arg(value_name = "NAME_OR_FILE")]
    pub file: PathBuf,
    /// Marketplace display name for the memory bank (defaults to package name)
    #[arg(long)]
    pub name: Option<String>,
    /// Domain slug (e.g. `science.chemistry`; defaults to package metadata)
    #[arg(long)]
    pub domain: Option<String>,
    /// Human-readable description of the memory bank
    #[arg(long)]
    pub description: Option<String>,
    /// Optional base model checkpoint SHA-256 hex digest
    #[arg(long = "base-model")]
    pub base_model: Option<String>,
    /// SPDX license identifier (defaults to package metadata)
    #[arg(long)]
    pub license: Option<String>,
    /// Metered price per inference call in micro-USD
    #[arg(long = "price-per-call")]
    pub price_per_call: Option<u64>,
    /// One-time license price in micro-USD
    #[arg(long = "license-price")]
    pub license_price: Option<u64>,
    /// Metered price per inference call in wei (base-10 uint256)
    #[arg(long = "price-per-call-wei")]
    pub price_per_call_wei: Option<String>,
    /// One-time license price in wei (base-10 uint256)
    #[arg(long = "license-price-wei")]
    pub license_price_wei: Option<String>,
    /// On-chain Hanzo L1 registration transaction hash (`0x...`)
    #[arg(long = "chain-tx")]
    pub chain_tx: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ListArgs {
    /// Filter by domain slug
    #[arg(long)]
    pub domain: Option<String>,
    /// Filter by base model checkpoint SHA-256
    #[arg(long = "base-model")]
    pub base_model: Option<String>,
    /// Filter by creator handle
    #[arg(long)]
    pub creator: Option<String>,
    /// Query remote `/v1/memory/banks` marketplace instead of local `.hmem` packages
    #[arg(long)]
    pub remote: bool,
    /// Maximum number of memory banks to return (must be >= 1)
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct BuyArgs {
    /// Marketplace memory bank ID
    pub bank_id: String,
    /// Purchase billing mode (`license` or `metered`)
    #[arg(long, value_enum, default_value_t = PurchaseMode::Metered)]
    pub mode: PurchaseMode,
    /// On-chain Hanzo L1 payment transaction hash (`0x...`)
    #[arg(long = "tx-hash")]
    pub tx_hash: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct MountArgs {
    /// Built memory package name, marketplace memory bank ID, or local `.hmem` file path
    pub bank_id: String,
    /// Target model to bind this memory package to (e.g. `zen7`)
    #[arg(long)]
    pub model: Option<String>,
    /// Target engine base URL
    #[arg(long = "engine-url", default_value = DEFAULT_ENGINE_URL)]
    pub engine_url: String,
    /// Optional tenant/engine namespace override
    #[arg(long)]
    pub namespace: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct UnmountArgs {
    /// Mounted memory bank ID or local package name
    pub bank_id: String,
    /// Target engine base URL
    #[arg(long = "engine-url", default_value = DEFAULT_ENGINE_URL)]
    pub engine_url: String,
    /// Optional tenant/engine namespace override
    #[arg(long)]
    pub namespace: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct EarningsArgs {
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

fn emit(val: &Value, as_json: bool, summary: impl FnOnce(&Value) -> String) -> Result<()> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(val).context("serializing memory response")?
        );
    } else {
        println!("{}", summary(val));
    }
    Ok(())
}

fn format_list(val: &Value) -> String {
    if let Some(pkgs) = val.get("packages").and_then(Value::as_array) {
        if pkgs.is_empty() {
            return "No local .hmem packages found. Use `hanzo memory build <NAME>`.".to_string();
        }
        let mut out = String::from("NAME\tQUANT\tSIZE\tSHA256\tLICENSE\tDECONTAM\tMOUNTED\n");
        for p in pkgs {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("-");
            let quant = p.get("quant").and_then(Value::as_str).unwrap_or("-");
            let size = p.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
            let sha = p
                .get("sha256")
                .and_then(Value::as_str)
                .map_or("-", |s| &s[..s.len().min(12)]);
            let mounted: Vec<&str> = p
                .get("mounted_models")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mt = if mounted.is_empty() {
                "-".to_string()
            } else {
                mounted.join(",")
            };
            let license = str_field(p, &["license"]).unwrap_or("-");
            let status = str_field(p, &["decontam_status"]).unwrap_or("-");
            let _ = writeln!(
                out,
                "{name}\t{quant}\t{size}B\t{sha}\t{license}\t{status}\t{mt}"
            );
        }
        return out.trim_end().to_string();
    }
    let Some(rows) = val
        .get("data")
        .or_else(|| val.get("banks"))
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
    else {
        return serde_json::to_string_pretty(val).unwrap_or_default();
    };
    if rows.is_empty() {
        return "No memory banks found.".to_string();
    }
    let mut out = String::from("ID\tNAME\tDOMAIN\tLICENSE\tBASE_MODEL\n");
    for r in rows {
        let bm = str_field(r, &["base_model_sha256", "base_model"])
            .map_or("-", |s| &s[..s.len().min(12)]);
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{bm}",
            str_field(r, &["id", "bank_id"]).unwrap_or("-"),
            str_field(r, &["name"]).unwrap_or("-"),
            str_field(r, &["domain"]).unwrap_or("-"),
            str_field(r, &["license"]).unwrap_or("-")
        );
    }
    out.trim_end().to_string()
}

/// A bank compiled here without a reference was written, and is not certified.
fn certified(out: &Value) -> Result<()> {
    if out["compilation"]["exploratory"] == json!(true) {
        eprintln!("exploratory: below the coverage floor; written without a certificate");
        return Ok(());
    }
    if out["compilation"]["decontam_passed"] == json!(false) {
        let why = out["compilation"]["decontam_policy"]
            .as_str()
            .and_then(|p| p.strip_prefix("not measured: "))
            .unwrap_or("no reference set");
        return Err(unmeasured("built", why, "--manifest <FILE>"));
    }
    Ok(())
}

pub async fn run(cfg: &mut Config, command: MemoryCommands) -> Result<()> {
    match command {
        MemoryCommands::Inspect(a) => {
            return emit(&inspect_bank(&a)?, a.json, |v| {
                format!(
                    "HMEM v{} {} — {} bytes, sha256={}",
                    v["version"],
                    a.file.display(),
                    v["size_bytes"],
                    v["sha256"].as_str().unwrap_or("-")
                )
            });
        }
        MemoryCommands::Verify(a) => {
            return emit(&verify_bank(&a)?, a.json, |v| {
                format!(
                    "VERIFIED {} (HMEM v{}, sha256={})",
                    a.file.display(),
                    v["version"],
                    v["sha256"].as_str().unwrap_or("-")
                )
            });
        }
        MemoryCommands::Ple { args } => {
            return crate::commands::native_tools::memory_ple_bank(args);
        }
        MemoryCommands::List(a) if !a.remote && a.creator.is_none() => {
            let reg = load_local_registry()?;
            let mut pkgs: Vec<&LocalMemoryPackage> = reg
                .packages
                .values()
                .filter(|p| {
                    a.domain
                        .as_deref()
                        .is_none_or(|d| p.domain.eq_ignore_ascii_case(d.trim()))
                })
                .collect();
            if let Some(limit) = a.limit {
                pkgs.truncate(limit);
            }
            let val = json!({
                "store": local_memory_registry_path().display().to_string(),
                "count": pkgs.len(),
                "packages": pkgs,
            });
            return emit(&val, a.json, format_list);
        }
        MemoryCommands::Mount(ref a) => {
            if let Some(mut local_out) = mount_local_package(a)? {
                // If an explicit non-default engine URL was supplied, notify the engine too.
                if a.engine_url.trim() != DEFAULT_ENGINE_URL {
                    if let Ok(seam) = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await {
                        let body = json!({
                            "bank_id": a.bank_id,
                            "path": local_out["path"],
                            "sha256": local_out["sha256"],
                            "model": a.model,
                            "namespace": a.namespace,
                        });
                        if let Ok(eng) = send_engine_json(
                            &seam,
                            &a.engine_url,
                            "/v1/memory/banks/mount",
                            body,
                            "mount memory bank",
                        )
                        .await
                        {
                            local_out["engine"] = eng;
                        }
                    }
                }
                return emit(&local_out, a.json, |v| {
                    format!(
                        "Mounted memory package '{}' for model {} (sha256={}…)",
                        a.bank_id,
                        v["model"].as_str().unwrap_or("default"),
                        &v["sha256"].as_str().unwrap_or("")
                            [..12.min(v["sha256"].as_str().unwrap_or("").len())]
                    )
                });
            }
        }
        MemoryCommands::Build(a) if a.exec.dry_run => {
            let resolved = resolve_build_plan_inputs(&a)?;
            if let Some(why) = &resolved.refusal {
                eprintln!("would refuse: {why}");
            }
            let local_source = !resolved.local_inputs.is_empty() && resolved.remote_from.is_none();
            let req = a.exec.to_request(
                "memory.build",
                resolved.base_model_sha256.or(resolved.pkg_name),
                local_source,
            )?;
            let (plan, _) = runtime::resolve_placement_live(cfg, &req).await?;
            return runtime::emit_plan(&plan, a.exec.json);
        }
        MemoryCommands::Build(a)
            if matches!(a.exec.effective_on(), ExecTarget::Local | ExecTarget::Auto)
                && a.exec.gpu.is_none()
                && a.exec.vram.is_none()
                && a.from
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(|s| !s.starts_with("s3://") && Path::new(s).exists()) =>
        {
            let out_val = build_bank(None, &a).await?;
            let label = out_val["out"].as_str().unwrap_or("memory.hmem").to_string();
            return emit(&out_val, a.exec.json, |v| {
                format!(
                    "Compiled {} (HMEM v1, sha256={}…)",
                    label,
                    &v["sha256"].as_str().unwrap_or("")
                        [..12.min(v["sha256"].as_str().unwrap_or("").len())]
                )
            })
            .and_then(|()| certified(&out_val));
        }
        _ => {}
    }

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let mvcc = |v: &Value| {
        v.get("mvcc_rev")
            .and_then(Value::as_u64)
            .map_or_else(|| "?".into(), |r| r.to_string())
    };
    match command {
        MemoryCommands::Build(a) => {
            let resolved = resolve_build_plan_inputs(&a)?;
            let req = a.exec.to_request(
                "memory.build",
                resolved.base_model_sha256.or(resolved.pkg_name),
                false,
            )?;
            let (plan, _) = runtime::resolve_placement_live(cfg, &req).await?;
            let out = build_bank(Some(&seam), &a).await?;
            if matches!(plan.mode, PlacementMode::Local) {
                let label = out["out"].as_str().unwrap_or("memory.hmem").to_string();
                emit(&out, a.exec.json, |v| {
                    format!(
                        "Compiled {} (HMEM v1, sha256={}…)",
                        label,
                        &v["sha256"].as_str().unwrap_or("")
                            [..12.min(v["sha256"].as_str().unwrap_or("").len())]
                    )
                })
                .and_then(|()| certified(&out))
            } else {
                let receipt = runtime::receipt_from_dispatch(&plan, &out);
                runtime::emit_receipt(&receipt, a.exec.json)
            }
        }
        MemoryCommands::Publish(a) => {
            let label = a
                .name
                .clone()
                .unwrap_or_else(|| a.file.display().to_string());
            emit(&publish_bank(&seam, &a).await?, a.json, |v| {
                let id = str_field(v, &["id"])
                    .or_else(|| v.get("data").and_then(|d| str_field(d, &["id"])))
                    .unwrap_or("published");
                format!("Published memory bank '{}' ({id})", label)
            })
        }
        MemoryCommands::List(a) => emit(&list_banks(&seam, &a).await?, a.json, format_list),
        MemoryCommands::Buy(a) => emit(&buy_bank(&seam, &a).await?, a.json, |v| {
            let st = str_field(v, &["status"]).unwrap_or("purchased");
            format!(
                "Purchased memory bank '{}' ({}, status: {st})",
                a.bank_id,
                a.mode.as_str()
            )
        }),
        MemoryCommands::Mount(a) => emit(
            &mount_bank(&seam, &a, &default_bank_cache_dir()).await?,
            a.json,
            |v| {
                format!(
                    "Mounted memory bank '{}' on {} (mvcc_rev: {})",
                    a.bank_id,
                    a.engine_url,
                    mvcc(v)
                )
            },
        ),
        MemoryCommands::Unmount(a) => emit(&unmount_bank(&seam, &a).await?, a.json, |v| {
            format!(
                "Unmounted memory bank '{}' on {} (mvcc_rev: {})",
                a.bank_id,
                a.engine_url,
                mvcc(v)
            )
        }),
        MemoryCommands::Earnings(a) => emit(&bank_earnings(&seam).await?, a.json, |v| {
            let total = v
                .get("total_micro_usd")
                .or_else(|| v.get("data").and_then(|d| d.get("total_micro_usd")))
                .and_then(Value::as_u64)
                .map(|u| format!("${:.6}", u as f64 / 1_000_000.0))
                .unwrap_or_else(|| serde_json::to_string_pretty(v).unwrap_or_default());
            format!("Memory bank earnings: {total}")
        }),
        MemoryCommands::Inspect(_) | MemoryCommands::Verify(_) | MemoryCommands::Ple { .. } => {
            unreachable!()
        }
    }
}
