//! `hanzo monitor` — this machine's `hanzod`, live, and the fleet table.
//!
//! `hanzo monitor` subscribes to the local `hanzod`'s coalesced Server-Sent Events
//! stream (`GET /v1/events`) and redraws on each state change.
//!
//! The fleet (`hanzo status --infer`, the `hanzo up`
//! board) is the org's device registry, `GET /v1/devices`, read through the seam
//! `hanzo devices list` reads through: one row per record, named by the record,
//! hardware and engines as the device reported them. Nothing about a machine is
//! written here; what the record does not carry reads `—`.

use anyhow::Result;
use colored::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::IsTerminal;
use std::time::Duration;

use crate::commands::machines::{self, host::MachineProvider, Machine};
use crate::commands::product::Seam;
use crate::commands::up::compute::{canonical_os_arch, drain_sse_frames, parse_event_snapshot};
use crate::config::Config;

#[derive(clap::Args, Clone, Debug)]
pub struct Args {
    /// Watch mode: stream live SSE events until Ctrl+C
    #[arg(short = 'w', long)]
    pub watch: bool,

    /// Non-interactive: print a single live snapshot and exit
    #[arg(short = '1', long, conflicts_with = "watch")]
    pub once: bool,

    /// Kept for backwards CLI compatibility (SSE pushes immediately on state change)
    #[arg(short = 'i', long, default_value_t = 2)]
    pub interval: u64,

    /// Output raw snapshot JSON (or NDJSON stream with --watch)
    #[arg(long)]
    pub json: bool,

    /// Override local hanzod URL (default: http://127.0.0.1:3690)
    #[arg(long, default_value = "http://127.0.0.1:3690")]
    pub hanzod: String,
}

/// One machine of the fleet, as its `/v1/devices` record states it. The record
/// names no engine metrics endpoint, so nothing here is a live engine reading:
/// a figure the record does not carry is absent and renders `—`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeStats {
    pub name: String,
    pub online: bool,
    pub os: String,
    pub arch: String,
    pub version: String,
    /// The accelerator and memory the device reported; `None` when it reported neither.
    pub hardware: Option<String>,
    /// Its `local_ai` providers (local inference engines), by provider name.
    pub engines: Vec<String>,
    /// The model ids those engines expose, first seen first.
    pub models: Vec<String>,
    /// The last accepted heartbeat, RFC 3339.
    pub last_seen: Option<String>,
}

/// The fleet: one [`NodeStats`] per `/v1/devices` record, in the registry's order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClusterTelemetry {
    pub nodes: Vec<NodeStats>,
}

impl ClusterTelemetry {
    pub fn online(&self) -> usize {
        self.nodes.iter().filter(|n| n.online).count()
    }
}

/// What every engine throughput, latency and token figure reads: no device record
/// carries an engine metrics endpoint to read them from.
pub const NO_ENGINE_METRICS: &str = "— (no device record carries engine metrics)";

/// A `/v1/machines` record as a fleet row.
pub fn node_stats(d: &Machine) -> NodeStats {
    let accelerator = d
        .accelerator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let memory = d.memory_gb.filter(|gb| *gb > 0.0).map(machines::memory);
    let hardware = match (accelerator, memory) {
        (Some(a), Some(m)) => Some(format!("{a} · {m}")),
        (Some(a), None) => Some(a.to_string()),
        (None, m) => m,
    };
    let engines: Vec<&MachineProvider> = d
        .providers
        .iter()
        .filter(|p| p.kind == "local_ai")
        .collect();
    let mut models: Vec<String> = Vec::new();
    for m in engines.iter().flat_map(|p| &p.models) {
        if !models.contains(m) {
            models.push(m.clone());
        }
    }
    let (os, arch) = canonical_os_arch(&d.os, &d.arch);
    NodeStats {
        name: d.name.clone(),
        online: d.state == "online",
        os,
        arch,
        version: d.version.clone(),
        hardware,
        engines: engines.iter().map(|p| p.provider.clone()).collect(),
        models,
        last_seen: Some(d.last_seen.clone()).filter(|s| !s.is_empty()),
    }
}

/// The fleet off `GET /v1/machines`, read through the seam `hanzo compute machines`
/// reads through: a refusal is that command's error, word for word.
pub async fn fleet(seam: &Seam) -> Result<ClusterTelemetry> {
    let (_, records) = machines::fetch_machines(seam, None, None).await?;
    Ok(ClusterTelemetry {
        nodes: records.iter().map(node_stats).collect(),
    })
}

/// The signed-in caller's fleet. Signed out, it fails with the sentence
/// `hanzo compute machines` prints, and the command exits non-zero.
pub async fn collect_telemetry(cfg: &mut Config) -> Result<ClusterTelemetry> {
    fleet(&machines::open(cfg).await?).await
}

/// `—` for an empty list, else its items joined.
pub fn listed(items: &[String]) -> String {
    if items.is_empty() {
        "—".into()
    } else {
        items.join(", ")
    }
}

/// `os/arch`, or `—` when the record names neither.
fn platform(n: &NodeStats) -> String {
    if n.os.is_empty() && n.arch.is_empty() {
        "—".into()
    } else {
        format!("{}/{}", n.os, n.arch)
    }
}

/// The fleet table, every column straight off the record.
pub fn render_dashboard(telem: &ClusterTelemetry) {
    print!("{}", dashboard(telem));
}

fn dashboard(telem: &ClusterTelemetry) -> String {
    let mut out = format!(
        "{} ({} machines · {} online)\n",
        "Fleet".bold(),
        telem.nodes.len(),
        telem.online()
    );
    if telem.nodes.is_empty() {
        out.push_str("  no devices found — run `hanzo link` to link this host\n");
        return out;
    }
    out.push_str(&format!(
        "  {:<14} {:<8} {:<13} {:<26} {:<16} {:<28} {:<12} {}\n",
        "NAME".dimmed(),
        "STATE".dimmed(),
        "PLATFORM".dimmed(),
        "HARDWARE".dimmed(),
        "ENGINE".dimmed(),
        "MODELS".dimmed(),
        "VERSION".dimmed(),
        "LAST SEEN".dimmed()
    ));
    for n in &telem.nodes {
        let dot = if n.online {
            "●".green()
        } else {
            "○".dimmed()
        };
        out.push_str(&format!(
            "{dot} {:<14} {:<8} {:<13} {:<26} {:<16} {:<28} {:<12} {}\n",
            n.name,
            if n.online { "online" } else { "offline" },
            platform(n),
            n.hardware.as_deref().unwrap_or("—"),
            listed(&n.engines),
            listed(&n.models),
            if n.version.is_empty() {
                "—"
            } else {
                n.version.as_str()
            },
            n.last_seen.as_deref().unwrap_or("—")
        ));
    }
    out.push_str(&format!(
        "  {} {NO_ENGINE_METRICS}\n",
        "engine metrics:".dimmed()
    ));
    out
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub seq: u64,
    pub node: String,
    pub version: String,
    pub cloud_url: String,
    pub http_addr: String,
    pub gpu_mem_gib: Option<f64>,
    pub ram_used_gib: Option<f64>,
    pub ram_total_gib: Option<f64>,
    pub loaded: Vec<LoadedRow>,
    pub disk_models_count: usize,
    pub services: Vec<ServiceRow>,
    pub peers: Vec<PeerRow>,
    pub transport: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoadedRow {
    pub id: String,
    pub port: u16,
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ServiceRow {
    pub unit: String,
    pub label: String,
    pub active: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PeerRow {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub gpu_model: String,
    pub memory_gib: f64,
    pub state: String,
    pub rtt_ms: Option<f64>,
    pub is_self: bool,
}

pub fn snapshot_from_event(val: &Value, transport: &str) -> MonitorSnapshot {
    let (models, _) = parse_event_snapshot(val);
    let loaded: Vec<LoadedRow> = models
        .iter()
        .filter(|m| m.loaded)
        .map(|m| LoadedRow {
            id: m.id.clone(),
            port: m.port.unwrap_or(3690),
            source: "hanzod".into(),
        })
        .collect();
    let disk_models_count = val
        .get("disk_models")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    let services: Vec<ServiceRow> = val
        .get("services")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|s| ServiceRow {
                    unit: s
                        .get("unit")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    label: s
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    active: s.get("active").and_then(|v| v.as_bool()).unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();

    let parse_card = |c: &Value, is_self: bool| -> Option<PeerRow> {
        let hostname = c
            .get("hostname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if hostname.is_empty() {
            return None;
        }
        let (os, arch) = canonical_os_arch(
            c.get("os").and_then(|v| v.as_str()).unwrap_or(""),
            c.get("arch").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let gpu_model = c
            .get("gpu_model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let mem_bytes = c.get("memory_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        let state = if is_self {
            "online".to_string()
        } else {
            match c.get("state").and_then(|v| v.as_str()).unwrap_or("healthy") {
                "healthy" | "online" | "active" => "online".to_string(),
                other => other.to_string(),
            }
        };
        let rtt_ms = c.get("rtt_ms").and_then(|v| v.as_f64());
        Some(PeerRow {
            hostname,
            os,
            arch,
            gpu_model,
            memory_gib: mem_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            state,
            rtt_ms,
            is_self,
        })
    };

    let mut peers: Vec<PeerRow> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(self_card) = val.get("self_card").or_else(|| val.get("self")) {
        if let Some(row) = parse_card(self_card, true) {
            seen.insert(row.hostname.to_lowercase());
            peers.push(row);
        }
    }
    if let Some(arr) = val.get("peers").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(row) = parse_card(item, false) {
                if seen.insert(row.hostname.to_lowercase()) {
                    peers.push(row);
                }
            }
        }
    }

    MonitorSnapshot {
        seq: val.get("seq").and_then(|v| v.as_u64()).unwrap_or(0),
        node: val
            .get("node")
            .and_then(|v| v.as_str())
            .unwrap_or("local")
            .to_string(),
        version: val
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        cloud_url: val
            .get("cloud_url")
            .and_then(|v| v.as_str())
            .unwrap_or("https://hanzo.app")
            .to_string(),
        http_addr: val
            .get("http_addr")
            .and_then(|v| v.as_str())
            .unwrap_or("127.0.0.1:3690")
            .to_string(),
        gpu_mem_gib: val.get("gpu_mem_gib").and_then(|v| v.as_f64()),
        ram_used_gib: val.get("ram_used_gib").and_then(|v| v.as_f64()),
        ram_total_gib: val.get("ram_total_gib").and_then(|v| v.as_f64()),
        loaded,
        disk_models_count,
        services,
        peers,
        transport: transport.to_string(),
    }
}

fn render_snapshot(snap: &MonitorSnapshot) {
    println!(
        "{}  {}  {}  {}",
        "HANZO MONITOR".bold().cyan(),
        format!("node:{}", snap.node).white().bold(),
        format!("v{}", snap.version).dimmed(),
        format!("[{} · seq {}]", snap.transport, snap.seq).green()
    );
    let mem_str = match (snap.gpu_mem_gib, snap.ram_used_gib, snap.ram_total_gib) {
        (Some(g), Some(u), Some(t)) => format!("GPU {g:.1} GiB  ·  RAM {u:.1} / {t:.1} GiB"),
        (None, Some(u), Some(t)) => format!("RAM {u:.1} / {t:.1} GiB"),
        _ => "memory telemetry pending".to_string(),
    };
    println!(
        "  {}  ·  Cloud: {}  ·  Local: http://{}",
        mem_str,
        snap.cloud_url.cyan().underline(),
        snap.http_addr
    );

    println!();
    println!(
        "{} ({} loaded · {} on disk)",
        "Models".bold(),
        snap.loaded.len(),
        snap.disk_models_count
    );
    if snap.loaded.is_empty() {
        println!("  {}", "No models currently loaded".dimmed());
    } else {
        for m in &snap.loaded {
            println!("  {} {:<22} :{}", "●".green(), m.id.bold(), m.port);
        }
    }

    println!();
    println!("{} ({} machines)", "Fleet".bold(), snap.peers.len());
    println!(
        "  {:<12} {:<14} {:<24} {:>8} {:>8}  {}",
        "HOST".dimmed(),
        "PLATFORM".dimmed(),
        "GPU".dimmed(),
        "RAM".dimmed(),
        "RTT".dimmed(),
        "STATE".dimmed()
    );
    for p in &snap.peers {
        let dot = if p.state == "online" {
            "●".green()
        } else {
            "○".red()
        };
        let host = if p.is_self {
            format!("{}*", p.hostname)
        } else {
            p.hostname.clone()
        };
        let plat = format!("{}/{}", p.os, p.arch);
        let gpu = if p.gpu_model.is_empty() {
            "—".to_string()
        } else {
            p.gpu_model.clone()
        };
        let ram = if p.memory_gib >= 1.0 {
            format!("{:.0} GiB", p.memory_gib)
        } else {
            "—".to_string()
        };
        let rtt = if p.is_self {
            "local".to_string()
        } else if let Some(ms) = p.rtt_ms {
            format!("{ms:.1} ms")
        } else {
            "—".to_string()
        };
        println!(
            "  {dot} {:<10} {:<14} {:<24} {:>8} {:>8}  {}",
            host.bold(),
            plat,
            gpu,
            ram,
            rtt,
            p.state
        );
    }

    if !snap.services.is_empty() {
        println!();
        println!("{}", "Local Services".bold());
        for s in &snap.services {
            let dot = if s.active {
                "●".green()
            } else {
                "○".dimmed()
            };
            println!("  {dot} {}", s.label);
        }
    }
}

async fn fallback_snapshot(client: &reqwest::Client, base: &str) -> Result<MonitorSnapshot> {
    if let Ok(resp) = client
        .get(format!("{base}/v1/events/snapshot"))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                return Ok(snapshot_from_event(&v, "snapshot"));
            }
        }
    }
    let mesh = client
        .get(format!("{base}/v1/mesh"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    Ok(snapshot_from_event(&mesh, "mesh-fallback"))
}

pub async fn run(args: &Args) -> Result<()> {
    let watch = !args.once && (args.watch || std::io::stdout().is_terminal());
    let base = args.hanzod.trim_end_matches('/');
    let sse_url = format!("{base}/v1/events");

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .build()?;

    let mut last_event_id: Option<String> = None;
    let mut backoff_secs: u64 = 1;

    loop {
        let mut req = client.get(&sse_url).header("Accept", "text/event-stream");
        if let Some(ref id) = last_event_id {
            req = req.header("Last-Event-ID", id);
        }

        match req.send().await {
            Ok(mut resp) if resp.status().is_success() => {
                backoff_secs = 1;
                let mut buf = String::new();
                while let Ok(Some(chunk)) = resp.chunk().await {
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    for (id, event, data) in drain_sse_frames(&mut buf) {
                        if let Some(i) = id {
                            last_event_id = Some(i);
                        }
                        if event != "snapshot" && event != "message" {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(&data) else {
                            continue;
                        };
                        let snap = snapshot_from_event(&val, "sse");
                        if args.json {
                            if watch {
                                println!("{}", serde_json::to_string(&snap)?);
                            } else {
                                println!("{}", serde_json::to_string_pretty(&snap)?);
                                return Ok(());
                            }
                        } else {
                            if watch {
                                print!("\x1B[2J\x1B[1;1H");
                            }
                            render_snapshot(&snap);
                            if !watch {
                                return Ok(());
                            }
                            println!();
                            println!(
                                "{}",
                                "Streaming live SSE events from hanzod (zero polling · Ctrl+C to exit)..."
                                    .dimmed()
                            );
                        }
                    }
                }
            }
            _ => {
                let snap = fallback_snapshot(&client, base).await?;
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&snap)?);
                    return Ok(());
                }
                if watch {
                    print!("\x1B[2J\x1B[1;1H");
                }
                render_snapshot(&snap);
                if !watch {
                    return Ok(());
                }
            }
        }

        if !watch {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(15);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::product::SIGNED_OUT_HINT;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Three `/v1/devices` records as the cloud returns them: `isis` online with a
    /// login and a `local_ai` engine (one model listed twice), `ra` offline with
    /// nothing reported, `van` with memory but no accelerator.
    const MACHINES: &str = r#"{"machines":[
        {"id":"dev_isis","kind":"desktop","name":"isis","os":"macos","arch":"aarch64",
         "version":"8.5.1526","state":"online","routable":true,
         "last_seen":"2026-12-17T08:00:00Z","linked_at":"2026-12-01T00:00:00Z",
         "owned":true,"accelerator":"Apple M4 Max","memory_gb":128,
         "providers":[
           {"provider":"claude","instance":"claude","kind":"login","state":"ready","shared":false},
           {"provider":"ollama","instance":"ollama-local","kind":"local_ai","state":"ready",
            "shared":false,"models":["zen5-mini","qwen3-8b","zen5-mini"]}
         ]},
        {"id":"dev_ra","kind":"desktop","name":"ra","os":"darwin","arch":"arm64",
         "version":"","state":"offline","routable":false,"last_seen":"",
         "linked_at":"2026-12-01T00:00:00Z","owned":true,"providers":null},
        {"id":"dev_van","kind":"node","name":"van","os":"linux","arch":"amd64",
         "version":"8.5.1526","state":"online","routable":false,
         "linked_at":"2026-12-01T00:00:00Z","owned":false,"memory_gb":62.5}
    ]}"#;

    /// Answers one request with `status` and `body`, handing back the request line.
    async fn serve_once(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
            req.lines().next().unwrap_or("").to_string()
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn node_stats_reads_the_record_and_invents_nothing() {
        let records = machines::decode_machines(&serde_json::from_str(MACHINES).unwrap()).unwrap();
        let nodes: Vec<NodeStats> = records.iter().map(node_stats).collect();

        assert_eq!(
            nodes[0],
            NodeStats {
                name: "isis".into(),
                online: true,
                os: "darwin".into(),
                arch: "arm64".into(),
                version: "8.5.1526".into(),
                hardware: Some("Apple M4 Max · 128GB".into()),
                engines: vec!["ollama".into()],
                models: vec!["zen5-mini".into(), "qwen3-8b".into()],
                last_seen: Some("2026-12-17T08:00:00Z".into()),
            }
        );
        // A record that reports nothing reads as nothing: no hardware, engine,
        // model, version or heartbeat is supplied for it.
        assert_eq!(
            nodes[1],
            NodeStats {
                name: "ra".into(),
                online: false,
                os: "darwin".into(),
                arch: "arm64".into(),
                ..NodeStats::default()
            }
        );
        assert_eq!(nodes[2].hardware.as_deref(), Some("62.5GB"));
        assert!(nodes[2].engines.is_empty());

        let telem = ClusterTelemetry { nodes };
        assert_eq!(telem.online(), 2);
        let text = dashboard(&telem);
        assert!(text.contains("3 machines · 2 online"), "{text}");
        assert!(text.contains("isis") && text.contains("ra") && text.contains("van"));
        assert!(text.contains("Apple M4 Max · 128GB"));
        assert!(text.contains("zen5-mini, qwen3-8b"));
        assert!(text.contains("2026-12-17T08:00:00Z"));
        assert!(text.contains(NO_ENGINE_METRICS));
        for absent in ["dbc", "claude", "Unmetered", "tok/s", " ms"] {
            assert!(!text.contains(absent), "{absent:?} in {text}");
        }
    }

    #[test]
    fn an_empty_registry_says_so() {
        let text = dashboard(&ClusterTelemetry::default());
        assert!(text.contains("0 machines · 0 online"));
        assert!(text.contains("hanzo link"));
        assert!(!text.contains("hanzo devices link"));
    }

    #[tokio::test]
    async fn fleet_is_one_row_per_v1_machines_record() {
        let (base, srv) = serve_once("200 OK", MACHINES).await;
        let seam = Seam::for_http_test(&base, "test-jwt", None);
        let telem = fleet(&seam).await.unwrap();
        let names: Vec<&str> = telem.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["isis", "ra", "van"]);
        assert!(srv.await.unwrap().starts_with("GET /v1/machines "));
    }

    #[tokio::test]
    async fn signed_out_fleet_fails_with_the_machines_list_sentence() {
        const REFUSED: &str = r#"{"error":"validated principal is required"}"#;
        let (base, srv) = serve_once("401 Unauthorized", REFUSED).await;
        let console = fleet(&Seam::for_http_test(&base, "", None))
            .await
            .expect_err("a signed-out fleet read is an error, never an empty fleet");
        srv.await.unwrap();

        let (base, srv) = serve_once("401 Unauthorized", REFUSED).await;
        let list = machines::fetch_machines(&Seam::for_http_test(&base, "", None), None, None)
            .await
            .unwrap_err();
        srv.await.unwrap();

        assert_eq!(format!("{console:#}"), format!("{list:#}"));
        assert_eq!(
            format!("{console:#}"),
            format!("list machines: {SIGNED_OUT_HINT}")
        );
    }

    #[test]
    fn parses_monitor_snapshot_from_hanzod_sse_event() {
        let payload = serde_json::json!({
            "seq": 7,
            "node": "evo",
            "version": "0.6.3",
            "cloud_url": "https://hanzo.app",
            "http_addr": "127.0.0.1:3690",
            "gpu_mem_gib": 28.7,
            "ram_used_gib": 54.0,
            "ram_total_gib": 122.0,
            "loaded": [
                {"id": "zen-7", "port": 36900, "source": "engine", "managed": false},
                {"id": "kai-2", "port": 8082, "source": "kai", "managed": false},
                {"id": "enso-1", "port": 8080, "source": "enso", "managed": false}
            ],
            "disk_models": [{"id": "zen-7", "title": "zen-7", "size_gib": 22.0}],
            "self_card": {
                "hostname": "evo",
                "os": "linux",
                "arch": "amd64",
                "gpu_model": "AMD Strix Halo",
                "memory_bytes": 131_000_000_000u64
            },
            "peers": [
                {
                    "hostname": "dbc",
                    "os": "macos",
                    "arch": "aarch64",
                    "gpu_model": "Apple M4 Max",
                    "memory_bytes": 137_438_953_472u64,
                    "state": "healthy",
                    "rtt_ms": 2.4
                }
            ]
        });

        let snap = snapshot_from_event(&payload, "sse");
        assert_eq!(snap.seq, 7);
        assert_eq!(snap.node, "evo");
        assert_eq!(snap.cloud_url, "https://hanzo.app");
        assert_eq!(snap.loaded.len(), 3);
        assert_eq!(snap.peers.len(), 2);
        assert_eq!(snap.peers[0].hostname, "evo");
        assert!(snap.peers[0].is_self);
        assert_eq!(snap.peers[1].hostname, "dbc");
        assert_eq!(snap.peers[1].os, "darwin");
        assert_eq!(snap.peers[1].arch, "arm64");
        assert_eq!(snap.peers[1].gpu_model, "Apple M4 Max");
    }
}
