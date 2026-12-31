//! Unified pure-Rust run lifecycle over `/v1/workflow` + native binary ZAP v2
//! streaming (`/v1/ws` + `POST /v1/zap`).
//!
//! Zero polling loops, zero sleep loops, zero leaked internal device/queue identifiers.
//! Persists the most recent run in `~/.hanzo/state/last-run.json` and the durable ZAP
//! sequence cursor in `~/.hanzo/state/zap-cursor`.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(test)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::commands::product::{enc, Seam};
pub(crate) mod activity;
#[cfg(test)]
pub use crate::runtime::flow_stream::{load_sse_cursor, save_sse_cursor, SseEventParser};
pub use crate::runtime::flow_stream::{
    stream_flow_events_resumable, stream_flow_events_zap, FlowEvent, FlowStreamOptions,
};
use crate::runtime::target::sanitize_human_name;
pub(crate) use activity::Control;

pub const DEFAULT_FLOW_NAMESPACE: &str = "runs";
pub const DEFAULT_WORKFLOW_NAMESPACE: &str = "gpu";
pub const LEGACY_GPU_NAMESPACE: &str = "gpu-jobs";

/// Map the user-facing/default namespace (`""` or `"runs"`) to the live
/// `hanzod` / cloud workflow namespace (`"gpu"`), preserving explicit
/// custom namespaces verbatim.
pub fn workflow_namespace(namespace: &str) -> &str {
    let trimmed = namespace.trim();
    if trimmed.is_empty() || trimmed == DEFAULT_FLOW_NAMESPACE {
        DEFAULT_WORKFLOW_NAMESPACE
    } else {
        trimmed
    }
}

/// Old executions are read in their original namespace, never resubmitted.
pub(crate) fn workflow_read_namespaces(namespace: &str) -> impl Iterator<Item = &str> {
    let ns = workflow_namespace(namespace);
    let shared = matches!(namespace.trim(), "" | DEFAULT_FLOW_NAMESPACE);
    std::iter::once(ns).chain(shared.then_some(LEGACY_GPU_NAMESPACE))
}

/// Build the exact namespace path. Only the canonical namespace accepts new GPU work.
pub fn workflow_activities_path(namespace: &str) -> String {
    format!(
        "/v1/workflow/namespaces/{}/activities",
        enc(workflow_namespace(namespace))
    )
}

/// Build `/v1/workflow/namespaces/{ns}/activities/{id}/{run_id}`.
pub fn workflow_activity_path(namespace: &str, id: &str, run_id: &str) -> String {
    format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}",
        enc(workflow_namespace(namespace)),
        enc(id),
        enc(run_id)
    )
}

/// Build `/v1/workflow/namespaces/{ns}/activities/{id}/{run_id}/cancel`.
pub fn workflow_activity_cancel_path(namespace: &str, id: &str, run_id: &str) -> String {
    format!(
        "/v1/workflow/namespaces/{}/activities/{}/{}/cancel",
        enc(workflow_namespace(namespace)),
        enc(id),
        enc(run_id)
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LastRunRecord {
    /// The historical lookup field holds the activity ID for a Tasks record.
    pub run_id: String,
    #[serde(default)]
    origin: LastOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org: Option<String>,
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub kind: String,
    pub updated_at: String,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LastOrigin {
    #[default]
    Unbound,
    Workflow,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlowRunSummary {
    pub id: String,
    pub run_id: String,
    pub namespace: String,
    pub status: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub active: bool,
}

// ── Persistent Local State (`~/.hanzo/state/last-run.json` & `zap-cursor`) ───

pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("HANZO_STATE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".hanzo")
        .join("state")
}

pub fn last_run_path() -> PathBuf {
    state_dir().join("last-run.json")
}

fn write_atomic_text(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating state dir {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, content)
        .with_context(|| format!("writing state file {}", path.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("committing state file {}", path.display()))?;
    Ok(())
}

/// Local and Research IDs remain available for diagnostics only.
pub fn record_last_run(
    run_id: &str,
    namespace: &str,
    target: Option<&str>,
    kind: &str,
) -> Result<LastRunRecord> {
    save_last_run(run_id, namespace, target, kind, None)
}

/// Only called with a validated Tasks dispatch, attachment, or control reply.
pub(crate) fn record_last_activity(
    row: &Value,
    target: Option<&str>,
    kind: &str,
    org: Option<&str>,
) -> Result<LastRunRecord> {
    let (id, run) = activity::execution(row)?;
    let ns = activity::segment(activity::required(row, &["/namespace"])?)?;
    anyhow::ensure!(
        ns == workflow_namespace(ns),
        "missing concrete workflow namespace"
    );
    activity::checked_status(row, ns, id, run)?;
    save_last_run(id, ns, target, kind, Some((run, org)))
}

fn save_last_run(
    run_id: &str,
    namespace: &str,
    target: Option<&str>,
    kind: &str,
    workflow: Option<(&str, Option<&str>)>,
) -> Result<LastRunRecord> {
    let run_id = run_id.trim();
    if run_id.is_empty() {
        bail!("cannot record empty run_id");
    }
    let (origin, execution_run_id, org) = match workflow {
        Some((run, org)) => (
            LastOrigin::Workflow,
            Some(run.to_owned()),
            org.map(str::to_owned),
        ),
        None => (LastOrigin::Unbound, None, None),
    };
    let rec = LastRunRecord {
        run_id: run_id.to_owned(),
        origin,
        execution_run_id,
        org,
        namespace: namespace.trim().to_owned(),
        target: target.and_then(sanitize_human_name),
        kind: kind.trim().to_owned(),
        updated_at: Utc::now().to_rfc3339(),
    };
    let body = serde_json::to_string_pretty(&rec)?;
    write_atomic_text(&last_run_path(), &body)?;
    Ok(rec)
}

pub fn load_last_run() -> Result<Option<LastRunRecord>> {
    let path = last_run_path();
    if !path.is_file() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let rec: LastRunRecord =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(rec))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetUse {
    Read,
    Control,
}

/// A saved Tasks target always identifies one execution. Never reinterpret
/// a local ID, guess its namespace, or resolve a different run under that ID.
pub(crate) fn resolve_run_target(
    explicit_id: Option<&str>,
    use_last: bool,
    namespace_override: Option<&str>,
    run_override: Option<&str>,
    org: Option<&str>,
    usage: TargetUse,
) -> Result<(String, String, Option<String>)> {
    if use_last {
        anyhow::ensure!(
            explicit_id.is_none(),
            "cannot pass both an explicit ID and --last"
        );
        let rec = load_last_run()?.context("no previous run recorded. Pass an explicit ID")?;
        anyhow::ensure!(
            rec.origin == LastOrigin::Workflow,
            "--last requires a confirmed Tasks execution. Pass an explicit ID"
        );
        let run = rec
            .execution_run_id
            .context("missing saved execution ID. Pass an explicit ID")?;
        activity::segment(&rec.run_id)?;
        activity::segment(&run)?;
        activity::segment(&rec.namespace)?;
        anyhow::ensure!(
            rec.namespace == workflow_namespace(&rec.namespace)
                && namespace_override.is_none_or(|ns| ns == rec.namespace)
                && run_override.is_none_or(|rid| rid == run),
            "--last conflicts with the requested namespace or execution"
        );
        match (rec.org.as_deref(), org) {
            (Some(saved), Some(current)) if !saved.trim().is_empty() && saved == current => (),
            (None, None) if usage == TargetUse::Read => {
                eprintln!("No organization was saved. Reading this exact execution in the current IAM scope.");
            }
            _ => bail!("--last requires the same explicit organization (--as). Otherwise specify the exact execution"),
        }
        return Ok((rec.run_id, rec.namespace, Some(run)));
    }
    let id = explicit_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("run ID is required (or pass --last to target the most recent run)")?;
    let ns = namespace_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FLOW_NAMESPACE);
    Ok((
        id.to_owned(),
        ns.to_owned(),
        run_override.map(str::to_owned),
    ))
}

// ── `/v1/flow` Run Operations (Zero Internal Queue / Device Leaks) ───────────

/// Strip lease and internal routing fields while preserving the original
/// namespace and opaque execution IDs, including pre-cutover history.
pub fn sanitize_flow_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if activity::is_lease_field(k) {
                    continue;
                }
                if matches!(
                    k.as_str(),
                    "machine"
                        | "target"
                        | "target_machine"
                        | "targetMachine"
                        | "device"
                        | "gpu"
                        | "worker"
                        | "workerNode"
                        | "worker_node"
                        | "node"
                        | "hostname"
                ) && v.as_str().is_some_and(|s| sanitize_human_name(s).is_none())
                {
                    continue;
                }
                if matches!(k.as_str(), "type" | "activityType" | "activity_type")
                    && v.as_str().or_else(|| v["name"].as_str()) == Some("hanzod.run")
                {
                    out.insert(k.clone(), json!("run"));
                    continue;
                }
                if matches!(
                    k.as_str(),
                    "taskQueue" | "task_queue" | "device_id" | "deviceId"
                ) {
                    if let Some(s) = v.as_str() {
                        let stripped = s
                            .trim()
                            .strip_prefix("gpu:")
                            .or_else(|| s.trim().strip_prefix("queue:"))
                            .unwrap_or(s.trim());
                        let host = stripped.split('.').next().unwrap_or(stripped);
                        if let Some(clean) = sanitize_human_name(host) {
                            out.insert("target".to_string(), json!(clean));
                        }
                    }
                    continue;
                }
                out.insert(k.clone(), sanitize_flow_value(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_flow_value).collect()),
        other => other.clone(),
    }
}

/// Visit visible activities until Tasks returns its terminal cursor or the caller reaches a display limit.
/// The boolean result is false when a caller-imposed limit left data unread.
pub(crate) async fn scan_activities(
    seam: &Seam,
    namespace: &str,
    mut visit: impl FnMut(Value) -> Result<bool>,
) -> Result<bool> {
    activity::segment(workflow_namespace(namespace))?;
    let path = workflow_activities_path(namespace);
    let mut scan = activity::Scan::default();
    let mut query = vec!["pageSize=100".to_string()];
    loop {
        let page = seam
            .send_json(Method::GET, &path, &query, None, "list workflow activities")
            .await?;
        match scan.page(namespace, &page, &mut visit)? {
            activity::Step::Complete => return Ok(true),
            activity::Step::Limited => return Ok(false),
            activity::Step::Next(cursor) => {
                query.truncate(1);
                query.push(format!("cursor={cursor}"));
            }
        }
    }
}

/// One logical history. Include legacy executions only on the read side.
pub(crate) async fn scan_workflow_history(
    seam: &Seam,
    namespace: &str,
    mut visit: impl FnMut(Value) -> Result<bool>,
) -> Result<bool> {
    for original in workflow_read_namespaces(namespace) {
        if !scan_activities(seam, original, &mut visit).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn resolve_workflow_execution(
    seam: &Seam,
    namespace: &str,
    id: &str,
    explicit: Option<&str>,
) -> Result<(String, String)> {
    activity::segment(workflow_namespace(namespace))?;
    let mut selection = activity::Selection::new(id)?.with_run(explicit)?;
    anyhow::ensure!(
        scan_workflow_history(seam, namespace, |item| selection.visit(item)).await?,
        "workflow execution scan incomplete"
    );
    selection.finish()
}

pub async fn list_flow_runs(seam: &Seam, include_all: bool) -> Result<Vec<FlowRunSummary>> {
    use crate::commands::gpu::{classify, fetch_queue, State};
    let (_, jobs) = fetch_queue(seam, None, None, None).await?;
    let mut runs = Vec::new();
    for job in jobs {
        let raw = job.status.trim().to_ascii_lowercase();
        let state = classify(&raw);
        let active = !matches!(state, State::Terminal | State::Unknown);
        if !include_all && !active {
            anyhow::ensure!(state != State::Unknown, "unrecognized GPU job state");
            continue;
        }
        let status = match state {
            State::Waiting => "Queued",
            State::Running => "Running",
            State::Paused => "Paused",
            State::Stalled => "Stalled",
            State::Unknown => "Unknown",
            State::Terminal => match raw.as_str() {
                "completed" | "succeeded" | "done" => "Completed",
                "failed" | "error" => "Failed",
                "canceled" | "cancelled" => "Canceled",
                "timed_out" | "timedout" => "TimedOut",
                "expired" => "Expired",
                _ => "Stopped",
            },
        };
        runs.push(FlowRunSummary {
            id: job.id,
            run_id: job.run_id,
            namespace: job.namespace,
            status: status.into(),
            kind: match job.job_type.as_str() {
                "" | "hanzod.run" => "run".to_owned(),
                _ => job.job_type,
            },
            target: sanitize_human_name(&job.device).or_else(|| sanitize_human_name(&job.gpu)),
            active,
        });
    }
    Ok(runs)
}

pub(crate) async fn describe_activity(
    seam: &Seam,
    ns: &str,
    id: &str,
    run_id: &str,
) -> Result<Value> {
    activity::segment(workflow_namespace(ns))?;
    let path = workflow_activity_path(ns, activity::segment(id)?, activity::segment(run_id)?);
    let raw = seam
        .send_json(Method::GET, &path, &[], None, "describe workflow activity")
        .await?;
    activity::checked_status(&raw, ns, id, run_id)
}

/// Send one Tasks operation. Treat a lost acknowledgement as unknown and leave
/// reconciliation to an exact read, never to a new dispatch or another API.
pub(crate) async fn control_activity(
    seam: &Seam,
    ns: &str,
    id: &str,
    explicit: Option<&str>,
    control: Control,
    reason: &str,
) -> Result<Value> {
    let (source, rid) = resolve_workflow_execution(seam, ns, id, explicit).await?;
    let ns = source.as_str();
    anyhow::ensure!(
        ns != LEGACY_GPU_NAMESPACE || control == Control::Cancel,
        "this pre-migration execution cannot be restarted on the retired GPU queue"
    );
    let before = describe_activity(seam, ns, id, &rid).await?;
    control.expected_attempt(&before)?;
    let action = control.action();
    let path = match control {
        Control::Cancel => workflow_activity_cancel_path(ns, id, &rid),
        _ => format!("{}/{action}", workflow_activity_path(ns, id, &rid)),
    };
    let raw = seam
        .send_json(
            Method::POST,
            &path,
            &[],
            Some(json!({"reason":reason})),
            "control workflow activity",
        )
        .await
        .context("operation unconfirmed, inspect the same execution before retrying")?;
    let after = control
        .confirm(ns, &before, &raw)
        .context("check the original attempt before sending another command")?;
    if control != Control::Cancel {
        let kind = after
            .pointer("/type/name")
            .or_else(|| after.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("run");
        record_last_activity(&after, None, kind, seam.org.as_deref()).context(
            "operation confirmed but local history was not updated. Check status before retrying",
        )?;
    }
    Ok(after)
}

/// Read one exact Tasks activity. Follow its guarded live tail or request
/// a one-shot ZAP replay, never interpreting a worker wake as a log.
#[allow(clippy::too_many_arguments)]
pub async fn stream_run_logs(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run: Option<&str>,
    follow: bool,
    cursor: Option<u64>,
    replay_once: bool,
    timeout: Duration,
    as_json: bool,
) -> Result<()> {
    anyhow::ensure!(
        replay_once || cursor.unwrap_or(0) == 0,
        "Tasks log follow is live only. Use --replay-once with --cursor for history"
    );
    let (source, rid) = resolve_workflow_execution(seam, namespace, id, run).await?;
    let namespace = source.as_str();
    let row = describe_activity(seam, namespace, id, &rid).await?;
    let snapshot = |row: &Value| -> Result<()> {
        let snap = &sanitize_flow_value(row);
        if as_json {
            println!("{}", serde_json::to_string_pretty(snap)?);
        } else if let Some(logs) = snap.get("logs").and_then(Value::as_str) {
            if !logs.is_empty() {
                print!("{logs}");
                if !logs.ends_with('\n') {
                    println!();
                }
            }
        } else if let Some(lines) = snap.get("lines").and_then(Value::as_array) {
            for line in lines {
                if let Some(s) = line.as_str() {
                    println!("{s}");
                }
            }
        } else if !follow && !replay_once {
            println!("{}", serde_json::to_string_pretty(snap)?);
        } else if activity::is_terminal_activity(row) {
            println!("[{}] {}", activity::activity_state(row), rid);
        }
        Ok(())
    };
    snapshot(&row)?;

    let logs = crate::runtime::flow_stream::ActivityLogs {
        namespace,
        workflow: id,
        run: &rid,
    };
    let emit = |ev: &FlowEvent| {
        if as_json {
            println!(
                "{}",
                json!({
                    "seq": ev.seq,
                    "topic": ev.topic,
                    "event": ev.event,
                    "id": ev.id,
                    "kind": ev.kind,
                    "workflow_id": ev.workflow_id,
                    "run_id": ev.run_id,
                    "namespace": ev.namespace,
                    "message": ev.message,
                    "data": ev.data,
                })
            );
        } else if let Some(ref msg) = ev.message {
            println!("{msg}");
        } else {
            println!("[{}] {}", ev.kind, ev.run_id);
        }
    };
    if replay_once {
        return logs.replay(seam, cursor, timeout, emit).await;
    }
    if follow && !activity::is_terminal_activity(&row) {
        if let Some(done) = logs.follow(seam, timeout, emit).await? {
            snapshot(&done)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::runtime::STATE_ENV as ENV_LOCK;

    #[tokio::test]
    async fn last_run_and_sse_cursor_persist_cleanly() {
        let _g = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HANZO_STATE_DIR", dir.path());

        assert!(load_last_run().unwrap().is_none());
        let last = |ns, run, org, usage| resolve_run_target(None, true, ns, run, org, usage);
        let org = Some("hanzo");
        assert!(last(None, None, org, TargetUse::Read).is_err());
        record_last_run("run-42", "gpu", Some("local"), "run").unwrap();
        assert!(last(None, None, org, TargetUse::Control).is_err());
        let row = json!({
            "namespace":"gpu",
            "execution":{"workflowId":"run-42","runId":"execution-7"},
            "status":"ACTIVITY_TASK_STATE_SCHEDULED", "attempt":1
        });
        let rec = record_last_activity(&row, Some("dgx"), "science.eval", org).unwrap();
        assert_eq!(rec.target.as_deref(), Some("dgx"));
        assert_eq!(load_last_run().unwrap(), Some(rec));
        let exact = (
            "run-42".to_owned(),
            "gpu".to_owned(),
            Some("execution-7".to_owned()),
        );
        assert_eq!(last(None, None, org, TargetUse::Read).unwrap(), exact);
        assert_eq!(
            last(Some("gpu"), Some("execution-7"), org, TargetUse::Control).unwrap(),
            exact
        );
        assert!(last(Some("gpu-jobs"), None, org, TargetUse::Control).is_err());
        assert!(last(None, Some("other"), org, TargetUse::Control).is_err());
        assert!(last(None, None, None, TargetUse::Read).is_err());
        assert!(last(None, None, Some("other"), TargetUse::Control).is_err());
        assert!(
            resolve_run_target(Some("run-99"), true, None, None, org, TargetUse::Control).is_err()
        );

        record_last_activity(&row, None, "run", None).unwrap();
        assert_eq!(last(None, None, None, TargetUse::Read).unwrap(), exact);
        assert!(last(None, None, None, TargetUse::Control).is_err());
        assert!(last(None, None, org, TargetUse::Read).is_err());
        let mut invalid = row;
        invalid["runId"] = json!("other");
        assert!(record_last_activity(&invalid, None, "run", org).is_err());
        assert_eq!(last(None, None, None, TargetUse::Read).unwrap(), exact);

        // Pre-upgrade history remains legible but cannot authorize a guessed target.
        let old = json!({"run_id":"run-42","kind":"run","namespace":"gpu","updated_at":""});
        write_atomic_text(&last_run_path(), &old.to_string()).unwrap();
        assert_eq!(
            load_last_run().unwrap().unwrap().origin,
            LastOrigin::Unbound
        );
        assert!(last(None, None, org, TargetUse::Control).is_err());

        save_sse_cursor("evt-100").unwrap();
        assert_eq!(load_sse_cursor().as_deref(), Some("evt-100"));

        std::env::remove_var("HANZO_STATE_DIR");
    }

    #[test]
    fn workflow_activity_url_builder_uses_one_live_queue_and_preserves_history() {
        assert_eq!(workflow_namespace(""), "gpu");
        assert_eq!(workflow_namespace("runs"), "gpu");
        assert_eq!(
            workflow_read_namespaces("runs").collect::<Vec<_>>(),
            ["gpu", "gpu-jobs"]
        );
        assert_eq!(workflow_read_namespaces("gpu").collect::<Vec<_>>(), ["gpu"]);
        assert_eq!(
            workflow_read_namespaces("gpu-jobs").collect::<Vec<_>>(),
            ["gpu-jobs"]
        );
        assert_eq!(workflow_namespace("gpu-jobs"), "gpu-jobs");
        assert_eq!(workflow_namespace("fleet"), "fleet");

        assert_eq!(
            workflow_activities_path(""),
            "/v1/workflow/namespaces/gpu/activities"
        );
        assert_eq!(
            workflow_activities_path("runs"),
            "/v1/workflow/namespaces/gpu/activities"
        );
        assert_eq!(
            workflow_activities_path("gpu-jobs"),
            "/v1/workflow/namespaces/gpu-jobs/activities"
        );
        assert_eq!(
            workflow_activities_path("custom-ns"),
            "/v1/workflow/namespaces/custom-ns/activities"
        );
        assert_eq!(
            workflow_activity_path("runs", "aa-wedges-35b-ckpt2-zen7-dgx-v3", "a166d93e"),
            "/v1/workflow/namespaces/gpu/activities/aa-wedges-35b-ckpt2-zen7-dgx-v3/a166d93e"
        );
        assert_eq!(
            workflow_activity_cancel_path("gpu-jobs", "job-1", "run-1"),
            "/v1/workflow/namespaces/gpu-jobs/activities/job-1/run-1/cancel"
        );
    }

    #[test]
    fn sanitize_flow_value_strips_internal_queues_and_device_ids() {
        let raw = json!({
            "activityId": "run-7",
            "device_id": "dev_dgx_999",
            "machine": "src_11111111111111111111111111111111",
            "input":{"target":"dev_11111111111111111111111111111111",
                "target_machine":"src_22222222222222222222222222222222"},
            "type":{"name":"hanzod.run"},
            "taskQueue": "queue:dgx.hanzod.run",
            "namespace": "gpu-jobs",
            "execution": {"workflowId":"GPU-JOBS","runId":"gpu-jobs"},
            "data": [{"task_queue":"queue:dgx.hanzod.run","leaseToken":"private"}],
            "status": "ACTIVITY_TASK_STATE_RUNNING"
        });
        let clean = sanitize_flow_value(&raw);
        let text = clean.to_string();
        for forbidden in [
            "dev_",
            "src_",
            "queue:",
            "hanzod.run",
            "task_queue",
            "leaseToken",
            "private",
        ] {
            assert!(!text.contains(forbidden), "leaked {forbidden} in {text}");
        }
        assert_eq!(clean["target"], json!("dgx"));
        assert_eq!(clean["namespace"], raw["namespace"]);
        assert_eq!(clean["execution"], raw["execution"]);
    }

    #[tokio::test]
    async fn resumable_sse_sends_last_event_id_and_persists_cursor_zero_polling() {
        let _g = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HANZO_STATE_DIR", dir.path());
        save_sse_cursor("evt-prev-9").unwrap();

        let seen_last_event_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let seen_ref = Arc::clone(&seen_last_event_id);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let first = head.lines().next().unwrap_or("");
                if first.starts_with("GET /v1/ws ") {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    continue;
                }
                let hdr = head.lines().find_map(|l| {
                    l.split_once(':')
                        .filter(|(k, _)| k.eq_ignore_ascii_case("last-event-id"))
                        .map(|(_, v)| v.trim().to_string())
                });
                *seen_ref.lock().unwrap() = hdr;

                let sse = concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: text/event-stream\r\n",
                    "Cache-Control: no-cache\r\n",
                    "Connection: close\r\n\r\n",
                    "event: activity.log\n",
                    "id: evt-10\n",
                    "data: {\"kind\":\"activity.log\",\"namespace\":\"runs\",\"workflow_id\":\"run-7\",\"run_id\":\"run-7\",\"line\":\"step 1\"}\n\n",
                    "event: activity.completed\n",
                    "id: evt-11\n",
                    "data: {\"kind\":\"activity.completed\",\"namespace\":\"runs\",\"workflow_id\":\"run-7\",\"run_id\":\"run-7\"}\n\n"
                );
                let _ = stream.write_all(sse.as_bytes()).await;
                break;
            }
        });

        let seam = Seam::for_http_test(format!("http://127.0.0.1:{}", addr.port()), "tok", None);
        let mut tracked = HashSet::new();
        tracked.insert("run-7".to_string());
        let events = stream_flow_events_resumable(
            &seam,
            "runs",
            &tracked,
            Duration::from_secs(5),
            true,
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(
            seen_last_event_id.lock().unwrap().as_deref(),
            Some("evt-prev-9")
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].message.as_deref(), Some("step 1"));
        assert!(events[1].is_terminal());
        assert_eq!(load_sse_cursor().as_deref(), Some("evt-11"));

        std::env::remove_var("HANZO_STATE_DIR");
    }
}
