//! `hanzo compute machines | cpus | gpus` — every linked and cloud machine,
//! CPU pools, GPUs, provider accounts, usage, and target selection.
//! Link this host with `hanzo link`.
//!
//! Talks to Hanzo Cloud (`/v1/machines`, `/v1/cpus`, `/v1/gpus`,
//! `/v1/machines/accounts`, `/v1/machines/usage`) through [`Seam`] using the
//! active Hanzo IAM Bearer session (`HANZO_API_KEY`, `HANZO_API_TOKEN`, or
//! keyring) and `--as <org>`.

pub mod host;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use colored::*;
use hanzo_client::Method;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::commands::product::Seam;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

#[derive(Args, Debug, Clone)]
#[command(args_conflicts_with_subcommands = true)]
pub struct MachinesArgs {
    #[command(subcommand)]
    pub command: Option<MachinesCommand>,

    /// Filter machines by execution class (e.g. cuda, rocm, metal, cpu, vulkan, inference, train)
    #[arg(long)]
    pub class: Option<String>,

    /// Filter machines by state (`online` or `offline`)
    #[arg(long, value_parser = ["online", "offline"])]
    pub state: Option<String>,

    /// Emit raw JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct CpusArgs {
    /// Emit raw JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct GpusArgs {
    /// Emit raw JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum MachinesCommand {
    /// List linked and cloud machines (`GET /v1/machines`)
    #[command(visible_alias = "ls")]
    List {
        /// Filter by execution class (e.g. cuda, rocm, metal, cpu, vulkan, inference, train)
        #[arg(long)]
        class: Option<String>,
        /// Filter by state (`online` or `offline`)
        #[arg(long, value_parser = ["online", "offline"])]
        state: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Revoke/unlink a machine (`DELETE /v1/machines/:id`); its key cannot link again
    #[command(visible_alias = "rm")]
    Revoke {
        /// Machine id (`mch_...` or `dev_...`)
        id: String,
    },
    /// Unified provider accounts (`/v1/machines/accounts`): list, seal a key, remove one
    #[command(args_conflicts_with_subcommands = true)]
    Accounts {
        #[command(subcommand)]
        command: Option<AccountsCommand>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show machine and model usage summary (`GET /v1/machines/usage`)
    Usage {
        /// Optional grouping dimension (`source`, `machine`, `provider`, `model`, `user`, `day`)
        #[arg(long, value_parser = ["source", "machine", "provider", "model", "user", "day"])]
        by: Option<String>,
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
    /// Select and persist the active target machine ID in local Hanzo config
    Use {
        /// Target machine ID (e.g. `mch_...`, `dev_...`, or `src_...`)
        machine_id: String,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect the ZAP endpoint for a linked machine (`GET /v1/machines/:id/zap`)
    Zap {
        /// Machine ID
        id: String,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AccountsCommand {
    /// Seal a provider API key into Hanzo KMS (`POST /v1/machines/accounts`)
    Add {
        /// Provider catalog name (e.g. `anthropic`, `openai`, `google`, `openrouter`)
        #[arg(long)]
        provider: String,
        /// Human label for this key (e.g. `work-anthropic`)
        #[arg(long)]
        label: String,
        /// Secret key value, or `-` to read from stdin (keeps the secret off argv)
        #[arg(long, default_value = "-")]
        key: String,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a KMS-sealed provider account (`DELETE /v1/machines/accounts/:id`)
    #[command(visible_alias = "delete")]
    Rm { id: String },
}

fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Machine {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub os: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub arch: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub version: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub state: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub routable: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub last_seen: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub linked_at: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub zap: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub share_scope: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub owned: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub owner_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_classes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<f64>,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub providers: Vec<host::MachineProvider>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MachinesResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    pub machines: Vec<Machine>,
}

pub async fn run(cfg: &mut Config, args: MachinesArgs) -> Result<()> {
    match args.command {
        None => list(cfg, args.class.as_deref(), args.state.as_deref(), args.json).await,
        Some(MachinesCommand::List { class, state, json }) => {
            list(cfg, class.as_deref(), state.as_deref(), json).await
        }
        Some(MachinesCommand::Revoke { id }) => host::revoke(cfg, &id).await,
        Some(MachinesCommand::Accounts { command, json }) => match command {
            None => accounts(cfg, json).await,
            Some(AccountsCommand::Add {
                provider,
                label,
                key,
                json,
            }) => host::add_account(cfg, &provider, &label, &key, json).await,
            Some(AccountsCommand::Rm { id }) => host::delete_account(cfg, &id).await,
        },
        Some(MachinesCommand::Usage { by, from, to, json }) => {
            usage(cfg, by.as_deref(), from.as_deref(), to.as_deref(), json).await
        }
        Some(MachinesCommand::Use { machine_id, json }) => use_machine(cfg, &machine_id, json),
        Some(MachinesCommand::Zap { id, json }) => zap(cfg, &id, json).await,
    }
}

pub async fn run_cpus(cfg: &mut Config, args: CpusArgs) -> Result<()> {
    let seam = open(cfg).await?;
    let val = fetch_cpus(&seam).await?;
    if args.json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!("{}", render_cpus_table(&val));
    Ok(())
}

pub async fn run_gpus(cfg: &mut Config, args: GpusArgs) -> Result<()> {
    let seam = open(cfg).await?;
    let val = fetch_gpus(&seam).await?;
    if args.json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!("{}", render_gpus_table(&val));
    Ok(())
}

pub(crate) fn machines_query(class: Option<&str>, state: Option<&str>) -> Vec<String> {
    let mut query = Vec::new();
    if let Some(c) = class.map(str::trim).filter(|s| !s.is_empty()) {
        query.push(format!("execution_class={c}"));
    }
    if let Some(s) = state.map(str::trim).filter(|s| !s.is_empty()) {
        query.push(format!("state={s}"));
    }
    query
}

pub(crate) fn usage_query(by: Option<&str>, from: Option<&str>, to: Option<&str>) -> Vec<String> {
    let mut query = Vec::new();
    if let Some(b) = by.map(str::trim).filter(|s| !s.is_empty()) {
        query.push(format!("by={b}"));
    }
    if let Some(f) = from.map(str::trim).filter(|s| !s.is_empty()) {
        query.push(format!("from={f}"));
    }
    if let Some(t) = to.map(str::trim).filter(|s| !s.is_empty()) {
        query.push(format!("to={t}"));
    }
    query
}

/// The seam every `/v1/machines`, `/v1/cpus`, and `/v1/gpus` read opens.
pub(crate) async fn open(cfg: &mut Config) -> Result<Seam> {
    Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await
}

pub(crate) async fn fetch_machines(
    seam: &Seam,
    class: Option<&str>,
    state: Option<&str>,
) -> Result<(Value, Vec<Machine>)> {
    let query = machines_query(class, state);
    let val = seam
        .send_json(Method::GET, "/v1/machines", &query, None, "list machines")
        .await?;
    let machines = decode_machines(&val)?;
    Ok((val, machines))
}

pub(crate) async fn fetch_cpus(seam: &Seam) -> Result<Value> {
    seam.send_json(Method::GET, "/v1/cpus", &[], None, "list cpus")
        .await
}

pub(crate) async fn fetch_gpus(seam: &Seam) -> Result<Value> {
    seam.send_json(Method::GET, "/v1/gpus", &[], None, "list gpus")
        .await
}

pub(crate) async fn fetch_zap(seam: &Seam, id: &str) -> Result<Value> {
    seam.send_json(
        Method::GET,
        &format!("/v1/machines/{id}/zap"),
        &[],
        None,
        "fetch machine zap endpoint",
    )
    .await
}

async fn fetch_accounts(seam: &Seam) -> Result<Value> {
    seam.send_json(
        Method::GET,
        "/v1/machines/accounts",
        &[],
        None,
        "list provider accounts",
    )
    .await
}

async fn fetch_usage(
    seam: &Seam,
    by: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Value> {
    let query = usage_query(by, from, to);
    seam.send_json(
        Method::GET,
        "/v1/machines/usage",
        &query,
        None,
        "fetch machine usage",
    )
    .await
}

pub(crate) fn decode_machines(val: &Value) -> Result<Vec<Machine>> {
    if let Some(arr) = val.get("machines") {
        return serde_json::from_value::<Vec<Machine>>(arr.clone())
            .context("decoding machines list from response");
    }
    if let Some(arr) = val.get("data").and_then(|d| d.get("machines")) {
        return serde_json::from_value::<Vec<Machine>>(arr.clone())
            .context("decoding machines list from data envelope");
    }
    if val.is_array() {
        return serde_json::from_value::<Vec<Machine>>(val.clone())
            .context("decoding machines array");
    }
    let env: MachinesResponse =
        serde_json::from_value(val.clone()).context("decoding machines response")?;
    Ok(env.machines)
}

pub(crate) fn format_json(val: &Value) -> Result<String> {
    serde_json::to_string_pretty(val).context("serializing JSON output")
}

async fn list(
    cfg: &mut Config,
    class: Option<&str>,
    state: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let (val, machines) = fetch_machines(&open(cfg).await?, class, state).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!(
        "{}",
        render_machines_table(&machines, cfg.device.active.as_deref())
    );
    Ok(())
}

async fn zap(cfg: &mut Config, id: &str, as_json: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let val = fetch_zap(&seam, id).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    if let Some(url) = val
        .get("zap")
        .or_else(|| val.get("url"))
        .and_then(Value::as_str)
    {
        println!("{url}");
    } else {
        println!("{}", format_json(&val)?);
    }
    Ok(())
}

/// A machine's reported memory, `128GB` or `15.5GB`.
pub(crate) fn memory(gb: f64) -> String {
    if gb.fract().abs() < f64::EPSILON {
        format!("{gb:.0}GB")
    } else {
        format!("{gb:.1}GB")
    }
}

pub(crate) fn render_machines_table(machines: &[Machine], active_id: Option<&str>) -> String {
    if machines.is_empty() {
        return "no machines found — run `hanzo link` to link this host\n".to_string();
    }
    let mut out = String::new();
    for m in machines {
        let state = if m.state.is_empty() {
            "offline"
        } else {
            m.state.as_str()
        };
        let dot = match state {
            "online" => "●".green().to_string(),
            "revoked" => "✗".red().to_string(),
            _ => "○".dimmed().to_string(),
        };
        let active_marker = if active_id == Some(m.id.as_str()) {
            "*".cyan().bold().to_string()
        } else {
            " ".to_string()
        };
        let classes = m
            .execution_classes
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(|c| c.join(","))
            .unwrap_or_else(|| "-".to_string());
        let accel = m
            .accelerator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let mem = m.memory_gb.map(memory).unwrap_or_else(|| "-".to_string());
        let route_label = if m.routable { "routable" } else { "direct" };
        let owner = if m.owner_label.is_empty() {
            String::new()
        } else {
            format!("  {}", m.owner_label.dimmed())
        };
        out.push_str(&format!(
            "{active_marker} {dot} {}  {:<18}  {:<7}  {:<7}  {}/{:<6}  {:<8}  [{}]  {}  {}{}\n",
            m.id, m.name, m.kind, state, m.os, m.arch, route_label, classes, accel, mem, owner
        ));
    }
    out
}

pub(crate) fn render_cpus_table(val: &Value) -> String {
    let rows = val
        .get("cpus")
        .or_else(|| val.get("data").and_then(|d| d.get("cpus")))
        .or_else(|| val.get("data"))
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .cloned()
        .unwrap_or_default();
    if rows.is_empty() {
        return "no CPUs found — run `hanzo link` to link this host\n".to_string();
    }
    let mut out = String::new();
    for c in rows {
        let machine = c
            .get("machine")
            .or_else(|| c.get("name"))
            .or_else(|| c.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let model = c
            .get("model")
            .or_else(|| c.get("cpu_model"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let cores = c
            .get("cores")
            .or_else(|| c.get("logical_cores"))
            .and_then(Value::as_u64)
            .map(|n| format!("{n} cores"))
            .unwrap_or_else(|| "-".to_string());
        let arch = c.get("arch").and_then(Value::as_str).unwrap_or("-");
        let state = c.get("state").and_then(Value::as_str).unwrap_or("online");
        out.push_str(&format!(
            "{machine:<18}  {state:<8}  {arch:<6}  {cores:<10}  {model}\n"
        ));
    }
    out
}

pub(crate) fn render_gpus_table(val: &Value) -> String {
    let rows = val
        .get("gpus")
        .or_else(|| val.get("data").and_then(|d| d.get("gpus")))
        .or_else(|| val.get("data"))
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .cloned()
        .unwrap_or_default();
    if rows.is_empty() {
        return "no GPUs found — run `hanzo link` on a GPU host\n".to_string();
    }
    let mut out = String::new();
    for g in rows {
        let machine = g
            .get("machine")
            .or_else(|| g.get("machine_name"))
            .or_else(|| g.get("host"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let model = g
            .get("model")
            .or_else(|| g.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let backend = g
            .get("backend")
            .or_else(|| g.get("vendor"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let vram = g
            .get("vram_mb")
            .or_else(|| g.get("memory_mb"))
            .and_then(Value::as_u64)
            .map(|mb| format!("{}GB", mb / 1024))
            .or_else(|| g.get("vram_gb").and_then(Value::as_f64).map(memory))
            .unwrap_or_else(|| "-".to_string());
        let state = g.get("state").and_then(Value::as_str).unwrap_or("online");
        out.push_str(&format!(
            "{machine:<18}  {state:<8}  {backend:<8}  {vram:<8}  {model}\n"
        ));
    }
    out
}

async fn accounts(cfg: &mut Config, as_json: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let val = fetch_accounts(&seam).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!("{}", render_accounts_table(&val));
    Ok(())
}

pub(crate) fn render_accounts_table(val: &Value) -> String {
    let accounts = val
        .get("accounts")
        .or_else(|| val.get("data").and_then(|d| d.get("accounts")))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if accounts.is_empty() {
        return "no unified provider accounts found — run `hanzo link --share-providers` or `hanzo compute machines accounts add`\n".to_string();
    }
    let mut out = String::new();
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
        out.push_str(&format!(
            "{id}  {prov:<12}  {kind:<6}  {label:<18}  {state:<8}  [{}]\n",
            classes.join(",")
        ));
    }
    out
}

async fn usage(
    cfg: &mut Config,
    by: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let seam = open(cfg).await?;
    let val = fetch_usage(&seam, by, from, to).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    println!("{}", format_json(&val)?);
    Ok(())
}

pub(crate) fn select_machine(cfg: &mut Config, machine_id: &str) -> Result<String> {
    let trimmed = machine_id.trim();
    if trimmed.is_empty() {
        bail!("machine ID cannot be empty");
    }
    let selected = trimmed.to_string();
    cfg.update(|fresh| {
        fresh.device.active = Some(selected.clone());
        Ok(())
    })?;
    Ok(selected)
}

fn use_machine(cfg: &mut Config, machine_id: &str, as_json: bool) -> Result<()> {
    let selected = select_machine(cfg, machine_id)?;
    let payload = json!({
        "active": selected,
        "machine_id": selected,
        "config": cfg.effective_path().display().to_string(),
    });
    if as_json {
        println!("{}", format_json(&payload)?);
    } else {
        println!(
            "{} active target machine set to {}",
            "✓".green(),
            selected.bold()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server(
        expected_method: &'static str,
        expected_target: &'static str,
        status_line: &'static str,
        response_body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first = req.lines().next().unwrap_or("");
            assert!(
                first.starts_with(&format!("{expected_method} {expected_target} ")),
                "unexpected request line: {first} (expected {expected_method} {expected_target})"
            );
            let lower = req.to_ascii_lowercase();
            assert!(
                lower.contains("authorization: bearer test-jwt-123"),
                "missing bearer auth: {req}"
            );
            assert!(
                lower.contains("x-org-id: hanzo"),
                "missing x-org-id header: {req}"
            );
            let reply = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
            req
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn machines_query_builds_expected_params() {
        assert!(machines_query(None, None).is_empty());
        assert!(machines_query(Some("   "), Some("")).is_empty());
        assert_eq!(
            machines_query(Some("cuda"), None),
            vec!["execution_class=cuda"]
        );
        assert_eq!(machines_query(None, Some("online")), vec!["state=online"]);
        assert_eq!(
            machines_query(Some(" metal "), Some(" offline ")),
            vec!["execution_class=metal", "state=offline"]
        );
    }

    #[test]
    fn usage_query_builds_expected_params() {
        assert!(usage_query(None, None, None).is_empty());
        assert_eq!(
            usage_query(Some("model"), Some("2026-12-01T00:00:00Z"), None),
            vec!["by=model", "from=2026-12-01T00:00:00Z"]
        );
    }

    #[test]
    fn machine_contract_deserializes_with_and_without_optional_fields() {
        let payload = json!({
            "machines": [
                {
                    "id": "mch_dgx01",
                    "kind": "desktop",
                    "name": "dgx-spark",
                    "os": "linux",
                    "arch": "arm64",
                    "version": "8.5.1518",
                    "state": "online",
                    "routable": true,
                    "last_seen": "2026-12-16T08:00:00Z",
                    "linked_at": "2026-12-01T00:00:00Z",
                    "zap": "https://zap.hanzo.ai/v1/machines/mch_dgx01/zap",
                    "share_scope": "org",
                    "owned": true,
                    "owner_label": "z@hanzo.ai",
                    "execution_classes": ["cuda", "inference", "train"],
                    "accelerator": "NVIDIA GB10",
                    "memory_gb": 128
                },
                {
                    "id": "mch_van02",
                    "kind": "node",
                    "name": "van",
                    "os": "linux",
                    "arch": "amd64",
                    "version": "8.5.1518",
                    "state": "online",
                    "routable": false,
                    "last_seen": "2026-12-15T20:00:00Z",
                    "linked_at": "2026-11-15T00:00:00Z",
                    "zap": "",
                    "share_scope": "org",
                    "owned": true,
                    "owner_label": "z@hanzo.ai"
                }
            ]
        });

        let machines = decode_machines(&payload).unwrap();
        assert_eq!(machines.len(), 2);
        assert_eq!(machines[0].id, "mch_dgx01");
        assert!(machines[0].routable);
        assert!(machines[0].owned);
        assert_eq!(machines[0].owner_label, "z@hanzo.ai");
        assert_eq!(
            machines[0].execution_classes.as_deref(),
            Some(&["cuda".into(), "inference".into(), "train".into()][..])
        );
        assert_eq!(machines[0].accelerator.as_deref(), Some("NVIDIA GB10"));
        assert_eq!(machines[0].memory_gb, Some(128.0));

        assert_eq!(machines[1].id, "mch_van02");
        assert!(!machines[1].routable);
        assert_eq!(machines[1].execution_classes, None);
        assert_eq!(machines[1].accelerator, None);
        assert_eq!(machines[1].memory_gb, None);

        let table = render_machines_table(&machines, Some("mch_dgx01"));
        assert!(table.contains("mch_dgx01"));
        assert!(table.contains("cuda,inference,train"));
        assert!(table.contains("NVIDIA GB10"));
        assert!(table.contains("128GB"));
    }

    #[test]
    fn json_formatting_preserves_contract_fields() {
        let val = json!({
            "machines": [{
                "id": "mch_1",
                "state": "online"
            }]
        });
        let formatted = format_json(&val).unwrap();
        let parsed: Value = serde_json::from_str(&formatted).unwrap();
        assert_eq!(parsed, val);
    }

    #[test]
    fn select_machine_persists_to_config_and_rejects_empty() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.set_path_for_test(cfg_path.clone());
        cfg.update(|fresh| {
            fresh.default_org = Some("hanzo".into());
            Ok(())
        })
        .unwrap();

        assert!(select_machine(&mut cfg, "   ").is_err());

        let selected = select_machine(&mut cfg, "  mch_dgx01  ").unwrap();
        assert_eq!(selected, "mch_dgx01");
        assert_eq!(cfg.device.active.as_deref(), Some("mch_dgx01"));

        let reloaded = Config::load(Some(cfg_path)).unwrap();
        assert_eq!(reloaded.device.active.as_deref(), Some("mch_dgx01"));
        assert_eq!(reloaded.default_org.as_deref(), Some("hanzo"));
    }

    #[tokio::test]
    async fn fetch_machines_cpus_gpus_zap_accounts_and_usage_hit_canonical_endpoints() {
        let machines_body = r#"{"machines":[{"id":"mch_dgx01","kind":"desktop","name":"dgx","os":"linux","arch":"arm64","version":"8.5.1518","state":"online","routable":true,"last_seen":"2026-12-16T08:00:00Z","linked_at":"2026-12-01T00:00:00Z","zap":"https://zap.hanzo.ai/v1/machines/mch_dgx01/zap","share_scope":"org","owned":true,"owner_label":"z@hanzo.ai","execution_classes":["cuda"],"accelerator":"GB10","memory_gb":128}]}"#;
        let (base, srv) = spawn_mock_server(
            "GET",
            "/v1/machines?execution_class=cuda&state=online",
            "200 OK",
            machines_body,
        )
        .await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let (_, machines) = fetch_machines(&seam, Some("cuda"), Some("online"))
            .await
            .unwrap();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].id, "mch_dgx01");
        srv.await.unwrap();

        let cpus_body = r#"{"cpus":[{"machine":"van","cores":64,"arch":"amd64","model":"EPYC","state":"online"}]}"#;
        let (base, srv) = spawn_mock_server("GET", "/v1/cpus", "200 OK", cpus_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let cpus_val = fetch_cpus(&seam).await.unwrap();
        assert!(render_cpus_table(&cpus_val).contains("van"));
        srv.await.unwrap();

        let gpus_body = r#"{"gpus":[{"machine":"dgx","model":"NVIDIA GB10","backend":"cuda","vram_mb":131072,"state":"online"}]}"#;
        let (base, srv) = spawn_mock_server("GET", "/v1/gpus", "200 OK", gpus_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let gpus_val = fetch_gpus(&seam).await.unwrap();
        assert!(render_gpus_table(&gpus_val).contains("NVIDIA GB10"));
        srv.await.unwrap();

        let zap_body = r#"{"zap":"https://zap.hanzo.ai/v1/machines/mch_dgx01/zap"}"#;
        let (base, srv) =
            spawn_mock_server("GET", "/v1/machines/mch_dgx01/zap", "200 OK", zap_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let zap_val = fetch_zap(&seam, "mch_dgx01").await.unwrap();
        assert_eq!(
            zap_val["zap"],
            "https://zap.hanzo.ai/v1/machines/mch_dgx01/zap"
        );
        srv.await.unwrap();

        let accounts_body = r#"{"accounts":[{"id":"acc_1","provider":"anthropic","kind":"key","label":"work","state":"sealed","classes":["inference"]}]}"#;
        let (base, srv) =
            spawn_mock_server("GET", "/v1/machines/accounts", "200 OK", accounts_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let acc_val = fetch_accounts(&seam).await.unwrap();
        assert_eq!(acc_val["accounts"][0]["id"], "acc_1");
        assert!(render_accounts_table(&acc_val).contains("anthropic"));
        srv.await.unwrap();

        let usage_body = r#"{"totals":{"requests":42,"tokens":10000},"sources":[]}"#;
        let (base, srv) =
            spawn_mock_server("GET", "/v1/machines/usage", "200 OK", usage_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let usage_val = fetch_usage(&seam, None, None, None).await.unwrap();
        assert_eq!(usage_val["totals"]["requests"], 42);
        srv.await.unwrap();
    }

    #[test]
    fn compute_devices_is_deleted_and_machines_cpus_gpus_are_canonical() {
        use clap::{CommandFactory, Parser};

        let root_cmd = crate::Cli::command();
        assert!(
            root_cmd.find_subcommand("devices").is_none(),
            "top-level `hanzo devices` must be deleted"
        );
        let compute_cmd = root_cmd
            .find_subcommand("compute")
            .expect("compute command exists")
            .clone();
        assert!(
            compute_cmd.find_subcommand("devices").is_none(),
            "`hanzo compute devices` must be deleted"
        );
        assert!(compute_cmd.find_subcommand("machines").is_some());
        assert!(compute_cmd.find_subcommand("cpus").is_some());
        assert!(compute_cmd.find_subcommand("gpus").is_some());

        for bad in [
            &["hanzo", "compute", "devices"][..],
            &["hanzo", "compute", "machines", "link"][..],
        ] {
            assert!(
                crate::Cli::try_parse_from(bad).is_err(),
                "{bad:?} must fail cleanly"
            );
        }

        let empty_machines = render_machines_table(&[], None);
        assert!(empty_machines.contains("hanzo link"), "{empty_machines}");
        assert!(
            !empty_machines.contains("hanzo devices"),
            "{empty_machines}"
        );

        let empty_accounts = render_accounts_table(&json!({ "accounts": [] }));
        assert!(
            empty_accounts.contains("hanzo link --share-providers"),
            "{empty_accounts}"
        );
        assert!(
            !empty_accounts.contains("hanzo devices"),
            "{empty_accounts}"
        );
    }
}
