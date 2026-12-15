//! `hanzo monitor` — Real-time event-driven (SSE) telemetry & fleet monitor.
//!
//! Subscribes directly to `hanzod`'s coalesced Server-Sent Events stream
//! (`GET http://127.0.0.1:3690/v1/events`) so the dashboard updates instantaneously
//! on state changes without polling loops or cache pressure.

use anyhow::Result;
use colored::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::IsTerminal;
use std::time::Duration;

use crate::commands::up::compute::{canonical_os_arch, drain_sse_frames, parse_event_snapshot};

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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NodeStats {
    pub name: String,
    pub online: bool,
    pub model: String,
    pub engine: String,
    pub hardware: String,
    pub context_str: String,
    pub context_raw: usize,
    pub prefill_tok_s: f64,
    pub decode_tok_s: f64,
    pub kv_usage_pct: f64,
    pub kv_tokens: usize,
    pub kv_total: usize,
    pub spec_draft_acc: f64,
    pub in_flight: usize,
    pub queued: usize,
    pub prefix_hit_rate: f64,
    pub overlay_enabled: bool,
    pub total_tokens: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub requests_completed: u64,
    pub prefix_queries: u64,
    pub prefix_hits: u64,
    pub draft_tokens_total: u64,
    pub draft_tokens_accepted: u64,
    pub p50_latency_ms: f64,
    pub p95_latency_ms: f64,
    pub p99_latency_ms: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClusterTelemetry {
    pub nodes: Vec<NodeStats>,
    pub router_online: bool,
    pub router_url: String,
    pub router_routes: usize,
    pub router_balancing: String,
    pub router_overlay_routing: bool,
    pub total_requests: u64,
    pub total_tokens: u64,
    pub total_inflight: usize,
    pub total_queued: usize,
    pub cluster_p50_latency_ms: f64,
    pub cluster_p95_latency_ms: f64,
    pub cluster_p99_latency_ms: f64,
    pub cluster_prefill_tok_s: f64,
    pub cluster_decode_tok_s: f64,
    pub billing_org: String,
    pub billing_meter: String,
    pub billing_credits: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<MonitorSnapshot>,
}

/// Converts a live `hanzod` event snapshot into `ClusterTelemetry` for `hanzo status` / `hanzo up`.
pub fn telemetry_from_snapshot(snap: MonitorSnapshot) -> ClusterTelemetry {
    let loaded_label = if snap.loaded.is_empty() {
        "—".to_string()
    } else {
        snap.loaded
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let nodes: Vec<NodeStats> = snap
        .peers
        .iter()
        .map(|p| NodeStats {
            name: p.hostname.clone(),
            online: p.state == "online",
            model: if p.is_self {
                loaded_label.clone()
            } else {
                String::new()
            },
            engine: format!("hanzod ({}/{})", p.os, p.arch),
            hardware: if p.gpu_model.is_empty() {
                format!("{}/{}", p.os, p.arch)
            } else {
                p.gpu_model.clone()
            },
            ..Default::default()
        })
        .collect();
    let router_online = snap
        .services
        .iter()
        .any(|s| s.unit.contains("router") && s.active);
    let router_routes = snap.loaded.len();
    ClusterTelemetry {
        nodes,
        router_online,
        router_url: format!("http://{}", snap.http_addr),
        router_routes,
        router_balancing: "hanzod-sse".into(),
        router_overlay_routing: true,
        snapshot: Some(snap),
        ..Default::default()
    }
}

/// Reads the single cached daemon snapshot (`GET /v1/events/snapshot`) without polling loops.
pub async fn collect_telemetry() -> ClusterTelemetry {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
    {
        Ok(c) => c,
        Err(_) => return ClusterTelemetry::default(),
    };
    match fallback_snapshot(&client, "http://127.0.0.1:3690").await {
        Ok(snap) => telemetry_from_snapshot(snap),
        Err(_) => ClusterTelemetry::default(),
    }
}

/// Renders either the live `hanzod` snapshot (preferred) or legacy `ClusterTelemetry`.
pub fn render_dashboard(telem: &ClusterTelemetry) {
    if let Some(ref snap) = telem.snapshot {
        render_snapshot(snap);
        return;
    }
    let snap = MonitorSnapshot {
        node: "local".into(),
        cloud_url: "https://hanzo.app".into(),
        http_addr: telem.router_url.clone(),
        transport: "snapshot".into(),
        peers: telem
            .nodes
            .iter()
            .map(|n| PeerRow {
                hostname: n.name.clone(),
                gpu_model: n.hardware.clone(),
                state: if n.online {
                    "online".into()
                } else {
                    "offline".into()
                },
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    render_snapshot(&snap);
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
