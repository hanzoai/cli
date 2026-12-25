//! Native Rust release tooling: immutable SHA pinning, SHA-256 checksum
//! manifests, Tauri updater signing via Hanzo KMS, and ephemeral dry-run signing.
//!
//! Replaces ad-hoc shell/python scripts (`updater-sign.sh`, `signing.sh`,
//! `sha256sum` wrappers, and bash SHA checks) with one cross-platform Rust CLI.

use crate::commands::kms::{self, minisign, KmsSignArgs, SignOutput};
use crate::config::Config;
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Subcommand)]
pub enum ReleaseCommands {
    /// Verify an immutable 40-char lowercase hex Git commit SHA (and optional repo HEAD / version / tag match)
    PinCheck(PinCheckArgs),
    /// Generate or strictly verify cross-platform SHA-256 checksum manifests (`SHA256SUMS`)
    Checksums(ChecksumsArgs),
    /// Sign Tauri updater bundles via `hanzo kms sign` (writing `.sig` files and updating `latest.json`)
    SignUpdater(Box<SignUpdaterArgs>),
    /// Generate an ephemeral in-memory minisign keypair and sign artifacts with ZERO KMS/network calls
    DryRunSign(DryRunSignArgs),
    /// Extract the updater minisign public key from `hanzo.json` (first) or `tauri.conf.json` (fallback)
    ExtractPubkey(ExtractPubkeyArgs),
}

#[derive(Args, Debug, Clone)]
pub struct PinCheckArgs {
    /// Required immutable 40-char lowercase hex commit SHA (`[0-9a-f]{40}`)
    #[arg(long)]
    pub sha: String,
    /// Optional git repository directory to verify HEAD (and tag/version) against `--sha`
    #[arg(long)]
    pub repo_dir: Option<PathBuf>,
    /// Optional semantic version (`X.Y.Z` or `X.Y.Z-prerelease`) to validate and match
    #[arg(long)]
    pub version: Option<String>,
    /// Optional explicit version file (`package.json` or `Cargo.toml`) to verify against `--version`
    #[arg(long)]
    pub version_file: Option<PathBuf>,
    /// Optional release tag (`vX.Y.Z` or `desktop-vX.Y.Z`) to validate against `--version` and `--sha`
    #[arg(long)]
    pub tag: Option<String>,
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ChecksumsArgs {
    /// Files or directories to hash (or base directory when verifying)
    pub files: Vec<PathBuf>,
    /// Write SHA-256 manifest atomically to this path (defaults to stdout when not verifying)
    #[arg(long, short = 'o')]
    pub out: Option<PathBuf>,
    /// Verify files against an existing SHA256SUMS manifest (fails closed on mismatch or missing file)
    #[arg(long)]
    pub verify: Option<PathBuf>,
    /// Strict directory verification: fail if any unhashed regular file exists in this directory
    #[arg(long)]
    pub strict_dir: Option<PathBuf>,
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct SignUpdaterArgs {
    /// Release updater artifacts to sign
    #[arg(required = true)]
    pub artifacts: Vec<PathBuf>,
    /// Non-exportable KMS signing key reference (required unless `--ephemeral-dry-run`)
    #[arg(long)]
    pub key: Option<String>,
    /// Expected updater public key (inline, `@file`, `.pubkey`, `hanzo.json`, `tauri.conf.json`, or `src-tauri/` dir)
    #[arg(long)]
    pub expected_pubkey: Option<String>,
    /// Optional Tauri updater manifest (`latest.json`) to create or update atomically
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Release semantic version (used for KMS attestation and `latest.json`)
    #[arg(long)]
    pub version: Option<String>,
    /// Base download URL used when populating `latest.json` platform URLs
    #[arg(long)]
    pub base_url: Option<String>,
    /// Repository identifier (defaults to `$GITHUB_REPOSITORY`)
    #[arg(long)]
    pub repo_id: Option<String>,
    /// Immutable 40-hex or 64-hex Git commit SHA (defaults to `$GITHUB_SHA`)
    #[arg(long)]
    pub commit_sha: Option<String>,
    /// 64-hex provenance digest (computed deterministically if omitted)
    #[arg(long)]
    pub provenance_digest: Option<String>,
    /// Workflow reference (defaults to `$GITHUB_WORKFLOW_REF`)
    #[arg(long)]
    pub workflow_ref: Option<String>,
    /// Immutable workflow commit SHA
    #[arg(long)]
    pub workflow_sha: Option<String>,
    /// Explicit local IAM account (`owner/name`, e.g. `admin/a`) whose bearer token authenticates KMS requests (decoupled from `--as <ORG>` / `X-Org-Id`)
    #[arg(long, value_name = "OWNER/NAME")]
    pub account: Option<String>,
    /// OIDC audience requested from GitHub Actions
    #[arg(long)]
    pub oidc_audience: Option<String>,
    /// Override KMS API base URL
    #[arg(long)]
    pub kms_url: Option<String>,
    /// Override IAM base URL
    #[arg(long)]
    pub iam_url: Option<String>,
    /// Use ephemeral in-memory keypair with zero KMS calls
    #[arg(long)]
    pub ephemeral_dry_run: bool,
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DryRunSignArgs {
    /// Artifacts to sign with an ephemeral in-memory minisign keypair (ZERO KMS calls)
    #[arg(required = true)]
    pub artifacts: Vec<PathBuf>,
    /// Optional file path to write the ephemeral Tauri base64 minisign public key
    #[arg(long)]
    pub out_pubkey: Option<PathBuf>,
    /// Optional file path to write a Tauri updater override JSON (`{"plugins":{"updater":{"pubkey":"..."}}}`)
    #[arg(long)]
    pub updater_conf: Option<PathBuf>,
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ExtractPubkeyArgs {
    /// Path to a directory (checks `hanzo.json` first, falls back to `tauri.conf.json`) or an explicit config/key file
    #[arg(default_value = ".")]
    pub source: PathBuf,
    /// Optional output path (writes to stdout if omitted)
    #[arg(long, short = 'o')]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PinCheckOutput {
    pub valid: bool,
    pub sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChecksumEntry {
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChecksumsOutput {
    pub mode: &'static str,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    pub entries: Vec<ChecksumEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DryRunSignOutput {
    pub ephemeral_dry_run: bool,
    pub key_id: String,
    pub public_key: String,
    pub minisign_public_key: String,
    pub signed: Vec<SignOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_pubkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updater_conf: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignUpdaterOutput {
    pub signed: Vec<SignOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    pub platforms: Vec<String>,
}

pub async fn run(config: &Config, command: ReleaseCommands) -> Result<()> {
    match command {
        ReleaseCommands::PinCheck(args) => {
            let out = pin_check(&args)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Pin check passed: {}", out.sha);
                if let Some(ref v) = out.version {
                    println!("  version : {v}");
                }
                if let Some(ref t) = out.tag {
                    println!("  tag     : {t}");
                }
                if let Some(ref h) = out.repo_head {
                    println!("  head    : {h}");
                }
            }
            Ok(())
        }
        ReleaseCommands::Checksums(args) => {
            let out = run_checksums(&args)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if out.mode == "verify" {
                println!(
                    "Verified {} SHA-256 checksum(s) against {}",
                    out.count,
                    out.manifest.as_deref().unwrap_or("manifest")
                );
            } else if let Some(ref path) = out.manifest {
                println!("Wrote {} SHA-256 checksum(s) to {path}", out.count);
            } else {
                for entry in &out.entries {
                    println!("{}  {}", entry.sha256, entry.file);
                }
            }
            Ok(())
        }
        ReleaseCommands::SignUpdater(args) => {
            let out = sign_updater(config, &args).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Signed {} updater artifact(s)", out.signed.len());
                for item in &out.signed {
                    println!("  {} -> {}", item.artifact, item.signature_path);
                }
                if let Some(ref m) = out.manifest {
                    println!("Updated manifest {m} ({})", out.platforms.join(", "));
                }
            }
            Ok(())
        }
        ReleaseCommands::DryRunSign(args) => {
            let out = dry_run_sign(&args)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Dry-run signed {} artifact(s) with ephemeral key {} (0 KMS/network calls)",
                    out.signed.len(),
                    out.key_id
                );
                for item in &out.signed {
                    println!("  {} -> {}", item.artifact, item.signature_path);
                }
            }
            Ok(())
        }
        ReleaseCommands::ExtractPubkey(args) => {
            let pk = extract_pubkey(&args)?;
            if args.out.is_none() {
                println!("{pk}");
            }
            Ok(())
        }
    }
}

/// Extract and validate an updater minisign public key from `hanzo.json`
/// (checked first across `hanzo.json`, `src-tauri/hanzo.json`,
/// `desktop/src-tauri/hanzo.json`, with `tauri.conf.json` fallback) or an
/// explicit config/key file, optionally writing it atomically to `args.out`.
pub fn extract_pubkey(args: &ExtractPubkeyArgs) -> Result<String> {
    let pk = minisign::resolve_pubkey_input(&args.source.display().to_string())?;
    minisign::parse_minisign_public_key(&pk)
        .context("extracted updater pubkey is not a valid minisign public key")?;
    if let Some(ref out_path) = args.out {
        minisign::write_file_atomic(out_path, format!("{pk}\n").as_bytes())?;
    }
    Ok(pk)
}

/// Strictly validate an immutable 40-char lowercase hexadecimal commit SHA.
pub fn validate_immutable_sha40(raw: &str) -> Result<String> {
    if raw.len() != 40 || !raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!(
            "invalid commit SHA `{raw}`: production releases require an explicit immutable 40-char lowercase hexadecimal commit SHA ([0-9a-f]{{40}}); mutable branches, tags, uppercase, and short SHAs are forbidden"
        );
    }
    Ok(raw.to_string())
}

/// Validate strict semver (`X.Y.Z` or `X.Y.Z-prerelease`).
pub fn validate_semver(raw: &str) -> Result<String> {
    let v = raw.strip_prefix('v').unwrap_or(raw);
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("invalid semver version `{raw}`");
    }
    if let Some(p) = pre {
        if p.is_empty()
            || !p
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            bail!("invalid semver prerelease `{raw}`");
        }
    }
    Ok(v.to_string())
}

pub fn pin_check(args: &PinCheckArgs) -> Result<PinCheckOutput> {
    let sha = validate_immutable_sha40(&args.sha)?;
    let version = args.version.as_deref().map(validate_semver).transpose()?;

    if let (Some(ref ver), Some(ref tag)) = (&version, &args.tag) {
        let ok = tag == &format!("v{ver}") || tag == &format!("desktop-v{ver}");
        if !ok {
            bail!("tag `{tag}` does not match version `{ver}` (expected `v{ver}` or `desktop-v{ver}`)");
        }
    }

    let mut repo_head = None;
    if let Some(ref repo_dir) = args.repo_dir {
        if !repo_dir.is_dir() {
            bail!("repository directory not found: {}", repo_dir.display());
        }
        let head = git_stdout(repo_dir, &["rev-parse", "--verify", "HEAD"])?;
        if head != sha {
            bail!(
                "checked-out HEAD `{head}` in {} does not match pinned SHA `{sha}`",
                repo_dir.display()
            );
        }
        repo_head = Some(head);

        if let Some(ref tag) = args.tag {
            if let Ok(tag_sha) = git_stdout(repo_dir, &["rev-list", "-n", "1", tag]) {
                if tag_sha != sha {
                    bail!("git tag `{tag}` points to `{tag_sha}`, expected pinned SHA `{sha}`");
                }
            }
        }
    }

    if let Some(ref ver) = version {
        let vf = args.version_file.clone().or_else(|| {
            args.repo_dir.as_ref().and_then(|d| {
                for candidate in ["desktop/package.json", "package.json", "Cargo.toml"] {
                    let p = d.join(candidate);
                    if p.is_file() {
                        return Some(p);
                    }
                }
                None
            })
        });
        if let Some(vf) = vf {
            let declared = read_declared_version(&vf)?;
            if declared != *ver {
                bail!(
                    "{} declares version `{declared}`, expected `{ver}` (pinned SHA {sha})",
                    vf.display()
                );
            }
        }
    }

    Ok(PinCheckOutput {
        valid: true,
        sha,
        repo_head,
        version,
        tag: args.tag.clone(),
    })
}

fn git_stdout(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .output()
        .with_context(|| format!("failed executing git {:?}", args))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn read_declared_version(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed reading version file {}", path.display()))?;
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        let val: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        return val
            .get("version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .with_context(|| format!("missing string `version` in {}", path.display()));
    }
    if path.file_name().and_then(|n| n.to_str()) == Some("Cargo.toml") {
        let val: toml::Value =
            toml::from_str(&text).with_context(|| format!("invalid TOML in {}", path.display()))?;
        return val
            .get("package")
            .and_then(|p| p.get("version"))
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .with_context(|| format!("missing [package].version in {}", path.display()));
    }
    bail!("unsupported version file format: {}", path.display())
}

fn is_checksum_manifest_name(name: &str) -> bool {
    name == "SHA256SUMS" || name.starts_with("SHA256SUMS.")
}

pub fn run_checksums(args: &ChecksumsArgs) -> Result<ChecksumsOutput> {
    if let Some(ref manifest_path) = args.verify {
        return verify_checksums_manifest(manifest_path, &args.files, args.strict_dir.as_deref());
    }

    if args.files.is_empty() {
        bail!("provide at least one file or directory to hash (or use --verify <SHA256SUMS>)");
    }

    let mut targets: Vec<(String, PathBuf)> = Vec::new();
    for input in &args.files {
        if input.is_dir() {
            for entry in std::fs::read_dir(input)
                .with_context(|| format!("failed listing directory {}", input.display()))?
            {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if is_checksum_manifest_name(&name) {
                    continue;
                }
                targets.push((name, path));
            }
        } else if input.is_file() {
            let name = input
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .with_context(|| format!("invalid file path {}", input.display()))?;
            targets.push((name, input.clone()));
        } else {
            bail!("file or directory not found: {}", input.display());
        }
    }

    if targets.is_empty() {
        bail!("no files found to hash");
    }

    // Sort deterministically by filename in byte (LC_ALL=C) order.
    targets.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut entries = Vec::with_capacity(targets.len());
    let mut rendered = String::new();
    for (name, path) in targets {
        let sha = minisign::sha256_file_hex(&path)?;
        rendered.push_str(&format!("{sha}  {name}\n"));
        entries.push(ChecksumEntry {
            file: name,
            sha256: sha,
        });
    }

    if let Some(ref out_path) = args.out {
        minisign::write_file_atomic(out_path, rendered.as_bytes())?;
    }

    Ok(ChecksumsOutput {
        mode: "generate",
        count: entries.len(),
        manifest: args.out.as_ref().map(|p| p.display().to_string()),
        entries,
    })
}

fn verify_checksums_manifest(
    manifest_path: &Path,
    files_or_dirs: &[PathBuf],
    strict_dir: Option<&Path>,
) -> Result<ChecksumsOutput> {
    if !manifest_path.is_file() {
        bail!("checksum manifest not found: {}", manifest_path.display());
    }
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("failed reading manifest {}", manifest_path.display()))?;

    let base_dir: PathBuf = if let Some(d) = strict_dir {
        d.to_path_buf()
    } else if files_or_dirs.len() == 1 && files_or_dirs[0].is_dir() {
        files_or_dirs[0].clone()
    } else {
        manifest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    };

    let explicit_map: BTreeMap<String, PathBuf> = files_or_dirs
        .iter()
        .filter(|p| p.is_file())
        .filter_map(|p| {
            p.file_name()
                .map(|n| (n.to_string_lossy().to_string(), p.clone()))
        })
        .collect();

    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();

    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((expected_hash, name)) = line.split_once("  ") else {
            bail!(
                "malformed checksum line {} in {}: expected `<64-hex>  <filename>`",
                idx + 1,
                manifest_path.display()
            );
        };
        if expected_hash.len() != 64
            || !expected_hash
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            bail!(
                "malformed SHA-256 digest on line {} in {}",
                idx + 1,
                manifest_path.display()
            );
        }
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == ".."
            || name == "."
        {
            bail!(
                "unsafe filename `{name}` on line {} in {}",
                idx + 1,
                manifest_path.display()
            );
        }

        let target_path = explicit_map
            .get(name)
            .cloned()
            .unwrap_or_else(|| base_dir.join(name));
        if !target_path.is_file() {
            bail!("manifest lists missing file: {}", target_path.display());
        }
        let actual_hash = minisign::sha256_file_hex(&target_path)?;
        if actual_hash != expected_hash {
            bail!("SHA-256 mismatch for `{name}` (expected {expected_hash}, got {actual_hash})");
        }
        seen.insert(name.to_string());
        entries.push(ChecksumEntry {
            file: name.to_string(),
            sha256: actual_hash,
        });
    }

    if entries.is_empty() {
        bail!(
            "checksum manifest {} contained zero entries",
            manifest_path.display()
        );
    }

    // Strict directory check: reject any unhashed regular file smuggled into the directory.
    let enforce_dir = strict_dir.or_else(|| {
        (files_or_dirs.len() == 1 && files_or_dirs[0].is_dir())
            .then_some(files_or_dirs[0].as_path())
    });
    if let Some(dir) = enforce_dir {
        if !dir.is_dir() {
            bail!("directory not found: {}", dir.display());
        }
        for entry in std::fs::read_dir(dir)
            .with_context(|| format!("failed reading directory {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            if is_checksum_manifest_name(&fname) {
                continue;
            }
            if !seen.contains(&fname) {
                bail!(
                    "unhashed file present in {}: `{fname}` (strict manifest verification failed)",
                    dir.display()
                );
            }
        }
    }

    Ok(ChecksumsOutput {
        mode: "verify",
        count: entries.len(),
        manifest: Some(manifest_path.display().to_string()),
        entries,
    })
}

pub async fn sign_updater(config: &Config, args: &SignUpdaterArgs) -> Result<SignUpdaterOutput> {
    if args.artifacts.is_empty() {
        bail!("at least one updater artifact is required");
    }

    let mut signed = Vec::with_capacity(args.artifacts.len());
    for artifact in &args.artifacts {
        let sign_args = KmsSignArgs {
            artifact: artifact.clone(),
            key: args.key.clone(),
            algorithm: "ed25519-minisign".to_string(),
            mode: Some("digest".to_string()),
            out: None,
            repo_id: args.repo_id.clone(),
            commit_sha: args.commit_sha.clone(),
            provenance_digest: args.provenance_digest.clone(),
            release_version: args.version.clone(),
            workflow_ref: args.workflow_ref.clone(),
            workflow_sha: args.workflow_sha.clone(),
            approval_id: None,
            expected_pubkey: args.expected_pubkey.clone(),
            ephemeral_dry_run: args.ephemeral_dry_run,
            account: args.account.clone(),
            oidc_audience: args.oidc_audience.clone(),
            kms_url: args.kms_url.clone(),
            iam_url: args.iam_url.clone(),
            json: args.json,
        };
        let receipt = kms::sign_artifact(config, &sign_args).await?;
        signed.push(receipt);
    }

    let mut platform_keys = Vec::new();
    if let Some(ref manifest_path) = args.manifest {
        platform_keys = update_tauri_manifest(
            manifest_path,
            &signed,
            args.version.as_deref(),
            args.base_url.as_deref(),
        )?;
    }

    Ok(SignUpdaterOutput {
        signed,
        manifest: args.manifest.as_ref().map(|p| p.display().to_string()),
        platforms: platform_keys,
    })
}

fn update_tauri_manifest(
    manifest_path: &Path,
    signed: &[SignOutput],
    version: Option<&str>,
    base_url: Option<&str>,
) -> Result<Vec<String>> {
    let mut doc: serde_json::Value = if manifest_path.is_file() {
        let raw = std::fs::read_to_string(manifest_path)
            .with_context(|| format!("failed reading manifest {}", manifest_path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in manifest {}", manifest_path.display()))?
    } else {
        let ver = version.unwrap_or("0.0.0");
        serde_json::json!({
            "version": ver,
            "notes": format!("Release {ver}"),
            "pub_date": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "platforms": {}
        })
    };

    if let Some(ver) = version {
        doc["version"] = serde_json::Value::String(ver.to_string());
    }
    if doc
        .get("platforms")
        .and_then(serde_json::Value::as_object)
        .is_none()
    {
        doc["platforms"] = serde_json::json!({});
    }
    let platforms = doc["platforms"]
        .as_object_mut()
        .context("manifest `platforms` must be a JSON object")?;

    let trimmed_base = base_url.map(|u| u.trim_end_matches('/'));
    for item in signed {
        let artifact_path = Path::new(&item.artifact);
        let fname = artifact_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&item.artifact);
        let url = match trimmed_base {
            Some(base) => format!("{base}/{fname}"),
            None => fname.to_string(),
        };
        let sig_clean = item.signature.trim().replace('\n', "");
        for key in infer_tauri_platform_keys(fname) {
            platforms.insert(
                key.to_string(),
                serde_json::json!({
                    "signature": sig_clean,
                    "url": url,
                }),
            );
        }
    }

    let keys: Vec<String> = platforms.keys().cloned().collect();
    let pretty = serde_json::to_string_pretty(&doc)?;
    minisign::write_file_atomic(manifest_path, format!("{pretty}\n").as_bytes())?;
    Ok(keys)
}

fn infer_tauri_platform_keys(filename: &str) -> Vec<&'static str> {
    if filename.ends_with("universal.app.tar.gz") {
        vec![
            "darwin-aarch64",
            "darwin-x86_64",
            "darwin-aarch64-app",
            "darwin-x86_64-app",
        ]
    } else if filename.ends_with("aarch64.app.tar.gz") {
        vec!["darwin-aarch64", "darwin-aarch64-app"]
    } else if filename.ends_with("x64.app.tar.gz") || filename.ends_with("x86_64.app.tar.gz") {
        vec!["darwin-x86_64", "darwin-x86_64-app"]
    } else if filename.ends_with("amd64.AppImage") || filename.ends_with("x86_64.AppImage") {
        vec!["linux-x86_64", "linux-x86_64-appimage"]
    } else if filename.ends_with("arm64.AppImage") || filename.ends_with("aarch64.AppImage") {
        vec!["linux-aarch64", "linux-aarch64-appimage"]
    } else if filename.ends_with("amd64.deb") {
        vec!["linux-x86_64-deb"]
    } else if filename.ends_with("arm64.deb") {
        vec!["linux-aarch64-deb"]
    } else if filename.ends_with("x86_64.rpm") {
        vec!["linux-x86_64-rpm"]
    } else if filename.ends_with("aarch64.rpm") {
        vec!["linux-aarch64-rpm"]
    } else if filename.ends_with("x64-setup.exe") || filename.ends_with("x86_64-setup.exe") {
        vec!["windows-x86_64", "windows-x86_64-nsis"]
    } else if filename.ends_with(".msi.zip") || filename.ends_with(".msi") {
        vec!["windows-x86_64-msi"]
    } else {
        vec!["generic"]
    }
}

/// Generate a single ephemeral in-memory minisign keypair and sign all artifacts
/// with ZERO KMS/network calls. Never reads KMS or signing env vars.
pub fn dry_run_sign(args: &DryRunSignArgs) -> Result<DryRunSignOutput> {
    if args.artifacts.is_empty() {
        bail!("at least one artifact is required for dry-run-sign");
    }
    let eph = minisign::EphemeralMinisignKey::generate()?;
    let ts = chrono::Utc::now().timestamp();
    let mut signed = Vec::with_capacity(args.artifacts.len());

    for artifact in &args.artifacts {
        if !artifact.is_file() {
            bail!("artifact not found: {}", artifact.display());
        }
        let digests = minisign::digest_file(artifact)?;
        let sha256_hex = digests.sha256_hex();
        let blake2b_hex = digests.blake2b512_hex();
        let fname = artifact
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let trusted_comment =
            format!("timestamp:{ts}\tfile:{fname}\tsha256:{sha256_hex}\tephemeral-dry-run:true");
        let (_raw_sig, tauri_sig) = eph.sign_prehashed(&digests.blake2b512, &trusted_comment)?;
        minisign::verify_minisign_file(eph.tauri_public_key(), &tauri_sig, artifact)
            .context("self-verification of ephemeral dry-run signature failed")?;
        let sig_path = kms::default_sig_path(artifact);
        minisign::write_file_atomic(&sig_path, format!("{tauri_sig}\n").as_bytes())?;
        signed.push(SignOutput {
            artifact: artifact.display().to_string(),
            signature_path: sig_path.display().to_string(),
            signature: tauri_sig,
            public_key: eph.tauri_public_key().to_string(),
            minisign_public_key: Some(eph.raw_public_key().to_string()),
            key_id: format!("ephemeral-{}", eph.key_id_hex()),
            key_version: 0,
            algorithm: "ed25519-minisign".to_string(),
            mode: "digest".to_string(),
            artifact_sha256: sha256_hex,
            artifact_blake2b512: blake2b_hex,
            ephemeral_dry_run: true,
            verified_offline: true,
            trusted_comment: Some(trusted_comment),
            audit_id: None,
        });
    }

    if let Some(ref pub_path) = args.out_pubkey {
        minisign::write_file_atomic(pub_path, format!("{}\n", eph.tauri_public_key()).as_bytes())?;
    }
    if let Some(ref conf_path) = args.updater_conf {
        let conf = serde_json::json!({
            "plugins": {
                "updater": {
                    "pubkey": eph.tauri_public_key()
                }
            }
        });
        minisign::write_file_atomic(
            conf_path,
            format!("{}\n", serde_json::to_string_pretty(&conf)?).as_bytes(),
        )?;
    }

    Ok(DryRunSignOutput {
        ephemeral_dry_run: true,
        key_id: eph.key_id_hex(),
        public_key: eph.tauri_public_key().to_string(),
        minisign_public_key: eph.raw_public_key().to_string(),
        signed,
        out_pubkey: args.out_pubkey.as_ref().map(|p| p.display().to_string()),
        updater_conf: args.updater_conf.as_ref().map(|p| p.display().to_string()),
    })
}
