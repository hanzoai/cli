//! `hanzo daemon` — direct client for the per-machine Rust `hanzod` daemon
//! (HIP-1330), the exact same backend Hanzo Desktop uses for local Dev sessions,
//! SQLite state, checkpoints, local AI catalog, and cloud relay.
//!
//! Speaks native ZAP-HTTP over `<data>/hanzo/hanzod.zap.sock` on Unix (loopback
//! HTTP on `127.0.0.1:3690` on Windows) and auto-starts `~/.hanzo/bin/hanzod`
//! when it is not already listening.

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use colored::*;
#[cfg(not(unix))]
use hanzo_client::{Http, Request, Transport};
use hanzo_client::{Method, Reply};
use serde_json::{json, Value};
use std::path::PathBuf;

use crate::commands::product::envelope_error;
use crate::commands::{genesis, host, machines, network, participation};
use crate::config::Config;
use crate::iam::{paths::DEFAULT_BRAND, store};

#[derive(Args, Clone)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: Option<DaemonCommand>,
}

#[derive(Subcommand, Clone)]
pub enum DaemonCommand {
    /// Show `hanzod` version, native Rust Dev runtime health, routes, and catalog
    Status {
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage Rust-native Dev sessions persisted in `hanzod`'s SQLite store
    Sessions {
        #[command(subcommand)]
        command: Option<SessionCommand>,
    },
    /// Run a coding turn through `hanzod`'s Rust-native Dev runtime (same backend as Hanzo Desktop)
    Dev {
        /// Prompt / task to execute
        prompt: Vec<String>,
        /// Resume an existing `hanzod` session id instead of creating a new one
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Workspace root for file/exec/git tools (defaults to current directory)
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        /// Model to use (e.g. `enso-auto`, `enso-ultra`, `enso-flash`, `zen5-coder`, or a `local:*` model)
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort: auto | off (none) | minimal | low | medium | high | xhigh | max
        #[arg(
            long,
            visible_alias = "reasoning-effort",
            value_parser = hanzo_gen::reasoning::parse_cli_effort
        )]
        effort: Option<hanzo_gen::ReasoningEffort>,
        /// Optional label when creating a new session
        #[arg(long)]
        label: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Drive `hanzod`'s local computer-control route (read and act ops)
    Computer {
        /// Action to run (default: info), e.g. screenshot, list_windows, click
        #[arg(value_name = "ACTION")]
        action: Option<String>,
        /// JSON object of action arguments, e.g. '{"x":100,"y":200}'
        #[arg(long, value_name = "JSON")]
        data: Option<String>,
        /// Action argument as key=value (repeatable; values parse as JSON when possible)
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// Approve an act op (sends `{"approval": true}` with the request)
        #[arg(long)]
        approve: bool,
        /// Emit the raw JSON body on one line
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Clone)]
pub enum SessionCommand {
    /// List local `hanzod` Dev sessions
    List {
        #[arg(long)]
        json: bool,
    },
    /// Create a new local `hanzod` Dev session
    New {
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show session details, messages, and checkpoints
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Delete a local `hanzod` Dev session
    #[command(alias = "delete")]
    Rm { id: String },
}

pub async fn run(cfg: &mut Config, args: DaemonArgs) -> Result<()> {
    match args
        .command
        .unwrap_or(DaemonCommand::Status { json: false })
    {
        DaemonCommand::Status { json } => status(cfg, json).await,
        DaemonCommand::Sessions { command } => {
            match command.unwrap_or(SessionCommand::List { json: false }) {
                SessionCommand::List { json } => list_sessions(cfg, json).await,
                SessionCommand::New {
                    label,
                    workspace,
                    model,
                    json,
                } => create_session(cfg, label, workspace, model, json).await,
                SessionCommand::Show { id, json } => show_session(cfg, &id, json).await,
                SessionCommand::Rm { id } => delete_session(cfg, &id).await,
            }
        }
        DaemonCommand::Dev {
            prompt,
            session,
            workspace,
            model,
            effort,
            label,
            json,
        } => {
            let text = prompt.join(" ").trim().to_string();
            let effective_effort = effort.or_else(|| {
                cfg.code
                    .effort
                    .as_deref()
                    .and_then(hanzo_gen::ReasoningEffort::parse)
            });
            if text.is_empty() {
                return run_interactive(cfg, session, workspace, model, effective_effort).await;
            }
            run_turn(
                cfg,
                &text,
                session,
                workspace,
                model,
                effective_effort,
                label,
                json,
            )
            .await
        }
        DaemonCommand::Computer {
            action,
            data,
            args,
            approve,
            json,
        } => computer(cfg, action, data, &args, approve, json).await,
    }
}

fn is_interactive_exit(line: &str) -> bool {
    matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "/exit" | "/quit" | ":q" | "exit" | "quit"
    )
}

/// Interactive multi-turn coding session backed by the machine's single `hanzod`.
/// Creates one session (or resumes `session_id`) and sends every follow-up turn
/// to the same `hanzod` session until EOF or `/exit`.
pub async fn run_interactive(
    cfg: &mut Config,
    session_id: Option<String>,
    workspace: Option<PathBuf>,
    model: Option<String>,
    effort: Option<hanzo_gen::ReasoningEffort>,
) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Write};

    let normalized_model = model.map(|m| hanzo_gen::enso::normalize_enso_model(&m).to_string());
    let token = bearer(cfg).await?;
    let ws = resolve_workspace(workspace)?;
    let sid = match session_id {
        Some(id) => id,
        None => {
            let body = create_session_body(None, &ws, normalized_model.as_deref());
            let reply = call(&Method::POST, "/v1/dev/sessions", &token, Some(body)).await?;
            let val = expect_ok(reply, "create hanzod dev session")?;
            val.get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("hanzod returned a session without an id"))?
        }
    };

    let model_suffix = normalized_model
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .map(|m| format!(" · {}", hanzo_gen::enso::format_model_id(m)))
        .unwrap_or_default();
    eprintln!(
        "{} interactive session {}{} · {} (type /exit to quit)",
        "hanzo".cyan().bold(),
        sid.dimmed(),
        model_suffix,
        ws.dimmed()
    );

    let stdin = std::io::stdin();
    let is_tty = stdin.is_terminal();
    let mut reader = stdin.lock();
    let mut line = String::new();
    loop {
        if is_tty {
            eprint!("{} ", "hanzo>".cyan().bold());
            let _ = std::io::stderr().flush();
        }
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let prompt = line.trim();
        if prompt.is_empty() {
            continue;
        }
        if is_interactive_exit(prompt) {
            break;
        }
        run_turn(
            cfg,
            prompt,
            Some(sid.clone()),
            None,
            normalized_model.clone(),
            effort,
            None,
            false,
        )
        .await?;
    }
    Ok(())
}

/// True when the local machine's `hanzod` daemon is already reachable on `/v1/dev/health`.
pub(crate) async fn is_available() -> bool {
    probe_dev_health().await.is_some()
}

/// Entry point shared with `hanzo dev --daemon <prompt>`.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn(
    cfg: &mut Config,
    prompt: &str,
    session_id: Option<String>,
    workspace: Option<PathBuf>,
    model: Option<String>,
    effort: Option<hanzo_gen::ReasoningEffort>,
    label: Option<String>,
    as_json: bool,
) -> Result<()> {
    let model = model.map(|m| hanzo_gen::enso::normalize_enso_model(&m).to_string());
    let token = bearer(cfg).await?;
    let sid = match session_id {
        Some(id) => id,
        None => {
            let ws = resolve_workspace(workspace)?;
            let body = create_session_body(label, &ws, model.as_deref());
            let reply = call(&Method::POST, "/v1/dev/sessions", &token, Some(body)).await?;
            let val = expect_ok(reply, "create hanzod dev session")?;
            val.get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("hanzod returned a session without an id"))?
        }
    };

    let mut req_body = json!({ "prompt": prompt });
    if let Some(m) = model.as_deref().filter(|s| !s.trim().is_empty()) {
        req_body["model"] = json!(m);
    }
    if let Some(eff) = effort {
        req_body["effort"] = json!(eff.cloud_wire());
    }

    let path = format!("/v1/dev/sessions/{sid}/turns");
    let reply = call(&Method::POST, &path, &token, Some(req_body)).await?;
    let val = expect_ok(reply, "run hanzod dev turn")?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }

    let turn_id = val.get("turn_id").and_then(Value::as_u64).unwrap_or(0);
    let outcome = val
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let model_suffix = val
        .get("model")
        .and_then(Value::as_str)
        .or(model.as_deref())
        .filter(|m| !m.trim().is_empty())
        .map(|m| format!(" · {}", hanzo_gen::enso::format_model_id(m)))
        .unwrap_or_default();
    eprintln!(
        "{} session {}{} · turn {} · {}",
        "hanzod".cyan().bold(),
        sid.dimmed(),
        model_suffix,
        turn_id,
        outcome
    );

    if let Some(actions) = val.get("actions").and_then(Value::as_array) {
        for a in actions {
            let kind = a.get("kind").and_then(Value::as_str).unwrap_or("action");
            let summary = a.get("summary").and_then(Value::as_str).unwrap_or("");
            let failed = a.get("failed").and_then(Value::as_bool).unwrap_or(false);
            let mark = if failed { "✗".red() } else { "·".dimmed() };
            eprintln!("  {mark} {} {}", kind.dimmed(), summary);
        }
    }

    if let Some(text) = val.get("text").and_then(Value::as_str) {
        println!("{text}");
    } else if let Some(emitted) = val.get("emitted").and_then(Value::as_array) {
        for item in emitted {
            if let Some(s) = item.as_str() {
                println!("{s}");
            }
        }
    }
    Ok(())
}

fn read_existing_node_id() -> Option<String> {
    let dir = dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?
        .join("hanzo");
    let key_path = dir.join("source-key.ed25519");
    if !key_path.is_file() {
        return None;
    }
    let pkcs8 = std::fs::read(&key_path).ok()?;
    let kp = ring::signature::Ed25519KeyPair::from_pkcs8(&pkcs8).ok()?;
    Some(machines::node_id(&kp))
}

fn read_local_participation() -> Option<participation::ParticipationRecord> {
    let path = host::data_dir_path().ok()?.join("participation.json");
    if !path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn read_local_contribution() -> Option<genesis::ContributionPolicy> {
    let path = host::data_dir_path().ok()?.join("contribution.json");
    if !path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn read_local_prover_summary() -> (usize, usize, Option<String>) {
    let Ok(dir) = host::data_dir_path() else {
        return (0, 0, None);
    };
    let receipts_file = dir.join("receipts.jsonl");
    let mut receipts: Vec<participation::ComputeReceipt> = Vec::new();
    if receipts_file.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&receipts_file) {
            for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                if let Ok(r) = serde_json::from_str::<participation::ComputeReceipt>(line) {
                    receipts.push(r);
                }
            }
        }
    }
    let ledger_file = dir.join("receipt-nonces.json");
    let verified_nonces = if ledger_file.is_file() {
        std::fs::read_to_string(&ledger_file)
            .ok()
            .and_then(|s| serde_json::from_str::<std::collections::HashSet<String>>(&s).ok())
            .map(|set| set.len())
            .unwrap_or(0)
    } else {
        0
    };
    let latest_id = receipts.last().map(|r| r.receipt_id.clone());
    (receipts.len(), verified_nonces, latest_id)
}

fn build_roles_summary(
    daemon_running: bool,
    pid: Option<i32>,
    daemon_version: Option<&str>,
    info: Option<&Value>,
    chain: Option<&Value>,
) -> Value {
    let joined = read_local_participation();
    let contrib = read_local_contribution();
    let (total_receipts, verified_nonces, latest_receipt_id) = read_local_prover_summary();

    let compute_mining = info
        .and_then(|v| v.pointer("/sync/compute_mining"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let compute_registered = info
        .and_then(|v| v.pointer("/sync/compute_registered"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let contrib_enabled = contrib.as_ref().is_some_and(|p| p.enabled);
    let consent_granted = contrib.as_ref().is_some_and(|p| p.consent_granted);
    let execution_classes: Vec<String> = contrib
        .as_ref()
        .map(|p| p.execution_classes.clone())
        .or_else(|| joined.as_ref().map(|j| j.execution_classes.clone()))
        .unwrap_or_default();

    let chain_enabled = chain
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chain_running = chain
        .and_then(|c| c.get("running"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chain_network = chain
        .and_then(|c| c.get("network"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let chain_version = chain
        .and_then(|c| c.get("version"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    json!({
        "node_operator": {
            "active": daemon_running,
            "daemon_running": daemon_running,
            "daemon_pid": pid,
            "daemon_version": daemon_version,
            "network_joined": joined.is_some(),
            "joined_network": joined.as_ref().map(|j| j.network.as_str()),
        },
        "compute_provider": {
            "active": contrib_enabled || compute_registered,
            "contribution_enabled": contrib_enabled,
            "consent_granted": consent_granted,
            "compute_mining": compute_mining,
            "compute_registered": compute_registered,
            "execution_classes": execution_classes,
        },
        "prover": {
            "active": total_receipts > 0,
            "total_receipts": total_receipts,
            "verified_nonces": verified_nonces,
            "latest_receipt_id": latest_receipt_id,
        },
        "consensus_validator": {
            "active": chain_enabled && chain_running,
            "enabled": chain_enabled,
            "running": chain_running,
            "network": chain_network,
            "chain_version": chain_version,
        },
    })
}

fn render_not_running_status(
    net: &crate::config::StoredNetwork,
    http_addr: &str,
    socket: Option<&std::path::Path>,
    stale_socket_detected: bool,
    stale_socket_cleaned: bool,
    stale_pid: Option<i32>,
    as_json: bool,
) -> Result<()> {
    let node_id = read_existing_node_id();
    let roles = build_roles_summary(false, None, None, None, None);
    let wire = socket.map(|s| format!("zap://{}", s.display()));
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": false,
                "status": "not_running",
                "pid": null,
                "wire": wire,
                "http": format!("http://{http_addr}"),
                "stale_socket_detected": stale_socket_detected,
                "stale_socket_cleaned": stale_socket_cleaned,
                "stale_pid": stale_pid,
                "network": {
                    "name": net.name,
                    "label": net.label,
                    "network_id": net.network_id,
                    "chain_id": net.chain_id,
                },
                "identity": {
                    "node_id": node_id,
                },
                "roles": roles,
                "hanzod": null,
                "dev": null,
                "catalog": null,
            }))?
        );
        return Ok(());
    }

    println!("{} hanzod not running", "○".dimmed());
    if stale_socket_detected {
        let action = if stale_socket_cleaned {
            "detected and cleaned"
        } else {
            "detected"
        };
        let pid_note = stale_pid
            .map(|p| format!(" (dead pid {p})"))
            .unwrap_or_default();
        println!("  stale     socket {action}{pid_note}");
    }
    if let Some(w) = wire {
        println!("  wire      {w}");
    }
    println!("  http      http://{http_addr}");
    println!(
        "  network   {} (chain_id={})",
        net.name.cyan(),
        net.chain_id
    );
    if let Some(nid) = node_id {
        println!("  node_id   {}", nid.cyan());
    }
    println!(
        "  roles     node_operator=off · compute_provider={} · prover={} · consensus_validator=off",
        if roles["compute_provider"]["active"]
            .as_bool()
            .unwrap_or(false)
        {
            "configured"
        } else {
            "off"
        },
        if roles["prover"]["active"].as_bool().unwrap_or(false) {
            "ready"
        } else {
            "idle"
        },
    );
    println!(
        "  hint      {}",
        "start with `hanzo host start` (read-only status does not auto-start hanzod)".dimmed()
    );
    Ok(())
}

async fn status(cfg: &mut Config, as_json: bool) -> Result<()> {
    let net = network::active(cfg);
    let http_addr = host::http_addr();

    // Read-only attachment probe: NEVER auto-spawn `hanzod` during `status`.
    let mut probe = host::probe_daemon(&http_addr).await;
    let mut stale_socket_detected = false;
    let mut stale_socket_cleaned = false;
    let mut stale_pid = None;

    if let host::DaemonProbe::StaleSocket {
        socket,
        pid_file,
        stale_pid: dead_pid,
    } = probe
    {
        stale_socket_detected = true;
        stale_pid = dead_pid;
        #[cfg(unix)]
        let cleaned = host::cleanup_stale_socket(&socket, pid_file.as_deref())?;
        #[cfg(not(unix))]
        let cleaned = {
            let _ = (&socket, &pid_file);
            false
        };
        if cleaned {
            stale_socket_cleaned = true;
            return render_not_running_status(
                &net,
                &http_addr,
                Some(&socket),
                stale_socket_detected,
                stale_socket_cleaned,
                stale_pid,
                as_json,
            );
        }
        // A concurrent daemon bound the socket while we acquired the cleanup
        // lock; re-probe once and attach to it cleanly.
        probe = host::probe_daemon(&http_addr).await;
    }

    let (pid, socket, effective_http) = match probe {
        host::DaemonProbe::Running {
            pid,
            socket,
            http_addr,
        } => (pid, socket, http_addr),
        host::DaemonProbe::NotRunning { socket, http_addr } => {
            return render_not_running_status(
                &net,
                &http_addr,
                socket.as_deref(),
                stale_socket_detected,
                stale_socket_cleaned,
                stale_pid,
                as_json,
            );
        }
        host::DaemonProbe::StaleSocket {
            socket,
            stale_pid: dead_pid,
            ..
        } => {
            return render_not_running_status(
                &net,
                &http_addr,
                Some(&socket),
                true,
                false,
                dead_pid,
                as_json,
            );
        }
        host::DaemonProbe::Incompatible { pid, reason, .. } => {
            let pid_note = pid.map(|p| format!(" (pid {p})")).unwrap_or_default();
            bail!(
                "incompatible hanzod runtime{pid_note}: {reason}\n\
                 Stop or upgrade the daemon (`hanzo host stop` / `hanzo upgrade hanzod`)."
            );
        }
    };

    let token = bearer(cfg).await.unwrap_or_default();
    let info_reply = match call_attached(&Method::GET, "/v1/node", &token, None).await? {
        r if r.status == 404 => call_attached(&Method::GET, "/v1/hanzod", &token, None).await?,
        r => r,
    };
    let info = expect_ok(info_reply, "hanzod info")?;
    host::validate_daemon_info(&info)?;

    let dev = expect_ok(
        call_attached(&Method::GET, "/v1/dev/health", &token, None).await?,
        "hanzod dev health",
    )?;
    let catalog = match call_attached(&Method::GET, "/v1/ai/catalog", &token, None).await {
        Ok(r) if (200..300).contains(&r.status) => Some(r.body),
        Ok(r) if r.status == 404 => call_attached(&Method::GET, "/v1/engine/catalog", &token, None)
            .await
            .ok()
            .filter(|r| (200..300).contains(&r.status))
            .map(|r| r.body),
        _ => None,
    };
    let chain = call_attached(&Method::GET, "/v1/chain", &token, None)
        .await
        .ok()
        .filter(|r| (200..300).contains(&r.status))
        .map(|r| r.body);

    let version = info
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let node_id = read_existing_node_id();
    let roles = build_roles_summary(true, pid, Some(version), Some(&info), chain.as_ref());
    let wire = socket.as_deref().map(|s| format!("zap://{}", s.display()));
    let discovery = json!({
        "mesh_placement": info.get("mesh_placement").cloned().unwrap_or(Value::Null),
        "sync": info.get("sync").cloned().unwrap_or(Value::Null),
        "tasks_worker": info.get("tasks_worker").cloned().unwrap_or(Value::Null),
    });

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "running": true,
                "status": "running",
                "pid": pid,
                "wire": wire,
                "http": format!("http://{effective_http}"),
                "stale_socket_detected": stale_socket_detected,
                "stale_socket_cleaned": stale_socket_cleaned,
                "network": {
                    "name": net.name,
                    "label": net.label,
                    "network_id": net.network_id,
                    "chain_id": net.chain_id,
                },
                "identity": {
                    "node_id": node_id,
                },
                "discovery": discovery,
                "roles": roles,
                "hanzod": info,
                "dev": dev,
                "catalog": catalog,
            }))?
        );
        return Ok(());
    }

    let runtime = dev
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let sessions = dev.get("sessions").and_then(Value::as_u64).unwrap_or(0);
    let active = dev
        .get("active_sessions")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sqlite = dev.get("sqlite_path").and_then(Value::as_str).unwrap_or("");
    let pid_suffix = pid.map(|p| format!(" · pid {p}")).unwrap_or_default();

    println!("{} hanzod v{version} ({runtime}){pid_suffix}", "●".green());
    if let Some(w) = wire {
        println!("  wire      {w}");
    }
    println!("  http      http://{effective_http}");
    println!(
        "  network   {} (chain_id={})",
        net.name.cyan(),
        net.chain_id
    );
    if let Some(nid) = node_id {
        println!("  node_id   {}", nid.cyan());
    }
    if let Some(mp) = info.get("mesh_placement").and_then(Value::as_object) {
        let dc = mp
            .get("datacenter")
            .and_then(Value::as_str)
            .unwrap_or("mesh");
        let healthy = mp.get("healthy_nodes").and_then(Value::as_u64).unwrap_or(0);
        let rack = mp.get("self_rack").and_then(Value::as_str).unwrap_or("-");
        println!("  discovery {dc} · {healthy} healthy peer(s) · rack {rack}");
    }
    println!(
        "  roles     node_operator=on · compute_provider={} · prover={} · consensus_validator={}",
        if roles["compute_provider"]["active"]
            .as_bool()
            .unwrap_or(false)
        {
            "on"
        } else {
            "off"
        },
        if roles["prover"]["active"].as_bool().unwrap_or(false) {
            "active"
        } else {
            "idle"
        },
        if roles["consensus_validator"]["active"]
            .as_bool()
            .unwrap_or(false)
        {
            "on"
        } else {
            "off"
        },
    );
    println!("  sessions  {sessions} total ({active} active)");
    if !sqlite.is_empty() {
        println!("  sqlite    {sqlite}");
    }
    if let Some(routes) = info.get("routes").and_then(Value::as_array) {
        println!("  routes");
        for r in routes {
            let prefix = r.get("prefix").and_then(Value::as_str).unwrap_or("");
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let running = r.get("running").and_then(Value::as_bool).unwrap_or(false);
            let dot = if running {
                "●".green()
            } else {
                "○".dimmed()
            };
            println!("    {dot} {prefix:<20} {name}");
        }
    }
    Ok(())
}

async fn list_sessions(cfg: &mut Config, as_json: bool) -> Result<()> {
    let token = bearer(cfg).await?;
    let val = expect_ok(
        call(&Method::GET, "/v1/dev/sessions", &token, None).await?,
        "list sessions",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    let sessions = val
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if sessions.is_empty() {
        println!("no local hanzod sessions — start one with `hanzo dev --daemon \"<task>\"`");
        return Ok(());
    }
    for s in sessions {
        let id = s.get("id").and_then(Value::as_str).unwrap_or("");
        let status = s.get("status").and_then(Value::as_str).unwrap_or("");
        let label = s.get("label").and_then(Value::as_str).unwrap_or("");
        let ws = s.get("workspace").and_then(Value::as_str).unwrap_or("");
        println!("{id}  {status:<10}  {label:<24}  {ws}");
    }
    Ok(())
}

async fn create_session(
    cfg: &mut Config,
    label: Option<String>,
    workspace: Option<PathBuf>,
    model: Option<String>,
    as_json: bool,
) -> Result<()> {
    let token = bearer(cfg).await?;
    let ws = resolve_workspace(workspace)?;
    let body = create_session_body(label, &ws, model.as_deref());
    let val = expect_ok(
        call(&Method::POST, "/v1/dev/sessions", &token, Some(body)).await?,
        "create session",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    let id = val.get("id").and_then(Value::as_str).unwrap_or("");
    println!("{} created session {id} ({ws})", "✓".green());
    Ok(())
}

async fn show_session(cfg: &mut Config, id: &str, as_json: bool) -> Result<()> {
    let token = bearer(cfg).await?;
    let val = expect_ok(
        call(
            &Method::GET,
            &format!("/v1/dev/sessions/{id}"),
            &token,
            None,
        )
        .await?,
        "show session",
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

async fn delete_session(cfg: &mut Config, id: &str) -> Result<()> {
    let token = bearer(cfg).await?;
    expect_ok(
        call(
            &Method::DELETE,
            &format!("/v1/dev/sessions/{id}"),
            &token,
            None,
        )
        .await?,
        "delete session",
    )?;
    println!("{} deleted session {id}", "✓".green());
    Ok(())
}

/// Build `/v1/computer/{action}`, defaulting the action to `info`. Actions are
/// single path segments: reject anything else rather than letting an argument
/// rewrite the URL.
fn computer_path(action: Option<&str>) -> Result<String> {
    let action = action
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .unwrap_or("info");
    if !action
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("invalid computer action `{action}`: use letters, digits, `_` or `-`");
    }
    Ok(format!("/v1/computer/{action}"))
}

/// Values in `--arg key=value` are JSON when they parse as such (`5`, `true`,
/// `{"x":1}`), plain strings otherwise (`hello`).
fn parse_arg_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// Merge `--data` and the repeatable `--arg` pairs into one request body, then
/// stamp approval on it when asked. The body field is accepted by both wires
/// (ZAP on Unix, HTTP on Windows), so no transport-specific header is needed.
fn computer_body(data: Option<&str>, args: &[String], approve: bool) -> Result<Value> {
    let mut body = match data {
        Some(raw) => match serde_json::from_str(raw)
            .with_context(|| format!("parsing --data as JSON: {raw}"))?
        {
            Value::Object(obj) => Value::Object(obj),
            other => bail!("--data must be a JSON object, got {other}"),
        },
        None => json!({}),
    };
    for arg in args {
        let (key, raw) = arg
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid --arg `{arg}`: expected key=value"))?;
        if key.is_empty() {
            bail!("invalid --arg `{arg}`: key is empty");
        }
        body[key] = parse_arg_value(raw);
    }
    if approve {
        body["approval"] = json!(true);
    }
    Ok(body)
}

async fn computer(
    cfg: &mut Config,
    action: Option<String>,
    data: Option<String>,
    args: &[String],
    approve: bool,
    as_json: bool,
) -> Result<()> {
    let path = computer_path(action.as_deref())?;
    let body = computer_body(data.as_deref(), args, approve)?;
    let token = bearer(cfg).await?;
    let label = format!("computer {}", path.rsplit('/').next().unwrap_or("action"));
    let val = expect_ok(
        call(&Method::POST, &path, &token, Some(body)).await?,
        &label,
    )?;

    // The body is the result: screenshot paths and all other fields stay in it.
    // `--json` is the compact, pipeable form; the default is the same JSON,
    // indented for a person.
    if as_json {
        println!("{}", serde_json::to_string(&val)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&val)?);
    }
    Ok(())
}

pub(crate) async fn bearer(cfg: &mut Config) -> Result<String> {
    if let Ok(key) = std::env::var("HANZO_API_KEY") {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Ok(store::active_token(cfg, DEFAULT_BRAND)
        .await?
        .map(|(_, t)| t.access_token)
        .unwrap_or_default())
}

/// Read-only probe against a running `hanzod` without auto-spawning it.
pub(crate) async fn probe_no_spawn(method: &Method, path: &str) -> Option<Reply> {
    if host::hermetic_isolated() {
        return None;
    }
    #[cfg(unix)]
    {
        let sock = host::zap_socket().ok()?;
        if std::fs::symlink_metadata(&sock).is_err() {
            return None;
        }
        tokio::time::timeout(
            std::time::Duration::from_millis(600),
            crate::zap::send(&sock, method, path, "", None),
        )
        .await
        .ok()?
        .ok()
    }
    #[cfg(not(unix))]
    {
        let addr = host::http_addr();
        let url = format!("http://{addr}{path}");
        let req = Request::new(method.clone(), url);
        tokio::time::timeout(
            std::time::Duration::from_millis(600),
            Http::default().send(req),
        )
        .await
        .ok()?
        .ok()
    }
}

/// Probe `hanzod` `/v1/dev/health` if `hanzod` is running (never spawns).
pub(crate) async fn probe_dev_health() -> Option<Value> {
    probe_no_spawn(&Method::GET, "/v1/dev/health")
        .await
        .filter(|r| (200..300).contains(&r.status))
        .map(|r| r.body)
}

/// Probe `hanzod` `/v1/ai/catalog` (spawning `hanzod` if available, else `None`).
pub(crate) async fn probe_engine_catalog() -> Option<Value> {
    let addr = host::http_addr();
    let _ = host::ensure(&addr).await;
    if let Some(body) = probe_no_spawn(&Method::GET, "/v1/ai/catalog")
        .await
        .filter(|r| (200..300).contains(&r.status))
        .map(|r| r.body)
    {
        return Some(body);
    }
    probe_no_spawn(&Method::GET, "/v1/engine/catalog")
        .await
        .filter(|r| (200..300).contains(&r.status))
        .map(|r| r.body)
}

/// Send a request directly to an already-attached `hanzod` without spawning one.
async fn call_attached(
    method: &Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> Result<Reply> {
    #[cfg(unix)]
    {
        let sock = host::zap_socket()?;
        crate::zap::send(&sock, method, path, token, body.as_ref()).await
    }
    #[cfg(not(unix))]
    {
        let addr = host::http_addr();
        let url = format!("http://{addr}{path}");
        let mut req = Request::new(method.clone(), url).token(token);
        if let Some(b) = body {
            req = req.body(b);
        }
        Ok(Http::default().send(req).await?)
    }
}

/// Ensure `hanzod` is running and send a request over native ZAP-HTTP (Unix) or
/// loopback HTTP (Windows).
async fn call(method: &Method, path: &str, token: &str, body: Option<Value>) -> Result<Reply> {
    let addr = host::http_addr();
    host::ensure(&addr).await?;
    call_attached(method, path, token, body).await
}

fn expect_ok(reply: Reply, action: &str) -> Result<Value> {
    if (200..300).contains(&reply.status) {
        return Ok(reply.body);
    }
    let detail = envelope_error(&reply.body)
        .or_else(|| {
            reply
                .body
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| reply.body.to_string());
    bail!("{action} failed ({}): {detail}", reply.status)
}

fn resolve_workspace(workspace: Option<PathBuf>) -> Result<String> {
    let dir = match workspace {
        Some(p) => p,
        None => std::env::current_dir().context("reading current directory")?,
    };
    let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
    Ok(canonical.to_string_lossy().into_owned())
}

pub(crate) fn create_session_body(
    label: Option<String>,
    workspace: &str,
    model: Option<&str>,
) -> Value {
    let mut obj = json!({ "workspace": workspace });
    if let Some(l) = label.filter(|s| !s.trim().is_empty()) {
        obj["label"] = json!(l);
    }
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        obj["model"] = json!(hanzo_gen::enso::normalize_enso_model(m));
    }
    obj
}

// ---------------------------------------------------------------------------
// hanzod's own node routes (hanzoai/node `daemon/src/routes.rs`), served on
// this machine's socket and never by api.hanzo.ai. Every client of them goes
// through `node`, so the routes are named here once.
// ---------------------------------------------------------------------------

/// The contribution policy hanzod enforces (`hanzo contribute`).
pub(crate) const NODE_CONTRIBUTE: &str = "/v1/node/contribute";
/// The mining worker (`hanzo mine start|stop|status`).
pub(crate) const NODE_MINE: &str = "/v1/node/mine";

/// One request to hanzod; a non-2xx is an error carrying hanzod's own words.
pub(crate) async fn node(method: Method, route: &str, body: Option<&Value>) -> Result<Value> {
    let reply = send_node(method, route, body).await?;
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
async fn send_node(
    method: Method,
    route: &str,
    body: Option<&Value>,
) -> Result<hanzo_client::Reply> {
    let sock = crate::commands::host::zap_socket()?;
    crate::zap::send(&sock, &method, route, "", body)
        .await
        .context("hanzod is not running; start it with `hanzo host start`")
}

#[cfg(not(unix))]
async fn send_node(
    method: Method,
    route: &str,
    body: Option<&Value>,
) -> Result<hanzo_client::Reply> {
    use hanzo_client::{Http, Request, Transport};
    let addr = crate::commands::host::http_addr();
    let mut req = Request::new(method, format!("http://{addr}{route}"));
    if let Some(b) = body {
        req = req.body(b.clone());
    }
    Http::default()
        .send(req)
        .await
        .context("hanzod is not running; start it with `hanzo host start`")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn create_session_body_omits_blank_fields() {
        let b = create_session_body(Some("  ".into()), "/tmp/work", None);
        assert_eq!(b, json!({ "workspace": "/tmp/work" }));

        let full = create_session_body(Some("sprint".into()), "/tmp/work", Some("zen5-coder"));
        assert_eq!(
            full,
            json!({ "workspace": "/tmp/work", "label": "sprint", "model": "zen5-coder" })
        );

        let normalized = create_session_body(None, "/tmp/work", Some("enso-free"));
        assert_eq!(
            normalized,
            json!({ "workspace": "/tmp/work", "model": "enso-auto" })
        );
    }

    #[test]
    fn daemon_dev_parses_expanded_reasoning_effort_ladder() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            daemon: DaemonArgs,
        }

        for (raw, want) in [
            ("auto", hanzo_gen::ReasoningEffort::Auto),
            ("off", hanzo_gen::ReasoningEffort::Off),
            ("none", hanzo_gen::ReasoningEffort::Off),
            ("minimal", hanzo_gen::ReasoningEffort::Minimal),
            ("low", hanzo_gen::ReasoningEffort::Low),
            ("medium", hanzo_gen::ReasoningEffort::Medium),
            ("high", hanzo_gen::ReasoningEffort::High),
            ("xhigh", hanzo_gen::ReasoningEffort::XHigh),
            ("max", hanzo_gen::ReasoningEffort::Max),
        ] {
            let parsed = Cli::try_parse_from(["hanzo", "dev", "--effort", raw, "check"]).unwrap();
            match parsed.daemon.command.unwrap() {
                DaemonCommand::Dev { effort, .. } => assert_eq!(effort, Some(want), "{raw}"),
                _ => panic!("expected dev command"),
            }
        }
        let alias =
            Cli::try_parse_from(["hanzo", "dev", "--reasoning-effort", "xhigh", "check"]).unwrap();
        match alias.daemon.command.unwrap() {
            DaemonCommand::Dev { effort, .. } => {
                assert_eq!(effort, Some(hanzo_gen::ReasoningEffort::XHigh))
            }
            _ => panic!("expected dev command"),
        }
        assert!(Cli::try_parse_from(["hanzo", "dev", "--effort", "extreme", "check"]).is_err());
    }

    #[test]
    fn expect_ok_accepts_201_created_and_surfaces_error_body() {
        let ok = expect_ok(
            Reply {
                status: 201,
                body: json!({ "id": "dev_1" }),
            },
            "create",
        )
        .unwrap();
        assert_eq!(ok["id"], "dev_1");

        let err = expect_ok(
            Reply {
                status: 401,
                body: json!({ "error": "a bearer is required" }),
            },
            "create",
        )
        .unwrap_err();
        assert!(err.to_string().contains("a bearer is required"));
    }

    #[test]
    fn computer_path_defaults_to_info_and_stays_one_segment() {
        assert_eq!(computer_path(None).unwrap(), "/v1/computer/info");
        assert_eq!(computer_path(Some("  ")).unwrap(), "/v1/computer/info");
        assert_eq!(
            computer_path(Some(" list_windows ")).unwrap(),
            "/v1/computer/list_windows"
        );
        assert_eq!(
            computer_path(Some("set-failsafe_2")).unwrap(),
            "/v1/computer/set-failsafe_2"
        );
        assert!(computer_path(Some("../dev/sessions")).is_err());
        assert!(computer_path(Some("a/b")).is_err());
    }

    #[test]
    fn computer_body_merges_data_and_args() {
        let body = computer_body(
            Some(r#"{"x":1,"label":"old"}"#),
            &[
                "x=5".into(),
                "enabled=true".into(),
                "label=hello world".into(),
                r#"payload={"k":1}"#.into(),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            body,
            json!({"x": 5, "enabled": true, "label": "hello world", "payload": {"k": 1}})
        );
    }

    #[test]
    fn computer_body_rejects_bad_data_and_args() {
        assert!(computer_body(Some("[1,2]"), &[], false).is_err());
        assert!(computer_body(Some("{"), &[], false).is_err());
        assert!(computer_body(None, &["no-equals".into()], false).is_err());
        assert!(computer_body(None, &["=v".into()], false).is_err());
    }

    #[test]
    fn computer_body_approval_is_explicit_and_wins() {
        assert_eq!(computer_body(None, &[], false).unwrap(), json!({}));
        assert_eq!(
            computer_body(None, &[], true).unwrap(),
            json!({"approval": true})
        );
        let overridden = computer_body(
            Some(r#"{"approval":false}"#),
            &["approval=false".into()],
            true,
        )
        .unwrap();
        assert_eq!(overridden, json!({"approval": true}));
    }

    #[test]
    fn daemon_computer_clap_parses_action_args_and_flags() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            daemon: DaemonArgs,
        }

        let parsed = Cli::try_parse_from([
            "hanzo",
            "computer",
            "click",
            "--data",
            r#"{"x":1}"#,
            "--arg",
            "y=2",
            "--arg",
            "text=hi",
            "--approve",
            "--json",
        ])
        .unwrap();
        match parsed.daemon.command.unwrap() {
            DaemonCommand::Computer {
                action,
                data,
                args,
                approve,
                json,
            } => {
                assert_eq!(action.as_deref(), Some("click"));
                assert_eq!(data.as_deref(), Some(r#"{"x":1}"#));
                assert_eq!(args, ["y=2", "text=hi"]);
                assert!(approve && json);
            }
            _ => panic!("expected a computer command"),
        }
    }

    #[test]
    fn interactive_exit_recognizes_quit_commands_only() {
        for cmd in ["/exit", "/quit", ":q", "exit", "QUIT", " /Exit "] {
            assert!(is_interactive_exit(cmd), "should exit on {cmd:?}");
        }
        for prompt in ["", "Create smoke.py", "exit code 0", "/help"] {
            assert!(
                !is_interactive_exit(prompt),
                "should not exit on {prompt:?}"
            );
        }
    }
}
