//! `hanzo console` — Unified Infrastructure Operations CLI & 9-view Ratatui TUI.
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

use anyhow::Result;
use clap::{Args, Subcommand};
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
            let pods = kube
                .list(ResourceKind::Pods, ns_opt.as_deref())
                .await
                .unwrap_or_default();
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
            let pods = kube
                .list(ResourceKind::Pods, None)
                .await
                .unwrap_or_default();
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
