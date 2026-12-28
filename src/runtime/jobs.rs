//! The last run a command started, and cloud's event stream, which lives in
//! `runtime::flow_stream` (binary ZAP v2). Runs themselves are read and
//! cancelled through `commands::science_runs`.
//!
//! The run is kept in `~/.hanzo/state/last-run.json`.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(test)]
pub use crate::runtime::flow_stream::{load_sse_cursor, save_sse_cursor, SseEventParser};
pub use crate::runtime::flow_stream::{
    stream_flow_events_resumable, stream_flow_events_zap, FlowEvent, FlowStreamOptions,
};
use crate::runtime::flows;
use crate::runtime::target::sanitize_human_name;

pub const DEFAULT_FLOW_NAMESPACE: &str = "runs";
const DEFAULT_WORKFLOW_NAMESPACE: &str = "gpu-jobs";

/// The namespace the loopback dev daemon's event stream is filtered by.
pub fn workflow_namespace(namespace: &str) -> &str {
    let trimmed = namespace.trim();
    if trimmed.is_empty() || trimmed == DEFAULT_FLOW_NAMESPACE {
        DEFAULT_WORKFLOW_NAMESPACE
    } else {
        trimmed
    }
}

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

// ── Persistent Local State (`~/.hanzo/state/last-run.json`) ───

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::product::Seam;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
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
