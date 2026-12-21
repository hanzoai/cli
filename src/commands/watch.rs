//! `hanzo watch` — the SOLE watch command across the Hanzo CLI.
//!
//! Pure event-driven Server-Sent Events (SSE) stream over `/v1/flow/events`
//! (zero polling, zero sleep). Watches flow jobs, GPU queue activities, and
//! science runs until terminal completion or timeout.

use anyhow::Result;
use clap::Args;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::commands::product::{enc, Seam};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

pub const FLOW_EVENTS_PATH: &str = "/v1/flow/events";
pub const DEFAULT_FLOW_NAMESPACE: &str = "runs";

pub const TERMINAL_FLOW_SSE_EVENTS: &[&str] = &[
    "activity.completed",
    "activity.failed",
    "activity.canceled",
    "activity.timedout",
    "flow.completed",
    "flow.failed",
    "flow.canceled",
];

#[derive(Args, Debug, Clone)]
pub struct WatchArgs {
    /// Optional run / activity ID to filter events
    pub target: Option<String>,
    /// Flow namespace to watch (defaults to `runs`)
    #[arg(long, default_value = DEFAULT_FLOW_NAMESPACE)]
    pub namespace: String,
    /// Maximum watch duration in seconds
    #[arg(long = "timeout-secs", default_value_t = 3600)]
    pub timeout_secs: u64,
    /// Emit raw JSON lines for each event
    #[arg(long)]
    pub json: bool,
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
}

impl FlowSseEvent {
    pub fn is_terminal(&self) -> bool {
        TERMINAL_FLOW_SSE_EVENTS.contains(&self.kind.as_str())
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
            workflow_id: jstr(&v, &["workflow_id", "flow_id", "activityId", "id"]).to_string(),
            run_id: jstr(&v, &["run_id", "runId"]).to_string(),
        })
    }
}

/// Pure event-driven SSE stream (`GET /v1/flow/events`) — zero polling, zero sleep.
pub(crate) async fn stream_flow_events(
    seam: &Seam,
    namespace: &str,
    tracked: &HashSet<String>,
    timeout: Duration,
    mut on_event: impl FnMut(&FlowSseEvent),
) -> Result<Vec<FlowSseEvent>> {
    let deadline = Instant::now() + timeout.max(Duration::from_millis(50));
    let q = [format!("namespace={}", enc(namespace))];
    let mut resp = seam
        .open_sse(FLOW_EVENTS_PATH, &q, timeout.min(Duration::from_secs(30)))
        .await?;
    let (mut parser, mut buf, mut seen, mut rem_jobs) = (
        SseEventParser::default(),
        String::new(),
        Vec::new(),
        tracked.clone(),
    );
    let mut handle = |ev: FlowSseEvent| -> bool {
        if !tracked.is_empty() && !tracked.contains(&ev.workflow_id) {
            return false;
        }
        on_event(&ev);
        if ev.is_terminal() {
            rem_jobs.remove(&ev.workflow_id);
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

pub async fn run(cfg: &mut Config, args: WatchArgs) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let tracked: HashSet<String> = args
        .target
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let emit_json = args.json;
    let timeout = Duration::from_secs(args.timeout_secs.max(1));
    stream_flow_events(&seam, &args.namespace, &tracked, timeout, |ev| {
        if emit_json {
            println!(
                "{}",
                json!({
                    "event": ev.event,
                    "id": ev.id,
                    "kind": ev.kind,
                    "workflow_id": ev.workflow_id,
                    "run_id": ev.run_id,
                    "namespace": ev.namespace,
                    "data": ev.data,
                })
            );
        } else {
            println!("[{}] {} ({})", ev.kind, ev.workflow_id, ev.namespace);
        }
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_parses_flow_event_and_terminal_state() {
        let mut p = SseEventParser::default();
        assert!(p.feed_line("event: activity.completed").is_none());
        assert!(p.feed_line("id: 42").is_none());
        assert!(p
            .feed_line(
                r#"data: {"kind":"activity.completed","namespace":"runs","workflow_id":"run-7","run_id":"run-7"}"#
            )
            .is_none());
        let ev = p.feed_line("").expect("flushes on blank line");
        assert_eq!(ev.kind, "activity.completed");
        assert_eq!(ev.workflow_id, "run-7");
        assert_eq!(ev.run_id, "run-7");
        assert!(ev.is_terminal());
    }
}
