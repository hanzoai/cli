//! Unified pure-Rust run lifecycle over `/v1/flow` + resumable SSE (`/v1/flow/events`).
//!
//! Zero polling loops, zero sleep loops, zero leaked internal device/queue identifiers.
//! Persists the most recent run in `~/.hanzo/state/last-run.json` and the SSE resume
//! cursor in `~/.hanzo/state/sse-cursor` for `Last-Event-ID` resumption.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::commands::product::{enc, Seam};
use crate::runtime::target::sanitize_human_name;

#[path = "activity.rs"]
mod activity;
#[path = "activity_pages.rs"]
pub(crate) mod activity_pages;
pub(crate) use activity::{
    cancel_activity, describe_activity, resolve_execution, scan_queue, submit_activity,
};
use activity_pages as pages;
pub use pages::{DEFAULT_FLOW_NAMESPACE, DEFAULT_WORKFLOW_NAMESPACE};
pub const FLOW_EVENTS_PATH: &str = "/v1/flow/events";

/// Map the user-facing/default namespace (`""` or `"runs"`) to the live
/// `hanzod` / cloud workflow namespace (`"gpu-jobs"`), preserving explicit
/// custom namespaces verbatim.
pub fn workflow_namespace(namespace: &str) -> &str {
    let trimmed = namespace.trim();
    if trimmed.is_empty() || trimmed == DEFAULT_FLOW_NAMESPACE {
        DEFAULT_WORKFLOW_NAMESPACE
    } else {
        trimmed
    }
}

/// Build `/v1/workflow/namespaces/{ns}/activities` (defaulting to `gpu-jobs`).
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

pub const TERMINAL_FLOW_SSE_EVENTS: &[&str] = &[
    "activity.completed",
    "activity.failed",
    "activity.canceled",
    "activity.timedout",
    "flow.completed",
    "flow.failed",
    "flow.canceled",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LastRunRecord {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub kind: String,
    pub updated_at: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
    #[serde(default)]
    pub heartbeat_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowSseEvent {
    pub event: String,
    pub id: Option<String>,
    pub data: String,
    pub kind: String,
    pub namespace: String,
    pub workflow_id: String,
    pub run_id: String,
    pub message: Option<String>,
}

impl FlowSseEvent {
    pub fn is_terminal(&self) -> bool {
        TERMINAL_FLOW_SSE_EVENTS.contains(&self.kind.as_str())
    }

    pub fn matches_target(&self, tracked: &HashSet<String>) -> bool {
        if tracked.is_empty() {
            return true;
        }
        tracked.contains(&self.workflow_id) || tracked.contains(&self.run_id)
    }
}

fn jstr<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .unwrap_or("")
}

#[derive(Default)]
pub struct SseEventParser {
    event: String,
    id: Option<String>,
    data_lines: Vec<String>,
}

impl SseEventParser {
    pub fn feed_line(&mut self, line: &str) -> Option<FlowSseEvent> {
        let line = line.trim_end_matches('\r');
        if line.starts_with(':') {
            return None;
        }
        if line.is_empty() {
            return self.flush();
        }
        if let Some(v) = line.strip_prefix("event:") {
            self.event = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("id:") {
            self.id = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("data:") {
            self.data_lines
                .push(v.strip_prefix(' ').unwrap_or(v).to_string());
        }
        None
    }

    pub fn flush(&mut self) -> Option<FlowSseEvent> {
        if self.data_lines.is_empty() {
            self.event.clear();
            self.id = None;
            return None;
        }
        let data = std::mem::take(&mut self.data_lines).join("\n");
        let event = std::mem::take(&mut self.event);
        let id = self.id.take();
        let v: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
        let k = jstr(&v, &["kind", "type"]);
        let msg = jstr(&v, &["line", "message", "log", "text", "output"]);
        let wf = jstr(&v, &["workflow_id", "flow_id", "activityId", "id"]).to_string();
        let rid = {
            let r = jstr(&v, &["run_id", "runId"]);
            if r.is_empty() {
                wf.clone()
            } else {
                r.to_string()
            }
        };
        Some(FlowSseEvent {
            kind: if k.is_empty() {
                event.clone()
            } else {
                k.to_string()
            },
            event,
            id,
            data,
            namespace: jstr(&v, &["namespace"]).to_string(),
            workflow_id: wf,
            run_id: rid,
            message: (!msg.is_empty()).then(|| msg.to_string()),
        })
    }
}

// ── Persistent Local State (`~/.hanzo/state/last-run.json` & `sse-cursor`) ───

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

pub fn sse_cursor_path() -> PathBuf {
    state_dir().join("sse-cursor")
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

/// Record the most recent run ID cleanly in `~/.hanzo/state/last-run.json`.
pub fn record_last_run(
    run_id: &str,
    namespace: &str,
    target: Option<&str>,
    kind: &str,
) -> Result<LastRunRecord> {
    write_last_run(None, run_id, namespace, target, kind)
}

fn write_last_run(
    job_id: Option<&str>,
    run_id: &str,
    namespace: &str,
    target: Option<&str>,
    kind: &str,
) -> Result<LastRunRecord> {
    let run_id = run_id.trim();
    if run_id.is_empty() {
        bail!("cannot record empty run_id")
    }
    let ns = if namespace.trim().is_empty() {
        DEFAULT_FLOW_NAMESPACE
    } else {
        namespace.trim()
    };
    let clean_target = target.and_then(sanitize_human_name);
    let rec = LastRunRecord {
        dispatch_id: None,
        scheduler_id: None,
        ledger_receipt_id: None,
        job_id: job_id.map(str::to_owned),
        run_id: run_id.to_string(),
        namespace: ns.to_string(),
        target: clean_target,
        kind: kind.trim().to_string(),
        updated_at: Utc::now().to_rfc3339(),
    };
    persist_last(rec)
}

fn persist_last(rec: LastRunRecord) -> Result<LastRunRecord> {
    let body = serde_json::to_string_pretty(&rec)?;
    write_atomic_text(&last_run_path(), &body)?;
    Ok(rec)
}

/// Research's confined scheduler does not return a Tasks execution.
/// Preserve its own identifiers and prevent a stale --last from selecting
/// the preceding GPU job, even if the caller supplies a namespace.
pub(crate) fn record_research_dispatch(
    id: &str,
    scheduler: &str,
    ledger: &str,
) -> Result<LastRunRecord> {
    if [id, scheduler, ledger]
        .iter()
        .any(|v| v.trim().is_empty() || v.len() > 256 || v.chars().any(char::is_control))
    {
        bail!("incomplete research dispatch receipt");
    }
    persist_last(LastRunRecord {
        dispatch_id: Some(id.into()),
        scheduler_id: Some(scheduler.into()),
        ledger_receipt_id: Some(ledger.into()),
        run_id: String::new(),
        job_id: None,
        namespace: "research".into(),
        target: None,
        kind: "research.dispatch".into(),
        updated_at: Utc::now().to_rfc3339(),
    })
}

/// Keep the activity and execution IDs distinct, including when a
/// dispatch attaches to an existing execution.
pub(crate) fn record_activity(
    row: &Value,
    namespace: &str,
    target: Option<&str>,
    kind: &str,
) -> Result<()> {
    let (job, run) = pages::execution(row)?;
    let ns = workflow_namespace(namespace);
    pages::validate_scope(row, ns)?;
    write_last_run(Some(job), run, ns, target, kind).with_context(|| {
        format!("accepted {ns}/{job}/{run}, but could not update --last. Do not resubmit")
    })?;
    Ok(())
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

/// Resolve an explicit ID or `--last` from `~/.hanzo/state/last-run.json`.
pub fn resolve_run_target(
    explicit_id: Option<&str>,
    use_last: bool,
    namespace_override: Option<&str>,
) -> Result<(String, String)> {
    let (job, ns, run) = resolve_activity_target(explicit_id, use_last, namespace_override)?;
    Ok((run.unwrap_or(job), ns))
}

pub(crate) fn resolve_activity_target(
    explicit_id: Option<&str>,
    use_last: bool,
    namespace_override: Option<&str>,
) -> Result<(String, String, Option<String>)> {
    let explicit = explicit_id.map(str::trim).filter(|s| !s.is_empty());
    if use_last && explicit.is_some() {
        bail!("cannot pass both an explicit ID and `--last`");
    }
    if use_last {
        let Some(rec) = load_last_run()? else {
            bail!(
                "no previous run recorded in {} — run a workload first or pass an explicit ID",
                last_run_path().display()
            );
        };
        if rec.dispatch_id.is_some()
            || rec.scheduler_id.is_some()
            || rec.kind == "research.dispatch"
        {
            bail!("--last refers to a Research dispatch. Consult the Research receipt or specify a Tasks job ID")
        }
        if rec.job_id.is_none() && rec.kind == "science.run" {
            bail!("--last refers to a Science record without a Tasks execution. Specify a managed job ID")
        }
        let ns = namespace_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&rec.namespace)
            .to_string();
        if let Some(job) = rec.job_id {
            if workflow_namespace(&ns) != workflow_namespace(&rec.namespace) {
                bail!("--namespace does not match the recorded execution")
            }
            return Ok((job, rec.namespace, Some(rec.run_id)));
        }
        return Ok((rec.run_id, ns, None));
    }
    let Some(id) = explicit else {
        bail!("run ID is required (or pass `--last` to target the most recent run)");
    };
    let ns = namespace_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FLOW_NAMESPACE)
        .to_string();
    Ok((id.to_string(), ns, None))
}

pub fn load_sse_cursor() -> Option<String> {
    let path = sse_cursor_path();
    std::fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_sse_cursor(event_id: &str) -> Result<()> {
    let trimmed = event_id.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    write_atomic_text(&sse_cursor_path(), trimmed)
}

// ── Resumable SSE Stream (`/v1/flow/events`, Zero Polling) ───────────────────

/// Pure event-driven resumable SSE stream over `GET /v1/flow/events`.
/// Sends `Last-Event-ID` from `~/.hanzo/state/sse-cursor` (when `persist_cursor`
/// is true), persists every received event `id:` back to disk, and exits cleanly
/// as soon as all tracked runs emit a terminal event (or on EOF/timeout).
///
/// Strictly ZERO polling loops and ZERO sleep calls.
pub async fn stream_flow_events_resumable(
    seam: &Seam,
    namespace: &str,
    tracked: &HashSet<String>,
    timeout: Duration,
    persist_cursor: bool,
    mut on_event: impl FnMut(&FlowSseEvent),
) -> Result<Vec<FlowSseEvent>> {
    let deadline = Instant::now() + timeout.max(Duration::from_millis(50));
    let mut query = vec![format!("namespace={}", workflow_namespace(namespace))];
    if tracked.len() == 1 {
        if let Some(only) = tracked.iter().next() {
            query.push(format!("run_id={only}"));
        }
    }
    let resume_id = if persist_cursor {
        load_sse_cursor()
    } else {
        None
    };
    let mut resp = seam
        .open_sse_resumable(
            FLOW_EVENTS_PATH,
            &query,
            timeout.min(Duration::from_secs(30)),
            resume_id.as_deref(),
        )
        .await?;

    let (mut parser, mut buf, mut seen, mut rem_jobs) = (
        SseEventParser::default(),
        String::new(),
        Vec::new(),
        tracked.clone(),
    );

    let mut handle = |ev: FlowSseEvent| -> bool {
        if persist_cursor {
            if let Some(ref eid) = ev.id {
                let _ = save_sse_cursor(eid);
            }
        }
        if !ev.matches_target(tracked) {
            return false;
        }
        on_event(&ev);
        if ev.is_terminal() {
            rem_jobs.remove(&ev.workflow_id);
            rem_jobs.remove(&ev.run_id);
        }
        seen.push(ev);
        !tracked.is_empty() && rem_jobs.is_empty()
    };

    'sse: loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(nl) = buf.find('\n') {
                    let line = buf[..nl].to_string();
                    buf.drain(..=nl);
                    if parser.feed_line(&line).is_some_and(&mut handle) {
                        break 'sse;
                    }
                }
            }
            Ok(Ok(None)) => {
                if let Some(ev) = (!buf.is_empty()).then(|| parser.feed_line(&buf)).flatten() {
                    handle(ev);
                }
                if let Some(ev) = parser.flush() {
                    handle(ev);
                }
                break;
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => break,
        }
    }
    Ok(seen)
}

// ── `/v1/flow` Run Operations (Zero Internal Queue / Device Leaks) ───────────

fn clean_target_from_activity(item: &Value) -> Option<String> {
    ["taskQueue", "task_queue", "target"]
        .iter()
        .find_map(|key| item.get(key).and_then(Value::as_str))
        .and_then(pages::queue_target)
        .and_then(sanitize_human_name)
}

/// Sanitize arbitrary `/v1/flow` JSON so no raw `dev_*`, `queue:*`, `gpu-jobs`,
/// or `hanzod.run` strings ever leak into user output.
pub fn sanitize_flow_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "leaseToken" | "lease_token") {
                    continue;
                }
                if k == "taskQueue" || k == "device_id" || k == "deviceId" {
                    if let Some(s) = v.as_str() {
                        if let Some(clean) = pages::queue_target(s).and_then(sanitize_human_name) {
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
        Value::String(s) => {
            if s.eq_ignore_ascii_case("gpu-jobs") {
                json!(DEFAULT_FLOW_NAMESPACE)
            } else {
                json!(s)
            }
        }
        other => other.clone(),
    }
}

pub async fn list_flow_runs(
    seam: &Seam,
    namespace: &str,
    include_all: bool,
) -> Result<Vec<FlowRunSummary>> {
    let mut runs = Vec::new();
    let now = Utc::now();
    for ns in pages::read_namespaces(namespace) {
        scan_queue(seam, ns, |item| {
            let (id, run_id) = pages::execution(&item)?;
            let (status, active) = pages::lifecycle(pages::status(&item));
            if include_all || active {
                runs.push(FlowRunSummary {
                    id: id.into(),
                    run_id: run_id.into(),
                    namespace: ns.into(),
                    status: status.into(),
                    kind: pages::job_kind(&item).unwrap_or("run").into(),
                    target: clean_target_from_activity(&item),
                    active,
                    attempt: item.get("attempt").and_then(Value::as_u64),
                    heartbeat_state: pages::heartbeat(&item, now).into(),
                });
            }
            Ok(())
        })
        .await?;
    }
    Ok(runs)
}

pub(crate) async fn resume_flow_run(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run: Option<&str>,
) -> Result<Value> {
    let key = activity::resolve_write(seam, namespace, id, run).await?;
    let previous = describe_activity(seam, &key.namespace, id, &key.run).await?;
    let queue = previous
        .get("taskQueue")
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .context("missing original queue")?;
    let resume_id = format!("{id}-resume-{:08x}", rand::random::<u32>());
    let body = json!({
        "id":resume_id,"activityId":resume_id,"runId":resume_id,
        "requestId":resume_id, "type":"flow.resume","activityType":{"name":"flow.resume"},
        "taskQueue":queue, "input":{"resume_id":id,"run_id":key.run,"namespace":key.namespace},
    });
    let val = submit_activity(seam, &key.namespace, body).await?;
    record_activity(
        &val,
        &key.namespace,
        pages::queue_target(queue),
        "flow.resume",
    )?;
    Ok(sanitize_flow_value(&val))
}

pub(crate) async fn retry_flow_run(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run: Option<&str>,
) -> Result<Value> {
    let key = activity::resolve_write(seam, namespace, id, run).await?;
    let previous = describe_activity(seam, &key.namespace, id, &key.run).await?;
    if pages::lifecycle(pages::status(&previous)).1 {
        bail!("cannot retry an active execution")
    }
    let queue = previous
        .get("taskQueue")
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .context("missing original queue")?;
    let activity_type = pages::job_kind(&previous).context("missing original activity type")?;
    let mut input = previous
        .get("input")
        .and_then(Value::as_object)
        .cloned()
        .context("missing original activity input")?;
    let nonce = rand::random::<u64>();
    let retry_id = format!("{id}-retry-{:08x}", nonce as u32);
    let idempotency_key = format!("retry-{id}-{nonce:016x}");
    input.insert("retry_of".into(), json!(id));
    input.insert("retry_run_id".into(), json!(key.run));
    input.insert("idempotency_key".into(), json!(idempotency_key));
    let mut body = json!({
        "id":retry_id,"activityId":retry_id,"runId":retry_id,
        "requestId":idempotency_key,"idempotencyKey":idempotency_key,
        "type":activity_type,"activityType":{"name":activity_type},
        "taskQueue":queue,"input":input,
    });
    for field in [
        "retryPolicy",
        "priority",
        "scheduleToCloseTimeout",
        "scheduleToStartTimeout",
        "startToCloseTimeout",
        "heartbeatTimeout",
    ] {
        if let Some(v) = previous.get(field) {
            body[field] = v.clone();
        }
    }
    let val = submit_activity(seam, &key.namespace, body).await?;
    record_activity(
        &val,
        &key.namespace,
        pages::queue_target(queue),
        activity_type,
    )?;
    let mut clean = sanitize_flow_value(&val);
    clean["idempotency_key"] = json!(idempotency_key);
    clean["retry_of"] = json!(id);
    Ok(clean)
}

/// Stream logs for a `/v1/flow` run: fetches initial snapshot/logs, then if `follow`
/// is true subscribes to resumable `/v1/flow/events` SSE (ZERO polling!).
pub async fn stream_run_logs(
    seam: &Seam,
    namespace: &str,
    id: &str,
    run: Option<&str>,
    follow: bool,
    timeout: Duration,
    as_json: bool,
) -> Result<()> {
    let key = resolve_execution(seam, namespace, id, run).await?;
    let initial = describe_activity(seam, &key.namespace, id, &key.run).await?;
    {
        let snap = sanitize_flow_value(&initial);
        if as_json {
            println!("{}", serde_json::to_string_pretty(&snap)?);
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
        } else if !follow {
            println!("{}", serde_json::to_string_pretty(&snap)?);
        }
    }

    if !follow || !pages::lifecycle(pages::status(&initial)).1 {
        return Ok(());
    }

    let mut tracked = HashSet::new();
    tracked.insert(key.run);
    stream_flow_events_resumable(seam, &key.namespace, &tracked, timeout, true, |ev| {
        if as_json {
            println!(
                "{}",
                json!({
                    "event": ev.event,
                    "id": ev.id,
                    "kind": ev.kind,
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
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn last_run_and_sse_cursor_persist_cleanly() {
        let _g = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("HANZO_STATE_DIR", dir.path());

        assert!(load_last_run().unwrap().is_none());
        assert!(resolve_run_target(None, true, None).is_err());

        let rec = record_last_run("run-42", "runs", Some("dgx"), "science.eval").unwrap();
        assert_eq!(rec.run_id, "run-42");
        assert_eq!(rec.namespace, "runs");
        assert_eq!(rec.target.as_deref(), Some("dgx"));

        let (id, ns) = resolve_run_target(None, true, None).unwrap();
        assert_eq!((id.as_str(), ns.as_str()), ("run-42", "runs"));
        assert!(resolve_run_target(Some("run-99"), true, None).is_err());

        let row = json!({"execution":{"workflowId":"job-a","runId":"run-b"}});
        record_activity(&row, "gpu-jobs", None, "research.tick").unwrap();
        let (job, ns, run) = resolve_activity_target(None, true, None).unwrap();
        assert_eq!(
            (job.as_str(), ns.as_str(), run.as_deref()),
            ("job-a", "gpu-jobs", Some("run-b"))
        );
        assert!(resolve_activity_target(None, true, Some("gpu")).is_err());
        assert_eq!(resolve_run_target(None, true, None).unwrap().0, "run-b");
        let saved = record_research_dispatch("dispatch", "scheduler", "ledger").unwrap();
        assert_eq!(load_last_run().unwrap().unwrap(), saved);
        assert!(saved.job_id.is_none() && saved.run_id.is_empty());
        assert_eq!(saved.dispatch_id.as_deref(), Some("dispatch"));
        assert_eq!(saved.scheduler_id.as_deref(), Some("scheduler"));
        assert_eq!(saved.ledger_receipt_id.as_deref(), Some("ledger"));
        assert!(resolve_activity_target(None, true, Some("gpu-jobs")).is_err());
        record_last_run("run", "science", None, "science.run").unwrap();
        assert!(resolve_run_target(None, true, None).is_err());
        save_sse_cursor("evt-100").unwrap();
        assert_eq!(load_sse_cursor().as_deref(), Some("evt-100"));

        std::env::remove_var("HANZO_STATE_DIR");
    }

    #[test]
    fn workflow_activity_url_builder_targets_gpu_jobs_by_default() {
        assert_eq!(workflow_namespace(""), "gpu-jobs");
        assert_eq!(workflow_namespace("runs"), "gpu-jobs");
        assert_eq!(workflow_namespace("gpu-jobs"), "gpu-jobs");
        assert_eq!(workflow_namespace("fleet"), "fleet");

        assert_eq!(
            workflow_activities_path(""),
            "/v1/workflow/namespaces/gpu-jobs/activities"
        );
        assert_eq!(
            workflow_activities_path("runs"),
            "/v1/workflow/namespaces/gpu-jobs/activities"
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
            "/v1/workflow/namespaces/gpu-jobs/activities/aa-wedges-35b-ckpt2-zen7-dgx-v3/a166d93e"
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
            "taskQueue": "queue:dgx.hanzod.run",
            "namespace": "gpu-jobs",
            "status": "ACTIVITY_TASK_STATE_RUNNING"
        });
        let clean = sanitize_flow_value(&raw);
        let text = clean.to_string();
        for forbidden in ["dev_", "queue:", "hanzod.run", "gpu-jobs"] {
            assert!(!text.contains(forbidden), "leaked {forbidden} in {text}");
        }
        assert_eq!(clean["target"], json!("dgx"));
        assert_eq!(clean["namespace"], json!("runs"));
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
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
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
