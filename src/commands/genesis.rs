//! Unified Genesis participation, validator, earnings, declarative convergence,
//! and cryptographic provenance verification commands.
//!
//! Complements `commands::participation` with first-class top-level CLI workflows:
//! - `hanzo contribute <status|enable|disable>` — explicit opt-in resource limits & signed consent
//! - `hanzo validate <start|stop|status|stake>` — blockchain validator participation via `hanzod`
//! - `hanzo earnings` — metered workload receipts, per-model breakdown, and Cloud payout inspection
//! - `hanzo reconcile` — declarative 3-layer infra drift detection & convergence
//! - `hanzo rollback [--dry-run]` — blueprint rollback preview and execution
//! - `hanzo verify [FILE]` — cryptographic receipt, local provenance, cluster attestation, and release verification

use crate::commands::lifecycle::{self, client as lc_client, project, provision, resources};
use crate::commands::{doctor, machines, network, participation, up};
use crate::config::Config;
use crate::iam::{paths, store};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use colored::*;
use hanzo_client::Method;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

const VALIDATOR_NETWORKS: [&str; 3] = ["mainnet", "testnet", "devnet"];

// ---------------------------------------------------------------------------
// Opt-in resource contribution limits & signed consent (`hanzo contribute`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContributionPolicy {
    pub version: u32,
    pub node_id: String,
    pub public_key_b64: String,
    pub network: String,
    pub enabled: bool,
    pub consent_granted: bool,
    pub execution_classes: Vec<String>,
    pub max_cpu_cores: Option<usize>,
    pub max_memory_gb: Option<u32>,
    pub max_gpu_percent: Option<u8>,
    pub hours_per_day: Option<f64>,
    pub schedule: Option<String>,
    pub issued_at_unix: i64,
    pub nonce: String,
    pub payload_sha256: String,
    pub signature_b64: String,
}

fn contribution_path() -> Result<PathBuf> {
    Ok(participation::data_dir()?.join("contribution.json"))
}

pub(crate) fn load_contribution_policy() -> Result<Option<ContributionPolicy>> {
    let path = contribution_path()?;
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading contribution policy {}", path.display()))?;
    let policy: ContributionPolicy = serde_json::from_str(&raw)
        .with_context(|| format!("parsing contribution policy {}", path.display()))?;
    Ok(Some(policy))
}

#[allow(clippy::too_many_arguments)]
fn contribution_preimage(
    version: u32,
    node_id: &str,
    network: &str,
    enabled: bool,
    consent_granted: bool,
    execution_classes: &[String],
    max_cpu_cores: Option<usize>,
    max_memory_gb: Option<u32>,
    max_gpu_percent: Option<u8>,
    hours_per_day: Option<f64>,
    schedule: Option<&str>,
    issued_at_unix: i64,
    nonce: &str,
) -> String {
    format!(
        "hanzo-contribution-v{version}\n{node_id}\n{network}\n{enabled}\n{consent_granted}\n{}\n{}\n{}\n{}\n{}\n{}\n{issued_at_unix}\n{nonce}",
        execution_classes.join(","),
        max_cpu_cores.map(|v| v.to_string()).unwrap_or_default(),
        max_memory_gb.map(|v| v.to_string()).unwrap_or_default(),
        max_gpu_percent.map(|v| v.to_string()).unwrap_or_default(),
        hours_per_day.map(|h| format!("{h:.2}")).unwrap_or_default(),
        schedule.unwrap_or(""),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sign_contribution_policy(
    kp: &Ed25519KeyPair,
    network_name: &str,
    enabled: bool,
    consent_granted: bool,
    execution_classes: Vec<String>,
    max_cpu_cores: Option<usize>,
    max_memory_gb: Option<u32>,
    max_gpu_percent: Option<u8>,
    hours_per_day: Option<f64>,
    schedule: Option<String>,
    issued_at_unix: i64,
    nonce: String,
) -> ContributionPolicy {
    let pub_bytes = kp.public_key().as_ref();
    let node_id = machines::node_id_for_public_key(pub_bytes);
    let public_key_b64 = B64.encode(pub_bytes);
    let preimage = contribution_preimage(
        1,
        &node_id,
        network_name,
        enabled,
        consent_granted,
        &execution_classes,
        max_cpu_cores,
        max_memory_gb,
        max_gpu_percent,
        hours_per_day,
        schedule.as_deref(),
        issued_at_unix,
        &nonce,
    );
    let payload_sha256 = participation::hex_lower(&Sha256::digest(preimage.as_bytes()));
    let sig = kp.sign(payload_sha256.as_bytes());
    ContributionPolicy {
        version: 1,
        node_id,
        public_key_b64,
        network: network_name.to_string(),
        enabled,
        consent_granted,
        execution_classes,
        max_cpu_cores,
        max_memory_gb,
        max_gpu_percent,
        hours_per_day,
        schedule,
        issued_at_unix,
        nonce,
        payload_sha256,
        signature_b64: B64.encode(sig.as_ref()),
    }
}

pub fn verify_contribution_policy(policy: &ContributionPolicy) -> Result<()> {
    if policy.version != 1 {
        bail!("unsupported contribution policy version {}", policy.version);
    }
    let pub_bytes = B64
        .decode(&policy.public_key_b64)
        .context("invalid base64 public_key_b64")?;
    let expected_node_id = machines::node_id_for_public_key(&pub_bytes);
    if expected_node_id != policy.node_id {
        bail!(
            "contribution policy node_id mismatch: claims {}, pubkey hashes to {}",
            policy.node_id,
            expected_node_id
        );
    }
    let preimage = contribution_preimage(
        policy.version,
        &policy.node_id,
        &policy.network,
        policy.enabled,
        policy.consent_granted,
        &policy.execution_classes,
        policy.max_cpu_cores,
        policy.max_memory_gb,
        policy.max_gpu_percent,
        policy.hours_per_day,
        policy.schedule.as_deref(),
        policy.issued_at_unix,
        &policy.nonce,
    );
    let expected_sha = participation::hex_lower(&Sha256::digest(preimage.as_bytes()));
    if expected_sha != policy.payload_sha256 {
        bail!("contribution policy payload_sha256 mismatch (tampered policy)");
    }
    let sig_bytes = B64
        .decode(&policy.signature_b64)
        .context("invalid base64 signature_b64")?;
    UnparsedPublicKey::new(&ED25519, &pub_bytes)
        .verify(policy.payload_sha256.as_bytes(), &sig_bytes)
        .map_err(|_| anyhow!("invalid Ed25519 signature on contribution policy"))
}

fn validate_contribution_bounds(
    max_cpu_cores: Option<usize>,
    max_memory_gb: Option<u32>,
    max_gpu_percent: Option<u8>,
    hours_per_day: Option<f64>,
) -> Result<()> {
    if let Some(cores) = max_cpu_cores {
        if cores == 0 {
            bail!("--max-cpu-cores must be at least 1");
        }
    }
    if let Some(mem) = max_memory_gb {
        if mem == 0 {
            bail!("--max-memory-gb must be at least 1");
        }
    }
    if let Some(pct) = max_gpu_percent {
        if pct == 0 || pct > 100 {
            bail!("--max-gpu-percent must be between 1 and 100");
        }
    }
    if let Some(hours) = hours_per_day {
        if !hours.is_finite() || hours <= 0.0 || hours > 24.0 {
            bail!("--hours-per-day must be greater than 0 and at most 24");
        }
    }
    Ok(())
}

pub fn contribute_status(json_out: bool) -> Result<()> {
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let caps = participation::discover_capabilities_with_key(&kp, &[]);
    let policy = load_contribution_policy()?;

    if let Some(ref p) = policy {
        verify_contribution_policy(p)?;
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "node_id": caps.node_id,
                "configured": policy.is_some(),
                "enabled": policy.as_ref().is_some_and(|p| p.enabled),
                "consent_granted": policy.as_ref().is_some_and(|p| p.consent_granted),
                "policy": policy,
                "capabilities": caps,
            }))?
        );
        return Ok(());
    }

    println!("{}", "Resource Contribution Policy".bold());
    println!("  node_id   {}", caps.node_id.cyan().bold());
    match policy {
        None => {
            println!("  status    {}", "disabled (opt-in required)".dimmed());
            println!("  hint      run `hanzo contribute enable --consent [--max-cpu-cores N] [--max-gpu-percent PCT]`");
        }
        Some(p) => {
            let state_str = if p.enabled {
                "enabled".green().to_string()
            } else {
                "disabled".dimmed().to_string()
            };
            println!("  status    {} (consent={})", state_str, p.consent_granted);
            println!("  network   {}", p.network);
            println!("  classes   {}", p.execution_classes.join(", "));
            if let Some(c) = p.max_cpu_cores {
                println!("  max_cpu   {c} cores");
            }
            if let Some(m) = p.max_memory_gb {
                println!("  max_mem   {m} GiB");
            }
            if let Some(g) = p.max_gpu_percent {
                println!("  max_gpu   {g}%");
            }
            if let Some(h) = p.hours_per_day {
                println!("  hours/day {h:.2}");
            }
            if let Some(ref s) = p.schedule {
                println!("  schedule  {s}");
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn contribute_enable(
    cfg: &Config,
    classes: Vec<String>,
    max_cpu_cores: Option<usize>,
    max_memory_gb: Option<u32>,
    max_gpu_percent: Option<u8>,
    hours_per_day: Option<f64>,
    schedule: Option<String>,
    network_name: Option<String>,
    consent: bool,
    sync_remote: bool,
    json_out: bool,
) -> Result<()> {
    if !consent {
        bail!(
            "resource contribution requires explicit opt-in consent: re-run with `--consent` (or `--yes`) to authorize sharing local compute limits"
        );
    }
    validate_contribution_bounds(max_cpu_cores, max_memory_gb, max_gpu_percent, hours_per_day)?;

    let net = match network_name {
        Some(name) => network::resolve(cfg, &name)
            .ok_or_else(|| anyhow!("unknown network {name:?}. Run `hanzo network list`."))?,
        None => network::active(cfg),
    };
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let caps = participation::discover_capabilities_with_key(&kp, &classes);

    let policy = sign_contribution_policy(
        &kp,
        &net.name,
        true,
        true,
        caps.execution_classes.clone(),
        max_cpu_cores,
        max_memory_gb,
        max_gpu_percent,
        hours_per_day,
        schedule,
        Utc::now().timestamp(),
        participation::random_nonce(),
    );
    verify_contribution_policy(&policy)?;

    let path = contribution_path()?;
    std::fs::write(&path, serde_json::to_vec_pretty(&policy)?)
        .with_context(|| format!("writing contribution policy {}", path.display()))?;

    let mut hanzod_synced = false;
    if let Ok(val) = serde_json::to_value(&policy) {
        if hanzod_call(Method::PUT, "/v1/node/contribute", Some(&val))
            .await
            .is_ok()
        {
            hanzod_synced = true;
        } else if sync_remote {
            bail!("--sync requested, but local hanzod refused or is not running (`hanzo host start`)");
        }
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "policy": policy,
                "hanzod_synced": hanzod_synced,
            }))?
        );
    } else {
        println!(
            "{} contribution enabled on {} (node_id={}, classes={}, synced={})",
            "✓".green(),
            net.name.cyan().bold(),
            policy.node_id.cyan(),
            policy.execution_classes.join(","),
            hanzod_synced
        );
    }
    Ok(())
}

pub async fn contribute_disable(cfg: &Config, json_out: bool) -> Result<()> {
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let existing = load_contribution_policy()?;
    let net_name = existing
        .as_ref()
        .map(|p| p.network.clone())
        .unwrap_or_else(|| network::active(cfg).name);
    let classes = existing
        .as_ref()
        .map(|p| p.execution_classes.clone())
        .unwrap_or_else(|| vec!["cpu".to_string()]);

    let policy = sign_contribution_policy(
        &kp,
        &net_name,
        false,
        false,
        classes,
        None,
        None,
        None,
        None,
        None,
        Utc::now().timestamp(),
        participation::random_nonce(),
    );
    let path = contribution_path()?;
    std::fs::write(&path, serde_json::to_vec_pretty(&policy)?)
        .with_context(|| format!("writing contribution policy {}", path.display()))?;

    let drained = participation::mine_call(Method::DELETE, None)
        .await
        .is_ok();
    let hanzod_synced = hanzod_call(Method::DELETE, "/v1/node/contribute", None)
        .await
        .is_ok();

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "policy": policy,
                "drained_mining": drained,
                "hanzod_synced": hanzod_synced,
            }))?
        );
    } else {
        println!(
            "{} contribution disabled & consent revoked (node_id={})",
            "-".dimmed(),
            policy.node_id.cyan()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local `hanzod` ZAP/HTTP helper
// ---------------------------------------------------------------------------

async fn hanzod_call(method: Method, route: &str, body: Option<&Value>) -> Result<Value> {
    let reply = hanzod_send(method, route, body).await?;
    if !(200..300).contains(&reply.status) {
        let why = reply
            .body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| reply.body.to_string());
        bail!("hanzod refused {route} ({}): {}", reply.status, why);
    }
    Ok(reply.body)
}

#[cfg(unix)]
async fn hanzod_send(
    method: Method,
    route: &str,
    body: Option<&Value>,
) -> Result<hanzo_client::Reply> {
    let sock = dirs::data_local_dir()
        .unwrap_or_default()
        .join("hanzo")
        .join("hanzod.zap.sock");
    crate::zap::send(&sock, &method, route, "", body)
        .await
        .context("hanzod is not running; start it with `hanzo host start`")
}

#[cfg(not(unix))]
async fn hanzod_send(
    method: Method,
    route: &str,
    body: Option<&Value>,
) -> Result<hanzo_client::Reply> {
    use hanzo_client::{Http, Request, Transport};
    let mut req = Request::new(method, format!("http://127.0.0.1:3690{route}"));
    if let Some(b) = body {
        req = req.body(b.clone());
    }
    Http::default()
        .send(req)
        .await
        .context("hanzod is not running; start it with `hanzo host start`")
}

// ---------------------------------------------------------------------------
// Blockchain validator participation (`hanzo validate start|stop|status|stake`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ValidatorStakeEnvelope {
    pub version: u32,
    pub action: String,
    pub node_id: String,
    pub public_key_b64: String,
    pub network: String,
    pub chain_id: u64,
    pub amount: String,
    pub commission_bps: u16,
    pub issued_at_unix: i64,
    pub nonce: String,
    pub payload_sha256: String,
    pub signature_b64: String,
}

#[allow(clippy::too_many_arguments)]
fn validator_stake_preimage(
    version: u32,
    action: &str,
    node_id: &str,
    network: &str,
    chain_id: u64,
    amount: &str,
    commission_bps: u16,
    issued_at_unix: i64,
    nonce: &str,
) -> String {
    format!(
        "hanzo-validator-stake-v{version}\n{action}\n{node_id}\n{network}\n{chain_id}\n{amount}\n{commission_bps}\n{issued_at_unix}\n{nonce}"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sign_validator_stake(
    kp: &Ed25519KeyPair,
    network_name: &str,
    chain_id: u64,
    amount: &str,
    commission_bps: u16,
    issued_at_unix: i64,
    nonce: String,
) -> Result<ValidatorStakeEnvelope> {
    let parsed: f64 = amount
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid stake amount {amount:?}: expected positive decimal number"))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        bail!("stake amount must be positive (got {amount:?})");
    }
    if commission_bps > 10_000 {
        bail!("commission_bps must be <= 10000 (100%), got {commission_bps}");
    }
    let pub_bytes = kp.public_key().as_ref();
    let node_id = machines::node_id_for_public_key(pub_bytes);
    let public_key_b64 = B64.encode(pub_bytes);
    let norm_amount = amount.trim().to_string();
    let preimage = validator_stake_preimage(
        1,
        "stake",
        &node_id,
        network_name,
        chain_id,
        &norm_amount,
        commission_bps,
        issued_at_unix,
        &nonce,
    );
    let payload_sha256 = participation::hex_lower(&Sha256::digest(preimage.as_bytes()));
    let sig = kp.sign(payload_sha256.as_bytes());
    Ok(ValidatorStakeEnvelope {
        version: 1,
        action: "stake".to_string(),
        node_id,
        public_key_b64,
        network: network_name.to_string(),
        chain_id,
        amount: norm_amount,
        commission_bps,
        issued_at_unix,
        nonce,
        payload_sha256,
        signature_b64: B64.encode(sig.as_ref()),
    })
}

pub fn verify_validator_stake(env: &ValidatorStakeEnvelope) -> Result<()> {
    if env.version != 1 {
        bail!("unsupported validator stake envelope version {}", env.version);
    }
    let pub_bytes = B64
        .decode(&env.public_key_b64)
        .context("invalid base64 public_key_b64")?;
    let expected_node_id = machines::node_id_for_public_key(&pub_bytes);
    if expected_node_id != env.node_id {
        bail!(
            "validator stake node_id mismatch: claims {}, pubkey hashes to {}",
            env.node_id,
            expected_node_id
        );
    }
    let preimage = validator_stake_preimage(
        env.version,
        &env.action,
        &env.node_id,
        &env.network,
        env.chain_id,
        &env.amount,
        env.commission_bps,
        env.issued_at_unix,
        &env.nonce,
    );
    let expected_sha = participation::hex_lower(&Sha256::digest(preimage.as_bytes()));
    if expected_sha != env.payload_sha256 {
        bail!("validator stake payload_sha256 mismatch (tampered envelope)");
    }
    let sig_bytes = B64
        .decode(&env.signature_b64)
        .context("invalid base64 signature_b64")?;
    UnparsedPublicKey::new(&ED25519, &pub_bytes)
        .verify(env.payload_sha256.as_bytes(), &sig_bytes)
        .map_err(|_| anyhow!("invalid Ed25519 signature on validator stake envelope"))
}

pub async fn validate_start(
    cfg: &Config,
    network_name: Option<String>,
    commission_bps: u16,
    json_out: bool,
) -> Result<()> {
    if commission_bps > 10_000 {
        bail!("--commission-bps must be <= 10000 (100%)");
    }
    let net = match network_name {
        Some(name) => network::resolve(cfg, &name)
            .ok_or_else(|| anyhow!("unknown network {name:?}. Run `hanzo network list`."))?,
        None => network::active(cfg),
    };
    if !VALIDATOR_NETWORKS.contains(&net.name.as_str()) {
        bail!(
            "validator participation requires one of: {} (active network is {:?})",
            VALIDATOR_NETWORKS.join(", "),
            net.name
        );
    }
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let node_id = machines::node_id(&kp);

    let chain_resp = hanzod_call(
        Method::PUT,
        "/v1/chain",
        Some(&json!({
            "network": net.name,
            "validator": true,
            "node_id": node_id,
            "commission_bps": commission_bps,
        })),
    )
    .await?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "node_id": node_id,
                "network": net.name,
                "chain_id": net.chain_id,
                "commission_bps": commission_bps,
                "chain": chain_resp,
            }))?
        );
    } else {
        println!(
            "{} validator active on {} (node_id={}, commission={:.2}%)",
            "✓".green(),
            net.name.cyan().bold(),
            node_id.cyan(),
            f64::from(commission_bps) / 100.0
        );
    }
    Ok(())
}

pub async fn validate_stop(json_out: bool) -> Result<()> {
    let resp = hanzod_call(Method::DELETE, "/v1/chain", None).await?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp)?);
    } else {
        println!("{} validator stopped", "-".dimmed());
    }
    Ok(())
}

pub async fn validate_status(cfg: &Config, json_out: bool) -> Result<()> {
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let node_id = machines::node_id(&kp);
    let net = network::active(cfg);
    let resp = hanzod_call(Method::GET, "/v1/chain", None).await?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "node_id": node_id,
                "active_network": net.name,
                "chain": resp,
            }))?
        );
        return Ok(());
    }

    let enabled = resp["enabled"].as_bool().unwrap_or(false);
    let running = resp["running"].as_bool().unwrap_or(false);
    let mark = if enabled && running {
        "validating".green()
    } else if enabled {
        "stopped".red()
    } else {
        "off".dimmed()
    };
    println!(
        "{} validator node={} network={}",
        mark,
        node_id.cyan(),
        resp["network"].as_str().unwrap_or(&net.name)
    );
    if let Some(h) = resp["height"].as_u64() {
        println!("  height {h}");
    }
    if let Some(p) = resp["peers"].as_u64() {
        println!("  peers  {p}");
    }
    Ok(())
}

pub async fn validate_stake(
    cfg: &mut Config,
    amount: String,
    network_name: Option<String>,
    commission_bps: u16,
    dry_run: bool,
    json_out: bool,
) -> Result<()> {
    let net = match network_name {
        Some(name) => network::resolve(cfg, &name)
            .ok_or_else(|| anyhow!("unknown network {name:?}. Run `hanzo network list`."))?,
        None => network::active(cfg),
    };
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let envelope = sign_validator_stake(
        &kp,
        &net.name,
        net.chain_id,
        &amount,
        commission_bps,
        Utc::now().timestamp(),
        participation::random_nonce(),
    )?;
    verify_validator_stake(&envelope)?;

    if dry_run {
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "dry_run": true,
                    "stake": envelope,
                }))?
            );
        } else {
            println!(
                "{} dry-run stake {} on {} (node_id={}, commission={:.2}%)",
                "✓".green(),
                envelope.amount.cyan().bold(),
                net.name.cyan(),
                envelope.node_id.cyan(),
                f64::from(envelope.commission_bps) / 100.0
            );
        }
        return Ok(());
    }

    // Prefer local hanzod `/v1/chain/stake`, then fall back to Cloud validator stake API.
    if let Ok(val) = serde_json::to_value(&envelope) {
        if let Ok(resp) = hanzod_call(Method::POST, "/v1/chain/stake", Some(&val)).await {
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!(
                    "{} submitted stake {} to local hanzod (node_id={})",
                    "✓".green(),
                    envelope.amount.cyan().bold(),
                    envelope.node_id.cyan()
                );
            }
            return Ok(());
        }
    }

    let api = net.api.trim_end_matches('/');
    if api.is_empty() {
        bail!("active network {} has no API endpoint and local hanzod is not running", net.name);
    }
    let (_id, tok) = store::active_token(cfg, paths::DEFAULT_BRAND)
        .await?
        .ok_or_else(|| {
            anyhow!("not signed in and local hanzod is unavailable — run `hanzo auth login` or pass `--dry-run`")
        })?;
    let url = format!("{api}/v1/network/validators/{}/stake", envelope.node_id);
    let client = reqwest::Client::new();
    let mut req = client
        .post(&url)
        .bearer_auth(&tok.access_token)
        .json(&envelope);
    if let Some(org) = cfg.org.as_deref() {
        req = req.header("X-Org-Id", org);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("POST {url} failed"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("validator stake refused ({status}): {text}");
    }

    let out: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "stake": envelope }));
    if json_out {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "{} staked {} on {} (node_id={})",
            "✓".green(),
            envelope.amount.cyan().bold(),
            net.name.cyan(),
            envelope.node_id.cyan()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Metered workload receipts, rewards & payout inspection (`hanzo earnings`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEarningsSummary {
    pub model: String,
    pub receipts: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub compute_ms: u64,
}

pub async fn earnings(
    cfg: &mut Config,
    network_filter: Option<String>,
    limit: usize,
    local_only: bool,
    json_out: bool,
) -> Result<()> {
    let key_path = machines::machine_key_path()?;
    let kp = machines::load_or_create_keypair(&key_path)?;
    let node_id = machines::node_id(&kp);
    let net = match network_filter.as_deref() {
        Some(name) => network::resolve(cfg, name)
            .ok_or_else(|| anyhow!("unknown network {name:?}. Run `hanzo network list`."))?,
        None => network::active(cfg),
    };

    let mut receipts = participation::load_receipts().unwrap_or_default();
    if let Some(ref filter) = network_filter {
        receipts.retain(|r| r.network == *filter);
    }

    let total_receipts = receipts.len();
    let total_input_tokens: u64 = receipts.iter().map(|r| r.input_tokens).sum();
    let total_output_tokens: u64 = receipts.iter().map(|r| r.output_tokens).sum();
    let total_compute_ms: u64 = receipts.iter().map(|r| r.compute_ms).sum();

    let mut by_model_map: BTreeMap<String, ModelEarningsSummary> = BTreeMap::new();
    for r in &receipts {
        let entry = by_model_map
            .entry(r.model.clone())
            .or_insert_with(|| ModelEarningsSummary {
                model: r.model.clone(),
                receipts: 0,
                input_tokens: 0,
                output_tokens: 0,
                compute_ms: 0,
            });
        entry.receipts += 1;
        entry.input_tokens += r.input_tokens;
        entry.output_tokens += r.output_tokens;
        entry.compute_ms += r.compute_ms;
    }
    let by_model: Vec<ModelEarningsSummary> = by_model_map.into_values().collect();
    let recent: Vec<_> = receipts.into_iter().rev().take(limit).collect();

    let mut remote_earnings: Option<Value> = None;
    let mut source = "local";
    if !local_only {
        let api = net.api.trim_end_matches('/');
        if !api.is_empty() {
            if let Ok(Some((_id, tok))) = store::active_token(cfg, paths::DEFAULT_BRAND).await {
                let url = format!("{api}/v1/network/mesh/nodes/{node_id}/earnings");
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .unwrap_or_default();
                let mut req = client.get(&url).bearer_auth(&tok.access_token);
                if let Some(org) = cfg.org.as_deref() {
                    req = req.header("X-Org-Id", org);
                }
                if let Ok(resp) = req.send().await {
                    if resp.status().is_success() {
                        if let Ok(val) = resp.json::<Value>().await {
                            remote_earnings = Some(val);
                            source = "cloud+local";
                        }
                    }
                }
            }
        }
    }

    let out = json!({
        "node_id": node_id,
        "network": net.name,
        "source": source,
        "local": {
            "total_receipts": total_receipts,
            "total_input_tokens": total_input_tokens,
            "total_output_tokens": total_output_tokens,
            "total_compute_ms": total_compute_ms,
            "by_model": by_model,
            "recent_receipts": recent,
        },
        "cloud": remote_earnings,
    });

    if json_out {
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!(
        "{} ({} · source={})",
        "Node Earnings & Metered Workloads".bold(),
        net.name.cyan(),
        source.dimmed()
    );
    println!("  node_id        {}", node_id.cyan().bold());
    println!("  receipts       {}", total_receipts);
    println!(
        "  tokens         {} in / {} out",
        total_input_tokens, total_output_tokens
    );
    println!("  compute_ms     {}", total_compute_ms);
    if let Some(ref cloud) = remote_earnings {
        if let Some(bal) = cloud.get("pending_payout").or_else(|| cloud.get("balance")) {
            println!("  cloud_balance  {}", bal);
        }
        if let Some(paid) = cloud.get("total_paid") {
            println!("  total_paid     {}", paid);
        }
    }
    if !by_model.is_empty() {
        println!("\n  {}", "Per-Model Breakdown".bold());
        for m in &by_model {
            println!(
                "    {:<24} {:>4} receipts  {:>8} in / {:>8} out  {}ms",
                m.model, m.receipts, m.input_tokens, m.output_tokens, m.compute_ms
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Declarative infra convergence (`hanzo reconcile`) & rollback preview
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DriftItem {
    pub layer: String,
    pub component: String,
    pub desired: String,
    pub actual: String,
    pub action: String,
}

pub fn compute_reconcile_drift(
    state: &project::DesiredState,
    rows: &[lc_client::PsRow],
) -> Vec<DriftItem> {
    let mut drift = Vec::new();
    let find_running = |layer: &str, name_contains: &str| -> bool {
        rows.iter().any(|r| {
            r.layer.eq_ignore_ascii_case(layer)
                && r.component.to_ascii_lowercase().contains(name_contains)
                && r.status.eq_ignore_ascii_case("running")
        })
    };

    let runtime_running = find_running("infrastructure", "vm")
        || find_running("infrastructure", "k3s")
        || find_running("infrastructure", "runtime");
    if state.runtime.desired_running && !runtime_running {
        drift.push(DriftItem {
            layer: "infrastructure".into(),
            component: "runtime".into(),
            desired: "running".into(),
            actual: "stopped".into(),
            action: "start-runtime".into(),
        });
    }

    let cloud_running = find_running("platform", "cloud");
    if state.platform.cloud_enabled && !cloud_running {
        drift.push(DriftItem {
            layer: "platform".into(),
            component: "cloud".into(),
            desired: "running".into(),
            actual: "stopped".into(),
            action: "apply-cloud-blueprint".into(),
        });
    }

    let engine_running = find_running("platform", "engine");
    if state.platform.engine_enabled && !engine_running {
        drift.push(DriftItem {
            layer: "platform".into(),
            component: "engine".into(),
            desired: "running".into(),
            actual: "stopped".into(),
            action: "start-engine".into(),
        });
    }

    for app in state.apps.values() {
        let app_running = rows.iter().any(|r| {
            r.layer.eq_ignore_ascii_case("application")
                && r.component.eq_ignore_ascii_case(&app.name)
                && r.status.eq_ignore_ascii_case("running")
        });
        if app.desired_running && !app_running {
            drift.push(DriftItem {
                layer: "application".into(),
                component: app.name.clone(),
                desired: "running".into(),
                actual: "stopped".into(),
                action: format!("start-app:{}", app.slug),
            });
        }
    }

    drift
}

pub async fn reconcile(
    cfg: &mut Config,
    dry_run: bool,
    native: bool,
    json_out: bool,
) -> Result<()> {
    let state = project::load_state().unwrap_or_default();
    let rows = lifecycle::status::build_local_ps_rows().await.unwrap_or_default();
    let drift = compute_reconcile_drift(&state, &rows);
    let converged = drift.is_empty();

    if dry_run || converged {
        let out = json!({
            "dry_run": dry_run,
            "converged": converged,
            "drift_count": drift.len(),
            "drift": drift,
            "desired": {
                "runtime_running": state.runtime.desired_running,
                "cloud_enabled": state.platform.cloud_enabled,
                "engine_enabled": state.platform.engine_enabled,
                "apps": state.apps.len(),
            },
        });
        if json_out {
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else if converged {
            println!(
                "{} infrastructure converged (0 drift items across runtime, platform, and {} app(s))",
                "✓".green(),
                state.apps.len()
            );
        } else {
            println!(
                "{} {} drift item(s) detected (dry-run; re-run without `--dry-run` to converge):",
                "!".yellow().bold(),
                drift.len()
            );
            for d in &drift {
                println!(
                    "  [{}] {}: desired={} actual={} -> {}",
                    d.layer.dimmed(),
                    d.component.cyan(),
                    d.desired.green(),
                    d.actual.red(),
                    d.action
                );
            }
        }
        return Ok(());
    }

    // Attempt hanzod reconciliation first, then apply local blueprint if needed.
    let hanzod_outcome = lc_client::call_lifecycle(
        Some(cfg),
        Method::POST,
        "reconcile",
        Some(json!({ "native": native })),
        false,
    )
    .await;

    let handled_by_hanzod = matches!(hanzod_outcome, Ok(lc_client::HanzodOutcome::Handled(_)));
    if !handled_by_hanzod {
        let boot = resources::boot_from_state(&state);
        let use_native = native || state.runtime.backend == "native-linux";
        let mode = if state.platform.engine_enabled && !state.platform.cloud_enabled {
            lifecycle::UpMode::AiOnly
        } else if !state.apps.is_empty() {
            lifecycle::UpMode::Full
        } else {
            lifecycle::UpMode::CloudOnly
        };
        lifecycle::env_up(cfg, boot, mode, None, false, true, use_native, None).await?;
    }

    let post_rows = lifecycle::status::build_local_ps_rows().await.unwrap_or_default();
    let remaining = compute_reconcile_drift(&state, &post_rows);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "dry_run": false,
                "handled_by_hanzod": handled_by_hanzod,
                "initial_drift_count": drift.len(),
                "remaining_drift_count": remaining.len(),
                "converged": remaining.is_empty(),
                "remaining_drift": remaining,
            }))?
        );
    } else {
        println!(
            "{} reconciled {} drift item(s) (remaining: {})",
            "✓".green(),
            drift.len(),
            remaining.len()
        );
    }
    Ok(())
}

pub async fn rollback(cfg: &mut Config, dry_run: bool, json_out: bool) -> Result<()> {
    if !dry_run {
        return lifecycle::env_rollback(cfg).await;
    }
    let path = provision::journal_path()?;
    match provision::rollback_target(&path) {
        Ok(target) => {
            let out = json!({
                "dry_run": true,
                "available": true,
                "digest": target.digest(),
                "cloud": target.cloud,
                "mode": target.mode,
                "native": target.native,
                "app": target.app,
            });
            if json_out {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "{} rollback target available: Cloud {} in {} mode ({})",
                    "↺".cyan(),
                    target.cloud,
                    target.mode,
                    target.digest().dimmed()
                );
            }
            Ok(())
        }
        Err(err) => {
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "dry_run": true,
                        "available": false,
                        "reason": err.to_string(),
                    }))?
                );
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Unified provenance & gate verification (`hanzo verify`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn verify(
    cfg: &mut Config,
    file: Option<PathBuf>,
    releases: bool,
    attest: bool,
    offline: bool,
    max_age_secs: i64,
    check_replay: bool,
    json_out: bool,
) -> Result<()> {
    if let Some(receipt_file) = file {
        return participation::proof_verify(receipt_file, max_age_secs, check_replay, json_out);
    }
    if releases {
        if offline {
            bail!("--releases cannot be combined with --offline");
        }
        return doctor::run(cfg, true, false, false).await;
    }
    if attest {
        return up::attest();
    }

    let mut checks: Vec<VerifyCheck> = Vec::new();

    // 1. Machine Ed25519 identity binding
    match machines::machine_key_path().and_then(|p| machines::load_or_create_keypair(&p)) {
        Ok(kp) => {
            let pub_bytes = kp.public_key().as_ref();
            let nid = machines::node_id_for_public_key(pub_bytes);
            let ok = nid.starts_with("node-") && pub_bytes.len() == 32;
            checks.push(VerifyCheck {
                name: "node_identity".into(),
                passed: ok,
                detail: format!("Ed25519 keypair valid ({nid})"),
            });
        }
        Err(err) => checks.push(VerifyCheck {
            name: "node_identity".into(),
            passed: false,
            detail: format!("identity error: {err}"),
        }),
    }

    // 2. Cryptographic verification of every locally recorded compute receipt
    match participation::load_receipts() {
        Ok(receipts) => {
            let now = Utc::now().timestamp();
            let mut invalid = Vec::new();
            for r in &receipts {
                if let Err(err) = participation::verify_receipt_at(r, now, 0, None) {
                    invalid.push(format!("{}: {err}", r.receipt_id));
                }
            }
            if invalid.is_empty() {
                checks.push(VerifyCheck {
                    name: "receipts_ledger".into(),
                    passed: true,
                    detail: format!("{} receipt(s) cryptographically verified", receipts.len()),
                });
            } else {
                checks.push(VerifyCheck {
                    name: "receipts_ledger".into(),
                    passed: false,
                    detail: format!("{} invalid receipt(s): {}", invalid.len(), invalid.join("; ")),
                });
            }
        }
        Err(err) => checks.push(VerifyCheck {
            name: "receipts_ledger".into(),
            passed: false,
            detail: format!("corrupt receipts ledger: {err}"),
        }),
    }

    // 3. Contribution consent policy signature (if configured)
    match load_contribution_policy() {
        Ok(Some(policy)) => match verify_contribution_policy(&policy) {
            Ok(()) => checks.push(VerifyCheck {
                name: "contribution_policy".into(),
                passed: true,
                detail: format!(
                    "signed consent valid (enabled={}, network={})",
                    policy.enabled, policy.network
                ),
            }),
            Err(err) => checks.push(VerifyCheck {
                name: "contribution_policy".into(),
                passed: false,
                detail: err.to_string(),
            }),
        },
        Ok(None) => checks.push(VerifyCheck {
            name: "contribution_policy".into(),
            passed: true,
            detail: "no contribution policy configured (default opt-out)".into(),
        }),
        Err(err) => checks.push(VerifyCheck {
            name: "contribution_policy".into(),
            passed: false,
            detail: err.to_string(),
        }),
    }

    // 4. Lifecycle desired-state schema integrity
    match project::load_state() {
        Ok(state) => checks.push(VerifyCheck {
            name: "lifecycle_state".into(),
            passed: true,
            detail: format!(
                "desired state valid (runtime_desired={}, cloud={}, apps={})",
                state.runtime.desired_running,
                state.platform.cloud_enabled,
                state.apps.len()
            ),
        }),
        Err(err) => checks.push(VerifyCheck {
            name: "lifecycle_state".into(),
            passed: false,
            detail: format!("invalid lifecycle desired state: {err}"),
        }),
    }

    let all_passed = checks.iter().all(|c| c.passed);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "verified": all_passed,
                "offline": offline,
                "checks": checks,
            }))?
        );
    } else {
        println!("{}", "Hanzo Provenance & Integrity Verification".bold());
        for c in &checks {
            let badge = if c.passed {
                "PASS".green().bold()
            } else {
                "FAIL".red().bold()
            };
            println!("  {} {:<22} {}", badge, c.name, c.detail);
        }
    }

    if !all_passed {
        bail!("one or more verification checks failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_keypair(dir: &std::path::Path) -> Ed25519KeyPair {
        machines::load_or_create_keypair(&dir.join("source-key.ed25519")).unwrap()
    }

    #[test]
    fn contribution_policy_signs_and_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let kp = temp_keypair(dir.path());
        let mut policy = sign_contribution_policy(
            &kp,
            "mainnet",
            true,
            true,
            vec!["cpu".into(), "inference".into()],
            Some(4),
            Some(16),
            Some(60),
            Some(8.0),
            Some("off-peak".into()),
            1_700_000_000,
            "nonce-contrib-1".into(),
        );
        verify_contribution_policy(&policy).expect("valid policy verifies");

        policy.max_gpu_percent = Some(100);
        assert!(
            verify_contribution_policy(&policy).is_err(),
            "tampered GPU limit must fail verification"
        );
    }

    #[test]
    fn contribution_bounds_validation_rejects_out_of_range() {
        assert!(validate_contribution_bounds(Some(0), None, None, None).is_err());
        assert!(validate_contribution_bounds(None, Some(0), None, None).is_err());
        assert!(validate_contribution_bounds(None, None, Some(0), None).is_err());
        assert!(validate_contribution_bounds(None, None, Some(101), None).is_err());
        assert!(validate_contribution_bounds(None, None, None, Some(0.0)).is_err());
        assert!(validate_contribution_bounds(None, None, None, Some(24.5)).is_err());
        assert!(validate_contribution_bounds(Some(4), Some(16), Some(80), Some(12.0)).is_ok());
    }

    #[test]
    fn validator_stake_envelope_signs_validates_and_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let kp = temp_keypair(dir.path());

        assert!(sign_validator_stake(&kp, "mainnet", 36963, "0", 500, 1_700_000_000, "n1".into()).is_err());
        assert!(sign_validator_stake(&kp, "mainnet", 36963, "-5", 500, 1_700_000_000, "n2".into()).is_err());
        assert!(sign_validator_stake(&kp, "mainnet", 36963, "100", 10_001, 1_700_000_000, "n3".into()).is_err());

        let mut env = sign_validator_stake(
            &kp,
            "mainnet",
            36963,
            "2500.5",
            500,
            1_700_000_000,
            "nonce-stake-1".into(),
        )
        .expect("valid stake signs");
        verify_validator_stake(&env).expect("fresh stake verifies");

        env.amount = "999999".into();
        assert!(
            verify_validator_stake(&env).is_err(),
            "tampered stake amount must fail verification"
        );
    }

    #[test]
    fn compute_reconcile_drift_detects_missing_runtime_and_cloud() {
        let mut state = project::DesiredState::default();
        state.runtime.desired_running = true;
        state.platform.cloud_enabled = true;
        state.platform.engine_enabled = false;

        let drift = compute_reconcile_drift(&state, &[]);
        assert_eq!(drift.len(), 2);
        assert_eq!(drift[0].component, "runtime");
        assert_eq!(drift[1].component, "cloud");

        let running_rows = vec![
            lc_client::PsRow {
                component: "hanzo-vm".into(),
                layer: "infrastructure".into(),
                status: "Running".into(),
                detail: String::new(),
                namespace: None,
                endpoint: None,
            },
            lc_client::PsRow {
                component: "cloud".into(),
                layer: "platform".into(),
                status: "Running".into(),
                detail: String::new(),
                namespace: Some("hanzo".into()),
                endpoint: Some("http://127.0.0.1:36930".into()),
            },
        ];
        assert!(compute_reconcile_drift(&state, &running_rows).is_empty());
    }
}
