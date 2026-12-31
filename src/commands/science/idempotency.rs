//! An explicit key names one attempt in a workflow namespace, queue and activity type.
//! Only the Tasks "activity not found" response establishes absence at an exact slot.
use super::{activity_state, compute_dedup_key, is_terminal_activity};
use crate::commands::product::http_status_error;
use crate::runtime::jobs::activity::{checked_status, execution, required, Pages, PAGE_LIMIT};
use crate::runtime::jobs::{
    workflow_activities_path, workflow_activity_path, workflow_namespace, workflow_read_namespaces,
    DEFAULT_FLOW_NAMESPACE, DEFAULT_WORKFLOW_NAMESPACE, LEGACY_GPU_NAMESPACE,
};
use anyhow::{ensure, Context, Result};
use futures_util::{stream, StreamExt};
use serde_json::{Map, Value};

pub(super) fn key_namespace(ns: &str) -> &str {
    if matches!(
        workflow_namespace(ns),
        DEFAULT_WORKFLOW_NAMESPACE | LEGACY_GPU_NAMESPACE
    ) {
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

pub(crate) fn activity_kind(row: &Value) -> Result<&str> {
    if row["type"].is_string() {
        required(row, &["/type", "/activityType/name"])
    } else {
        required(row, &["/type/name", "/activityType/name"])
    }
}

fn hex_id(raw: &str, length: usize) -> bool {
    raw.len() == length
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn science_id(id: &str) -> bool {
    id.strip_prefix("science-")
        .is_some_and(|suffix| hex_id(suffix, 64))
}

fn forced(logical: &str, digest: &str) -> bool {
    logical
        .strip_prefix("job-")
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(time, suffix)| {
            !time.is_empty()
                && time.bytes().all(|b| b.is_ascii_digit())
                && digest.get(..12) == Some(suffix)
        })
}

fn generation(logical: &str, digest: &str, explicit: bool) -> bool {
    let base = slot(digest, explicit);
    logical == base
        || (!explicit
            && logical
                .strip_prefix(&base)
                .and_then(|s| s.strip_prefix("-g"))
                .and_then(|s| s.parse::<usize>().ok())
                .is_some_and(|n| {
                    (2..=super::MAX_IDEMPOTENT_SLOTS).contains(&n)
                        && logical == format!("{base}-g{n}")
                }))
}

// The enclosing workflow owns these fields. Compare the complete readback
// before removing them from the caller's receipt.
fn strip_dispatch_metadata(input: &mut Map<String, Value>) {
    for key in ["_submitter", "_stamp", "lease_key", "fencing_token"] {
        input.remove(key);
    }
}

pub(super) fn clear_waiting(row: &mut Value) {
    // Tasks may retain a previous worker's diagnostics after release. Only
    // the scoped Science GET may supply a current dispatch wait reason.
    if let Some(fields) = row.as_object_mut() {
        for k in [
            "waiting",
            "waiting_on",
            "lastBusyReason",
            "last_busy_reason",
        ] {
            fields.remove(k);
        }
    }
}

fn receipt_row(mut row: Value) -> Value {
    clear_waiting(&mut row);
    if row["input"]["kind"] == "command" && row["id"].as_str().is_some_and(science_id) {
        // Placement is known, worker acceptance is a separate observation.
        row["machine"] = row["input"]["target_machine"].clone();
        row["machine_status"] = Value::from("assigned");
        row["science_run_id"] = row["input"]["run_id"].clone();
    }
    if let Some(input) = row.get_mut("input").and_then(Value::as_object_mut) {
        strip_dispatch_metadata(input);
    }
    row
}

// An explicit key intentionally does not hash the payload. Independently
// compare the request after only the documented server transformations.
pub(super) fn check_payload(
    raw: &Value,
    requested: &Map<String, Value>,
    science: bool,
) -> Result<()> {
    let mut worker = raw.as_object().context("missing worker input")?.clone();
    let mut expected = requested.clone();
    strip_dispatch_metadata(&mut worker);
    worker.remove("_dedup_key");
    expected.remove("_dedup_key");
    worker.remove("submitted_at");
    if science {
        for k in ["target_machine", "target", "kind", "project", "run_id"] {
            worker.remove(k);
        }
        ensure!(
            worker
                .remove("runtime_class")
                .as_ref()
                .and_then(Value::as_str)
                == Some("kvm"),
            "unconfirmed Science runtime class"
        );
        let target = expected.remove("target_machine");
        ensure!(
            target.as_ref().and_then(Value::as_str).unwrap_or("")
                == raw.get("target").and_then(Value::as_str).unwrap_or(""),
            "Science requested target changed"
        );
        expected.remove("by");
        let command = expected
            .remove("command")
            .context("missing requested command")?;
        let command = command
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("empty command")?;
        expected.insert("command".into(), Value::from(command));
        expected
            .entry("max_compute_seconds")
            .or_insert_with(|| Value::from(1800));
        if let Some(index) = expected.get("gpu_index") {
            ensure!(index.as_u64().is_some_and(|n| n <= 63), "invalid GPU index");
        }
        if let Some(floor) = expected.get_mut("min_memory_gb") {
            let n = floor
                .as_f64()
                .filter(|n| *n > 0.0 && *n <= (u64::MAX >> 30) as f64)
                .context("invalid requested memory floor")?;
            *floor = Value::from(n.ceil() as u64);
        }
        if !expected.contains_key("required_backend") {
            let assigned = worker.remove("required_backend");
            ensure!(
                matches!(
                    assigned.as_ref().and_then(Value::as_str),
                    Some("CUDA" | "NVFP4" | "METAL" | "ROCM" | "VULKAN")
                ),
                "unconfirmed assigned GPU backend"
            );
        }
    } else {
        // Earlier Tasks rows could carry the caller's explicit key directly.
        // It was checked, when present, during the prior identity lookup.
        worker.remove("idempotency_key");
    }
    ensure!(
        expected == worker,
        "original command or policy differs. Reconcile the prior execution"
    );
    Ok(())
}

type Execution = (String, String);

// The legacy display string includes the submitting computer. Cloud receives
// structured attribution, so changing CLI hosts must not create another job.
pub(super) fn command_key(
    ns: &str,
    queue: &str,
    kind: &str,
    input: &Map<String, Value>,
    key: Option<&str>,
) -> String {
    if key.is_some() || !input.contains_key("by") {
        return compute_dedup_key(ns, queue, kind, input, key);
    }
    let mut stable = input.clone();
    stable.remove("by");
    compute_dedup_key(ns, queue, kind, &stable, key)
}

struct Lookup<'a> {
    attributed: Option<Map<String, Value>>,
    ns: &'a str,
    queue: &'a str,
    kind: &'a str,
    key: Option<&'a str>,
    primary: &'a str,
    aliases: Vec<String>,
    prior_names: &'a [String],
    prior_digests: Vec<String>,
    listed: std::collections::HashMap<Execution, Value>,
    pages: Pages,
}

fn same_attempt(left: &Value, right: &Value) -> bool {
    left["namespace"] == right["namespace"]
        && left["id"] == right["id"]
        && left["runId"] == right["runId"]
        && required(left, &["/taskQueue", "/task_queue"]).ok()
            == required(right, &["/taskQueue", "/task_queue"]).ok()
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
        let mut lookup = Self {
            ns,
            queue,
            kind,
            key,
            primary,
            attributed: None,
            aliases: Vec::new(),
            prior_names: &[],
            prior_digests: Vec::new(),
            listed: Default::default(),
            pages: Pages::default(),
        };
        if key.is_some() {
            lookup.index_aliases(&Map::new());
        }
        lookup
    }

    // The namespace and the task queue used to be hashed independently.
    // Compare the historic spellings only for shared GPU targets. Never
    // collapse two devices, priorities, controls or activity types.
    fn index_aliases(&mut self, input: &Map<String, Value>) {
        if key_namespace(self.ns) != DEFAULT_FLOW_NAMESPACE {
            return;
        }
        let names = [
            DEFAULT_FLOW_NAMESPACE,
            DEFAULT_WORKFLOW_NAMESPACE,
            LEGACY_GPU_NAMESPACE,
        ];
        let targeted = [self.queue];
        let queues: &[&str] = if names.contains(&self.queue) {
            &names
        } else {
            &targeted
        };
        for namespace in names {
            for queue in queues {
                let digest = compute_dedup_key(namespace, queue, self.kind, input, self.key);
                if digest != self.primary && !self.aliases.contains(&digest) {
                    self.aliases.push(digest);
                }
            }
        }
    }

    fn with_legacy_input(mut self, input: &Map<String, Value>) -> Self {
        if self.key.is_none() {
            self.index_aliases(input);
            if input.contains_key("by") {
                let mut stable = input.clone();
                stable.remove("by");
                self.index_aliases(&stable);
                self.attributed = Some(stable);
            }
        }
        self
    }

    // A current display name is not proof of historical ownership. Check old
    // slots through the normal paginated lookup, but never attach by name.
    fn with_prior_names(mut self, names: &'a [String], input: &Map<String, Value>) -> Self {
        if names.is_empty() {
            return self;
        }
        self.prior_names = names;
        let mut old = if self.key.is_some() {
            Map::new()
        } else {
            input.clone()
        };
        for name in names {
            let queue = format!("gpu:{name}");
            old.insert("target_machine".into(), Value::from(name.as_str()));
            for ns in [
                DEFAULT_FLOW_NAMESPACE,
                DEFAULT_WORKFLOW_NAMESPACE,
                LEGACY_GPU_NAMESPACE,
            ] {
                self.prior_digests
                    .push(compute_dedup_key(ns, &queue, self.kind, &old, self.key));
            }
        }
        self
    }

    fn slots(&self) -> impl Iterator<Item = &str> {
        // plan() allocates only from the last digest, the current primary.
        self.prior_digests
            .iter()
            .map(String::as_str)
            .chain(self.digests())
    }

    fn digests(&self) -> impl Iterator<Item = &str> {
        self.aliases
            .iter()
            .map(String::as_str)
            .chain([self.primary])
    }

    // Science keeps the original placement request separate from its chosen
    // device. Its logical slot is in input.run_id, never the Tasks runId.
    fn science_binding(&self, row: &Value, logical: &str) -> Result<()> {
        let (id, run) = execution(row)?;
        let input = &row["input"];
        let device = required(input, &["/target_machine"])?;
        let actual_queue = required(row, &["/taskQueue", "/task_queue"])?;
        let target = input
            .get("target")
            .map(|t| t.as_str().context("invalid Science target"))
            .transpose()?
            .unwrap_or("");
        // A structurally valid project still requires Science confirmation
        // before it can authorize reuse or advancement to another generation.
        super::managed::worker_project(input)?;
        ensure!(
            workflow_namespace(self.ns) == DEFAULT_WORKFLOW_NAMESPACE
                && id == run
                && science_id(id)
                && input["kind"] == "command"
                && input["run_id"] == logical
                && input["_dedup_key"] == self.primary
                && activity_kind(row)? == self.kind
                && matches!(self.kind, "hanzod.run" | "research.bench"),
            "unconfirmed Science command identity"
        );
        ensure!(
            super::selection::device_id(device)
                && actual_queue.strip_prefix("gpu:") == Some(device)
                && if self.queue == DEFAULT_WORKFLOW_NAMESPACE {
                    target.is_empty() && input.get("gpu_index").is_none()
                } else {
                    self.queue == actual_queue && target == device
                },
            "Science placement differs from the requested target"
        );
        Ok(())
    }

    fn matching(&self, row: &Value) -> Result<Option<Value>> {
        let (id, run) = execution(row)?;
        let queue = required(row, &["/taskQueue", "/task_queue"])?;
        let kind = activity_kind(row)?;
        let input = &row["input"];
        let digest = input
            .get("_dedup_key")
            .map(|_| required(input, &["/_dedup_key"]))
            .transpose()?;
        let explicit = self.key.is_some();
        let suffix = if explicit { "-r" } else { "-g" };
        let logical = input.get("run_id").and_then(Value::as_str);
        let science = id.starts_with("science-") || input["kind"] == "command";
        for expected in self.slots() {
            let base = slot(expected, explicit);
            if retry_of(id, &base, suffix) {
                ensure!(
                    id == run && digest == Some(expected) && !science,
                    "activity conflicts with its deterministic slot"
                );
            }
            if logical.is_some_and(|s| retry_of(s, &base, suffix)) {
                ensure!(
                    science && digest == Some(expected),
                    "activity conflicts with its Science slot"
                );
            }
        }
        let keyed = digest.is_some_and(|d| self.digests().any(|known| known == d));
        let shared = |q: &str| {
            matches!(
                q,
                DEFAULT_FLOW_NAMESPACE | DEFAULT_WORKFLOW_NAMESPACE | LEGACY_GPU_NAMESPACE
            )
        };
        let same_destination = queue == self.queue
            || (key_namespace(self.ns) == DEFAULT_FLOW_NAMESPACE
                && shared(queue)
                && shared(self.queue));
        let named = queue != self.queue
            && queue.strip_prefix("gpu:").is_some_and(|old| {
                self.prior_names
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(old))
                    || queue.eq_ignore_ascii_case(self.queue)
            });
        // An older CLI included a host name in the digest. Do not infer
        // ownership or redispatch while a matching job is still running.
        if !keyed && kind == self.kind && !is_terminal_activity(row) {
            if let Some(stable) = &self.attributed {
                let older = if science {
                    logical.is_some_and(|id| id.starts_with("job-"))
                        && input["kind"] == "command"
                        && check_payload(input, stable, true).is_ok()
                } else {
                    id.starts_with("job-")
                        && (same_destination || named)
                        && input.as_object().is_some_and(|v| {
                            // The digest collapses whitespace even in quoted arguments.
                            // A queue alias alone cannot justify that equivalence.
                            if queue != self.queue && v.get("command") != stable.get("command") {
                                return false;
                            }
                            let mut payload = v.clone();
                            strip_dispatch_metadata(&mut payload);
                            if named {
                                // A legacy pin used the same spelling in both places.
                                // It can block a retry, never establish ownership.
                                let Some(target) = self.queue.strip_prefix("gpu:") else {
                                    return false;
                                };
                                if payload.get("target_machine").and_then(Value::as_str)
                                    != queue.strip_prefix("gpu:")
                                {
                                    return false;
                                }
                                payload.insert("target_machine".into(), Value::from(target));
                            }
                            command_key(key_namespace(self.ns), self.queue, kind, &payload, None)
                                == self.primary
                        })
                };
                ensure!(!older, "matching activity {id} predates portable attribution. Reconcile its original ID");
            }
        }
        if science && keyed {
            if !explicit
                && digest != Some(self.primary)
                && self.attributed.is_some()
                && is_terminal_activity(row)
            {
                return Ok(None);
            }
            let logical = logical.context("missing Science slot")?;
            let digest = digest.context("missing Science digest")?;
            let checked = checked_status(row, self.ns, id, run)?;
            if forced(logical, digest) {
                // --force-new is outside the ordinary generation sequence.
                ensure!(
                    is_terminal_activity(&checked),
                    "matching forced job is in flight. Reconcile its original ID"
                );
                return Ok(None);
            }
            ensure!(
                digest == self.primary && generation(logical, digest, explicit),
                "Science command has an unexpected logical slot"
            );
            self.science_binding(row, logical)?;
            return Ok(Some(checked));
        }

        let historic = digest.is_some_and(|d| self.prior_digests.iter().any(|old| old == d));
        ensure!(
            !historic || (named && kind == self.kind),
            "historical GPU activity scope changed"
        );
        if named && kind == self.kind && !explicit {
            // Compare the same implicit request across a spelling change,
            // including older rows without a stored digest. Terminal implicit
            // jobs remain history and never become the selected execution.
            let mut payload = input
                .as_object()
                .context("missing historical activity input")?
                .clone();
            let id_target = self
                .queue
                .strip_prefix("gpu:")
                .context("missing linked target")?;
            payload.insert("target_machine".into(), Value::from(id_target));
            if historic
                || compute_dedup_key(key_namespace(self.ns), self.queue, kind, &payload, None)
                    == self.primary
            {
                let checked = checked_status(row, self.ns, id, run)?;
                ensure!(
                    is_terminal_activity(&checked),
                    "a matching job used a device name. Reconcile its original ID"
                );
                return Ok(Some(checked));
            }
        }
        if !same_destination || kind != self.kind {
            ensure!(!keyed, "prior activity scope disagrees with request");
            // Older clients chose a device before hashing an unpinned request.
            // Never turn its retry into a second job on the shared queue.
            if let Some(key) = self.key.filter(|_| {
                kind == self.kind
                    && (shared(self.queue) || named)
                    && !shared(queue)
                    && key_namespace(self.ns) == DEFAULT_FLOW_NAMESPACE
            }) {
                let prior_target = historic
                    || input.get("idempotency_key").and_then(Value::as_str) == Some(key)
                    || digest.is_some_and(|d| {
                        [
                            DEFAULT_FLOW_NAMESPACE,
                            DEFAULT_WORKFLOW_NAMESPACE,
                            LEGACY_GPU_NAMESPACE,
                        ]
                        .iter()
                        .any(|namespace| {
                            d == compute_dedup_key(namespace, queue, kind, &Map::new(), Some(key))
                        })
                    });
                ensure!(
                    !prior_target,
                    "this key already names a device job. Reconcile the original target"
                );
            }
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
            && compute_dedup_key(key_namespace(self.ns), self.queue, kind, payload, None)
                != self.primary
        {
            return Ok(None);
        }
        ensure!(!science, "Science command lacks a verified slot");
        Ok(Some(checked_status(row, self.ns, id, run)?))
    }

    fn page<'p>(&mut self, page: &'p Value) -> Result<&'p str> {
        let (rows, cursor) = self.pages.read(page)?;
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
        // A logical slot can have only one occupant, even if one of them
        // uses the pre-cutover physical ID. Verify every occupied Science
        // slot by physical ID as well as checking for a direct Tasks job.
        let mut occupied = std::collections::HashMap::new();
        for (execution, row) in &self.listed {
            let logical = if science_id(&execution.0) {
                checks.push(execution.clone());
                required(row, &["/input/run_id"])?
            } else {
                execution.0.as_str()
            };
            ensure!(
                occupied.insert(logical, row).is_none(),
                "ambiguous logical slot, reconcile existing jobs"
            );
        }
        let mut next = base.clone();
        if explicit {
            checks.push((base.clone(), base));
            for digest in self.aliases.iter().chain(&self.prior_digests) {
                let other = slot(digest, true);
                checks.push((other.clone(), other));
            }
        } else {
            // Implicit keys reuse inflight work but can start a new generation
            // after terminal jobs. Check the occupied prefix and first gap for
            // both spellings. Only the canonical namespace supplies a new ID.
            for digest in self.slots() {
                let base = slot(digest, false);
                for n in 1..=super::MAX_IDEMPOTENT_SLOTS {
                    next = if n == 1 {
                        base.clone()
                    } else {
                        format!("{base}-g{n}")
                    };
                    let identity = (next.clone(), next.clone());
                    checks.push(identity.clone());
                    if !occupied
                        .get(next.as_str())
                        .is_some_and(|row| is_terminal_activity(row))
                    {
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

    fn request_plan(&self, input: &Map<String, Value>) -> Result<Plan> {
        let plan = self.plan()?;
        for (execution, row) in &self.listed {
            let science = science_id(&execution.0);
            if science || plan.prior.as_ref() == Some(execution) {
                check_payload(&row["input"], input, science)?;
            }
        }
        Ok(plan)
    }

    fn reconcile(&self, execution: &Execution, response: Result<Value>) -> Result<Option<Value>> {
        let path = workflow_activity_path(self.ns, &execution.0, &execution.1);
        let listed = self
            .listed
            .get(execution)
            .filter(|row| row["namespace"] == workflow_namespace(self.ns));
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
fn acknowledge(
    raw: &Value,
    ns: &str,
    queue: &str,
    kind: &str,
    key: Option<&str>,
    digest: &str,
    requested: (&str, &str),
) -> Result<Map<String, Value>> {
    let row = if science_id(requested.0) {
        ensure!(
            activity_kind(raw)? == kind,
            "unexpected Science activity type"
        );
        checked_status(raw, ns, requested.0, requested.1)?
    } else {
        Lookup::new(ns, queue, kind, key, digest)
            .matching(raw)?
            .context("unmatched workflow acknowledgement")?
    };
    let row = receipt_row(row);
    ensure!(
        row["id"] == requested.0
            && row["runId"] == requested.1
            && required(&row, &["/taskQueue", "/task_queue"])? == queue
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

// POST confirms submission only by naming the job. The IAM-scoped Tasks
// readback must independently carry this exact request and execution.
fn science_receipt(
    raw: &Value,
    (logical, physical): (&str, &str),
    queue: &str,
    kind: &str,
    key: Option<&str>,
    digest: &str,
    input: &Map<String, Value>,
) -> Result<Map<String, Value>> {
    ensure!(
        hex_id(digest, 64)
            && input.get("_dedup_key").and_then(Value::as_str) == Some(digest)
            && (generation(logical, digest, key.is_some()) || forced(logical, digest)),
        "invalid Science command slot"
    );
    let lookup = Lookup::new(DEFAULT_WORKFLOW_NAMESPACE, queue, kind, key, digest);
    lookup.science_binding(raw, logical)?;
    check_payload(&raw["input"], input, true)?;
    let assigned = required(raw, &["/taskQueue", "/task_queue"])?;
    acknowledge(
        raw,
        DEFAULT_WORKFLOW_NAMESPACE,
        assigned,
        kind,
        key,
        digest,
        (physical, physical),
    )
}

pub(super) async fn prior(
    seam: &super::Seam,
    ns: &str,
    (queue, prior_names): (&str, &[String]),
    kind: &str,
    key: Option<&str>,
    primary: &str,
    input: &Map<String, Value>,
) -> Result<(String, Option<Value>)> {
    let mut lookup = Lookup::new(ns, queue, kind, key, primary)
        .with_legacy_input(input)
        .with_prior_names(prior_names, input);
    // A page cursor belongs to exactly one namespace. Only the read side
    // visits the pre-cutover history, with a fresh cursor for each location.
    for source in workflow_read_namespaces(key_namespace(ns)) {
        lookup.ns = source;
        lookup.pages = Pages::default();
        let path = workflow_activities_path(source);
        let mut query = vec!["pageSize=100".to_owned()];
        for page_no in 1..=PAGE_LIMIT {
            let page = seam
                .send_json(
                    super::Method::GET,
                    &path,
                    &query,
                    None,
                    "check prior GPU jobs",
                )
                .await?;
            let cursor = lookup.page(&page)?;
            if cursor.is_empty() {
                break;
            }
            ensure!(
                page_no < PAGE_LIMIT,
                "prior activity scan incomplete, dispatch stopped"
            );
            query.truncate(1);
            query.push(format!("cursor={cursor}"));
        }
    }
    let plan = lookup.request_plan(input)?;
    let mut existing = None;
    for source in workflow_read_namespaces(key_namespace(ns)) {
        lookup.ns = source;
        // Bound concurrent reads. A single ambiguous or unavailable exact
        // slot aborts the operation before the one permitted POST.
        let mut reads = stream::iter(plan.checks.iter().cloned().map(|execution| async move {
            let path = workflow_activity_path(source, &execution.0, &execution.1);
            let response = seam
                .send_json(
                    super::Method::GET,
                    &path,
                    &[],
                    None,
                    "check prior GPU activity",
                )
                .await;
            (execution, response)
        }))
        .buffered(4);
        while let Some((execution, response)) = reads.next().await {
            let checked = lookup.reconcile(&execution, response)?;
            if let Some(row) = checked {
                let waiting = if science_id(&execution.0) {
                    super::managed::confirm_scope(seam, source, &row).await?
                } else {
                    None
                };
                if plan.prior.as_ref() == Some(&execution) {
                    ensure!(
                        existing.is_none(),
                        "multiple prior GPU executions, dispatch stopped"
                    );
                    let mut receipt = receipt_row(row);
                    if let Some(reason) = waiting {
                        receipt["waiting"] = Value::from(reason);
                    }
                    existing = Some(receipt);
                }
            }
        }
    }
    ensure!(
        plan.prior.is_some() == existing.is_some(),
        "unconfirmed execution, dispatch stopped"
    );
    Ok((plan.slot, existing))
}

pub(super) async fn confirm_science(
    seam: &super::Seam,
    (logical, physical): (&str, &str),
    queue: &str,
    kind: &str,
    key: Option<&str>,
    digest: &str,
    input: &Map<String, Value>,
) -> Result<Map<String, Value>> {
    ensure!(science_id(physical), "invalid Science activity ID");
    let path = workflow_activity_path(DEFAULT_WORKFLOW_NAMESPACE, physical, physical);
    let row = seam
        .send_json(
            super::Method::GET,
            &path,
            &[],
            None,
            "confirm Science command",
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("Science activity readback unavailable. Reconcile before retrying")
        })?;
    let mut receipt = science_receipt(&row, (logical, physical), queue, kind, key, digest, input)?;
    if let Some(reason) =
        super::managed::confirm_scope(seam, DEFAULT_WORKFLOW_NAMESPACE, &row).await?
    {
        receipt.insert("waiting".into(), Value::from(reason));
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests;
