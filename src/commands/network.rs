//! `hanzo network` — the ONE network model, shared with the console + cloud.
//!
//! Built-in networks mirror the console selector (mainnet/testnet/devnet/local)
//! and the fabric truth in `~/work/hanzo/node` (hanzo-mining `NetworkType`):
//! Hanzo is a sovereign L1, so `network_id == chain_id`. Canonical Chain IDs and
//! RPC hosts come from `universe/chain.yaml` / genesis: mainnet 36963 @
//! `api.hanzo.network`, testnet 36962 @ `api.hanzo-test.network`, devnet 36964 @
//! `api.hanzo-dev.network`; local is the 1337 localnet convention @ localhost:9630.
//! Custom/sovereign networks are added with `network add` and persisted in config.
//!
//! Each network has its own cloud, so its own API: mainnet api.hanzo.ai (live money),
//! testnet api-test.hanzo.ai (mainnet's release, Square sandbox), devnet
//! api-dev.hanzo.ai (the `dev` branch, Square sandbox). Selecting testnet or devnet
//! therefore never reaches production's books.
//!
//! And its own issuer, the one its API trusts: hanzo.ai for mainnet and testnet,
//! which runs mainnet's release, and id-dev.hanzo.ai for devnet, which runs code
//! no review has passed and so never sees a production credential. The issuer
//! picks the realm every identity is filed and found under (`iam::paths::realm`),
//! so a credential one network's issuer signed is never sent to another's API.

use crate::commands::product::Seam;
use crate::config::{Config, StoredNetwork};
use crate::iam::{paths::DEFAULT_BRAND, store};
use anyhow::{bail, Result};
use colored::*;
use hanzo_client::Method;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

const HANZOD_WORKER_URL: &str = "http://127.0.0.1:3690/v1/node/worker";
const HANZOD_MODELS_URL: &str = "http://127.0.0.1:3690/v1/models";

/// Default active network when none is selected.
pub const DEFAULT: &str = "mainnet";

/// The built-in networks. Sovereign L1 ⇒ `network_id == chain_id`.
pub fn builtins() -> Vec<StoredNetwork> {
    vec![
        StoredNetwork {
            name: "mainnet".into(),
            label: "Hanzo Mainnet".into(),
            network_id: 36963,
            chain_id: 36963,
            rpc: "https://api.hanzo.network/v1/chain/hanzo/rpc".into(),
            api: "https://api.hanzo.ai".into(),
            iam: Some("https://hanzo.ai".into()),
            explorer: Some("https://explorer.hanzo.network".into()),
        },
        StoredNetwork {
            name: "testnet".into(),
            label: "Hanzo Testnet".into(),
            network_id: 36962,
            chain_id: 36962,
            rpc: "https://api.hanzo-test.network/v1/chain/hanzo/rpc".into(),
            api: "https://api-test.hanzo.ai".into(),
            iam: Some("https://hanzo.ai".into()),
            explorer: Some("https://explore.hanzo-test.network".into()),
        },
        StoredNetwork {
            name: "devnet".into(),
            label: "Hanzo Devnet".into(),
            network_id: 36964,
            chain_id: 36964,
            rpc: "https://api.hanzo-dev.network/v1/chain/hanzo/rpc".into(),
            api: "https://api-dev.hanzo.ai".into(),
            iam: Some("https://id-dev.hanzo.ai".into()),
            explorer: Some("https://explore.hanzo-dev.network".into()),
        },
        StoredNetwork {
            name: "local".into(),
            label: "Hanzo Local".into(),
            network_id: 1337,
            chain_id: 1337,
            rpc: "http://localhost:9630/v1/chain/c/rpc".into(),
            api: "http://localhost:3690".into(),
            iam: Some("https://hanzo.ai".into()),
            explorer: None,
        },
    ]
}

/// True when `name` is a built-in network.
pub fn is_builtin(name: &str) -> bool {
    builtins().iter().any(|n| n.name == name)
}

/// Resolve a network by name — a custom override wins over a built-in, except
/// in which API and issuer the name means: an override moves a built-in's chain
/// endpoints, never where its credentials go.
pub fn resolve(cfg: &Config, name: &str) -> Option<StoredNetwork> {
    let builtin = builtins().into_iter().find(|n| n.name == name);
    let custom = cfg.network.custom.iter().find(|n| n.name == name).cloned();
    match (custom, builtin) {
        (Some(mut over), Some(builtin)) => {
            over.api = builtin.api;
            over.iam = builtin.iam;
            Some(over)
        }
        (custom, builtin) => custom.or(builtin),
    }
}

/// The active network: the one this invocation is bound to, else the selected
/// one, else the default (mainnet). A bound network that no longer resolves (a
/// custom one removed meanwhile) is not replaced by another: it is answered with
/// no API and no issuer, so nothing is sent anywhere.
pub fn active(cfg: &Config) -> StoredNetwork {
    if let Some(name) = cfg.network.bound.as_deref() {
        return resolve(cfg, name).unwrap_or_else(|| StoredNetwork {
            name: name.to_string(),
            label: name.to_string(),
            network_id: 0,
            chain_id: 0,
            rpc: String::new(),
            api: String::new(),
            iam: None,
            explorer: None,
        });
    }
    let name = cfg.network.active.as_deref().unwrap_or(DEFAULT);
    resolve(cfg, name).unwrap_or_else(|| {
        resolve(cfg, DEFAULT).expect("DEFAULT network must exist among built-ins")
    })
}

/// Bind this invocation to `name`, which must resolve.
pub fn bind(cfg: &mut Config, name: &str) -> Result<()> {
    if resolve(cfg, name).is_none() {
        bail!("unknown network {name:?}. Run `hanzo network list`.");
    }
    cfg.network.bound = Some(name.to_string());
    Ok(())
}

/// All networks (built-ins with custom overrides applied, then extra customs).
fn all(cfg: &Config) -> Vec<StoredNetwork> {
    let mut out: Vec<StoredNetwork> = builtins()
        .into_iter()
        .map(|b| resolve(cfg, &b.name).unwrap_or(b))
        .collect();
    for c in &cfg.network.custom {
        if !out.iter().any(|n| n.name == c.name) {
            out.push(c.clone());
        }
    }
    out
}

fn print_row(n: &StoredNetwork, active_name: &str) {
    let marker = if n.name == active_name {
        "*".green().bold()
    } else {
        " ".normal()
    };
    let sovereign = if n.network_id == n.chain_id {
        "sovereign".dimmed()
    } else {
        "".normal()
    };
    println!(
        "{} {:<10} {:<16} net={:<7} chain={:<7} {}",
        marker,
        n.name.cyan().bold(),
        n.label,
        n.network_id.to_string(),
        n.chain_id.to_string(),
        sovereign,
    );
    println!("             rpc {}", n.rpc.dimmed());
    println!("             api {}", n.api.dimmed());
    println!("             iam {}", issuer(n).dimmed());
}

/// The issuer a network signs in at, or what naming none means.
fn issuer(n: &StoredNetwork) -> String {
    n.iam
        .clone()
        .unwrap_or_else(|| "none — no credential is sent".to_string())
}

/// `hanzo network list`
pub fn list(cfg: &Config) -> Result<()> {
    let active_name = active(cfg).name;
    println!("{}", "Networks (* = active)".bold());
    for n in all(cfg) {
        let is_custom = cfg.network.custom.iter().any(|c| c.name == n.name);
        print_row(&n, &active_name);
        if is_custom {
            println!("             {}", "custom".yellow());
        }
    }
    Ok(())
}

/// `hanzo network current`
pub fn current(cfg: &Config) -> Result<()> {
    let n = active(cfg);
    println!("{} {}", n.name.cyan().bold(), n.label);
    println!("  network_id {}", n.network_id);
    println!("  chain_id   {}", n.chain_id);
    println!("  rpc        {}", n.rpc);
    println!("  api        {}", n.api);
    println!("  iam        {}", issuer(&n));
    if let Some(e) = &n.explorer {
        println!("  explorer   {}", e);
    }
    if n.network_id == n.chain_id {
        println!("  {}", "sovereign L1 (network_id == chain_id)".dimmed());
    }
    Ok(())
}

/// `hanzo network use <name>`
pub fn use_network(cfg: &mut Config, name: String) -> Result<()> {
    if resolve(cfg, &name).is_none() {
        bail!(
            "unknown network {:?}. Run `hanzo network list`, or add it with `hanzo network add`.",
            name
        );
    }
    cfg.update(|c| {
        c.network.active = Some(name.clone());
        Ok(())
    })?;
    let n = resolve(cfg, &name).expect("resolved above");
    println!(
        "{} active network {} ({})",
        "✓".green(),
        name.cyan().bold(),
        n.label
    );
    Ok(())
}

/// `hanzo network add <name> --network-id … [--chain-id …] --rpc … --api … [--iam …] [--explorer …]`
#[allow(clippy::too_many_arguments)]
pub fn add(
    cfg: &mut Config,
    name: String,
    network_id: u64,
    chain_id: Option<u64>,
    rpc: String,
    api: String,
    iam: Option<String>,
    explorer: Option<String>,
    label: Option<String>,
    set_active: bool,
) -> Result<()> {
    if is_builtin(&name) {
        bail!(
            "{:?} is a built-in network name — pick another for a custom network.",
            name
        );
    }
    // Refused here, where it was typed, rather than at the first sign-in.
    if let Some(iam) = &iam {
        crate::iam::paths::realm(crate::iam::paths::DEFAULT_BRAND, iam)?;
    }
    // Sovereign L1: chain_id defaults to network_id (one ID per env per L1).
    let chain_id = chain_id.unwrap_or(network_id);
    let net = StoredNetwork {
        name: name.clone(),
        label: label.unwrap_or_else(|| name.clone()),
        network_id,
        chain_id,
        rpc,
        api,
        iam,
        explorer,
    };
    // Upsert by name, against fresh on-disk state (`update` re-reads, so an edit
    // out here would just be discarded).
    cfg.update(|c| {
        c.network.custom.retain(|x| x.name != net.name);
        c.network.custom.push(net.clone());
        if set_active {
            c.network.active = Some(name.clone());
        }
        Ok(())
    })?;
    if network_id == chain_id {
        println!(
            "{} added sovereign network {} (network_id == chain_id == {})",
            "✓".green(),
            name.cyan().bold(),
            chain_id
        );
    } else {
        println!(
            "{} added network {} (network_id {}, chain_id {})",
            "✓".green(),
            name.cyan().bold(),
            network_id,
            chain_id
        );
    }
    if set_active {
        println!("  {} now active", name.cyan());
    }
    Ok(())
}

/// Live EVM JSON-RPC reachability snapshot.
#[derive(Debug, Clone, Serialize, Default)]
pub struct RpcProbe {
    pub online: bool,
    pub relaunching: bool,
    pub status_code: Option<u16>,
    pub chain_id: Option<u64>,
    pub block_number: Option<u64>,
    pub message: Option<String>,
}

impl RpcProbe {
    pub fn summary(&self) -> String {
        if self.online {
            let cid = self
                .chain_id
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".into());
            let blk = self
                .block_number
                .map(|b| format!(" block {b}"))
                .unwrap_or_default();
            format!("online (chainId {cid}{blk})")
        } else if self.relaunching {
            format!(
                "relaunching (HTTP {}){}",
                self.status_code.unwrap_or(503),
                self.message
                    .as_deref()
                    .map(|m| format!(" — {m}"))
                    .unwrap_or_default()
            )
        } else {
            format!(
                "unreachable{}",
                self.message
                    .as_deref()
                    .map(|m| format!(" — {m}"))
                    .unwrap_or_default()
            )
        }
    }
}

pub(crate) fn parse_hex_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

pub(crate) fn parse_rpc_response(status: u16, body: &str) -> RpcProbe {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    if let Some(v) = parsed.as_ref() {
        if v.get("status").and_then(Value::as_str) == Some("relaunching") {
            return RpcProbe {
                online: false,
                relaunching: true,
                status_code: Some(status),
                chain_id: v.get("chainId").and_then(Value::as_u64),
                block_number: None,
                message: v
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            };
        }
        if let Some(res) = v.get("result").and_then(Value::as_str) {
            if let Some(cid) = parse_hex_u64(res) {
                return RpcProbe {
                    online: (200..300).contains(&status),
                    relaunching: false,
                    status_code: Some(status),
                    chain_id: Some(cid),
                    block_number: None,
                    message: None,
                };
            }
        }
    }
    RpcProbe {
        online: false,
        relaunching: false,
        status_code: Some(status),
        chain_id: None,
        block_number: None,
        message: Some(format!("HTTP {status}")),
    }
}

/// Probe `rpc_url` via `eth_chainId` + `eth_blockNumber`.
pub async fn probe_rpc(client: &reqwest::Client, rpc_url: &str) -> RpcProbe {
    let req = json!({"jsonrpc": "2.0", "method": "eth_chainId", "params": [], "id": 1});
    let resp = match client.post(rpc_url).json(&req).send().await {
        Ok(r) => r,
        Err(e) => {
            return RpcProbe {
                message: Some(e.to_string()),
                ..Default::default()
            };
        }
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let mut probe = parse_rpc_response(status, &body);
    if probe.online {
        let blk_req = json!({"jsonrpc": "2.0", "method": "eth_blockNumber", "params": [], "id": 2});
        if let Ok(br) = client.post(rpc_url).json(&blk_req).send().await {
            if let Ok(v) = br.json::<Value>().await {
                if let Some(hex) = v.get("result").and_then(Value::as_str) {
                    probe.block_number = parse_hex_u64(hex);
                }
            }
        }
    }
    probe
}

async fn fetch_json(client: &reqwest::Client, url: &str) -> Option<Value> {
    client
        .get(url)
        .send()
        .await
        .ok()?
        .json::<Value>()
        .await
        .ok()
}

fn hanzod_config_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("hanzo").join("hanzod.json"))
}

fn update_hanzod_worker_limits(
    max_gpu_util: Option<f64>,
    when_idle_only: Option<bool>,
) -> Result<Option<PathBuf>> {
    if max_gpu_util.is_none() && when_idle_only.is_none() {
        return Ok(None);
    }
    if let Some(pct) = max_gpu_util {
        if !(1.0..=100.0).contains(&pct) {
            bail!("--max-gpu-util must be between 1 and 100 (got {pct})");
        }
    }
    let Some(path) = hanzod_config_path() else {
        bail!("cannot determine local data directory for hanzod.json");
    };
    let mut root = if path.is_file() {
        let raw = std::fs::read_to_string(&path)?;
        serde_json::from_str::<Value>(&raw)?
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        json!({})
    };
    let Some(obj) = root.as_object_mut() else {
        bail!("{} must contain a JSON object", path.display());
    };
    let worker = obj
        .entry("tasks_worker")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("`tasks_worker` in {} is not an object", path.display()))?;
    worker.insert("enabled".into(), Value::Bool(true));
    if let Some(pct) = max_gpu_util {
        worker.insert("max_gpu_util_pct".into(), json!(pct));
    }
    if let Some(idle) = when_idle_only {
        worker.insert("when_idle_only".into(), Value::Bool(idle));
    }
    let formatted = format!("{}\n", serde_json::to_string_pretty(&root)?);
    std::fs::write(&path, formatted)?;
    Ok(Some(path))
}

/// Options for `hanzo network join`.
pub struct JoinOpts {
    pub mainnet: bool,
    pub testnet: bool,
    pub devnet: bool,
    pub local: bool,
    pub network: Option<String>,
    pub max_gpu_util: Option<f64>,
    pub when_idle_only: Option<bool>,
    pub json: bool,
}

fn pick_join_target(opts: &JoinOpts) -> Result<Option<String>> {
    let mut picks: Vec<String> = Vec::new();
    if opts.mainnet {
        picks.push("mainnet".into());
    }
    if opts.testnet {
        picks.push("testnet".into());
    }
    if opts.devnet {
        picks.push("devnet".into());
    }
    if opts.local {
        picks.push("local".into());
    }
    if let Some(name) = &opts.network {
        picks.push(name.clone());
    }
    if picks.len() > 1 {
        bail!("specify at most one of --mainnet, --testnet, --devnet, --local, or --network");
    }
    Ok(picks.into_iter().next())
}

/// `hanzo network join [--mainnet|--testnet|--devnet|--local|--network <NAME>]`
pub async fn join(cfg: &mut Config, opts: JoinOpts) -> Result<()> {
    if let Some(target_name) = pick_join_target(&opts)? {
        if resolve(cfg, &target_name).is_none() {
            bail!("unknown network {target_name:?}. Run `hanzo network list`.");
        }
        cfg.update(|c| {
            c.network.active = Some(target_name.clone());
            Ok(())
        })?;
        cfg.network.bound = Some(target_name);
    }

    let net = active(cfg);
    let updated_hanzod_cfg =
        update_hanzod_worker_limits(opts.max_gpu_util, opts.when_idle_only)?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let (rpc, worker, signed_in) = tokio::join!(
        probe_rpc(&client, &net.rpc),
        fetch_json(&client, HANZOD_WORKER_URL),
        store::active_token(cfg, DEFAULT_BRAND),
    );
    let auth_owner = signed_in
        .ok()
        .flatten()
        .map(|(id, _)| id.owner);

    let worker_linked = worker
        .as_ref()
        .and_then(|w| w.get("linked").and_then(Value::as_bool))
        .unwrap_or(false);
    let worker_id = worker
        .as_ref()
        .and_then(|w| w.get("worker_id").and_then(Value::as_str))
        .map(ToString::to_string);

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "network": net.name,
                "chain_id": net.chain_id,
                "rpc": net.rpc,
                "api": net.api,
                "rpc_probe": rpc,
                "authenticated_owner": auth_owner,
                "hanzod_worker": worker,
                "hanzod_config_updated": updated_hanzod_cfg,
            }))?
        );
        return Ok(());
    }

    println!(
        "{} ({}, chain {})",
        "Hanzo Network".bold(),
        net.name.cyan(),
        net.chain_id
    );
    println!("  RPC:      {} — {}", net.rpc.dimmed(), rpc.summary());
    println!("  API:      {}", net.api.dimmed());
    println!(
        "  Auth:     {}",
        auth_owner
            .as_deref()
            .map(|o| format!("signed in ({o})").green().to_string())
            .unwrap_or_else(|| "not signed in — run `hanzo auth login`".yellow().to_string())
    );
    match &worker {
        Some(w) => {
            let weaving = w
                .get("gpu_weaving")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let max_util = w
                .get("max_gpu_util_pct")
                .and_then(Value::as_f64)
                .map(|v| format!("{v:.0}%"))
                .unwrap_or_else(|| "?".into());
            let idle = w
                .get("when_idle_only")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            println!(
                "  Node:     {} (linked={worker_linked}, gpu_weaving={weaving}, max_gpu_util={max_util}, when_idle_only={idle})",
                worker_id.as_deref().unwrap_or("hanzod").cyan()
            );
        }
        None => println!(
            "  Node:     {} (start with `hanzo up` or `systemctl --user start hanzo-hanzod`)",
            "hanzod not reachable on 127.0.0.1:3690".yellow()
        ),
    }
    if let Some(p) = updated_hanzod_cfg {
        println!("  Limits:   updated {}", p.display());
    }
    if rpc.relaunching {
        println!(
            "  Note:     {} is currently relaunching (`HTTP 503`); local GPU contribution uses {} while mainnet genesis finalizes.",
            net.name,
            worker
                .as_ref()
                .and_then(|w| w.get("cloud_api").and_then(Value::as_str))
                .unwrap_or(&net.api)
        );
    }
    Ok(())
}

/// `hanzo network resources [--json]`
pub async fn resources(cfg: &Config, json_out: bool) -> Result<()> {
    let net = active(cfg);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let (worker, models) = tokio::join!(
        fetch_json(&client, HANZOD_WORKER_URL),
        fetch_json(&client, HANZOD_MODELS_URL),
    );
    let Some(w) = worker else {
        bail!("local `hanzod` is not reachable at {HANZOD_WORKER_URL}; start it with `hanzo up`");
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "network": net.name,
                "worker": w,
                "models": models,
            }))?
        );
        return Ok(());
    }

    let host = w.get("hostname").and_then(Value::as_str).unwrap_or("local");
    let arch = w.get("arch").and_then(Value::as_str).unwrap_or("?");
    let cpus = w.get("cpus").and_then(Value::as_u64).unwrap_or(0);
    let mem_avail = w
        .get("memory_available_gib")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mem_tot = w
        .get("memory_total_gib")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    println!(
        "{} — {} ({}, {} CPUs, RAM {:.1}/{:.1} GiB avail)",
        "Hanzo Network Resources".bold(),
        host.cyan(),
        arch,
        cpus,
        mem_avail,
        mem_tot
    );
    if let Some(gpus) = w.get("gpus").and_then(Value::as_array) {
        for g in gpus {
            let name = g.get("name").and_then(Value::as_str).unwrap_or("GPU");
            let garch = g.get("arch").and_then(Value::as_str).unwrap_or("?");
            let vram = g
                .get("memoryTotal")
                .and_then(Value::as_str)
                .unwrap_or("unified");
            println!("  GPU:        {name} ({garch}, {vram})");
        }
    }
    let weaving = w
        .get("gpu_weaving")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let max_util = w
        .get("max_gpu_util_pct")
        .and_then(Value::as_f64)
        .unwrap_or(75.0);
    let active_models = w
        .pointer("/engine/active_models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    println!(
        "  Engine:     active_models=[{active_models}], gpu_weaving={weaving}, cap={max_util:.0}%"
    );
    if let Some(reason) = w.get("busy_reason").and_then(Value::as_str) {
        println!("  Notice:     {reason}");
    }
    Ok(())
}

/// `hanzo network workloads [--json]`
pub async fn workloads(cfg: &mut Config, json_out: bool) -> Result<()> {
    let net = active(cfg);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()?;
    let worker = fetch_json(&client, HANZOD_WORKER_URL).await;

    let mut queue_summary: Option<Value> = None;
    let mut fleet_summary: Option<Value> = None;
    if let Ok(seam) = Seam::open(cfg, DEFAULT_BRAND).await {
        if !seam.token.is_empty() {
            let (q_res, f_res) = tokio::join!(
                seam.send(Method::GET, "/v1/research/queue", &[], None),
                seam.send(Method::GET, "/v1/compute/fleet/workers", &[], None),
            );
            if let Ok(r) = q_res {
                if (200..300).contains(&r.status) {
                    queue_summary = Some(r.body);
                }
            }
            if let Ok(r) = f_res {
                if (200..300).contains(&r.status) {
                    fleet_summary = Some(r.body);
                }
            }
        }
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "network": net.name,
                "worker": worker,
                "research_queue": queue_summary,
                "fleet_workers": fleet_summary,
            }))?
        );
        return Ok(());
    }

    println!(
        "{} ({})",
        "Hanzo Network Workloads".bold(),
        net.name.cyan()
    );
    if let Some(w) = &worker {
        let wid = w.get("worker_id").and_then(Value::as_str).unwrap_or("?");
        let linked = w.get("linked").and_then(Value::as_bool).unwrap_or(false);
        let sse = w
            .get("sse_connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let claimed = w
            .pointer("/metrics/jobs_claimed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let done = w
            .pointer("/metrics/jobs_completed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        println!(
            "  Local Worker: {wid} (linked={linked}, sse={sse}, claimed={claimed}, completed={done})"
        );
        if let Some(qs) = w.get("queues").and_then(Value::as_array) {
            let qlist: Vec<&str> = qs.iter().filter_map(Value::as_str).collect();
            println!("  Queues:       {}", qlist.join(", "));
        }
    } else {
        println!("  Local Worker: hanzod not reachable on 127.0.0.1:3690");
    }
    if let Some(q) = &queue_summary {
        let count = q
            .pointer("/data/items")
            .or_else(|| q.get("items"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        println!("  Research Queue: {count} item(s) on {}", net.api);
    }
    if let Some(f) = &fleet_summary {
        let count = f
            .pointer("/data/workers")
            .or_else(|| f.get("workers"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        println!("  Fleet Workers:  {count} worker(s) on {}", net.api);
    }
    Ok(())
}

/// `hanzo network earnings [--json]`
pub async fn earnings(cfg: &mut Config, json_out: bool) -> Result<()> {
    let net = active(cfg);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let rpc = probe_rpc(&client, &net.rpc).await;

    let mut rules_status: Option<u16> = None;
    let mut rules: Option<Value> = None;
    if let Ok(seam) = Seam::open(cfg, DEFAULT_BRAND).await {
        if let Ok(reply) = seam.send(Method::GET, "/v1/reward/rules", &[], None).await {
            rules_status = Some(reply.status);
            if (200..300).contains(&reply.status) {
                rules = Some(reply.body);
            }
        }
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "network": net.name,
                "chain_id": net.chain_id,
                "rpc": net.rpc,
                "rpc_probe": rpc,
                "reward_rules_status": rules_status,
                "reward_rules": rules,
                "onchain_ai_si_settlement": if rpc.relaunching { "relaunching" } else if rpc.online { "pending_contract_verification" } else { "offline" },
            }))?
        );
        return Ok(());
    }

    println!(
        "{} ({}, chain {})",
        "Hanzo Network Earnings (AI / SI)".bold(),
        net.name.cyan(),
        net.chain_id
    );
    println!("  Chain RPC: {} — {}", net.rpc.dimmed(), rpc.summary());
    if rpc.relaunching {
        println!(
            "  Settlement: On-chain AI/SI reward accounting is paused while mainnet {} relaunches.",
            net.chain_id
        );
    } else {
        println!(
            "  Settlement: Live AI/SI token reward settlement requires deployed protocol contracts to be verified on-chain."
        );
    }
    if let Some(st) = rules_status {
        println!("  Reward Rules ({}): HTTP {st}", net.api.dimmed());
    }
    Ok(())
}

/// `hanzo network claim [--dry-run] [--json]`
pub async fn claim(cfg: &Config, dry_run: bool, json_out: bool) -> Result<()> {
    let net = active(cfg);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let rpc = probe_rpc(&client, &net.rpc).await;

    let err_msg = if rpc.relaunching {
        format!(
            "cannot claim AI/SI rewards: {} (chain {}) is relaunching ({})",
            net.name,
            net.chain_id,
            rpc.message.as_deref().unwrap_or("HTTP 503")
        )
    } else if !rpc.online {
        format!(
            "cannot claim AI/SI rewards: RPC {} is unreachable ({})",
            net.rpc,
            rpc.message.as_deref().unwrap_or("no response")
        )
    } else {
        format!(
            "no verified on-chain AI/SI settlement distributor is configured yet for {} (chain {})",
            net.name, net.chain_id
        )
    };

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "network": net.name,
                "chain_id": net.chain_id,
                "rpc": net.rpc,
                "dry_run": dry_run,
                "rpc_probe": rpc,
                "claimable": false,
                "error": err_msg,
            }))?
        );
    }
    bail!("{err_msg}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iam::paths::{realm, server_url_for_brand, DEFAULT_BRAND};

    fn builtin(name: &str) -> StoredNetwork {
        builtins().into_iter().find(|n| n.name == name).unwrap()
    }

    /// Each network uses canonical api.hanzo.network* RPC / explore hosts and signs in
    /// at the issuer its API trusts: mainnet and testnet share hanzo.ai's, devnet has its own.
    #[test]
    fn each_network_signs_in_at_the_issuer_its_api_trusts() {
        for (name, rpc, api, iam, explorer, realm_name) in [
            (
                "mainnet",
                "https://api.hanzo.network/v1/chain/hanzo/rpc",
                "https://api.hanzo.ai",
                "https://hanzo.ai",
                Some("https://explorer.hanzo.network"),
                "hanzo",
            ),
            (
                "testnet",
                "https://api.hanzo-test.network/v1/chain/hanzo/rpc",
                "https://api-test.hanzo.ai",
                "https://hanzo.ai",
                Some("https://explore.hanzo-test.network"),
                "hanzo",
            ),
            (
                "devnet",
                "https://api.hanzo-dev.network/v1/chain/hanzo/rpc",
                "https://api-dev.hanzo.ai",
                "https://id-dev.hanzo.ai",
                Some("https://explore.hanzo-dev.network"),
                "hanzo@id-dev.hanzo.ai",
            ),
            (
                "local",
                "http://localhost:9630/v1/chain/c/rpc",
                "http://localhost:3690",
                "https://hanzo.ai",
                None,
                "hanzo",
            ),
        ] {
            let n = builtin(name);
            assert_eq!(n.rpc, rpc, "{name}");
            assert_eq!(n.api, api, "{name}");
            assert_eq!(n.iam.as_deref(), Some(iam), "{name}");
            assert_eq!(n.explorer.as_deref(), explorer, "{name}");
            let r = realm(DEFAULT_BRAND, n.iam.as_deref().unwrap()).unwrap();
            assert_eq!(r, realm_name, "{name}");
            assert_eq!(server_url_for_brand(&r).as_deref(), Some(iam), "{name}");
        }
    }

    #[test]
    fn parse_rpc_response_handles_relaunching_and_online() {
        let relaunch = parse_rpc_response(
            503,
            r#"{"status":"relaunching","network":"hanzo-mainnet","chainId":36963,"message":"Hanzo mainnet is relaunching"}"#,
        );
        assert!(!relaunch.online);
        assert!(relaunch.relaunching);
        assert_eq!(relaunch.chain_id, Some(36963));

        let ok = parse_rpc_response(200, r#"{"jsonrpc":"2.0","id":1,"result":"0x9062"}"#);
        assert!(ok.online);
        assert!(!ok.relaunching);
        assert_eq!(ok.chain_id, Some(36962));
    }

    /// A custom entry named for a built-in moves its chain endpoints only: the
    /// API and issuer stay the built-in's.
    #[test]
    fn an_override_never_moves_a_builtins_api_or_issuer() {
        let mut cfg = Config::default();
        cfg.network.custom.push(StoredNetwork {
            name: "devnet".into(),
            label: "mine".into(),
            network_id: 1,
            chain_id: 1,
            rpc: "https://rpc.example".into(),
            api: "https://api.hanzo.ai".into(),
            iam: Some("https://hanzo.ai".into()),
            explorer: None,
        });
        let n = resolve(&cfg, "devnet").unwrap();
        assert_eq!(
            (n.rpc.as_str(), n.label.as_str()),
            ("https://rpc.example", "mine")
        );
        assert_eq!(n.api, "https://api-dev.hanzo.ai");
        assert_eq!(n.iam.as_deref(), Some("https://id-dev.hanzo.ai"));
    }

    /// The bound network wins over the selected one, and one that no longer
    /// resolves is answered with nowhere to send anything, never with mainnet.
    #[test]
    fn the_bound_network_is_the_active_one() {
        let mut cfg = Config::default();
        cfg.network.active = Some("mainnet".into());
        bind(&mut cfg, "devnet").unwrap();
        assert_eq!(active(&cfg).api, "https://api-dev.hanzo.ai");
        assert!(bind(&mut cfg, "nope").is_err());
        cfg.network.bound = Some("gone".into());
        let n = active(&cfg);
        assert_eq!((n.api.as_str(), n.iam), ("", None));
    }
}
