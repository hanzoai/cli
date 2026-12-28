//! Universal top-level lifecycle verbs (`ps`, `logs`, `stop`, `resume`,
//! `retry`, `inspect`) over local runtime workloads, Science runs
//! (`/v1/science/runs`) and flow runs (`runtime::flows`), with live events over
//! native binary ZAP v2 (`/v1/ws` + `POST /v1/zap`).

use anyhow::{bail, Result};
use colored::*;
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use crate::commands::lifecycle::{self, resources};
use crate::commands::memory;
use crate::commands::product::Seam;
use crate::commands::{science, science_runs};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::{flows, jobs};

/// `hanzo ps [--all] [--json]`
///
/// Local runtime/platform/app rows and the active (or `--all`) Science runs.
pub async fn ps(cfg: &mut Config, all: bool, as_json: bool) -> Result<()> {
    let mut rows = lifecycle::status::build_local_ps_rows()
        .await
        .unwrap_or_default();

    let mut runs = Vec::new();
    if let Ok(seam) = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await {
        if seam
            .current_token()
            .ok()
            .is_some_and(|t| !t.trim().is_empty())
        {
            // The local rows stand on their own, so a cloud failure is said and passed.
            match science_runs::list(&seam, &[]).await {
                Ok(list) => runs = list,
                Err(err) => eprintln!("runs: {err:#}"),
            }
        }
    }
    runs.retain(|run| all || !science_runs::is_terminal(run));

    for run in &runs {
        let mut detail = Vec::new();
        for part in [
            science_runs::machine_of(run),
            science_runs::asker_of(run),
            science_runs::why_of(run),
        ] {
            if !part.is_empty() {
                detail.push(part);
            }
        }
        rows.push(lifecycle::client::PsRow {
            component: science_runs::id_of(run).to_string(),
            layer: "run".to_string(),
            status: science_runs::state_of(run).to_string(),
            detail: detail.join(" · "),
            namespace: None,
            endpoint: None,
        });
    }

    if as_json {
        let out = json!({
            "rows": rows,
            "runs": runs,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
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
/// For a run, prints the output cloud keeps. `--follow` then streams live events
/// over binary ZAP v2 until the run ends, and `--replay-once` replays them from
/// `--cursor` and exits. These are reads, not a second road to the queue.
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
    let wants_run = last
        || namespace.is_some()
        || cursor.is_some()
        || replay_once
        || as_json
        || target
            .as_deref()
            .is_some_and(|t| is_likely_run_id(t) && !is_registered_local_app(t));

    if !wants_run {
        return resources::app_logs(cfg, target.as_deref(), follow).await;
    }
    let (id, flow) = jobs::resolve_run_target(target.as_deref(), last, namespace.as_deref())?;
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;

    let namespace = flow
        .clone()
        .or(namespace)
        .unwrap_or_else(|| jobs::DEFAULT_FLOW_NAMESPACE.to_string());
    let (tracked, over) = if let Some(ns) = flow {
        let run = match flows::get(&seam, &ns, &id).await {
            Ok(run) => run,
            Err(err) if follow || replay_once => {
                eprintln!("{err:#}");
                serde_json::Value::Null
            }
            Err(err) => return Err(err),
        };
        let lines = flows::lines(&run);
        if as_json || (lines.is_empty() && !follow && !replay_once) {
            println!("{}", serde_json::to_string_pretty(&run)?);
        } else {
            lines.iter().for_each(|line| println!("{line}"));
        }
        (id.clone(), flows::is_over(&run))
    } else {
        let run = science_runs::get(&seam, &id).await?;
        let over = science_runs::is_terminal(&run);
        if as_json {
            println!("{}", serde_json::to_string_pretty(&run)?);
        } else if replay_once || (follow && !over) {
            let tail = science_runs::output_of(&run).trim_end();
            if !tail.is_empty() {
                println!("{tail}");
            }
        } else {
            println!("{}", science_runs::render_run(&run));
        }
        (science_runs::event_id(&run, &id), over)
    };

    if !replay_once && (!follow || over) {
        return Ok(());
    }
    let tracked = HashSet::from([tracked]);
    let timeout = Duration::from_secs(3600);
    let opts = jobs::FlowStreamOptions {
        topic: None,
        cursor,
        replay_once,
        persist_cursor: true,
    };
    jobs::stream_flow_events_zap(&seam, &namespace, &tracked, timeout, opts, |ev| {
        if as_json {
            println!(
                "{}",
                json!({
                    "seq": ev.seq,
                    "topic": ev.topic,
                    "event": ev.event,
                    "id": ev.id,
                    "kind": ev.kind,
                    "run_id": ev.run_id,
                    "namespace": ev.namespace,
                    "message": ev.message,
                    "data": ev.data,
                })
            );
        } else if let Some(ref message) = ev.message {
            println!("{message}");
        } else {
            println!("[{}] {}", ev.kind, ev.run_id);
        }
    })
    .await?;
    Ok(())
}

fn is_likely_run_id(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("run-")
        || t.starts_with("job-")
        || t.starts_with("idem-")
        || t.starts_with("disp-")
        || t.contains("-retry-")
        || t.contains("-resume-")
}

fn is_registered_local_app(name: &str) -> bool {
    lifecycle::project::load_state()
        .ok()
        .is_some_and(|st| st.apps.contains_key(name))
}

/// `hanzo stop [ID] [--last] [--namespace NS] [--json]`
///
/// Without a target (and without `--last`), gracefully drains and stops the local
/// Hanzo runtime. With an ID or `--last`, cancels that run.
pub async fn stop(
    cfg: &mut Config,
    target: Option<String>,
    last: bool,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    if !last
        && target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return lifecycle::runtime_stop(cfg).await;
    }
    let (id, flow) = jobs::resolve_run_target(target.as_deref(), last, namespace.as_deref())?;
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let reason = "stopped via `hanzo stop`";
    let val = match flow {
        Some(ns) => flows::cancel(&seam, &ns, &id, reason).await?,
        None => science_runs::cancel(&seam, &id, Some(reason)).await?,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("Cancel requested for {id}");
    }
    Ok(())
}

/// `hanzo resume [ID] [--last] --namespace NS [--json]`
///
/// Resumes a flow run. A Science run has no resume.
pub async fn resume(
    cfg: &mut Config,
    id: Option<String>,
    last: bool,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let (id, flow) = jobs::resolve_run_target(id.as_deref(), last, namespace.as_deref())?;
    let Some(ns) = flow else {
        bail!(
            "a Science run has no resume; `hanzo retry {id}` sends it again. For a flow run pass its `--namespace`"
        );
    };
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let val = flows::resume(&seam, &ns, &id).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("Resumed {id} in namespace {ns}");
    }
    Ok(())
}

/// `hanzo retry [ID] [--last] [--namespace NS] [--json]`
///
/// Sends a Science run again as a new run; with `--namespace`, retries a flow run.
pub async fn retry(
    cfg: &mut Config,
    id: Option<String>,
    last: bool,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let (id, flow) = jobs::resolve_run_target(id.as_deref(), last, namespace.as_deref())?;
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let val = match flow {
        Some(ns) => flows::retry(&seam, &ns, &id).await?,
        None => {
            let reply = science_runs::again(&seam, &id).await?;
            let _ = jobs::record_last_run(
                science_runs::id_of(&reply),
                Some(science_runs::machine_of(&reply)),
                "retry",
            );
            reply
        }
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        let new = ["run_id", "activityId", "id"]
            .iter()
            .find_map(|k| val.get(k).and_then(|v| v.as_str()))
            .unwrap_or("-");
        println!("Retried {id} as {new}");
    }
    Ok(())
}

/// `hanzo inspect [ID] [--last] [--namespace NS] [--json]`
///
/// Inspects local `.hmem` files directly; otherwise a Science run or study, or
/// with `--namespace` a flow run.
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

    let (id, flow) = jobs::resolve_run_target(id.as_deref(), last, namespace.as_deref())?;
    if id.is_empty() {
        bail!("target ID or path is required for `hanzo inspect`");
    }

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    if let Some(ns) = flow {
        let run = flows::get(&seam, &ns, &id).await?;
        println!("{}", serde_json::to_string_pretty(&run)?);
        return Ok(());
    }
    let found = science::lookup_status(&seam, &id).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&found)?);
    } else {
        println!("{}", science::render_status(&found)?);
    }
    Ok(())
}
