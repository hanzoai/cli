//! `hanzo watch` — the SOLE watch command across the Hanzo CLI.
//!
//! `hanzo watch leaderboard.feed` subscribes to binary events on `/v1/zap`.
//! Flow runs use Server-Sent Events (SSE) over `/v1/flow/events`
//! with `Last-Event-ID` cursor persistence in `~/.hanzo/state/sse-cursor`
//! (zero polling, zero sleep). Watches flow runs until terminal completion or timeout.

use anyhow::Result;
use clap::Args;
use serde_json::json;
use std::collections::HashSet;
use std::time::Duration;

use crate::commands::product::Seam;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
#[cfg(test)]
use crate::runtime::jobs::SseEventParser;
pub use crate::runtime::jobs::{
    stream_flow_events_resumable, FlowSseEvent, DEFAULT_FLOW_NAMESPACE,
};

#[derive(Args, Debug, Clone)]
pub struct WatchArgs {
    /// Optional run / activity ID to filter events
    pub target: Option<String>,
    /// Target the most recent run recorded in `~/.hanzo/state/last-run.json`
    #[arg(long)]
    pub last: bool,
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

/// Pure event-driven SSE stream (`GET /v1/flow/events`) — zero polling, zero sleep.
#[allow(dead_code)]
pub(crate) async fn stream_flow_events(
    seam: &Seam,
    namespace: &str,
    tracked: &HashSet<String>,
    timeout: Duration,
    on_event: impl FnMut(&FlowSseEvent),
) -> Result<Vec<FlowSseEvent>> {
    stream_flow_events_resumable(seam, namespace, tracked, timeout, true, on_event).await
}

pub async fn run(cfg: &mut Config, args: WatchArgs) -> Result<()> {
    if !args.last
        && args.target.as_deref() == Some("leaderboard.feed")
        && args.namespace == DEFAULT_FLOW_NAMESPACE
    {
        // This projection is public and never needs an IAM grant.
        let api = crate::commands::network::active(cfg).api;
        let client = hanzo_client::Client::new("").base(api);
        let watch = async {
            let mut feed = client.subscribe_zap("leaderboard.feed", 0).await?;
            while let Some(event) = feed.next_event().await? {
                let line = hanzo_client::zap::LeaderboardLine::parse(event.payload)?;
                if args.json {
                    println!("{}", serde_json::to_string(&line)?);
                } else {
                    println!(
                        "[{}] {} {} {}",
                        line.at, line.handle, line.kind, line.detail
                    );
                }
            }
            Ok(())
        };
        return tokio::time::timeout(Duration::from_secs(args.timeout_secs.max(1)), watch).await?;
    }

    let mut tracked = HashSet::new();
    let namespace = if args.last {
        let (id, ns) = crate::runtime::jobs::resolve_run_target(
            args.target.as_deref(),
            true,
            (args.namespace != DEFAULT_FLOW_NAMESPACE).then_some(args.namespace.as_str()),
        )?;
        tracked.insert(id);
        ns
    } else {
        if let Some(t) = args
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            tracked.insert(t.to_string());
        }
        args.namespace
    };

    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let emit_json = args.json;
    let timeout = Duration::from_secs(args.timeout_secs.max(1));
    stream_flow_events_resumable(&seam, &namespace, &tracked, timeout, true, |ev| {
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
                    "message": ev.message,
                    "data": ev.data,
                })
            );
        } else {
            let ns = if ev.namespace.is_empty() {
                namespace.as_str()
            } else {
                ev.namespace.as_str()
            };
            if let Some(ref msg) = ev.message {
                println!("[{}] {} ({}) — {}", ev.kind, ev.run_id, ns, msg);
            } else {
                println!("[{}] {} ({})", ev.kind, ev.run_id, ns);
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
