//! Validate Tasks activity identities before reading, attaching or controlling work.
use super::workflow_namespace;
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const TERMINAL_ACTIVITY_STATES: &[&str] = &[
    "ACTIVITY_TASK_STATE_COMPLETED",
    "ACTIVITY_TASK_STATE_FAILED",
    "ACTIVITY_TASK_STATE_CANCELED",
    "ACTIVITY_TASK_STATE_TIMED_OUT",
];

pub(crate) fn activity_state(val: &Value) -> &str {
    val.get("status")
        .or_else(|| val.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub(crate) fn is_terminal_activity(val: &Value) -> bool {
    TERMINAL_ACTIVITY_STATES.contains(&activity_state(val))
}

// Both the public and the native transport treat these as path segments.
pub(crate) fn segment(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty()
            && id == id.trim()
            && !matches!(id, "." | "..")
            && !id.contains(['/', '\\'])
            && !id.chars().any(char::is_control),
        "invalid workflow path segment"
    );
    Ok(id)
}

pub(crate) fn required<'a>(row: &'a Value, paths: &[&str]) -> Result<&'a str> {
    let mut fields = paths.iter().filter_map(|p| row.pointer(p));
    let value = fields.next().context("missing activity field")?;
    ensure!(fields.all(|v| v == value), "conflicting activity fields");
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("empty activity field")
}

pub(crate) fn execution(row: &Value) -> Result<(&str, &str)> {
    let id = required(
        row,
        &[
            "/execution/workflowId",
            "/activityId",
            "/id",
            "/activity_id",
            "/workflow_id",
        ],
    )?;
    let run = required(row, &["/execution/runId", "/runId", "/run_id"])?;
    Ok((segment(id)?, segment(run)?))
}

fn validate_state(row: &Value) -> Result<()> {
    let status = required(row, &["/status", "/state"])?;
    ensure!(
        is_terminal_activity(row)
            || matches!(
                status,
                "ACTIVITY_TASK_STATE_SCHEDULED"
                    | "ACTIVITY_TASK_STATE_STARTED"
                    | "ACTIVITY_TASK_STATE_PAUSED"
                    | "ACTIVITY_TASK_STATE_RUNNING"
            ),
        "unknown activity status"
    );
    ensure!(
        row["attempt"].as_u64().is_some_and(|n| n > 0),
        "unknown activity attempt"
    );
    Ok(())
}

pub(super) fn is_lease_field(field: &str) -> bool {
    matches!(
        field,
        "leaseToken" | "lease_token" | "lease_key" | "leaseKey" | "fencing_token" | "fencingToken"
    )
}

fn remove_leases(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !is_lease_field(key));
            for field in map.values_mut() {
                remove_leases(field);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(remove_leases),
        _ => {}
    }
}

pub(crate) fn checked_status(raw: &Value, ns: &str, activity: &str, run: &str) -> Result<Value> {
    ensure!(
        execution(raw)? == (activity, run),
        "the activity response identifies another execution"
    );
    if let Some(namespace) = raw.get("namespace") {
        ensure!(
            namespace.as_str().is_some_and(
                |v| !v.trim().is_empty() && workflow_namespace(v) == workflow_namespace(ns)
            ),
            "the activity response has a different namespace"
        );
    }
    validate_state(raw)?;
    let mut row = raw.clone();
    remove_leases(&mut row);
    row["namespace"] = Value::from(workflow_namespace(ns));
    row["id"] = Value::from(activity);
    row["activityId"] = Value::from(activity);
    row["runId"] = Value::from(run);
    row["status"] = Value::from(activity_state(raw));
    row["state"] = row["status"].clone();
    Ok(row)
}

// Tasks uses the empty string as its end marker. IAM may remove every row on
// an intermediate page, leaving the opaque continuation intact.
#[derive(Default)]
pub(crate) struct Pages {
    cursors: HashSet<String>,
}

pub(crate) const PAGE_LIMIT: usize = 50;

impl Pages {
    pub(crate) fn read<'a>(&mut self, page: &'a Value) -> Result<(&'a [Value], &'a str)> {
        let rows = page["activities"]
            .as_array()
            .context("missing workflow activity list")?;
        ensure!(rows.len() <= 100, "oversized workflow activity page");
        let cursor = page["nextCursor"]
            .as_str()
            .context("missing workflow activity cursor")?;
        ensure!(
            cursor.is_empty()
                || (!cursor.trim().is_empty() && self.cursors.insert(cursor.to_owned())),
            "invalid or repeated workflow activity cursor"
        );
        Ok((rows, cursor))
    }
}

#[derive(Default)]
pub(crate) struct Scan {
    pages: Pages,
    seen: HashSet<(String, String)>,
}

#[derive(PartialEq, Debug)]
pub(crate) enum Step<'a> {
    Next(&'a str),
    Complete,
    Limited,
}

impl Scan {
    pub(crate) fn page<'a>(
        &mut self,
        ns: &str,
        page: &'a Value,
        visit: &mut impl FnMut(Value) -> Result<bool>,
    ) -> Result<Step<'a>> {
        let (rows, next) = self.pages.read(page)?;
        for (index, raw) in rows.iter().enumerate() {
            let (id, run) = execution(raw)?;
            ensure!(
                self.seen.insert((id.to_owned(), run.to_owned())),
                "an activity appeared twice during pagination"
            );
            if !visit(checked_status(raw, ns, id, run)?)? {
                return Ok(if index + 1 == rows.len() && next.is_empty() {
                    Step::Complete
                } else {
                    Step::Limited
                });
            }
        }
        if next.is_empty() {
            return Ok(Step::Complete);
        }
        ensure!(
            self.pages.cursors.len() < PAGE_LIMIT,
            "activity scan incomplete, specify an exact run ID"
        );
        Ok(Step::Next(next))
    }
}

pub(crate) struct Selection<'a> {
    target: &'a str,
    selected: Option<(String, String)>,
    requested_run: Option<&'a str>,
}

impl<'a> Selection<'a> {
    pub(crate) fn new(target: &'a str) -> Result<Self> {
        Ok(Self {
            target: segment(target)?,
            selected: None,
            requested_run: None,
        })
    }
    pub(crate) fn with_run(mut self, requested_run: Option<&'a str>) -> Result<Self> {
        self.requested_run = requested_run.map(segment).transpose()?;
        Ok(self)
    }

    pub(crate) fn visit(&mut self, row: Value) -> Result<bool> {
        let (id, run) = execution(&row)?;
        if id == self.target && self.requested_run.is_none_or(|s| s == run) {
            ensure!(
                self.selected.is_none(),
                "ambiguous workflow execution. Inspect its original namespace and run ID"
            );
            let source = required(&row, &["/namespace"])?;
            self.selected = Some((source.to_owned(), run.to_owned()));
        }
        Ok(true)
    }
    pub(crate) fn finish(self) -> Result<(String, String)> {
        self.selected
            .context("no matching workflow execution was visible")
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Control {
    Cancel,
    Resume,
    Retry,
}

impl Control {
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Resume => "resume",
            Self::Retry => "retry",
        }
    }

    // Tasks changes neither the activity identity nor the queue. A retry is
    // the only control that increments the attempt. Recheck the returned
    // state because a worker can claim the activity before the HTTP reply.
    pub(crate) fn expected_attempt(self, before: &Value) -> Result<u64> {
        validate_state(before)?;
        let allowed = match self {
            Self::Retry => matches!(
                activity_state(before),
                "ACTIVITY_TASK_STATE_FAILED" | "ACTIVITY_TASK_STATE_CANCELED"
            ),
            Self::Resume => activity_state(before) == "ACTIVITY_TASK_STATE_PAUSED",
            Self::Cancel => !is_terminal_activity(before),
        };
        ensure!(allowed, "activity is ineligible for {}", self.action());
        before["attempt"]
            .as_u64()
            .context("missing attempt")?
            .checked_add(u64::from(self == Self::Retry))
            .context("attempt overflow")
    }

    pub(crate) fn confirm(self, ns: &str, before: &Value, raw: &Value) -> Result<Value> {
        let (id, run) = execution(before)?;
        let after = checked_status(raw, ns, id, run)?;
        let expected = self.expected_attempt(before)?;
        ensure!(
            after["attempt"].as_u64() == Some(expected),
            "unconfirmed activity attempt"
        );
        for key in [
            "taskQueue",
            "task_queue",
            "type",
            "activityType",
            "input",
            "priority",
        ] {
            ensure!(
                after.get(key) == before.get(key),
                "activity definition changed during control"
            );
        }
        let ok = match self {
            Self::Cancel => activity_state(&after) == "ACTIVITY_TASK_STATE_CANCELED",
            Self::Resume | Self::Retry => matches!(
                activity_state(&after),
                "ACTIVITY_TASK_STATE_SCHEDULED"
                    | "ACTIVITY_TASK_STATE_STARTED"
                    | "ACTIVITY_TASK_STATE_RUNNING"
                    | "ACTIVITY_TASK_STATE_COMPLETED"
            ),
        };
        ensure!(ok, "requested activity transition unconfirmed");
        Ok(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn transition(status: &str, attempt: u64) -> Value {
        json!({"execution":{"workflowId":"activity","runId":"execution"},
            "attempt":attempt,"status":format!("ACTIVITY_TASK_STATE_{status}"),
            "taskQueue":"queue","type":{"name":"operation"},"input":{"n":3}})
    }

    #[test]
    fn reads_and_controls_do_not_export_lease_fields() {
        let mut before = transition("STARTED", 3);
        before["leaseToken"] = Value::Null;
        before["lease_token"] = json!(17);
        before["info"] = json!([{"lease_token":0,"leaseSeconds":5}]);
        let checked = checked_status(&before, "runs", "activity", "execution").unwrap();
        assert!(checked.get("leaseToken").is_none());
        assert!(checked.get("lease_token").is_none());
        assert_eq!(checked["info"], json!([{"leaseSeconds":5}]));
        assert_eq!(checked["input"], before["input"]);
        let mut after = before.clone();
        after["status"] = json!("ACTIVITY_TASK_STATE_CANCELED");
        let confirmed = Control::Cancel.confirm("runs", &checked, &after).unwrap();
        assert!(confirmed.get("lease_token").is_none());
        assert_eq!(confirmed["info"], checked["info"]);
        assert!(before.get("leaseToken").is_some());
    }

    #[test]
    fn only_valid_transitions_acknowledge_the_original_attempt() {
        for state in [
            "SCHEDULED",
            "STARTED",
            "PAUSED",
            "RUNNING",
            "COMPLETED",
            "FAILED",
            "CANCELED",
            "TIMED_OUT",
        ] {
            for op in [Control::Cancel, Control::Retry, Control::Resume] {
                let src = transition(state, 3);
                let permitted = match op {
                    Control::Retry => matches!(state, "FAILED" | "CANCELED"),
                    Control::Cancel => {
                        matches!(state, "SCHEDULED" | "STARTED" | "PAUSED" | "RUNNING")
                    }
                    Control::Resume => state == "PAUSED",
                };
                assert_eq!(op.expected_attempt(&src).is_ok(), permitted);
                for n in 2..6 {
                    for target in [
                        "SCHEDULED",
                        "STARTED",
                        "COMPLETED",
                        "CANCELED",
                        "FAILED",
                        "PAUSED",
                        "UNKNOWN",
                    ] {
                        let valid = permitted
                            && n == if op == Control::Retry { 4 } else { 3 }
                            && if op == Control::Cancel {
                                target == "CANCELED"
                            } else {
                                matches!(target, "SCHEDULED" | "STARTED" | "COMPLETED")
                            };
                        let result = op.confirm("runs", &src, &transition(target, n));
                        assert_eq!(valid, result.is_ok(), "{state} {op:?} {target} {n}");
                    }
                }
            }
        }
        assert!(Control::Retry
            .expected_attempt(&transition("FAILED", u64::MAX))
            .is_err());
    }

    #[test]
    fn changed_execution_input_or_scope_never_establishes_success() {
        let src = transition("FAILED", 1);
        let dst = transition("SCHEDULED", 2);
        for key in [
            "activityId",
            "id",
            "runId",
            "run_id",
            "workflow_id",
            "activity_id",
            "taskQueue",
            "task_queue",
            "type",
            "activityType",
            "input",
            "namespace",
            "priority",
            "attempt",
            "state",
        ] {
            let mut x = dst.clone();
            x[key] = json!("different");
            assert!(Control::Retry.confirm("runs", &src, &x).is_err(), "{key}");
        }
        for key in ["workflowId", "runId"] {
            let mut x = dst.clone();
            x["execution"][key] = json!("other");
            assert!(Control::Retry.confirm("runs", &src, &x).is_err());
        }
        for id in ["", " ", ".", "..", "a/../b", "a\\b", "a\nb", "run "] {
            assert!(segment(id).is_err());
        }
    }

    #[test]
    fn selection_requires_the_last_page_and_one_run() {
        let mut selection = Selection::new("activity").unwrap();
        let mut scan = Scan::default();
        for n in 1..=11 {
            let key = format!("key {n}|opaque");
            let page = json!({"activities":[],"nextCursor":key});
            assert_eq!(
                scan.page("runs", &page, &mut |r| selection.visit(r))
                    .unwrap(),
                Step::Next(key.as_str())
            );
        }
        let src = transition("SCHEDULED", 1);
        let last = json!({"activities":[src],"nextCursor":""});
        assert_eq!(
            scan.page("runs", &last, &mut |r| selection.visit(r))
                .unwrap(),
            Step::Complete
        );
        assert_eq!(
            selection.finish().unwrap(),
            ("gpu".into(), "execution".into())
        );
        assert!(Selection::new("other").unwrap().finish().is_err());
        let mut another = src.clone();
        another["execution"]["runId"] = json!("other");
        for pair in [vec![src.clone(), another], vec![src.clone(), src.clone()]] {
            let mut sel = Selection::new("activity").unwrap();
            let page = json!({"activities":pair,"nextCursor":""});
            assert!(Scan::default()
                .page("runs", &page, &mut |r| sel.visit(r))
                .is_err());
        }
    }

    #[test]
    fn malformed_or_incomplete_pages_cannot_look_empty() {
        let src = transition("SCHEDULED", 1);
        for page in [
            json!({}),
            json!({"activities":[]}),
            json!({"activities":null,"nextCursor":""}),
            json!({"activities":[],"nextCursor":9}),
            json!({"activities":[{}],"nextCursor":""}),
            json!({"activities":vec![&src;101],"nextCursor":""}),
        ] {
            assert!(Scan::default()
                .page("runs", &page, &mut |_| Ok(true))
                .is_err());
        }
        let mut scan = Scan::default();
        let partial = json!({"activities":[src],"nextCursor":"next"});
        assert_eq!(
            scan.page("runs", &partial, &mut |_| Ok(false)).unwrap(),
            Step::Limited
        );
        assert!(scan.page("runs", &partial, &mut |_| Ok(true)).is_err());
        let mut scan = Scan::default();
        for n in 1..=PAGE_LIMIT {
            let page = json!({"activities":[],"nextCursor":n.to_string()});
            assert_eq!(
                scan.page("runs", &page, &mut |_| Ok(true)).is_ok(),
                n < PAGE_LIMIT
            );
        }
    }
}
