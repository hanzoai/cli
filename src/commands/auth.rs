//! `hanzo auth` — identities and credentials, signed in through Hanzo IAM.
//!
//! The resource-noun entry point for the identity model. Every verb delegates to
//! the ONE identity seam (`iam`): sign-in is Hanzo IAM's OIDC PKCE flow (or a
//! provider key), the session is stored in the portable credential vault, and the
//! active identity changes ONLY by explicit `login`/`switch`. There is exactly one
//! implementation of each behavior — this module re-parents it, never re-writes.
//!
//! | verb             | does                                                     |
//! |------------------|----------------------------------------------------------|
//! | `login`          | sign in through Hanzo IAM; store the session             |
//! | `logout`         | sign out one identity (or `--all`)                       |
//! | `whoami`         | the active identity + its org (`--json`)                 |
//! | `list`           | every identity, the active one marked (`--json`)         |
//! | `switch`         | make an identity the active one, everywhere              |
//! | `token`          | print the active (or `--as`) short-lived token           |
//! | `ssh-cert`       | mint a short-lived OpenSSH user cert via Hanzo IAM       |
//! | `git-credential` | git credential helper for factory.hanzo.ai/git.hanzo.ai  |
//!
//! `hanzo-mcp`'s `auth` tool answers `whoami`, `list` and `switch` with the same
//! names; `login`, `logout`, `token`, `ssh-cert`, and `git-credential` stay here,
//! because a credential never reaches an agent.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use clap::ValueEnum;
use hanzo_client::tls_builder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::ssh_key::validate_public_key;
use crate::config::Config;
use crate::iam::{context_switch, identity, login as iam, oauth, onboarding, paths, store};

pub const DEFAULT_API_URL: &str = "https://api.hanzo.ai";
pub const DEFAULT_GIT_RESOURCE: &str = "hanzo-git";
pub const DEFAULT_SSH_CERT_TTL: &str = "8h";
const MAX_SSH_CERT_TTL_SECS: u64 = 24 * 3600;
const SSH_CERT_TIMEOUT: Duration = Duration::from_secs(30);
const NOT_SIGNED_IN_STDERR: &str = "hanzo: not signed in: run \"hanzo auth login\"";
const ALLOWED_GIT_HOSTS: &[&str] = &["factory.hanzo.ai", "git.hanzo.ai"];

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum GitCredentialOp {
    /// Emit credentials for factory.hanzo.ai or git.hanzo.ai
    Get,
    /// No-op (bearer tokens are never written to disk)
    Store,
    /// No-op (use `hanzo auth logout` to sign out)
    Erase,
}

#[derive(Debug, Clone)]
pub struct SshCertOptions {
    pub key: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub ttl: String,
    pub source_address: Option<String>,
    pub resource: String,
    pub api_url: String,
    pub quiet: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SshCertRequest<'a> {
    public_key: &'a str,
    ttl: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_address: Option<&'a str>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SshCertResponse {
    pub certificate: String,
    #[serde(default, alias = "expires_at", alias = "valid_before")]
    pub expires: Option<String>,
    #[serde(default, alias = "fingerprint")]
    pub ca_fingerprint: Option<String>,
}

/// `hanzo auth login` — sign in through Hanzo IAM (OIDC) by default, or pass
/// `--provider <name>` to sign in with another provider (`claude`, `chatgpt`,
/// `agy`, `cursor`, `openai`, `anthropic`, or `pick` for the interactive menu).
/// `--token -` reads a token/key from stdin, and `--account` signs in to Hanzo
/// as that account (otherwise hanzo.ai asks which). The credential is filed in
/// the portable vault.
pub async fn login(
    cfg: &mut Config,
    brand: &str,
    provider: Option<String>,
    token: Option<String>,
    account: Option<String>,
) -> Result<()> {
    onboarding::run_login(cfg, brand, provider, token, account).await
}

/// `hanzo auth logout [IDENTITY] [--all]` — sign out one identity (default: the
/// active one) or all of them, removing the credential.
pub async fn logout(
    cfg: &mut Config,
    brand: &str,
    identity: Option<String>,
    all: bool,
) -> Result<()> {
    iam::logout(cfg, brand, identity, all).await
}

/// `hanzo auth whoami [--json]` — the active identity and org.
pub async fn whoami(cfg: &mut Config, brand: &str, json: bool) -> Result<()> {
    if json {
        let val = iam::whoami_json(cfg, brand).await?;
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    iam::whoami(cfg, brand, false).await
}

/// `hanzo auth list [--json]` — every identity, the active one marked (the ONE
/// listing). `--json` is the same list as data, for a tool that reads it.
pub async fn list(cfg: &mut Config, brand: &str, json: bool) -> Result<()> {
    if json {
        println!("{}", store::identities_json(cfg, brand)?);
        return Ok(());
    }
    iam::whoami(cfg, brand, true).await
}

/// `hanzo auth switch` — select the active identity and/or persist default
/// organization context (`Config::default_org`).
pub fn switch_context(
    cfg: &mut Config,
    brand: &str,
    target: Option<String>,
    org: Option<String>,
    clear_org: bool,
) -> Result<()> {
    context_switch::switch(cfg, brand, target, org, clear_org)
}

async fn load_fresh_active_token(
    cfg: &mut Config,
    brand: &str,
) -> Result<Option<(identity::Identity, String)>> {
    store::pin(cfg, brand)?;
    if !context_switch::is_saved_org_override(cfg, brand) {
        store::within(cfg, brand)?;
    }
    let Some((id, tok)) = store::active_token(cfg, brand).await? else {
        return Ok(None);
    };
    if store::spent(&tok.access_token) {
        bail!("{}", store::signed_out(brand, &id));
    }
    Ok(Some((id, tok.access_token)))
}

/// `hanzo auth token [--as owner|owner/name] [--resource <aud>]` — print the
/// active identity's short-lived access token, so it can seed another tool
/// (`Authorization: Bearer …`). When `--resource` is specified, performs RFC
/// 8693 token exchange for that audience unless the active token already carries
/// it. Nothing else is printed, so it pipes byte-exactly; it is never written to
/// disk or the config.
pub async fn token(
    cfg: &mut Config,
    brand: &str,
    resource: Option<&str>,
    api_url: &str,
) -> Result<()> {
    let (_id, access_token) = load_fresh_active_token(cfg, brand)
        .await?
        .ok_or_else(|| anyhow!("not signed in — run `hanzo auth login`"))?;
    let out_token = match resource.map(str::trim).filter(|s| !s.is_empty()) {
        Some(aud) => oauth::exchange_for_audience(api_url, &access_token, aud).await?,
        None => access_token,
    };
    println!("{out_token}");
    Ok(())
}

/// Validate an SSH certificate TTL string (`"8h"`, `"30m"`, `"1h30m"`, `"24h"`).
/// Must be strictly positive and at most 24h (86400s).
pub(crate) fn validate_ssh_cert_ttl(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--ttl must not be empty (example: 8h, max: 24h)");
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut total_secs: u64 = 0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            bail!("invalid --ttl {trimmed:?}: expected Go-style duration like 30m, 8h, or 24h");
        }
        let val: u64 = trimmed[num_start..i]
            .parse()
            .with_context(|| format!("invalid numeric component in --ttl {trimmed:?}"))?;
        let unit = bytes[i] as char;
        i += 1;
        let mult: u64 = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!("invalid unit `{unit}` in --ttl {trimmed:?} (use s, m, h, or d)"),
        };
        total_secs = total_secs
            .checked_add(val.saturating_mul(mult))
            .ok_or_else(|| anyhow!("--ttl {trimmed:?} overflows"))?;
    }
    if total_secs == 0 {
        bail!("--ttl must be greater than zero");
    }
    if total_secs > MAX_SSH_CERT_TTL_SECS {
        bail!("--ttl {trimmed:?} exceeds maximum allowed lifetime of 24h");
    }
    Ok(total_secs)
}

fn resolved_home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .ok_or_else(|| anyhow!("cannot determine home directory"))
}

fn default_ssh_path(filename: &str) -> Result<PathBuf> {
    Ok(resolved_home_dir()?.join(".ssh").join(filename))
}

pub(crate) fn default_ssh_cert_path() -> Result<PathBuf> {
    Ok(resolved_home_dir()?
        .join(".hanzo")
        .join("auth")
        .join("ssh-cert.pub"))
}

/// Request a signed OpenSSH user certificate from `{api_url}/v1/iam/ssh/certificate`.
pub(crate) async fn request_ssh_certificate(
    api_url: &str,
    bearer_token: &str,
    public_key: &str,
    ttl: &str,
    source_address: Option<&str>,
) -> Result<SshCertResponse> {
    let url = paths::iam_url(api_url, paths::SSH_CERTIFICATE);
    let body = SshCertRequest {
        public_key,
        ttl,
        source_address: source_address.map(str::trim).filter(|s| !s.is_empty()),
    };
    let resp = tls_builder()
        .timeout(SSH_CERT_TIMEOUT)
        .build()
        .context("building HTTP client for SSH certificate request")?
        .post(&url)
        .bearer_auth(bearer_token)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("requesting SSH certificate from {url}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("IAM SSH certificate request failed ({status}): {text}");
    }
    let parsed: SshCertResponse =
        serde_json::from_str(&text).context("parsing IAM SSH certificate response JSON")?;
    let cert = parsed.certificate.trim();
    if cert.is_empty() {
        bail!("IAM returned an empty SSH certificate");
    }
    if cert.contains("PRIVATE KEY") || cert.lines().filter(|l| !l.trim().is_empty()).count() != 1 {
        bail!("IAM returned a malformed SSH certificate payload");
    }
    Ok(SshCertResponse {
        certificate: cert.to_string(),
        expires: parsed.expires.filter(|s| !s.trim().is_empty()),
        ca_fingerprint: parsed.ca_fingerprint.filter(|s| !s.trim().is_empty()),
    })
}

fn read_ssh_string<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    if buf.len().saturating_sub(*pos) < 4 {
        return None;
    }
    let len = u32::from_be_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]) as usize;
    *pos += 4;
    if buf.len().saturating_sub(*pos) < len {
        return None;
    }
    let slice = &buf[*pos..*pos + len];
    *pos += len;
    Some(slice)
}

/// Extract the CA key SHA-256 fingerprint (`SHA256:...`, matching `ssh-keygen -lf`)
/// from an OpenSSH certificate line (`<cert-type> <base64> [comment]`).
pub(crate) fn extract_cert_ca_fingerprint(cert_line: &str) -> Option<String> {
    let mut parts = cert_line.split_whitespace();
    let _cert_type = parts.next()?;
    let b64 = parts.next()?;
    let blob = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let mut pos = 0usize;
    let key_type = std::str::from_utf8(read_ssh_string(&blob, &mut pos)?).ok()?;
    // nonce
    let _nonce = read_ssh_string(&blob, &mut pos)?;
    // key-type-specific public key fields (PROTOCOL.certkeys)
    let key_field_count = match key_type {
        "ssh-ed25519-cert-v01@openssh.com" => 1,
        "ssh-rsa-cert-v01@openssh.com"
        | "ecdsa-sha2-nistp256-cert-v01@openssh.com"
        | "ecdsa-sha2-nistp384-cert-v01@openssh.com"
        | "ecdsa-sha2-nistp521-cert-v01@openssh.com"
        | "sk-ssh-ed25519-cert-v01@openssh.com" => 2,
        "sk-ecdsa-sha2-nistp256-cert-v01@openssh.com" => 3,
        _ => return None,
    };
    for _ in 0..key_field_count {
        let _ = read_ssh_string(&blob, &mut pos)?;
    }
    // serial (u64) + type (u32) = 12 bytes
    if blob.len().saturating_sub(pos) < 12 {
        return None;
    }
    pos += 12;
    // key_id + valid_principals
    let _key_id = read_ssh_string(&blob, &mut pos)?;
    let _principals = read_ssh_string(&blob, &mut pos)?;
    // valid_after (u64) + valid_before (u64) = 16 bytes
    if blob.len().saturating_sub(pos) < 16 {
        return None;
    }
    pos += 16;
    // critical_options + extensions + reserved
    let _critical_options = read_ssh_string(&blob, &mut pos)?;
    let _extensions = read_ssh_string(&blob, &mut pos)?;
    let _reserved = read_ssh_string(&blob, &mut pos)?;
    // signature_key (the CA public key wire blob)
    let sig_key = read_ssh_string(&blob, &mut pos)?;
    let _signature = read_ssh_string(&blob, &mut pos)?;
    let digest = Sha256::digest(sig_key);
    let b64_fp = base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest);
    Some(format!("SHA256:{b64_fp}"))
}

/// Atomically write an SSH certificate file with mode `0600` on Unix.
pub(crate) fn write_ssh_cert_atomic(out_path: &Path, certificate_line: &str) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() {
            bail!(
                "refusing to write SSH certificate through symlink {}",
                out_path.display()
            );
        }
        if meta.is_dir() {
            bail!("{} is a directory", out_path.display());
        }
    }
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating directory {}", parent.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hanzo-cert.pub");
    let nonce: u64 = rand::random();
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp.{}.{nonce:016x}",
        std::process::id()
    ));

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }

    let payload = format!("{}\n", certificate_line.trim());
    let write_res = (|| -> Result<()> {
        let mut f = open_opts
            .open(&tmp_path)
            .with_context(|| format!("creating temporary cert file {}", tmp_path.display()))?;
        f.write_all(payload.as_bytes())
            .with_context(|| format!("writing SSH certificate to {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing SSH certificate {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting 0600 permissions on {}", tmp_path.display()))?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, out_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("atomically installing {}", out_path.display()));
    }
    Ok(())
}

/// `hanzo auth ssh-cert` — mint a short-lived OpenSSH user certificate signed by
/// Hanzo IAM's SSH authority and write it atomically (0600) to `--out`.
pub async fn ssh_cert(cfg: &mut Config, brand: &str, opts: SshCertOptions) -> Result<()> {
    validate_ssh_cert_ttl(&opts.ttl)?;
    let key_path = match opts.key {
        Some(p) => p,
        None => default_ssh_path("id_ed25519.pub")?,
    };
    let out_path = match opts.out {
        Some(p) => p,
        None => default_ssh_cert_path()?,
    };

    let raw_key = std::fs::read_to_string(&key_path)
        .with_context(|| format!("reading SSH public key from {}", key_path.display()))?;
    let public_key = validate_public_key(&raw_key)
        .with_context(|| format!("invalid SSH public key in {}", key_path.display()))?;

    let (_id, access_token) = load_fresh_active_token(cfg, brand)
        .await?
        .ok_or_else(|| anyhow!("not signed in — run `hanzo auth login`"))?;

    let forge_token =
        oauth::exchange_for_audience(&opts.api_url, &access_token, &opts.resource).await?;

    let issued = request_ssh_certificate(
        &opts.api_url,
        &forge_token,
        &public_key,
        &opts.ttl,
        opts.source_address.as_deref(),
    )
    .await?;

    write_ssh_cert_atomic(&out_path, &issued.certificate)?;

    let ca_fingerprint = issued
        .ca_fingerprint
        .clone()
        .or_else(|| extract_cert_ca_fingerprint(&issued.certificate));

    if opts.quiet {
        return Ok(());
    }
    if opts.json {
        let summary = serde_json::json!({
            "out": out_path.display().to_string(),
            "key": key_path.display().to_string(),
            "resource": opts.resource,
            "ttl": opts.ttl,
            "expires": issued.expires,
            "ca_fingerprint": ca_fingerprint,
        });
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!("Wrote SSH certificate to {}", out_path.display());
        if let Some(ref expires) = issued.expires {
            println!("  expires: {expires}");
        }
        if let Some(ref fp) = ca_fingerprint {
            println!("  ca:      {fp}");
        }
    }
    Ok(())
}

/// Whether `host` is one of the Hanzo Git hosts handled by `hanzo auth git-credential`.
pub(crate) fn is_allowed_git_host(host: &str) -> bool {
    let normalized = host.trim().to_ascii_lowercase();
    ALLOWED_GIT_HOSTS.contains(&normalized.as_str())
}

/// Parse git credential helper stdin `key=value` lines until a blank line or EOF.
pub(crate) fn parse_git_credential_input<R: BufRead>(reader: R) -> Result<HashMap<String, String>> {
    let mut attrs = HashMap::new();
    for line in reader.lines() {
        let line = line.context("reading git credential input from stdin")?;
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            attrs.insert(k.trim().to_string(), v.to_string());
        }
    }
    Ok(attrs)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GitCredentialOutcome {
    /// Emit nothing and exit 0 (other host, or `store`/`erase` no-op).
    Silent,
    /// Emit `username=` and `password=` and exit 0.
    Credentials { username: String, password: String },
    /// Emit `hanzo: not signed in: run "hanzo auth login"` on stderr and exit 1.
    NotSignedIn,
}

pub(crate) async fn resolve_git_credential(
    op: GitCredentialOp,
    attrs: &HashMap<String, String>,
    active: Option<(String, String)>,
    api_url: &str,
) -> Result<GitCredentialOutcome> {
    match op {
        GitCredentialOp::Store | GitCredentialOp::Erase => Ok(GitCredentialOutcome::Silent),
        GitCredentialOp::Get => {
            let Some(host) = attrs.get("host") else {
                return Ok(GitCredentialOutcome::Silent);
            };
            if !is_allowed_git_host(host) {
                return Ok(GitCredentialOutcome::Silent);
            }
            let Some((username, access_token)) = active else {
                return Ok(GitCredentialOutcome::NotSignedIn);
            };
            let password = if identity::has_audience(&access_token, DEFAULT_GIT_RESOURCE) {
                access_token
            } else {
                // Prefer an RFC 8693 forge-scoped token (`aud: hanzo-git`);
                // fall back to the active token when talking to an older IAM
                // that has not enabled public-client token exchange yet.
                match oauth::exchange_for_audience(api_url, &access_token, DEFAULT_GIT_RESOURCE)
                    .await
                {
                    Ok(exchanged) => exchanged,
                    Err(_) => access_token,
                }
            };
            if username.contains(['\r', '\n']) || password.contains(['\r', '\n']) {
                bail!("refusing to emit git credential containing control characters");
            }
            Ok(GitCredentialOutcome::Credentials { username, password })
        }
    }
}

/// `hanzo auth git-credential <get|store|erase>` — git credential helper for
/// `factory.hanzo.ai` and `git.hanzo.ai`. Never writes tokens to disk or git
/// config; ignores all other hosts silently.
pub async fn git_credential(
    cfg: &mut Config,
    brand: &str,
    api_url: &str,
    op: GitCredentialOp,
) -> Result<()> {
    let stdin = std::io::stdin();
    let attrs = parse_git_credential_input(stdin.lock())?;

    if !matches!(op, GitCredentialOp::Get) {
        return Ok(());
    }
    if !attrs.get("host").is_some_and(|h| is_allowed_git_host(h)) {
        return Ok(());
    }

    let active = match load_fresh_active_token(cfg, brand).await {
        Ok(Some((id, tok))) => Some((id.name, tok)),
        Ok(None) | Err(_) => None,
    };

    match resolve_git_credential(op, &attrs, active, api_url).await? {
        GitCredentialOutcome::Silent => Ok(()),
        GitCredentialOutcome::Credentials { username, password } => {
            let mut out = std::io::stdout().lock();
            writeln!(out, "username={username}")?;
            writeln!(out, "password={password}")?;
            Ok(())
        }
        GitCredentialOutcome::NotSignedIn => {
            let _ = writeln!(std::io::stderr(), "{NOT_SIGNED_IN_STDERR}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iam::identity::testjwt::claims_jwt;
    use std::io::Cursor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn append_ssh_string(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }

    fn make_synthetic_ed25519_cert(ca_key_blob: &[u8]) -> String {
        let mut blob = Vec::new();
        append_ssh_string(&mut blob, b"ssh-ed25519-cert-v01@openssh.com");
        append_ssh_string(&mut blob, &[1u8; 32]); // nonce
        append_ssh_string(&mut blob, &[2u8; 32]); // user pk
        blob.extend_from_slice(&42u64.to_be_bytes()); // serial
        blob.extend_from_slice(&1u32.to_be_bytes()); // user cert type
        append_ssh_string(&mut blob, b"hanzo/z"); // key_id
        append_ssh_string(&mut blob, b"u-1"); // valid_principals
        blob.extend_from_slice(&1_700_000_000u64.to_be_bytes()); // valid_after
        blob.extend_from_slice(&1_700_028_800u64.to_be_bytes()); // valid_before
        append_ssh_string(&mut blob, b""); // critical_options
        append_ssh_string(&mut blob, b""); // extensions
        append_ssh_string(&mut blob, b""); // reserved
        append_ssh_string(&mut blob, ca_key_blob); // signature_key
        append_ssh_string(&mut blob, &[9u8; 64]); // signature
        format!(
            "ssh-ed25519-cert-v01@openssh.com {} hanzo/z",
            base64::engine::general_purpose::STANDARD.encode(&blob)
        )
    }

    #[test]
    fn ssh_cert_ttl_validation_enforces_bounds() {
        assert_eq!(validate_ssh_cert_ttl("8h").unwrap(), 8 * 3600);
        assert_eq!(validate_ssh_cert_ttl("24h").unwrap(), 24 * 3600);
        assert_eq!(validate_ssh_cert_ttl("1d").unwrap(), 24 * 3600);
        assert_eq!(validate_ssh_cert_ttl("1h30m").unwrap(), 5400);
        assert_eq!(validate_ssh_cert_ttl("45s").unwrap(), 45);
        assert!(validate_ssh_cert_ttl("").is_err());
        assert!(validate_ssh_cert_ttl("0s").is_err());
        assert!(validate_ssh_cert_ttl("25h").is_err());
        assert!(validate_ssh_cert_ttl("24h1s").is_err());
        assert!(validate_ssh_cert_ttl("8x").is_err());
    }

    #[test]
    fn ssh_cert_atomic_write_sets_0600_and_extracts_ca_fingerprint() {
        let ca_blob =
            b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x200123456789abcdef0123456789abcdef";
        let cert_line = make_synthetic_ed25519_cert(ca_blob);
        let expected_fp = format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(ca_blob))
        );
        assert_eq!(
            extract_cert_ca_fingerprint(&cert_line).as_deref(),
            Some(expected_fp.as_str())
        );

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join(".ssh").join("hanzo-cert.pub");
        write_ssh_cert_atomic(&out, &cert_line).unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        assert_eq!(written, format!("{cert_line}\n"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "cert file must have mode 0600");
        }
    }

    #[tokio::test]
    async fn ssh_cert_exchanges_token_posts_request_and_writes_0600_cert() {
        let ca_blob =
            b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20fedcba9876543210fedcba9876543210";
        let cert_line = make_synthetic_ed25519_cert(ca_blob);
        let cert_for_server = cert_line.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let forge_jwt = claims_jwt(r#"{"owner":"hanzo","name":"z","aud":"hanzo-git"}"#);
        let forge_jwt_server = forge_jwt.clone();

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = req.lines().next().unwrap_or("").to_string();
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                let auth_hdr = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("")
                    .to_string();
                captured.push((first_line.clone(), auth_hdr, body));

                let (status, resp_body) = if first_line.starts_with("POST /v1/iam/oauth/token ") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "access_token": forge_jwt_server,
                            "token_type": "Bearer",
                            "expires_in": 3600
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("POST /v1/iam/ssh/certificate ") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "certificate": cert_for_server,
                            "expires": "2026-12-22T02:57:12Z"
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
            captured
        });

        let api_url = format!("http://127.0.0.1:{}", addr.port());
        let cli_jwt = claims_jwt(r#"{"owner":"hanzo","name":"z","aud":"hanzo-cli"}"#);
        let exchanged = oauth::exchange_for_audience(&api_url, &cli_jwt, DEFAULT_GIT_RESOURCE)
            .await
            .unwrap();
        assert_eq!(exchanged, forge_jwt);

        let pubkey =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKeyMaterialForUnitTestsOnly z@hanzo.ai";
        let issued =
            request_ssh_certificate(&api_url, &exchanged, pubkey, "8h", Some("203.0.113.0/24"))
                .await
                .unwrap();
        assert_eq!(issued.certificate, cert_line);
        assert_eq!(issued.expires.as_deref(), Some("2026-12-22T02:57:12Z"));

        let captured = server.await.unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured[0]
            .2
            .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange"));
        assert!(captured[0].2.contains("audience=hanzo-git"));
        assert!(captured[1].1.contains(&format!("Bearer {forge_jwt}")));
        let cert_req: serde_json::Value = serde_json::from_str(&captured[1].2).unwrap();
        assert_eq!(cert_req["public_key"], pubkey);
        assert_eq!(cert_req["ttl"], "8h");
        assert_eq!(cert_req["source_address"], "203.0.113.0/24");

        // Direct bypass when token already carries `aud: hanzo-git`
        let direct = oauth::exchange_for_audience("http://127.0.0.1:1", &forge_jwt, "hanzo-git")
            .await
            .unwrap();
        assert_eq!(direct, forge_jwt);
    }

    #[tokio::test]
    async fn git_credential_filters_hosts_and_handles_store_erase_noops() {
        assert!(is_allowed_git_host("factory.hanzo.ai"));
        assert!(is_allowed_git_host("git.hanzo.ai"));
        assert!(is_allowed_git_host("FACTORY.HANZO.AI"));
        assert!(!is_allowed_git_host("github.com"));
        assert!(!is_allowed_git_host("evil-git.hanzo.ai"));
        assert!(!is_allowed_git_host("git.hanzo.ai.evil.com"));
        assert!(!is_allowed_git_host(""));

        let forge_jwt = claims_jwt(r#"{"owner":"hanzo","name":"z","aud":"hanzo-git"}"#);

        // Allowed host -> emits username/password
        let attrs = parse_git_credential_input(Cursor::new(
            "protocol=https\nhost=factory.hanzo.ai\n\nextra=ignored\n",
        ))
        .unwrap();
        assert_eq!(
            attrs.get("host").map(String::as_str),
            Some("factory.hanzo.ai")
        );
        assert!(!attrs.contains_key("extra"));

        let out = resolve_git_credential(
            GitCredentialOp::Get,
            &attrs,
            Some(("z".into(), forge_jwt.clone())),
            "http://127.0.0.1:1",
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            GitCredentialOutcome::Credentials {
                username: "z".into(),
                password: forge_jwt.clone(),
            }
        );

        // Other host -> Silent even when signed in
        let gh =
            parse_git_credential_input(Cursor::new("protocol=https\nhost=github.com\n\n")).unwrap();
        assert_eq!(
            resolve_git_credential(
                GitCredentialOp::Get,
                &gh,
                Some(("z".into(), forge_jwt.clone())),
                "http://127.0.0.1:1",
            )
            .await
            .unwrap(),
            GitCredentialOutcome::Silent
        );

        // store and erase -> Silent no-ops even on allowed host
        for op in [GitCredentialOp::Store, GitCredentialOp::Erase] {
            assert_eq!(
                resolve_git_credential(
                    op,
                    &attrs,
                    Some(("z".into(), forge_jwt.clone())),
                    "http://127.0.0.1:1",
                )
                .await
                .unwrap(),
                GitCredentialOutcome::Silent
            );
        }

        // Allowed host when not signed in -> NotSignedIn
        assert_eq!(
            resolve_git_credential(GitCredentialOp::Get, &attrs, None, "http://127.0.0.1:1")
                .await
                .unwrap(),
            GitCredentialOutcome::NotSignedIn
        );

        // Older IAM fallback: when exchange fails on non-hanzo-git token, falls back to active token
        let cli_jwt = claims_jwt(r#"{"owner":"hanzo","name":"z","aud":"hanzo-cli"}"#);
        let fallback = resolve_git_credential(
            GitCredentialOp::Get,
            &attrs,
            Some(("z".into(), cli_jwt.clone())),
            "http://127.0.0.1:1",
        )
        .await
        .unwrap();
        assert_eq!(
            fallback,
            GitCredentialOutcome::Credentials {
                username: "z".into(),
                password: cli_jwt,
            }
        );
    }
}
