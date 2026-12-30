//! An explicit key names one attempt in a workflow namespace, queue and activity type.
//! Only the Tasks "activity not found" response establishes absence at an exact slot.
use super::{activity_state, compute_dedup_key, is_terminal_activity, normalize_job_row};
use crate::commands::product::http_status_error;
use crate::runtime::jobs::{
    workflow_activities_path, workflow_activity_path, workflow_namespace, DEFAULT_FLOW_NAMESPACE,
    DEFAULT_WORKFLOW_NAMESPACE,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{Map, Value};

pub(super) fn key_namespace(ns: &str) -> &str {
    if workflow_namespace(ns) == DEFAULT_WORKFLOW_NAMESPACE {
        DEFAULT_FLOW_NAMESPACE
    } else {
        ns
    }
}

fn absent(err: &anyhow::Error, path: &str) -> bool {
    http_status_error(err).is_some_and(|status| {
        status.status == 404 && status.path == path && status.detail == "activity not found"
    })
}

pub(super) fn reason(row: &Value) -> &'static str {
    if activity_state(row) == "ACTIVITY_TASK_STATE_COMPLETED" {
        "reused_completed_idempotent_result"
    } else if is_terminal_activity(row) {
        "reused_terminal_idempotent_activity"
    } else {
        "attached_to_inflight_activity"
    }
}

fn required<'a>(row: &'a Value, paths: &[&str]) -> Result<&'a str> {
    let mut fields = paths.iter().filter_map(|p| row.pointer(p));
    let value = fields.next().context("missing prior activity field")?;
    ensure!(
        fields.all(|v| v == value),
        "conflicting prior activity fields"
    );
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("empty prior activity field")
}

fn execution(row: &Value) -> Result<(&str, &str)> {
    let id = required(
        row,
        &[
            "/execution/workflowId",
            "/activityId",
            "/id",
            "/activity_id",
        ],
    )?;
    let run = required(row, &["/execution/runId", "/runId", "/run_id"])?;
    Ok((id, run))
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
        "unknown prior activity status"
    );
    ensure!(
        row["attempt"].as_u64().is_some_and(|n| n > 0),
        "unknown prior activity attempt"
    );
    Ok(())
}

pub(super) fn checked_status(raw: &Value, ns: &str, activity: &str, run: &str) -> Result<Value> {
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
    let mut row = normalize_job_row(raw).context("invalid workflow activity")?;
    row["state"] = row["status"].clone();
    Ok(row)
}

type Execution = (String, String);

struct Lookup<'a> {
    ns: &'a str,
    queue: &'a str,
    kind: &'a str,
    key: Option<&'a str>,
    primary: &'a str,
    alternate: Option<String>,
    listed: std::collections::HashMap<Execution, Value>,
    cursors: std::collections::HashSet<String>,
}

fn same_attempt(left: &Value, right: &Value) -> bool {
    left["id"] == right["id"]
        && left["runId"] == right["runId"]
        && left["attempt"] == right["attempt"]
        && activity_state(left) == activity_state(right)
        && left["input"] == right["input"]
        && left["scheduleToCloseTimeout"] == right["scheduleToCloseTimeout"]
}

fn slot(digest: &str, explicit: bool) -> String {
    let prefix = if explicit { "idem" } else { "job" };
    format!("{prefix}-{}", &digest[..16])
}

fn retry_of(id: &str, base: &str, suffix: &str) -> bool {
    id == base
        || id
            .strip_prefix(base)
            .and_then(|s| s.strip_prefix(suffix))
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|n| n >= 2)
}

struct Plan {
    slot: String,
    checks: Vec<Execution>,
    prior: Option<Execution>,
}

impl<'a> Lookup<'a> {
    fn new(
        ns: &'a str,
        queue: &'a str,
        kind: &'a str,
        key: Option<&'a str>,
        primary: &'a str,
    ) -> Self {
        // Old explicit keys hashed the caller's spelling before the runtime
        // resolved the namespace. Both slots must agree with the same listing.
        let alternate = key
            .filter(|_| workflow_namespace(ns) == DEFAULT_WORKFLOW_NAMESPACE)
            .map(|key| {
                compute_dedup_key(
                    DEFAULT_WORKFLOW_NAMESPACE,
                    queue,
                    kind,
                    &Map::new(),
                    Some(key),
                )
            });
        Self {
            ns,
            queue,
            kind,
            key,
            primary,
            alternate,
            listed: Default::default(),
            cursors: Default::default(),
        }
    }

    // Hash the original request. Stored inputs may also carry server stamps.
    fn with_legacy_input(mut self, input: &Map<String, Value>) -> Self {
        if self.key.is_none() && workflow_namespace(self.ns) == DEFAULT_WORKFLOW_NAMESPACE {
            self.alternate = Some(compute_dedup_key(
                DEFAULT_WORKFLOW_NAMESPACE,
                self.queue,
                self.kind,
                input,
                None,
            ));
        }
        self
    }

    fn matching(&self, row: &Value) -> Result<Option<Value>> {
        let (id, run) = execution(row)?;
        let queue = required(row, &["/taskQueue", "/task_queue"])?;
        let kind = if row["type"].is_string() {
            required(row, &["/type", "/activityType/name"])?
        } else {
            required(row, &["/type/name", "/activityType/name"])?
        };
        let input = &row["input"];
        let digest = input
            .get("_dedup_key")
            .map(|_| required(input, &["/_dedup_key"]))
            .transpose()?;
        let explicit = self.key.is_some();
        let suffix = if explicit { "-r" } else { "-g" };
        for expected in [Some(self.primary), self.alternate.as_deref()]
            .into_iter()
            .flatten()
        {
            if retry_of(id, &slot(expected, explicit), suffix) {
                ensure!(
                    id == run && digest == Some(expected),
                    "activity conflicts with its deterministic slot"
                );
            }
        }

        let keyed =
            digest.is_some_and(|d| d == self.primary || Some(d) == self.alternate.as_deref());
        if queue != self.queue || kind != self.kind {
            ensure!(!keyed, "prior activity scope disagrees with request");
            return Ok(None);
        }
        let payload = input
            .as_object()
            .context("cannot reconcile prior activity input")?;
        if let Some(key) = self.key {
            let declared = input
                .get("idempotency_key")
                .map(|_| required(input, &["/idempotency_key"]))
                .transpose()?;
            if !keyed && declared != Some(key) {
                return Ok(None);
            }
            ensure!(
                declared.is_none_or(|s| s == key) && (keyed || digest.is_none()),
                "conflicting prior activity key"
            );
        } else if !keyed
            && compute_dedup_key(key_namespace(self.ns), queue, kind, payload, None) != self.primary
        {
            return Ok(None);
        }
        validate_state(row)?;
        Ok(Some(
            normalize_job_row(row).context("invalid prior activity")?,
        ))
    }

    fn page<'p>(&mut self, page: &'p Value) -> Result<&'p str> {
        let rows = page["activities"]
            .as_array()
            .context("missing workflow activity list")?;
        ensure!(rows.len() <= 100, "oversized workflow activity page");
        for raw in rows {
            let Some(row) = self.matching(raw)? else {
                continue;
            };
            let id = required(&row, &["/id"])?.to_owned();
            let run = required(&row, &["/runId"])?.to_owned();
            let entry = self.listed.entry((id, run));
            match entry {
                std::collections::hash_map::Entry::Occupied(old) => ensure!(
                    same_attempt(old.get(), &row),
                    "conflicting activity attempts in listing"
                ),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(row);
                }
            }
        }
        let cursor = page["nextCursor"]
            .as_str()
            .context("missing workflow activity cursor")?;
        ensure!(
            cursor.is_empty()
                || (!cursor.trim().is_empty() && self.cursors.insert(cursor.to_owned())),
            "invalid or repeated workflow activity cursor"
        );
        Ok(cursor)
    }

    fn plan(&self) -> Result<Plan> {
        let explicit = self.key.is_some();
        let mut matches = self
            .listed
            .iter()
            .filter(|(_, r)| explicit || !is_terminal_activity(r));
        let prior = matches.next().map(|(id, _)| id.clone());
        ensure!(
            matches.next().is_none(),
            "multiple prior activities for this key, reconcile their IDs before dispatch"
        );
        let base = slot(self.primary, explicit);
        let mut checks = Vec::new();
        let mut next = base.clone();
        if explicit {
            checks.push((base.clone(), base));
            if let Some(digest) = self.alternate.as_deref() {
                let other = slot(digest, true);
                checks.push((other.clone(), other));
            }
        } else {
            // Implicit keys reuse inflight work but can start a new generation
            // after terminal jobs. Check the occupied prefix and first gap for
            // both spellings. Only the canonical namespace supplies a new ID.
            for digest in self.alternate.as_deref().into_iter().chain([self.primary]) {
                let base = slot(digest, false);
                for n in 1..=super::MAX_IDEMPOTENT_SLOTS {
                    next = if n == 1 {
                        base.clone()
                    } else {
                        format!("{base}-g{n}")
                    };
                    let identity = (next.clone(), next.clone());
                    checks.push(identity.clone());
                    if !self.listed.get(&identity).is_some_and(is_terminal_activity) {
                        break;
                    }
                    ensure!(
                        n < super::MAX_IDEMPOTENT_SLOTS || prior.is_some(),
                        "implicit slots exhausted, reconcile existing jobs"
                    );
                }
            }
        }
        if let Some(execution) = prior.as_ref() {
            if !checks.contains(execution) {
                checks.push(execution.clone());
            }
        }
        Ok(Plan {
            slot: next,
            checks,
            prior,
        })
    }

    fn reconcile(&self, execution: &Execution, response: Result<Value>) -> Result<Option<Value>> {
        let path = workflow_activity_path(self.ns, &execution.0, &execution.1);
        let listed = self.listed.get(execution);
        match response {
            Err(err) if absent(&err, &path) && listed.is_none() => Ok(None),
            Err(err) => Err(err.context("prior activity unresolved, dispatch stopped")),
            Ok(raw) => {
                let expected = listed
                    .context("activity present but missing from listing, dispatch stopped")?;
                let row = self
                    .matching(&raw)?
                    .context("prior activity scope changed")?;
                ensure!(
                    same_attempt(expected, &row),
                    "prior activity changed, reconcile before dispatch"
                );
                Ok(Some(row))
            }
        }
    }
}

// StartActivityWithOptions returns an activity in both the created and
// request-ID replay cases. The response carries no creation bit. A scheduled
// attempt 1, an advanced state, or different prior inputs cannot resolve that.
pub(super) fn acknowledge(
    raw: &Value,
    ns: &str,
    queue: &str,
    kind: &str,
    key: Option<&str>,
    digest: &str,
    requested: (&str, &str),
) -> Result<Map<String, Value>> {
    let lookup = Lookup::new(ns, queue, kind, key, digest);
    let row = lookup
        .matching(raw)?
        .context("unmatched workflow acknowledgement")?;
    ensure!(
        row["id"] == requested.0
            && row["runId"] == requested.1
            && row["input"]["_dedup_key"] == digest,
        "unconfirmed workflow execution or digest"
    );
    let mut out = row
        .as_object()
        .context("invalid workflow acknowledgement")?
        .clone();
    out.insert("activity_id".into(), Value::from(requested.0));
    out.insert("run_id".into(), Value::from(requested.1));
    out.insert("taskQueue".into(), Value::from(queue));
    out.insert("task_queue".into(), Value::from(queue));
    out.insert("dedup_key".into(), Value::from(digest));
    out.insert("deduplicated".into(), Value::Null);
    out.insert("existing".into(), Value::Null);
    out.remove("dedup_reason");
    let budget = row["input"]
        .get("max_compute_seconds")
        .map(|v| {
            v.as_u64()
                .filter(|s| *s > 0)
                .context("invalid worker budget in workflow acknowledgement")
        })
        .transpose()?;
    out.insert("worker_budget_seconds".into(), serde_json::json!(budget));
    Ok(out)
}

pub(super) async fn prior(
    seam: &super::Seam,
    ns: &str,
    queue: &str,
    kind: &str,
    key: Option<&str>,
    primary: &str,
    input: &Map<String, Value>,
) -> Result<(String, Option<Value>)> {
    let mut lookup = Lookup::new(ns, queue, kind, key, primary).with_legacy_input(input);
    let path = workflow_activities_path(ns);
    let mut query = vec!["pageSize=100".to_string()];
    for _ in 0..50 {
        let page = seam
            .send_json(
                super::Method::GET,
                &path,
                &query,
                None,
                "check prior gpu queue jobs",
            )
            .await?;
        let cursor = lookup.page(&page)?;
        if cursor.is_empty() {
            let plan = lookup.plan()?;
            let mut existing = None;
            for execution in &plan.checks {
                let path = workflow_activity_path(ns, &execution.0, &execution.1);
                let response = seam
                    .send_json(
                        super::Method::GET,
                        &path,
                        &[],
                        None,
                        "check prior gpu queue activity",
                    )
                    .await;
                let prior = lookup.reconcile(execution, response)?;
                if plan.prior.as_ref() == Some(execution) {
                    existing = prior;
                }
            }
            return Ok((plan.slot, existing));
        }
        // IAM filtering may leave an empty page with an opaque continuation.
        query.truncate(1);
        query.push(format!("cursor={}", super::enc(cursor)));
    }
    bail!("prior activity scan incomplete, dispatch stopped")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::product::HttpStatusError;
    use serde_json::json;

    const QUEUE: &str = "runs";
    const KIND: &str = "research.bench";
    const KEY: &str = "eval-gpqa-1";

    fn digest(ns: &str) -> String {
        compute_dedup_key(ns, QUEUE, KIND, &Map::new(), Some(KEY))
    }

    // Reduced Tasks StandaloneActivity fields used by a keyed dispatch.
    fn activity(digest: &str, status: &str) -> Value {
        let id = format!("idem-{}", &digest[..16]);
        json!({
            "execution": {"workflowId": id, "runId": id},
            "type": {"name": KIND}, "taskQueue": QUEUE, "status": status, "attempt": 1,
            "input": {"_dedup_key": digest}
        })
    }

    #[test]
    fn only_a_native_missing_activity_at_the_requested_path_is_absent() {
        let path = workflow_activity_path("runs", "job-1", "run-1");
        for (status, detail, expected) in [
            (404, "activity not found", true),
            (404, "404 page not found", false),
            (404, "not found", false),
            (403, "activity not found", false),
            (405, "activity not found", false),
            (501, "activity not found", false),
            (503, "activity not found", false),
        ] {
            let err = anyhow::Error::new(HttpStatusError {
                path: path.clone(),
                status,
                detail: detail.into(),
                hint: None,
            })
            .context("read prior activity");
            assert_eq!(absent(&err, &path), expected);
            assert!(!absent(
                &err,
                &workflow_activity_path("runs", "job-2", "run-2")
            ));
        }
        assert!(!absent(&anyhow::anyhow!("activity not found"), &path));
    }

    #[test]
    fn aliases_share_a_new_slot_and_prior_disagreement_stops_dispatch() {
        let primary = digest("runs");
        let legacy = digest("gpu-jobs");
        assert_ne!(primary, legacy);
        for ns in ["runs", "gpu-jobs"] {
            assert_eq!(
                workflow_activities_path(ns),
                workflow_activities_path("runs")
            );
            assert_eq!(digest(key_namespace(ns)), primary);
            let mut lookup = Lookup::new(ns, QUEUE, KIND, Some(KEY), &primary);
            assert_eq!(lookup.alternate.as_ref(), Some(&legacy));
            let slot = format!("idem-{}", &legacy[..16]);
            let active = activity(&legacy, "ACTIVITY_TASK_STATE_STARTED");
            lookup
                .page(&json!({"activities":[active],"nextCursor":"a"}))
                .unwrap();
            assert_eq!(lookup.plan().unwrap().prior, Some((slot.clone(), slot)));
            lookup.page(&json!({"activities":[activity(&primary,"ACTIVITY_TASK_STATE_FAILED")],"nextCursor":""})).unwrap();
            assert!(lookup.plan().is_err());
        }
        assert_eq!(key_namespace("custom"), "custom");
        assert!(
            Lookup::new("custom", QUEUE, KIND, Some(KEY), &digest("custom"))
                .alternate
                .is_none()
        );
    }

    #[test]
    fn bound_terminal_attempt_is_reused_even_after_failure() {
        let primary = digest("runs");
        let slot = format!("idem-{}", &primary[..16]);
        for status in super::super::TERMINAL_ACTIVITY_STATES {
            let mut lookup = Lookup::new("runs", QUEUE, KIND, Some(KEY), &primary);
            let original = activity(&primary, status);
            lookup
                .page(&json!({"activities":[original],"nextCursor":""}))
                .unwrap();
            let identity = lookup.plan().unwrap().prior.unwrap();
            let row = lookup.reconcile(&identity, Ok(original)).unwrap().unwrap();
            assert_eq!(row["id"], slot);
            assert_eq!(row["runId"], slot);
            assert_eq!(activity_state(&row), *status);
            assert_eq!(
                reason(&row),
                if *status == "ACTIVITY_TASK_STATE_COMPLETED" {
                    "reused_completed_idempotent_result"
                } else {
                    "reused_terminal_idempotent_activity"
                }
            );
        }
    }

    #[test]
    fn duplicate_display_preserves_prior_status_and_only_its_budget() {
        use super::super::{format_dedup_attachment, DedupAttachmentMeta};
        let primary = digest("runs");
        let mut row = activity(&primary, "ACTIVITY_TASK_STATE_FAILED");
        let meta = DedupAttachmentMeta {
            queue: QUEUE,
            machine_name: "any",
            machine_status: "online",
            dedup_key: &primary,
            dedup_reason: reason(&row),
            client_wait_timeout_seconds: None,
        };
        let attachment = format_dedup_attachment(row.clone(), &meta);
        assert!(attachment["worker_budget_seconds"].is_null());
        assert!(attachment.get("scheduleToCloseTimeout").is_none());
        assert_eq!(attachment["id"], row["execution"]["workflowId"]);
        assert_eq!(attachment["status"], row["status"]);
        assert!(attachment["next_action"]
            .as_str()
            .unwrap()
            .contains("--force-new"));
        row["input"]["max_compute_seconds"] = json!(600);
        row["scheduleToCloseTimeout"] = json!("24h");
        let with_budget = format_dedup_attachment(row, &meta);
        assert_eq!(with_budget["worker_budget_seconds"], 600);
        assert_eq!(with_budget["scheduleToCloseTimeout"], "24h");
    }

    #[test]
    fn filtered_pages_and_legacy_job_ids_retain_the_original_execution() {
        let primary = digest("runs");
        let mut lookup = Lookup::new("runs", QUEUE, KIND, Some(KEY), &primary);
        let page = json!({"activities": [], "nextCursor": "job-1|run-1"});
        assert_eq!(lookup.page(&page).unwrap(), "job-1|run-1");
        let last = json!({"activities": [{
            "activity_id":"job-2", "run_id":"run-2", "type":KIND, "attempt":1,
            "status":"ACTIVITY_TASK_STATE_CANCELED", "taskQueue": QUEUE,
            "input":{"idempotency_key":KEY}
        }], "nextCursor":""});
        assert_eq!(lookup.page(&last).unwrap(), "");
        let identity = lookup.plan().unwrap().prior.unwrap();
        let row = lookup
            .reconcile(&identity, Ok(last["activities"][0].clone()))
            .unwrap()
            .unwrap();
        let row = super::super::format_dedup_attachment(
            row,
            &super::super::DedupAttachmentMeta {
                queue: QUEUE,
                machine_name: "any",
                machine_status: "online",
                dedup_key: &primary,
                dedup_reason: "reused_terminal_idempotent_activity",
                client_wait_timeout_seconds: None,
            },
        );
        assert_eq!(row["run_id"], "run-2");
        assert_eq!(row["activity_id"], "job-2");
        assert_eq!(row["id"], "job-2");
        assert_eq!(row["runId"], "run-2");
        assert_eq!(reason(&row), "reused_terminal_idempotent_activity");
    }

    #[test]
    fn truncated_lists_and_conflicting_or_incomplete_attempts_are_not_absence() {
        let primary = digest("runs");
        let slot = format!("idem-{}", &primary[..16]);
        let mut lookup = Lookup::new("runs", QUEUE, KIND, Some(KEY), &primary);
        for page in [
            json!({}),
            json!({"activities":[]}),
            json!({"activities":[{}],"nextCursor":""}),
            json!({"activities":null,"nextCursor":""}),
            json!({"activities":[],"nextCursor":null}),
        ] {
            assert!(lookup.page(&page).is_err());
        }
        let page = json!({"activities":[], "nextCursor":"job-1|run-1"});
        lookup.page(&page).unwrap();
        assert!(lookup.page(&page).is_err());
        let original = activity(&primary, "ACTIVITY_TASK_STATE_FAILED");
        lookup
            .page(&json!({"activities":[original],"nextCursor":""}))
            .unwrap();
        for path in [
            "/execution/runId",
            "/execution/workflowId",
            "/type/name",
            "/taskQueue",
            "/status",
            "/input/_dedup_key",
        ] {
            let mut row = activity(&primary, "ACTIVITY_TASK_STATE_FAILED");
            *row.pointer_mut(path).unwrap() = json!("mismatch");
            assert!(lookup
                .reconcile(&(slot.clone(), slot.clone()), Ok(row))
                .is_err());
        }
    }
    fn missing(ns: &str, execution: &Execution) -> anyhow::Error {
        HttpStatusError {
            path: workflow_activity_path(ns, &execution.0, &execution.1),
            status: 404,
            detail: "activity not found".into(),
            hint: None,
        }
        .into()
    }

    #[test]
    fn a_later_retry_blocks_even_with_the_exact_base_record() {
        let primary = digest("runs");
        let failed = activity(&primary, "ACTIVITY_TASK_STATE_FAILED");
        for suffix in ["r2", "r3"] {
            let mut lookup = Lookup::new("runs", QUEUE, KIND, Some(KEY), &primary);
            let retry = format!("{}-{suffix}", slot(&primary, true));
            let mut next = activity(&primary, "ACTIVITY_TASK_STATE_STARTED");
            next["execution"] = json!({"workflowId":retry,"runId":retry});
            for page in [
                json!({"activities":[failed],"nextCursor":"one"}),
                json!({"activities":[],"nextCursor":"two"}),
                json!({"activities":[next],"nextCursor":""}),
            ] {
                lookup.page(&page).unwrap();
            }
            assert!(lookup.plan().is_err());
        }
    }

    #[test]
    fn exact_list_and_get_must_agree_on_identity_attempt_status_and_input() {
        let primary = digest("runs");
        let mut lookup = Lookup::new("runs", QUEUE, KIND, Some(KEY), &primary);
        let row = activity(&primary, "ACTIVITY_TASK_STATE_STARTED");
        let slot = slot(&primary, true);
        let identity = (slot.clone(), slot);
        assert!(lookup.reconcile(&identity, Ok(row.clone())).is_err());
        assert!(lookup
            .reconcile(&identity, Err(missing("runs", &identity)))
            .unwrap()
            .is_none());
        lookup
            .page(&json!({"activities":[row,row],"nextCursor":""}))
            .unwrap();
        assert_eq!(lookup.plan().unwrap().prior, Some(identity.clone()));
        assert!(lookup
            .reconcile(&identity, Err(missing("runs", &identity)))
            .is_err());
        assert!(lookup
            .reconcile(&identity, Ok(row.clone()))
            .unwrap()
            .is_some());
        for (field, value) in [
            ("attempt", json!(2)),
            ("attempt", Value::Null),
            ("status", json!("ACTIVITY_TASK_STATE_COMPLETED")),
            ("run_id", json!("another")),
            (
                "input",
                json!({"_dedup_key":primary,"max_compute_seconds":600}),
            ),
        ] {
            let mut other = row.clone();
            other[field] = value;
            assert!(lookup.reconcile(&identity, Ok(other.clone())).is_err());
            assert!(lookup
                .page(&json!({"activities":[other],"nextCursor":""}))
                .is_err());
        }
    }

    #[test]
    fn implicit_jobs_reuse_only_active_attempts_and_require_a_real_empty_slot() {
        let primary = compute_dedup_key("runs", QUEUE, KIND, &Map::new(), None);
        let mut lookup = Lookup::new("runs", QUEUE, KIND, None, &primary);
        let base = slot(&primary, false);
        let mut prior = activity(&primary, "ACTIVITY_TASK_STATE_FAILED");
        prior["execution"] = json!({"workflowId":base,"runId":base});
        lookup
            .page(&json!({"activities":[prior],"nextCursor":"first"}))
            .unwrap();
        lookup
            .page(&json!({"activities":[],"nextCursor":"next"}))
            .unwrap();
        let plan = lookup.plan().unwrap();
        assert!(plan.prior.is_none());
        assert_eq!(plan.slot, format!("{base}-g2"));
        assert!(lookup
            .reconcile(&plan.checks[0], Ok(prior))
            .unwrap()
            .is_some());
        let gap = &plan.checks[1];
        assert!(lookup
            .reconcile(gap, Err(missing("runs", gap)))
            .unwrap()
            .is_none());
        assert!(lookup.reconcile(gap, Err(missing("custom", gap))).is_err());
        let active = json!({"activity_id":"job-2","run_id":"run-2","status":"ACTIVITY_TASK_STATE_STARTED",
            "task_queue":QUEUE,"type":KIND,"input":{},"attempt":1});
        lookup
            .page(&json!({"activities":[active],"nextCursor":""}))
            .unwrap();
        let plan = lookup.plan().unwrap();
        let actual = ("job-2".into(), "run-2".into());
        assert_eq!(plan.prior.as_ref(), Some(&actual));
        assert!(plan.checks.contains(&actual));
        assert!(lookup.reconcile(&actual, Ok(active)).unwrap().is_some());
    }

    #[test]
    fn implicit_namespace_aliases_check_both_digests_and_allocate_only_one_slot() {
        let mut input = Map::new();
        let primary = compute_dedup_key(DEFAULT_FLOW_NAMESPACE, QUEUE, KIND, &input, None);
        let old = compute_dedup_key(DEFAULT_WORKFLOW_NAMESPACE, QUEUE, KIND, &input, None);
        assert_ne!(primary, old);
        input.insert("_dedup_key".into(), json!(primary));
        for ns in [DEFAULT_FLOW_NAMESPACE, DEFAULT_WORKFLOW_NAMESPACE] {
            let canonical = compute_dedup_key(key_namespace(ns), QUEUE, KIND, &input, None);
            assert_eq!(canonical, primary);
            let lookup = Lookup::new(ns, QUEUE, KIND, None, &canonical).with_legacy_input(&input);
            assert_eq!(lookup.alternate.as_ref(), Some(&old));
            let plan = lookup.plan().unwrap();
            assert_eq!(plan.slot, slot(&primary, false));
            assert_eq!(plan.checks.len(), 2);
            for digest in [&old, &primary] {
                let id = slot(digest, false);
                assert!(plan.checks.contains(&(id.clone(), id)));
            }
        }
    }

    #[test]
    fn implicit_slots_reject_scope_and_digest_conflicts() {
        let primary = compute_dedup_key("runs", QUEUE, KIND, &Map::new(), None);
        let base = slot(&primary, false);
        for path in [
            "/execution/runId",
            "/taskQueue",
            "/type/name",
            "/input/_dedup_key",
        ] {
            let mut lookup = Lookup::new("runs", QUEUE, KIND, None, &primary);
            let mut row = activity(&primary, "ACTIVITY_TASK_STATE_STARTED");
            row["execution"] = json!({"workflowId":base,"runId":base});
            *row.pointer_mut(path).unwrap() = json!("other");
            assert!(lookup
                .page(&json!({"activities":[row],"nextCursor":""}))
                .is_err());
        }
    }
    #[test]
    fn acknowledgement_preserves_observed_state_without_claiming_creation_or_replay() {
        let primary = digest("runs");
        let id = slot(&primary, true);
        for status in [
            "ACTIVITY_TASK_STATE_SCHEDULED",
            "ACTIVITY_TASK_STATE_STARTED",
            "ACTIVITY_TASK_STATE_FAILED",
        ] {
            let mut row = activity(&primary, status);
            if status != "ACTIVITY_TASK_STATE_SCHEDULED" {
                row["attempt"] = json!(2);
                row["input"]["max_compute_seconds"] = json!(600);
            }
            let out =
                acknowledge(&row, "runs", QUEUE, KIND, Some(KEY), &primary, (&id, &id)).unwrap();
            assert_eq!(out["status"], status);
            assert_eq!(out["attempt"], row["attempt"]);
            assert_eq!(out["runId"], row["execution"]["runId"]);
            assert_eq!(out["activityId"], row["execution"]["workflowId"]);
            assert_eq!(
                out["worker_budget_seconds"],
                row["input"]["max_compute_seconds"]
            );
            assert!(out["deduplicated"].is_null());
            assert!(out["existing"].is_null());
        }
    }

    #[test]
    fn unknown_or_wrong_acknowledgements_never_produce_a_receipt() {
        let primary = digest("runs");
        let id = slot(&primary, true);
        let check =
            |row: &Value| acknowledge(row, "runs", QUEUE, KIND, Some(KEY), &primary, (&id, &id));
        for row in [
            Value::Null,
            json!({"ok":true}),
            json!({}),
            json!({"error":"activity not found"}),
        ] {
            assert!(check(&row).is_err());
        }
        for path in [
            "/execution/workflowId",
            "/execution/runId",
            "/taskQueue",
            "/type/name",
            "/status",
            "/attempt",
            "/input/_dedup_key",
        ] {
            for value in [Value::Null, json!("other")] {
                let mut row = activity(&primary, "ACTIVITY_TASK_STATE_SCHEDULED");
                *row.pointer_mut(path).unwrap() = value;
                assert!(check(&row).is_err());
            }
        }
        let mut row = activity(&primary, "ACTIVITY_TASK_STATE_SCHEDULED");
        row["attempt"] = json!(0);
        assert!(check(&row).is_err());
        let mut forced = activity(&primary, "ACTIVITY_TASK_STATE_SCHEDULED");
        forced["execution"] = json!({"workflowId":"job-1","runId":"run-1"});
        assert!(check(&forced).is_err());
        assert!(acknowledge(
            &forced,
            "runs",
            QUEUE,
            KIND,
            Some(KEY),
            &primary,
            ("job-1", "run-1")
        )
        .is_ok());
    }

    #[test]
    fn explicit_status_requires_the_exact_execution() {
        let primary = digest(DEFAULT_FLOW_NAMESPACE);
        let mut row = activity(&primary, "ACTIVITY_TASK_STATE_SCHEDULED");
        let id = row["execution"]["workflowId"].as_str().unwrap().to_owned();
        row["execution"]["runId"] = json!("second-execution");
        let check =
            |r: &Value| checked_status(r, DEFAULT_WORKFLOW_NAMESPACE, &id, "second-execution");
        let normalized = check(&row).unwrap();
        assert_eq!(normalized["id"], id);
        assert_eq!(normalized["runId"], "second-execution");
        assert_eq!(normalized["state"], row["status"]);
        for field in ["attempt", "execution", "status"] {
            let mut incomplete = row.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(check(&incomplete).is_err());
        }
        for (field, value) in [
            ("activity_id", "different-activity"),
            ("run_id", "different-run"),
            ("namespace", "different-namespace"),
        ] {
            let mut conflict = row.clone();
            conflict[field] = json!(value);
            assert!(check(&conflict).is_err());
        }
        assert!(checked_status(&row, DEFAULT_FLOW_NAMESPACE, &id, &id).is_err());
    }
}
