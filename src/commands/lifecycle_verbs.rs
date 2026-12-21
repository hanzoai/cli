//! Universal top-level lifecycle verbs (`logs`, `stop`, `resume`, `retry`, `inspect`)
//! unifying local runtime workloads, `/v1/flow` activities, and `/v1/science` runs.

use anyhow::{bail, Result};
use hanzo_client::Method;
use serde_json::{json, Value};
use std::path::Path;

use crate::commands::lifecycle::{self, resources};
use crate::commands::memory;
use crate::commands::product::{enc, Seam};
use crate::commands::science::{self, StatusArgs};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

/// `hanzo logs [TARGET] [-f] [--namespace NS] [--json]`
pub async fn logs(
    cfg: &mut Config,
    target: Option<String>,
    follow: bool,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    if let Some(ns) = namespace.as_deref() {
        let Some(id) = target.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            bail!("target job/activity ID is required when --namespace is specified");
        };
        let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
        let path = format!("/v1/flow/namespaces/{}/activities/{}/{}", enc(ns), enc(id), enc(id));
        let val = seam
            .send_json(Method::GET, &path, &[], None, "fetch flow activity logs")
            .await?;
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    if as_json {
        let Some(id) = target.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            bail!("target app or job ID is required with --json");
        };
        let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
        let path = format!(
            "/v1/flow/namespaces/{}/activities/{}/{}",
            enc(DEFAULT_FLOW_NAMESPACE),
            enc(id),
            enc(id)
        );
        let val = seam
            .send_json(Method::GET, &path, &[], None, "fetch flow activity logs")
            .await?;
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    resources::app_logs(cfg, target.as_deref(), follow).await
}

/// `hanzo stop [TARGET] [--namespace NS] [--json]`
///
/// Without a target, gracefully drains and stops the local Hanzo runtime.
/// With a target ID, cancels the matching flow job / science dispatch.
pub async fn stop(
    cfg: &mut Config,
    target: Option<String>,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let Some(id) = target.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return lifecycle::runtime_stop(cfg).await;
    };
    let ns = namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FLOW_NAMESPACE);
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let flow_path = format!(
        "/v1/flow/namespaces/{}/activities/{}/{}/cancel",
        enc(ns),
        enc(id),
        enc(id)
    );
    let val = match seam
        .send_json(
            Method::POST,
            &flow_path,
            &[],
            Some(json!({ "reason": "stopped via `hanzo stop`" })),
            "cancel flow job",
        )
        .await
    {
        Ok(v) => v,
        Err(_) => science::cancel_research_dispatch(&seam, id).await?,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("Stopped {id} (namespace={ns})");
    }
    Ok(())
}

/// `hanzo resume <ID> [--namespace NS] [--json]`
pub async fn resume(
    cfg: &mut Config,
    id: String,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let id = id.trim();
    if id.is_empty() {
        bail!("id is required for `hanzo resume`");
    }
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let ns = namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FLOW_NAMESPACE);
    let flow_path = format!("/v1/flow/namespaces/{}/activities", enc(ns));
    let body = json!({
        "id": format!("{id}-resume"),
        "activityId": id,
        "type": "flow.resume",
        "activityType": { "name": "flow.resume" },
        "taskQueue": ns,
        "input": { "resume_id": id, "namespace": ns },
    });
    let val = seam
        .send_json(Method::POST, &flow_path, &[], Some(body), "resume flow workload")
        .await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("Resumed {id} on namespace {ns}");
    }
    Ok(())
}

/// `hanzo retry <ID> [--namespace NS] [--json]`
pub async fn retry(
    cfg: &mut Config,
    id: String,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let id = id.trim();
    if id.is_empty() {
        bail!("id is required for `hanzo retry`");
    }
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let ns = namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FLOW_NAMESPACE);
    let get_path = format!(
        "/v1/flow/namespaces/{}/activities/{}/{}",
        enc(ns),
        enc(id),
        enc(id)
    );
    let existing = seam
        .send_json(Method::GET, &get_path, &[], None, "fetch job to retry")
        .await
        .unwrap_or(Value::Null);
    let retry_id = format!("{id}-retry-{:08x}", rand::random::<u32>());
    let post_path = format!("/v1/flow/namespaces/{}/activities", enc(ns));
    let body = json!({
        "id": retry_id,
        "activityId": retry_id,
        "runId": retry_id,
        "type": existing.get("type").and_then(Value::as_str).unwrap_or("research.bench"),
        "activityType": { "name": existing.get("type").and_then(Value::as_str).unwrap_or("research.bench") },
        "taskQueue": existing.get("taskQueue").and_then(Value::as_str).unwrap_or(ns),
        "input": {
            "retry_of": id,
            "previous_input": existing.get("input").cloned().unwrap_or(Value::Null),
        },
    });
    let val = seam
        .send_json(Method::POST, &post_path, &[], Some(body), "retry flow workload")
        .await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!("Retried {id} as {retry_id} (namespace={ns})");
    }
    Ok(())
}

/// `hanzo inspect <ID> [--namespace NS] [--json]`
///
/// Inspects local `.hmem` files directly; otherwise resolves a Science run,
/// study, or `/v1/flow` job ID.
pub async fn inspect(
    cfg: &mut Config,
    id: String,
    namespace: Option<String>,
    as_json: bool,
) -> Result<()> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("target ID or path is required for `hanzo inspect`");
    }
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
    let ns = namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FLOW_NAMESPACE)
        .to_string();
    science::run(
        cfg,
        science::ScienceArgs {
            command: Some(science::ScienceCommand::Status(StatusArgs {
                id: trimmed.to_string(),
                run_id: None,
                namespace: ns,
                json: as_json,
            })),
            json: as_json,
        },
    )
    .await
}
