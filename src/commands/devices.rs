//! `hanzo devices` — every linked device (a person's desktops, phones, browsers
//! and CLIs, and the org's fleet nodes), provider accounts, usage, and target
//! device selection. Link this host with `hanzo link`.
//!
//! Talks to Hanzo Cloud (`/v1/devices`, `/v1/devices/accounts`,
//! `/v1/devices/usage`) through [`Seam`] using the active Hanzo IAM Bearer
//! session (`HANZO_API_KEY`, `HANZO_API_TOKEN`, or keyring) and `--as <org>`.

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
pub struct DevicesArgs {
    #[command(subcommand)]
    pub command: Option<DevicesCommand>,

    /// Filter devices by execution class (e.g. cuda, rocm, metal, cpu, vulkan, inference, train)
    #[arg(long)]
    pub class: Option<String>,

    /// Filter devices by state (`online` or `offline`)
    #[arg(long, value_parser = ["online", "offline"])]
    pub state: Option<String>,

    /// Emit raw JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum DevicesCommand {
    /// List linked devices (`GET /v1/devices`)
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
    /// Revoke a linked device (`DELETE /v1/devices/:id`); its key cannot link again
    #[command(visible_alias = "rm")]
    Revoke {
        /// Device id (`dev_...`)
        id: String,
    },
    /// Unified provider accounts (`/v1/devices/accounts`): list, seal a key, remove one
    #[command(args_conflicts_with_subcommands = true)]
    Accounts {
        #[command(subcommand)]
        command: Option<AccountsCommand>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show device and model usage summary (`GET /v1/devices/usage`)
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
    /// Select and persist the active target device ID in local Hanzo config
    Use {
        /// Target device ID (e.g. `dev_...` or `src_...`)
        device_id: String,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AccountsCommand {
    /// Seal a provider API key into Hanzo KMS (`POST /v1/devices/accounts`)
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
    /// Remove a KMS-sealed provider account (`DELETE /v1/devices/accounts/:id`)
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
pub struct Device {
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
pub struct DevicesResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    pub devices: Vec<Device>,
}

pub async fn run(cfg: &mut Config, args: DevicesArgs) -> Result<()> {
    match args.command {
        None => list(cfg, args.class.as_deref(), args.state.as_deref(), args.json).await,
        Some(DevicesCommand::List { class, state, json }) => {
            list(cfg, class.as_deref(), state.as_deref(), json).await
        }
        Some(DevicesCommand::Revoke { id }) => host::revoke(cfg, &id).await,
        Some(DevicesCommand::Accounts { command, json }) => match command {
            None => accounts(cfg, json).await,
            Some(AccountsCommand::Add {
                provider,
                label,
                key,
                json,
            }) => host::add_account(cfg, &provider, &label, &key, json).await,
            Some(AccountsCommand::Rm { id }) => host::delete_account(cfg, &id).await,
        },
        Some(DevicesCommand::Usage { by, from, to, json }) => {
            usage(cfg, by.as_deref(), from.as_deref(), to.as_deref(), json).await
        }
        Some(DevicesCommand::Use { device_id, json }) => use_device(cfg, &device_id, json),
    }
}

pub(crate) fn devices_query(class: Option<&str>, state: Option<&str>) -> Vec<String> {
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

/// The seam every `/v1/devices` read opens. `hanzo devices` and the console's
/// fleet both open it here and read through [`fetch_devices`], so a signed-out
/// caller gets the same sentence from each.
pub(crate) async fn open(cfg: &mut Config) -> Result<Seam> {
    Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await
}

pub(crate) async fn fetch_devices(
    seam: &Seam,
    class: Option<&str>,
    state: Option<&str>,
) -> Result<(Value, Vec<Device>)> {
    let query = devices_query(class, state);
    let val = seam
        .send_json(Method::GET, "/v1/devices", &query, None, "list devices")
        .await?;
    let devices = decode_devices(&val)?;
    Ok((val, devices))
}

async fn fetch_accounts(seam: &Seam) -> Result<Value> {
    seam.send_json(
        Method::GET,
        "/v1/devices/accounts",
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
        "/v1/devices/usage",
        &query,
        None,
        "fetch device usage",
    )
    .await
}

pub(crate) fn decode_devices(val: &Value) -> Result<Vec<Device>> {
    if let Some(arr) = val.get("devices") {
        return serde_json::from_value::<Vec<Device>>(arr.clone())
            .context("decoding devices list from response");
    }
    if let Some(arr) = val.get("data").and_then(|d| d.get("devices")) {
        return serde_json::from_value::<Vec<Device>>(arr.clone())
            .context("decoding devices list from data envelope");
    }
    if val.is_array() {
        return serde_json::from_value::<Vec<Device>>(val.clone())
            .context("decoding devices array");
    }
    let env: DevicesResponse =
        serde_json::from_value(val.clone()).context("decoding devices response")?;
    Ok(env.devices)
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
    let (val, devices) = fetch_devices(&open(cfg).await?, class, state).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!(
        "{}",
        render_devices_table(&devices, cfg.device.active.as_deref())
    );
    Ok(())
}

/// A device's reported memory, `128GB` or `15.5GB`.
pub(crate) fn memory(gb: f64) -> String {
    if gb.fract().abs() < f64::EPSILON {
        format!("{gb:.0}GB")
    } else {
        format!("{gb:.1}GB")
    }
}

pub(crate) fn render_devices_table(devices: &[Device], active_id: Option<&str>) -> String {
    if devices.is_empty() {
        return "no devices found — run `hanzo link` to link this host\n".to_string();
    }
    let mut out = String::new();
    for d in devices {
        let state = if d.state.is_empty() {
            "offline"
        } else {
            d.state.as_str()
        };
        let dot = match state {
            "online" => "●".green().to_string(),
            "revoked" => "✗".red().to_string(),
            _ => "○".dimmed().to_string(),
        };
        let active_marker = if active_id == Some(d.id.as_str()) {
            "*".cyan().bold().to_string()
        } else {
            " ".to_string()
        };
        let classes = d
            .execution_classes
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(|c| c.join(","))
            .unwrap_or_else(|| "-".to_string());
        let accel = d
            .accelerator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let mem = d.memory_gb.map(memory).unwrap_or_else(|| "-".to_string());
        let route_label = if d.routable { "routable" } else { "direct" };
        let owner = if d.owner_label.is_empty() {
            String::new()
        } else {
            format!("  {}", d.owner_label.dimmed())
        };
        out.push_str(&format!(
            "{active_marker} {dot} {}  {:<18}  {:<7}  {:<7}  {}/{:<6}  {:<8}  [{}]  {}  {}{}\n",
            d.id, d.name, d.kind, state, d.os, d.arch, route_label, classes, accel, mem, owner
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
        return "no unified provider accounts found — run `hanzo link --share-providers` or `hanzo devices accounts add`\n".to_string();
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

pub(crate) fn select_device(cfg: &mut Config, device_id: &str) -> Result<String> {
    let trimmed = device_id.trim();
    if trimmed.is_empty() {
        bail!("device ID cannot be empty");
    }
    let selected = trimmed.to_string();
    cfg.update(|fresh| {
        fresh.device.active = Some(selected.clone());
        Ok(())
    })?;
    Ok(selected)
}

fn use_device(cfg: &mut Config, device_id: &str, as_json: bool) -> Result<()> {
    let selected = select_device(cfg, device_id)?;
    let payload = json!({
        "active": selected,
        "device_id": selected,
        "config": cfg.effective_path().display().to_string(),
    });
    if as_json {
        println!("{}", format_json(&payload)?);
    } else {
        println!(
            "{} active target device set to {}",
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
    fn devices_query_builds_expected_params() {
        assert!(devices_query(None, None).is_empty());
        assert!(devices_query(Some("   "), Some("")).is_empty());
        assert_eq!(
            devices_query(Some("cuda"), None),
            vec!["execution_class=cuda"]
        );
        assert_eq!(devices_query(None, Some("online")), vec!["state=online"]);
        assert_eq!(
            devices_query(Some(" metal "), Some(" offline ")),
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
    fn device_contract_deserializes_with_and_without_optional_fields() {
        let payload = json!({
            "devices": [
                {
                    "id": "dev_dgx01",
                    "kind": "desktop",
                    "name": "dgx-spark",
                    "os": "linux",
                    "arch": "arm64",
                    "version": "8.5.1518",
                    "state": "online",
                    "routable": true,
                    "last_seen": "2026-12-16T08:00:00Z",
                    "linked_at": "2026-12-01T00:00:00Z",
                    "zap": "https://zap.hanzo.ai/v1/dev/zap/dev_dgx01",
                    "share_scope": "org",
                    "owned": true,
                    "owner_label": "z@hanzo.ai",
                    "execution_classes": ["cuda", "inference", "train"],
                    "accelerator": "NVIDIA GB10",
                    "memory_gb": 128
                },
                {
                    "id": "dev_mac02",
                    "kind": "laptop",
                    "name": "mbp-z",
                    "os": "darwin",
                    "arch": "arm64",
                    "version": "8.5.1518",
                    "state": "offline",
                    "routable": false,
                    "last_seen": "2026-12-15T20:00:00Z",
                    "linked_at": "2026-11-15T00:00:00Z",
                    "zap": "",
                    "share_scope": "personal",
                    "owned": true,
                    "owner_label": "z@hanzo.ai"
                }
            ]
        });

        let devices = decode_devices(&payload).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "dev_dgx01");
        assert!(devices[0].routable);
        assert!(devices[0].owned);
        assert_eq!(devices[0].owner_label, "z@hanzo.ai");
        assert_eq!(
            devices[0].execution_classes.as_deref(),
            Some(&["cuda".into(), "inference".into(), "train".into()][..])
        );
        assert_eq!(devices[0].accelerator.as_deref(), Some("NVIDIA GB10"));
        assert_eq!(devices[0].memory_gb, Some(128.0));

        assert_eq!(devices[1].id, "dev_mac02");
        assert!(!devices[1].routable);
        assert_eq!(devices[1].execution_classes, None);
        assert_eq!(devices[1].accelerator, None);
        assert_eq!(devices[1].memory_gb, None);

        let table = render_devices_table(&devices, Some("dev_dgx01"));
        assert!(table.contains("dev_dgx01"));
        assert!(table.contains("cuda,inference,train"));
        assert!(table.contains("NVIDIA GB10"));
        assert!(table.contains("128GB"));
    }

    #[test]
    fn json_formatting_preserves_contract_fields() {
        let val = json!({
            "devices": [{
                "id": "dev_1",
                "state": "online"
            }]
        });
        let formatted = format_json(&val).unwrap();
        let parsed: Value = serde_json::from_str(&formatted).unwrap();
        assert_eq!(parsed, val);
    }

    #[test]
    fn select_device_persists_to_config_and_rejects_empty() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.set_path_for_test(cfg_path.clone());
        cfg.update(|fresh| {
            fresh.default_org = Some("hanzo".into());
            Ok(())
        })
        .unwrap();

        assert!(select_device(&mut cfg, "   ").is_err());

        let selected = select_device(&mut cfg, "  dev_dgx01  ").unwrap();
        assert_eq!(selected, "dev_dgx01");
        assert_eq!(cfg.device.active.as_deref(), Some("dev_dgx01"));

        let reloaded = Config::load(Some(cfg_path)).unwrap();
        assert_eq!(reloaded.device.active.as_deref(), Some("dev_dgx01"));
        assert_eq!(reloaded.default_org.as_deref(), Some("hanzo"));
    }

    #[tokio::test]
    async fn fetch_devices_accounts_and_usage_hit_expected_endpoints() {
        let devices_body = r#"{"devices":[{"id":"dev_dgx01","kind":"desktop","name":"dgx","os":"linux","arch":"arm64","version":"8.5.1518","state":"online","routable":true,"last_seen":"2026-12-16T08:00:00Z","linked_at":"2026-12-01T00:00:00Z","zap":"https://zap.hanzo.ai/v1/dev/zap/dev_dgx01","share_scope":"org","owned":true,"owner_label":"z@hanzo.ai","execution_classes":["cuda"],"accelerator":"GB10","memory_gb":128}]}"#;
        let (base, srv) = spawn_mock_server(
            "GET",
            "/v1/devices?execution_class=cuda&state=online",
            "200 OK",
            devices_body,
        )
        .await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let (_, devices) = fetch_devices(&seam, Some("cuda"), Some("online"))
            .await
            .unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "dev_dgx01");
        srv.await.unwrap();

        let accounts_body = r#"{"accounts":[{"id":"acc_1","provider":"anthropic","kind":"key","label":"work","state":"sealed","classes":["inference"]}]}"#;
        let (base, srv) =
            spawn_mock_server("GET", "/v1/devices/accounts", "200 OK", accounts_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let acc_val = fetch_accounts(&seam).await.unwrap();
        assert_eq!(acc_val["accounts"][0]["id"], "acc_1");
        assert!(render_accounts_table(&acc_val).contains("anthropic"));
        srv.await.unwrap();

        let usage_body = r#"{"totals":{"requests":42,"tokens":10000},"sources":[]}"#;
        let (base, srv) = spawn_mock_server("GET", "/v1/devices/usage", "200 OK", usage_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let usage_val = fetch_usage(&seam, None, None, None).await.unwrap();
        assert_eq!(usage_val["totals"]["requests"], 42);
        srv.await.unwrap();
    }

    #[test]
    fn devices_subcommand_has_no_link_and_empty_hints_point_to_hanzo_link() {
        use clap::{CommandFactory, Parser};

        let devices_cmd = crate::Cli::command()
            .find_subcommand("compute")
            .expect("compute command exists")
            .find_subcommand("devices")
            .expect("devices command exists")
            .clone();
        assert!(
            devices_cmd.find_subcommand("link").is_none(),
            "`hanzo compute devices link` must not exist; `hanzo compute link` is the one way"
        );
        for bad in [
            &["hanzo", "compute", "devices", "link"][..],
            &["hanzo", "compute", "devices", "link", "--private"],
            &["hanzo", "compute", "devices", "link", "--once"],
        ] {
            assert!(
                crate::Cli::try_parse_from(bad).is_err(),
                "{bad:?} must fail cleanly"
            );
        }

        let empty_devices = render_devices_table(&[], None);
        assert!(empty_devices.contains("hanzo link"), "{empty_devices}");
        assert!(
            !empty_devices.contains("hanzo devices link"),
            "{empty_devices}"
        );

        let empty_accounts = render_accounts_table(&json!({ "accounts": [] }));
        assert!(
            empty_accounts.contains("hanzo link --share-providers"),
            "{empty_accounts}"
        );
        assert!(
            !empty_accounts.contains("hanzo devices link"),
            "{empty_accounts}"
        );
    }
}
