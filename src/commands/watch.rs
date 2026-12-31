//! `hanzo watch` — the SOLE watch command across the Hanzo CLI.
//!
//! Pure event-driven native binary ZAP v2 stream over `/v1/ws` (full-duplex
//! `0x0010` Subscribe + `0x0013` EventPush + `0x0012` Ack) and `POST /v1/zap`
//! one-shot cursor replay (`--replay-once`), with durable `seq` cursor
//! persistence in `~/.hanzo/state/zap-cursor` (zero polling, zero sleep).

use crate::runtime::flow_stream::ActivityLogs;
use anyhow::{ensure, Context, Result};
use clap::Args;
use hanzo_client::zap_stream;
use serde_json::json;
use std::collections::HashSet;
use std::time::Duration;

use crate::commands::product::Seam;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
#[cfg(test)]
use crate::runtime::jobs::SseEventParser;
pub use crate::runtime::jobs::{
    stream_flow_events_resumable, stream_flow_events_zap, FlowEvent, FlowStreamOptions,
    DEFAULT_FLOW_NAMESPACE,
};

#[derive(Args, Debug, Clone)]
pub struct WatchArgs {
    /// Optional run / activity ID to filter events
    pub target: Option<String>,
    /// Target the most recent run recorded in `~/.hanzo/state/last-run.json`
    #[arg(long)]
    pub last: bool,
    /// Flow namespace to watch (defaults to `runs`; maps to `workflow.events`, `workflow.gpu`, or `deploy.events`)
    #[arg(long)]
    pub namespace: Option<String>,
    /// Explicit canonical ZAP v2 topic (e.g. `workflow.events`, `workflow.gpu`, `deploy.events`)
    #[arg(long, value_name = "TOPIC")]
    pub topic: Option<String>,
    /// Durable ZAP v2 bus sequence cursor to resume/replay from (`0` = live tail)
    #[arg(long, value_name = "SEQ")]
    pub cursor: Option<u64>,
    /// Perform one-shot binary `POST /v1/zap` cursor replay catch-up and exit
    #[arg(long = "replay-once")]
    pub replay_once: bool,
    /// Maximum watch duration in seconds
    #[arg(long = "timeout-secs", default_value_t = 3600)]
    pub timeout_secs: u64,
    /// Emit raw JSON lines for each event
    #[arg(long)]
    pub json: bool,
}

/// Pure event-driven binary ZAP v2 stream (`/v1/ws`) — zero polling, zero sleep.
#[allow(dead_code)]
pub(crate) async fn stream_flow_events(
    seam: &Seam,
    namespace: &str,
    tracked: &HashSet<String>,
    timeout: Duration,
    on_event: impl FnMut(&FlowEvent),
) -> Result<Vec<FlowEvent>> {
    stream_flow_events_resumable(seam, namespace, tracked, timeout, true, on_event).await
}

pub async fn run(cfg: &mut Config, args: WatchArgs) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let mut tracked = HashSet::new();
    let mut saved = None;
    let mut topic = args.topic;
    let namespace = if args.last {
        let (id, ns, run) = crate::runtime::jobs::resolve_run_target(
            args.target.as_deref(),
            true,
            args.namespace.as_deref(),
            None,
            seam.org.as_deref(),
            crate::runtime::jobs::TargetUse::Read,
        )?;
        let run = run.context("missing saved execution ID")?;
        // GPU topics carry worker wake-ups. Only workflow.events identifies executions.
        let expected =
            zap_stream::scoped_topic(seam.org.as_deref(), zap_stream::TOPIC_WORKFLOW_EVENTS);
        ensure!(
            topic
                .as_deref()
                .is_none_or(|t| zap_stream::scoped_topic(seam.org.as_deref(), t) == expected),
            "--last requires the workflow.events topic for the saved organization"
        );
        topic = Some(expected);
        tracked.insert(run.clone());
        saved = Some((id, run));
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
            .unwrap_or_else(|| DEFAULT_FLOW_NAMESPACE.to_owned())
    };

    let emit_json = args.json;
    let timeout = Duration::from_secs(args.timeout_secs.max(1));
    let opts = FlowStreamOptions {
        topic: topic.clone(),
        cursor: args.cursor,
        replay_once: args.replay_once,
        persist_cursor: true,
    };
    let exact = saved.as_ref().map(|(workflow, run)| ActivityLogs {
        namespace: &namespace,
        workflow,
        run,
    });
    let mut mismatched_terminal = false;
    stream_flow_events_zap(&seam, &namespace, &tracked, timeout, opts, |ev| {
        let scoped;
        let ev = if let Some(target) = &exact {
            let Some(event) = target.scoped(ev.clone()).filter(|event| {
                event.topic.is_empty() || topic.as_deref() == Some(event.topic.as_str())
            }) else {
                // Generic streams stop on a terminal event matching either ID.
                // A collision must not be reported as the saved execution ending.
                mismatched_terminal |= ev.is_terminal();
                return;
            };
            scoped = event;
            &scoped
        } else {
            ev
        };
        if emit_json {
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
    ensure!(
        args.replay_once || !mismatched_terminal,
        "watch ended on an unverified execution. Inspect the saved activity"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use hanzo_client::zap_stream::ZapEvent;

    #[test]
    fn zap_flow_event_and_legacy_parser_detect_terminal_state() {
        let zap = ZapEvent {
            seq: 42,
            sub_id: 1,
            topic: "t-hanzo-workflow.events".to_string(),
            payload: br#"{"kind":"activity.completed","namespace":"runs","workflow_id":"run-7","run_id":"run-7"}"#.to_vec(),
        };
        let ev = FlowEvent::from_zap(&zap);
        assert_eq!(ev.seq, 42);
        assert_eq!(ev.topic, "t-hanzo-workflow.events");
        assert_eq!(ev.kind, "activity.completed");
        assert_eq!(ev.workflow_id, "run-7");
        assert!(ev.is_terminal());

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

    #[test]
    fn watch_args_accept_cursor_replay_once_and_topic() {
        let cli = crate::Cli::try_parse_from([
            "hanzo",
            "watch",
            "run-7",
            "--topic",
            "workflow.gpu",
            "--cursor",
            "120",
            "--replay-once",
            "--json",
        ])
        .expect("watch flags parse");
        match cli.command {
            Some(crate::Commands::Watch(w)) => {
                assert_eq!(w.target.as_deref(), Some("run-7"));
                assert_eq!(w.topic.as_deref(), Some("workflow.gpu"));
                assert_eq!(w.cursor, Some(120));
                assert!(w.replay_once);
                assert!(w.json);
            }
            _ => panic!("expected Watch command"),
        }
    }
}
