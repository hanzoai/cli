//! Universal top-level lifecycle verbs (`ps`, `logs`, `stop`, `inspect`) over local
//! runtime workloads and Science runs (`/v1/science/runs`).

use anyhow::{bail, Result};
use colored::*;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

use crate::commands::lifecycle::{self, resources};
use crate::commands::memory;
use crate::commands::product::Seam;
use crate::commands::science_runs;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::runtime::jobs;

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

/// `hanzo logs [ID] [--last] [-f|--follow] [--json]`
///
/// For a run, prints the output cloud keeps; `--follow` holds until the run ends.
pub async fn logs(
    cfg: &mut Config,
    target: Option<String>,
    last: bool,
    follow: bool,
    as_json: bool,
) -> Result<()> {
    let wants_run = last
        || as_json
        || target
            .as_deref()
            .is_some_and(|t| is_likely_run_id(t) && !is_registered_local_app(t));

    if wants_run {
        let id = jobs::resolve_run_target(target.as_deref(), last)?;
        let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
        let run = if follow {
            science_runs::wait(&seam, &id, Duration::from_secs(3600)).await?
        } else {
            science_runs::get(&seam, &id).await?
        };
        if as_json {
            println!("{}", serde_json::to_string_pretty(&run)?);
        } else {
            println!("{}", science_runs::render_run(&run));
        }
        return Ok(());
    }

    resources::app_logs(cfg, target.as_deref(), follow).await
}

fn is_likely_run_id(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("run-")
        || t.starts_with("job-")
        || t.starts_with("idem-")
        || t.starts_with("disp-")
}

fn is_registered_local_app(name: &str) -> bool {
    lifecycle::project::load_state()
        .ok()
        .is_some_and(|st| st.apps.contains_key(name))
}

/// `hanzo stop [ID] [--last] [--json]`
///
/// Without a target (and without `--last`), gracefully drains and stops the local
/// Hanzo runtime. With an ID or `--last`, cancels that Science run.
pub async fn stop(
    cfg: &mut Config,
    target: Option<String>,
    last: bool,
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
    let id = jobs::resolve_run_target(target.as_deref(), last)?;
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let val = science_runs::cancel(&seam, &id).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("Cancel requested for {id}");
    }
    Ok(())
}

/// `hanzo inspect [ID] [--last] [--json]`
///
/// Inspects local `.hmem` files directly; otherwise reads the Science run.
pub async fn inspect(
    cfg: &mut Config,
    id: Option<String>,
    last: bool,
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

    let id = jobs::resolve_run_target(id.as_deref(), last)?;
    if id.is_empty() {
        bail!("target ID or path is required for `hanzo inspect`");
    }

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let run = science_runs::get(&seam, &id).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&run)?);
    } else {
        println!("{}", science_runs::render_run(&run));
    }
    Ok(())
}
