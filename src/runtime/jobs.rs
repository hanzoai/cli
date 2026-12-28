//! The last run a command started, and cloud's event stream (`/v1/flow/events`)
//! read with a resumable cursor. Runs themselves are read and cancelled through
//! `commands::science_runs`.
//!
//! The run is kept in `~/.hanzo/state/last-run.json` and the SSE resume cursor in
//! `~/.hanzo/state/sse-cursor` for `Last-Event-ID` resumption.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::commands::product::{enc, Seam};
use crate::runtime::flows;
use crate::runtime::target::sanitize_human_name;

pub const FLOW_EVENTS_PATH: &str = "/v1/flow/events";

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
    pub run_id: String,
    /// Set for a flow run; a Science run has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub kind: String,
    pub updated_at: String,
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

/// Record the most recent run ID in `~/.hanzo/state/last-run.json`.
pub fn record_last_run(run_id: &str, target: Option<&str>, kind: &str) -> Result<LastRunRecord> {
    record(run_id, None, target, kind)
}

/// The same record for a flow run, with the namespace it lives in.
pub fn record_last_flow(run_id: &str, namespace: &str, kind: &str) -> Result<LastRunRecord> {
    record(run_id, Some(namespace), None, kind)
}

fn record(
    run_id: &str,
    namespace: Option<&str>,
    target: Option<&str>,
    kind: &str,
) -> Result<LastRunRecord> {
    let run_id = run_id.trim();
    if run_id.is_empty() {
        bail!("cannot record empty run_id");
    }
    let rec = LastRunRecord {
        run_id: run_id.to_string(),
        namespace: flows::named(namespace).map(str::to_string),
        target: target.and_then(sanitize_human_name),
        kind: kind.trim().to_string(),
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

/// The run a verb means: the explicit ID, or with `--last` the recorded one,
/// and the flow namespace when it is a flow run.
pub fn resolve_run_target(
    explicit_id: Option<&str>,
    use_last: bool,
    namespace: Option<&str>,
) -> Result<(String, Option<String>)> {
    let explicit = explicit_id.map(str::trim).filter(|s| !s.is_empty());
    let namespace = namespace.map(str::trim).filter(|s| !s.is_empty());
    if use_last && explicit.is_some() {
        bail!("cannot pass both an explicit ID and `--last`");
    }
    let (id, recorded) = if use_last {
        let Some(rec) = load_last_run()? else {
            bail!(
                "no previous run recorded in {} — run a workload first or pass an explicit ID",
                last_run_path().display()
            );
        };
        (rec.run_id, rec.namespace)
    } else {
        let Some(id) = explicit else {
            bail!("run ID is required (or pass `--last` to target the most recent run)");
        };
        (id.to_string(), None)
    };
    let namespace = namespace.map(str::to_string).or(recorded);
    Ok((id, flows::named(namespace.as_deref()).map(str::to_string)))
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

/// Pure event-driven resumable SSE stream over `GET /v1/flow/events`.
/// Sends `Last-Event-ID` from `~/.hanzo/state/sse-cursor` (when `persist_cursor`
/// is true), persists every received event `id:` back to disk, and exits cleanly
/// as soon as all tracked runs emit a terminal event (or on EOF/timeout).
///
/// Strictly ZERO polling loops and ZERO sleep calls.
pub async fn stream_flow_events_resumable(
    seam: &Seam,
    tracked: &HashSet<String>,
    timeout: Duration,
    persist_cursor: bool,
    mut on_event: impl FnMut(&FlowSseEvent),
) -> Result<Vec<FlowSseEvent>> {
    let deadline = Instant::now() + timeout.max(Duration::from_millis(50));
    let query: Vec<String> = tracked
        .iter()
        .filter(|_| tracked.len() == 1)
        .map(|only| format!("run_id={}", enc(only)))
        .collect();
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

        let rec = record_last_run("run-42", Some("dgx"), "eval").unwrap();
        assert_eq!(rec.run_id, "run-42");
        assert_eq!(rec.target.as_deref(), Some("dgx"));

        assert_eq!(
            resolve_run_target(None, true, None).unwrap(),
            ("run-42".to_string(), None)
        );
        assert!(resolve_run_target(Some("run-99"), true, None).is_err());

        record_last_flow("job-7", "fleet", "flow.resume").unwrap();
        assert_eq!(
            resolve_run_target(None, true, None).unwrap(),
            ("job-7".to_string(), Some("fleet".to_string()))
        );

        save_sse_cursor("evt-100").unwrap();
        assert_eq!(load_sse_cursor().as_deref(), Some("evt-100"));

        std::env::remove_var("HANZO_STATE_DIR");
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
        let events =
            stream_flow_events_resumable(&seam, &tracked, Duration::from_secs(5), true, |_| {})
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
