//! `hanzo console` — Unified Infrastructure Operations CLI & 10-view Ratatui TUI.
//! Every interactive capability is also exposed as a scriptable subcommand with `--json`.

pub mod app;
mod clean;
mod drawer;
pub mod fuzzy;
mod input;
mod keys;
pub mod lens;
mod palette;
pub mod providers;
mod screen;
mod theme;

use crate::config::Config;
use anyhow::Result;
use clap::{Args, Subcommand};
use providers::cloud;
use providers::kubernetes::{KubeProvider, ResourceKind};
use providers::workloads::collect_census;

#[derive(Debug, Clone, Args)]
pub struct ConsoleArgs {
    /// Kubernetes context to connect to (defaults to active kubeconfig context)
    #[arg(long, global = true)]
    pub context: Option<String>,

    /// Target Kubernetes namespace (defaults to `hanzo`)
    #[arg(short = 'n', long, global = true)]
    pub namespace: Option<String>,

    /// List resources across all authorized namespaces
    #[arg(short = 'A', long = "all-namespaces", global = true)]
    pub all_namespaces: bool,

    /// Target machine filter
    #[arg(long, global = true)]
    pub machine: Option<String>,

    /// Enforce read-only mode (default: true; pass --allow-mutations to enable restart/delete)
    #[arg(long, global = true, default_value_t = true)]
    pub read_only: bool,

    /// Explicitly allow mutating actions (restart, confirmed delete)
    #[arg(long, global = true, default_value_t = false)]
    pub allow_mutations: bool,

    /// Emit machine-readable JSON instead of human tables
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<ConsoleSubcommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ConsoleSubcommand {
    /// List Kubernetes pods (`hanzo console pods [-A]`)
    #[command(visible_alias = "po")]
    Pods,
    /// List cluster nodes (`hanzo console nodes`)
    #[command(visible_alias = "no")]
    Nodes,
    /// List deployments (`hanzo console deployments`)
    #[command(visible_alias = "deploy")]
    Deployments,
    /// List services & unified Cloud embedded/external plugin census
    #[command(visible_alias = "svc")]
    Services,
    /// Unified workload census across k8s pods, embedded Cloud plugins, systemd, and native processes
    Workloads,
    /// List fleet machines across all signed-in accounts (`/v1/machines` → `/v1/devices`, targets, GPUs)
    #[command(visible_alias = "ma")]
    Machines,
    /// List all detected local and cloud coding agents across all signed-in accounts & machines
    #[command(visible_alias = "ag")]
    Agents,
    /// List all managed GPU jobs (`/v1/gpus/runs`) across all signed-in accounts
    #[command(visible_alias = "gpu-jobs")]
    Jobs,
    /// List live Hanzo Factory CI runs and runner queue summary
    #[command(visible_alias = "ci")]
    Factory,
    /// List active local/fleet inference models and engines
    Models,
    /// List Kubernetes events
    #[command(visible_alias = "ev")]
    Events,
    /// Dynamically discover Kubernetes API resources & CRDs
    Apis,
    /// Inspect storage, PVCs, and Hanzo SQL backend pools
    Storage,
    /// Inspect ingress, tunnels, and Quasar/Kine network listeners
    Network,
    /// Stream/fetch container logs (`--previous` for prior container)
    Logs {
        pod: String,
        // No short: `-c` is the global `--config` on every subcommand.
        #[arg(long)]
        container: Option<String>,
        #[arg(short = 'p', long)]
        previous: bool,
        #[arg(long, default_value_t = 200)]
        tail: usize,
    },
    /// Describe a Kubernetes resource with recent events
    Describe { kind: String, name: String },
    /// Run correlated read-only diagnostics across Kubernetes and host processes
    Diagnose,
    /// Open legacy `hanzo up` compute/sandbox dashboard
    Legacy,
}

pub async fn run(args: ConsoleArgs) -> Result<()> {
    let read_only = args.read_only && !args.allow_mutations;
    let ns_opt: Option<String> = if args.all_namespaces {
        None
    } else {
        Some(
            args.namespace
                .clone()
                .unwrap_or_else(|| "hanzo".to_string()),
        )
    };

    match args.command {
        None => {
            app::run_tui(app::ConsoleConfig {
                context: args.context,
                namespace: args.namespace,
                all_namespaces: args.all_namespaces,
                machine: args.machine,
                read_only,
                initial_view: app::ViewTab::Machines,
                initial_resource: ResourceKind::Pods,
            })
            .await
        }
        Some(ConsoleSubcommand::Legacy) => crate::commands::up::dashboard(),
        Some(ConsoleSubcommand::Pods) => {
            print_k8s_table(
                args.context.as_deref(),
                ResourceKind::Pods,
                ns_opt.as_deref(),
                args.json,
            )
            .await
        }
        Some(ConsoleSubcommand::Nodes) => {
            print_k8s_table(
                args.context.as_deref(),
                ResourceKind::Nodes,
                None,
                args.json,
            )
            .await
        }
        Some(ConsoleSubcommand::Deployments) => {
            print_k8s_table(
                args.context.as_deref(),
                ResourceKind::Deployments,
                ns_opt.as_deref(),
                args.json,
            )
            .await
        }
        Some(ConsoleSubcommand::Events) => {
            print_k8s_table(
                args.context.as_deref(),
                ResourceKind::Events,
                ns_opt.as_deref(),
                args.json,
            )
            .await
        }
        Some(ConsoleSubcommand::Apis) => {
            let kube = KubeProvider::connect(args.context.as_deref());
            let apis = kube.discover_apis().await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&apis)?);
            } else {
                println!(
                    "{:<36} {:<32} {:<26} NAMESPACED",
                    "GROUP_VERSION", "RESOURCE", "KIND"
                );
                for a in apis {
                    println!(
                        "{:<36} {:<32} {:<26} {}",
                        a.group_version, a.resource, a.kind, a.namespaced
                    );
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Network) => {
            print_k8s_table(
                args.context.as_deref(),
                ResourceKind::Ingresses,
                ns_opt.as_deref(),
                args.json,
            )
            .await
        }
        Some(ConsoleSubcommand::Storage) => {
            print_k8s_table(
                args.context.as_deref(),
                ResourceKind::PersistentVolumeClaims,
                ns_opt.as_deref(),
                args.json,
            )
            .await
        }
        Some(ConsoleSubcommand::Services) | Some(ConsoleSubcommand::Workloads) => {
            let mut kube = KubeProvider::connect(args.context.as_deref());
            let pods = kube.census_pods(ns_opt.as_deref()).await;
            let census = collect_census(&pods);
            if args.json {
                println!("{}", serde_json::to_string_pretty(&census)?);
            } else {
                println!(
                    "Host: {}  Cloud: {} ({})  PG backends: {}  Anomalies: {}",
                    census.hostname,
                    census.cloud_version.as_deref().unwrap_or("unknown"),
                    census.cloud_revision.as_deref().unwrap_or("unknown"),
                    census.postgres_backends,
                    census.anomalies.len()
                );
                println!(
                    "{:<32} {:<11} {:<10} {:<8} {:<16} DETAIL",
                    "NAME", "RUNTIME", "HOST", "PID", "STATUS"
                );
                for w in &census.workloads {
                    println!(
                        "{:<32} {:<11} {:<10} {:<8} {:<16} {}",
                        w.name,
                        w.runtime.label(),
                        w.host,
                        w.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
                        w.status,
                        w.detail
                    );
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Machines) => {
            let mut cfg = Config::load(None).unwrap_or_default();
            let summary = cloud::fetch_machines_summary(&mut cfg)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("{}", summary.fleet_gpu.format_line());
                println!(
                    "{:<20} {:<10} {:<14} {:<12} {:<18} {:<8} ACCOUNT",
                    "NAME", "STATE", "PLATFORM", "KIND", "GPU", "UTIL"
                );
                for m in &summary.linked {
                    let plat = if m.os.is_empty() && m.arch.is_empty() {
                        "—".to_string()
                    } else {
                        format!("{}/{}", m.os, m.arch)
                    };
                    let util = match (m.gpu_util_pct, m.gpu_stale) {
                        (Some(u), true) => format!("~{u:.0}%*"),
                        (Some(u), false) => format!("{u:.0}%"),
                        (None, true) => "stale".to_string(),
                        (None, false) => "—".to_string(),
                    };
                    println!(
                        "{:<20} {:<10} {:<14} {:<12} {:<18} {:<8} {}",
                        m.name,
                        m.state,
                        plat,
                        m.kind,
                        m.gpu_model.as_deref().unwrap_or("—"),
                        util,
                        m.account.as_deref().unwrap_or("—"),
                    );
                }
                if !summary.targets.is_empty() {
                    println!("\nRun targets ({}):", summary.targets.len());
                    for t in &summary.targets {
                        println!(
                            "  {:<20} {:<10} {:<16} {}",
                            if t.label.is_empty() { &t.host } else { &t.label },
                            t.status,
                            t.host,
                            t.account.as_deref().unwrap_or("—"),
                        );
                    }
                }
                if !summary.gpus.is_empty() {
                    println!("\nGPUs ({}):", summary.gpus.len());
                    for g in &summary.gpus {
                        let mem = g
                            .effective_memory_gb()
                            .map(|gb| format!("{gb:.0}G"))
                            .unwrap_or_else(|| "—".to_string());
                        let util = g
                            .utilization_pct
                            .map(|u| format!("{u:.0}%"))
                            .unwrap_or_else(|| "—".to_string());
                        println!(
                            "  {:<18} {:<12} {:<10} {:<7} {:<6} {}",
                            g.id,
                            g.device_name,
                            g.effective_status(),
                            mem,
                            util,
                            g.name,
                        );
                    }
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Agents) => {
            let census = collect_census(&[]);
            let mut cfg = Config::load(None).unwrap_or_default();
            let ((cloud_agents, agents_ok, gpus, gpus_ok, bot_agents), local_gpu) = tokio::join!(
                cloud::fetch_agents_cli(&mut cfg),
                cloud::probe_local_gpu_info(),
            );
            let gpu_info = cloud::build_gpu_info_index(&gpus);
            let local_host = if census.hostname.is_empty() {
                None
            } else {
                Some(census.hostname.as_str())
            };
            let local_sessions = cloud::local_agents_from_census(&census);
            let local_count = local_sessions.len();
            let mut all = local_sessions;
            let mut seen_ids: std::collections::HashSet<String> =
                all.iter().map(|s| s.id.clone()).collect();
            let mut cloud_count = 0usize;
            for s in cloud_agents.into_iter().chain(bot_agents) {
                if seen_ids.insert(s.id.clone()) {
                    all.push(s);
                    cloud_count += 1;
                }
            }
            cloud::enrich_agent_sessions_with_gpus(
                &mut all,
                &gpu_info,
                local_host,
                local_gpu.as_ref(),
                !gpus_ok,
            );
            let all = cloud::order_agent_tree(all);
            let banner = cloud::format_agent_source_banner(
                local_host.unwrap_or("local"),
                local_count,
                if agents_ok || cloud_count > 0 {
                    cloud::CloudAgentReach::Ok(cloud_count)
                } else {
                    cloud::CloudAgentReach::Unavailable
                },
            );
            if args.json {
                println!("{}", serde_json::to_string_pretty(&all)?);
            } else if all.is_empty() {
                println!("No coding agents detected.");
                println!("{banner}");
            } else {
                println!("{banner}");
                println!(
                    "{:<22} {:<10} {:<10} {:<16} {:<36} UPDATED",
                    "AGENT", "MACHINE", "STATUS", "GPU", "ACTIVITY"
                );
                for a in &all {
                    let name = format!("{} {}{}", a.status_glyph(), a.tree_prefix, a.agent);
                    println!(
                        "{:<22} {:<10} {:<10} {:<16} {:<36} {}",
                        name,
                        if a.host.is_empty() { "—" } else { &a.host },
                        if a.status.is_empty() { "unknown" } else { &a.status },
                        if a.gpu.is_empty() { "—" } else { &a.gpu },
                        a.activity_summary(),
                        a.updated_age(),
                    );
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Jobs) => {
            let mut cfg = Config::load(None).unwrap_or_default();
            let snap = cloud::fetch_all_cloud(&mut cfg).await;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&snap.gpu_runs)?);
            } else if snap.gpu_runs.is_empty() {
                println!("No managed GPU jobs reported.");
            } else {
                println!(
                    "{:<14} {:<12} {:<18} {:<18} {:<10} JOB ID",
                    "ACCOUNT", "HOST", "GPU", "KIND", "STATUS"
                );
                for r in &snap.gpu_runs {
                    let kind = match (
                        r.zoo_family.is_empty(),
                        r.study_id.is_empty(),
                        r.run_type.is_empty(),
                    ) {
                        (false, false, _) => format!("{}/{}", r.zoo_family, r.study_id),
                        (false, true, false) => format!("{}/{}", r.zoo_family, r.run_type),
                        (false, true, true) => r.zoo_family.clone(),
                        (true, false, _) => r.study_id.clone(),
                        (true, true, false) => r.run_type.clone(),
                        (true, true, true) => "—".to_string(),
                    };
                    println!(
                        "{:<14} {:<12} {:<18} {:<18} {:<10} {}",
                        if r.account.is_empty() { "—" } else { &r.account },
                        if r.host.is_empty() { "—" } else { &r.host },
                        if r.gpu.is_empty() { "—" } else { &r.gpu },
                        kind,
                        r.status,
                        r.id,
                    );
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Factory) => {
            let mut cfg = Config::load(None).unwrap_or_default();
            let snap = cloud::fetch_all_cloud(&mut cfg).await;
            let f = snap.factory;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&f)?);
            } else {
                if let Some(ref fault) = f.runners_fault {
                    println!("Runners: unreadable ({fault})");
                } else if !f.pools.is_empty() {
                    let online: i64 = f.pools.iter().map(|p| p.online).sum();
                    let reg: i64 = f.pools.iter().map(|p| p.runners).sum();
                    println!(
                        "Runners: {online}/{reg} online · queue: {} waiting",
                        f.queued
                    );
                }
                if let Some(ref err) = f.error {
                    println!("Factory unavailable: {err}");
                } else if f.runs.is_empty() {
                    println!("No CI runs reported.");
                } else {
                    println!(
                        "{:<26} {:<12} {:<8} {:<12} {:<8} {:<16} TITLE",
                        "REPO", "VERDICT", "RUN", "BRANCH", "SHA", "WORKFLOW"
                    );
                    for r in &f.runs {
                        println!(
                            "{:<26} {:<12} #{:<7} {:<12} {:<8} {:<16} {}",
                            r.repo_slug(),
                            r.verdict,
                            r.id,
                            r.branch,
                            r.short_sha(),
                            r.workflow,
                            r.title,
                        );
                    }
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Models) => {
            let census = collect_census(&[]);
            let models: Vec<_> = census
                .workloads
                .into_iter()
                .filter(|w| w.runtime == providers::workloads::WorkloadRuntime::Inference)
                .collect();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&models)?);
            } else if models.is_empty() {
                println!("No local inference workers detected on {}", census.hostname);
            } else {
                for m in models {
                    println!(
                        "{:<18} pid={:<8} cpu={:>5.1}%  {}",
                        m.name,
                        m.pid.unwrap_or(0),
                        m.cpu_pct,
                        m.detail
                    );
                }
            }
            Ok(())
        }
        Some(ConsoleSubcommand::Logs {
            pod,
            container,
            previous,
            tail,
        }) => {
            let kube = KubeProvider::connect(args.context.as_deref());
            let ns = ns_opt.as_deref().unwrap_or("hanzo");
            let text = kube
                .logs(ns, &pod, container.as_deref(), previous, tail)
                .await?;
            print!("{text}");
            Ok(())
        }
        Some(ConsoleSubcommand::Describe { kind, name }) => {
            let kube = KubeProvider::connect(args.context.as_deref());
            let rk = ResourceKind::from_alias(&kind)
                .ok_or_else(|| anyhow::anyhow!("unknown resource kind `{kind}`"))?;
            let ns = if rk.is_cluster_scoped() {
                ""
            } else {
                ns_opt.as_deref().unwrap_or("hanzo")
            };
            let out = kube.describe(rk, ns, &name).await?;
            println!("{out}");
            Ok(())
        }
        Some(ConsoleSubcommand::Diagnose) => {
            let mut kube = KubeProvider::connect(args.context.as_deref());
            let pods = kube.census_pods(None).await;
            let census = collect_census(&pods);
            if args.json {
                println!("{}", serde_json::to_string_pretty(&census)?);
            } else if census.anomalies.is_empty() {
                println!(
                    "No active anomalies detected on {} ({} pods scanned).",
                    census.hostname,
                    pods.len()
                );
            } else {
                for (i, a) in census.anomalies.iter().enumerate() {
                    println!(
                        "{}. [{}] {} ({})\n   Evidence:    {}\n   Remediation: {}\n",
                        i + 1,
                        a.severity,
                        a.title,
                        a.code,
                        a.evidence,
                        a.remediation
                    );
                }
            }
            Ok(())
        }
    }
}

async fn print_k8s_table(
    context: Option<&str>,
    kind: ResourceKind,
    ns: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let mut kube = KubeProvider::connect(context);
    let rows = kube.list(kind, ns).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    println!(
        "{:<16} {:<38} {:<8} {:<16} {:<8} {:<14} {:<6} DETAIL",
        "NAMESPACE", "NAME", "READY", "STATUS", "RESTARTS", "NODE/IP", "AGE"
    );
    for r in rows {
        println!(
            "{:<16} {:<38} {:<8} {:<16} {:<8} {:<14} {:<6} {}",
            r.namespace, r.name, r.ready, r.status, r.restarts, r.node, r.age, r.detail
        );
    }
    Ok(())
}
