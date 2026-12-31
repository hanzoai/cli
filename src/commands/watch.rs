//! `hanzo watch` — the SOLE watch command across the Hanzo CLI.
//!
//! Exact Tasks executions use the authorized live activity stream. Generic
//! topic subscriptions and one-shot cursor replays use native ZAP v2.

use crate::runtime::flow_stream::ActivityLogs;
use crate::runtime::jobs::{self, activity};
use anyhow::{ensure, Result};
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
    /// Optional run ID for a topic, or the activity ID in a GPU namespace
    pub target: Option<String>,
    /// Target the most recent run recorded in `~/.hanzo/state/last-run.json`
    #[arg(long)]
    pub last: bool,
    /// Flow namespace (defaults to `runs`). With a GPU namespace and an activity ID, follow that execution.
    #[arg(long)]
    pub namespace: Option<String>,
    /// Explicit canonical ZAP v2 topic (e.g. `workflow.events`, `workflow.gpu`, `deploy.events`)
    #[arg(long, value_name = "TOPIC")]
    pub topic: Option<String>,
    /// ZAP sequence cursor (0 = live tail). Exact Tasks history requires --replay-once.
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

fn emit_event(ev: &FlowEvent, namespace: &str, emit_json: bool) {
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
            namespace
        } else {
            ev.namespace.as_str()
        };
        if let Some(ref msg) = ev.message {
            println!("[{}] {} ({}) — {}", ev.kind, ev.run_id, ns, msg);
        } else {
            println!("[{}] {} ({})", ev.kind, ev.run_id, ns);
        }
    }
}

fn exact_activity(args: &WatchArgs) -> bool {
    args.last
        || (args.target.is_some()
            && args.topic.is_none()
            && matches!(
                args.namespace.as_deref().map(str::trim),
                Some(jobs::DEFAULT_WORKFLOW_NAMESPACE | jobs::LEGACY_GPU_NAMESPACE)
            ))
}

async fn watch_activity(seam: &Seam, args: &WatchArgs, timeout: Duration) -> Result<()> {
    let (id, ns, saved) = jobs::resolve_run_target(
        args.target.as_deref(),
        args.last,
        args.namespace.as_deref(),
        None,
        seam.org.as_deref(),
        jobs::TargetUse::Read,
    )?;
    if let Some(topic) = args.topic.as_deref() {
        let org = seam.org.as_deref();
        ensure!(
            zap_stream::scoped_topic(org, topic)
                == zap_stream::scoped_topic(org, zap_stream::TOPIC_WORKFLOW_EVENTS),
            "--last requires the workflow.events topic for the saved organization"
        );
    }
    ensure!(
        args.replay_once || args.cursor.unwrap_or(0) == 0,
        "Tasks watch is live only. Use --replay-once with --cursor for history"
    );
    // A saved receipt carries both IDs. Resolve an explicit activity ID only
    // when it selects a unique visible execution in the requested namespace.
    let (namespace, run) = match saved {
        Some(run) => (ns, run),
        None => jobs::resolve_workflow_execution(seam, &ns, &id, None).await?,
    };
    let target = ActivityLogs {
        namespace: &namespace,
        workflow: &id,
        run: &run,
    };
    let emit = |ev: &FlowEvent| emit_event(ev, &namespace, args.json);
    let row = jobs::describe_activity(seam, &namespace, &id, &run).await?;
    if args.replay_once {
        return target.replay(seam, args.cursor, timeout, emit).await;
    }

    // A terminal read before subscription or during its handshake is a
    // snapshot, not a bus event. Never print the worker input or lease.
    let done = if activity::is_terminal_activity(&row) {
        row
    } else if let Some(done) = target.follow(seam, timeout, emit).await? {
        done
    } else {
        return Ok(()); // follow already emitted the confirmed terminal event.
    };
    let status = activity::activity_state(&done);
    if args.json {
        println!(
            "{}",
            json!({
                "kind": "activity.snapshot", "namespace": namespace,
                "workflow_id": id, "run_id": run, "attempt": done["attempt"], "status": status
            })
        );
    } else {
        println!("[{status}] {run} ({namespace})");
    }
    Ok(())
}

pub async fn run(cfg: &mut Config, args: WatchArgs) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let timeout = Duration::from_secs(args.timeout_secs.max(1));
    if exact_activity(&args) {
        return watch_activity(&seam, &args, timeout).await;
    }
    let tracked = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .into_iter()
        .collect();
    let namespace = args.namespace.as_deref().unwrap_or(DEFAULT_FLOW_NAMESPACE);
    let opts = FlowStreamOptions {
        topic: args.topic,
        cursor: args.cursor,
        replay_once: args.replay_once,
        persist_cursor: true,
    };
    stream_flow_events_zap(&seam, namespace, &tracked, timeout, opts, |ev| {
        emit_event(ev, namespace, args.json)
    })
    .await?;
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
    fn watch_routes_only_bound_tasks_to_the_activity_stream() {
        for (args, exact) in [
            (&["--last"][..], true),
            (&["job", "--namespace", "gpu"], true),
            (&["job", "--namespace", "gpu-jobs"], true),
            (&["--namespace", "gpu"], false),
            (
                &["job", "--namespace", "gpu", "--topic", "workflow.gpu"],
                false,
            ),
            (&["flow"], false),
        ] {
            let cli = crate::Cli::try_parse_from(
                ["hanzo", "watch"].into_iter().chain(args.iter().copied()),
            )
            .unwrap();
            let Some(crate::Commands::Watch(w)) = cli.command else {
                panic!("expected Watch")
            };
            assert_eq!(exact_activity(&w), exact);
        }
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
