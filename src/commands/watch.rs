//! `hanzo watch` — the SOLE watch command across the Hanzo CLI.
//!
//! Pure event-driven Server-Sent Events (SSE) stream over `/v1/flow/events`
//! with `Last-Event-ID` cursor persistence in `~/.hanzo/state/sse-cursor`
//! (zero polling, zero sleep). Watches runs until terminal completion or timeout.

use anyhow::Result;
use clap::Args;
use serde_json::json;
use std::collections::HashSet;
use std::time::Duration;

use crate::commands::product::Seam;
use crate::commands::science_runs;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
#[cfg(test)]
use crate::runtime::jobs::SseEventParser;
pub use crate::runtime::jobs::{stream_flow_events_resumable, FlowSseEvent};

#[derive(Args, Debug, Clone)]
pub struct WatchArgs {
    /// Optional run / activity ID to filter events
    pub target: Option<String>,
    /// Target the most recent run recorded in `~/.hanzo/state/last-run.json`
    #[arg(long)]
    pub last: bool,
    /// Flow namespace, to watch a flow run
    #[arg(long)]
    pub namespace: Option<String>,
    /// Maximum watch duration in seconds
    #[arg(long = "timeout-secs", default_value_t = 3600)]
    pub timeout_secs: u64,
    /// Emit raw JSON lines for each event
    #[arg(long)]
    pub json: bool,
}

pub async fn run(cfg: &mut Config, args: WatchArgs) -> Result<()> {
    let named = args.last || args.target.as_deref().is_some_and(|t| !t.trim().is_empty());
    let target = match named {
        true => Some(crate::runtime::jobs::resolve_run_target(
            args.target.as_deref(),
            args.last,
            args.namespace.as_deref(),
        )?),
        false => None,
    };

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let mut tracked = HashSet::new();
    match target {
        Some((id, Some(_))) => {
            tracked.insert(id);
        }
        // A Science run's events carry its job id.
        Some((id, None)) => {
            let run = science_runs::get(&seam, &id).await;
            tracked.insert(run.map_or_else(|_| id.clone(), |r| science_runs::event_id(&r, &id)));
        }
        None => {}
    }
    let emit_json = args.json;
    let timeout = Duration::from_secs(args.timeout_secs.max(1));
    stream_flow_events_resumable(&seam, &tracked, timeout, true, |ev| {
        if emit_json {
            println!(
                "{}",
                json!({
                    "event": ev.event,
                    "id": ev.id,
                    "kind": ev.kind,
                    "workflow_id": ev.workflow_id,
                    "run_id": ev.run_id,
                    "message": ev.message,
                    "data": ev.data,
                })
            );
        } else {
            if let Some(ref msg) = ev.message {
                println!("[{}] {} — {}", ev.kind, ev.run_id, msg);
            } else {
                println!("[{}] {}", ev.kind, ev.run_id);
            }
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
