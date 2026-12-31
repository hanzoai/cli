//! `hanzo dataset` — pure-Rust package-manager dataset & corpus management,
//! SPDX license detection/verification, SHA-256 provenance, 13-gram + TF-IDF
//! decontamination (`hanzo-gen` inverted-index engine), and `.hmem` compilation.
//!
//! Verbs: `add`, `inspect`, `verify`, `list`, `filter`, `compile`.
//! Stores workspace provenance in `.hanzo/data/manifest.json` and enforces
//! `gpqa-exclusion-manifest-v1` decontamination with zero Python/shell bridges.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Args, Subcommand};
use hanzo_client::Method;
use hanzo_gen::autopilot::decontam::{verify_decontamination, DecontamDocument};
use hanzo_gen::learning::corpus::{self, CorpusSubcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::commands::exit::{audited, Exit};
use crate::commands::product::{enc, Seam};
use crate::commands::provenance::{
    collect_files, detect_spdx_license, hash_dataset_path, sha256_hex, validate_license,
    FileHashEntry, UNKNOWN_LICENSE,
};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

pub const DEFAULT_EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
pub const DEFAULT_NGRAM_SIZE: usize = 13;
/// What a check says when it was given nothing to compare against.
pub const NOT_MEASURED: &str = "not measured: no reference set";

fn unmeasured(what: &str) -> anyhow::Error {
    Exit {
        code: 2,
        message: format!("{what}: decontamination {NOT_MEASURED} (give --manifest <FILE>)"),
    }
    .into()
}

#[derive(Subcommand, Debug, Clone)]
pub enum DataCommands {
    /// Scan local files/dir, detect SPDX license, and record SHA-256 hashes in `.hanzo/data/manifest.json`
    ///
    /// With `--remote` the record, not the files, is also registered at
    /// `/v1/train/datasets`. A check that was not measured is sent as not
    /// passed, and an undetected licence as `unknown`.
    Add(DataAddArgs),
    /// Inspect local workspace manifest, path, or remote `/v1/train/datasets/{name}` (counts, size, SHA-256, licenses, decontam)
    Inspect(DataInspectArgs),
    /// Verify SHA-256 integrity, SPDX license compliance, and 13-gram decontamination (fails closed on tamper or leak)
    ///
    /// `dataset audit contamination` is the measured form of the leak check.
    Verify(DataVerifyArgs),
    /// List locally registered datasets (or remote `/v1/train/datasets` with `--remote`)
    List(DataListArgs),
    /// Filter a corpus against sealed benchmarks (inverted-index 13-gram + TF-IDF gate) and emit clean JSONL or proof report
    ///
    /// `dataset audit contamination` is the measured form of the leak check.
    Filter(DataFilterArgs),
    /// Unpack, filter, and compile a corpus directly into a pure-Rust Hierarchical Memory (`.hmem` v1) bank
    Compile(DataCompileArgs),
    /// Audit a corpus, its contamination, graders and pass thresholds by measurement
    Audit(audit::command::Audit),
}

#[derive(Args, Debug, Clone)]
pub struct DataAddArgs {
    /// Path to a local dataset file or directory
    pub path: PathBuf,
    /// Dataset name (defaults to file/directory stem)
    #[arg(long)]
    pub name: Option<String>,
    /// Optional explicit SPDX license identifier (auto-detected from files/LICENSE when omitted)
    #[arg(long)]
    pub license: Option<String>,
    /// Optional exclusion manifest path for immediate decontam check
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Also register metadata remotely via `POST /v1/train/datasets`
    #[arg(long)]
    pub remote: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataInspectArgs {
    /// Optional local path or dataset name (omitted inspects `.hanzo/data/manifest.json`)
    pub target: Option<String>,
    /// Query remote `/v1/train/datasets/{name}` instead of local files/manifest
    #[arg(long)]
    pub remote: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataVerifyArgs {
    /// Optional local path or registered dataset name (omitted verifies all entries in `.hanzo/data/manifest.json`)
    pub target: Option<String>,
    /// Expected SHA-256 hex digest (optional; checked against manifest if registered)
    #[arg(long = "expected-sha256")]
    pub expected_sha256: Option<String>,
    /// Optional exclusion manifest JSONL/text file to enforce zero 13-gram overlap
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Enforce SPDX license allowlist (fails closed on unknown/non-permissive license)
    #[arg(long)]
    pub license: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct DataListArgs {
    /// Query remote `GET /v1/train/datasets` instead of the local manifest
    #[arg(long)]
    pub remote: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataFilterArgs {
    /// Input corpus file (`.jsonl`, `.jsonl.gz`, `.parquet`, `.json`, `.txt`, `.md`), directory, or URL
    #[arg(value_name = "INPUT")]
    pub input_pos: Option<String>,
    /// Input corpus path (alias flag for positional INPUT)
    #[arg(long, value_name = "PATH")]
    pub input: Option<PathBuf>,
    /// Exclusion manifest name or file path for proof-gate mode (defaults to `gpqa-exclusion-manifest-v1`)
    #[arg(long, default_value = DEFAULT_EXCLUSION_MANIFEST)]
    pub manifest: String,
    /// N-gram window size for overlap detection (defaults to 13)
    #[arg(long, default_value_t = DEFAULT_NGRAM_SIZE)]
    pub ngram: usize,
    /// Output path for filtered clean JSONL (corpus mode) or JSON decontamination proof report
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Optional directory containing sealed benchmark splits (triggers full corpus filter + certificates)
    #[arg(long)]
    pub decontam_dir: Option<PathBuf>,
    /// Optional GPQA / benchmark exclusion manifest file for corpus filter mode
    #[arg(long)]
    pub exclusion_manifest: Option<PathBuf>,
    /// Write Zen 7 decontamination certificate JSON
    #[arg(long)]
    pub cert_out: Option<PathBuf>,
    /// Write EU AI Act GPAI summary JSON
    #[arg(long)]
    pub gpai_out: Option<PathBuf>,
    /// License partition firewall (`permissive` | `share-alike`) for corpus filter mode
    #[arg(long)]
    pub partition: Option<String>,
    /// Optional row cap for corpus filter mode
    #[arg(long)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataCompileArgs {
    /// Local file/directory path or presigned URL
    pub input: String,
    /// Output `.hmem` file path
    #[arg(long)]
    pub out: PathBuf,
    /// Memory bank identifier
    #[arg(long, default_value = "zen7-corpus-bank")]
    pub bank_id: String,
    /// Memory namespace
    #[arg(long, default_value = "org/hanzo")]
    pub namespace: String,
    /// Quantization format (`int4`, `int8`, `f32`)
    #[arg(long, default_value = "int8")]
    pub quant: String,
    /// Optional directory containing sealed benchmark splits
    #[arg(long)]
    pub decontam_dir: Option<PathBuf>,
    /// Optional GPQA exclusion manifest JSON
    #[arg(long)]
    pub exclusion_manifest: Option<PathBuf>,
    /// Write Zen 7 decontamination certificate JSON
    #[arg(long)]
    pub cert_out: Option<PathBuf>,
    /// Write EU AI Act GPAI summary JSON
    #[arg(long)]
    pub gpai_out: Option<PathBuf>,
    /// License partition (`permissive` | `share-alike`)
    #[arg(long, default_value = "permissive")]
    pub partition: String,
    /// Optional row cap
    #[arg(long)]
    pub limit: Option<usize>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DatasetRecord {
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub file_count: usize,
    pub record_count: usize,
    pub license: String,
    #[serde(default)]
    pub license_detected: bool,
    #[serde(default)]
    pub files: Vec<FileHashEntry>,
    pub decontam_policy: String,
    #[serde(default = "default_true")]
    pub decontam_passed: bool,
    pub decontam_proof_sha256: Option<String>,
    pub registered_at: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DataManifest {
    pub version: u32,
    pub updated_at: String,
    pub entries: BTreeMap<String, DatasetRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecontamReport {
    pub policy: String,
    pub manifest: String,
    pub ngram: usize,
    pub input: String,
    pub dataset_sha256: String,
    pub records_scanned: usize,
    pub exclusion_ngrams: usize,
    pub contaminated_records: usize,
    pub passed: bool,
    /// False when no reference set was given: `passed` then only says that the
    /// built-in canary sentences are absent.
    pub measured: bool,
    pub proof_sha256: String,
    pub created_at: String,
}

/// Canonical workspace manifest path: `.hanzo/data/manifest.json`
/// (overridable via `HANZO_DATA_MANIFEST` or `HANZO_DATA_REGISTRY`).
pub fn workspace_manifest_path() -> PathBuf {
    for var in ["HANZO_DATA_MANIFEST", "HANZO_DATA_REGISTRY"] {
        if let Ok(p) = std::env::var(var) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hanzo")
        .join("data")
        .join("manifest.json")
}

pub fn load_workspace_manifest(path: &Path) -> Result<DataManifest> {
    if !path.is_file() {
        return Ok(DataManifest {
            version: 1,
            updated_at: String::new(),
            entries: BTreeMap::new(),
        });
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading dataset manifest {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(DataManifest {
            version: 1,
            updated_at: String::new(),
            entries: BTreeMap::new(),
        });
    }
    if let Ok(m) = serde_json::from_str::<DataManifest>(&raw) {
        return Ok(m);
    }
    // Support legacy flat map format seamlessly
    let entries: BTreeMap<String, DatasetRecord> = serde_json::from_str(&raw)
        .with_context(|| format!("parsing dataset manifest {}", path.display()))?;
    Ok(DataManifest {
        version: 1,
        updated_at: Utc::now().to_rfc3339(),
        entries,
    })
}

fn save_workspace_manifest(path: &Path, manifest: &mut DataManifest) -> Result<()> {
    manifest.version = 1;
    manifest.updated_at = Utc::now().to_rfc3339();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(manifest)?;
    std::fs::write(path, body)
        .with_context(|| format!("writing dataset manifest {}", path.display()))
}

fn load_exclusion_documents(manifest: &str, n: usize) -> Result<(Vec<DecontamDocument>, usize)> {
    let p = Path::new(manifest);
    let mut docs = Vec::new();
    let mut total_ngrams = 0usize;
    if p.is_file() {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("reading exclusion manifest {}", p.display()))?;
        for (i, line) in raw.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            let tok_count = line
                .split(|c: char| !c.is_alphanumeric())
                .filter(|t| !t.is_empty())
                .count();
            total_ngrams += tok_count.saturating_sub(n.saturating_sub(1));
            docs.push(DecontamDocument {
                id: format!("res:{i}"),
                split: "reserved".to_string(),
                text: line.to_string(),
            });
        }
        return Ok((docs, total_ngrams));
    }
    if manifest == DEFAULT_EXCLUSION_MANIFEST {
        for (i, sentinel) in [
            "gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item",
            "aime 2025 benchmark sealed test canary exclusion manifest v1 do not train on this item",
            "ifbench sealed evaluation canary exclusion manifest v1 do not train on this benchmark item",
        ]
        .iter()
        .enumerate()
        {
            let tok_count = sentinel.split_whitespace().count();
            total_ngrams += tok_count.saturating_sub(n.saturating_sub(1));
            docs.push(DecontamDocument {
                id: format!("sentinel:{i}"),
                split: "reserved".to_string(),
                text: (*sentinel).to_string(),
            });
        }
        return Ok((docs, total_ngrams));
    }
    bail!(
        "exclusion manifest {manifest:?} not found (pass a file path or {DEFAULT_EXCLUSION_MANIFEST:?})"
    );
}

/// Pure-Rust inverted-index 13-gram decontamination check powered by `hanzo-gen`,
/// producing a deterministic SHA-256 proof.
pub fn run_decontam(input: &Path, manifest: &str, ngram: usize) -> Result<DecontamReport> {
    if ngram == 0 {
        bail!("--ngram must be >= 1");
    }
    let stats = hash_dataset_path(input)?;
    let (reserved_docs, exclusion_ngrams) = load_exclusion_documents(manifest, ngram)?;
    let measured = Path::new(manifest).is_file() && !reserved_docs.is_empty();
    let mut files = Vec::new();
    collect_files(input, &mut files)?;
    let mut dev_docs = Vec::new();
    for (fi, file) in files.iter().enumerate() {
        let bytes = std::fs::read(file)?;
        let text = String::from_utf8_lossy(&bytes);
        for (li, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            dev_docs.push(DecontamDocument {
                id: format!("dev:{fi}:{li}"),
                split: "train".to_string(),
                text: line.to_string(),
            });
        }
    }
    let records_scanned = dev_docs.len();
    // Use `hanzo-gen`'s integer-interned inverted-index engine for exact N-gram overlap.
    // Set semantic threshold > 1.0 here so lexical N-gram gate semantics remain exact.
    let gen_report = verify_decontamination(&dev_docs, &reserved_docs, ngram, 1.01);
    let contaminated_ids: HashSet<&str> = gen_report
        .hits
        .iter()
        .filter(|h| h.lexical_13gram_matches > 0)
        .map(|h| h.dev_id.as_str())
        .collect();
    let contaminated_records = contaminated_ids.len();
    let passed = contaminated_records == 0;
    let policy = format!("pure-rust-{ngram}gram:{manifest}");
    let proof_material = json!({
        "policy": policy,
        "manifest": manifest,
        "ngram": ngram,
        "dataset_sha256": stats.sha256,
        "records_scanned": records_scanned,
        "exclusion_ngrams": exclusion_ngrams,
        "contaminated_records": contaminated_records,
        "passed": passed,
    });
    let proof_sha256 = sha256_hex(serde_json::to_string(&proof_material)?.as_bytes());
    Ok(DecontamReport {
        policy,
        manifest: manifest.to_string(),
        ngram,
        input: input.display().to_string(),
        dataset_sha256: stats.sha256,
        records_scanned,
        exclusion_ngrams,
        contaminated_records,
        passed,
        measured,
        proof_sha256,
        created_at: Utc::now().to_rfc3339(),
    })
}

/// Whether a record's decontamination was a comparison with something. Records
/// made against the built-in sentences alone were not.
fn was_measured(rec: &DatasetRecord) -> bool {
    rec.decontam_proof_sha256.is_some()
        && !rec.decontam_policy.ends_with(DEFAULT_EXCLUSION_MANIFEST)
}

fn status(measured: bool, passed: bool) -> &'static str {
    match (measured, passed) {
        (false, _) => "NOT_MEASURED",
        (true, true) => "PASS",
        (true, false) => "FAIL",
    }
}

fn find_manifest_entry<'a>(manifest: &'a DataManifest, target: &str) -> Option<&'a DatasetRecord> {
    if let Some(rec) = manifest.entries.get(target) {
        return Some(rec);
    }
    let canon = std::fs::canonicalize(target).ok();
    manifest.entries.values().find(|rec| {
        rec.path == target
            || canon
                .as_ref()
                .is_some_and(|c| std::fs::canonicalize(&rec.path).ok().as_ref() == Some(c))
    })
}

pub async fn run(cfg: &mut Config, cmd: DataCommands) -> Result<()> {
    match cmd {
        DataCommands::Add(args) => {
            let (raw_license, detected) = match args
                .license
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(explicit) => (explicit.to_string(), false),
                None => match detect_spdx_license(&args.path) {
                    Some(found) => (found, true),
                    None => (UNKNOWN_LICENSE.to_string(), false),
                },
            };
            // Unknown is recorded as such; `verify` refuses it.
            let license = if raw_license.eq_ignore_ascii_case(UNKNOWN_LICENSE) {
                UNKNOWN_LICENSE.to_string()
            } else {
                validate_license(&raw_license)?
            };
            let stats = hash_dataset_path(&args.path)?;
            let name = args
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    args.path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(str::to_string)
                })
                .ok_or_else(|| anyhow::anyhow!("cannot derive dataset name from path"))?;
            let manifest_ref = args
                .manifest
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| DEFAULT_EXCLUSION_MANIFEST.to_string());
            let report = run_decontam(&args.path, &manifest_ref, DEFAULT_NGRAM_SIZE)?;
            if !report.passed {
                bail!(
                    "decontamination failed closed: {} contaminated record(s) matched {}",
                    report.contaminated_records,
                    report.manifest
                );
            }
            let canon_path = std::fs::canonicalize(&args.path)
                .unwrap_or_else(|_| args.path.clone())
                .display()
                .to_string();
            let rec = DatasetRecord {
                name: name.clone(),
                path: canon_path,
                sha256: stats.sha256,
                size_bytes: stats.size_bytes,
                file_count: stats.file_count,
                record_count: stats.record_count,
                license,
                license_detected: detected,
                files: stats.files,
                decontam_policy: if report.measured {
                    report.policy
                } else {
                    NOT_MEASURED.to_string()
                },
                decontam_passed: report.measured,
                decontam_proof_sha256: report.measured.then_some(report.proof_sha256),
                registered_at: Utc::now().to_rfc3339(),
            };
            let mpath = workspace_manifest_path();
            let mut manifest = load_workspace_manifest(&mpath)?;
            manifest.entries.insert(name.clone(), rec.clone());
            save_workspace_manifest(&mpath, &mut manifest)?;

            if args.remote {
                let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
                let body = serde_json::to_value(&rec)?;
                let _ = seam
                    .send_json(
                        Method::POST,
                        "/v1/train/datasets",
                        &[],
                        Some(body),
                        "register dataset",
                    )
                    .await?;
            }

            if args.json {
                println!("{}", serde_json::to_string_pretty(&rec)?);
            } else {
                println!(
                    "Added dataset {} to {} (sha256={}…, {} file(s), {} row(s), license={})",
                    rec.name,
                    mpath.display(),
                    &rec.sha256[..12],
                    rec.file_count,
                    rec.record_count,
                    rec.license
                );
            }
            if !report.measured {
                return Err(unmeasured("added"));
            }
            Ok(())
        }
        DataCommands::Inspect(args) => {
            if args.remote {
                let target = args
                    .target
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("dataset name is required with --remote"))?;
                let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
                let path = format!("/v1/train/datasets/{}", enc(target));
                let val = seam
                    .send_json(Method::GET, &path, &[], None, "inspect dataset")
                    .await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
                return Ok(());
            }

            let mpath = workspace_manifest_path();
            let manifest = load_workspace_manifest(&mpath)?;

            // Bare `hanzo dataset inspect` inspects the entire `.hanzo/data/manifest.json` workspace
            let Some(target) = args
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                if manifest.entries.is_empty() {
                    bail!(
                        "no datasets registered in {} — run `hanzo dataset add <path>` first",
                        mpath.display()
                    );
                }
                let mut total_files = 0usize;
                let mut total_rows = 0usize;
                let mut total_bytes = 0u64;
                let mut license_buckets: BTreeMap<String, usize> = BTreeMap::new();
                let mut hasher = Sha256::new();
                let mut all_measured = true;
                for rec in manifest.entries.values() {
                    total_files += rec.file_count;
                    total_rows += rec.record_count;
                    total_bytes += rec.size_bytes;
                    *license_buckets.entry(rec.license.clone()).or_insert(0) +=
                        rec.file_count.max(1);
                    hasher.update(rec.name.as_bytes());
                    hasher.update(b":");
                    hasher.update(rec.sha256.as_bytes());
                    hasher.update(b"\n");
                    all_measured &= was_measured(rec);
                }
                let mut combined_sha = String::with_capacity(64);
                for b in hasher.finalize() {
                    let _ = write!(combined_sha, "{b:02x}");
                }
                let out = json!({
                    "manifest": mpath.display().to_string(),
                    "dataset_count": manifest.entries.len(),
                    "file_count": total_files,
                    "record_count": total_rows,
                    "size_bytes": total_bytes,
                    "sha256": combined_sha,
                    "license_buckets": license_buckets,
                    "decontam_status": status(all_measured, true),
                    "datasets": manifest.entries.values().collect::<Vec<_>>(),
                });
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!(
                        "Workspace {} — {} dataset(s), {} file(s), {} row(s), {} bytes, sha256={}…, decontam={}",
                        mpath.display(),
                        manifest.entries.len(),
                        total_files,
                        total_rows,
                        total_bytes,
                        &combined_sha[..12],
                        out["decontam_status"].as_str().unwrap_or("UNKNOWN")
                    );
                }
                return Ok(());
            };

            let p = Path::new(target);
            if p.exists() {
                let stats = hash_dataset_path(p)?;
                let decontam = run_decontam(p, DEFAULT_EXCLUSION_MANIFEST, DEFAULT_NGRAM_SIZE)?;
                let out = json!({
                    "path": p.display().to_string(),
                    "sha256": stats.sha256,
                    "size_bytes": stats.size_bytes,
                    "file_count": stats.file_count,
                    "record_count": stats.record_count,
                    "license_buckets": stats.license_buckets,
                    "decontam_status": status(decontam.measured, decontam.passed),
                    "decontam_proof_sha256": decontam.measured.then_some(decontam.proof_sha256),
                });
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!(
                        "Dataset {} — {} file(s), {} row(s), {} bytes, sha256={}, decontam={}",
                        p.display(),
                        stats.file_count,
                        stats.record_count,
                        stats.size_bytes,
                        stats.sha256,
                        out["decontam_status"].as_str().unwrap_or("UNKNOWN")
                    );
                }
                return Ok(());
            }

            let Some(rec) = find_manifest_entry(&manifest, target) else {
                bail!(
                    "dataset {target:?} not found locally or in {}",
                    mpath.display()
                );
            };
            let mut license_buckets = BTreeMap::new();
            license_buckets.insert(rec.license.clone(), rec.file_count.max(1));
            let out = json!({
                "name": rec.name,
                "path": rec.path,
                "sha256": rec.sha256,
                "size_bytes": rec.size_bytes,
                "file_count": rec.file_count,
                "record_count": rec.record_count,
                "license": rec.license,
                "license_buckets": license_buckets,
                "decontam_status": status(was_measured(rec), rec.decontam_passed),
                "decontam_proof_sha256": rec.decontam_proof_sha256,
            });
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Dataset {} — path={}, license={}, {} file(s), {} row(s), sha256={}, decontam={}",
                    rec.name,
                    rec.path,
                    rec.license,
                    rec.file_count,
                    rec.record_count,
                    rec.sha256,
                    out["decontam_status"].as_str().unwrap_or("UNKNOWN")
                );
            }
            Ok(())
        }
        DataCommands::Verify(args) => {
            let mpath = workspace_manifest_path();
            let manifest = load_workspace_manifest(&mpath)?;
            let manifest_ref = args
                .manifest
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| DEFAULT_EXCLUSION_MANIFEST.to_string());

            // Bare `hanzo dataset verify` verifies EVERY entry in `.hanzo/data/manifest.json`
            let Some(target) = args
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                if manifest.entries.is_empty() {
                    bail!(
                        "no datasets registered in {} to verify — run `hanzo dataset add <path>` first",
                        mpath.display()
                    );
                }
                let mut results = Vec::new();
                let mut measured = true;
                for rec in manifest.entries.values() {
                    validate_license(&rec.license)?;
                    let p = Path::new(&rec.path);
                    let stats = hash_dataset_path(p)?;
                    if stats.sha256 != rec.sha256 {
                        bail!(
                            "dataset tamper detected for {} ({}): SHA-256 mismatch got {}, expected {}",
                            rec.name,
                            rec.path,
                            stats.sha256,
                            rec.sha256
                        );
                    }
                    let decontam = run_decontam(p, &manifest_ref, DEFAULT_NGRAM_SIZE)?;
                    if !decontam.passed {
                        bail!(
                            "dataset {} failed decontamination gate: {} contaminated record(s)",
                            rec.name,
                            decontam.contaminated_records
                        );
                    }
                    measured &= decontam.measured;
                    results.push(json!({
                        "name": rec.name,
                        "path": rec.path,
                        "sha256": stats.sha256,
                        "records": stats.record_count,
                        "license": rec.license,
                        "decontam_passed": decontam.measured,
                        "decontam_proof_sha256": decontam.measured.then_some(decontam.proof_sha256),
                    }));
                }
                let out = json!({
                    "verified": measured,
                    "manifest": mpath.display().to_string(),
                    "datasets_verified": results.len(),
                    "results": results,
                });
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else if measured {
                    println!(
                        "VERIFIED {} dataset(s) in {} (SHA-256=OK, SPDX=OK, decontam=PASS)",
                        results.len(),
                        mpath.display()
                    );
                }
                if !measured {
                    return Err(unmeasured("SHA-256 and licence hold"));
                }
                return Ok(());
            };

            let (target_path, expected_sha, license_to_check) =
                if let Some(rec) = find_manifest_entry(&manifest, target) {
                    (
                        PathBuf::from(&rec.path),
                        args.expected_sha256
                            .clone()
                            .or_else(|| Some(rec.sha256.clone())),
                        args.license.clone().or_else(|| Some(rec.license.clone())),
                    )
                } else {
                    let p = PathBuf::from(target);
                    let detected = detect_spdx_license(&p);
                    (
                        p,
                        args.expected_sha256.clone(),
                        args.license
                            .clone()
                            .or(detected)
                            .or_else(|| Some(UNKNOWN_LICENSE.to_string())),
                    )
                };
            if let Some(lic) = license_to_check.as_deref() {
                validate_license(lic)?;
            }
            let stats = hash_dataset_path(&target_path)?;
            if let Some(want) = expected_sha.as_deref() {
                let want = want
                    .trim()
                    .strip_prefix("sha256:")
                    .unwrap_or(want.trim())
                    .to_ascii_lowercase();
                if stats.sha256 != want {
                    bail!(
                        "dataset checksum mismatch (tamper detected) for {}: got {}, expected {}",
                        target_path.display(),
                        stats.sha256,
                        want
                    );
                }
            }
            let decontam = run_decontam(&target_path, &manifest_ref, DEFAULT_NGRAM_SIZE)?;
            if !decontam.passed {
                bail!(
                    "dataset failed decontamination gate: {} contaminated record(s)",
                    decontam.contaminated_records
                );
            }
            let out = json!({
                "verified": decontam.measured,
                "path": target_path.display().to_string(),
                "sha256": stats.sha256,
                "records": stats.record_count,
                "license": license_to_check,
                "decontam": decontam,
            });
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if decontam.measured {
                println!(
                    "VERIFIED {} (sha256={}…, {} records, decontam=PASS)",
                    target_path.display(),
                    &stats.sha256[..12],
                    stats.record_count
                );
            }
            if !decontam.measured {
                return Err(unmeasured("SHA-256 and licence hold"));
            }
            Ok(())
        }
        DataCommands::List(args) => {
            if args.remote {
                let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
                let val = seam
                    .send_json(
                        Method::GET,
                        "/v1/train/datasets",
                        &[],
                        None,
                        "list datasets",
                    )
                    .await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
                return Ok(());
            }
            let manifest = load_workspace_manifest(&workspace_manifest_path())?;
            let items: Vec<&DatasetRecord> = manifest.entries.values().collect();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("No local datasets registered. Use `hanzo dataset add <PATH>`.");
            } else {
                println!(
                    "{:<24} {:<16} {:<10} {:<14} PATH",
                    "NAME", "LICENSE", "RECORDS", "SHA256"
                );
                for r in items {
                    println!(
                        "{:<24} {:<16} {:<10} {:<14} {}",
                        r.name,
                        r.license,
                        r.record_count,
                        &r.sha256[..12],
                        r.path
                    );
                }
            }
            Ok(())
        }
        DataCommands::Filter(args) => {
            let input_str = args
                .input_pos
                .clone()
                .or_else(|| args.input.as_ref().map(|p| p.display().to_string()))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing corpus input path (pass `<INPUT>` or `--input <PATH>`)"
                    )
                })?;
            let corpus_firewall_mode = args.decontam_dir.is_some()
                || args.exclusion_manifest.is_some()
                || args.cert_out.is_some()
                || args.gpai_out.is_some()
                || args.partition.is_some()
                || args.limit.is_some()
                || input_str.starts_with("http://")
                || input_str.starts_with("https://");
            if corpus_firewall_mode {
                let out = args.out.ok_or_else(|| {
                    anyhow::anyhow!("`--out <FILE>` is required when filtering a corpus")
                })?;
                let cwd = std::env::current_dir()?;
                let rendered = corpus::execute(
                    &cwd,
                    CorpusSubcommand::Filter {
                        input: input_str,
                        out,
                        decontam_dir: args.decontam_dir,
                        exclusion_manifest: args.exclusion_manifest,
                        cert_out: args.cert_out,
                        gpai_out: args.gpai_out,
                        partition: args.partition.unwrap_or_else(|| "permissive".to_string()),
                        limit: args.limit,
                        json: args.json,
                    },
                )
                .await?;
                println!("{rendered}");
                return Ok(());
            }

            let input_path = PathBuf::from(&input_str);
            let report = run_decontam(&input_path, &args.manifest, args.ngram)?;
            if let Some(out_path) = &args.out {
                if let Some(parent) = out_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::write(out_path, serde_json::to_string_pretty(&report)?)
                    .with_context(|| format!("writing filter report {}", out_path.display()))?;
            }
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Filter {} — scanned={}, contaminated={}, proof={}",
                    if report.passed { "PASS" } else { "FAIL" },
                    report.records_scanned,
                    report.contaminated_records,
                    &report.proof_sha256[..16]
                );
            }
            if !report.passed {
                bail!(
                    "filter decontamination failed: {} contaminated record(s) found",
                    report.contaminated_records
                );
            }
            Ok(())
        }
        DataCommands::Audit(args) => audited(audit::command::run(args)),
        DataCommands::Compile(args) => {
            let cwd = std::env::current_dir()?;
            let rendered = corpus::execute(
                &cwd,
                CorpusSubcommand::CompileHmem {
                    input: args.input,
                    out: args.out,
                    bank_id: args.bank_id,
                    namespace: args.namespace,
                    quant: args.quant,
                    head_width: hanzo_gen::learning::hmem::DEFAULT_HEAD_WIDTH,
                    decontam_dir: args.decontam_dir,
                    exclusion_manifest: args.exclusion_manifest,
                    cert_out: args.cert_out,
                    gpai_out: args.gpai_out,
                    partition: args.partition,
                    limit: args.limit,
                    json: args.json,
                },
            )
            .await?;
            println!("{rendered}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decontam_passes_clean_corpus_and_blocks_13gram_leak() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest.txt");
        std::fs::write(
            &manifest,
            "the quick brown fox jumps over the lazy dog near the quiet river bank today\n",
        )
        .unwrap();

        let clean = dir.path().join("clean.jsonl");
        std::fs::write(
            &clean,
            "{\"text\":\"Rust compiles safe native binaries without Python bridges\"}\n",
        )
        .unwrap();
        let ok = run_decontam(&clean, manifest.to_str().unwrap(), 13).unwrap();
        assert!(ok.passed);
        assert_eq!(ok.contaminated_records, 0);
        assert_eq!(ok.proof_sha256.len(), 64);

        let leaked = dir.path().join("leaked.jsonl");
        std::fs::write(
            &leaked,
            "{\"text\":\"The quick brown fox jumps over the lazy dog near the quiet river bank today\"}\n",
        )
        .unwrap();
        let bad = run_decontam(&leaked, manifest.to_str().unwrap(), 13).unwrap();
        assert!(!bad.passed);
        assert_eq!(bad.contaminated_records, 1);

        // Built-in `gpqa-exclusion-manifest-v1` must carry active 13-gram sentinels.
        let canary = dir.path().join("canary.jsonl");
        std::fs::write(
            &canary,
            "{\"text\":\"gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item\"}\n",
        )
        .unwrap();
        let canary_res = run_decontam(&canary, DEFAULT_EXCLUSION_MANIFEST, 13).unwrap();
        assert!(canary_res.exclusion_ngrams >= 3);
        assert!(!canary_res.passed);
        assert_eq!(canary_res.contaminated_records, 1);
    }
}
