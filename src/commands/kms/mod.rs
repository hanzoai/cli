//! Native Rust Hanzo KMS signing, verification, and non-exportable key management.
//!
//! Matches `hanzo.ai/cloud/apps/kms/sign_ops.go`, `hanzo.ai/kms/signer`, and
//! `hanzo.ai/iam/internal/oidc/workload.go` wire contracts byte-for-byte.

pub mod minisign;
pub mod oidc;

#[cfg(test)]
mod tests;

use crate::config::Config;
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

const PATH_SEGMENT_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

#[derive(Subcommand)]
pub enum KmsCommands {
    /// Sign an artifact via non-exportable Hanzo KMS signing (`POST /v1/kms/sign`) or `--ephemeral-dry-run`
    Sign(KmsSignArgs),
    /// Verify an artifact signature offline and optionally online via `POST /v1/kms/verify`
    Verify(KmsVerifyArgs),
    /// Inspect public signing key metadata or perform write-only sealed key import
    Keys {
        #[command(subcommand)]
        command: KmsKeysCommands,
    },
}

#[derive(Subcommand)]
pub enum KmsKeysCommands {
    /// Fetch public key metadata from `GET /v1/kms/keys/<keyRef>/public`
    Public(KmsKeysPublicArgs),
    /// Write-only SuperAdmin sealed key import via `POST /v1/kms/keys/import`
    Import(KmsKeysImportArgs),
}

#[derive(Args, Debug, Clone)]
pub struct KmsSignArgs {
    /// Path to the release artifact to sign
    pub artifact: PathBuf,
    /// Non-exportable signing key reference in KMS (required unless `--ephemeral-dry-run`)
    #[arg(long)]
    pub key: Option<String>,
    /// Signing algorithm (`ed25519-minisign`, `ed25519`, `ecdsa-p256`, `ecdsa-p384`, `ml-dsa-65`)
    #[arg(long, default_value = "ed25519-minisign")]
    pub algorithm: String,
    /// Signing mode (`digest` or `envelope`)
    #[arg(long)]
    pub mode: Option<String>,
    /// Output signature file path (defaults to `<artifact>.sig`)
    #[arg(long, short = 'o')]
    pub out: Option<PathBuf>,
    /// Repository identifier (e.g. `hanzoai/desktop`; defaults to `$GITHUB_REPOSITORY`)
    #[arg(long)]
    pub repo_id: Option<String>,
    /// Immutable 40-hex or 64-hex Git commit SHA (defaults to `$GITHUB_SHA`)
    #[arg(long)]
    pub commit_sha: Option<String>,
    /// 64-hex SHA-256 provenance digest (computed deterministically if omitted)
    #[arg(long)]
    pub provenance_digest: Option<String>,
    /// Semantic release version bound into the signature envelope/trusted comment
    #[arg(long)]
    pub release_version: Option<String>,
    /// Workflow reference (defaults to `$GITHUB_WORKFLOW_REF`)
    #[arg(long)]
    pub workflow_ref: Option<String>,
    /// Immutable 40-hex or 64-hex workflow commit SHA
    #[arg(long)]
    pub workflow_sha: Option<String>,
    /// Optional release approval ID
    #[arg(long)]
    pub approval_id: Option<String>,
    /// Expected public key (inline text, Tauri base64, `@file`, or path to `.pubkey`/`hanzo.json`/`tauri.conf.json`/dir)
    #[arg(long)]
    pub expected_pubkey: Option<String>,
    /// Generate an ephemeral in-memory Ed25519 minisign keypair with ZERO KMS/network calls
    #[arg(long)]
    pub ephemeral_dry_run: bool,
    /// Explicit local IAM account (`owner/name`, e.g. `admin/a`) whose bearer token authenticates KMS requests (decoupled from `--as <ORG>` / `X-Org-Id`)
    #[arg(long, value_name = "OWNER/NAME")]
    pub account: Option<String>,
    /// OIDC audience requested from GitHub Actions (defaults to IAM issuer URL)
    #[arg(long)]
    pub oidc_audience: Option<String>,
    /// Override KMS API base URL (defaults to active network API / `$HANZO_KMS_URL`)
    #[arg(long)]
    pub kms_url: Option<String>,
    /// Override IAM base URL for OIDC workload exchange (defaults to active network IAM / `$HANZO_IAM_URL`)
    #[arg(long)]
    pub iam_url: Option<String>,
    /// Output machine-readable JSON receipt
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KmsVerifyArgs {
    /// Path to the artifact to verify
    pub artifact: PathBuf,
    /// Path to signature file (defaults to `<artifact>.sig`)
    #[arg(long)]
    pub sig: Option<PathBuf>,
    /// Signing key reference in KMS (fetches public half from `GET /v1/kms/keys/<keyRef>/public`)
    #[arg(long)]
    pub key: Option<String>,
    /// Public key (inline text, Tauri base64, `@file`, or path to `.pubkey`/`hanzo.json`/`tauri.conf.json`/dir)
    #[arg(long)]
    pub pubkey: Option<String>,
    /// Also verify online via `POST /v1/kms/verify`
    #[arg(long)]
    pub online: bool,
    /// Expected signing algorithm (defaults to `ed25519-minisign` for offline verification)
    #[arg(long)]
    pub algorithm: Option<String>,
    /// Signing mode (`digest` or `envelope`) for online verification
    #[arg(long)]
    pub mode: Option<String>,
    /// Repository identifier (for envelope online verification)
    #[arg(long)]
    pub repo_id: Option<String>,
    /// Commit SHA (for envelope online verification)
    #[arg(long)]
    pub commit_sha: Option<String>,
    /// Provenance digest (for envelope online verification)
    #[arg(long)]
    pub provenance_digest: Option<String>,
    /// Release version (for envelope online verification)
    #[arg(long)]
    pub release_version: Option<String>,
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
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KmsKeysPublicArgs {
    /// Non-exportable signing key reference
    pub key_ref: String,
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
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KmsKeysImportArgs {
    /// Target non-exportable signing key reference in KMS
    #[arg(long)]
    pub key: String,
    /// Signing algorithm (`ed25519-minisign`, `ed25519`, `ecdsa-p256`, `ecdsa-p384`, `ml-dsa-65`)
    #[arg(long)]
    pub algorithm: String,
    /// Read private key material from stdin (write-only, never echoed)
    #[arg(long, conflicts_with = "from_file")]
    pub from_stdin: bool,
    /// Read private key material from a local file (write-only, never echoed)
    #[arg(long, conflicts_with = "from_stdin")]
    pub from_file: Option<PathBuf>,
    /// Environment variable name holding optional decryption passphrase for the imported key
    #[arg(long)]
    pub passphrase_env: Option<String>,
    /// Allowed workload caller subjects or repositories (repeatable)
    #[arg(long = "allowed-caller")]
    pub allowed_callers: Vec<String>,
    /// Allowed repository identifiers (repeatable)
    #[arg(long = "allowed-repo")]
    pub allowed_repos: Vec<String>,
    /// Allowed CI workflow references (repeatable)
    #[arg(long = "allowed-workflow")]
    pub allowed_workflows: Vec<String>,
    /// Allowed signing modes (`digest`, `envelope`; repeatable)
    #[arg(long = "allowed-mode")]
    pub allowed_modes: Vec<String>,
    /// Require a non-empty `approval_id` on every sign request
    #[arg(long)]
    pub require_approval: bool,
    /// Permit rotating an existing key of the same algorithm (`key_version + 1`)
    #[arg(long)]
    pub rotate: bool,
    /// Optional 16-hex minisign key ID when importing a raw Ed25519 seed
    #[arg(long)]
    pub minisign_key_id: Option<String>,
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
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KmsSignRequest {
    pub key_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub artifact_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_sha384: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_blake2b512: Option<String>,
    pub repo_id: String,
    pub commit_sha: String,
    pub provenance_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KmsSignReceipt {
    pub signature: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minisign_public_key: Option<String>,
    pub key_id: String,
    pub key_version: u32,
    pub algorithm: String,
    pub mode: String,
    pub artifact_sha256: String,
    pub commit_sha: String,
    pub provenance_digest: String,
    pub repo_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default)]
    pub caller_sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_comment: Option<String>,
    #[serde(default)]
    pub signed_at: String,
    #[serde(default)]
    pub audit_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KmsPublicKeyResponse {
    pub key_id: String,
    pub key_version: u32,
    pub algorithm: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minisign_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minisign_public_key: Option<String>,
    #[serde(default)]
    pub non_exportable: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_callers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_workflows: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_modes: Vec<String>,
    #[serde(default)]
    pub require_approval: bool,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KmsVerifyRequest {
    pub key_ref: String,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub artifact_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_sha384: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_blake2b512: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KmsVerifyResponse {
    pub valid: bool,
    pub key_id: String,
    pub key_version: u32,
    pub algorithm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct KmsImportKeyRequest<'a> {
    key_id: &'a str,
    algorithm: &'a str,
    private_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    passphrase: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minisign_key_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    allowed_callers: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    allowed_repos: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    allowed_workflows: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    allowed_modes: &'a Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    require_approval: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    rotate: bool,
}

/// Output summary emitted by `hanzo kms sign` (never contains private material).
#[derive(Debug, Clone, Serialize)]
pub struct SignOutput {
    pub artifact: String,
    pub signature_path: String,
    pub signature: String,
    pub public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minisign_public_key: Option<String>,
    pub key_id: String,
    pub key_version: u32,
    pub algorithm: String,
    pub mode: String,
    pub artifact_sha256: String,
    pub artifact_blake2b512: String,
    pub ephemeral_dry_run: bool,
    pub verified_offline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_id: Option<String>,
}

/// Output summary emitted by `hanzo kms verify`.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyOutput {
    pub valid: bool,
    pub artifact: String,
    pub signature_path: String,
    pub artifact_sha256: String,
    pub algorithm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_comment: Option<String>,
    pub verified_offline: bool,
    pub verified_online: bool,
}

pub async fn run(config: &Config, command: KmsCommands) -> Result<()> {
    match command {
        KmsCommands::Sign(args) => {
            let out = sign_artifact(config, &args).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Signed {}", out.artifact);
                println!("  signature : {}", out.signature_path);
                println!("  key       : {} (v{})", out.key_id, out.key_version);
                println!("  algorithm : {} ({})", out.algorithm, out.mode);
                println!("  sha256    : {}", out.artifact_sha256);
                if let Some(ref audit) = out.audit_id {
                    println!("  audit_id  : {audit}");
                }
                if out.ephemeral_dry_run {
                    println!("  mode_note : ephemeral-dry-run (0 KMS/network calls)");
                }
            }
            Ok(())
        }
        KmsCommands::Verify(args) => {
            let out = verify_artifact(config, &args).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Verified {}", out.artifact);
                println!("  signature : {}", out.signature_path);
                println!("  algorithm : {}", out.algorithm);
                println!("  sha256    : {}", out.artifact_sha256);
                if let Some(ref kid) = out.key_id {
                    println!("  key_id    : {kid}");
                }
                if let Some(ref tc) = out.trusted_comment {
                    println!("  comment   : {tc}");
                }
                println!(
                    "  checks    : offline={} online={}",
                    out.verified_offline, out.verified_online
                );
            }
            Ok(())
        }
        KmsCommands::Keys { command } => match command {
            KmsKeysCommands::Public(args) => {
                let info = fetch_public_key_cmd(config, &args).await?;
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&info)?);
                } else {
                    println!("Key {} (v{})", info.key_id, info.key_version);
                    println!("  algorithm      : {}", info.algorithm);
                    println!("  non_exportable : {}", info.non_exportable);
                    if let Some(ref mkid) = info.minisign_key_id {
                        println!("  minisign_id    : {mkid}");
                    }
                    println!("  public_key     : {}", info.public_key);
                }
                Ok(())
            }
            KmsKeysCommands::Import(args) => {
                let info = import_key_cmd(config, &args).await?;
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&info)?);
                } else {
                    println!(
                        "Imported sealed non-exportable key {} (v{})",
                        info.key_id, info.key_version
                    );
                    println!("  algorithm      : {}", info.algorithm);
                    println!("  non_exportable : {}", info.non_exportable);
                    if let Some(ref fp) = info.fingerprint {
                        println!("  fingerprint    : {fp}");
                    }
                    println!("  public_key     : {}", info.public_key);
                }
                Ok(())
            }
        },
    }
}

pub fn default_sig_path(artifact: &Path) -> PathBuf {
    let mut os = artifact.as_os_str().to_os_string();
    os.push(".sig");
    PathBuf::from(os)
}

pub fn normalize_algorithm(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ed25519-minisign" | "tauri-minisign" => Ok("ed25519-minisign"),
        "ed25519" => Ok("ed25519"),
        "ecdsa-p256" | "p256" | "es256" => Ok("ecdsa-p256"),
        "ecdsa-p384" | "p384" | "es384" => Ok("ecdsa-p384"),
        "ml-dsa-65" | "mldsa65" => Ok("ml-dsa-65"),
        other => bail!(
            "unsupported signing algorithm `{other}` (supported: ed25519-minisign, ed25519, ecdsa-p256, ecdsa-p384, ml-dsa-65)"
        ),
    }
}

pub fn normalize_mode(raw: Option<&str>, alg: &str) -> Result<&'static str> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            if alg == "ed25519-minisign" {
                Ok("digest")
            } else {
                Ok("envelope")
            }
        }
        Some(m) => match m.to_ascii_lowercase().as_str() {
            "digest" => Ok("digest"),
            "envelope" => {
                if alg == "ed25519-minisign" {
                    Ok("digest")
                } else {
                    Ok("envelope")
                }
            }
            other => bail!("unsupported sign mode `{other}` (want `digest` or `envelope`)"),
        },
    }
}

pub fn validate_key_ref(key_ref: &str) -> Result<String> {
    let s = key_ref.trim();
    if s.is_empty()
        || s.len() > 253
        || s.starts_with('/')
        || s.ends_with('/')
        || s.contains("..")
        || s.chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        bail!("invalid key_ref `{key_ref}`");
    }
    Ok(s.to_string())
}

/// Validate an immutable 40-char (SHA-1) or 64-char (SHA-256) hexadecimal commit SHA.
pub fn validate_commit_sha(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.len() != 40 && s.len() != 64 {
        bail!(
            "invalid commit_sha `{raw}`: must be an immutable 40-hex or 64-hex commit digest (tags/branches/short SHAs rejected)"
        );
    }
    let decoded = minisign::hex_decode(s).context("commit_sha must be valid hexadecimal")?;
    Ok(minisign::hex_encode(&decoded))
}

pub fn validate_sha256_hex(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    let s = s.strip_prefix("sha256:").unwrap_or(s);
    if s.len() != 64 {
        bail!("invalid {field}: expected 64 hex chars (32 bytes)");
    }
    let decoded = minisign::hex_decode(s).with_context(|| format!("{field} must be valid hex"))?;
    Ok(minisign::hex_encode(&decoded))
}

/// Deterministic fallback provenance digest when caller did not pass `--provenance-digest`.
pub fn compute_provenance_digest(
    artifact_sha256: &str,
    repo_id: &str,
    commit_sha: &str,
    release_version: Option<&str>,
    workflow_ref: Option<&str>,
    workflow_sha: Option<&str>,
) -> String {
    let payload = serde_json::json!({
        "domain": "hanzo.cli.provenance.v1",
        "artifact_sha256": artifact_sha256,
        "repo_id": repo_id,
        "commit_sha": commit_sha,
        "release_version": release_version.unwrap_or(""),
        "workflow_ref": workflow_ref.unwrap_or(""),
        "workflow_sha": workflow_sha.unwrap_or(""),
    });
    let sum = Sha256::digest(payload.to_string().as_bytes());
    minisign::hex_encode(&sum)
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("hanzo-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed constructing HTTP client")
}

/// Attach `Authorization: Bearer` and optional `X-Org-Id` selection header to a KMS HTTP request.
fn apply_kms_auth(
    req: reqwest::RequestBuilder,
    bearer_token: &Zeroizing<String>,
    target_org: Option<&str>,
) -> Result<reqwest::RequestBuilder> {
    let mut req = req.bearer_auth(bearer_token.as_str());
    if let Some(org) = target_org.map(str::trim).filter(|s| !s.is_empty()) {
        let val = reqwest::header::HeaderValue::from_str(org)
            .with_context(|| format!("invalid X-Org-Id header value `{org}`"))?;
        req = req.header("X-Org-Id", val);
    }
    Ok(req)
}

/// Sign an artifact either via `--ephemeral-dry-run` (zero network/KMS calls) or
/// remotely via `POST /v1/kms/sign`, verifying against `GET /v1/kms/keys/<keyRef>/public`
/// and optional `--expected-pubkey` before atomically writing `.sig`.
pub async fn sign_artifact(config: &Config, args: &KmsSignArgs) -> Result<SignOutput> {
    if !args.artifact.is_file() {
        bail!("artifact not found: {}", args.artifact.display());
    }
    let alg = normalize_algorithm(&args.algorithm)?;
    let mode = normalize_mode(args.mode.as_deref(), alg)?;
    let sig_path = args
        .out
        .clone()
        .unwrap_or_else(|| default_sig_path(&args.artifact));
    let digests = minisign::digest_file(&args.artifact)?;
    let sha256_hex = digests.sha256_hex();
    let blake2b_hex = digests.blake2b512_hex();

    if args.ephemeral_dry_run {
        if alg != "ed25519-minisign" {
            bail!("--ephemeral-dry-run currently supports only `ed25519-minisign`");
        }
        let eph = minisign::EphemeralMinisignKey::generate()?;
        let fname = args
            .artifact
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let ts = chrono::Utc::now().timestamp();
        let trusted_comment =
            format!("timestamp:{ts}\tfile:{fname}\tsha256:{sha256_hex}\tephemeral-dry-run:true");
        let (_raw_sig, tauri_sig) = eph.sign_prehashed(&digests.blake2b512, &trusted_comment)?;
        minisign::verify_minisign_file(eph.tauri_public_key(), &tauri_sig, &args.artifact)
            .context("self-verification of ephemeral dry-run signature failed")?;
        minisign::write_file_atomic(&sig_path, format!("{tauri_sig}\n").as_bytes())?;
        return Ok(SignOutput {
            artifact: args.artifact.display().to_string(),
            signature_path: sig_path.display().to_string(),
            signature: tauri_sig,
            public_key: eph.tauri_public_key().to_string(),
            minisign_public_key: Some(eph.raw_public_key().to_string()),
            key_id: format!("ephemeral-{}", eph.key_id_hex()),
            key_version: 0,
            algorithm: alg.to_string(),
            mode: "digest".to_string(),
            artifact_sha256: sha256_hex,
            artifact_blake2b512: blake2b_hex,
            ephemeral_dry_run: true,
            verified_offline: true,
            trusted_comment: Some(trusted_comment),
            audit_id: None,
        });
    }

    let key_ref =
        validate_key_ref(args.key.as_deref().context(
            "--key <keyRef> is required (or pass --ephemeral-dry-run for local dry runs)",
        )?)?;

    let repo_id = args
        .repo_id
        .clone()
        .or_else(|| std::env::var("GITHUB_REPOSITORY").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .context(
            "--repo-id <owner/repo> is required (or set GITHUB_REPOSITORY) for attestation-bound KMS signing",
        )?;

    let commit_raw = args
        .commit_sha
        .clone()
        .or_else(|| std::env::var("GITHUB_SHA").ok())
        .context(
            "--commit-sha <40-or-64-hex> is required (or set GITHUB_SHA) for attestation-bound KMS signing",
        )?;
    let commit_sha = validate_commit_sha(&commit_raw)?;

    let workflow_ref = args
        .workflow_ref
        .clone()
        .or_else(|| std::env::var("GITHUB_WORKFLOW_REF").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let workflow_sha = match args.workflow_sha.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(validate_commit_sha(raw)?),
        _ => None,
    };

    let provenance_digest = match args.provenance_digest.as_deref() {
        Some(raw) if !raw.trim().is_empty() => validate_sha256_hex(raw, "provenance_digest")?,
        _ => compute_provenance_digest(
            &sha256_hex,
            &repo_id,
            &commit_sha,
            args.release_version.as_deref(),
            workflow_ref.as_deref(),
            workflow_sha.as_deref(),
        ),
    };

    let expected_pubkey = match args.expected_pubkey.as_deref() {
        Some(raw) => Some(minisign::resolve_pubkey_input(raw)?),
        None => None,
    };

    let http = build_http_client()?;
    let bearer = oidc::acquire_bearer_token(
        &http,
        config,
        args.iam_url.as_deref(),
        args.oidc_audience.as_deref(),
        args.account.as_deref(),
    )
    .await?;
    let target_org = oidc::resolve_target_org(config);
    let kms_base = oidc::resolve_kms_url(config, args.kms_url.as_deref());

    // Fetch public key metadata first so we fail closed before signing if --expected-pubkey mismatches.
    let key_info = fetch_public_key(
        &http,
        &kms_base,
        &bearer.token,
        target_org.as_deref(),
        &key_ref,
    )
    .await?;
    if key_info.disabled {
        bail!("KMS signing key `{key_ref}` is disabled");
    }
    if let Some(ref exp) = expected_pubkey {
        verify_pubkey_matches(&key_info.algorithm, &key_info.public_key, exp)?;
    }

    let req_body = KmsSignRequest {
        key_ref: key_ref.clone(),
        algorithm: Some(alg.to_string()),
        mode: Some(mode.to_string()),
        artifact_sha256: sha256_hex.clone(),
        artifact_sha384: if alg == "ecdsa-p384" {
            Some(digests.sha384_hex())
        } else {
            None
        },
        artifact_blake2b512: if alg == "ed25519-minisign" {
            Some(blake2b_hex.clone())
        } else {
            None
        },
        repo_id,
        commit_sha,
        provenance_digest,
        release_version: args.release_version.clone(),
        approval_id: args.approval_id.clone(),
        workflow_ref,
        workflow_sha,
    };

    let sign_url = format!("{kms_base}/v1/kms/sign");
    let resp = apply_kms_auth(http.post(&sign_url), &bearer.token, target_org.as_deref())?
        .json(&req_body)
        .send()
        .await
        .with_context(|| format!("POST {sign_url} failed"))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!(
            "POST /v1/kms/sign -> {}: {}",
            status.as_u16(),
            oidc::sanitize_error_detail(&body)
        );
    }

    let receipt: KmsSignReceipt = resp
        .json()
        .await
        .context("failed parsing KMS SignReceipt JSON")?;

    // Verify receipt public key agrees with GET /v1/kms/keys/<keyRef>/public AND --expected-pubkey.
    verify_pubkey_matches(
        &receipt.algorithm,
        &receipt.public_key,
        &key_info.public_key,
    )
    .context("KMS sign receipt public key disagreed with /v1/kms/keys/<keyRef>/public")?;
    if let Some(ref exp) = expected_pubkey {
        verify_pubkey_matches(&receipt.algorithm, &receipt.public_key, exp)
            .context("KMS sign receipt public key disagreed with --expected-pubkey")?;
    }

    // Verify cryptographic signature offline before writing `.sig` to disk!
    let verified_offline = if receipt.algorithm == "ed25519-minisign" {
        minisign::verify_minisign_file(&key_info.public_key, &receipt.signature, &args.artifact)
            .context("offline minisign verification of KMS signature failed")?;
        true
    } else if receipt.mode == "digest"
        && matches!(
            receipt.algorithm.as_str(),
            "ed25519" | "ecdsa-p256" | "ecdsa-p384"
        )
    {
        minisign::verify_digest_signature(
            &receipt.algorithm,
            &key_info.public_key,
            &receipt.signature,
            &args.artifact,
        )
        .context("offline digest verification of KMS signature failed")?;
        true
    } else {
        false
    };

    minisign::write_file_atomic(
        &sig_path,
        format!("{}\n", receipt.signature.trim()).as_bytes(),
    )?;

    Ok(SignOutput {
        artifact: args.artifact.display().to_string(),
        signature_path: sig_path.display().to_string(),
        signature: receipt.signature,
        public_key: receipt.public_key,
        minisign_public_key: receipt.minisign_public_key,
        key_id: receipt.key_id,
        key_version: receipt.key_version,
        algorithm: receipt.algorithm,
        mode: receipt.mode,
        artifact_sha256: sha256_hex,
        artifact_blake2b512: blake2b_hex,
        ephemeral_dry_run: false,
        verified_offline,
        trusted_comment: receipt.trusted_comment,
        audit_id: if receipt.audit_id.is_empty() {
            None
        } else {
            Some(receipt.audit_id)
        },
    })
}

/// Verify an artifact signature offline and optionally online via `POST /v1/kms/verify`.
pub async fn verify_artifact(config: &Config, args: &KmsVerifyArgs) -> Result<VerifyOutput> {
    if !args.artifact.is_file() {
        bail!("artifact not found: {}", args.artifact.display());
    }
    let sig_path = args
        .sig
        .clone()
        .unwrap_or_else(|| default_sig_path(&args.artifact));
    if !sig_path.is_file() {
        bail!("signature file not found: {}", sig_path.display());
    }
    let sig_text = std::fs::read_to_string(&sig_path)
        .with_context(|| format!("failed reading signature file {}", sig_path.display()))?;
    let sig_trimmed = sig_text.trim().to_string();
    if sig_trimmed.is_empty() {
        bail!("signature file {} is empty", sig_path.display());
    }

    if args.key.is_none() && args.pubkey.is_none() {
        bail!("either --key <keyRef> or --pubkey <pubkey> is required");
    }
    if args.online && args.key.is_none() {
        bail!("--online verification requires --key <keyRef>");
    }

    let digests = minisign::digest_file(&args.artifact)?;
    let sha256_hex = digests.sha256_hex();

    let mut resolved_pubkey = match args.pubkey.as_deref() {
        Some(raw) => Some(minisign::resolve_pubkey_input(raw)?),
        None => None,
    };
    let mut resolved_alg = args
        .algorithm
        .as_deref()
        .map(normalize_algorithm)
        .transpose()?
        .map(str::to_string);
    let mut resolved_key_id = args.key.clone();

    let mut online_verified = false;
    let mut trusted_comment: Option<String> = None;

    if let Some(ref key_ref_raw) = args.key {
        let key_ref = validate_key_ref(key_ref_raw)?;
        let http = build_http_client()?;
        let bearer = oidc::acquire_bearer_token(
            &http,
            config,
            args.iam_url.as_deref(),
            args.oidc_audience.as_deref(),
            args.account.as_deref(),
        )
        .await?;
        let target_org = oidc::resolve_target_org(config);
        let kms_base = oidc::resolve_kms_url(config, args.kms_url.as_deref());
        let key_info = fetch_public_key(
            &http,
            &kms_base,
            &bearer.token,
            target_org.as_deref(),
            &key_ref,
        )
        .await?;
        if let Some(ref explicit_pk) = resolved_pubkey {
            verify_pubkey_matches(&key_info.algorithm, &key_info.public_key, explicit_pk)
                .context("--pubkey does not match public key returned by KMS")?;
        } else {
            resolved_pubkey = Some(key_info.public_key.clone());
        }
        if resolved_alg.is_none() {
            resolved_alg = Some(key_info.algorithm.clone());
        }
        resolved_key_id = Some(key_info.key_id.clone());

        if args.online {
            let verify_url = format!("{kms_base}/v1/kms/verify");
            let alg_str = resolved_alg.as_deref().unwrap_or(&key_info.algorithm);
            let req = KmsVerifyRequest {
                key_ref: key_ref.clone(),
                signature: sig_trimmed.clone(),
                algorithm: Some(alg_str.to_string()),
                mode: args.mode.clone(),
                artifact_sha256: sha256_hex.clone(),
                artifact_sha384: if alg_str == "ecdsa-p384" {
                    Some(digests.sha384_hex())
                } else {
                    None
                },
                artifact_blake2b512: if alg_str == "ed25519-minisign" {
                    Some(digests.blake2b512_hex())
                } else {
                    None
                },
                repo_id: args.repo_id.clone(),
                commit_sha: args.commit_sha.clone(),
                provenance_digest: args.provenance_digest.clone(),
                release_version: args.release_version.clone(),
            };
            let resp = apply_kms_auth(
                http.post(&verify_url),
                &bearer.token,
                target_org.as_deref(),
            )?
            .json(&req)
            .send()
            .await
            .with_context(|| format!("POST {verify_url} failed"))?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                bail!(
                    "POST /v1/kms/verify -> {}: {}",
                    status.as_u16(),
                    oidc::sanitize_error_detail(&body)
                );
            }
            let out: KmsVerifyResponse = resp
                .json()
                .await
                .context("failed parsing KMS verify response")?;
            if !out.valid {
                bail!(
                    "online KMS signature verification failed: {}",
                    out.reason.as_deref().unwrap_or("signature invalid")
                );
            }
            if out.trusted_comment.is_some() {
                trusted_comment = out.trusted_comment;
            }
            online_verified = true;
        }
    }

    let alg = resolved_alg
        .as_deref()
        .unwrap_or("ed25519-minisign")
        .to_string();
    let pubkey = resolved_pubkey.context("no public key available for verification")?;

    let verified_offline = if alg == "ed25519-minisign" {
        let res = minisign::verify_minisign_file(&pubkey, &sig_trimmed, &args.artifact)?;
        if trusted_comment.is_none() {
            trusted_comment = Some(res.trusted_comment);
        }
        if resolved_key_id.is_none() {
            resolved_key_id = Some(res.key_id_hex);
        }
        true
    } else if args.mode.as_deref().unwrap_or("digest") == "digest"
        && matches!(alg.as_str(), "ed25519" | "ecdsa-p256" | "ecdsa-p384")
    {
        minisign::verify_digest_signature(&alg, &pubkey, &sig_trimmed, &args.artifact)?;
        true
    } else if online_verified {
        false
    } else {
        bail!(
            "offline verification for algorithm `{alg}` with mode `{}` requires `--online`",
            args.mode.as_deref().unwrap_or("envelope")
        );
    };

    Ok(VerifyOutput {
        valid: true,
        artifact: args.artifact.display().to_string(),
        signature_path: sig_path.display().to_string(),
        artifact_sha256: sha256_hex,
        algorithm: alg,
        key_id: resolved_key_id,
        trusted_comment,
        verified_offline,
        verified_online: online_verified,
    })
}

pub async fn fetch_public_key(
    http: &reqwest::Client,
    kms_base: &str,
    bearer_token: &Zeroizing<String>,
    target_org: Option<&str>,
    key_ref: &str,
) -> Result<KmsPublicKeyResponse> {
    let encoded = utf8_percent_encode(key_ref, PATH_SEGMENT_SET).to_string();
    let url = format!("{kms_base}/v1/kms/keys/{encoded}/public");
    let resp = apply_kms_auth(http.get(&url), bearer_token, target_org)?
        .send()
        .await
        .with_context(|| format!("GET {url} failed"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!(
            "GET /v1/kms/keys/{key_ref}/public -> {}: {}",
            status.as_u16(),
            oidc::sanitize_error_detail(&body)
        );
    }
    resp.json()
        .await
        .context("failed parsing KMS public key response JSON")
}

async fn fetch_public_key_cmd(
    config: &Config,
    args: &KmsKeysPublicArgs,
) -> Result<KmsPublicKeyResponse> {
    let key_ref = validate_key_ref(&args.key_ref)?;
    let http = build_http_client()?;
    let bearer = oidc::acquire_bearer_token(
        &http,
        config,
        args.iam_url.as_deref(),
        args.oidc_audience.as_deref(),
        args.account.as_deref(),
    )
    .await?;
    let target_org = oidc::resolve_target_org(config);
    let kms_base = oidc::resolve_kms_url(config, args.kms_url.as_deref());
    fetch_public_key(
        &http,
        &kms_base,
        &bearer.token,
        target_org.as_deref(),
        &key_ref,
    )
    .await
}

/// Write-only SuperAdmin sealed key import (`POST /v1/kms/keys/import`).
/// Private key material and passphrase are held in `Zeroizing<String>` buffers,
/// never read from argv, and NEVER logged or echoed.
pub async fn import_key_with_material(
    config: &Config,
    args: &KmsKeysImportArgs,
    private_key: Zeroizing<String>,
    passphrase: Option<Zeroizing<String>>,
) -> Result<KmsPublicKeyResponse> {
    let key_ref = validate_key_ref(&args.key)?;
    let alg = normalize_algorithm(&args.algorithm)?;
    let trimmed_key = Zeroizing::new(private_key.trim().to_string());
    drop(private_key);
    if trimmed_key.is_empty() {
        bail!("private key input is empty");
    }

    let http = build_http_client()?;
    let bearer = oidc::acquire_bearer_token(
        &http,
        config,
        args.iam_url.as_deref(),
        args.oidc_audience.as_deref(),
        args.account.as_deref(),
    )
    .await?;
    let target_org = oidc::resolve_target_org(config);
    let kms_base = oidc::resolve_kms_url(config, args.kms_url.as_deref());
    let url = format!("{kms_base}/v1/kms/keys/import");

    let payload = KmsImportKeyRequest {
        key_id: &key_ref,
        algorithm: alg,
        private_key: trimmed_key.as_str(),
        passphrase: passphrase.as_deref().map(String::as_str),
        minisign_key_id: args.minisign_key_id.as_deref(),
        allowed_callers: &args.allowed_callers,
        allowed_repos: &args.allowed_repos,
        allowed_workflows: &args.allowed_workflows,
        allowed_modes: &args.allowed_modes,
        require_approval: args.require_approval,
        rotate: args.rotate,
    };

    let resp = apply_kms_auth(http.post(&url), &bearer.token, target_org.as_deref())?
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("POST {url} failed"))?;

    // Explicitly drop sensitive buffers before processing response.
    drop(trimmed_key);
    drop(passphrase);

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!(
            "POST /v1/kms/keys/import -> {}: {}",
            status.as_u16(),
            oidc::sanitize_error_detail(&body)
        );
    }

    let info: KmsPublicKeyResponse = resp
        .json()
        .await
        .context("failed parsing KMS key import response JSON")?;
    Ok(info)
}

async fn import_key_cmd(config: &Config, args: &KmsKeysImportArgs) -> Result<KmsPublicKeyResponse> {
    let private_key = if args.from_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed reading private key material from stdin")?;
        Zeroizing::new(buf)
    } else if let Some(ref path) = args.from_file {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading private key file {}", path.display()))?;
        Zeroizing::new(text)
    } else {
        bail!("must supply either --from-stdin or --from-file <path> (CLI argv secrets are forbidden)");
    };

    let passphrase = match args.passphrase_env.as_deref() {
        Some(env_name) => {
            let env_name = env_name.trim();
            if env_name.is_empty() {
                bail!("--passphrase-env cannot be empty");
            }
            let val = std::env::var(env_name).with_context(|| {
                format!("passphrase environment variable `{env_name}` is not set")
            })?;
            Some(Zeroizing::new(val))
        }
        None => None,
    };

    import_key_with_material(config, args, private_key, passphrase).await
}

fn verify_pubkey_matches(algorithm: &str, actual: &str, expected: &str) -> Result<()> {
    if algorithm == "ed25519-minisign" {
        if !minisign::minisign_pubkeys_equal(actual, expected)? {
            bail!("public key mismatch: KMS signing key does not match expected public key");
        }
        return Ok(());
    }
    if actual.trim() != expected.trim() {
        bail!("public key mismatch: KMS signing key does not match expected public key");
    }
    Ok(())
}
