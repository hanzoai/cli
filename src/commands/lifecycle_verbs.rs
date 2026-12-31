//! Universal top-level lifecycle verbs (`ps`, `logs`, `stop`, `resume`, `retry`, `inspect`)
//! unifying local runtime workloads, `/v1/workflow` runs over native binary ZAP v2
//! (`/v1/ws` + `POST /v1/zap`), and `/v1/science` runs.

use anyhow::{bail, Context, Result};
use colored::*;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

use crate::commands::lifecycle::{self, resources};
use crate::commands::memory;
use crate::commands::product::Seam;
use crate::commands::science;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::jobs;

/// `hanzo ps [--all] [--json]`
///
/// Local processes and the same authenticated Cloud snapshot used by GPU and Science.
pub async fn ps(cfg: &mut Config, all: bool, as_json: bool) -> Result<()> {
    let mut rows = lifecycle::status::build_local_ps_rows()
        .await
        .unwrap_or_default();

    let mut flow_runs = Vec::new();
    let mut remote = "unavailable";
    if let Ok(seam) = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await {
        if seam
            .current_token()
            .ok()
            .is_some_and(|t| !t.trim().is_empty())
        {
            if let Ok(runs) = jobs::list_flow_runs(&seam, all).await {
                flow_runs = runs;
                remote = "complete";
            }
        }
    }

    for run in &flow_runs {
        let mut detail = format!("ns/{}", run.namespace);
        if !run.kind.is_empty() {
            detail.push_str(&format!(" · {}", run.kind));
        }
        if let Some(ref tgt) = run.target {
            detail.push_str(&format!(" · on {tgt}"));
        }
        rows.push(lifecycle::client::PsRow {
            component: run.id.clone(),
            layer: "run".to_string(),
            status: run.status.clone(),
            detail,
            namespace: Some(run.namespace.clone()),
            endpoint: None,
        });
    }

    if as_json {
        let out = json!({
            "rows": rows,
            "runs": flow_runs,
            "remote": remote,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if remote != "complete" {
        eprintln!("GPU queue unavailable. Showing local rows only.");
    }
    println!(
        "{:<24} {:<16} {:<12} DETAIL",
        "COMPONENT", "LAYER", "STATUS"
    );
    for row in rows {
        let det = row.display_detail();
        println!(
            "{:<24} {:<16} {:<12} {}",
            row.component,
            row.layer.dimmed(),
            resources::color_state(&row.status),
            if det.is_empty() { "-" } else { &det }
        );
    }
    Ok(())
}

/// `hanzo logs [ID] [--last] [-f|--follow] [--cursor SEQ] [--replay-once] [--namespace NS] [--json]`
///
/// Follow the selected execution on the workflow event stream or request
/// a single history replay through ZAP. A replay never starts a new live tail.
#[allow(clippy::too_many_arguments)]
pub async fn logs(
    cfg: &mut Config,
    target: Option<String>,
    last: bool,
    follow: bool,
    cursor: Option<u64>,
    replay_once: bool,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let wants_flow = last
        || namespace.is_some()
        || cursor.is_some()
        || replay_once
        || as_json
        || target
            .as_deref()
            .is_some_and(|t| is_likely_run_id(t) && !is_registered_local_app(t));

    if wants_flow {
        let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
        let (id, ns, run_id) = jobs::resolve_run_target(
            target.as_deref(),
            last,
            namespace.as_deref(),
            None,
            seam.org.as_deref(),
            jobs::TargetUse::Read,
        )?;
        return jobs::stream_run_logs(
            &seam,
            &ns,
            &id,
            run_id.as_deref(),
            follow,
            cursor,
            replay_once,
            Duration::from_secs(3600),
            as_json,
        )
        .await;
    }

    resources::app_logs(cfg, target.as_deref(), follow).await
}

fn is_likely_run_id(s: &str) -> bool {
    let t = s.trim();
    science::science_id(t)
        || t.starts_with("run-")
        || t.starts_with("job-")
        || t.starts_with("idem-")
        || t.starts_with("disp-")
        || t.contains("-retry-")
        || t.contains("-resume-")
}

#[test]
fn science_execution_logs_accept_only_physical_ids() {
    let digest = "0".repeat(64);
    assert!(is_likely_run_id(&format!("science-{digest}")));
    assert!(!is_likely_run_id("science-api"));
    assert!(!is_likely_run_id(&format!("science-{digest}0")));
}

fn is_registered_local_app(name: &str) -> bool {
    lifecycle::project::load_state()
        .ok()
        .is_some_and(|st| st.apps.contains_key(name))
}

/// `hanzo stop [ID] [--last] [--namespace NS] [--run-id RUN] [--json]`
///
/// With no selector flags or target, gracefully drain and stop the local
/// Hanzo runtime. With an ID or `--last`, cancel one verified workflow activity.
pub async fn stop(
    cfg: &mut Config,
    target: Option<String>,
    last: bool,
    namespace: Option<String>,
    run_id: Option<String>,
    as_json: bool,
) -> Result<()> {
    if !last && target.is_none() && run_id.is_none() && namespace.is_none() {
        return lifecycle::runtime_stop(cfg).await;
    }
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let (id, ns, run_id) = jobs::resolve_run_target(
        target.as_deref(),
        last,
        namespace.as_deref(),
        run_id.as_deref(),
        seam.org.as_deref(),
        jobs::TargetUse::Control,
    )?;
    let val = jobs::control_activity(
        &seam,
        &ns,
        &id,
        run_id.as_deref(),
        jobs::Control::Cancel,
        "hanzo stop",
    )
    .await?;
    let val = jobs::sanitize_flow_value(&val);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!(
            "Canceled {id} (namespace={ns}, run={}, attempt={})",
            val["runId"].as_str().context("missing confirmed run")?,
            val["attempt"]
        );
    }
    Ok(())
}

/// `hanzo resume [ID] [--last] [--namespace NS] [--run-id RUN] [--json]`
pub async fn resume(
    cfg: &mut Config,
    id: Option<String>,
    last: bool,
    namespace: Option<String>,
    run_id: Option<String>,
    as_json: bool,
) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let (resolved_id, ns, run_id) = jobs::resolve_run_target(
        id.as_deref(),
        last,
        namespace.as_deref(),
        run_id.as_deref(),
        seam.org.as_deref(),
        jobs::TargetUse::Control,
    )?;
    let val = jobs::control_activity(
        &seam,
        &ns,
        &resolved_id,
        run_id.as_deref(),
        jobs::Control::Resume,
        "hanzo resume",
    )
    .await?;
    let val = jobs::sanitize_flow_value(&val);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!(
            "Resumed {resolved_id} (namespace={ns}, run={}, attempt={})",
            val["runId"].as_str().context("missing confirmed run")?,
            val["attempt"]
        );
    }
    Ok(())
}

/// `hanzo retry [ID] [--last] [--namespace NS] [--run-id RUN] [--json]`
pub async fn retry(
    cfg: &mut Config,
    id: Option<String>,
    last: bool,
    namespace: Option<String>,
    run_id: Option<String>,
    as_json: bool,
) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let (resolved_id, ns, run_id) = jobs::resolve_run_target(
        id.as_deref(),
        last,
        namespace.as_deref(),
        run_id.as_deref(),
        seam.org.as_deref(),
        jobs::TargetUse::Control,
    )?;
    let val = jobs::control_activity(
        &seam,
        &ns,
        &resolved_id,
        run_id.as_deref(),
        jobs::Control::Retry,
        "hanzo retry",
    )
    .await?;
    let val = jobs::sanitize_flow_value(&val);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!(
            "Retried {resolved_id} (namespace={ns}, run={}, attempt={})",
            val["runId"].as_str().context("missing confirmed run")?,
            val["attempt"]
        );
    }
    Ok(())
}

/// `hanzo inspect [ID] [--last] [--namespace NS] [--json]`
///
/// Inspects local `.hmem` files directly; otherwise resolves a Science run,
/// study, or `/v1/flow` run ID (supporting `--last`).
pub async fn inspect(
    cfg: &mut Config,
    id: Option<String>,
    last: bool,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    if !last {
        if let Some(trimmed) = id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let path = Path::new(trimmed);
            if path.is_file() && trimmed.ends_with(".hmem") {
                let valid = memory::validate_hmem_file(path)?;
                let out = json!({
                    "kind": "hmem",
                    "path": trimmed,
                    "version": valid.version,
                    "sha256": valid.sha256,
                    "size_bytes": valid.bytes.len(),
                    "payload_len": valid.payload_len,
                    "metadata": valid.metadata,
                });
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!(
                        "HMEM v{} {} — {} bytes, sha256={}",
                        valid.version,
                        trimmed,
                        valid.bytes.len(),
                        valid.sha256
                    );
                }
                return Ok(());
            }
        }
    }

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let (resolved_id, ns, run_id) = jobs::resolve_run_target(
        id.as_deref(),
        last,
        namespace.as_deref(),
        None,
        seam.org.as_deref(),
        jobs::TargetUse::Read,
    )?;
    if resolved_id.is_empty() {
        bail!("target ID or path is required for `hanzo inspect`");
    }
    // lookup_status already checks Tasks. A second lookup can hide a scope failure.
    let state = science::lookup_status(&seam, &resolved_id, run_id.as_deref(), &ns).await?;
    let val = jobs::sanitize_flow_value(&state);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("run");
        let status = val
            .pointer("/data/status")
            .or_else(|| val.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        println!("Inspect {kind} {resolved_id} (status={status}, namespace={ns})");
    }
    Ok(())
}
