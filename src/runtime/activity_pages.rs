//! Stateful reads of the Tasks activity index. An IAM-filtered page may be
//! empty and still carry an opaque continuation for the next visible row.
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

const MAX_PAGES: usize = 500;

#[derive(Default)]
pub(crate) struct ActivityPages {
    cursor: Option<String>,
    cursors: HashSet<String>,
    seen: HashSet<(String, String)>,
    pages: usize,
}

impl ActivityPages {
    pub(crate) fn query(&self) -> Result<Vec<String>> {
        ensure!(
            self.pages < MAX_PAGES,
            "incomplete activity scan: page budget exhausted"
        );
        let mut query = vec!["pageSize=100".to_owned()];
        if let Some(cursor) = &self.cursor {
            // The product transport escapes the request once for both HTTP and ZAP.
            query.push(format!("cursor={cursor}"));
        }
        Ok(query)
    }

    pub(crate) fn has_more(&self) -> bool {
        self.cursor.is_some()
    }

    pub(crate) fn accept(&mut self, mut response: Value) -> Result<Vec<Value>> {
        self.pages += 1;
        self.cursor = None;
        let rows = if response.is_array() {
            response
        } else {
            let obj = response.as_object_mut().context("invalid activity page")?;
            for key in [
                "nextCursor",
                "nextPageToken",
                "next_cursor",
                "next_page_token",
            ] {
                let Some(next) = obj.get(key).filter(|v| !v.is_null()) else {
                    continue;
                };
                let raw = next.as_str().context("invalid activity cursor")?;
                if !raw.is_empty() {
                    if let Some(cursor) = &self.cursor {
                        ensure!(cursor == raw, "conflicting activity cursors");
                        continue;
                    }
                    ensure!(
                        self.cursors.insert(raw.to_owned()),
                        "incomplete activity scan: repeated cursor"
                    );
                    self.cursor = Some(raw.to_owned());
                }
            }
            ["activities", "data", "jobs", "runs"]
                .iter()
                .find_map(|key| obj.remove(*key))
                .context("missing activity list")?
        };
        // Go emits null for a nil activities slice after policy filtering.
        let rows = match rows {
            Value::Array(rows) => rows,
            Value::Null => Vec::new(),
            _ => anyhow::bail!("invalid activity list"),
        };
        for row in &rows {
            verify_status(row)?;
            let (job, run) = execution(row)?;
            ensure!(
                self.seen.insert((job.into(), run.into())),
                "incomplete activity scan: repeated execution"
            );
        }
        Ok(rows)
    }
}

pub const DEFAULT_FLOW_NAMESPACE: &str = "runs";
pub const DEFAULT_WORKFLOW_NAMESPACE: &str = "gpu-jobs";

/// The public `runs` alias spans both active queues on reads. An explicit
/// namespace and all writes retain their physical queue.
pub(crate) fn read_namespaces(namespace: &str) -> Vec<&str> {
    match namespace.trim() {
        "" | DEFAULT_FLOW_NAMESPACE => vec![DEFAULT_WORKFLOW_NAMESPACE, "gpu"],
        ns => vec![ns],
    }
}

fn field<'a>(item: &'a Value, paths: &[&str]) -> Option<&'a str> {
    paths
        .iter()
        .find_map(|p| item.pointer(p)?.as_str().filter(|s| !s.trim().is_empty()))
}

fn identifier<'a>(item: &'a Value, paths: &[&str]) -> Result<&'a str> {
    let mut id = None;
    for path in paths {
        let Some(value) = item.pointer(path).filter(|v| !v.is_null()) else {
            continue;
        };
        let next = value.as_str().context("invalid activity identifier")?;
        ensure!(
            !next.is_empty() && next.trim() == next,
            "invalid activity identifier"
        );
        ensure!(
            id.is_none() || id == Some(next),
            "conflicting activity identifiers"
        );
        id = Some(next);
    }
    id.context("missing activity identifier")
}

pub(crate) fn execution(item: &Value) -> Result<(&str, &str)> {
    Ok((
        identifier(
            item,
            &[
                "/execution/workflowId",
                "/activityId",
                "/activity_id",
                "/workflow_id",
                "/job_id",
                "/id",
            ],
        )?,
        identifier(item, &["/execution/runId", "/runId", "/run_id"])?,
    ))
}

pub(crate) fn status(item: &Value) -> &str {
    field(item, &["/status", "/state"]).unwrap_or_default()
}

/// Active means non-terminal. It never attests to current GPU execution.
pub(crate) fn lifecycle(raw: &str) -> (&'static str, bool) {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.strip_prefix("activity_task_state_").unwrap_or(&lower) {
        "scheduled" | "queued" | "pending" => ("Queued", true),
        "running" | "started" | "active" => ("Running", true),
        "paused" => ("Paused", true),
        "stalled" => ("Stalled", true),
        "completed" | "complete" | "succeeded" | "done" => ("Completed", false),
        "failed" | "error" => ("Failed", false),
        "canceled" | "cancelled" => ("Canceled", false),
        "timed_out" | "timedout" => ("TimedOut", false),
        "stopped" => ("Stopped", false),
        _ => ("Unknown", true),
    }
}

pub(crate) fn validate_scope(row: &Value, namespace: &str) -> Result<()> {
    for key in ["namespace", "workflow_namespace"] {
        if let Some(value) = row.get(key).filter(|v| !v.is_null()) {
            ensure!(
                value.as_str() == Some(namespace),
                "workflow namespace mismatch"
            );
        }
    }
    Ok(())
}

pub(crate) fn verify_execution(row: &Value, namespace: &str, job: &str, run: &str) -> Result<()> {
    validate_scope(row, namespace)?;
    ensure!(
        execution(row)? == (job, run),
        "unexpected workflow execution"
    );
    Ok(())
}

pub(crate) fn verify_status(row: &Value) -> Result<()> {
    ensure!(!status(row).is_empty(), "missing activity status");
    if let (Some(a), Some(b)) = (field(row, &["/status"]), field(row, &["/state"])) {
        ensure!(
            a == b || (lifecycle(a).0 != "Unknown" && lifecycle(a) == lifecycle(b)),
            "conflicting activity status"
        );
    }
    Ok(())
}

pub(crate) fn queue_target(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    let target = ["queue:", "hanzod:", "gpu:"]
        .iter()
        .find_map(|p| raw.strip_prefix(p))
        .unwrap_or(raw);
    let target = target.strip_suffix(".hanzod.run").unwrap_or(target);
    let target = match target.rsplit_once('.') {
        Some((host, "low" | "normal" | "high" | "p0" | "p1" | "p2" | "p3" | "p4")) => host,
        _ => target,
    };
    if !target
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    match target.to_ascii_lowercase().as_str() {
        "" | "any" | "gpu" | "gpu-jobs" | "runs" | "default" => None,
        _ => Some(target),
    }
}

pub(crate) fn job_kind(row: &Value) -> Option<&str> {
    field(row, &["/type/name", "/activityType/name", "/type"])
}

fn parse_window(mut s: &str) -> Option<chrono::Duration> {
    let mut total = 0u64;
    while !s.is_empty() {
        let i = s.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (n, rest) = s.split_at(i);
        let (unit, scale) = [
            ("h", 3_600_000_000_000u64),
            ("ms", 1_000_000),
            ("m", 60_000_000_000),
            ("s", 1_000_000_000),
            ("us", 1_000),
            ("µs", 1_000),
            ("ns", 1),
        ]
        .into_iter()
        .find(|(u, _)| rest.starts_with(u))?;
        let (whole, frac) = n.split_once('.').unwrap_or((n, ""));
        let whole = whole.parse::<u64>().ok()?.checked_mul(scale)?;
        let partial = if frac.is_empty() {
            0
        } else {
            frac.parse::<u64>().ok()?.checked_mul(scale)?
                / 10u64.checked_pow(frac.len().try_into().ok()?)?
        };
        total = total.checked_add(whole)?.checked_add(partial)?;
        s = &rest[unit.len()..];
    }
    (total > 0).then_some(chrono::Duration::nanoseconds(total.try_into().ok()?))
}

/// A fresh heartbeat indicates liveness only. The control plane supplies
/// separately attested worker identity and research attribution.
pub(crate) fn heartbeat(row: &Value, now: chrono::DateTime<chrono::Utc>) -> &'static str {
    match lifecycle(status(row)) {
        (_, false) => return "terminal",
        ("Queued" | "Paused", _) => return "waiting",
        ("Stalled", _) => return "expired",
        ("Running", _) => {}
        _ => return "unknown",
    }
    let lease = field(row, &["/leaseExpiry", "/lease_expiry"]);
    if let Some(lease) = lease {
        let Ok(exp) = chrono::DateTime::parse_from_rfc3339(lease) else {
            return "unknown";
        };
        if exp <= now {
            return "expired";
        }
    }
    let Some(beat) = field(
        row,
        &[
            "/lastHeartbeatTime",
            "/last_heartbeat_time",
            "/lastHeartbeat",
        ],
    ) else {
        return "missing";
    };
    let Ok(beat) = chrono::DateTime::parse_from_rfc3339(beat) else {
        return "unknown";
    };
    if beat > now {
        return "unknown";
    }
    if let Some(raw) = field(row, &["/heartbeatTimeout", "/heartbeat_timeout"]) {
        let Some(window) = parse_window(raw) else {
            return "unknown";
        };
        if now.signed_duration_since(beat) >= window {
            return "stale";
        }
    } else if lease.is_none() {
        return "unknown";
    }
    "fresh"
}

/// Canonicalize compatibility names only after validating the execution.
pub(crate) fn normalize(mut row: Value, ns: &str) -> Result<Value> {
    validate_scope(&row, ns)?;
    verify_status(&row)?;
    let (job, run) = execution(&row)?;
    let (job, run, st) = (job.to_string(), run.to_string(), status(&row).to_string());
    let beat = heartbeat(&row, chrono::Utc::now());
    let obj = row.as_object_mut().context("invalid activity row")?;
    obj.remove("leaseToken");
    obj.remove("lease_token");
    for name in ["id", "activityId", "activity_id"] {
        obj.insert(name.into(), Value::String(job.clone()));
    }
    for name in ["runId", "run_id"] {
        obj.insert(name.into(), Value::String(run.clone()));
    }
    obj.insert("workflow_namespace".into(), Value::String(ns.to_owned()));
    obj.insert("status".into(), Value::String(st));
    obj.insert("heartbeat_state".into(), Value::String(beat.to_owned()));
    Ok(row)
}

/// One selected namespace, job and run. Never guess a run from a job ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Execution {
    pub(crate) namespace: String,
    pub(crate) job: String,
    pub(crate) run: String,
}

impl Execution {
    pub(crate) fn select(
        found: &mut Option<Self>,
        row: &Value,
        ns: &str,
        job: &str,
        run: Option<&str>,
    ) -> Result<()> {
        let (activity_id, run_id) = execution(row)?;
        if activity_id != job || run.is_some_and(|r| r != run_id) {
            return Ok(());
        }
        ensure!(found.is_none(),"ambiguous activity. Specify a physical --namespace and exact --run-id with hanzo science jobs");
        *found = Some(Self {
            namespace: ns.into(),
            job: job.into(),
            run: run_id.into(),
        });
        Ok(())
    }
}

pub(crate) fn matches_target(queue: &str, target: &str) -> bool {
    let clean = target.trim();
    clean.is_empty()
        || clean.eq_ignore_ascii_case("any")
        || queue == clean
        || queue_target(queue).is_some_and(|q| Some(q) == queue_target(clean))
}

/// Hold only the requested newest rows as both indices are scanned.
/// Missing or tied times keep the server's stable scan order.
pub(crate) struct Selection {
    limit: usize,
    total: usize,
    rows: std::collections::BTreeMap<
        (
            Option<chrono::DateTime<chrono::FixedOffset>>,
            std::cmp::Reverse<usize>,
        ),
        Value,
    >,
}

impl Selection {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            total: 0,
            rows: Default::default(),
        }
    }
    pub(crate) fn push(&mut self, row: Value) {
        let time = field(&row, &["/startTime", "/start_time", "/createdAt"])
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        self.rows.insert((time, std::cmp::Reverse(self.total)), row);
        self.total += 1;
        if self.rows.len() > self.limit {
            self.rows.pop_first();
        }
    }
    pub(crate) fn finish(self) -> (usize, Vec<Value>) {
        (self.total, self.rows.into_values().rev().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scoped_queue_reads_and_exact_execution_selection() -> Result<()> {
        assert_eq!(read_namespaces("runs"), ["gpu-jobs", "gpu"]);
        assert_eq!(read_namespaces(""), ["gpu-jobs", "gpu"]);
        for ns in ["gpu", "gpu-jobs", "custom"] {
            assert_eq!(read_namespaces(ns), [ns]);
        }
        let mut scan = ActivityPages::default();
        for index in 0..2 {
            let rows: Vec<_> = (0..100)
                .map(|i| json!({"id":format!("job-{index}-{i}"),"runId":"1","status":"done"}))
                .collect();
            assert!(scan
                .accept(json!({"activities":rows,"nextCursor":index.to_string()}))?
                .iter()
                .all(|r| !lifecycle(status(r)).1));
        }
        let mut found = None;
        let row = json!({"execution":{"workflowId":"a","runId":"b"},"status":"ACTIVITY_TASK_STATE_SCHEDULED"});
        for item in scan.accept(json!({"activities":[row]}))? {
            Execution::select(&mut found, &item, "gpu-jobs", "a", None)?;
        }
        assert_eq!(found.as_ref().unwrap().run, "b");
        assert!(Execution::select(&mut found, &row, "gpu", "a", None).is_err());
        assert!(verify_execution(&row, "gpu-jobs", "a", "a").is_err());
        assert!(validate_scope(&json!({"namespace":"gpu"}), "gpu-jobs").is_err());
        assert!(execution(&json!({"id":"x","activityId":"y","runId":"a"})).is_err());
        assert!(execution(&json!({"id":"x"})).is_err());
        assert!(verify_status(&json!({"status":"running","state":"completed"})).is_err());
        Ok(())
    }

    #[test]
    fn waiting_stale_and_fresh_reports_are_distinct() {
        let time = chrono::DateTime::parse_from_rfc3339("2026-12-27T00:01:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut row = json!({"status":"queued"});
        assert_eq!(heartbeat(&row, time), "waiting");
        row["status"] = json!("ACTIVITY_TASK_STATE_RUNNING");
        assert_eq!(heartbeat(&row, time), "missing");
        row["lastHeartbeatTime"] = json!("2026-12-27T00:00:00Z");
        assert_eq!(heartbeat(&row, time), "unknown");
        row["heartbeatTimeout"] = json!("1m0s");
        assert_eq!(heartbeat(&row, time), "stale");
        row["heartbeatTimeout"] = json!("1m0.5s");
        assert_eq!(heartbeat(&row, time), "fresh");
        row["leaseExpiry"] = json!("2026-12-27T00:01:00Z");
        assert_eq!(heartbeat(&row, time), "expired");
        for st in [
            "completed",
            "succeeded",
            "done",
            "error",
            "canceled",
            "timed_out",
        ] {
            row["status"] = json!(st);
            assert_eq!(heartbeat(&row, time), "terminal");
        }
    }

    #[test]
    fn bounded_results_keep_newest_and_count_all_matches() {
        let mut selected = Selection::new(1);
        for hour in [10, 12, 11] {
            selected.push(json!({"id":hour,"startTime":format!("2026-12-27T{hour}:00:00Z")}));
        }
        let (total, rows) = selected.finish();
        assert_eq!(total, 3);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], 12);
        assert!(matches_target("queue:worker-3.p2", "worker-3"));
        assert!(matches_target("gpu:worker-3.low", "worker-3"));
        assert!(!matches_target("queue:worker-30.p2", "worker-3"));
        assert_eq!(queue_target("gpu.high"), None);
        assert_eq!(queue_target("check queue"), None);
    }

    #[test]
    fn filtered_pages_and_opaque_cursors() -> Result<()> {
        let mut scan = ActivityPages::default();
        assert!(!scan.has_more());
        let cursor = "job|r+%&= 1";
        let page = json!({"activities":null, "nextCursor":cursor});
        assert!(scan.accept(page.clone())?.is_empty());
        assert_eq!(scan.query()?[1], format!("cursor={cursor}"));
        assert!(scan.has_more());
        assert!(scan.accept(page).is_err());
        Ok(())
    }

    #[test]
    fn reject_incomplete_or_duplicate_evidence() -> Result<()> {
        let mut scan = ActivityPages::default();
        let row = json!({"execution":{"workflowId":"j","runId":"r"},"status":"ACTIVITY_TASK_STATE_SCHEDULED"});
        let second =
            json!({"activityId":"j","runId":"second","status":"ACTIVITY_TASK_STATE_FAILED"});
        assert_eq!(scan.accept(json!({"activities":[row,second]}))?.len(), 2);
        assert!(!scan.has_more());
        assert!(scan.accept(json!({"activities":[row]})).is_err());
        for malformed in [
            json!({}),
            json!({"activities":"unavailable"}),
            json!({"activities":[{}]}),
            json!({"activities":[],"nextCursor":1}),
        ] {
            assert!(ActivityPages::default().accept(malformed).is_err());
        }
        Ok(())
    }
}
