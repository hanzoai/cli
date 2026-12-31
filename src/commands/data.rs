//! `hanzo dataset` — pure-Rust package-manager dataset & corpus management,
//! SPDX license detection/verification, SHA-256 provenance, 13-gram + TF-IDF
//! decontamination (`hanzo-gen` inverted-index engine), and `.hmem` compilation.
//!
//! Verbs: `add`, `inspect`, `verify`, `list`, `filter`, `compile`.
//! Stores workspace provenance in `.hanzo/data/manifest.json` and enforces
//! `gpqa-exclusion-manifest-v1` decontamination with zero Python/shell bridges.

use anyhow::{bail, Context, Result};
use audit::compared::Comparison;
use chrono::Utc;
use clap::{Args, Subcommand};
use hanzo_client::Method;
use hanzo_gen::learning::corpus::{self, CorpusSubcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::commands::decontam::{
    run_decontam, unmeasured, words, DEFAULT_EXCLUSION_MANIFEST, DEFAULT_NGRAM_SIZE,
};
use crate::commands::exit::audited;
use crate::commands::product::{enc, Seam};
use crate::commands::provenance::{
    detect_spdx_license, hash_dataset_path, validate_license, FileHashEntry, UNKNOWN_LICENSE,
    UNVERIFIED_LICENSE,
};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;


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
    /// What the decontamination check had to compare; absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<Comparison>,
    /// `detected`, `declared` or `unknown`; absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_source: Option<String>,
    /// `PASS` or `NOT_MEASURED`, settled on every read.
    #[serde(default)]
    pub decontam_status: String,
}

impl DatasetRecord {
    /// What an older record claims is shown only as far as it can show it: a
    /// pass without counts was not measured, and an apache-2.0 nobody detected
    /// or recorded as declared may have been assumed.
    fn settle(&mut self) {
        let measured = self.decontam_passed && self.comparison.is_some_and(|c| c.measured());
        if !measured {
            self.decontam_passed = false;
            self.decontam_proof_sha256 = None;
            if !self.decontam_policy.starts_with("not measured") {
                self.decontam_policy = "not measured: no comparison on record".to_string();
            }
        }
        self.decontam_status = status(measured, true).to_string();
        if self.license_source.is_none() {
            let assumed = |license: &str| license == "apache-2.0";
            if !self.license_detected && assumed(&self.license) {
                self.license = UNVERIFIED_LICENSE.to_string();
            }
            if !(self.license_detected && assumed(&self.license)) {
                for file in &mut self.files {
                    if assumed(&file.license) {
                        file.license = UNVERIFIED_LICENSE.to_string();
                    }
                }
            }
        }
    }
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
    let mut manifest = read_workspace_manifest(path)?;
    manifest
        .entries
        .values_mut()
        .for_each(DatasetRecord::settle);
    Ok(manifest)
}

fn read_workspace_manifest(path: &Path) -> Result<DataManifest> {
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

fn status(measured: bool, passed: bool) -> &'static str {
    match (measured, passed) {
        (false, _) => "NOT_MEASURED",
        (true, true) => "PASS",
        (true, false) => "FAIL",
    }
}

/// The harness certifies what it filters as free of contamination, even against
/// nothing: it is started only for a comparison that can show something.
async fn certifiable(
    what: &str,
    input: &str,
    partition: &str,
    limit: Option<usize>,
    dir: Option<&Path>,
    manifest: Option<&Path>,
) -> Result<Comparison> {
    const GIVE: &str = "--decontam-dir <DIR> with reference items";
    let mut comparison = Comparison::new(DEFAULT_NGRAM_SIZE);
    for doc in &corpus::load_decontam_references(dir, manifest)?.docs {
        comparison.reference(words(&doc.text));
    }
    if comparison.reference_ngrams == 0 {
        return Err(unmeasured(what, "no reference set", GIVE));
    }
    let partition = corpus::LicensePartition::from_str(partition)?;
    for row in corpus::read_corpus_rows(input, partition, limit).await? {
        comparison.row(words(&row.decontam_text()));
    }
    match comparison.unmeasured() {
        Some(why) => Err(unmeasured(what, &why, GIVE)),
        None => Ok(comparison),
    }
}

/// Put the counts that justify it into the certificate and the JSON output.
fn counted(rendered: String, cert: Option<&Path>, comparison: Comparison) -> Result<String> {
    let add = |mut value: Value| -> Result<String> {
        if let Some(object) = value.as_object_mut() {
            object.insert("comparison".into(), serde_json::to_value(comparison)?);
        }
        Ok(serde_json::to_string_pretty(&value)?)
    };
    if let Some(path) = cert {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading certificate {}", path.display()))?;
        std::fs::write(path, add(serde_json::from_str(&text)?)?)?;
    }
    match serde_json::from_str::<Value>(&rendered) {
        Ok(value) => add(value),
        Err(_) => Ok(rendered),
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
            let source = if detected {
                "detected"
            } else if raw_license.eq_ignore_ascii_case(UNKNOWN_LICENSE) {
                "unknown"
            } else {
                "declared"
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
            if report.contaminated_records > 0 {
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
                    report.policy.clone()
                } else {
                    format!("not measured: {}", report.why())
                },
                decontam_passed: report.passed,
                decontam_proof_sha256: report.proof_sha256.clone(),
                registered_at: Utc::now().to_rfc3339(),
                comparison: Some(report.comparison()),
                license_source: Some(source.to_string()),
                decontam_status: status(report.passed, true).to_string(),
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
                return Err(unmeasured("added", report.why(), "--manifest <FILE>"));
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
                    all_measured &= rec.decontam_status == "PASS";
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
                    "decontam_status": status(decontam.measured, decontam.contaminated_records == 0),
                    "decontam_proof_sha256": decontam.proof_sha256,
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
                "decontam_status": rec.decontam_status,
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
                let mut why = String::new();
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
                    if decontam.contaminated_records > 0 {
                        bail!(
                            "dataset {} failed decontamination gate: {} contaminated record(s)",
                            rec.name,
                            decontam.contaminated_records
                        );
                    }
                    measured &= decontam.measured;
                    if !decontam.measured {
                        why = decontam.why().to_string();
                    }
                    results.push(json!({
                        "name": rec.name,
                        "path": rec.path,
                        "sha256": stats.sha256,
                        "records": stats.record_count,
                        "license": rec.license,
                        "decontam_passed": decontam.passed,
                        "comparison": decontam.comparison(),
                        "decontam_proof_sha256": decontam.proof_sha256,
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
                    return Err(unmeasured(
                        "SHA-256 and licence hold",
                        &why,
                        "--manifest <FILE>",
                    ));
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
            if decontam.contaminated_records > 0 {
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
                return Err(unmeasured(
                    "SHA-256 and licence hold",
                    decontam.why(),
                    "--manifest <FILE>",
                ));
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
                    "{:<24} {:<16} {:<10} {:<14} {:<13} PATH",
                    "NAME", "LICENSE", "RECORDS", "SHA256", "DECONTAM"
                );
                for r in items {
                    println!(
                        "{:<24} {:<16} {:<10} {:<14} {:<13} {}",
                        r.name,
                        r.license,
                        r.record_count,
                        &r.sha256[..12],
                        r.decontam_status,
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
                let comparison = certifiable(
                    "filter",
                    &input_str,
                    args.partition.as_deref().unwrap_or("permissive"),
                    args.limit,
                    args.decontam_dir.as_deref(),
                    args.exclusion_manifest.as_deref(),
                )
                .await?;
                let cert = args.cert_out.clone();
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
                println!("{}", counted(rendered, cert.as_deref(), comparison)?);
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
            let dirty = report.contaminated_records > 0;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if let (false, Some(proof)) = (dirty, &report.proof_sha256) {
                println!(
                    "Filter PASS — scanned={}, contaminated=0, proof={}",
                    report.records_scanned,
                    &proof[..16]
                );
            } else {
                let verdict = if dirty {
                    "FAIL".to_string()
                } else {
                    format!("not measured: {}", report.why())
                };
                println!(
                    "Filter {verdict} — scanned={}, contaminated={}",
                    report.records_scanned, report.contaminated_records
                );
            }
            if dirty {
                bail!(
                    "filter decontamination failed: {} contaminated record(s) found",
                    report.contaminated_records
                );
            }
            if !report.measured {
                return Err(unmeasured("filter", report.why(), "--manifest <FILE>"));
            }
            Ok(())
        }
        DataCommands::Audit(args) => audited(audit::command::run(args)),
        DataCommands::Compile(args) => {
            let comparison = certifiable(
                "compile",
                &args.input,
                &args.partition,
                args.limit,
                args.decontam_dir.as_deref(),
                args.exclusion_manifest.as_deref(),
            )
            .await?;
            let cert = args.cert_out.clone();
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
            println!("{}", counted(rendered, cert.as_deref(), comparison)?);
            Ok(())
        }
    }
}
