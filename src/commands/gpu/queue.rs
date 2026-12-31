use super::{Gpu, GpuJob, GpuQueueStatus};
use anyhow::{ensure, Context, Result};
use colored::Colorize;
use serde_json::Value;

fn nonempty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

pub(super) fn check_inventory_scope(gpus: &[Gpu], device: Option<&str>) -> Result<()> {
    if let Some(id) = super::inventory::device_filter(device) {
        ensure!(
            gpus.iter().all(|g| g.device_id.eq_ignore_ascii_case(id)),
            "GPU inventory did not respect the requested device filter"
        );
    }
    Ok(())
}

pub(super) fn check_queue_scope(
    jobs: &[GpuJob],
    device: Option<&str>,
    status: Option<GpuQueueStatus>,
) -> Result<()> {
    use crate::runtime::jobs::{activity, workflow_read_namespaces, DEFAULT_FLOW_NAMESPACE};
    let mut seen = std::collections::HashSet::new();
    for job in jobs {
        ensure!(
            workflow_read_namespaces(DEFAULT_FLOW_NAMESPACE).any(|ns| ns == job.namespace)
                && activity::segment(&job.id).is_ok()
                && activity::segment(&job.run_id).is_ok(),
            "GPU queue returned an incomplete execution identity"
        );
        ensure!(
            seen.insert((&job.namespace, &job.id, &job.run_id)),
            "GPU queue repeated an execution"
        );
    }
    if let Some(id) = super::inventory::device_filter(device) {
        // A queue device can be the target or the worker that claimed the job.
        ensure!(
            jobs.iter().all(|job| {
                [&job.device, &job.gpu, &job.worker]
                    .iter()
                    .any(|value| value.eq_ignore_ascii_case(id))
            }),
            "GPU queue did not respect the requested device filter"
        );
    }
    if let Some(state) = status {
        ensure!(
            jobs.iter().all(|job| job.status == state.as_str()),
            "GPU queue did not respect the requested status filter"
        );
    }
    Ok(())
}

// A deferred job may still carry its submitter or a previous claimant. Project
// the same live evidence for console, --json and Science readers. Cloud owns
// admission and fencing. A claim may also have expired since the response.
fn project_claim(row: &mut Value, now: chrono::DateTime<chrono::Utc>) -> Result<()> {
    let fields = row
        .as_object_mut()
        .context("GPU queue entry is not an object")?;
    let state = if fields.contains_key("status") {
        "status"
    } else {
        "state"
    };
    let running = fields
        .get(state)
        .and_then(Value::as_str)
        .is_some_and(|s| classify(&s.trim().to_ascii_lowercase()) == State::Running);
    let workers = ["worker", "worker_node", "workerNode"];
    if running {
        let named = workers.iter().any(|key| {
            fields
                .get(*key)
                .and_then(Value::as_str)
                .and_then(nonempty)
                .is_some()
        });
        let live = fields
            .get("leaseExpiry")
            .or_else(|| fields.get("lease_expiry"))
            .and_then(Value::as_str)
            .and_then(|expiry| chrono::DateTime::parse_from_rfc3339(expiry).ok())
            .is_some_and(|expiry| expiry > now);
        if named && live {
            return Ok(());
        }
        fields.insert(state.to_owned(), Value::String("stalled".to_owned()));
    }
    for key in workers.into_iter().chain([
        "progress",
        "progress_pct",
        "step",
        "total_steps",
        "totalSteps",
        "stage",
        "phase",
    ]) {
        fields.remove(key);
    }
    Ok(())
}

pub(crate) fn decode_queue(mut val: Value) -> Result<(Value, Vec<GpuJob>)> {
    for layer in [Some(&val), val.get("data")].into_iter().flatten() {
        ensure!(
            layer.get("ok") != Some(&Value::Bool(false))
                && layer.get("error").is_none_or(Value::is_null)
                && layer.get("unavailable") != Some(&Value::Bool(true)),
            "GPU queue is unavailable"
        );
    }
    let mut lists = [
        "",
        "/runs",
        "/queue",
        "/jobs",
        "/items",
        "/data",
        "/data/runs",
        "/data/queue",
        "/data/jobs",
        "/data/items",
    ]
    .into_iter()
    .filter(|key| val.pointer(key).is_some_and(Value::is_array));
    let path = lists
        .next()
        .context("GPU queue response is missing its list")?;
    ensure!(lists.next().is_none(), "GPU queue contains multiple lists");
    let rows = val
        .pointer_mut(path)
        .and_then(Value::as_array_mut)
        .context("GPU queue response is missing its list")?;
    let now = chrono::Utc::now();
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        project_claim(row, now)?;
        let job: GpuJob = serde_json::from_value(row.clone()).context("decoding GPU queue")?;
        ensure!(
            nonempty(&job.id).is_some(),
            "GPU queue contains a job without an ID"
        );
        jobs.push(job);
    }
    Ok((val, jobs))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    Waiting,
    Paused,
    Stalled,
    Terminal,
    Unknown,
}

pub(crate) fn classify(status: &str) -> State {
    match status {
        "running" | "started" => State::Running,
        "queued" | "scheduled" | "pending" => State::Waiting,
        "paused" => State::Paused,
        "stalled" => State::Stalled,
        "completed" | "failed" | "canceled" | "cancelled" | "timed_out" | "terminated"
        | "expired" | "succeeded" | "done" | "error" | "timedout" | "stopped" => State::Terminal,
        _ => State::Unknown,
    }
}

pub(crate) fn render_queue_table(jobs: &[GpuJob]) -> String {
    if jobs.is_empty() {
        return "GPU queue is empty\n".to_string();
    }
    let mut out = String::new();
    for j in jobs {
        let status = nonempty(&j.status).unwrap_or("unreported");
        let dot = match status {
            "running" => "●".green().to_string(),
            "queued" | "pending" => "◐".yellow().to_string(),
            _ => "○".dimmed().to_string(),
        };
        // An omitted target can be a named lane whose binding was not returned.
        let target = nonempty(&j.gpu)
            .or_else(|| nonempty(&j.device))
            .unwrap_or("unreported");
        let kind = if j.job_type.is_empty() {
            "-"
        } else {
            j.job_type.as_str()
        };
        let cmd = if !j.command.is_empty() {
            j.command.join(" ")
        } else if !j.label.trim().is_empty() {
            j.label.trim().to_string()
        } else {
            "-".to_string()
        };
        let mut meta = Vec::new();
        if let Some(ns) = nonempty(&j.namespace) {
            meta.push(format!("namespace={ns}"));
        }
        if let Some(run) = nonempty(&j.run_id) {
            meta.push(format!("run={run}"));
        }
        if let Some(attempt) = j.attempt {
            meta.push(format!("attempt={attempt}"));
        }
        if let Some(index) = j.gpu_index {
            meta.push(format!("gpu_index={index}"));
        }
        if !j.zoo_family.trim().is_empty() {
            meta.push(format!("family={}", j.zoo_family.trim()));
        }
        if !j.lineage_id.trim().is_empty() {
            meta.push(format!("lineage={}", j.lineage_id.trim()));
        }
        if !j.experiment_id.trim().is_empty() {
            meta.push(format!("exp={}", j.experiment_id.trim()));
        }
        if classify(status) == State::Running && !j.worker.trim().is_empty() {
            meta.push(format!("worker={}", j.worker.trim()));
        }
        if let Some(prog) = j.effective_progress() {
            let summary = prog.summary();
            if !summary.is_empty() {
                meta.push(format!("progress={summary}"));
            }
        }
        let suffix = if meta.is_empty() {
            String::new()
        } else {
            format!("  [{}]", meta.join(" "))
        };
        out.push_str(&format!(
            "{dot} {:<18}  {:<9}  {:<14}  {:<14}  {}{suffix}\n",
            j.id, status, target, kind, cmd
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn require_an_explicit_queue_before_reporting_zero_jobs() {
        for invalid in [
            Value::Null,
            json!({}),
            json!({"data":{}}),
            json!({"runs":null}),
            json!({"runs":[],"jobs":[]}),
            json!({"runs":[],"data":{"runs":[]}}),
            json!({"data":{"runs":[],"unavailable":true}}),
            json!({"jobs":null}),
            json!({"jobs":[{}]}),
            json!({"error":"unavailable","jobs":[]}),
            json!({"data":{"ok":false,"jobs":[]}}),
            json!({"unavailable":true,"jobs":[]}),
        ] {
            assert!(decode_queue(invalid).is_err());
        }
        for empty in [
            json!([]),
            json!({"runs":[]}),
            json!({"data":{"runs":[]}}),
            json!({"jobs":[]}),
            json!({"data":{"queue":[]}}),
            json!({"data":[]}),
        ] {
            assert!(decode_queue(empty).unwrap().1.is_empty());
        }
    }

    #[test]
    fn only_a_current_running_claim_can_attribute_work_in_json_and_text() {
        let mut rows = Vec::new();
        for state in [
            "queued",
            "scheduled",
            "paused",
            "stalled",
            "completed",
            "unknown",
            "running",
        ] {
            rows.push(json!({"id":state,"state":state,"workerNode":"old","step":3,
                "progress":{"pct":45.0},"leaseExpiry":"2001-01-01T00:00:00Z","runId":"run"}));
        }
        let (raw, jobs) = decode_queue(json!({"data":{"runs":rows}})).unwrap();
        assert_eq!(jobs.last().unwrap().status, "stalled");
        for (row, job) in raw["data"]["runs"].as_array().unwrap().iter().zip(jobs) {
            assert_eq!(row["runId"], "run");
            assert_eq!(row["state"], job.status);
            assert!(
                row.get("workerNode").is_none()
                    && row.get("progress").is_none()
                    && row.get("step").is_none()
            );
            assert!(job.worker.is_empty() && job.effective_progress().is_none());
        }
        let (raw, jobs) = decode_queue(json!([{"id":"a","status":"running","worker":"device",
            "leaseExpiry":"2999-01-01T00:00:00Z","step":7}]))
        .unwrap();
        assert_eq!(jobs[0].worker, "device");
        assert_eq!(raw[0]["step"], 7);
        assert!(decode_queue(json!({"queue":[],"data":{"jobs":[]}})).is_err());
    }

    #[test]
    fn a_filtered_read_rejects_unscoped_results() {
        let devices = [Gpu {
            device_id: "one".into(),
            ..Gpu::default()
        }];
        assert!(check_inventory_scope(&devices, Some(" ONE ")).is_ok());
        assert!(check_inventory_scope(&devices, Some("two")).is_err());
        assert!(check_inventory_scope(&[], Some("one")).is_ok());
        let (_, jobs) = decode_queue(json!({"runs":[
            {"id":"a","run_id":"x","namespace":"gpu","status":"completed","gpu":"one","gpu_index":0},
            {"id":"a","run_id":"y","namespace":"gpu-jobs","status":"completed","device":"one","gpuIndex":1},
            {"id":"c","runId":"z","namespace":"gpu","status":"completed","device_id":"one"}
        ]}))
        .unwrap();
        assert_eq!(jobs[0].gpu_index, Some(0));
        assert_eq!(jobs[1].gpu_index, Some(1));
        assert_eq!(jobs[0].run_id, "x");
        assert_eq!(jobs[1].run_id, "y");
        assert_eq!(jobs[1].namespace, "gpu-jobs");
        assert_eq!(jobs[2].gpu_index, None);
        assert!(check_queue_scope(&jobs, Some(" ONE "), Some(GpuQueueStatus::Completed)).is_ok());
        assert!(check_queue_scope(&jobs, Some("two"), None).is_err());
        assert!(check_queue_scope(&jobs, None, Some(GpuQueueStatus::Running)).is_err());
        assert!(check_queue_scope(&[GpuJob::default()], Some("one"), None).is_err());
    }

    #[test]
    fn snapshots_require_distinct_scoped_executions() {
        let row = GpuJob {
            id: "job".into(),
            namespace: "gpu".into(),
            run_id: "run".into(),
            ..GpuJob::default()
        };
        for (ns, run) in [("gpu", "run"), ("gpu", ""), ("", "run"), ("other", "run")] {
            let mut next = row.clone();
            next.namespace = ns.into();
            next.run_id = run.into();
            assert!(check_queue_scope(&[row.clone(), next], None, None).is_err());
        }
        let mut previous = row.clone();
        previous.namespace = "gpu-jobs".into();
        let mut retry = row.clone();
        retry.run_id = "another".into();
        check_queue_scope(&[row, previous, retry], None, None).unwrap();
    }

    #[test]
    fn render_unknown_fields_and_preserve_execution_scope() {
        let row = GpuJob {
            id: "same".into(),
            namespace: "gpu-jobs".into(),
            run_id: "one".into(),
            attempt: Some(2),
            ..GpuJob::default()
        };
        let mut next = row.clone();
        next.run_id = "two".into();
        next.namespace = "gpu".into();
        next.status = "queued".into();
        next.device = "device".into();
        next.gpu_index = Some(1);
        let rendered = render_queue_table(&[row, next]);
        let mut lines = rendered.lines();
        let first = lines.next().unwrap();
        assert_eq!(first.matches("unreported").count(), 2);
        assert!(!first.contains("queued") && !first.contains("any"));
        assert!(first.contains("namespace=gpu-jobs run=one attempt=2"));
        let second = lines.next().unwrap();
        assert!(second.contains("namespace=gpu run=two attempt=2"));
        assert!(second.contains("device") && second.contains("queued"));
        assert!(!first.contains("gpu_index="));
        assert!(second.contains("gpu_index=1"));
    }
}
