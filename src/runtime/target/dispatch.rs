//! Sanitized workflow identity and creation certainty for user-facing receipts.
use super::sanitize_human_name;
use serde_json::{Map, Value};

fn identity<'a>(raw: &'a Value, paths: &[&str]) -> Option<&'a str> {
    let mut fields = paths.iter().filter_map(|p| raw.pointer(p));
    let id = fields.next()?.as_str()?;
    (fields.all(|other| other == id)
        && !id.chars().any(char::is_control)
        && sanitize_human_name(id).is_some())
    .then_some(id)
}

pub(super) fn fields(raw: &Value) -> (String, String, Option<Value>) {
    // The top-level run_id is the workflow lookup ID persisted for --last.
    // A distinct execution run ID must survive alongside it.
    let activity = identity(
        raw,
        &[
            "/execution/workflowId",
            "/activityId",
            "/activity_id",
            "/id",
        ],
    );
    let run = identity(raw, &["/execution/runId", "/runId", "/run_id"]);
    let lookup = activity.or(run).unwrap_or_default().to_owned();
    let status = raw
        .get("status")
        .or_else(|| raw.get("state"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("unknown")
        .to_owned();
    let mut details = Map::new();
    if let (Some(a), Some(r)) = (activity, run) {
        if a != r {
            details.insert("activity_id".into(), Value::from(a));
            details.insert("run_id".into(), Value::from(r));
        }
    }
    for key in ["deduplicated", "existing"] {
        if let Some(value) = raw.get(key) {
            details.insert(
                key.into(),
                value.as_bool().map(Value::from).unwrap_or(Value::Null),
            );
        }
    }
    for key in ["attempt", "worker_budget_seconds"] {
        if let Some(value) = raw.get(key) {
            details.insert(
                key.into(),
                value
                    .as_u64()
                    .filter(|n| *n > 0)
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
        }
    }
    (
        lookup,
        status,
        (!details.is_empty()).then_some(Value::Object(details)),
    )
}

pub(super) fn label(lookup: &str, details: Option<&Value>) -> String {
    let mut label = match details
        .and_then(|d| d.get("run_id"))
        .and_then(Value::as_str)
    {
        Some(run) if run != lookup => format!("Activity {lookup} run={run}"),
        _ if lookup.is_empty() => "Run unknown".to_owned(),
        _ => format!("Run {lookup}"),
    };
    if let Some(value) = details.and_then(|d| d.get("deduplicated")) {
        label.push_str(match value.as_bool() {
            Some(true) => " deduplicated=true",
            Some(false) => " deduplicated=false",
            None => " deduplicated=unknown",
        });
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn distinct_workflow_and_execution_remain_visible_without_private_fields() {
        let (lookup, status, details) = fields(&json!({
            "execution":{"workflowId":"job-1","runId":"run-1"},
            "status":"ACTIVITY_TASK_STATE_SCHEDULED","attempt":1,"worker_budget_seconds":600,
            "namespace":"gpu","deduplicated":null,"existing":null,"taskQueue":"gpu","input":{}
        }));
        assert_eq!(lookup, "job-1");
        assert_eq!(status, "ACTIVITY_TASK_STATE_SCHEDULED");
        assert_eq!(
            details,
            Some(json!({
                "activity_id":"job-1","run_id":"run-1","attempt":1,
                "worker_budget_seconds":600,"deduplicated":null,"existing":null
            }))
        );
        assert_eq!(
            label(&lookup, details.as_ref()),
            "Activity job-1 run=run-1 deduplicated=unknown"
        );
    }

    #[test]
    fn confirmed_attachment_and_unknown_are_distinct() {
        let (id, _, details) = fields(
            &json!({"activity_id":"job-1","run_id":"run-1","deduplicated":true,"existing":true}),
        );
        assert_eq!(
            label(&id, details.as_ref()),
            "Activity job-1 run=run-1 deduplicated=true"
        );
        let (id, status, details) = fields(&json!({"id":"run-123","status":"queued"}));
        assert_eq!(label(&id, details.as_ref()), "Run run-123");
        assert_eq!(status, "queued");
        let (id, status, details) = fields(&json!({"id":"dev_hidden","run_id":"queue:hidden"}));
        assert_eq!(label(&id, details.as_ref()), "Run unknown");
        assert_eq!(status, "unknown");
    }
}
