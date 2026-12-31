//! `hanzo cd up|down|status` — pure-Rust environment lifecycle controller
//! over remote environments; this machine is `hanzo up` / `hanzo down`.

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::Serialize;
use std::process::Command;

const SAVED_REPLICAS_ANNOTATION: &str = "universe.hanzo.ai/saved-replicas";

#[derive(Args, Debug, Clone)]
pub struct CtlArgs {
    /// Target environment (`devnet`, `testnet`, `mainnet`, `prod`, or `all`)
    pub env: String,
    /// Kubernetes context override (defaults to current context)
    #[arg(long, env = "KCTX")]
    pub context: Option<String>,
    /// Print planned mutations without modifying the cluster
    #[arg(long, env = "DRY_RUN")]
    pub dry_run: bool,
    /// Required to stop `mainnet`, `prod`, or `all`
    #[arg(long, env = "CONFIRM_PROD")]
    pub confirm_prod: bool,
    /// Emit structured JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadRow {
    pub namespace: String,
    pub kind: String,
    pub name: String,
    pub spec_replicas: i64,
    pub ready_replicas: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_replicas: Option<i64>,
}

pub fn namespaces_for_env(env: &str) -> Result<Vec<&'static str>> {
    match env {
        "devnet" | "dev" => Ok(vec!["hanzo-devnet"]),
        "testnet" | "test" => Ok(vec!["hanzo-testnet"]),
        "mainnet" | "main" => Ok(vec!["hanzo-mainnet"]),
        "prod" => Ok(vec!["hanzo"]),
        "all" => Ok(vec!["hanzo-devnet", "hanzo-testnet", "hanzo-mainnet", "hanzo"]),
        other => bail!(
            "unknown environment `{other}` — expected one of: devnet, testnet, mainnet, prod, all"
        ),
    }
}

pub fn is_prod_env(env: &str) -> bool {
    matches!(env, "mainnet" | "main" | "prod" | "all")
}

/// `hanzo cd status <env>`
pub fn status(env_name: &str, context: Option<&str>, json: bool) -> Result<()> {
    let namespaces = namespaces_for_env(env_name)?;
    let mut rows = Vec::new();
    for ns in &namespaces {
        let ns_rows = list_workloads(context, ns)?;
        rows.extend(ns_rows);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for ns in &namespaces {
        println!("=== hanzo: {ns} ===");
        let matching: Vec<&WorkloadRow> = rows.iter().filter(|r| r.namespace == *ns).collect();
        if matching.is_empty() {
            println!("  (no deployments or statefulsets)");
            continue;
        }
        for w in matching {
            let id = format!("{}/{}", w.kind, w.name);
            match w.saved_replicas {
                Some(s) => println!(
                    "  {id:<38} ready={}/{} (saved={s})",
                    w.ready_replicas, w.spec_replicas
                ),
                None => println!("  {id:<38} ready={}/{}", w.ready_replicas, w.spec_replicas),
            }
        }
    }
    Ok(())
}

/// `hanzo cd up <env>`
pub fn up_env(args: CtlArgs) -> Result<()> {
    let env_name = args.env.as_str();
    let namespaces = namespaces_for_env(env_name)?;
    let mut actions = Vec::new();
    for ns in &namespaces {
        if !args.json {
            println!("=== Starting hanzo ({ns}) ===");
        }
        for w in list_workloads(args.context.as_deref(), ns)? {
            let target = format!("{}/{}", w.kind, w.name);
            if w.spec_replicas == 0 {
                if let Some(saved) = w.saved_replicas.filter(|&s| s > 0) {
                    let msg = format!("start {ns} {target} (restoring replicas={saved})");
                    if !args.json {
                        println!("  {msg}");
                    }
                    run_kubectl_mut(
                        args.context.as_deref(),
                        args.dry_run,
                        &["-n", ns, "scale", &target, &format!("--replicas={saved}")],
                    )?;
                    run_kubectl_mut(
                        args.context.as_deref(),
                        args.dry_run,
                        &[
                            "-n",
                            ns,
                            "annotate",
                            &target,
                            &format!("{SAVED_REPLICAS_ANNOTATION}-"),
                        ],
                    )?;
                    actions.push(serde_json::json!({
                        "action": "start",
                        "namespace": ns,
                        "target": target,
                        "replicas": saved,
                        "dry_run": args.dry_run,
                    }));
                } else if !args.json {
                    println!("  skip {ns} {target} (replicas=0 with no saved replica count)");
                }
            } else if !args.json {
                println!(
                    "  keep {ns} {target} (already running replicas={})",
                    w.spec_replicas
                );
            }
        }
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&actions)?);
    }
    Ok(())
}

/// `hanzo cd down <env>`
pub fn down_env(args: CtlArgs) -> Result<()> {
    let env_name = args.env.as_str();
    if is_prod_env(env_name) && !args.confirm_prod {
        bail!(
            "REFUSED: stopping hanzo/{env_name} touches production/mainnet workloads. Re-run with `--confirm-prod` (or `CONFIRM_PROD=1`) to confirm."
        );
    }

    let namespaces = namespaces_for_env(env_name)?;
    let mut actions = Vec::new();
    for ns in &namespaces {
        if !args.json {
            println!("=== Stopping hanzo ({ns}) ===");
        }
        for w in list_workloads(args.context.as_deref(), ns)? {
            let target = format!("{}/{}", w.kind, w.name);
            if w.spec_replicas > 0 {
                if !args.json {
                    println!(
                        "  stop {ns} {target} (saving replicas={})",
                        w.spec_replicas
                    );
                }
                run_kubectl_mut(
                    args.context.as_deref(),
                    args.dry_run,
                    &[
                        "-n",
                        ns,
                        "annotate",
                        &target,
                        &format!("{SAVED_REPLICAS_ANNOTATION}={}", w.spec_replicas),
                        "--overwrite",
                    ],
                )?;
                run_kubectl_mut(
                    args.context.as_deref(),
                    args.dry_run,
                    &["-n", ns, "scale", &target, "--replicas=0"],
                )?;
                actions.push(serde_json::json!({
                    "action": "stop",
                    "namespace": ns,
                    "target": target,
                    "saved_replicas": w.spec_replicas,
                    "dry_run": args.dry_run,
                }));
            } else if !args.json {
                println!("  skip {ns} {target} (already 0)");
            }
        }
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&actions)?);
    }
    Ok(())
}

fn list_workloads(ctx: Option<&str>, ns: &str) -> Result<Vec<WorkloadRow>> {
    let mut cmd = Command::new("kubectl");
    if let Some(c) = ctx {
        cmd.args(["--context", c]);
    }
    let out = cmd
        .args(["-n", ns, "get", "deployment,statefulset", "-o", "json"])
        .output()
        .context("invoking kubectl get deployment,statefulset")?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    Ok(parse_workloads_json(ns, &raw))
}

/// Pure-Rust replacement for `universe-ctl.sh`'s embedded Python JSON parser.
pub(crate) fn parse_workloads_json(ns: &str, raw: &str) -> Vec<WorkloadRow> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(items) = val.get("items").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for item in items {
        let kind = item
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if kind != "deployment" && kind != "statefulset" {
            continue;
        }
        let name = item
            .pointer("/metadata/name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let spec_replicas = item
            .pointer("/spec/replicas")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let ready_replicas = item
            .pointer("/status/readyReplicas")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let saved_replicas = item
            .pointer("/metadata/annotations")
            .and_then(|a| a.get(SAVED_REPLICAS_ANNOTATION))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<i64>().ok());
        rows.push(WorkloadRow {
            namespace: ns.to_string(),
            kind,
            name,
            spec_replicas,
            ready_replicas,
            saved_replicas,
        });
    }
    rows
}

fn run_kubectl_mut(ctx: Option<&str>, dry_run: bool, args: &[&str]) -> Result<()> {
    if dry_run {
        println!(
            "[dry-run] kubectl {}{}",
            ctx.map(|c| format!("--context {c} ")).unwrap_or_default(),
            args.join(" ")
        );
        return Ok(());
    }
    let mut cmd = Command::new("kubectl");
    if let Some(c) = ctx {
        cmd.args(["--context", c]);
    }
    let status = cmd.args(args).status().context("running kubectl")?;
    if !status.success() {
        bail!("kubectl {:?} exited with {status}", args);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kubectl_workloads_without_python() {
        let raw = r#"{
            "items": [
                {
                    "kind": "Deployment",
                    "metadata": {"name": "cloud", "annotations": {"universe.hanzo.ai/saved-replicas": "3"}},
                    "spec": {"replicas": 0},
                    "status": {"readyReplicas": 0}
                },
                {
                    "kind": "StatefulSet",
                    "metadata": {"name": "sql"},
                    "spec": {"replicas": 2},
                    "status": {"readyReplicas": 2}
                }
            ]
        }"#;
        let rows = parse_workloads_json("hanzo", raw);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "deployment");
        assert_eq!(rows[0].saved_replicas, Some(3));
        assert_eq!(rows[1].kind, "statefulset");
        assert_eq!(rows[1].ready_replicas, 2);
    }

    #[test]
    fn env_mapping_and_prod_guard() {
        assert_eq!(namespaces_for_env("devnet").unwrap(), vec!["hanzo-devnet"]);
        assert_eq!(namespaces_for_env("prod").unwrap(), vec!["hanzo"]);
        assert!(is_prod_env("prod"));
        assert!(is_prod_env("mainnet"));
        assert!(is_prod_env("all"));
        assert!(!is_prod_env("devnet"));
        assert!(!is_prod_env("testnet"));
        assert!(namespaces_for_env("bogus").is_err());
    }
}
