//! `hanzo machines` — HIP-1350 unified linked machines, provider accounts, and
//! usage (`/v1/machines`, `/v1/machines/accounts`, `/v1/machines/usage`).
//!
//! Links this machine under the signed-in person with a persistent Ed25519
//! device keypair, signs heartbeats using the exact `hanzo-source-heartbeat/1`
//! canonical wire format verified by `hanzo-inc/cloud` (`apps/source`), and
//! exposes unified provider accounts (KMS-sealed keys + linked machine logins)
//! and unified usage right from the CLI.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use clap::{Args, Subcommand};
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

#[derive(Args, Clone)]
pub struct MachinesArgs {
    #[command(subcommand)]
    pub command: Option<MachinesCommand>,
}

#[derive(Subcommand, Clone)]
pub enum MachinesCommand {
    /// List your linked machines (`GET /v1/machines`)
    List {
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Link this machine under your Hanzo account and send signed Ed25519 heartbeats
    Link {
        /// Display name for this machine (defaults to hostname)
        #[arg(long)]
        name: Option<String>,
        /// Reachable ZAP endpoint (`https://...` or `wss://...`)
        #[arg(long)]
        zap: Option<String>,
        /// Mark discovered local provider logins as shared with your other surfaces
        #[arg(long)]
        share_providers: bool,
        /// Register + send one signed online heartbeat, then exit (for cron/tests)
        #[arg(long)]
        once: bool,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Revoke a linked machine (`DELETE /v1/machines/:id`)
    #[command(alias = "rm")]
    Revoke {
        /// Machine id (`src_...`)
        id: String,
    },
    /// Manage unified provider accounts (KMS-sealed keys + logins reported by machines)
    Accounts {
        #[command(subcommand)]
        command: Option<AccountsCommand>,
    },
    /// Show unified usage across machines and providers (`GET /v1/machines/usage`)
    Usage {
        /// Grouping dimension: machine | provider | model | user | day
        #[arg(long, default_value = "provider", value_parser = ["machine", "provider", "model", "user", "day", "source"])]
        by: String,
        /// Start timestamp (RFC 3339)
        #[arg(long)]
        from: Option<String>,
        /// End timestamp (RFC 3339)
        #[arg(long)]
        to: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Clone)]
pub enum AccountsCommand {
    /// List unified provider accounts (`GET /v1/machines/accounts`)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Seal a provider API key into Hanzo KMS (`POST /v1/machines/accounts`)
    Add {
        /// Provider catalog name (e.g. `anthropic`, `openai`, `google`, `openrouter`)
        #[arg(long)]
        provider: String,
        /// Human label for this key (e.g. `work-anthropic`)
        #[arg(long)]
        label: String,
        /// Secret key value, or `-` to read from stdin (recommended to keep secrets off argv)
        #[arg(long, default_value = "-")]
        key: String,
        #[arg(long)]
        json: bool,
    },
    /// Delete a KMS-sealed provider account (`DELETE /v1/machines/accounts/:id`)
    #[command(alias = "delete")]
    Rm { id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MachineProvider {
    pub provider: String,
    pub instance: String,
    pub kind: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    pub shared: bool,
}

pub async fn run(cfg: &mut Config, args: MachinesArgs) -> Result<()> {
    match args
        .command
        .unwrap_or(MachinesCommand::List { json: false })
    {
        MachinesCommand::List { json } => list(cfg, json).await,
        MachinesCommand::Link {
            name,
            zap,
            share_providers,
            once,
            json,
        } => link(cfg, name, zap, share_providers, once, json).await,
        MachinesCommand::Revoke { id } => revoke(cfg, &id).await,
        MachinesCommand::Accounts { command } => {
            match command.unwrap_or(AccountsCommand::List { json: false }) {
                AccountsCommand::List { json } => list_accounts(cfg, json).await,
                AccountsCommand::Add {
                    provider,
                    label,
                    key,
                    json,
                } => add_account(cfg, &provider, &label, &key, json).await,
                AccountsCommand::Rm { id } => delete_account(cfg, &id).await,
            }
        }
        MachinesCommand::Usage { by, from, to, json } => usage(cfg, &by, from, to, json).await,
    }
}

async fn list(cfg: &mut Config, as_json: bool) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let val = expect_ok(
        seam.send(Method::GET, "/v1/machines", &[], None).await?,
        "list machines",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    let machines = val
        .get("machines")
        .or_else(|| val.get("sources"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if machines.is_empty() {
        println!("no linked machines — run `hanzo machines link` to link this machine");
        return Ok(());
    }
    for m in machines {
        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
        let name = m.get("name").and_then(Value::as_str).unwrap_or("");
        let state = m.get("state").and_then(Value::as_str).unwrap_or("offline");
        let os = m.get("os").and_then(Value::as_str).unwrap_or("");
        let arch = m.get("arch").and_then(Value::as_str).unwrap_or("");
        let version = m.get("version").and_then(Value::as_str).unwrap_or("");
        let dot = match state {
            "online" => "●".green(),
            "revoked" => "✗".red(),
            _ => "○".dimmed(),
        };
        let provs: Vec<String> = m
            .get("providers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let pn = p.get("provider").and_then(Value::as_str)?;
                        let st = p.get("state").and_then(Value::as_str).unwrap_or("");
                        Some(format!("{pn}({st})"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!(
            "{dot} {id}  {name:<20}  {state:<8}  {os}/{arch}  v{version}  {}",
            provs.join(", ").dimmed()
        );
    }
    Ok(())
}

const HANZOD_ENGINE_CATALOG_URL: &str = "http://127.0.0.1:3690/v1/engine/catalog";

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
/// `/v1/machines` using its persistent Ed25519 device keypair. Never fails the
/// caller; emits a non-fatal warning when offline or unreachable.
pub async fn ensure_linked(cfg: &mut Config) {
    if crate::commands::lifecycle::client::hermetic_test_mode() || !is_signed_in(cfg) {
        return;
    }
    match tokio::time::timeout(
        Duration::from_secs(5),
        register_and_heartbeat(cfg, None, None, false),
    )
    .await
    {
        Ok(Ok(out)) => {
            println!(
                "  {} {} ({}) — {} provider(s)",
                "machine:".dimmed(),
                out.host_name.bold(),
                out.id.cyan(),
                out.providers.len()
            );
        }
        Ok(Err(e)) => {
            crate::warn(&format!("could not auto-link machine: {e:#}"));
        }
        Err(_) => {
            crate::warn("could not auto-link machine: timed out reaching cloud");
        }
    }
}

async fn register_and_heartbeat(
    cfg: &mut Config,
    name: Option<String>,
    zap: Option<String>,
    share_providers: bool,
) -> Result<LinkOutcome> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let key_path = machine_key_path()?;
    let kp = load_or_create_keypair(&key_path)?;
    let pub_b64 = URL_SAFE_NO_PAD.encode(kp.public_key().as_ref());

    let host_name = name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_hostname);
    let version = env!("CARGO_PKG_VERSION").to_string();
    let os = canonical_os();
    let arch = canonical_arch();

    let mut link_body = json!({
        "kind": "desktop",
        "name": host_name,
        "os": os,
        "arch": arch,
        "version": version,
        "key": pub_b64,
    });
    if let Some(z) = zap.as_deref().filter(|s| !s.trim().is_empty()) {
        link_body["zap"] = json!(z);
    }

    let linked = expect_ok(
        seam.send(Method::POST, "/v1/machines", &[], Some(link_body))
            .await?,
        "link machine",
    )?;
    let id = linked
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("cloud did not return a machine id"))?
        .to_string();
    let interval_secs = linked
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .max(5);
    let effective_zap = zap.unwrap_or_else(|| format!("https://zap.hanzo.ai/v1/dev/zap/{id}"));

    let providers = discover_local_providers(share_providers).await;
    let beat_reply =
        send_heartbeat(&seam, &kp, &id, &version, &effective_zap, &providers, 0).await?;

    Ok(LinkOutcome {
        seam,
        kp,
        id,
        host_name,
        version,
        interval_secs,
        effective_zap,
        linked,
        beat_reply,
        providers,
    })
}

async fn link(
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
                    Err(e) if is_auth_failure(&e) => {
                        match Seam::open(cfg, DEFAULT_BRAND).await {
                            Ok(fresh) => {
                                seam = fresh;
                                last_auth_refresh = tokio::time::Instant::now();
                                if let Err(retry_err) = send_heartbeat(&seam, &kp, &id, &version, &effective_zap, &provs, 0).await {
                                    eprintln!("  {} heartbeat failed after token refresh: {retry_err:#}", "!".yellow());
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
        || msg.contains(super::status::SIGNED_OUT)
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
    let at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let msg = heartbeat_signing_message(id, &at, version, zap, busy, providers);
    let sig = URL_SAFE_NO_PAD.encode(kp.sign(msg.as_bytes()).as_ref());
    let body = json!({
        "at": at,
        "version": version,
        "zap": zap,
        "providers": providers,
        "busy": busy,
        "sig": sig,
    });
    expect_ok(
        seam.send(
            Method::POST,
            &format!("/v1/machines/{id}/heartbeat"),
            &[],
            Some(body),
        )
        .await?,
        "machine heartbeat",
    )
}

fn format_revoke_not_found(id: &str, detail: &str) -> anyhow::Error {
    let hint = if !id.starts_with("src_") {
        "`hanzo machines revoke` takes a source id (src_…), not a hostname — run `hanzo machines list` to see linked machine ids"
    } else {
        "that machine is not linked under the active identity/org (it may already be revoked or belong to another org) — run `hanzo machines list` to check"
    };
    anyhow!("revoke machine failed (404): {detail}\n  hint: {hint}")
}

async fn revoke(cfg: &mut Config, id: &str) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let reply = seam
        .send(Method::DELETE, &format!("/v1/machines/{id}"), &[], None)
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
    expect_ok(reply, "revoke machine")?;
    println!("{} revoked machine {id}", "✓".green());
    Ok(())
}

async fn list_accounts(cfg: &mut Config, as_json: bool) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let val = expect_ok(
        seam.send(Method::GET, "/v1/machines/accounts", &[], None)
            .await?,
        "list provider accounts",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    let accounts = val
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if accounts.is_empty() {
        println!("no unified provider accounts yet — run `hanzo machines link --share-providers` or `hanzo machines accounts add`");
        return Ok(());
    }
    for a in accounts {
        let id = a.get("id").and_then(Value::as_str).unwrap_or("");
        let prov = a.get("provider").and_then(Value::as_str).unwrap_or("");
        let kind = a.get("kind").and_then(Value::as_str).unwrap_or("");
        let label = a.get("label").and_then(Value::as_str).unwrap_or("");
        let state = a.get("state").and_then(Value::as_str).unwrap_or("sealed");
        let classes: Vec<&str> = a
            .get("classes")
            .and_then(Value::as_array)
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        println!(
            "{id}  {prov:<12}  {kind:<6}  {label:<18}  {state:<8}  [{}]",
            classes.join(",")
        );
    }
    Ok(())
}

async fn add_account(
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
        seam.send(Method::POST, "/v1/machines/accounts", &[], Some(body))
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

async fn delete_account(cfg: &mut Config, id: &str) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    expect_ok(
        seam.send(
            Method::DELETE,
            &format!("/v1/machines/accounts/{id}"),
            &[],
            None,
        )
        .await?,
        "delete provider account",
    )?;
    println!("{} removed provider account {id}", "✓".green());
    Ok(())
}

async fn usage(
    cfg: &mut Config,
    by: &str,
    from: Option<String>,
    to: Option<String>,
    as_json: bool,
) -> Result<()> {
    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    let canonical_by = if by == "source" { "machine" } else { by };
    let mut query = vec![format!("by={canonical_by}")];
    if let Some(f) = from {
        query.push(format!("from={f}"));
    }
    if let Some(t) = to {
        query.push(format!("to={t}"));
    }
    let val = expect_ok(
        seam.send(Method::GET, "/v1/machines/usage", &query, None)
            .await?,
        "machines usage",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn expect_ok(reply: Reply, action: &str) -> Result<Value> {
    if (200..300).contains(&reply.status) {
        return Ok(reply.body);
    }
    let detail = envelope_error(&reply.body)
        .or_else(|| {
            reply
                .body
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| reply.body.to_string());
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

/// Canonical `hanzo-source-heartbeat/1` signing payload, matching `hanzo-inc/cloud`
/// (`apps/source/source.go::beatMessage`) byte-for-byte.
pub fn heartbeat_signing_message(
    id: &str,
    at: &str,
    version: &str,
    zap: &str,
    busy: i32,
    providers: &[MachineProvider],
) -> String {
    let mut out = String::new();
    out.push_str("hanzo-source-heartbeat/1\n");
    out.push_str(id);
    out.push('\n');
    out.push_str(at);
    out.push('\n');
    out.push_str(version);
    out.push('\n');
    out.push_str(zap);
    out.push('\n');
    out.push_str(&busy.to_string());
    out.push('\n');
    for p in providers {
        out.push_str(&format!(
            "{},{},{},{},{},{}\n",
            p.provider, p.instance, p.kind, p.state, p.plan, p.shared
        ));
    }
    out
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
    // Two first-time `hanzo machines link` processes must share one device key.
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
    dirs.iter().any(|dir| {
        if is_executable_file(&dir.join(bin)) {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                if is_executable_file(&dir.join(format!("{bin}.{ext}"))) {
                    return true;
                }
            }
        }
        false
    })
}

fn binary_installed(bin: &str) -> bool {
    which::which(bin).is_ok() || binary_in_dirs(bin, &standard_bin_dirs())
}

/// Probe a local `hanzod` engine catalog endpoint without spawning `hanzod`.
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
    let count = body
        .get("models")
        .or_else(|| body.get("data"))
        .and_then(Value::as_array)
        .map(|arr| arr.len())
        .unwrap_or(0);
    let plan = if count > 0 {
        format!("{count} models")
    } else {
        "local".into()
    };
    Some(MachineProvider {
        provider: "hanzod".into(),
        instance: "hanzod-engine".into(),
        kind: "login".into(),
        state: "ready".into(),
        plan,
        shared,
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
            });
        }
    }

    // Local `hanzod` inference engine catalog, if running.
    if !crate::commands::lifecycle::client::hermetic_test_mode() {
        if let Some(engine) = probe_hanzod_engine(HANZOD_ENGINE_CATALOG_URL, shared).await {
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

    #[test]
    fn heartbeat_signing_message_matches_cloud_wire_format() {
        let provs = vec![
            MachineProvider {
                provider: "anthropic".into(),
                instance: "claude-1".into(),
                kind: "login".into(),
                state: "ready".into(),
                plan: "max".into(),
                shared: true,
            },
            MachineProvider {
                provider: "openai".into(),
                instance: "codex-cli".into(),
                kind: "login".into(),
                state: "ready".into(),
                plan: String::new(),
                shared: false,
            },
        ];
        let msg = heartbeat_signing_message(
            "src_0123",
            "2026-11-22T05:00:00Z",
            "8.5.1336",
            "https://zap.hanzo.ai/v1/dev/zap/src_0123",
            2,
            &provs,
        );
        assert_eq!(
            msg,
            concat!(
                "hanzo-source-heartbeat/1\n",
                "src_0123\n",
                "2026-11-22T05:00:00Z\n",
                "8.5.1336\n",
                "https://zap.hanzo.ai/v1/dev/zap/src_0123\n",
                "2\n",
                "anthropic,claude-1,login,ready,max,true\n",
                "openai,codex-cli,login,ready,,false\n",
            )
        );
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

        let msg =
            heartbeat_signing_message("src_test", "2026-11-22T05:00:00Z", "8.5.1336", "", 0, &[]);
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

    #[tokio::test]
    async fn probe_hanzod_engine_reports_ready_provider_from_catalog() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let body = r#"{"models":[{"id":"zen-nano"},{"id":"zen-pro"}]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let url = format!("http://{addr}/v1/engine/catalog");
        let prov = probe_hanzod_engine(&url, true).await.unwrap();
        handle.join().unwrap();

        assert_eq!(prov.provider, "hanzod");
        assert_eq!(prov.instance, "hanzod-engine");
        assert_eq!(prov.kind, "login");
        assert_eq!(prov.state, "ready");
        assert_eq!(prov.plan, "2 models");
        assert!(prov.shared);

        // Unreachable endpoint cleanly returns None without error.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = closed.local_addr().unwrap();
        drop(closed);
        assert!(
            probe_hanzod_engine(&format!("http://{dead_addr}/v1/engine/catalog"), false)
                .await
                .is_none()
        );
    }

    #[test]
    fn revoke_not_found_gives_actionable_hint() {
        let by_name = format_revoke_not_found("my-laptop", "source not found").to_string();
        assert!(by_name.contains("revoke machine failed (404): source not found"));
        assert!(by_name.contains("src_"), "{by_name}");
        assert!(by_name.contains("hanzo machines list"), "{by_name}");

        let by_id = format_revoke_not_found("src_0123456789abcdef", "source not found").to_string();
        assert!(by_id.contains("revoke machine failed (404): source not found"));
        assert!(by_id.contains("already be revoked"), "{by_id}");
        assert!(by_id.contains("hanzo machines list"), "{by_id}");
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
