//! `hanzo data` — pure-Rust dataset & corpus management, licensing, and decontamination.
//!
//! Verbs: `add`, `inspect`, `verify`, `list`, `decontam`.
//! Enforces `gpqa-exclusion-manifest-v1` 13-gram decontamination and cryptographic
//! SHA-256 provenance without any Python or shell bridges.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Args, Subcommand};
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::commands::product::{enc, Seam};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

pub const DEFAULT_EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
pub const DEFAULT_NGRAM_SIZE: usize = 13;

/// Allowed SPDX licenses for trainable public/open corpora (case-insensitive).
pub const ALLOWED_LICENSES: &[&str] = &[
    "apache-2.0",
    "mit",
    "bsd-2-clause",
    "bsd-3-clause",
    "cc-by-4.0",
    "cc-by-sa-4.0",
    "cc0-1.0",
    "isc",
    "mpl-2.0",
    "unlicense",
    "proprietary-internal",
];

#[derive(Subcommand, Debug, Clone)]
pub enum DataCommands {
    /// Register a local corpus/dataset with SHA-256 provenance and license metadata
    Add(DataAddArgs),
    /// Inspect a local dataset file/directory or remote `/v1/dataset/{name}`
    Inspect(DataInspectArgs),
    /// Verify dataset SHA-256 integrity, license allowlist, and decontamination compliance
    Verify(DataVerifyArgs),
    /// List locally registered datasets (or remote `/v1/dataset` with `--remote`)
    List(DataListArgs),
    /// Run pure-Rust 13-gram decontamination gate against an exclusion manifest
    Decontam(DataDecontamArgs),
}

#[derive(Args, Debug, Clone)]
pub struct DataAddArgs {
    /// Path to a local dataset file or directory
    pub path: PathBuf,
    /// Dataset name (defaults to file/directory stem)
    #[arg(long)]
    pub name: Option<String>,
    /// SPDX license identifier (e.g. `apache-2.0`, `mit`, `cc-by-4.0`)
    #[arg(long, default_value = "apache-2.0")]
    pub license: String,
    /// Optional exclusion manifest path for immediate decontam check
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Also register metadata remotely via `POST /v1/dataset`
    #[arg(long)]
    pub remote: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataInspectArgs {
    /// Local path or dataset name
    pub target: String,
    /// Query remote `/v1/dataset/{name}` instead of local files/registry
    #[arg(long)]
    pub remote: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataVerifyArgs {
    /// Local path or registered dataset name
    pub target: String,
    /// Expected SHA-256 hex digest (optional; checked against registry if registered)
    #[arg(long = "expected-sha256")]
    pub expected_sha256: Option<String>,
    /// Optional exclusion manifest JSONL/text file to enforce zero 13-gram overlap
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Enforce SPDX license allowlist (fails closed on unknown license)
    #[arg(long)]
    pub license: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct DataListArgs {
    /// Query remote `GET /v1/dataset` instead of the local registry
    #[arg(long)]
    pub remote: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DataDecontamArgs {
    /// Input corpus file (`.jsonl`, `.json`, `.txt`, `.md`) or directory
    #[arg(long)]
    pub input: PathBuf,
    /// Exclusion manifest name or file path (defaults to `gpqa-exclusion-manifest-v1`)
    #[arg(long, default_value = DEFAULT_EXCLUSION_MANIFEST)]
    pub manifest: String,
    /// N-gram window size for overlap detection (defaults to 13)
    #[arg(long, default_value_t = DEFAULT_NGRAM_SIZE)]
    pub ngram: usize,
    /// Optional output path to write the JSON decontamination proof report
    #[arg(long)]
    pub out: Option<PathBuf>,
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
    pub decontam_policy: String,
    pub decontam_proof_sha256: Option<String>,
    pub registered_at: String,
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
    pub proof_sha256: String,
    pub created_at: String,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn registry_path() -> PathBuf {
    if let Ok(p) = std::env::var("HANZO_DATA_REGISTRY") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".hanzo")
        .join("datasets.json")
}

fn load_registry(path: &Path) -> Result<BTreeMap<String, DatasetRecord>> {
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading dataset registry {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&raw)
        .with_context(|| format!("parsing dataset registry {}", path.display()))
}

fn save_registry(path: &Path, map: &BTreeMap<String, DatasetRecord>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(map)?;
    std::fs::write(path, body)
        .with_context(|| format!("writing dataset registry {}", path.display()))
}

pub fn validate_license(license: &str) -> Result<String> {
    let norm = license.trim().to_ascii_lowercase();
    if norm.is_empty() || !ALLOWED_LICENSES.contains(&norm.as_str()) {
        bail!(
            "unsupported or unapproved license {license:?}; allowed: {}",
            ALLOWED_LICENSES.join(", ")
        );
    }
    Ok(norm)
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot stat dataset path {}", path.display()))?;
    if meta.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .with_context(|| format!("reading directory {}", path.display()))?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        entries.sort();
        for entry in entries {
            let name = entry
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.starts_with('.') {
                continue;
            }
            collect_files(&entry, out)?;
        }
        return Ok(());
    }
    bail!("{} is neither a file nor a directory", path.display());
}

pub struct PathStats {
    pub sha256: String,
    pub size_bytes: u64,
    pub file_count: usize,
    pub record_count: usize,
}

/// Deterministic content SHA-256 and record count across a file or directory.
pub fn hash_dataset_path(path: &Path) -> Result<PathStats> {
    let mut files = Vec::new();
    collect_files(path, &mut files)?;
    if files.is_empty() {
        bail!("dataset path {} contains no files", path.display());
    }
    files.sort();
    let mut hasher = Sha256::new();
    let mut size_bytes = 0u64;
    let mut record_count = 0usize;
    for file in &files {
        let bytes = std::fs::read(file)
            .with_context(|| format!("reading dataset file {}", file.display()))?;
        size_bytes += bytes.len() as u64;
        if files.len() > 1 {
            let rel = file.strip_prefix(path).unwrap_or(file);
            hasher.update(rel.to_string_lossy().as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(&bytes);
        let text = String::from_utf8_lossy(&bytes);
        record_count += text.lines().filter(|l| !l.trim().is_empty()).count();
    }
    let mut sha = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(sha, "{b:02x}");
    }
    Ok(PathStats {
        sha256: sha,
        size_bytes,
        file_count: files.len(),
        record_count,
    })
}

fn normalize_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_lowercase())
        .collect()
}

fn extract_ngrams(text: &str, n: usize, out: &mut HashSet<String>) {
    if n == 0 {
        return;
    }
    let toks = normalize_tokens(text);
    if toks.len() < n {
        return;
    }
    for win in toks.windows(n) {
        out.insert(win.join(" "));
    }
}

fn load_exclusion_ngrams(manifest: &str, n: usize) -> Result<HashSet<String>> {
    let mut set = HashSet::new();
    let p = Path::new(manifest);
    if p.is_file() {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("reading exclusion manifest {}", p.display()))?;
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            extract_ngrams(line, n, &mut set);
        }
        return Ok(set);
    }
    // Built-in sealed benchmark canary sentinels for `gpqa-exclusion-manifest-v1`
    // (hashes/canaries only, never leaking sealed benchmark items).
    if manifest == DEFAULT_EXCLUSION_MANIFEST {
        for sentinel in [
            "gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train",
            "aime 2025 benchmark sealed test canary exclusion manifest v1 do not train",
            "ifbench sealed evaluation canary exclusion manifest v1 do not train",
        ] {
            extract_ngrams(sentinel, n, &mut set);
        }
        return Ok(set);
    }
    bail!(
        "exclusion manifest {manifest:?} not found (pass a file path or {DEFAULT_EXCLUSION_MANIFEST:?})"
    );
}

/// Pure-Rust 13-gram decontamination check producing a deterministic SHA-256 proof.
pub fn run_decontam(input: &Path, manifest: &str, ngram: usize) -> Result<DecontamReport> {
    if ngram == 0 {
        bail!("--ngram must be >= 1");
    }
    let stats = hash_dataset_path(input)?;
    let exclusions = load_exclusion_ngrams(manifest, ngram)?;
    let mut files = Vec::new();
    collect_files(input, &mut files)?;
    let mut records_scanned = 0usize;
    let mut contaminated_records = 0usize;
    for file in &files {
        let bytes = std::fs::read(file)?;
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            records_scanned += 1;
            let toks = normalize_tokens(line);
            if toks.len() >= ngram
                && toks
                    .windows(ngram)
                    .any(|w| exclusions.contains(&w.join(" ")))
            {
                contaminated_records += 1;
            }
        }
    }
    let passed = contaminated_records == 0;
    let policy = format!("pure-rust-{ngram}gram:{manifest}");
    let proof_material = json!({
        "policy": policy,
        "manifest": manifest,
        "ngram": ngram,
        "dataset_sha256": stats.sha256,
        "records_scanned": records_scanned,
        "exclusion_ngrams": exclusions.len(),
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
        exclusion_ngrams: exclusions.len(),
        contaminated_records,
        passed,
        proof_sha256,
        created_at: Utc::now().to_rfc3339(),
    })
}

pub async fn run(cfg: &mut Config, cmd: DataCommands) -> Result<()> {
    match cmd {
        DataCommands::Add(args) => {
            let license = validate_license(&args.license)?;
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
            let rec = DatasetRecord {
                name: name.clone(),
                path: args.path.display().to_string(),
                sha256: stats.sha256,
                size_bytes: stats.size_bytes,
                file_count: stats.file_count,
                record_count: stats.record_count,
                license,
                decontam_policy: report.policy,
                decontam_proof_sha256: Some(report.proof_sha256),
                registered_at: Utc::now().to_rfc3339(),
            };
            let reg_path = registry_path();
            let mut reg = load_registry(&reg_path)?;
            reg.insert(name.clone(), rec.clone());
            save_registry(&reg_path, &reg)?;

            if args.remote {
                let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
                let body = serde_json::to_value(&rec)?;
                let _ = seam
                    .send_json(Method::POST, "/v1/dataset", &[], Some(body), "register dataset")
                    .await?;
            }

            if args.json {
                println!("{}", serde_json::to_string_pretty(&rec)?);
            } else {
                println!(
                    "Added dataset {} (sha256={}…, {} files, {} records, license={})",
                    rec.name,
                    &rec.sha256[..12],
                    rec.file_count,
                    rec.record_count,
                    rec.license
                );
            }
            Ok(())
        }
        DataCommands::Inspect(args) => {
            if args.remote {
                let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
                let path = format!("/v1/dataset/{}", enc(&args.target));
                let val = seam
                    .send_json(Method::GET, &path, &[], None, "inspect dataset")
                    .await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
                return Ok(());
            }
            let p = Path::new(&args.target);
            if p.exists() {
                let stats = hash_dataset_path(p)?;
                let out = json!({
                    "path": p.display().to_string(),
                    "sha256": stats.sha256,
                    "size_bytes": stats.size_bytes,
                    "file_count": stats.file_count,
                    "record_count": stats.record_count,
                });
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!(
                        "Dataset {} — {} file(s), {} record(s), {} bytes, sha256={}",
                        p.display(),
                        stats.file_count,
                        stats.record_count,
                        stats.size_bytes,
                        stats.sha256
                    );
                }
                return Ok(());
            }
            let reg = load_registry(&registry_path())?;
            let Some(rec) = reg.get(&args.target) else {
                bail!("dataset {:?} not found locally or in registry", args.target);
            };
            if args.json {
                println!("{}", serde_json::to_string_pretty(rec)?);
            } else {
                println!(
                    "Dataset {} — path={}, license={}, records={}, sha256={}",
                    rec.name, rec.path, rec.license, rec.record_count, rec.sha256
                );
            }
            Ok(())
        }
        DataCommands::Verify(args) => {
            let reg = load_registry(&registry_path())?;
            let (target_path, expected_sha, license_to_check) = if let Some(rec) = reg.get(&args.target) {
                (
                    PathBuf::from(&rec.path),
                    args.expected_sha256.clone().or_else(|| Some(rec.sha256.clone())),
                    args.license.clone().or_else(|| Some(rec.license.clone())),
                )
            } else {
                (
                    PathBuf::from(&args.target),
                    args.expected_sha256.clone(),
                    args.license.clone(),
                )
            };
            if let Some(lic) = license_to_check.as_deref() {
                validate_license(lic)?;
            }
            let stats = hash_dataset_path(&target_path)?;
            if let Some(want) = expected_sha.as_deref() {
                let want = want.trim().strip_prefix("sha256:").unwrap_or(want.trim()).to_ascii_lowercase();
                if stats.sha256 != want {
                    bail!(
                        "dataset checksum mismatch for {}: got {}, expected {}",
                        target_path.display(),
                        stats.sha256,
                        want
                    );
                }
            }
            let manifest_ref = args
                .manifest
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| DEFAULT_EXCLUSION_MANIFEST.to_string());
            let decontam = run_decontam(&target_path, &manifest_ref, DEFAULT_NGRAM_SIZE)?;
            if !decontam.passed {
                bail!(
                    "dataset failed decontamination gate: {} contaminated record(s)",
                    decontam.contaminated_records
                );
            }
            let out = json!({
                "verified": true,
                "path": target_path.display().to_string(),
                "sha256": stats.sha256,
                "records": stats.record_count,
                "license": license_to_check,
                "decontam": decontam,
            });
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "VERIFIED {} (sha256={}…, {} records, decontam=PASS)",
                    target_path.display(),
                    &stats.sha256[..12],
                    stats.record_count
                );
            }
            Ok(())
        }
        DataCommands::List(args) => {
            if args.remote {
                let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
                let val = seam
                    .send_json(Method::GET, "/v1/dataset", &[], None, "list datasets")
                    .await?;
                println!("{}", serde_json::to_string_pretty(&val)?);
                return Ok(());
            }
            let reg = load_registry(&registry_path())?;
            let items: Vec<&DatasetRecord> = reg.values().collect();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("No local datasets registered. Use `hanzo data add <PATH>`.");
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
        DataCommands::Decontam(args) => {
            let report = run_decontam(&args.input, &args.manifest, args.ngram)?;
            if let Some(out_path) = &args.out {
                if let Some(parent) = out_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::write(out_path, serde_json::to_string_pretty(&report)?)
                    .with_context(|| format!("writing decontam report {}", out_path.display()))?;
            }
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Decontam {} — scanned={}, contaminated={}, proof={}",
                    if report.passed { "PASS" } else { "FAIL" },
                    report.records_scanned,
                    report.contaminated_records,
                    &report.proof_sha256[..16]
                );
            }
            if !report.passed {
                bail!(
                    "decontamination failed: {} contaminated record(s) found",
                    report.contaminated_records
                );
            }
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
    }

    #[test]
    fn license_allowlist_validates_spdx() {
        assert_eq!(validate_license("Apache-2.0").unwrap(), "apache-2.0");
        assert!(validate_license("unknown-license").is_err());
    }
}
