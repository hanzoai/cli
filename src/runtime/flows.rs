//! Flow runs: the workflows in a named namespace of cloud's workflow engine,
//! read, cancelled, resumed and retried by `hanzo <verb> ID --namespace NS`.
//!
//! These are not Science runs. A build, test, benchmark, eval, training or model
//! run is `commands::science_runs`, and the namespaces that once held them are
//! refused here, so this is no second road to a machine.

use anyhow::{bail, Result};
use hanzo_client::Method;
use serde_json::{json, Value};

use crate::commands::product::{enc, Seam};
use crate::runtime::jobs::record_last_flow;
use crate::runtime::target::sanitize_human_name;

/// The namespace a flow verb was given, or `None` when it names a Science run.
pub fn named(namespace: Option<&str>) -> Option<&str> {
    namespace
        .map(str::trim)
        .filter(|ns| !matches!(*ns, "" | "runs" | "gpu-jobs"))
}

fn activities_path(namespace: &str) -> Result<String> {
    let Some(namespace) = named(Some(namespace)) else {
        bail!("{namespace:?} is not a flow namespace; a run is read and cancelled by its ID alone");
    };
    Ok(format!(
        "/v1/workflow/namespaces/{}/activities",
        enc(namespace)
    ))
}

fn text<'a>(value: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| value.pointer(k).and_then(Value::as_str))
        .unwrap_or("")
}

/// The execution behind activity `id`: the newest listed one, else `id` itself.
async fn execution_of(seam: &Seam, path: &str, id: &str) -> String {
    let query = ["pageSize=100".to_string()];
    let listed = seam
        .send_json(Method::GET, path, &query, None, "list flow runs")
        .await
        .unwrap_or(Value::Null);
    ["activities", "runs", "data", "jobs"]
        .iter()
        .find_map(|k| listed.get(*k).and_then(Value::as_array))
        .into_iter()
        .flatten()
        .filter(|a| {
            let keys = [
                "/execution/workflowId",
                "/activityId",
                "/id",
                "/workflow_id",
            ];
            text(a, &keys) == id
        })
        .max_by_key(|a| text(a, &["/startTime", "/start_time", "/createdAt"]).to_string())
        .map(|a| text(a, &["/execution/runId", "/runId", "/run_id"]))
        .filter(|run| !run.is_empty())
        .unwrap_or(id)
        .to_string()
}

async fn activity_path(seam: &Seam, namespace: &str, id: &str) -> Result<String> {
    let path = activities_path(namespace)?;
    let run = execution_of(seam, &path, id).await;
    Ok(format!("{path}/{}/{}", enc(id), enc(&run)))
}

pub async fn get(seam: &Seam, namespace: &str, id: &str) -> Result<Value> {
    let path = activity_path(seam, namespace, id).await?;
    let run = seam
        .send_json(Method::GET, &path, &[], None, "read flow run")
        .await?;
    Ok(clean(&run))
}

pub async fn cancel(seam: &Seam, namespace: &str, id: &str, reason: &str) -> Result<Value> {
    let path = format!("{}/cancel", activity_path(seam, namespace, id).await?);
    let body = json!({ "reason": reason });
    let reply = seam
        .send_json(Method::POST, &path, &[], Some(body), "cancel flow run")
        .await?;
    Ok(clean(&reply))
}

pub async fn resume(seam: &Seam, namespace: &str, id: &str) -> Result<Value> {
    let path = activities_path(namespace)?;
    let next = format!("{id}-resume-{:08x}", rand::random::<u32>());
    let body = json!({
        "id": next,
        "activityId": next,
        "runId": next,
        "type": "flow.resume",
        "activityType": { "name": "flow.resume" },
        "taskQueue": namespace,
        "input": { "resume_id": id, "namespace": namespace },
    });
    let reply = seam
        .send_json(Method::POST, &path, &[], Some(body), "resume flow run")
        .await?;
    let _ = record_last_flow(&next, namespace, "flow.resume");
    Ok(clean(&reply))
}

pub async fn retry(seam: &Seam, namespace: &str, id: &str) -> Result<Value> {
    let path = activities_path(namespace)?;
    let was = get(seam, namespace, id).await?;
    let nonce = rand::random::<u64>();
    let next = format!("{id}-retry-{:08x}", (nonce & 0xffff_ffff) as u32);
    let key = format!("retry-{id}-{nonce:016x}");
    let kind = text(&was, &["/type", "/activityType/name", "/type/name"]);
    if kind.is_empty() {
        bail!("flow run {id:?} in namespace {namespace:?} names no type to retry");
    }
    let body = json!({
        "id": next,
        "activityId": next,
        "runId": next,
        "idempotencyKey": key,
        "type": kind,
        "activityType": { "name": kind },
        "taskQueue": namespace,
        "input": {
            "retry_of": id,
            "idempotency_key": key,
            "previous_input": was.get("input").cloned().unwrap_or(Value::Null),
        },
    });
    let mut reply = clean(
        &seam
            .send_json(Method::POST, &path, &[], Some(body), "retry flow run")
            .await?,
    );
    if let Some(obj) = reply.as_object_mut() {
        obj.entry("activityId").or_insert_with(|| json!(next));
        obj.entry("retry_of").or_insert_with(|| json!(id));
    }
    let _ = record_last_flow(&next, namespace, kind);
    Ok(reply)
}

/// Output lines a flow run already holds.
pub fn lines(run: &Value) -> Vec<&str> {
    if let Some(logs) = run.get("logs").and_then(Value::as_str) {
        return logs.lines().collect();
    }
    run.get("lines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

pub fn is_over(run: &Value) -> bool {
    let status = text(run, &["/status", "/state"]);
    let status = status
        .strip_prefix("ACTIVITY_TASK_STATE_")
        .unwrap_or(status)
        .to_ascii_lowercase();
    matches!(
        status.as_str(),
        "completed" | "failed" | "canceled" | "cancelled" | "timed_out" | "timedout" | "stopped"
    )
}

/// Internal device and queue names are shown as the computer's name.
fn clean(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "taskQueue" | "device_id" | "deviceId") {
                    let queue = v.as_str().unwrap_or("").trim();
                    let queue = queue
                        .strip_prefix("gpu:")
                        .or_else(|| queue.strip_prefix("queue:"))
                        .unwrap_or(queue);
                    let host = queue.split('.').next().unwrap_or(queue);
                    if let Some(name) = sanitize_human_name(host) {
                        out.insert("target".to_string(), json!(name));
                    }
                    continue;
                }
                out.insert(k.clone(), clean(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(clean).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_science_namespace_is_not_a_flow() {
        for ns in ["", " ", "runs", "gpu-jobs"] {
            assert_eq!(named(Some(ns)), None, "{ns:?}");
            assert!(activities_path(ns).is_err(), "{ns:?}");
        }
        assert_eq!(named(None), None);
        assert_eq!(
            activities_path("fleet").unwrap(),
            "/v1/workflow/namespaces/fleet/activities"
        );
    }
}
