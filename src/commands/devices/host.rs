//! This host as a device in `/v1/devices`: its persistent Ed25519 key, its link
//! under the signed-in person, and its signed heartbeat. A heartbeat is a JSON
//! document sent as a string and signed over `hanzo-source-heartbeat/2`, the id and
//! the document's SHA-256 (cloud `apps/device/device.go beatMessage`), so every
//! field it reports is covered. A 410 is final: the key was revoked and cannot
//! link again. The provider accounts this host seals into KMS are here too.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use colored::*;
use hanzo_client::{Method, Reply};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::commands::product::{envelope_error, Seam};
use crate::config::Config;
use crate::iam::{paths::DEFAULT_BRAND, provider};

/// One provider instance's state on a device, as the heartbeat sends it and
/// `/v1/devices` returns it (cloud `SourceProvider`): `kind` is `login`, `key` or
/// `local_ai` (a local inference engine), `models` the model ids it exposes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MachineProvider {
    pub provider: String,
    pub instance: String,
    pub kind: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// hanzod's engine model list, answered on loopback without a bearer.
const HANZOD_MODELS_URL: &str = "http://127.0.0.1:3690/v1/ai/models";
/// What cloud accepts of one provider's `models` (`SourceProvider`).
const MAX_MODELS: usize = 128;
const MAX_MODEL_ID: usize = 128;

struct LinkOutcome {
    seam: Seam,
    kp: Ed25519KeyPair,
    id: String,
    host_name: String,
    version: String,
    interval_secs: u64,
    effective_zap: String,
    linked: Value,
    beat_reply: Value,
    providers: Vec<MachineProvider>,
}

fn is_signed_in(cfg: &Config) -> bool {
    if std::env::var("HANZO_API_KEY")
        .ok()
        .is_some_and(|k| !k.trim().is_empty())
    {
        return true;
    }
    let realm =
        crate::iam::store::realm(cfg, DEFAULT_BRAND).unwrap_or_else(|_| DEFAULT_BRAND.to_string());
    crate::iam::store::active(cfg, &realm).is_some()
}

/// Best-effort auto-link: if signed in, register/heartbeat this machine on
/// `/v1/devices` using its persistent Ed25519 device keypair, renaming no record
/// (see [`register`]). Never fails the caller; emits a non-fatal warning when
/// offline or unreachable.
pub async fn ensure_linked(cfg: &mut Config) {
    match relink(cfg).await {
        None => {}
        Some(Ok(out)) => {
            println!(
                "  {} {} ({}) — {} provider(s)",
                "machine:".dimmed(),
                out.host_name.bold(),
                out.id.cyan(),
                out.providers.len()
            );
        }
        Some(Err(e)) => {
            crate::warn(&format!("could not auto-link machine: {e:#}"));
        }
    }
}

/// This machine's `/v1/devices` id from a link, as `ensure_linked` makes it but
/// printing nothing; the link records the id in config `[device] id` and renames
/// no record. `None` while signed out and in a hermetic test.
pub async fn device_id(cfg: &mut Config) -> Option<Result<String>> {
    relink(cfg).await.map(|out| out.map(|o| o.id))
}

/// Link this machine under the signed-in identity, five seconds at most. `None`
/// while signed out and in a hermetic test.
async fn relink(cfg: &mut Config) -> Option<Result<LinkOutcome>> {
    if crate::commands::lifecycle::client::hermetic_test_mode() || !is_signed_in(cfg) {
        return None;
    }
    Some(
        tokio::time::timeout(
            Duration::from_secs(5),
            register_and_heartbeat(cfg, None, None, false),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow!("timed out reaching cloud"))),
    )
}

/// Record `id` as this machine's own in config `[device] id`, writing only when
/// it changed.
fn record_id(cfg: &mut Config, id: &str) -> Result<()> {
    if cfg.device.id.as_deref() == Some(id) {
        return Ok(());
    }
    cfg.update(|fresh| {
        fresh.device.id = Some(id.to_string());
        Ok(())
    })
    .context("record this machine's device id")
}

async fn register_and_heartbeat(
    cfg: &mut Config,
    name: Option<String>,
    zap: Option<String>,
    share_providers: bool,
) -> Result<LinkOutcome> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let kp = load_or_create_keypair(&machine_key_path()?)?;
    let providers = discover_local_providers(share_providers).await;
    let Registered {
        id,
        host_name,
        interval_secs,
        effective_zap,
        linked,
        beat_reply,
    } = register(&seam, &kp, cfg, name, zap, &providers).await?;
    Ok(LinkOutcome {
        seam,
        kp,
        id,
        host_name,
        version: VERSION.to_string(),
        interval_secs,
        effective_zap,
        linked,
        beat_reply,
        providers,
    })
}

/// The version every link and heartbeat reports.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What a link settled: this machine's record and its first beat.
struct Registered {
    id: String,
    host_name: String,
    interval_secs: u64,
    effective_zap: String,
    linked: Value,
    beat_reply: Value,
}

/// This machine's record under the caller, beaten once, its id recorded in
/// config `[device] id`. With `name` the record is linked under that name:
/// created, or renamed as asked. Without one, the record that already holds this
/// machine's key keeps its name: it is found by a heartbeat only that key can
/// sign ([`holder`]), and a record named for the host is linked only when none
/// holds the key. Cloud's link overwrites a record's name, so it is never sent
/// over a record found that way.
async fn register(
    seam: &Seam,
    kp: &Ed25519KeyPair,
    cfg: &mut Config,
    name: Option<String>,
    zap: Option<String>,
    providers: &[MachineProvider],
) -> Result<Registered> {
    let name = name.filter(|s| !s.trim().is_empty());
    if name.is_none() {
        let own = cfg.device.id.clone();
        if let Some((record, beat_reply)) =
            holder(seam, kp, own.as_deref(), zap.as_deref(), providers).await?
        {
            record_id(cfg, &record.id)?;
            return Ok(Registered {
                interval_secs: interval(&beat_reply),
                effective_zap: zap_for(zap.as_deref(), &record.id),
                host_name: if record.name.trim().is_empty() {
                    record.id.clone()
                } else {
                    record.name.clone()
                },
                linked: serde_json::to_value(&record)?,
                id: record.id,
                beat_reply,
            });
        }
    }

    let host_name = name.unwrap_or_else(default_hostname);
    let mut link_body = json!({
        "kind": "desktop",
        "name": host_name,
        "os": canonical_os(),
        "arch": canonical_arch(),
        "version": VERSION,
        "key": URL_SAFE_NO_PAD.encode(kp.public_key().as_ref()),
    });
    if let Some(z) = zap.as_deref().filter(|s| !s.trim().is_empty()) {
        link_body["zap"] = json!(z);
    }
    let reply = seam
        .send(Method::POST, "/v1/devices", &[], Some(link_body))
        .await?;
    if reply.status == 410 {
        return Err(Revoked.into());
    }
    let linked = expect_ok(reply, "link device")?;
    let id = linked
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("cloud did not return a device id"))?
        .to_string();
    record_id(cfg, &id)?;
    let effective_zap = zap_for(zap.as_deref(), &id);
    let beat_reply = send_heartbeat(seam, kp, &id, VERSION, &effective_zap, providers, 0).await?;
    Ok(Registered {
        interval_secs: interval(&linked),
        id,
        host_name,
        effective_zap,
        linked,
        beat_reply,
    })
}

/// What cloud's device app answers a heartbeat whose signature verified but
/// which came too soon after the last (429) or is not newer than it (409)
/// (cloud `apps/device/device.go` `heartbeat`).
const TOO_SOON: &str = "heartbeat too soon";
const NOT_NEWER: &str = "heartbeat is not newer than the last";

/// The caller's record that holds this machine's key, with the reply to the
/// heartbeat that proved it: only the key's holder signs a beat the record
/// verifies. `own` (config's `[device] id`) is tried first, then the caller's
/// other unrevoked records. A record that refuses the signature (401), is not
/// the caller's (404) or is revoked (410) is not this machine's. A 429 saying
/// [`TOO_SOON`] or a 409 saying [`NOT_NEWER`] comes only after the signature
/// verified, so it names the holder, with no reply; a 409 or 429 saying
/// anything else (a gateway's) proves nothing, and if no record proves itself
/// the search fails with it rather than let a link rename the record it hid.
/// Any other refusal ends the search with its error.
async fn holder(
    seam: &Seam,
    kp: &Ed25519KeyPair,
    own: Option<&str>,
    zap: Option<&str>,
    providers: &[MachineProvider],
) -> Result<Option<(super::Device, Value)>> {
    let (_, mut records) = super::fetch_devices(seam, None, None).await?;
    records.retain(|d| d.owned && d.state != "revoked");
    records.sort_by_key(|d| Some(d.id.as_str()) != own);
    let mut unproven = None;
    for record in records {
        let reply = beat(
            seam,
            kp,
            &record.id,
            VERSION,
            &zap_for(zap, &record.id),
            providers,
            0,
        )
        .await?;
        let body = match (reply.status, refusal(&reply.body).as_deref()) {
            (401 | 404 | 410, _) => continue,
            (429, Some(TOO_SOON)) | (409, Some(NOT_NEWER)) => Value::Null,
            (409 | 429, _) => {
                unproven = expect_ok(reply, "device heartbeat").err();
                continue;
            }
            _ => expect_ok(reply, "device heartbeat")?,
        };
        return Ok(Some((record, body)));
    }
    match unproven {
        Some(e) => Err(e.context("no record proved it holds this machine's key")),
        None => Ok(None),
    }
}

/// The ZAP endpoint a device advertises: the one asked for, else its own on
/// zap.hanzo.ai.
fn zap_for(zap: Option<&str>, id: &str) -> String {
    zap.map(str::to_string)
        .unwrap_or_else(|| format!("https://zap.hanzo.ai/v1/dev/zap/{id}"))
}

/// The heartbeat period cloud asks for, in seconds: 30 when it names none, 5 at
/// least.
fn interval(reply: &Value) -> u64 {
    reply
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .max(5)
}

pub async fn link(
    cfg: &mut Config,
    name: Option<String>,
    zap: Option<String>,
    share_providers: bool,
    once: bool,
    as_json: bool,
) -> Result<()> {
    let LinkOutcome {
        mut seam,
        kp,
        id,
        host_name,
        version,
        interval_secs,
        effective_zap,
        linked,
        beat_reply,
        providers,
    } = register_and_heartbeat(cfg, name, zap, share_providers).await?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "machine": linked,
                "heartbeat": beat_reply,
                "zap": effective_zap,
                "providers": providers,
            }))?
        );
    } else {
        println!(
            "{} linked {} ({}) — online with {} provider(s)",
            "✓".green(),
            host_name.bold(),
            id.cyan(),
            providers.len()
        );
        println!("  zap       {effective_zap}");
        for p in &providers {
            println!(
                "  provider  {:<12} {:<16} {} ({}{})",
                p.provider,
                p.instance.dimmed(),
                p.state,
                p.kind,
                if p.shared { ", shared" } else { "" }
            );
        }
    }

    if once {
        return Ok(());
    }

    eprintln!("  heartbeating every {interval_secs}s (Ctrl-C to stop)...");
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
    ticker.tick().await; // consume immediate tick
    let mut last_auth_refresh = tokio::time::Instant::now();
    // OAuth access tokens typically live 45–60m; refresh proactively every 35m and on any 401.
    const PROACTIVE_REFRESH: Duration = Duration::from_secs(35 * 60);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("  stopped heartbeating {id}");
                return Ok(());
            }
            _ = ticker.tick() => {
                if last_auth_refresh.elapsed() >= PROACTIVE_REFRESH {
                    if let Ok(fresh) = Seam::open(cfg, DEFAULT_BRAND).await {
                        seam = fresh;
                        last_auth_refresh = tokio::time::Instant::now();
                    }
                }
                let provs = discover_local_providers(share_providers).await;
                match send_heartbeat(&seam, &kp, &id, &version, &effective_zap, &provs, 0).await {
                    Ok(_) => {}
                    Err(e) if e.is::<Revoked>() => return Err(e),
                    Err(e) if is_auth_failure(&e) => {
                        match Seam::open(cfg, DEFAULT_BRAND).await {
                            Ok(fresh) => {
                                seam = fresh;
                                last_auth_refresh = tokio::time::Instant::now();
                                match send_heartbeat(&seam, &kp, &id, &version, &effective_zap, &provs, 0).await {
                                    Ok(_) => {}
                                    Err(retry_err) if retry_err.is::<Revoked>() => return Err(retry_err),
                                    Err(retry_err) => eprintln!("  {} heartbeat failed after token refresh: {retry_err:#}", "!".yellow()),
                                }
                            }
                            Err(refresh_err) => {
                                eprintln!("  {} heartbeat auth refresh failed: {refresh_err:#}", "!".yellow());
                            }
                        }
                    }
                    Err(e) => eprintln!("  {} heartbeat failed: {e:#}", "!".yellow()),
                }
            }
        }
    }
}

fn is_auth_failure(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("(401)")
        || msg.contains("401 Unauthorized")
        || msg.contains("validated principal is required")
        || msg.contains(crate::commands::status::SIGNED_OUT)
}

async fn send_heartbeat(
    seam: &Seam,
    kp: &Ed25519KeyPair,
    id: &str,
    version: &str,
    zap: &str,
    providers: &[MachineProvider],
    busy: i32,
) -> Result<Value> {
    let reply = beat(seam, kp, id, version, zap, providers, busy).await?;
    if reply.status == 410 {
        return Err(Revoked.into());
    }
    expect_ok(reply, "device heartbeat")
}

/// One heartbeat for the record `id`, signed by this machine's key, with cloud's
/// answer as it came.
async fn beat(
    seam: &Seam,
    kp: &Ed25519KeyPair,
    id: &str,
    version: &str,
    zap: &str,
    providers: &[MachineProvider],
    busy: i32,
) -> Result<Reply> {
    let doc = beat_document(
        &Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        version,
        zap,
        providers,
        busy,
    )?;
    let sig = URL_SAFE_NO_PAD.encode(
        kp.sign(heartbeat_signing_message(id, &doc).as_bytes())
            .as_ref(),
    );
    seam.send(
        Method::POST,
        &format!("/v1/devices/{id}/heartbeat"),
        &[],
        Some(json!({ "beat": doc, "sig": sig })),
    )
    .await
}

/// The heartbeat document, written once: its exact bytes are what the signature
/// covers and what the cloud decodes.
fn beat_document(
    at: &str,
    version: &str,
    zap: &str,
    providers: &[MachineProvider],
    busy: i32,
) -> Result<String> {
    serde_json::to_string(&json!({
        "at": at,
        "version": version,
        "zap": zap,
        "providers": providers,
        "busy": busy,
    }))
    .context("encoding heartbeat document")
}

/// The cloud answered 410: this machine's device key was revoked. Final: the key
/// cannot link again, so linking and heartbeats stop.
#[derive(Debug)]
pub struct Revoked;

impl std::fmt::Display for Revoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = machine_key_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "the machine key".to_string());
        write!(
            f,
            "this machine's device key was revoked and cannot link again; remove {key} to link with a new key"
        )
    }
}

impl std::error::Error for Revoked {}

fn format_revoke_not_found(id: &str, detail: &str) -> anyhow::Error {
    let hint = if !(id.starts_with("dev_") || id.starts_with("src_")) {
        "`hanzo devices revoke` takes a device id (dev_…), not a hostname — run `hanzo devices` to see linked device ids"
    } else {
        "that device is not linked under the active identity/org (it may already be revoked or belong to another org) — run `hanzo devices` to check"
    };
    anyhow!("revoke device failed (404): {detail}\n  hint: {hint}")
}

pub async fn revoke(cfg: &mut Config, id: &str) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let reply = seam
        .send(Method::DELETE, &format!("/v1/devices/{id}"), &[], None)
        .await?;
    if reply.status == 404 {
        let detail = envelope_error(&reply.body)
            .or_else(|| {
                reply
                    .body
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "source not found".to_string());
        return Err(format_revoke_not_found(id, &detail));
    }
    expect_ok(reply, "revoke device")?;
    println!("{} revoked device {id}", "✓".green());
    Ok(())
}

pub async fn add_account(
    cfg: &mut Config,
    provider_name: &str,
    label: &str,
    key_arg: &str,
    as_json: bool,
) -> Result<()> {
    let value = if key_arg == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading API key from stdin")?;
        buf.trim().to_string()
    } else {
        key_arg.trim().to_string()
    };
    if value.is_empty() {
        bail!("key value is empty");
    }
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let body = json!({
        "provider": provider_name,
        "kind": "key",
        "label": label,
        "value": value,
    });
    let val = expect_ok(
        seam.send(Method::POST, "/v1/devices/accounts", &[], Some(body))
            .await?,
        "add provider account",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    let id = val.get("id").and_then(Value::as_str).unwrap_or("");
    let fp = val.get("fingerprint").and_then(Value::as_str).unwrap_or("");
    println!(
        "{} sealed {provider_name} key '{label}' ({id}, fp {fp})",
        "✓".green()
    );
    Ok(())
}

pub async fn delete_account(cfg: &mut Config, id: &str) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    expect_ok(
        seam.send(
            Method::DELETE,
            &format!("/v1/devices/accounts/{id}"),
            &[],
            None,
        )
        .await?,
        "delete provider account",
    )?;
    println!("{} removed provider account {id}", "✓".green());
    Ok(())
}

/// A refusal's message: an envelope's, else an RFC 9457 problem's `detail`, the
/// shape cloud's zip routes answer in.
fn refusal(body: &Value) -> Option<String> {
    envelope_error(body).or_else(|| {
        body.get("detail")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

fn expect_ok(reply: Reply, action: &str) -> Result<Value> {
    if (200..300).contains(&reply.status) {
        return Ok(reply.body);
    }
    let detail = refusal(&reply.body).unwrap_or_else(|| reply.body.to_string());
    if reply.status == 401 {
        bail!("{action}: {}", crate::commands::product::SIGNED_OUT_HINT);
    }
    if let Some(hint) = crate::commands::product::auth_hint(reply.status, &detail) {
        bail!(
            "{action} failed ({}): {detail}\n  hint: {hint}",
            reply.status
        )
    }
    bail!("{action} failed ({}): {detail}", reply.status)
}

/// The bytes the cloud verifies a heartbeat against (`beatMessage`): the id and
/// the lowercase hex SHA-256 of the exact document sent.
pub fn heartbeat_signing_message(id: &str, doc: &str) -> String {
    use sha2::{Digest, Sha256};
    let sum: String = Sha256::digest(doc.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("hanzo-source-heartbeat/2\n{id}\n{sum}\n")
}

pub fn machine_key_path() -> Result<PathBuf> {
    let dir = dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .ok_or_else(|| anyhow!("cannot locate config directory"))?
        .join("hanzo");
    std::fs::create_dir_all(&dir)?;
    // Keep existing on-disk filename so already-linked machines preserve their device key.
    Ok(dir.join("source-key.ed25519"))
}

/// Deterministic node identifier derived from the machine's Ed25519 public key.
pub fn node_id_for_public_key(public_key: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(public_key);
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("node-{hex}")
}

/// Deterministic node identifier for an active machine Ed25519 keypair.
pub fn node_id(kp: &Ed25519KeyPair) -> String {
    node_id_for_public_key(kp.public_key().as_ref())
}

pub fn load_or_create_keypair(path: &Path) -> Result<Ed25519KeyPair> {
    // Two first-time `hanzo devices link` processes must share one device key.
    // The lock lives beside the key, so it also guards a not-yet-created file.
    let _guard = crate::config::Lock::acquire(path)?;
    if path.is_file() {
        let pkcs8 = std::fs::read(path)
            .with_context(|| format!("reading machine device key {}", path.display()))?;
        return Ed25519KeyPair::from_pkcs8(&pkcs8)
            .map_err(|_| anyhow!("invalid Ed25519 keypair in {}", path.display()));
    }
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow!("generating Ed25519 machine keypair"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_private(path, doc.as_ref())?;
    Ed25519KeyPair::from_pkcs8(doc.as_ref())
        .map_err(|_| anyhow!("loading generated Ed25519 machine keypair"))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("writing {}", path.display()))?;
        f.write_all(bytes)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
    }
}

/// Standard binary locations missed by minimal launchd/systemd `PATH`.
fn standard_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local").join("bin"));
    }
    dirs
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn binary_in_dirs(bin: &str, dirs: &[PathBuf]) -> bool {
    #[cfg(windows)]
    let names: Vec<String> = std::iter::once(bin.to_string())
        .chain(["exe", "cmd", "bat"].map(|ext| format!("{bin}.{ext}")))
        .collect();
    #[cfg(not(windows))]
    let names = [bin.to_string()];
    dirs.iter()
        .any(|dir| names.iter().any(|n| is_executable_file(&dir.join(n))))
}

fn binary_installed(bin: &str) -> bool {
    which::which(bin).is_ok() || binary_in_dirs(bin, &standard_bin_dirs())
}

/// The local `hanzod` engine as a `local_ai` provider, with the ids of the
/// models it lists (`GET /v1/ai/models`, OpenAI list shape) less its drafters,
/// which serve no requests of their own. `None` when hanzod does not answer.
async fn probe_hanzod_engine(url: &str, shared: bool) -> Option<MachineProvider> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(400))
        .build()
        .ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let mut models: Vec<String> = Vec::new();
    for m in body
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if m.get("is_drafter").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let id = m.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if !id.is_empty() && id.chars().count() <= MAX_MODEL_ID && !models.iter().any(|k| k == id) {
            models.push(id.to_string());
        }
    }
    models.truncate(MAX_MODELS);
    let plan = if models.is_empty() {
        String::new()
    } else {
        format!("{} models", models.len())
    };
    Some(MachineProvider {
        provider: "hanzod".into(),
        instance: "hanzod-engine".into(),
        kind: "local_ai".into(),
        state: "ready".into(),
        plan,
        shared,
        models,
    })
}

/// Discover local AI provider state on this machine (metadata/state only —
/// never credentials, tokens, or emails).
async fn discover_local_providers(shared: bool) -> Vec<MachineProvider> {
    let mut out = vec![MachineProvider {
        provider: "hanzo".into(),
        instance: "hanzo-gateway".into(),
        kind: "login".into(),
        state: "ready".into(),
        plan: "unified".into(),
        shared,
        models: Vec::new(),
    }];

    // Local provider API keys stored in the CLI's portable Vault.
    for (prov, name) in [
        (provider::Provider::Anthropic, "anthropic"),
        (provider::Provider::OpenAI, "openai"),
    ] {
        if provider::key(prov).ok().flatten().is_some() {
            out.push(MachineProvider {
                provider: name.into(),
                instance: format!("{name}-vault"),
                kind: "key".into(),
                state: "ready".into(),
                plan: String::new(),
                shared,
                models: Vec::new(),
            });
        }
    }

    // Local coding-agent CLIs installed on this machine, checking PATH plus
    // standard Homebrew/local paths so launchd/systemd finds them too.
    for (bin, prov) in [
        ("claude", "claude"),
        ("codex", "codex"),
        ("agy", "agy"),
        ("cursor", "cursor"),
        ("copilot", "copilot"),
        ("gemini", "gemini"),
        ("opencode", "opencode"),
    ] {
        if binary_installed(bin) {
            out.push(MachineProvider {
                provider: prov.into(),
                instance: prov.into(),
                kind: "login".into(),
                state: "ready".into(),
                plan: String::new(),
                shared,
                models: Vec::new(),
            });
        }
    }

    // The local `hanzod` engine and its models, if running.
    if !crate::commands::lifecycle::client::hermetic_test_mode() {
        if let Some(engine) = probe_hanzod_engine(HANZOD_MODELS_URL, shared).await {
            out.push(engine);
        }
    }

    out
}

fn command_output_trimmed(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    let cleaned = trimmed
        .strip_suffix(".local")
        .filter(|h| !h.is_empty())
        .unwrap_or(trimmed);
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn default_hostname() -> String {
    let mut name = std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    #[cfg(windows)]
    if name.is_none() {
        name = std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    if name.is_none() {
        name = std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    #[cfg(target_os = "macos")]
    if name.is_none() {
        name = command_output_trimmed("scutil", &["--get", "LocalHostName"]);
    }
    name.or_else(|| command_output_trimmed("hostname", &[]))
        .unwrap_or_else(|| "hanzo-machine".to_string())
}

fn canonical_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn canonical_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, ED25519};

    /// One record of the fake registry: its id, name and device key, the status
    /// it answers a heartbeat its key verifies with, and whether a gateway in
    /// front answers its heartbeats 429 before the device app sees them.
    #[derive(Clone, Debug)]
    struct Held {
        id: String,
        name: String,
        key: String,
        beat: u16,
        gated: bool,
    }

    /// A refusal as cloud's zip routes write it (RFC 9457).
    fn problem(status: u16, detail: &str) -> Value {
        json!({ "type": "about:blank", "status": status, "detail": detail })
    }

    type Shared<T> = std::sync::Arc<std::sync::Mutex<T>>;

    /// A fake `/v1/devices` answering the routes a link uses as cloud's device
    /// app does: a link by a held key overwrites that record's name, and a
    /// heartbeat is accepted only when the record's key verifies it. Returns its
    /// base URL, the records, and each request as `METHOD /path`.
    async fn fake_registry(held: Vec<Held>) -> (String, Shared<Vec<Held>>, Shared<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let state: Shared<Vec<Held>> = Default::default();
        state.lock().unwrap().extend(held);
        let log: Shared<Vec<String>> = Default::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (records, seen) = (state.clone(), log.clone());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    let n = sock.read(&mut buf).await.unwrap();
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while raw.len() < head_end + len {
                    let n = sock.read(&mut buf).await.unwrap();
                    raw.extend_from_slice(&buf[..n]);
                }
                let body: Value =
                    serde_json::from_slice(&raw[head_end..head_end + len]).unwrap_or(Value::Null);
                let line = head.lines().next().unwrap().rsplit_once(' ').unwrap().0;
                seen.lock().unwrap().push(line.to_string());
                let (status, reply) = {
                    let mut held = records.lock().unwrap();
                    match line.split_once(' ').unwrap() {
                        ("GET", "/v1/devices") => (
                            200,
                            json!({ "devices": held.iter().map(|h| json!({
                            "id": h.id, "kind": "desktop", "name": h.name,
                            "state": "online", "owned": true,
                        })).collect::<Vec<_>>() }),
                        ),
                        ("POST", "/v1/devices") => {
                            let key = body["key"].as_str().unwrap().to_string();
                            let name = body["name"].as_str().unwrap().to_string();
                            let id = match held.iter_mut().find(|h| h.key == key) {
                                Some(h) => {
                                    h.name = name;
                                    h.id.clone()
                                }
                                None => {
                                    held.push(Held {
                                        id: "dev_new".into(),
                                        name,
                                        key,
                                        beat: 200,
                                        gated: false,
                                    });
                                    "dev_new".into()
                                }
                            };
                            (200, json!({ "id": id, "interval": 30 }))
                        }
                        ("POST", path) => {
                            let id = path
                                .strip_prefix("/v1/devices/")
                                .and_then(|p| p.strip_suffix("/heartbeat"))
                                .unwrap();
                            match held.iter().find(|h| h.id == id) {
                                None => (404, problem(404, "source not found")),
                                Some(h) if h.gated => (429, json!({ "error": "rate limited" })),
                                Some(h) => {
                                    let doc = body["beat"].as_str().unwrap();
                                    let sig = URL_SAFE_NO_PAD
                                        .decode(body["sig"].as_str().unwrap())
                                        .unwrap();
                                    let key = URL_SAFE_NO_PAD.decode(&h.key).unwrap();
                                    match UnparsedPublicKey::new(&ED25519, key)
                                        .verify(heartbeat_signing_message(id, doc).as_bytes(), &sig)
                                    {
                                        Ok(()) if h.beat == 200 => {
                                            (200, json!({ "interval": 60, "level": "normal" }))
                                        }
                                        Ok(()) if h.beat == 429 => (429, problem(429, TOO_SOON)),
                                        Ok(()) => (h.beat, problem(h.beat, NOT_NEWER)),
                                        Err(_) => {
                                            (401, problem(401, "heartbeat signature invalid"))
                                        }
                                    }
                                }
                            }
                        }
                        other => panic!("unexpected request {other:?}"),
                    }
                };
                let text = reply.to_string();
                // A 429 names a wait past the client's hold, so it is answered
                // at once rather than tried again.
                let wait = if status == 429 {
                    "retry-after: 3600\r\n"
                } else {
                    ""
                };
                let _ = sock
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{wait}content-length: {}\r\nconnection: close\r\n\r\n{text}",
                            text.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        (base, state, log)
    }

    fn keypair() -> Ed25519KeyPair {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap()
    }

    fn key_of(kp: &Ed25519KeyPair) -> String {
        URL_SAFE_NO_PAD.encode(kp.public_key().as_ref())
    }

    fn held(id: &str, name: &str, kp: &Ed25519KeyPair) -> Held {
        Held {
            id: id.into(),
            name: name.into(),
            key: key_of(kp),
            beat: 200,
            gated: false,
        }
    }

    /// The start-up link (`device_id`, through `register` with no name) on an
    /// install whose config holds no `[device] id`: the record renamed by hand
    /// from the host name to `isis` keeps `isis`.
    #[tokio::test]
    async fn the_start_up_link_keeps_the_name_of_the_record_holding_this_key() {
        let me = keypair();
        let (base, records, log) = fake_registry(vec![
            held("dev_dgx", "dgx", &keypair()),
            held("dev_isis", "isis", &me),
        ])
        .await;
        let seam = Seam::for_http_test(&base, "test-jwt", None);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.set_path_for_test(path.clone());

        let got = register(&seam, &me, &mut cfg, None, None, &[])
            .await
            .unwrap();
        assert_eq!(
            (got.id.as_str(), got.host_name.as_str()),
            ("dev_isis", "isis")
        );
        assert_eq!(records.lock().unwrap()[1].name, "isis");
        assert_eq!(
            log.lock().unwrap().as_slice(),
            [
                "GET /v1/devices",
                "POST /v1/devices/dev_dgx/heartbeat",
                "POST /v1/devices/dev_isis/heartbeat",
            ],
            "the record is found by the beat only its key signs; no link sends a name"
        );
        assert_eq!(
            Config::load(Some(path)).unwrap().device.id.as_deref(),
            Some("dev_isis")
        );

        log.lock().unwrap().clear();
        register(&seam, &me, &mut cfg, None, None, &[])
            .await
            .unwrap();
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["GET /v1/devices", "POST /v1/devices/dev_isis/heartbeat"],
            "the recorded id is tried first"
        );
        assert_eq!(records.lock().unwrap()[1].name, "isis");
    }

    /// 409 and 429 come only after the signature verified: the record answering
    /// one holds this key, and is this machine's, at the default interval.
    #[tokio::test]
    async fn a_beat_refused_as_too_soon_or_not_newer_still_names_the_holder() {
        for status in [409u16, 429] {
            let me = keypair();
            let (base, records, log) = fake_registry(vec![
                held("dev_dgx", "dgx", &keypair()),
                Held {
                    beat: status,
                    ..held("dev_isis", "isis", &me)
                },
            ])
            .await;
            let seam = Seam::for_http_test(&base, "test-jwt", None);
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let mut cfg = Config::default();
            cfg.set_path_for_test(path.clone());

            let got = register(&seam, &me, &mut cfg, None, None, &[])
                .await
                .unwrap();
            assert_eq!(got.id, "dev_isis", "{status}");
            assert_eq!(got.interval_secs, 30, "{status}");
            assert_eq!(records.lock().unwrap()[1].name, "isis", "{status}");
            assert!(
                !log.lock().unwrap().iter().any(|l| l == "POST /v1/devices"),
                "{status}: no link"
            );
            assert_eq!(
                Config::load(Some(path)).unwrap().device.id.as_deref(),
                Some("dev_isis"),
                "{status}"
            );
        }
    }

    /// A gateway's 429 says nothing about the key: the search goes on past it,
    /// and when it hid the only record that could hold the key, nothing is
    /// linked (a link would rename that record).
    #[tokio::test]
    async fn a_gateway_429_proves_nothing_and_never_leads_to_a_link() {
        let me = keypair();
        let gated = |h: Held| Held { gated: true, ..h };
        let (base, records, _) = fake_registry(vec![
            gated(held("dev_dgx", "dgx", &keypair())),
            held("dev_isis", "isis", &me),
        ])
        .await;
        let seam = Seam::for_http_test(&base, "test-jwt", None);
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.set_path_for_test(tmp.path().join("config.toml"));
        let got = register(&seam, &me, &mut cfg, None, None, &[])
            .await
            .unwrap();
        assert_eq!(got.id, "dev_isis", "the search went on past the gateway");
        assert_eq!(records.lock().unwrap().len(), 2);

        let (base, records, log) = fake_registry(vec![gated(held("dev_isis", "isis", &me))]).await;
        let seam = Seam::for_http_test(&base, "test-jwt", None);
        let mut cfg = Config::default();
        cfg.set_path_for_test(tmp.path().join("other.toml"));
        let Err(err) = register(&seam, &me, &mut cfg, None, None, &[]).await else {
            panic!("a record was taken without proof");
        };
        assert!(
            format!("{err:#}").contains("no record proved it holds this machine's key"),
            "{err:#}"
        );
        assert_eq!(records.lock().unwrap()[0].name, "isis");
        assert!(!log.lock().unwrap().iter().any(|l| l == "POST /v1/devices"));
        assert_eq!(cfg.device.id, None);
    }

    #[tokio::test]
    async fn a_link_names_a_record_only_when_creating_it_or_when_asked() {
        let me = keypair();
        let (base, records, log) = fake_registry(vec![held("dev_dgx", "dgx", &keypair())]).await;
        let seam = Seam::for_http_test(&base, "test-jwt", None);
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.set_path_for_test(tmp.path().join("config.toml"));

        // No record holds this key: one is linked, named for the host.
        let got = register(&seam, &me, &mut cfg, None, None, &[])
            .await
            .unwrap();
        assert_eq!(got.id, "dev_new");
        assert_eq!(records.lock().unwrap()[1].name, default_hostname());
        assert_eq!(records.lock().unwrap()[0].name, "dgx");
        assert!(log.lock().unwrap().iter().any(|l| l == "POST /v1/devices"));

        // `hanzo devices link --name isis` renames it, as asked.
        let got = register(&seam, &me, &mut cfg, Some("isis".into()), None, &[])
            .await
            .unwrap();
        assert_eq!(
            (got.id.as_str(), got.host_name.as_str()),
            ("dev_new", "isis")
        );
        assert_eq!(records.lock().unwrap()[1].name, "isis");
        assert_eq!(records.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_link_records_this_machines_id_under_device_and_keeps_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.set_path_for_test(path.clone());
        cfg.update(|c| {
            c.device.active = Some("dev_target".into());
            Ok(())
        })
        .unwrap();
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains("id ="),
            "no id is written before a link answers one"
        );

        record_id(&mut cfg, "dev_isis").unwrap();
        assert_eq!(cfg.device.id.as_deref(), Some("dev_isis"));
        let back = Config::load(Some(path.clone())).unwrap();
        assert_eq!(back.device.id.as_deref(), Some("dev_isis"));
        assert_eq!(
            back.device.active.as_deref(),
            Some("dev_target"),
            "the selected target is kept"
        );

        std::fs::remove_file(&path).unwrap();
        record_id(&mut cfg, "dev_isis").unwrap();
        assert!(!path.exists(), "an unchanged id writes nothing");
        record_id(&mut cfg, "dev_new").unwrap();
        assert_eq!(
            Config::load(Some(path)).unwrap().device.id.as_deref(),
            Some("dev_new")
        );
    }

    #[test]
    fn heartbeat_signing_message_matches_cloud_wire_format() {
        // cloud apps/device/dispatch_test.go TestHeartbeatMessageIsByteExact: the
        // same id and document give the same bytes.
        assert_eq!(
            heartbeat_signing_message(
                "dev_0123456789abcdef0123456789abcdef",
                r#"{"at":"2026-11-20T10:00:00Z","version":"1.8.4","zap":"","providers":[],"busy":0}"#,
            ),
            concat!(
                "hanzo-source-heartbeat/2\n",
                "dev_0123456789abcdef0123456789abcdef\n",
                "4981f45477ae97110fc33cc7ef4e46190ce3030f2c3c136beafd9c8b4b508ab2\n",
            )
        );
    }

    #[test]
    fn beat_document_names_only_what_the_cloud_decodes() {
        let provs = vec![MachineProvider {
            provider: "anthropic".into(),
            instance: "claude-1".into(),
            kind: "login".into(),
            state: "ready".into(),
            plan: String::new(),
            shared: true,
            models: Vec::new(),
        }];
        let doc = beat_document("2026-11-22T05:00:00Z", "8.5.1336", "", &provs, 2).unwrap();
        let v: Value = serde_json::from_str(&doc).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["at", "busy", "providers", "version", "zap"]);
        // An empty plan is omitted, as the cloud's `plan,omitempty` reads it.
        assert!(v["providers"][0].get("plan").is_none(), "{doc}");
        assert_eq!(v["providers"][0]["shared"], true);
    }

    #[test]
    fn revoked_is_final_and_says_how_to_relink() {
        let e: anyhow::Error = Revoked.into();
        assert!(e.is::<Revoked>());
        assert!(!is_auth_failure(&e));
        let msg = e.to_string();
        assert!(msg.contains("cannot link again"), "{msg}");
        assert!(msg.contains("source-key.ed25519"), "{msg}");
    }

    #[test]
    fn concurrent_first_machine_links_share_one_persisted_keypair() {
        use std::sync::{Arc, Barrier};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source-key.ed25519");
        const WORKERS: usize = 12;
        let barrier = Arc::new(Barrier::new(WORKERS));
        let keys = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..WORKERS)
                .map(|_| {
                    let path = path.clone();
                    let start = barrier.clone();
                    scope.spawn(move || {
                        start.wait();
                        load_or_create_keypair(&path)
                            .unwrap()
                            .public_key()
                            .as_ref()
                            .to_vec()
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect::<Vec<_>>()
        });
        let persisted = load_or_create_keypair(&path).unwrap();
        assert!(keys
            .iter()
            .all(|key| key.as_slice() == persisted.public_key().as_ref()));
        assert_eq!(keys.len(), WORKERS);
    }

    #[test]
    fn keypair_persists_and_verifies_signed_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source-key.ed25519");
        let kp1 = load_or_create_keypair(&path).unwrap();
        let kp2 = load_or_create_keypair(&path).unwrap();
        assert_eq!(kp1.public_key().as_ref(), kp2.public_key().as_ref());
        assert_eq!(kp1.public_key().as_ref().len(), 32);

        let doc = beat_document("2026-11-22T05:00:00Z", "8.5.1336", "", &[], 0).unwrap();
        let msg = heartbeat_signing_message("dev_test", &doc);
        let sig = kp1.sign(msg.as_bytes());
        let pubkey = UnparsedPublicKey::new(&ED25519, kp2.public_key().as_ref());
        pubkey.verify(msg.as_bytes(), sig.as_ref()).unwrap();
    }

    #[test]
    fn detects_401_auth_failure_for_heartbeat_refresh() {
        assert!(is_auth_failure(&anyhow!(
            "machine heartbeat failed (401): a validated principal is required: send Authorization: Bearer <API key>"
        )));
        assert!(is_auth_failure(&anyhow!("401 Unauthorized")));
        assert!(is_auth_failure(&anyhow!(
            "machine heartbeat: signed out — sign in: `hanzo auth login`"
        )));
        assert!(!is_auth_failure(&anyhow!(
            "machine heartbeat failed (503): no instance running"
        )));
    }

    #[test]
    fn default_hostname_resolves_real_os_hostname() {
        let name = default_hostname();
        assert!(!name.trim().is_empty());
        assert_ne!(
            name, "hanzo-machine",
            "expected OS hostname fallback rather than generic hanzo-machine"
        );
    }

    #[test]
    fn binary_in_dirs_discovers_executables_outside_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_path = tmp.path().join("agy");
        std::fs::write(&bin_path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Non-executable file should not match on Unix.
            std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!binary_in_dirs("agy", &[tmp.path().to_path_buf()]));
            std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(binary_in_dirs("agy", &[tmp.path().to_path_buf()]));
        assert!(!binary_in_dirs(
            "does-not-exist",
            &[tmp.path().to_path_buf()]
        ));
    }

    /// A loopback server that answers one request with `body` as JSON; its
    /// `/v1/ai/models` URL and the thread to join.
    fn serve_once(body: String) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}/v1/ai/models"), handle)
    }

    #[tokio::test]
    async fn probe_hanzod_engine_reports_a_local_ai_provider_with_its_models() {
        use std::net::TcpListener;

        let long = "m".repeat(MAX_MODEL_ID + 1);
        let (url, handle) = serve_once(format!(
            r#"{{"object":"list","data":[{{"id":"zen-nano","loaded":true}},{{"id":"zen-pro","loaded":false}},{{"id":"zen-pro-draft","is_drafter":true}},{{"id":"zen-nano"}},{{"id":" "}},{{"id":"{long}"}}]}}"#
        ));
        let prov = probe_hanzod_engine(&url, true).await.unwrap();
        handle.join().unwrap();

        assert_eq!(prov.provider, "hanzod");
        assert_eq!(prov.instance, "hanzod-engine");
        assert_eq!(
            prov.kind, "local_ai",
            "the engine column reads local_ai providers"
        );
        assert_eq!(prov.state, "ready");
        assert_eq!(
            prov.models,
            ["zen-nano", "zen-pro"],
            "deduped; no drafter, blank or over-long id"
        );
        assert_eq!(prov.plan, "2 models");
        assert!(prov.shared);

        // Unreachable endpoint cleanly returns None without error.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = closed.local_addr().unwrap();
        drop(closed);
        assert!(
            probe_hanzod_engine(&format!("http://{dead_addr}/v1/ai/models"), false)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn probe_hanzod_engine_plans_the_models_it_sends() {
        let data: Vec<String> = (0..MAX_MODELS + 2)
            .map(|i| format!(r#"{{"id":"m{i}"}}"#))
            .collect();
        let (url, handle) = serve_once(format!(
            r#"{{"object":"list","data":[{}]}}"#,
            data.join(",")
        ));
        let prov = probe_hanzod_engine(&url, false).await.unwrap();
        handle.join().unwrap();
        assert_eq!(prov.models.len(), MAX_MODELS);
        assert_eq!(
            prov.plan,
            format!("{MAX_MODELS} models"),
            "the plan counts what the heartbeat carries"
        );
    }

    #[test]
    fn revoke_not_found_gives_actionable_hint() {
        let by_name = format_revoke_not_found("my-laptop", "device not found").to_string();
        assert!(by_name.contains("revoke device failed (404): device not found"));
        assert!(by_name.contains("dev_"), "{by_name}");
        assert!(by_name.contains("`hanzo devices`"), "{by_name}");

        let by_id = format_revoke_not_found("dev_0123456789abcdef", "device not found").to_string();
        assert!(by_id.contains("revoke device failed (404): device not found"));
        assert!(by_id.contains("already be revoked"), "{by_id}");
        assert!(by_id.contains("`hanzo devices`"), "{by_id}");
    }

    #[tokio::test]
    async fn ensure_linked_is_noop_when_signed_out() {
        let mut cfg = Config::default();
        // With no active identity (and assuming HANZO_API_KEY is unset), returns immediately.
        if std::env::var_os("HANZO_API_KEY").is_none() {
            assert!(!is_signed_in(&cfg));
            ensure_linked(&mut cfg).await;
        }
    }
}
