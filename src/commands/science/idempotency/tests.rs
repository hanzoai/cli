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
fn shared_retry_cannot_duplicate_or_relabel_a_device_job() {
    let primary = compute_dedup_key("runs", "gpu", KIND, &Map::new(), Some(KEY));
    let device = compute_dedup_key("gpu-jobs", "gpu:worker", KIND, &Map::new(), Some(KEY));
    let mut lookup = Lookup::new("gpu", "gpu", KIND, Some(KEY), &primary);
    let mut row = activity(&device, "ACTIVITY_TASK_STATE_SCHEDULED");
    row["taskQueue"] = json!("gpu:worker");
    assert!(lookup
        .page(&json!({"activities":[row],"nextCursor":""}))
        .is_err());
    let shared = activity(&primary, "ACTIVITY_TASK_STATE_STARTED");
    let id = slot(&primary, true);
    assert!(acknowledge(&shared, "gpu", "gpu", KIND, Some(KEY), &primary, (&id, &id)).is_err());
}

#[test]
fn physical_source_and_queue_must_match_across_listing_and_exact_read() {
    let primary = compute_dedup_key("runs", "gpu", KIND, &Map::new(), Some(KEY));
    let legacy = digest("gpu-jobs");
    let mut lookup = Lookup::new("gpu", "gpu", KIND, Some(KEY), &primary);
    let original = activity(&legacy, "ACTIVITY_TASK_STATE_SCHEDULED");
    lookup.ns = "gpu-jobs";
    lookup
        .page(&json!({"activities":[original],"nextCursor":""}))
        .unwrap();
    let execution = lookup.plan().unwrap().prior.unwrap();
    let confirmed = lookup
        .reconcile(&execution, Ok(original.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(confirmed["namespace"], "gpu-jobs");
    let mut different = original.clone();
    different["taskQueue"] = json!("gpu");
    assert!(lookup.reconcile(&execution, Ok(different)).is_err());
    lookup.ns = "gpu";
    lookup.pages = Pages::default();
    assert!(lookup
        .reconcile(&execution, Err(missing("gpu", &execution)))
        .unwrap()
        .is_none());
    assert!(lookup
        .page(&json!({"activities":[original],"nextCursor":""}))
        .is_err());
}

#[test]
fn aliases_share_a_new_slot_and_prior_disagreement_stops_dispatch() {
    let primary = digest("runs");
    let legacy = digest("gpu-jobs");
    assert_ne!(primary, legacy);
    for ns in ["runs", "gpu", "gpu-jobs"] {
        assert_eq!(
            workflow_activities_path(ns) == workflow_activities_path("runs"),
            ns != "gpu-jobs"
        );
        assert_eq!(digest(key_namespace(ns)), primary);
        let mut lookup = Lookup::new(ns, QUEUE, KIND, Some(KEY), &primary);
        assert!(lookup.aliases.contains(&legacy));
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
            .aliases
            .is_empty()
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
        .reconcile(&(base.clone(), base.clone()), Ok(prior))
        .unwrap()
        .is_some());
    let gap = plan.checks.last().unwrap();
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
        assert!(lookup.aliases.contains(&old));
        let plan = lookup.plan().unwrap();
        assert_eq!(plan.slot, slot(&primary, false));
        assert_eq!(plan.checks.len(), 9);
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
        let out = acknowledge(&row, "runs", QUEUE, KIND, Some(KEY), &primary, (&id, &id)).unwrap();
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
    let check = |r: &Value| checked_status(r, DEFAULT_WORKFLOW_NAMESPACE, &id, "second-execution");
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

#[test]
fn historical_device_key_never_creates_or_relabels_a_second_job() {
    let queue = "gpu:dev_one";
    let names = ["worker".to_owned(), "worker-hanzod".to_owned()];
    let input = Map::new();
    let primary = compute_dedup_key("runs", queue, KIND, &input, Some(KEY));
    for ns in ["gpu", "gpu-jobs"] {
        let mut lookup =
            Lookup::new(ns, queue, KIND, Some(KEY), &primary).with_prior_names(&names, &input);
        let plan = lookup.plan().unwrap();
        assert_eq!(plan.slot, slot(&primary, true));
        for previous_ns in ["runs", "gpu", "gpu-jobs"] {
            for previous_queue in ["gpu:worker", "gpu:worker-hanzod"] {
                let old = compute_dedup_key(previous_ns, previous_queue, KIND, &input, Some(KEY));
                let id = slot(&old, true);
                let execution = (id.clone(), id);
                assert!(plan.checks.contains(&execution));
                for status in [
                    "ACTIVITY_TASK_STATE_SCHEDULED",
                    "ACTIVITY_TASK_STATE_FAILED",
                ] {
                    let mut row = activity(&old, status);
                    row["taskQueue"] = json!(previous_queue);
                    assert!(lookup.reconcile(&execution, Ok(row.clone())).is_err());
                    assert!(lookup
                        .page(&json!({"activities":[row],"nextCursor":""}))
                        .is_err());
                }
            }
        }
        let mut listed = activity(&primary, "ACTIVITY_TASK_STATE_STARTED");
        listed["taskQueue"] = json!(queue);
        lookup
            .page(&json!({"activities":[listed],"nextCursor":""}))
            .unwrap();
        let id = slot(&primary, true);
        assert_eq!(lookup.plan().unwrap().prior, Some((id.clone(), id)));
    }
}

#[test]
fn historical_key_checks_original_case_and_preserves_independent_pins() {
    let queue = "gpu:dev_one";
    let names = ["worker".to_owned()];
    let input = Map::new();
    let primary = compute_dedup_key("runs", queue, KIND, &input, Some(KEY));
    let lookup =
        Lookup::new("gpu", queue, KIND, Some(KEY), &primary).with_prior_names(&names, &input);
    for old in ["gpu:WoRkEr", "gpu:DEV_ONE", "gpu:other"] {
        let digest = compute_dedup_key("gpu-jobs", old, KIND, &input, Some(KEY));
        let mut row = activity(&digest, "ACTIVITY_TASK_STATE_STARTED");
        row["taskQueue"] = json!(old);
        for declared in [false, true] {
            if declared {
                row["execution"] = json!({"workflowId":"previous","runId":"original"});
                row["input"] = json!({"idempotency_key":KEY});
            }
            if old == "gpu:other" {
                assert!(lookup.matching(&row).unwrap().is_none());
            } else {
                assert!(lookup.matching(&row).is_err());
            }
        }
    }
}

#[test]
fn historical_implicit_target_blocks_active_but_keeps_terminal_history() {
    let queue = "gpu:dev_one";
    let names = ["worker".to_owned()];
    let mut input = Map::new();
    input.insert("target_machine".into(), json!("dev_one"));
    input.insert("when_idle_only".into(), json!(true));
    let primary = compute_dedup_key("runs", queue, KIND, &input, None);
    input.insert("_dedup_key".into(), json!(primary));
    let mut lookup = Lookup::new("gpu-jobs", queue, KIND, None, &primary)
        .with_legacy_input(&input)
        .with_prior_names(&names, &input);
    input.insert("target_machine".into(), json!("worker"));
    let digest = compute_dedup_key("gpu-jobs", "gpu:worker", KIND, &input, None);
    let id = slot(&digest, false);
    let execution = (id.clone(), id.clone());
    let mut row = activity(&digest, "ACTIVITY_TASK_STATE_STARTED");
    row["taskQueue"] = json!("gpu:worker");
    row["execution"] = json!({"workflowId":id,"runId":id});
    input.insert("_dedup_key".into(), json!(digest));
    row["input"] = Value::Object(input);
    assert!(lookup.plan().unwrap().checks.contains(&execution));
    assert!(lookup
        .page(&json!({"activities":[row],"nextCursor":""}))
        .is_err());
    row["status"] = json!("ACTIVITY_TASK_STATE_FAILED");
    lookup
        .page(&json!({"activities":[row],"nextCursor":""}))
        .unwrap();
    let plan = lookup.plan().unwrap();
    assert!(plan.prior.is_none());
    assert_eq!(plan.slot, slot(&primary, false));
    let next = format!("{id}-g2");
    assert!(plan.checks.contains(&(next.clone(), next)));
    assert!(lookup
        .reconcile(&execution, Ok(row.clone()))
        .unwrap()
        .is_some());

    row["status"] = json!("ACTIVITY_TASK_STATE_STARTED");
    row["execution"] = json!({"workflowId":"previous","runId":"original"});
    row["input"].as_object_mut().unwrap().remove("_dedup_key");
    assert!(lookup.matching(&row).is_err());
    row["input"]["when_idle_only"] = json!(false);
    assert!(lookup.matching(&row).unwrap().is_none());
}

// Reduced command contract. Only pure JSON validation runs here, never a
// submission, service or workload. Physical IDs follow Science planFleetJob.
const DEVICE: &str = "dev_11111111111111111111111111111111";
fn command_row(queue: &str, key: Option<&str>, index: Option<u64>) -> (Map<String, Value>, Value) {
    let mut input = json!({
        "command":"  cargo test  ", "when_idle_only":true, "allow_when_busy":false,
        "gpu_count":1, "memory_gb":8, "min_memory_gb":8, "max_gpu_util_pct":0,
        "agent_model":"declared", "by":"attribution"
    });
    if queue != "gpu" {
        input["target_machine"] = json!(DEVICE);
    }
    if let Some(i) = index {
        input["gpu_index"] = json!(i);
    }
    let digest = compute_dedup_key("runs", queue, KIND, input.as_object().unwrap(), key);
    input["_dedup_key"] = json!(digest);
    let mut row = activity(&digest, "ACTIVITY_TASK_STATE_SCHEDULED");
    row["taskQueue"] = json!(format!("gpu:{DEVICE}"));
    row["input"] = input.clone();
    let worker = &mut row["input"];
    worker.as_object_mut().unwrap().remove("by");
    worker["kind"] = json!("command");
    worker["project"] = json!("default");
    worker["runtime_class"] = json!("kvm");
    worker["command"] = json!("cargo test");
    worker["required_backend"] = json!("CUDA");
    worker["target_machine"] = json!(DEVICE);
    if queue != "gpu" {
        worker["target"] = json!(DEVICE);
    }
    worker["max_compute_seconds"] = json!(1800);
    set_command_slot(&mut row, &slot(&digest, key.is_some()));
    (input.as_object().unwrap().clone(), row)
}

fn set_command_slot(row: &mut Value, logical: &str) {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(format!("test\0{logical}\0req-{logical}").as_bytes());
    let id = format!("science-{hash:x}");
    row["execution"] = json!({"workflowId":id,"runId":id});
    row["input"]["run_id"] = json!(logical);
}

#[test]
fn moving_clients_keeps_command_identity_and_detects_older_active_work() {
    let (mut body, old) = command_row("gpu", None, None);
    let original = body["_dedup_key"].as_str().unwrap().to_owned();
    let portable = command_key("runs", "gpu", KIND, &body, None);
    assert_ne!(portable, original);
    body.insert("by".into(), json!("second computer"));
    assert_eq!(portable, command_key("runs", "gpu", KIND, &body, None));
    assert_eq!(
        command_key("runs", "gpu", KIND, &body, Some(KEY)),
        compute_dedup_key("runs", "gpu", KIND, &body, Some(KEY))
    );
    let lookup = Lookup::new("gpu", "gpu", KIND, None, &portable).with_legacy_input(&body);
    assert!(lookup.matching(&old).is_err());
    let mut terminal = old.clone();
    terminal["status"] = json!("ACTIVITY_TASK_STATE_COMPLETED");
    assert!(lookup.matching(&terminal).unwrap().is_none());
    let mut new = old;
    new["input"]["_dedup_key"] = json!(portable);
    set_command_slot(&mut new, &slot(&portable, false));
    assert!(lookup.matching(&new).unwrap().is_some());
    body.insert("agent_model".into(), json!("changed"));
    assert_ne!(portable, command_key("runs", "gpu", KIND, &body, None));
}

#[test]
fn moving_clients_blocks_only_matching_active_legacy_queue_aliases() {
    let pin = format!("gpu:{DEVICE}");
    let names = ["worker".to_owned()];
    for (queue, previous) in [
        (pin.as_str(), "gpu:worker"),
        ("gpu", "gpu-jobs"),
        ("gpu", "runs"),
    ] {
        let (mut body, _) = command_row(queue, None, None);
        body.insert("command".into(), json!("echo 'one  two'"));
        let mut old = body.clone();
        if queue == pin {
            old.insert("target_machine".into(), json!("worker"));
        }
        let digest = compute_dedup_key("gpu-jobs", previous, KIND, &old, None);
        let id = slot(&digest, false);
        old.insert("_dedup_key".into(), json!(digest));
        old.insert("_stamp".into(), json!("workflow"));
        let mut row = activity(&digest, "ACTIVITY_TASK_STATE_SCHEDULED");
        row["execution"] = json!({"workflowId":id,"runId":id});
        row["taskQueue"] = json!(previous);
        row["input"] = Value::Object(old);

        body.insert("by".into(), json!("second computer"));
        let primary = command_key("runs", queue, KIND, &body, None);
        body.insert("_dedup_key".into(), json!(primary));
        let mut lookup =
            Lookup::new("gpu-jobs", queue, KIND, None, &primary).with_legacy_input(&body);
        if queue == pin {
            lookup = lookup.with_prior_names(&names, &body);
        }
        assert!(!lookup.slots().any(|known| known == digest.as_str()));
        assert!(lookup
            .page(&json!({"activities":[row],"nextCursor":""}))
            .is_err());
        assert!(lookup.listed.is_empty());
        for (field, value) in [
            ("agent_model", json!("other")),
            ("project", json!("other")),
            ("command", json!("echo 'one two'")),
            ("when_idle_only", json!(false)),
            ("target_machine", json!("other")),
        ] {
            let mut different = row.clone();
            different["input"][field] = value;
            assert!(lookup.matching(&different).unwrap().is_none());
        }
        row["input"].as_object_mut().unwrap().remove("_dedup_key");
        assert!(lookup.matching(&row).is_err());
        row["status"] = json!("ACTIVITY_TASK_STATE_FAILED");
        lookup
            .page(&json!({"activities":[row],"nextCursor":""}))
            .unwrap();
        assert!(lookup.request_plan(&body).unwrap().prior.is_none());
    }
}

#[test]
fn science_auto_requires_the_original_physical_attempt_for_reattachment() {
    let (input, mut row) = command_row("gpu", Some(KEY), None);
    let digest = input["_dedup_key"].as_str().unwrap();
    let id = row["execution"]["workflowId"].as_str().unwrap().to_owned();
    let execution = (id.clone(), id.clone());
    let mut lookup = Lookup::new("gpu", "gpu", KIND, Some(KEY), digest);
    lookup
        .page(&json!({"activities":[row,row],"nextCursor":""}))
        .unwrap();
    let plan = lookup.request_plan(&input).unwrap();
    assert_eq!(plan.prior.as_ref(), Some(&execution));
    assert_eq!(plan.slot, slot(digest, true));
    assert!(plan.checks.contains(&execution));
    assert!(lookup
        .reconcile(&execution, Err(missing("gpu", &execution)))
        .is_err());
    let original = lookup
        .reconcile(&execution, Ok(row.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(original["id"], id);
    assert_eq!(original["runId"], id);
    assert_eq!(original["taskQueue"], row["taskQueue"]);
    let prior = receipt_row(original);
    assert_eq!(prior["machine"], DEVICE);
    assert_eq!(prior["machine_status"], "assigned");
    assert_eq!(prior["science_run_id"], plan.slot);
    assert_eq!(prior["runId"], id);
    let mut changed = input.clone();
    changed.insert("command".into(), json!("cargo  test"));
    assert!(lookup.request_plan(&changed).is_err());
    row["attempt"] = json!(2);
    assert!(lookup.reconcile(&execution, Ok(row)).is_err());
}

#[test]
fn science_generations_advance_logical_slots_and_verify_each_physical_job() {
    let (input, mut row) = command_row("gpu", None, None);
    let digest = input["_dedup_key"].as_str().unwrap();
    let base = slot(digest, false);
    row["status"] = json!("ACTIVITY_TASK_STATE_FAILED");
    let mut lookup = Lookup::new("gpu", "gpu", KIND, None, digest).with_legacy_input(&input);
    let mut ids = Vec::new();
    for n in 1..=2 {
        if n > 1 {
            set_command_slot(&mut row, &format!("{base}-g{n}"));
        }
        let (id, run) = execution(&row).unwrap();
        ids.push((id.to_owned(), run.to_owned()));
        lookup
            .page(&json!({"activities":[row],"nextCursor":""}))
            .unwrap();
        let plan = lookup.request_plan(&input).unwrap();
        assert!(plan.prior.is_none());
        assert_eq!(plan.slot, format!("{base}-g{}", n + 1));
        assert!(ids.iter().all(|job| plan.checks.contains(job)));
        assert!(plan.checks.contains(&(base.clone(), base.clone())));
    }
    // The same logical generation cannot be occupied by another execution.
    let alternate = format!("science-{}", "b".repeat(64));
    row["execution"] = json!({"workflowId":alternate,"runId":alternate});
    lookup
        .page(&json!({"activities":[row],"nextCursor":""}))
        .unwrap();
    assert!(lookup.request_plan(&input).is_err());
}

#[test]
fn science_conflicts_with_a_direct_tasks_occupant_for_the_same_slot() {
    let (input, mut row) = command_row("gpu", None, None);
    let digest = input["_dedup_key"].as_str().unwrap();
    let logical = slot(digest, false);
    row["status"] = json!("ACTIVITY_TASK_STATE_FAILED");
    let mut direct = activity(digest, "ACTIVITY_TASK_STATE_FAILED");
    direct["taskQueue"] = json!("gpu");
    direct["execution"] = json!({"workflowId":logical,"runId":logical});
    direct["input"] = Value::Object(input.clone());
    let mut lookup = Lookup::new("gpu", "gpu", KIND, None, digest);
    lookup
        .page(&json!({"activities":[row,direct],"nextCursor":""}))
        .unwrap();
    assert!(lookup.request_plan(&input).is_err());
}

#[test]
fn science_readback_rejects_unbound_and_changed_requests() {
    let (input, row) = command_row("gpu", Some(KEY), None);
    let digest = input["_dedup_key"].as_str().unwrap();
    let logical = slot(digest, true);
    let (id, _) = execution(&row).unwrap();
    let read =
        |v: &Value| science_receipt(v, (&logical, id), "gpu", KIND, Some(KEY), digest, &input);
    let mut retained = row.clone();
    for key in ["_submitter", "_stamp", "lease_key", "fencing_token"] {
        retained["input"][key] = json!(null);
    }
    let receipt = read(&retained).unwrap();
    assert_eq!(receipt["input"], row["input"]);
    assert_eq!(receipt["activity_id"], id);
    assert_eq!(receipt["run_id"], id);
    assert_eq!(receipt["input"]["run_id"], logical);
    assert_eq!(receipt["taskQueue"], row["taskQueue"]);
    assert!(receipt["existing"].is_null() && receipt["deduplicated"].is_null());
    for (field, value) in [
        ("/input/command", json!("cargo  test")),
        ("/input/kind", json!("build")),
        ("/input/memory_gb", json!(7)),
        ("/input/when_idle_only", json!(false)),
        ("/input/max_gpu_util_pct", Value::Null),
        ("/input/runtime_class", json!("other")),
        ("/input/agent_model", json!("other")),
        ("/input/max_compute_seconds", json!(3600)),
        ("/input/target_machine", json!("other")),
        ("/taskQueue", json!("gpu")),
        ("/type/name", json!("hanzod.run")),
        ("/execution/runId", json!("other")),
        ("/input/run_id", json!("other")),
        ("/input/_dedup_key", json!("wrong")),
    ] {
        let mut bad = row.clone();
        *bad.pointer_mut(field).unwrap() = value;
        assert!(read(&bad).is_err(), "{field}");
        let mut lookup = Lookup::new("gpu", "gpu", KIND, Some(KEY), digest);
        assert!(
            lookup
                .page(&json!({"activities":[bad],"nextCursor":""}))
                .is_err()
                || lookup.request_plan(&input).is_err(),
            "{field}"
        );
    }
    let mut bad = row.clone();
    bad["input"]["target"] = json!(DEVICE);
    assert!(read(&bad).is_err());
    bad["input"].as_object_mut().unwrap().remove("target");
    bad["input"]["project"] = json!("different");
    let lookup = Lookup::new("gpu", "gpu", KIND, Some(KEY), digest);
    // Named scope is structurally valid. A separate Science GET must prove
    // the physical execution belongs to this caller's project before reuse.
    assert!(lookup.matching(&bad).unwrap().is_some());
    assert!(read(&bad).is_ok());
    for malformed in [Value::Null, json!(1), json!(" other ")] {
        bad["input"]["project"] = malformed;
        assert!(lookup.matching(&bad).is_err());
        assert!(read(&bad).is_err());
    }
    bad["input"].as_object_mut().unwrap().remove("project");
    assert!(lookup.matching(&bad).unwrap().is_some());
}

#[test]
fn science_pin_and_gpu_index_cannot_change_on_replay() {
    let queue = format!("gpu:{DEVICE}");
    for index in [None, Some(0), Some(63), Some(64)] {
        let (input, row) = command_row(&queue, Some(KEY), index);
        let digest = input["_dedup_key"].as_str().unwrap();
        let logical = slot(digest, true);
        let (id, _) = execution(&row).unwrap();
        let read =
            |v: &Value| science_receipt(v, (&logical, id), &queue, KIND, Some(KEY), digest, &input);
        assert_eq!(read(&row).is_ok(), index != Some(64));
        let mut changed = row.clone();
        changed["input"].as_object_mut().unwrap().remove("target");
        assert!(read(&changed).is_err());
        let mut changed = row.clone();
        if index.is_some() {
            changed["input"]
                .as_object_mut()
                .unwrap()
                .remove("gpu_index");
        } else {
            changed["input"]["gpu_index"] = json!(0);
        }
        assert!(read(&changed).is_err());
        let mut changed = row.clone();
        changed["input"]["target_machine"] = json!("src_22222222222222222222222222222222");
        changed["taskQueue"] = json!("gpu:src_22222222222222222222222222222222");
        assert!(read(&changed).is_err());
    }
}

#[test]
fn science_forced_readback_preserves_empty_auto_target_and_rounded_floor() {
    let (mut input, mut row) = command_row("gpu", None, None);
    let kind = "hanzod.run";
    input.insert("min_memory_gb".into(), json!(8.25));
    let digest = compute_dedup_key("gpu", "gpu", kind, &input, None);
    input.insert("_dedup_key".into(), json!(digest));
    row["input"]["_dedup_key"] = json!(digest);
    row["type"]["name"] = json!(kind);
    row["input"]["target"] = json!("");
    row["input"]["min_memory_gb"] = json!(9);
    let logical = format!("job-1-{}", &digest[..12]);
    set_command_slot(&mut row, &logical);
    let physical = execution(&row).unwrap().0.to_owned();
    let read =
        |v: &Value| science_receipt(v, (&logical, &physical), "gpu", kind, None, &digest, &input);
    assert!(read(&row).is_ok());
    let primary = compute_dedup_key("runs", "gpu", kind, &input, None);
    let lookup = Lookup::new("gpu", "gpu", kind, None, &primary).with_legacy_input(&input);
    assert!(lookup.matching(&row).is_err());
    row["status"] = json!("ACTIVITY_TASK_STATE_FAILED");
    assert!(lookup.matching(&row).unwrap().is_none());
    row["input"]["min_memory_gb"] = json!(8);
    assert!(read(&row).is_err());
    row["input"]["min_memory_gb"] = json!(9);
    row["input"]["gpu_index"] = json!(0);
    assert!(read(&row).is_err());
}

#[test]
fn direct_tasks_key_cannot_attach_changed_command_or_policy() {
    let (input, _) = command_row("gpu", Some(KEY), None);
    let digest = input["_dedup_key"].as_str().unwrap();
    let mut row = activity(digest, "ACTIVITY_TASK_STATE_FAILED");
    row["taskQueue"] = json!("gpu");
    row["input"] = Value::Object(input.clone());
    let mut lookup = Lookup::new("gpu", "gpu", KIND, Some(KEY), digest);
    lookup
        .page(&json!({"activities":[row],"nextCursor":""}))
        .unwrap();
    assert!(lookup.request_plan(&input).unwrap().prior.is_some());
    for (field, replacement) in [("command", json!("cargo  test")), ("memory_gb", json!(9))] {
        let mut changed = input.clone();
        changed.insert(field.into(), replacement);
        assert!(lookup.request_plan(&changed).is_err());
    }
}
