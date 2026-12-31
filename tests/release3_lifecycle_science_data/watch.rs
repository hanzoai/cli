//! Execution-specific watches and the independent generic Flow cursor.
use super::{assert_no_internal_leaks, ReqLog};
use serde_json::Value;
use std::path::Path;
use std::process::Output;
use std::sync::Mutex;

pub(super) fn check(
    cli: impl Fn(&[&str]) -> Output,
    home: &Path,
    reqs: &Mutex<Vec<ReqLog>>,
    path: &str,
    recorded_id: &str,
) {
    // A saved watch observes the Tasks execution even if it completes
    // during subscription. No generic event cursor belongs to this read.
    let before_watch = reqs.lock().unwrap().len();
    let watch_out = cli(&["watch", "--last", "--json"]);
    let watch_stdout = String::from_utf8_lossy(&watch_out.stdout);
    assert!(
        watch_out.status.success(),
        "{}",
        String::from_utf8_lossy(&watch_out.stderr)
    );
    let terminal: Value = serde_json::from_str(&watch_stdout).unwrap();
    assert_eq!(terminal["kind"], "activity.snapshot");
    assert_eq!(terminal["status"], "ACTIVITY_TASK_STATE_COMPLETED");
    assert_eq!(terminal["workflow_id"], recorded_id);
    assert_eq!(terminal["run_id"], recorded_id);
    assert_eq!(terminal["namespace"], "gpu");
    assert_eq!(terminal["attempt"], 2);
    assert!(terminal.get("input").is_none());
    assert_no_internal_leaks(&watch_stdout);
    {
        let requests = reqs.lock().unwrap();
        let reads = &requests[before_watch..];
        assert!(reads
            .iter()
            .all(|r| r.method == "GET" && r.last_event_id.is_none()));
        assert_eq!(
            reads.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            [path, "/v1/workflow/events?namespace=gpu", path]
        );
    }
    assert!(!home.join(".hanzo/state/sse-cursor").exists());

    let after_watch = reqs.lock().unwrap().len();
    let invalid = cli(&["watch", "--last", "--cursor", "1"]);
    assert!(!invalid.status.success());
    assert_eq!(reqs.lock().unwrap().len(), after_watch);

    let exact = cli(&["watch", recorded_id, "--namespace", "gpu", "--json"]);
    assert!(exact.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&exact.stdout).unwrap(),
        terminal
    );
    {
        let requests = reqs.lock().unwrap();
        assert!(requests[after_watch..]
            .iter()
            .all(|r| r.method == "GET"
                && r.path.starts_with("/v1/workflow/namespaces/gpu/activities")));
    }

    // An explicit topic still exercises the independent generic Flow cursor.
    let generic = ["watch", recorded_id, "--topic", "workflow.events", "--json"];
    let first = cli(&generic);
    assert!(first.status.success());
    assert!(String::from_utf8_lossy(&first.stdout).contains("activity.completed"));
    let cursor = || std::fs::read_to_string(home.join(".hanzo/state/sse-cursor")).unwrap();
    assert_eq!(cursor().trim(), "evt-100");

    // The execution is already terminal. Exact logs use the Tasks snapshot
    // and must not consume the generic watch cursor or open a second stream.
    let before_logs = reqs.lock().unwrap().len();
    let logs_out = cli(&["logs", "--last", "--follow", "--json"]);
    let logs_stdout = String::from_utf8_lossy(&logs_out.stdout);
    assert!(
        logs_out.status.success(),
        "logs --follow failed: stdout={logs_stdout}\nstderr={}",
        String::from_utf8_lossy(&logs_out.stderr)
    );
    let snapshot: Value = serde_json::from_str(&logs_stdout).unwrap();
    assert_eq!(snapshot["namespace"], "gpu");
    assert_eq!(snapshot["execution"]["workflowId"], recorded_id);
    assert_eq!(snapshot["execution"]["runId"], recorded_id);
    assert_eq!(snapshot["status"], "ACTIVITY_TASK_STATE_COMPLETED");
    assert_no_internal_leaks(&logs_stdout);
    {
        let requests = reqs.lock().unwrap();
        let reads = &requests[before_logs..];
        assert!(reads.iter().any(|r| r.method == "GET" && r.path == path));
        assert!(!reads.iter().any(|r| r.path.contains("/events")));
    }
    assert_eq!(cursor().trim(), "evt-100");

    // Only a subsequent generic watch resumes from its own Last-Event-ID.
    let resumed = cli(&generic);
    assert!(resumed.status.success());
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("epoch 1 loss=0.42"));
    assert_eq!(cursor().trim(), "evt-101");
    {
        let log = reqs.lock().unwrap();
        let sse_reqs: Vec<&ReqLog> = log
            .iter()
            .filter(|r| r.method == "GET" && r.path.starts_with("/v1/flow/events"))
            .collect();
        assert_eq!(sse_reqs.len(), 2, "only generic watches use the Flow SSE");
        assert_eq!(sse_reqs[1].last_event_id.as_deref(), Some("evt-100"));
        assert!(sse_reqs.iter().all(|r| r.path.ends_with(recorded_id)));
    }
}
