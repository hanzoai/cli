//! Unified Workload Census & Correlated Incident Diagnostics.
//! Unifies Kubernetes pods, embedded Cloud plugins (sharing the Cloud PID without
//! double-counting), external plugin processes, systemd units, native processes,
//! and local inference workers into one model.

use crate::commands::console::providers::kubernetes::ResourceRow;
use serde::Serialize;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WorkloadRuntime {
    Pod,
    EmbeddedPlugin,
    ExternalPlugin,
    Systemd,
    Inference,
    Database,
    Process,
}

impl WorkloadRuntime {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pod => "Pod",
            Self::EmbeddedPlugin => "Embedded",
            Self::ExternalPlugin => "ExtPlugin",
            Self::Systemd => "Systemd",
            Self::Inference => "Inference",
            Self::Database => "Database",
            Self::Process => "Process",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UnifiedWorkload {
    pub name: String,
    pub runtime: WorkloadRuntime,
    pub host: String,
    pub pid: Option<u32>,
    pub ppid: Option<u32>,
    pub status: String,
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub detail: String,
    pub unhealthy: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Anomaly {
    pub severity: &'static str,
    pub code: &'static str,
    pub title: String,
    pub evidence: String,
    pub remediation: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CensusSnapshot {
    pub hostname: String,
    pub workloads: Vec<UnifiedWorkload>,
    pub embedded_plugins: Vec<String>,
    pub standalone_legacy_plugins: Vec<String>,
    pub postgres_backends: usize,
    pub quasar_port_2380_open: bool,
    pub kine_port_2379_open: bool,
    pub cloud_version: Option<String>,
    pub cloud_revision: Option<String>,
    pub anomalies: Vec<Anomaly>,
}

const EMBEDDED_IN_CLOUD_V851501: &[&str] = &["commerce", "dns", "skills"];

pub fn collect_census(k8s_pods: &[ResourceRow]) -> CensusSnapshot {
    let hostname = hostname_local();
    let mut workloads = Vec::new();
    let mut standalone_legacy_plugins = Vec::new();
    let mut postgres_backends = 0usize;
    let mut cloud_pids: Vec<(u32, String)> = Vec::new();

    // 1. Native processes (ps -eo pid,ppid,pcpu,pmem,comm,args)
    if let Ok(out) = Command::new("ps")
        .args(["-eo", "pid,ppid,pcpu,pmem,comm,args"])
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                continue;
            }
            let pid = parts[0].parse::<u32>().ok();
            let ppid = parts[1].parse::<u32>().ok();
            let cpu = parts[2].parse::<f32>().unwrap_or(0.0);
            let mem = parts[3].parse::<f32>().unwrap_or(0.0);
            let comm = parts[4];
            let args = if parts.len() > 5 {
                parts[5..].join(" ")
            } else {
                comm.to_string()
            };

            if comm == "postgres" || comm == "sqld" {
                postgres_backends += 1;
                continue;
            }

            if comm == "cloud" || args.starts_with("/cloud ") || args == "/cloud" {
                if let Some(p) = pid {
                    cloud_pids.push((p, args.clone()));
                }
                workloads.push(UnifiedWorkload {
                    name: "cloud".to_string(),
                    runtime: WorkloadRuntime::Process,
                    host: hostname.clone(),
                    pid,
                    ppid,
                    status: "Running".to_string(),
                    cpu_pct: cpu,
                    mem_pct: mem,
                    detail: args.chars().take(64).collect(),
                    unhealthy: false,
                });
                continue;
            }

            // Detect external plugin child processes (comm == "3" in bwrap or matching plugin binary)
            if comm == "3" || EMBEDDED_IN_CLOUD_V851501.contains(&comm) {
                let plugin_name = if comm == "3" {
                    parts.get(5).copied().unwrap_or("plugin")
                } else {
                    comm
                };
                if EMBEDDED_IN_CLOUD_V851501.contains(&plugin_name) {
                    standalone_legacy_plugins.push(format!("{plugin_name}(pid={})", pid.unwrap_or(0)));
                }
                workloads.push(UnifiedWorkload {
                    name: plugin_name.to_string(),
                    runtime: WorkloadRuntime::ExternalPlugin,
                    host: hostname.clone(),
                    pid,
                    ppid,
                    status: if EMBEDDED_IN_CLOUD_V851501.contains(&plugin_name) {
                        "LegacyExternal".to_string()
                    } else {
                        "Running".to_string()
                    },
                    cpu_pct: cpu,
                    mem_pct: mem,
                    detail: format!("ppid={}", ppid.unwrap_or(0)),
                    unhealthy: EMBEDDED_IN_CLOUD_V851501.contains(&plugin_name),
                });
                continue;
            }

            if matches!(comm, "hanzod" | "k3s-server" | "k3s" | "hanzo-ha-proxy") {
                workloads.push(UnifiedWorkload {
                    name: comm.to_string(),
                    runtime: WorkloadRuntime::Systemd,
                    host: hostname.clone(),
                    pid,
                    ppid,
                    status: "Running".to_string(),
                    cpu_pct: cpu,
                    mem_pct: mem,
                    detail: args.chars().take(64).collect(),
                    unhealthy: cpu > 250.0,
                });
                continue;
            }

            if comm.contains("llama")
                || comm.contains("mlx")
                || comm.contains("omlx")
                || comm == "engine"
                || args.contains("mlx_lm.server")
            {
                workloads.push(UnifiedWorkload {
                    name: comm.to_string(),
                    runtime: WorkloadRuntime::Inference,
                    host: hostname.clone(),
                    pid,
                    ppid,
                    status: "Serving".to_string(),
                    cpu_pct: cpu,
                    mem_pct: mem,
                    detail: args.chars().take(64).collect(),
                    unhealthy: false,
                });
            }
        }
    }

    // 2. Summarize Hanzo SQL / Postgres backends as one Database workload entry (not 200 rows)
    if postgres_backends > 0 {
        workloads.push(UnifiedWorkload {
            name: "hanzo-sql (pg18)".to_string(),
            runtime: WorkloadRuntime::Database,
            host: hostname.clone(),
            pid: None,
            ppid: None,
            status: format!("{postgres_backends} backends"),
            cpu_pct: 0.0,
            mem_pct: 0.0,
            detail: if postgres_backends > 50 {
                "excessive per-plugin pools — consolidate via Wave 2".to_string()
            } else {
                "healthy connection pool".to_string()
            },
            unhealthy: postgres_backends > 50,
        });
    }

    // 3. Probe local Cloud /v1/health to inspect version/revision and represent embedded plugins
    let (cloud_version, cloud_revision) = probe_local_cloud_health();
    let is_embedded_release = cloud_version
        .as_deref()
        .is_some_and(|v| v.contains("8.5.1501") || v.contains("8.5.150"));
    let embedded_plugins: Vec<String> = if is_embedded_release && standalone_legacy_plugins.is_empty()
    {
        let primary_cloud_pid = cloud_pids.first().map(|(p, _)| *p);
        for name in EMBEDDED_IN_CLOUD_V851501 {
            workloads.push(UnifiedWorkload {
                name: (*name).to_string(),
                runtime: WorkloadRuntime::EmbeddedPlugin,
                host: hostname.clone(),
                pid: primary_cloud_pid,
                ppid: None,
                status: "InProcess".to_string(),
                cpu_pct: 0.0,
                mem_pct: 0.0,
                detail: format!(
                    "shares /cloud PID {} (zero separate process)",
                    primary_cloud_pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "k8s".to_string())
                ),
                unhealthy: false,
            });
        }
        EMBEDDED_IN_CLOUD_V851501
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    } else {
        Vec::new()
    };

    // 4. Add Kubernetes Pods into unified workload census
    for pod in k8s_pods {
        workloads.push(UnifiedWorkload {
            name: format!("{}/{}", pod.namespace, pod.name),
            runtime: WorkloadRuntime::Pod,
            host: pod.node.clone(),
            pid: None,
            ppid: None,
            status: format!("{} ({})", pod.status, pod.ready),
            cpu_pct: 0.0,
            mem_pct: 0.0,
            detail: format!("restarts={} age={}", pod.restarts, pod.age),
            unhealthy: pod.unhealthy,
        });
    }

    let quasar_port_2380_open = tcp_open(2380);
    let kine_port_2379_open = tcp_open(2379);

    // 5. Correlated Incident & Anomaly Detection
    let mut anomalies = Vec::new();
    if !standalone_legacy_plugins.is_empty() {
        anomalies.push(Anomaly {
            severity: "WARN",
            code: "LEGACY_EXTERNAL_PLUGIN",
            title: format!(
                "{} legacy standalone plugin(s) running outside /cloud",
                standalone_legacy_plugins.len()
            ),
            evidence: standalone_legacy_plugins.join(", "),
            remediation:
                "Roll Cloud >= v8.5.1501 in k3s (commerce/dns/skills embedded) and disable legacy hanzo-local-cloud.service"
                    .to_string(),
        });
    }
    if cloud_pids.len() > 1 {
        anomalies.push(Anomaly {
            severity: "WARN",
            code: "DUPLICATE_CLOUD_RUNTIME",
            title: format!("{} Cloud processes detected on {hostname}", cloud_pids.len()),
            evidence: cloud_pids
                .iter()
                .map(|(p, a)| format!("pid={p} ({})", a.chars().take(40).collect::<String>()))
                .collect::<Vec<_>>()
                .join("; "),
            remediation:
                "Retire host bwrap hanzo-local-cloud.service once k3s cloud pod is Ready".to_string(),
        });
    }
    if postgres_backends > 50 {
        anomalies.push(Anomaly {
            severity: "WARN",
            code: "EXCESS_SQL_POOLS",
            title: format!("{postgres_backends} Postgres/hanzo-sql backend processes on {hostname}"),
            evidence: "Each external plugin process holds an independent SQL connection pool"
                .to_string(),
            remediation:
                "Consolidate control-plane plugins in-process (hanzo-inc/cloud#1220) and pool via hanzo-sql in k3s"
                    .to_string(),
        });
    }
    if kine_port_2379_open && !quasar_port_2380_open {
        anomalies.push(Anomaly {
            severity: "CRIT",
            code: "QUASAR_PEER_PORT_DOWN",
            title: "Kine (:2379) is up but Quasar consensus peer port (:2380) is closed".to_string(),
            evidence: format!("{hostname}:2380 unreachable — risk of quorum loss & k3s retry storm"),
            remediation:
                "Inspect hanzod :2380 ownership, verify 2/3 Quasar quorum, and ensure hanzoai/node#39 async close fix is deployed"
                    .to_string(),
        });
    }
    for pod in k8s_pods.iter().filter(|p| p.unhealthy) {
        anomalies.push(Anomaly {
            severity: if pod.status.contains("CrashLoop") {
                "CRIT"
            } else {
                "WARN"
            },
            code: "UNHEALTHY_POD",
            title: format!("Pod {}/{} is {} ({})", pod.namespace, pod.name, pod.status, pod.ready),
            evidence: format!("node={} restarts={} age={}", pod.node, pod.restarts, pod.age),
            remediation: format!(
                "Run `hanzo console logs {} -n {} --previous` or press `L`/`d` in Workloads view",
                pod.name, pod.namespace
            ),
        });
    }

    CensusSnapshot {
        hostname,
        workloads,
        embedded_plugins,
        standalone_legacy_plugins,
        postgres_backends,
        quasar_port_2380_open,
        kine_port_2379_open,
        cloud_version,
        cloud_revision,
        anomalies,
    }
}

fn hostname_local() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

fn tcp_open(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(120),
    )
    .is_ok()
}

fn probe_local_cloud_health() -> (Option<String>, Option<String>) {
    for port in [8000u16, 8010u16] {
        if !tcp_open(port) {
            continue;
        }
        if let Ok(out) = Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "1",
                &format!("http://127.0.0.1:{port}/v1/health"),
            ])
            .output()
        {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let ver = v.get("version").and_then(|x| x.as_str()).map(String::from);
                let rev = v.get("revision").and_then(|x| x.as_str()).map(String::from);
                if ver.is_some() || rev.is_some() {
                    return (ver, rev);
                }
            }
        }
    }
    (None, None)
}
