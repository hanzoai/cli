//! `hanzo memory` — pure-Rust package-manager `.hmem` compiler, verifier,
//! local mount registry, and marketplace CLI.
//!
//! One verb per operation (zero aliases; zero Python bridges; `--json` only):
//! `build`, `mount`, `unmount`, `list`, `publish`, `inspect`, `verify`, `buy`, `earnings`, `ple-bank`.

use anyhow::{bail, Context, Result};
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
use crate::commands::data::{
    detect_spdx_license, load_workspace_manifest, run_decontam, validate_license,
    workspace_manifest_path, DEFAULT_EXCLUSION_MANIFEST, DEFAULT_NGRAM_SIZE,
};
use crate::commands::product::{enc, HttpStatusError, Seam};
use crate::commands::science::{
    dispatch_gpu_queue, is_science_unavailable_error, GpuQueueDispatchOptions,
};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::{self, ExecFlags, ExecTarget, PlacementMode};

pub const HMEM_MAGIC: &[u8; 4] = b"HMEM";
pub const HMEM_VERSION: u32 = 1;
pub const MAX_HMEM_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;
pub const DEFAULT_ENGINE_URL: &str = "http://127.0.0.1:36900";
pub const MEMORY_BANKS_PATH: &str = "/v1/memory/banks";
pub const RESEARCH_ARTIFACTS_PATH: &str = "/v1/research/artifacts";
pub const HANZO_CHAIN_RPC_PATH: &str = "/v1/chain/hanzo/rpc";
pub const DEFAULT_RUNS_NAMESPACE: &str = "runs";
const DECONTAM_POLICY: &str = "dual-13gram-embedding:gpqa-exclusion-manifest-v1";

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
    /// Package name for the compiled `.hmem` bank (e.g. `chem-kb`)
    #[arg(id = "memory_name", value_name = "NAME")]
    pub name: Option<String>,
    /// File or directory on the execution host. Local builds can use the workspace data manifest.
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

// ── Local HMEM Package Registry (`.hanzo/memory/`) ───────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalMemoryPackage {
    pub name: String,
    pub path: String,
    pub manifest_path: String,
    pub domain: String,
    pub quant: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_model_sha256: Option<String>,
    pub dataset_sha256: String,
    pub license: String,
    pub decontam_policy: String,
    pub decontam_passed: bool,
    pub decontam_proof_sha256: String,
    #[serde(default)]
    pub mounted_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_engine_url: Option<String>,
    pub built_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalMemoryRegistry {
    pub version: u32,
    pub updated_at: String,
    pub packages: BTreeMap<String, LocalMemoryPackage>,
}

pub fn local_memory_store_dir() -> PathBuf {
    if let Ok(d) = std::env::var("HANZO_MEMORY_STORE_DIR") {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hanzo")
        .join("memory")
}

pub fn local_memory_registry_path() -> PathBuf {
    local_memory_store_dir().join("registry.json")
}

pub fn local_memory_mounts_path() -> PathBuf {
    local_memory_store_dir().join("mounts.json")
}

pub fn load_local_registry() -> Result<LocalMemoryRegistry> {
    let path = local_memory_registry_path();
    if !path.is_file() {
        return Ok(LocalMemoryRegistry {
            version: 1,
            updated_at: String::new(),
            packages: BTreeMap::new(),
        });
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading local memory registry {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(LocalMemoryRegistry {
            version: 1,
            updated_at: String::new(),
            packages: BTreeMap::new(),
        });
    }
    serde_json::from_str(&raw)
        .with_context(|| format!("parsing local memory registry {}", path.display()))
}

fn save_local_registry(reg: &mut LocalMemoryRegistry) -> Result<()> {
    reg.version = 1;
    reg.updated_at = Utc::now().to_rfc3339();
    let path = local_memory_registry_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(reg)?)
        .with_context(|| format!("writing local memory registry {}", path.display()))
}

fn sync_local_mounts_config(reg: &LocalMemoryRegistry) -> Result<()> {
    let path = local_memory_mounts_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut mounts = Vec::new();
    for pkg in reg.packages.values() {
        for model in &pkg.mounted_models {
            mounts.push(json!({
                "name": pkg.name,
                "model": model,
                "path": pkg.path,
                "sha256": pkg.sha256,
                "quant": pkg.quant,
                "engine_url": pkg.mount_engine_url,
            }));
        }
    }
    let doc = json!({
        "version": 1,
        "updated_at": Utc::now().to_rfc3339(),
        "mounts": mounts,
    });
    std::fs::write(&path, serde_json::to_string_pretty(&doc)?)
        .with_context(|| format!("writing local HMEM mount config {}", path.display()))
}

#[derive(Debug, Clone)]
pub(crate) struct ValidatedHmem {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub version: u32,
    pub payload_len: u64,
    pub metadata: Value,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn non_empty_opt(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn normalize_sha256(raw: &str, field: &str) -> Result<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{field} must be a 64-character hex SHA-256 digest (got {raw:?})");
    }
    Ok(hex.to_ascii_lowercase())
}

fn validate_slug(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.starts_with('.')
        || s.ends_with('.')
        || s.contains("..")
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        bail!("invalid {field} {raw:?}");
    }
    Ok(s.to_string())
}

fn validate_bank_id(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.contains('/')
        || s.contains('\\')
        || s.contains("..")
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        bail!("invalid bank_id {raw:?}");
    }
    Ok(s.to_string())
}

fn validate_tx_hash(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) else {
        bail!("{field} must be a 0x-prefixed 32-byte transaction hash (got {raw:?})");
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{field} must be a 0x-prefixed 64-hex transaction hash (got {raw:?})");
    }
    Ok(format!("0x{}", hex.to_ascii_lowercase()))
}

fn validate_wei(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        bail!("{field} must be a non-negative base-10 integer in wei (got {raw:?})");
    }
    Ok(s.to_string())
}

/// Strictly validate `.hmem` binary framing (`HMEM` magic + LE u32 v1 + LE u64 len + JSON object)
/// and compute its lowercase SHA-256 digest.
pub(crate) fn validate_hmem_bytes(bytes: Vec<u8>, label: &str) -> Result<ValidatedHmem> {
    if bytes.len() < 16 {
        bail!(
            "{label} is not a valid .hmem file: truncated header ({} bytes)",
            bytes.len()
        );
    }
    if &bytes[..4] != HMEM_MAGIC {
        bail!(
            "{label} is not a valid .hmem file: bad magic {:?} (expected b\"HMEM\")",
            &bytes[..4]
        );
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().expect("4-byte version"));
    if version != HMEM_VERSION {
        bail!("{label}: unsupported .hmem version {version} (expected {HMEM_VERSION})");
    }
    let payload_len = u64::from_le_bytes(bytes[8..16].try_into().expect("8-byte length"));
    if payload_len == 0 || payload_len > MAX_HMEM_PAYLOAD_BYTES as u64 {
        bail!("{label}: invalid .hmem payload length {payload_len}");
    }
    let end = 16usize
        .checked_add(payload_len as usize)
        .ok_or_else(|| anyhow::anyhow!("{label}: .hmem payload length overflow"))?;
    if end > bytes.len() {
        bail!(
            "{label}: declared payload {payload_len} bytes exceeds file size {} bytes",
            bytes.len()
        );
    }
    let metadata: Value = serde_json::from_slice(&bytes[16..end])
        .with_context(|| format!("{label}: .hmem payload is not valid JSON"))?;
    if !metadata.is_object() {
        bail!("{label}: .hmem payload root must be a JSON object");
    }
    let sha256 = sha256_hex(&bytes);
    Ok(ValidatedHmem {
        bytes,
        sha256,
        version,
        payload_len,
        metadata,
    })
}

pub(crate) fn validate_hmem_file(path: &Path) -> Result<ValidatedHmem> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read .hmem file '{}'", path.display()))?;
    if !meta.is_file() {
        bail!("'{}' is not a regular file", path.display());
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed reading .hmem file '{}'", path.display()))?;
    validate_hmem_bytes(bytes, &path.display().to_string())
}

/// Verify an on-chain Hanzo L1 tx via `/v1/chain/hanzo/rpc` (`eth_getTransactionReceipt`).
/// Fails closed if reverted (`status == "0x0"`); returns confirmed block number if mined.
async fn verify_chain_tx(seam: &Seam, tx_hash: &str) -> Result<Option<String>> {
    let rpc = json!({
        "jsonrpc": "2.0", "id": 1,
        "method": "eth_getTransactionReceipt", "params": [tx_hash],
    });
    let Ok(reply) = seam
        .send_json(
            Method::POST,
            HANZO_CHAIN_RPC_PATH,
            &[],
            Some(rpc),
            "verify chain tx receipt",
        )
        .await
    else {
        return Ok(None);
    };
    if let Some(err) = reply.get("error").filter(|v| !v.is_null()) {
        bail!("Hanzo chain RPC rejected {tx_hash}: {err}");
    }
    let Some(receipt) = reply.get("result").and_then(Value::as_object) else {
        return Ok(None);
    };
    if receipt
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("0x0"))
    {
        bail!("chain transaction {tx_hash} reverted on {HANZO_CHAIN_RPC_PATH}");
    }
    Ok(receipt
        .get("blockNumber")
        .and_then(Value::as_str)
        .map(str::to_string))
}

fn collect_hmem_facts_from_path(
    input: &Path,
    domain: &str,
    license: &str,
    out: &mut Vec<hanzo_gen::learning::hmem::HmemFact>,
) -> Result<()> {
    use hanzo_gen::learning::hmem::{derive_cue_from_text, HmemFact};

    let mut files = Vec::new();
    if input.is_file() {
        files.push(input.to_path_buf());
    } else if input.is_dir() {
        let mut stack = vec![input.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    files.push(p);
                }
            }
        }
        files.sort();
    }

    for file in files {
        let fname = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if fname == "license" || fname.starts_with("license.") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        let src_label = file.display().to_string();
        for (idx, line) in raw.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            let trimmed = line.trim();
            let text = if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|v| {
                        v.get("principle")
                            .or_else(|| v.get("text"))
                            .or_else(|| v.get("content"))
                            .or_else(|| v.get("question"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| trimmed.to_string())
            } else {
                trimmed.to_string()
            };
            let clean = text.trim();
            if clean.is_empty() {
                continue;
            }
            out.push(HmemFact {
                fact_id: format!("{domain}:{}:{idx}", out.len()),
                cue: derive_cue_from_text(clean),
                principle: clean.to_string(),
                equation_or_mechanism: String::new(),
                domain_dimension: domain.to_string(),
                l3_ptr: format!("{src_label}#L{}", idx + 1),
                source_repo: src_label.clone(),
                license: license.to_string(),
            });
        }
    }
    Ok(())
}

/// Pure-Rust `.hmem` v1 binary compiler powered by `hanzo_gen::learning::hmem`
/// (parallel PLE-hashed quantized memory bank compiler) with SPDX license check +
/// inverted-index 13-gram decontamination gate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_hmem_v1_sources(
    pkg_name: Option<&str>,
    inputs: &[PathBuf],
    domain: &str,
    base_model_sha256: Option<&str>,
    license: &str,
    out_path: &Path,
    quant: MemoryQuant,
    manifest: &str,
    register_pkg: bool,
) -> Result<Value> {
    use hanzo_gen::learning::hmem::{
        compile_hmem_from_facts, derive_cue_from_text, CollisionPolicy, HmemCompileConfig,
        HmemFact, PleHashConfig, RowQuant, DEFAULT_HEAD_WIDTH, HMEM_COMPILER_VERSION,
    };

    if inputs.is_empty() {
        bail!("no corpus inputs found for `hanzo memory build`");
    }
    let clean_license = validate_license(license)?;

    let mut total_records = 0usize;
    let mut ds_hasher = Sha256::new();
    let mut proof_hasher = Sha256::new();
    let mut from_list = Vec::with_capacity(inputs.len());
    let mut first_report = None;
    let mut facts = Vec::new();

    for input in inputs {
        // Also detect embedded restrictive license on each input path
        if let Some(detected) = detect_spdx_license(input) {
            validate_license(&detected)?;
        }
        let report = run_decontam(input, manifest, DEFAULT_NGRAM_SIZE)?;
        if !report.passed {
            bail!(
                "decontamination gate failed closed: {} contaminated record(s) in {} matched {}",
                report.contaminated_records,
                input.display(),
                report.manifest
            );
        }
        total_records += report.records_scanned;
        ds_hasher.update(report.dataset_sha256.as_bytes());
        ds_hasher.update(b"\n");
        proof_hasher.update(report.proof_sha256.as_bytes());
        proof_hasher.update(b"\n");
        from_list.push(input.display().to_string());
        if first_report.is_none() {
            first_report = Some(report);
        }
        collect_hmem_facts_from_path(input, domain, &clean_license, &mut facts)?;
    }

    let (dataset_sha256, decontam_proof_sha256) = if inputs.len() == 1 {
        let rep = first_report.expect("non-empty inputs");
        (rep.dataset_sha256, rep.proof_sha256)
    } else {
        let mut ds = String::with_capacity(64);
        for b in ds_hasher.finalize() {
            let _ = write!(ds, "{b:02x}");
        }
        let mut pr = String::with_capacity(64);
        for b in proof_hasher.finalize() {
            let _ = write!(pr, "{b:02x}");
        }
        (ds, pr)
    };

    let bank_id = pkg_name.unwrap_or(domain).to_string();
    let row_quant = match quant {
        MemoryQuant::Int4 => RowQuant::Int4,
        MemoryQuant::Int8 => RowQuant::Int8,
        MemoryQuant::Fp16 | MemoryQuant::F32 => RowQuant::F32,
    };
    let compile_cfg = HmemCompileConfig {
        bank_id: bank_id.clone(),
        namespace: format!("domain/{domain}"),
        head_width: DEFAULT_HEAD_WIDTH,
        quant: row_quant,
        ple: PleHashConfig::zen7_default(),
        collision_policy: CollisionPolicy::Average,
        source_repo: from_list.join(","),
        base_model_sha256: base_model_sha256.map(str::to_string),
        ..Default::default()
    };
    if facts.is_empty() {
        facts.push(HmemFact {
            fact_id: format!("{bank_id}:0"),
            cue: derive_cue_from_text(&format!("{bank_id} {domain}")),
            principle: format!("Verified memory bank {bank_id} for domain {domain}"),
            equation_or_mechanism: String::new(),
            domain_dimension: domain.to_string(),
            l3_ptr: from_list.first().cloned().unwrap_or_default(),
            source_repo: from_list.first().cloned().unwrap_or_default(),
            license: clean_license.clone(),
        });
    }
    let (bank, compile_report) = compile_hmem_from_facts(&facts, &compile_cfg)?;

    let mut meta = match serde_json::to_value(&bank)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    meta.insert("format".into(), json!("hmem.v1"));
    meta.insert("compiler".into(), json!(HMEM_COMPILER_VERSION));
    meta.insert("domain".into(), json!(domain));
    meta.insert("quant_mode".into(), json!(quant.compiler_arg()));
    meta.insert("license".into(), json!(clean_license));
    meta.insert("dataset_sha256".into(), json!(dataset_sha256));
    meta.insert("decontam_policy".into(), json!(DECONTAM_POLICY));
    meta.insert("decontam_manifest".into(), json!(manifest));
    meta.insert("decontam_passed".into(), json!(true));
    meta.insert("decontam_proof_sha256".into(), json!(decontam_proof_sha256));
    meta.insert("records_indexed".into(), json!(total_records));
    meta.insert("hmem_unique_rows".into(), json!(compile_report.unique_rows));
    meta.insert(
        "hmem_content_sha256".into(),
        json!(compile_report.content_sha256),
    );
    meta.insert(
        "hmem_ple_fingerprint".into(),
        json!(compile_report.ple_hash_fingerprint),
    );
    meta.insert("created_at".into(), json!(Utc::now().to_rfc3339()));
    if let Some(name) = pkg_name {
        meta.insert("name".into(), json!(name));
        meta.insert("bank_id".into(), json!(name));
    }
    if let Some(bm) = base_model_sha256 {
        meta.insert("base_model_sha256".into(), json!(bm));
    }

    let payload = serde_json::to_vec(&Value::Object(meta.clone()))?;
    let mut bytes = Vec::with_capacity(16 + payload.len());
    bytes.extend_from_slice(HMEM_MAGIC);
    bytes.extend_from_slice(&HMEM_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&payload);

    let validated = validate_hmem_bytes(bytes, &out_path.display().to_string())?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &validated.bytes)
        .with_context(|| format!("writing .hmem artifact to {}", out_path.display()))?;

    let canon_out = std::fs::canonicalize(out_path)
        .unwrap_or_else(|_| out_path.to_path_buf())
        .display()
        .to_string();

    let manifest_out = out_path.with_extension("manifest.json");
    let manifest_doc = json!({
        "format": "hmem.manifest.v1",
        "name": pkg_name,
        "path": canon_out,
        "sha256": validated.sha256,
        "size_bytes": validated.bytes.len(),
        "hmem_version": validated.version,
        "domain": domain,
        "quant": quant.as_str(),
        "license": clean_license,
        "base_model_sha256": base_model_sha256,
        "dataset_sha256": dataset_sha256,
        "decontam_policy": DECONTAM_POLICY,
        "decontam_passed": true,
        "decontam_proof_sha256": decontam_proof_sha256,
        "records_indexed": total_records,
        "sources": from_list,
        "built_at": Utc::now().to_rfc3339(),
    });
    if register_pkg {
        std::fs::write(&manifest_out, serde_json::to_string_pretty(&manifest_doc)?)
            .with_context(|| format!("writing .hmem manifest {}", manifest_out.display()))?;
        if let Some(name) = pkg_name {
            let mut reg = load_local_registry()?;
            let prev_mounts = reg
                .packages
                .get(name)
                .map(|p| p.mounted_models.clone())
                .unwrap_or_default();
            reg.packages.insert(
                name.to_string(),
                LocalMemoryPackage {
                    name: name.to_string(),
                    path: canon_out.clone(),
                    manifest_path: manifest_out.display().to_string(),
                    domain: domain.to_string(),
                    quant: quant.as_str().to_string(),
                    size_bytes: validated.bytes.len() as u64,
                    sha256: validated.sha256.clone(),
                    base_model_sha256: base_model_sha256.map(str::to_string),
                    dataset_sha256: dataset_sha256.clone(),
                    license: clean_license.clone(),
                    decontam_policy: DECONTAM_POLICY.to_string(),
                    decontam_passed: true,
                    decontam_proof_sha256: decontam_proof_sha256.clone(),
                    mounted_models: prev_mounts,
                    mount_engine_url: None,
                    built_at: Utc::now().to_rfc3339(),
                },
            );
            save_local_registry(&mut reg)?;
        }
    }

    Ok(json!({
        "mode": "local-pure-rust",
        "name": pkg_name,
        "out": out_path.display().to_string(),
        "manifest": register_pkg.then(|| manifest_out.display().to_string()),
        "sha256": validated.sha256,
        "size_bytes": validated.bytes.len(),
        "hmem_version": validated.version,
        "compilation": {
            "from": if from_list.len() == 1 { json!(from_list[0]) } else { json!(from_list) },
            "domain": domain,
            "base_model_sha256": base_model_sha256,
            "license": clean_license,
            "dataset_sha256": dataset_sha256,
            "decontam_proof_sha256": decontam_proof_sha256,
            "decontam_policy": DECONTAM_POLICY,
            "stamps": ["base_model_sha256", "dataset_sha256", "decontam_proof_sha256"],
            "out": out_path.display().to_string(),
            "quant": quant.as_str(),
        }
    }))
}

struct ResolvedBuildInputs {
    pkg_name: Option<String>,
    local_inputs: Vec<PathBuf>,
    request: runtime::target::PlacementRequest,
    domain: String,
    base_model_sha256: Option<String>,
    license: String,
    out_path: PathBuf,
}

fn resolve_build_plan_inputs(args: &BuildArgs) -> Result<ResolvedBuildInputs> {
    let pkg_name = match non_empty_opt(args.name.as_deref()) {
        Some(n) => Some(validate_slug(&n, "name")?),
        None => None,
    };
    let domain = match non_empty_opt(args.domain.as_deref()) {
        Some(d) => validate_slug(&d, "domain")?,
        None => "general".to_string(),
    };
    let base_model_sha256 = match non_empty_opt(args.base_model.as_deref()) {
        Some(bm) => Some(normalize_sha256(&bm, "base_model")?),
        None => None,
    };

    for path in [&args.from, &args.out, &args.manifest]
        .into_iter()
        .flatten()
    {
        let path = path.trim();
        anyhow::ensure!(!path.is_empty(), "memory build paths cannot be empty");
        if let Some((scheme, _)) = path.split_once("://") {
            if scheme.len() > 1
                && scheme
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c))
            {
                bail!("memory build requires filesystem paths on the execution host, not URIs");
            }
        }
    }
    let request = args.exec.to_request(
        "memory.build",
        base_model_sha256.clone().or_else(|| pkg_name.clone()),
        true,
    )?;
    let remote = matches!(request.target, ExecTarget::Cloud | ExecTarget::Node(_));
    if remote {
        args.exec.validate_managed_worker()?;
        anyhow::ensure!(
            request.budget_usd.is_none(),
            "Science cannot enforce a monetary budget for this workload"
        );
        anyhow::ensure!(
            args.from.is_some(),
            "remote memory build requires --from on the worker"
        );
    }
    let out_path = match non_empty_opt(args.out.as_deref()) {
        Some(out) => {
            if !out.ends_with(".hmem") || out.len() <= 5 {
                bail!("--out must be a non-empty .hmem file path (got {out:?})");
            }
            PathBuf::from(out)
        }
        None => {
            let Some(ref name) = pkg_name else {
                bail!("package NAME or `--out <FILE.hmem>` is required for `hanzo memory build`");
            };
            local_memory_store_dir()
                .join("packages")
                .join(format!("{name}.hmem"))
        }
    };

    let (local_inputs, detected_license) = match non_empty_opt(args.from.as_deref()) {
        // A worker path need not exist here. Never attach the caller's local file identity.
        Some(_) if remote => (Vec::new(), None),
        Some(src) => {
            let p = PathBuf::from(src);
            anyhow::ensure!(
                p.is_file() || p.is_dir(),
                "--from must be an accessible local file or directory"
            );
            let license = detect_spdx_license(&p);
            (vec![p], license)
        }
        None => {
            // Package-manager mode: ingest `.hanzo/data/manifest.json`
            let mpath = workspace_manifest_path();
            let data_manifest = load_workspace_manifest(&mpath)?;
            if data_manifest.entries.is_empty() {
                bail!(
                    "no `--from <path>` provided and workspace manifest {} is empty — run `hanzo data add <path>` first",
                    mpath.display()
                );
            }
            let mut paths = Vec::new();
            let mut first_lic = None;
            for rec in data_manifest.entries.values() {
                validate_license(&rec.license)?;
                if first_lic.is_none() {
                    first_lic = Some(rec.license.clone());
                }
                let p = PathBuf::from(&rec.path);
                anyhow::ensure!(
                    p.is_file() || p.is_dir(),
                    "workspace corpus input unavailable"
                );
                paths.push(p);
            }
            (paths, first_lic)
        }
    };

    let license = validate_license(
        args.license
            .as_deref()
            .or(detected_license.as_deref())
            .unwrap_or("apache-2.0"),
    )?;
    Ok(ResolvedBuildInputs {
        pkg_name,
        local_inputs,
        request,
        domain,
        base_model_sha256,
        license,
        out_path,
    })
}

fn exclusion_manifest(args: &BuildArgs) -> &str {
    args.manifest
        .as_deref()
        .map(str::trim)
        .unwrap_or(DEFAULT_EXCLUSION_MANIFEST)
}

// Paths refer to the selected worker. Its local compiler must never submit a second job.
fn worker_build_argv(args: &BuildArgs, inputs: &ResolvedBuildInputs) -> Result<Vec<String>> {
    let from = non_empty_opt(args.from.as_deref())
        .context("remote memory build requires --from on the worker")?;
    let mut argv = vec![
        "hanzo".into(),
        "memory".into(),
        "build".into(),
        "--on".into(),
        "local".into(),
        "--json".into(),
        format!("--from={from}"),
        format!("--domain={}", inputs.domain),
        format!("--quant={}", args.quant.as_str()),
        format!("--manifest={}", exclusion_manifest(args)),
    ];
    if let Some(base) = &inputs.base_model_sha256 {
        argv.push(format!("--base-model={base}"));
    }
    if let Some(out) = non_empty_opt(args.out.as_deref()) {
        argv.push(format!("--out={out}"));
    }
    if args.license.is_some() {
        argv.push(format!("--license={}", inputs.license));
    }
    if let Some(study) = non_empty_opt(args.study.as_deref()) {
        argv.push(format!("--study={study}"));
    }
    if let Some(name) = &inputs.pkg_name {
        argv.extend(["--".to_owned(), name.clone()]);
    }
    Ok(argv)
}

fn worker_build_options(
    args: &BuildArgs,
    inputs: &ResolvedBuildInputs,
    plan: &runtime::target::PlacementPlan,
) -> Result<GpuQueueDispatchOptions> {
    args.exec.validate_managed_worker()?;
    anyhow::ensure!(
        plan.mode != PlacementMode::Local,
        "cannot dispatch a local build"
    );
    anyhow::ensure!(
        plan.budget_usd.is_none(),
        "Science cannot enforce a monetary budget for this workload"
    );
    Ok(GpuQueueDispatchOptions {
        command: crate::commands::gpu::format_shell_command(&worker_build_argv(args, inputs)?)?,
        target: plan.dispatch_target(),
        activity_type: Some("hanzod.run".into()),
        min_memory_gb: inputs.request.vram_gib.map(|v| v as f64),
        max_compute_seconds: plan.timeout_secs,
        namespace: Some(DEFAULT_RUNS_NAMESPACE.to_owned()),
        study_id: non_empty_opt(args.study.as_deref()),
        wait: plan.watch && !plan.detach,
        wait_timeout_seconds: plan.timeout_secs,
        reproducibility: plan.reproducibility.clone(),
        ..Default::default()
    })
}

fn compile_local_bank(args: &BuildArgs, inputs: &ResolvedBuildInputs) -> Result<Value> {
    compile_hmem_v1_sources(
        inputs.pkg_name.as_deref(),
        &inputs.local_inputs,
        &inputs.domain,
        inputs.base_model_sha256.as_deref(),
        &inputs.license,
        &inputs.out_path,
        args.quant,
        exclusion_manifest(args),
        inputs.pkg_name.is_some(),
    )
}

async fn build_bank(cfg: &mut Config, args: &BuildArgs) -> Result<()> {
    let inputs = resolve_build_plan_inputs(args)?;
    let (plan, seam) = runtime::resolve_placement_live(cfg, &inputs.request).await?;
    let managed = plan.mode != PlacementMode::Local;
    let options = managed
        .then(|| worker_build_options(args, &inputs, &plan))
        .transpose()?;
    if args.exec.dry_run {
        return runtime::emit_plan(&plan, args.exec.json);
    }
    if let Some(options) = options {
        let seam = seam.context("remote memory build requires an authenticated cloud session")?;
        let queued = dispatch_gpu_queue(&seam, &options).await?;
        return runtime::emit_receipt(
            &runtime::receipt_from_dispatch(&plan, &queued),
            args.exec.json,
        );
    }
    let out = compile_local_bank(args, &inputs)?;
    emit(&out, args.exec.json, |v| {
        let hash = v["sha256"].as_str().unwrap_or("");
        format!(
            "Compiled {} (HMEM v1, sha256={}…)",
            inputs.out_path.display(),
            &hash[..12.min(hash.len())]
        )
    })
}

pub(crate) fn inspect_bank(args: &InspectArgs) -> Result<Value> {
    let valid = validate_hmem_file(&args.file)?;
    Ok(json!({
        "file": args.file.display().to_string(),
        "version": valid.version,
        "sha256": valid.sha256,
        "size_bytes": valid.bytes.len(),
        "payload_len": valid.payload_len,
        "metadata": valid.metadata,
    }))
}

pub(crate) fn verify_bank(args: &VerifyArgs) -> Result<Value> {
    let valid = validate_hmem_file(&args.file)?;
    if let Some(expected) = args.expected_sha256.as_deref() {
        let want = normalize_sha256(expected, "expected_sha256")?;
        if valid.sha256 != want {
            bail!(
                ".hmem SHA-256 mismatch for {}: got {}, expected {}",
                args.file.display(),
                valid.sha256,
                want
            );
        }
    }
    if let Some(bm) = args.base_model.as_deref() {
        let want = normalize_sha256(bm, "base_model")?;
        let got = valid
            .metadata
            .get("base_model_sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!("{} missing base_model_sha256 stamp", args.file.display())
            })?;
        if !got.eq_ignore_ascii_case(&want) {
            bail!(".hmem base_model_sha256 mismatch: got {got}, expected {want}");
        }
    }
    Ok(json!({
        "verified": true,
        "file": args.file.display().to_string(),
        "version": valid.version,
        "sha256": valid.sha256,
        "size_bytes": valid.bytes.len(),
        "metadata": valid.metadata,
    }))
}

/// Validate local `.hmem` magic, SHA-256, permissive SPDX license, and clean
/// decontamination certificate (fails closed on missing cert!) before publishing.
pub(crate) async fn publish_bank(seam: &Seam, args: &PublishArgs) -> Result<Value> {
    let raw_ref = args.file.to_string_lossy().to_string();
    let local_reg = load_local_registry().unwrap_or_default();
    let pkg_entry = local_reg.packages.get(raw_ref.trim()).cloned();

    let hmem_path = match &pkg_entry {
        Some(pkg) => PathBuf::from(&pkg.path),
        None => args.file.clone(),
    };

    // Strictly fail closed BEFORE any HTTP call if missing or invalid `.hmem`.
    let validated = validate_hmem_file(&hmem_path)?;

    // If registered locally, verify SHA-256 against local registry (fail closed on tamper!).
    if let Some(ref pkg) = pkg_entry {
        if validated.sha256 != pkg.sha256 {
            bail!(
                ".hmem SHA-256 tamper detected for package '{}': disk={}, registry={}",
                pkg.name,
                validated.sha256,
                pkg.sha256
            );
        }
    }

    // Enforce clean decontamination certificate (fail closed on missing cert!).
    let decontam_proof = non_empty_opt(
        validated
            .metadata
            .get("decontam_proof_sha256")
            .and_then(Value::as_str),
    )
    .or_else(|| pkg_entry.as_ref().map(|p| p.decontam_proof_sha256.clone()))
    .ok_or_else(|| {
        anyhow::anyhow!(
            "publish refused (fail-closed): {} is missing a verified `decontam_proof_sha256` decontamination certificate",
            hmem_path.display()
        )
    })?;
    let decontam_proof = normalize_sha256(&decontam_proof, "decontam_proof_sha256")?;
    if validated
        .metadata
        .get("decontam_passed")
        .and_then(Value::as_bool)
        == Some(false)
    {
        bail!(
            "publish refused (fail-closed): {} failed decontamination",
            hmem_path.display()
        );
    }

    // Enforce permissive SPDX license (fail closed on missing/restrictive license!).
    let raw_license = non_empty_opt(args.license.as_deref())
        .or_else(|| non_empty_opt(validated.metadata.get("license").and_then(Value::as_str)))
        .or_else(|| pkg_entry.as_ref().map(|p| p.license.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "publish refused (fail-closed): missing SPDX license for {}",
                hmem_path.display()
            )
        })?;
    let license = validate_license(&raw_license)?;

    let name = non_empty_opt(args.name.as_deref())
        .or_else(|| pkg_entry.as_ref().map(|p| p.name.clone()))
        .or_else(|| non_empty_opt(validated.metadata.get("name").and_then(Value::as_str)))
        .or_else(|| {
            hmem_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .ok_or_else(|| anyhow::anyhow!("--name is required"))?;

    let domain = validate_slug(
        &non_empty_opt(args.domain.as_deref())
            .or_else(|| pkg_entry.as_ref().map(|p| p.domain.clone()))
            .or_else(|| non_empty_opt(validated.metadata.get("domain").and_then(Value::as_str)))
            .unwrap_or_else(|| "general".to_string()),
        "domain",
    )?;

    let base_model_sha256 = non_empty_opt(args.base_model.as_deref())
        .or_else(|| pkg_entry.as_ref().and_then(|p| p.base_model_sha256.clone()))
        .or_else(|| {
            non_empty_opt(
                validated
                    .metadata
                    .get("base_model_sha256")
                    .and_then(Value::as_str),
            )
        })
        .map(|s| normalize_sha256(&s, "base_model"))
        .transpose()?;

    let price_per_call_wei = args
        .price_per_call_wei
        .as_deref()
        .map(|v| validate_wei(v, "price_per_call_wei"))
        .transpose()?;
    let license_price_wei = args
        .license_price_wei
        .as_deref()
        .map(|v| validate_wei(v, "license_price_wei"))
        .transpose()?;
    let chain_tx = args
        .chain_tx
        .as_deref()
        .map(|v| validate_tx_hash(v, "chain_tx"))
        .transpose()?;

    let chain_block = match chain_tx.as_deref() {
        Some(tx) => verify_chain_tx(seam, tx).await?,
        None => None,
    };

    let filename = hmem_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bank.hmem");
    let mut body = Map::from_iter([
        ("name".into(), json!(name)),
        ("domain".into(), json!(domain)),
        ("kind".into(), json!("hmem")),
        ("asset_kind".into(), json!(market_abi::hmem_asset_kind())),
        ("license".into(), json!(license)),
        ("sha256".into(), json!(validated.sha256)),
        ("size_bytes".into(), json!(validated.bytes.len())),
        ("hmem_version".into(), json!(validated.version)),
        ("payload_bytes".into(), json!(validated.payload_len)),
        ("decontam_proof_sha256".into(), json!(decontam_proof)),
        ("decontam_passed".into(), json!(true)),
        ("filename".into(), json!(filename)),
        (
            "artifact_base64".into(),
            json!(BASE64_STANDARD.encode(&validated.bytes)),
        ),
    ]);
    if let Some(ref bm) = base_model_sha256 {
        body.insert("parent_sha256".into(), json!(format!("0x{bm}")));
        body.insert("base_model_sha256".into(), json!(bm));
    }
    let has_chain =
        chain_tx.is_some() || price_per_call_wei.is_some() || license_price_wei.is_some();
    for (k, v) in [
        ("description", non_empty_opt(args.description.as_deref())),
        ("price_per_call_wei", price_per_call_wei),
        ("license_price_wei", license_price_wei),
        ("chain_tx", chain_tx),
        ("chain_block_number", chain_block),
        (
            "chain_rpc",
            has_chain.then(|| HANZO_CHAIN_RPC_PATH.to_string()),
        ),
        (
            "market_selector",
            has_chain.then(|| market_abi::SEL_REGISTER_ASSET.to_string()),
        ),
    ] {
        if let Some(val) = v {
            body.insert(k.into(), json!(val));
        }
    }
    for stamp in ["dataset_sha256", "bank_id", "quant"] {
        if let Some(val) = non_empty_opt(validated.metadata.get(stamp).and_then(Value::as_str)) {
            body.insert(stamp.into(), json!(val));
        }
    }
    if let Some(v) = args.price_per_call {
        body.insert("price_per_call_micro_usd".into(), json!(v));
    }
    if let Some(v) = args.license_price {
        body.insert("license_price_micro_usd".into(), json!(v));
    }

    // Package-manager mode without explicit marketplace `--base-model` publishes to
    // `/v1/research/artifacts` (falling back to `/v1/memory/banks`); marketplace
    // publish with `--base-model` posts to `/v1/memory/banks` (falling back to `/v1/research/artifacts`).
    let (primary, fallback) = if base_model_sha256.is_some() {
        (MEMORY_BANKS_PATH, RESEARCH_ARTIFACTS_PATH)
    } else {
        (RESEARCH_ARTIFACTS_PATH, MEMORY_BANKS_PATH)
    };
    let payload = Value::Object(body);
    match seam
        .send_json(
            Method::POST,
            primary,
            &[],
            Some(payload.clone()),
            "publish memory bank",
        )
        .await
    {
        Ok(v) => Ok(v),
        Err(e) if is_science_unavailable_error(&e) => {
            seam.send_json(
                Method::POST,
                fallback,
                &[],
                Some(payload),
                "publish memory bank (fallback)",
            )
            .await
        }
        Err(e) => Err(e),
    }
}

/// List marketplace `.hmem` banks (`GET /v1/memory/banks`).
pub(crate) async fn list_banks(seam: &Seam, args: &ListArgs) -> Result<Value> {
    let mut query = Vec::new();
    if let Some(domain) = args.domain.as_deref() {
        query.push(format!("domain={}", enc(&validate_slug(domain, "domain")?)));
    }
    if let Some(bm) = args.base_model.as_deref() {
        query.push(format!(
            "base_model={}",
            enc(&normalize_sha256(bm, "base_model")?)
        ));
    }
    if let Some(creator) = non_empty_opt(args.creator.as_deref()) {
        query.push(format!("creator={}", enc(&creator)));
    }
    if let Some(limit) = args.limit {
        query.push(format!("limit={limit}"));
    }
    seam.send_json(
        Method::GET,
        MEMORY_BANKS_PATH,
        &query,
        None,
        "list memory banks",
    )
    .await
}

/// Purchase metered or license access (`POST /v1/memory/banks/{id}/purchase`).
pub(crate) async fn buy_bank(seam: &Seam, args: &BuyArgs) -> Result<Value> {
    let bank_id = validate_bank_id(&args.bank_id)?;
    let tx_hash = args
        .tx_hash
        .as_deref()
        .map(|v| validate_tx_hash(v, "tx_hash"))
        .transpose()?;
    let chain_block = match tx_hash.as_deref() {
        Some(tx) => verify_chain_tx(seam, tx).await?,
        None => None,
    };
    let mut body = Map::from_iter([
        ("mode".into(), json!(args.mode.as_str())),
        ("market_selector".into(), json!(args.mode.market_selector())),
    ]);
    if let Some(tx) = tx_hash {
        body.insert("tx_hash".into(), json!(tx));
        body.insert("chain_rpc".into(), json!(HANZO_CHAIN_RPC_PATH));
    }
    if let Some(block) = chain_block {
        body.insert("chain_block_number".into(), json!(block));
    }
    let path = format!("{MEMORY_BANKS_PATH}/{}/purchase", enc(&bank_id));
    seam.send_json(
        Method::POST,
        &path,
        &[],
        Some(Value::Object(body)),
        "purchase memory bank",
    )
    .await
}

fn is_local_hmem_ref(raw: &str) -> bool {
    raw.ends_with(".hmem") || raw.contains('/') || raw.contains('\\') || Path::new(raw).is_file()
}

fn default_bank_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var("HANZO_MEMORY_BANK_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
    {
        return PathBuf::from(dir.trim());
    }
    crate::paths::cache_dir().join("memory-banks")
}

async fn download_verified_hmem(
    url: &str,
    expected_sha256: &str,
    dest: &Path,
) -> Result<ValidatedHmem> {
    let loopback = url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]");
    let builder = if loopback {
        reqwest::Client::builder().no_proxy()
    } else {
        reqwest::Client::builder()
    };
    let resp = builder
        .build()
        .context("building download HTTP client")?
        .get(url)
        .send()
        .await
        .with_context(|| format!("downloading .hmem artifact from {url}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(HttpStatusError {
            path: url.to_string(),
            status,
            detail: resp.text().await.unwrap_or_default(),
            hint: None,
        }
        .into());
    }
    let validated = validate_hmem_bytes(
        resp.bytes()
            .await
            .context("reading downloaded .hmem bytes")?
            .to_vec(),
        url,
    )?;
    if validated.sha256 != expected_sha256 {
        bail!(
            "downloaded .hmem SHA-256 mismatch: expected {expected_sha256}, got {}",
            validated.sha256
        );
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating '{}'", parent.display()))?;
    }
    std::fs::write(dest, &validated.bytes)
        .with_context(|| format!("writing '{}'", dest.display()))?;
    Ok(validated)
}

async fn send_engine_json(
    seam: &Seam,
    engine_url: &str,
    path: &str,
    body: Value,
    action: &str,
) -> Result<Value> {
    let base = engine_url.trim().trim_end_matches('/');
    if base.is_empty() {
        bail!("--engine-url must not be empty");
    }
    let reply = seam
        .send_at(base, Method::POST, path, &[], Some(body))
        .await
        .with_context(|| format!("{action} via {base}{path}"))?;
    if (200..300).contains(&reply.status) {
        return Ok(reply.body);
    }
    let detail = reply
        .body
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| reply.body.to_string());
    Err(HttpStatusError {
        path: format!("{base}{path}"),
        status: reply.status,
        detail,
        hint: None,
    }
    .into())
}

/// Mount a locally built package by name (verifies `.hmem` SHA-256 and registers in
/// `.hanzo/memory/registry.json` + `.hanzo/memory/mounts.json`, optionally notifying engine).
pub(crate) fn mount_local_package(args: &MountArgs) -> Result<Option<Value>> {
    let name = args.bank_id.trim();
    let mut reg = load_local_registry()?;
    let Some(pkg) = reg.packages.get_mut(name) else {
        return Ok(None);
    };
    let hmem_path = Path::new(&pkg.path);
    let validated = validate_hmem_file(hmem_path)?;
    if validated.sha256 != pkg.sha256 {
        bail!(
            ".hmem SHA-256 tamper detected for package '{}': disk={}, registry={}",
            pkg.name,
            validated.sha256,
            pkg.sha256
        );
    }
    let model = non_empty_opt(args.model.as_deref()).unwrap_or_else(|| "default".to_string());
    if !pkg.mounted_models.contains(&model) {
        pkg.mounted_models.push(model.clone());
    }
    pkg.mount_engine_url = Some(args.engine_url.clone());
    let out = json!({
        "action": "mount",
        "mode": "local-registry",
        "name": pkg.name,
        "model": model,
        "path": pkg.path,
        "sha256": pkg.sha256,
        "quant": pkg.quant,
        "mounted_models": pkg.mounted_models,
        "mounts_config": local_memory_mounts_path().display().to_string(),
    });
    save_local_registry(&mut reg)?;
    sync_local_mounts_config(&reg)?;
    Ok(Some(out))
}

/// Mount a marketplace `bank_id` (signed `/download` + SHA-256 check) or local `.hmem` on an engine.
pub(crate) async fn mount_bank(seam: &Seam, args: &MountArgs, cache_dir: &Path) -> Result<Value> {
    let raw_ref = args.bank_id.trim();
    if raw_ref.is_empty() {
        bail!("bank_id or .hmem path is required");
    }
    let (mount_path, sha256, resolved_bank_id, download_url) = if is_local_hmem_ref(raw_ref) {
        let local = Path::new(raw_ref);
        let validated = validate_hmem_file(local)?;
        let canon = std::fs::canonicalize(local)
            .with_context(|| format!("canonicalizing '{}'", local.display()))?;
        (
            canon.display().to_string(),
            validated.sha256,
            validated
                .metadata
                .get("bank_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            None,
        )
    } else {
        let bank_id = validate_bank_id(raw_ref)?;
        let dl_resp = seam
            .send_json(
                Method::GET,
                &format!("{MEMORY_BANKS_PATH}/{}/download", enc(&bank_id)),
                &[],
                None,
                "fetch memory bank download URL",
            )
            .await?;
        let payload = dl_resp
            .get("data")
            .filter(|v| v.is_object())
            .unwrap_or(&dl_resp);
        let url = non_empty_opt(str_field(payload, &["download_url", "url"])).ok_or_else(|| {
            anyhow::anyhow!("download response for '{bank_id}' missing download_url")
        })?;
        let expected_sha = normalize_sha256(
            payload
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("download response for '{bank_id}' missing sha256")
                })?,
            "download sha256",
        )?;
        let dest = cache_dir.join(format!("{bank_id}-{}.hmem", &expected_sha[..12]));
        download_verified_hmem(&url, &expected_sha, &dest).await?;
        (
            std::fs::canonicalize(&dest)
                .unwrap_or(dest)
                .display()
                .to_string(),
            expected_sha,
            Some(bank_id),
            Some(url),
        )
    };

    let mut body = Map::from_iter([
        ("path".into(), json!(mount_path)),
        ("sha256".into(), json!(sha256)),
    ]);
    for (k, v) in [
        ("bank_id", resolved_bank_id),
        ("download_url", download_url),
        ("model", non_empty_opt(args.model.as_deref())),
        ("namespace", non_empty_opt(args.namespace.as_deref())),
    ] {
        if let Some(val) = v {
            body.insert(k.into(), json!(val));
        }
    }
    send_engine_json(
        seam,
        &args.engine_url,
        "/v1/memory/banks/mount",
        Value::Object(body),
        "mount memory bank",
    )
    .await
}

/// Unmount a `.hmem` bank from an engine (`POST {engine_url}/v1/memory/banks/unmount`).
pub(crate) async fn unmount_bank(seam: &Seam, args: &UnmountArgs) -> Result<Value> {
    let mut body = Map::from_iter([("bank_id".into(), json!(validate_bank_id(&args.bank_id)?))]);
    if let Some(ns) = non_empty_opt(args.namespace.as_deref()) {
        body.insert("namespace".into(), json!(ns));
    }
    send_engine_json(
        seam,
        &args.engine_url,
        "/v1/memory/banks/unmount",
        Value::Object(body),
        "unmount memory bank",
    )
    .await
}

/// Inspect creator memory bank earnings (`GET /v1/memory/banks/earnings`).
pub(crate) async fn bank_earnings(seam: &Seam) -> Result<Value> {
    seam.send_json(
        Method::GET,
        &format!("{MEMORY_BANKS_PATH}/earnings"),
        &[],
        None,
        "fetch memory bank earnings",
    )
    .await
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
        let mut out = String::from("NAME\tQUANT\tSIZE\tSHA256\tMOUNTED\n");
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
            let _ = writeln!(out, "{name}\t{quant}\t{size}B\t{sha}\t{mt}");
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
        MemoryCommands::PleBank { args } => {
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
        MemoryCommands::Build(a) => return build_bank(cfg, &a).await,
        _ => {}
    }

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let mvcc = |v: &Value| {
        v.get("mvcc_rev")
            .and_then(Value::as_u64)
            .map_or_else(|| "?".into(), |r| r.to_string())
    };
    match command {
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
        MemoryCommands::Build(_)
        | MemoryCommands::Inspect(_)
        | MemoryCommands::Verify(_)
        | MemoryCommands::PleBank { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use std::sync::{Arc, Mutex};

    const MODEL_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        memory: MemoryCommands,
    }

    #[derive(Debug, Clone)]
    struct RecordedReq {
        method: String,
        path: String,
        authorization: Option<String>,
        body: Value,
    }

    enum MockResp {
        Json(u16, Value),
        Bytes(u16, Vec<u8>),
    }

    async fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedReq>>>)
    where
        F: Fn(&RecordedReq) -> MockResp + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_bg = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (rec_bg, handler) = (Arc::clone(&rec_bg), Arc::clone(&handler));
                tokio::spawn(async move {
                    let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
                    let Some(hdr_end) = (loop {
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break None;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(p + 4);
                        }
                    }) else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&raw[..hdr_end]).into_owned();
                    let content_len: usize = head
                        .lines()
                        .find_map(|l| {
                            l.split_once(':')
                                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, v)| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while raw.len() < hdr_end + content_len {
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                    }
                    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                    let rec = RecordedReq {
                        method: parts.next().unwrap_or("").to_string(),
                        path: parts.next().unwrap_or("").to_string(),
                        authorization: head.lines().find_map(|l| {
                            l.split_once(':')
                                .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                                .map(|(_, v)| v.trim().to_string())
                        }),
                        body: serde_json::from_slice(
                            &raw[hdr_end..raw.len().min(hdr_end + content_len)],
                        )
                        .unwrap_or(Value::Null),
                    };
                    let resp = handler(&rec);
                    rec_bg.lock().unwrap().push(rec);
                    let (status, ct, payload) = match resp {
                        MockResp::Json(s, v) => (s, "application/json", v.to_string().into_bytes()),
                        MockResp::Bytes(s, b) => (s, "application/octet-stream", b),
                    };
                    let out = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.write_all(&payload).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), recorded)
    }

    fn make_valid_hmem(meta: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(meta).unwrap();
        let mut out = Vec::with_capacity(16 + body.len());
        out.extend_from_slice(HMEM_MAGIC);
        out.extend_from_slice(&HMEM_VERSION.to_le_bytes());
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn one_verb_per_operation_and_cli_parsing() {
        let root = crate::Cli::command();
        let mem = root
            .find_subcommand("memory")
            .expect("memory group mounted");
        assert_eq!(
            (
                mem.get_visible_aliases().count(),
                mem.get_all_aliases().count()
            ),
            (0, 0)
        );

        let names: Vec<&str> = mem
            .get_subcommands()
            .map(|sub| {
                assert_eq!(
                    (
                        sub.get_visible_aliases().count(),
                        sub.get_all_aliases().count()
                    ),
                    (0, 0),
                    "`{}` has alias",
                    sub.get_name()
                );
                sub.get_name()
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "build", "mount", "unmount", "list", "publish", "inspect", "verify", "buy",
                "earnings", "ple-bank"
            ]
        );

        assert!(TestCli::try_parse_from(["hanzo", "list", "-o", "json"]).is_err());
        assert!(TestCli::try_parse_from(["hanzo", "earnings", "--output", "yaml"]).is_err());

        // Package-manager syntax with fp16/int8/int4
        let MemoryCommands::Build(pkg) = TestCli::try_parse_from([
            "hanzo", "build", "chem-kb", "--from", "./docs", "--quant", "fp16",
        ])
        .unwrap()
        .memory
        else {
            panic!("build")
        };
        assert_eq!(pkg.name.as_deref(), Some("chem-kb"));
        assert_eq!(pkg.quant, MemoryQuant::Fp16);

        let MemoryCommands::Build(t) = TestCli::try_parse_from([
            "hanzo",
            "build",
            "--from",
            "worker-data/chem.jsonl",
            "--domain",
            "science.chemistry",
            "--base-model",
            MODEL_SHA,
            "--out",
            "chem.hmem",
            "--study",
            "st-1",
            "--on",
            "dgx",
            "--json",
        ])
        .unwrap()
        .memory
        else {
            panic!("build")
        };
        assert_eq!(
            (
                t.quant,
                t.study.as_deref(),
                t.exec.effective_on(),
                t.exec.json
            ),
            (
                MemoryQuant::Int4,
                Some("st-1"),
                ExecTarget::Node("dgx".into()),
                true
            )
        );

        let MemoryCommands::Publish(p) = TestCli::try_parse_from([
            "hanzo",
            "publish",
            "chem.hmem",
            "--name",
            "Chem",
            "--domain",
            "science.chemistry",
            "--base-model",
            MODEL_SHA,
            "--license",
            "apache-2.0",
            "--price-per-call",
            "50",
            "--license-price",
            "1000000",
            "--price-per-call-wei",
            "1000",
            "--license-price-wei",
            "2000",
            "--chain-tx",
            TX_HASH,
        ])
        .unwrap()
        .memory
        else {
            panic!("publish")
        };
        assert_eq!(
            (p.license.as_deref(), p.price_per_call),
            (Some("apache-2.0"), Some(50))
        );

        let MemoryCommands::Buy(b) = TestCli::try_parse_from(["hanzo", "buy", "bank-1"])
            .unwrap()
            .memory
        else {
            panic!("buy")
        };
        assert_eq!(b.mode, PurchaseMode::Metered);
        let MemoryCommands::Mount(m) = TestCli::try_parse_from([
            "hanzo",
            "mount",
            "bank-1",
            "--model",
            "zen7",
            "--namespace",
            "chem",
        ])
        .unwrap()
        .memory
        else {
            panic!("mount")
        };
        assert_eq!(
            (
                m.engine_url.as_str(),
                m.model.as_deref(),
                m.namespace.as_deref()
            ),
            (DEFAULT_ENGINE_URL, Some("zen7"), Some("chem"))
        );
        let MemoryCommands::Unmount(u) = TestCli::try_parse_from(["hanzo", "unmount", "bank-1"])
            .unwrap()
            .memory
        else {
            panic!("unmount")
        };
        assert_eq!(u.engine_url, DEFAULT_ENGINE_URL);
        assert!(matches!(
            TestCli::try_parse_from(["hanzo", "earnings", "--json"])
                .unwrap()
                .memory,
            MemoryCommands::Earnings(EarningsArgs { json: true })
        ));
    }

    fn parse_build(flags: &[&str]) -> BuildArgs {
        let argv = ["memory", "build"].into_iter().chain(flags.iter().copied());
        let MemoryCommands::Build(args) = TestCli::try_parse_from(argv).unwrap().memory else {
            panic!("expected memory build")
        };
        *args
    }

    #[test]
    fn worker_build_round_trips_and_compiles_local_hmem_pure_rust() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = dir.path().join("worker's corpus.jsonl");
        let out = dir.path().join("local bank.hmem");
        let parent = parse_build(&[
            "--from",
            corpus.to_str().unwrap(),
            "--domain",
            "science.chemistry",
            "--base-model",
            MODEL_SHA,
            "--out",
            out.to_str().unwrap(),
            "--license",
            "MIT",
            "--on",
            "cloud",
            "--quant",
            "int8",
            "--study",
            "study-chem-1",
        ]);
        let inputs = resolve_build_plan_inputs(&parent).unwrap();
        let argv = worker_build_argv(&parent, &inputs).unwrap();
        let worker = parse_build(&argv[3..].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(worker.exec.effective_on(), ExecTarget::Local);
        assert_eq!(worker.study, parent.study);
        assert_eq!(worker.from, parent.from);
        assert_eq!(worker.out, parent.out);
        assert!(resolve_build_plan_inputs(&worker).is_err());
        std::fs::write(
            &corpus,
            "{\"text\":\"Organic synthesis catalyst stability note\"}\n",
        )
        .unwrap();
        let result =
            compile_local_bank(&worker, &resolve_build_plan_inputs(&worker).unwrap()).unwrap();
        assert_eq!(result["mode"], "local-pure-rust");
        assert_eq!(result["compilation"]["license"], "mit");
        assert_eq!(result["compilation"]["quant"], "int8");
        assert_eq!(result["compilation"]["domain"], "science.chemistry");
        let verified = verify_bank(&VerifyArgs {
            file: out,
            expected_sha256: result["sha256"].as_str().map(str::to_string),
            base_model: Some(MODEL_SHA.into()),
            json: true,
        })
        .unwrap();
        assert_eq!(verified["verified"], true);
    }

    #[test]
    fn build_rejects_unsupported_sources_and_flags_before_placement() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent");
        let path = absent.to_str().unwrap();
        for target in ["local", "auto", "cloud", "worker"] {
            for source in [
                "s3://bucket/key",
                "S3://bucket/key",
                "https://example.org/data",
                " ",
            ] {
                let args = parse_build(&["pkg", "--on", target, "--from", source, "--dry-run"]);
                assert!(resolve_build_plan_inputs(&args).is_err());
            }
        }
        for target in ["local", "auto"] {
            let args = parse_build(&["pkg", "--on", target, "--from", path]);
            assert!(resolve_build_plan_inputs(&args).is_err());
        }
        let mut remote = parse_build(&["pkg", "--on", "cloud"]);
        assert!(resolve_build_plan_inputs(&remote).is_err());
        remote.from = Some(path.to_owned());
        remote.exec.gpu = Some(2);
        assert!(resolve_build_plan_inputs(&remote).is_err());
    }

    #[tokio::test]
    async fn worker_build_requires_exact_science_execution_after_acceptance() {
        const DEVICE: &str = "dev_11111111111111111111111111111111";
        fn devices() -> Value {
            json!({"devices":[{"id":DEVICE,"hostname":"worker","status":"online","busy":false}]})
        }
        let args = parse_build(&[
            "kb",
            "--on=worker",
            "--from=worker data",
            "--study=study-chem-1",
            "--timeout=5m",
        ]);
        fn physical(body: &Value) -> String {
            let run = body["run_id"].as_str().unwrap();
            let key = body["idempotency_key"].as_str().unwrap();
            format!(
                "science-{}",
                sha256_hex(format!("test\0{run}\0{key}").as_bytes())
            )
        }
        let inputs = resolve_build_plan_inputs(&args).unwrap();
        let workers = runtime::target::workers_from_fleet_json(&devices());
        let plan = runtime::resolve_placement(
            &inputs.request,
            &workers,
            &runtime::probe_local_capabilities(),
            true,
        )
        .unwrap();
        let opts = worker_build_options(&args, &inputs, &plan).unwrap();
        let (base_url, reqs) =
            spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/devices") => MockResp::Json(200, devices()),
                (
                    "GET",
                    "/v1/workflow/namespaces/gpu/activities?pageSize=100"
                    | "/v1/workflow/namespaces/gpu-jobs/activities?pageSize=100",
                ) => MockResp::Json(200, json!({"activities": [], "nextCursor": ""})),
                ("GET", p) if p.starts_with("/v1/workflow/namespaces/") => {
                    MockResp::Json(404, json!({"error": "activity not found", "code": 404}))
                }
                ("POST", "/v1/science/runs") => {
                    let job = physical(&req.body);
                    MockResp::Json(
                        200,
                        json!({
                            "kind":"command", "run_id":req.body["run_id"], "dispatched":true,
                            "machine":DEVICE, "factory_task_id":job, "factory_response":{
                                "id":job, "runId":job, "type":req.body["activity_type"],
                                "status":"queued", "gpu":DEVICE, "namespace":"gpu"
                            }
                        }),
                    )
                }
                _ => MockResp::Json(404, json!({"error": "not found"})),
            })
            .await;
        let seam = Seam::for_http_test(&base_url, "tok-train", None);
        let err = dispatch_gpu_queue(&seam, &opts).await.unwrap_err();
        assert!(err.to_string().contains("Reconcile its execution"));
        let log = reqs.lock().unwrap();
        let mut writes = log.iter().filter(|r| r.method == "POST");
        let post = writes.next().unwrap();
        assert!(writes.next().is_none());
        assert_eq!(post.path, "/v1/science/runs");
        assert_eq!(post.body["target"], DEVICE);
        assert_eq!(post.body["activity_type"], "hanzod.run");
        assert_eq!(post.body["study_id"], "study-chem-1");
        assert_eq!(post.body["timeout_seconds"], 300);
        let cmd = post.body["command"].as_str().unwrap();
        assert!(cmd.starts_with("hanzo memory build --on local --json "));
        assert!(cmd.contains("'--from=worker data'"));
        assert!(cmd.ends_with(" -- kb"));
        assert!(!cmd.contains("--out"));
        let job = physical(&post.body);
        assert_eq!(
            log.last().unwrap().path,
            format!("/v1/workflow/namespaces/gpu/activities/{job}/{job}")
        );
    }

    #[tokio::test]
    async fn publish_validates_hmem_magic_decontam_cert_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let valid_path = dir.path().join("valid.hmem");
        let hmem_bytes = make_valid_hmem(&json!({
            "bank_id": "chem-v1",
            "dataset_sha256": MODEL_SHA,
            "decontam_proof_sha256": MODEL_SHA,
            "decontam_passed": true,
            "license": "apache-2.0"
        }));
        let expected_sha = sha256_hex(&hmem_bytes);
        std::fs::write(&valid_path, &hmem_bytes).unwrap();

        let no_cert_path = dir.path().join("nocert.hmem");
        let no_cert_bytes =
            make_valid_hmem(&json!({"bank_id": "chem-v1", "license": "apache-2.0"}));
        std::fs::write(&no_cert_path, &no_cert_bytes).unwrap();

        let bad_path = dir.path().join("bad.hmem");
        std::fs::write(
            &bad_path,
            b"NOPE\x01\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00{}",
        )
        .unwrap();

        let (base_url, reqs) = spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/chain/hanzo/rpc") => {
                let status = if req.body["params"][0].as_str().unwrap_or("").ends_with("0000") {
                    "0x0"
                } else {
                    "0x1"
                };
                MockResp::Json(
                    200,
                    json!({"jsonrpc":"2.0","id":1,"result":{"status":status,"blockNumber":"0x2a"}}),
                )
            }
            ("POST", "/v1/memory/banks") => {
                MockResp::Json(200, json!({"id": "bank_chem_1", "status": "published"}))
            }
            _ => MockResp::Json(404, json!({"error": "not found"})),
        })
        .await;
        let seam = Seam::for_http_test(&base_url, "tok-pub", None);

        let base_args = PublishArgs {
            file: dir.path().join("missing.hmem"),
            name: Some("Chem".into()),
            domain: Some("science.chemistry".into()),
            description: Some("Verified chemistry memory".into()),
            base_model: Some(MODEL_SHA.into()),
            license: Some("apache-2.0".into()),
            price_per_call: Some(25),
            license_price: Some(500_000),
            price_per_call_wei: Some("1000000000000".into()),
            license_price_wei: None,
            chain_tx: None,
            json: true,
        };
        assert!(publish_bank(&seam, &base_args).await.is_err());

        let mut bad = base_args.clone();
        bad.file = bad_path;
        assert!(publish_bank(&seam, &bad)
            .await
            .unwrap_err()
            .to_string()
            .contains("bad magic"));

        // Missing decontam certificate MUST fail closed before any HTTP call!
        let mut nocert = base_args.clone();
        nocert.file = no_cert_path;
        assert!(publish_bank(&seam, &nocert)
            .await
            .unwrap_err()
            .to_string()
            .contains("decontam_proof_sha256"));
        assert!(reqs.lock().unwrap().is_empty());

        let mut reverted = base_args.clone();
        reverted.file = valid_path.clone();
        reverted.chain_tx =
            Some("0x1111111111111111111111111111111111111111111111111111111111110000".into());
        assert!(publish_bank(&seam, &reverted)
            .await
            .unwrap_err()
            .to_string()
            .contains("reverted"));
        assert!(reqs
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.path != "/v1/memory/banks"));

        let mut good = base_args;
        good.file = valid_path;
        good.chain_tx = Some(TX_HASH.into());
        assert_eq!(
            publish_bank(&seam, &good).await.unwrap()["id"],
            json!("bank_chem_1")
        );
        let log = reqs.lock().unwrap();
        let post = log.last().unwrap();
        assert_eq!(
            (
                post.method.as_str(),
                post.path.as_str(),
                post.authorization.as_deref()
            ),
            ("POST", "/v1/memory/banks", Some("Bearer tok-pub"))
        );
        assert_eq!(
            (
                &post.body["sha256"],
                &post.body["chain_rpc"],
                &post.body["chain_block_number"]
            ),
            (
                &json!(expected_sha),
                &json!(HANZO_CHAIN_RPC_PATH),
                &json!("0x2a")
            )
        );
        assert_eq!(
            (
                &post.body["asset_kind"],
                &post.body["parent_sha256"],
                &post.body["market_selector"]
            ),
            (
                &json!(market_abi::hmem_asset_kind()),
                &json!(format!("0x{MODEL_SHA}")),
                &json!(market_abi::SEL_REGISTER_ASSET)
            )
        );
    }

    #[test]
    fn market_sol_selectors_match_keccak256() {
        for (sig, want) in [
            ("registerAsset(bytes32,bytes32,bytes32,string,string,uint256,uint256,uint256,uint16,uint16,uint16)", market_abi::SEL_REGISTER_ASSET),
            ("buyAsset(uint256)", market_abi::SEL_BUY_ASSET),
            ("purchaseLicense(uint256)", market_abi::SEL_PURCHASE_LICENSE),
            ("depositCredit(uint256)", market_abi::SEL_DEPOSIT_CREDIT),
            ("withdrawUnusedCredit(uint256,uint256)", market_abi::SEL_WITHDRAW_UNUSED_CREDIT),
            ("withdraw()", market_abi::SEL_WITHDRAW),
            ("hasAccess(uint256,address)", market_abi::SEL_HAS_ACCESS),
            ("creditBalance(uint256,address)", market_abi::SEL_CREDIT_BALANCE),
            ("claimable(address)", market_abi::SEL_CLAIMABLE),
            ("getAsset(uint256)", market_abi::SEL_GET_ASSET),
        ] {
            assert_eq!(market_abi::selector(sig), want, "selector mismatch for {sig}");
        }
        let kind = market_abi::hmem_asset_kind();
        assert!(kind.starts_with("0x") && kind.len() == 66, "{kind}");
        assert_eq!(
            PurchaseMode::License.market_selector(),
            market_abi::SEL_PURCHASE_LICENSE
        );
        assert_eq!(
            PurchaseMode::Metered.market_selector(),
            market_abi::SEL_DEPOSIT_CREDIT
        );
    }

    #[tokio::test]
    async fn list_buy_mount_unmount_earnings_happy_paths_and_mount_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let hmem_bytes = make_valid_hmem(&json!({"bank_id": "bank-1", "namespace": "chem"}));
        let hmem_sha = sha256_hex(&hmem_bytes);
        let dl_bytes = Arc::new(hmem_bytes.clone());
        let cloud_url_slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let (cloud_url_ref, sha_ref) = (Arc::clone(&cloud_url_slot), hmem_sha.clone());

        let (cloud_url, cloud_reqs) = spawn_mock_server(move |req| match (req.method.as_str(), req.path.as_str()) {
            ("GET", p) if p.starts_with("/v1/memory/banks?") => MockResp::Json(200, json!({"data": [{"id": "bank-1", "name": "Chem"}]})),
            ("POST", "/v1/chain/hanzo/rpc") => MockResp::Json(200, json!({"jsonrpc":"2.0","id":1,"result":{"status":"0x1","blockNumber":"0x5"}})),
            ("POST", "/v1/memory/banks/bank-1/purchase") => MockResp::Json(200, json!({"bank_id": "bank-1", "mode": req.body["mode"], "status": "active"})),
            ("GET", "/v1/memory/banks/bank-1/download") => MockResp::Json(200, json!({"download_url": format!("{}/files/bank-1.hmem", cloud_url_ref.lock().unwrap()), "sha256": sha_ref})),
            ("GET", "/v1/memory/banks/bank-corrupt/download") => MockResp::Json(200, json!({"download_url": format!("{}/files/corrupt.hmem", cloud_url_ref.lock().unwrap()), "sha256": sha_ref})),
            ("GET", "/files/bank-1.hmem") => MockResp::Bytes(200, (*dl_bytes).clone()),
            ("GET", "/files/corrupt.hmem") => MockResp::Bytes(200, b"CORRUPTED_BYTES_0000".to_vec()),
            ("GET", "/v1/memory/banks/earnings") => MockResp::Json(200, json!({"total_micro_usd": 1_250_000, "calls": 42})),
            _ => MockResp::Json(404, json!({"error": "not found"})),
        })
        .await;
        *cloud_url_slot.lock().unwrap() = cloud_url.clone();

        let (engine_url, engine_reqs) =
            spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/memory/banks/mount") => {
                    MockResp::Json(200, json!({"action": "mount", "mvcc_rev": 2}))
                }
                ("POST", "/v1/memory/banks/unmount") => MockResp::Json(
                    200,
                    json!({"action": "unmount", "mvcc_rev": 3, "removed": true}),
                ),
                _ => MockResp::Json(404, json!({"error": "not found"})),
            })
            .await;
        let seam = Seam::for_http_test(&cloud_url, "tok-market", None);

        assert_eq!(
            list_banks(
                &seam,
                &ListArgs {
                    domain: Some("science.chemistry".into()),
                    base_model: Some(MODEL_SHA.into()),
                    creator: Some("alice".into()),
                    remote: true,
                    limit: Some(5),
                    json: true
                }
            )
            .await
            .unwrap()["data"][0]["id"],
            json!("bank-1")
        );
        assert_eq!(
            buy_bank(
                &seam,
                &BuyArgs {
                    bank_id: "bank-1".into(),
                    mode: PurchaseMode::License,
                    tx_hash: Some(TX_HASH.into()),
                    json: true
                }
            )
            .await
            .unwrap()["mode"],
            json!("license")
        );
        assert_eq!(
            bank_earnings(&seam).await.unwrap()["total_micro_usd"],
            json!(1_250_000)
        );
        assert_eq!(
            mount_bank(
                &seam,
                &MountArgs {
                    bank_id: "bank-1".into(),
                    model: Some("zen7".into()),
                    engine_url: engine_url.clone(),
                    namespace: Some("chem".into()),
                    json: true
                },
                dir.path()
            )
            .await
            .unwrap()["mvcc_rev"],
            json!(2)
        );

        let before_eng = engine_reqs.lock().unwrap().len();
        assert!(mount_bank(
            &seam,
            &MountArgs {
                bank_id: "bank-corrupt".into(),
                model: None,
                engine_url: engine_url.clone(),
                namespace: None,
                json: true
            },
            dir.path()
        )
        .await
        .is_err());
        assert_eq!(engine_reqs.lock().unwrap().len(), before_eng);

        let local_hmem = dir.path().join("local.hmem");
        std::fs::write(&local_hmem, &hmem_bytes).unwrap();
        let before_cloud = cloud_reqs.lock().unwrap().len();
        assert_eq!(
            mount_bank(
                &seam,
                &MountArgs {
                    bank_id: local_hmem.display().to_string(),
                    model: None,
                    engine_url: engine_url.clone(),
                    namespace: Some("chem".into()),
                    json: true
                },
                dir.path()
            )
            .await
            .unwrap()["action"],
            json!("mount")
        );
        assert_eq!(cloud_reqs.lock().unwrap().len(), before_cloud);

        let bad_local = dir.path().join("bad_local.hmem");
        std::fs::write(&bad_local, b"NOT_HMEM_AT_ALL_0000").unwrap();
        let before_eng = engine_reqs.lock().unwrap().len();
        assert!(mount_bank(
            &seam,
            &MountArgs {
                bank_id: bad_local.display().to_string(),
                model: None,
                engine_url: engine_url.clone(),
                namespace: None,
                json: true
            },
            dir.path()
        )
        .await
        .is_err());
        assert_eq!(engine_reqs.lock().unwrap().len(), before_eng);

        assert_eq!(
            unmount_bank(
                &seam,
                &UnmountArgs {
                    bank_id: "bank-1".into(),
                    engine_url,
                    namespace: Some("chem".into()),
                    json: true
                }
            )
            .await
            .unwrap()["removed"],
            json!(true)
        );
        let eng_log = engine_reqs.lock().unwrap();
        assert_eq!(
            (
                eng_log.last().unwrap().path.as_str(),
                &eng_log.last().unwrap().body["bank_id"],
                &eng_log.last().unwrap().body["namespace"]
            ),
            ("/v1/memory/banks/unmount", &json!("bank-1"), &json!("chem"))
        );
    }
}
