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

fn queue_rows(value: &Value) -> Option<&Value> {
    if value.is_array() {
        return Some(value);
    }
    ["queue", "jobs", "items"]
        .into_iter()
        .find_map(|key| value.get(key))
}

pub(crate) fn decode_queue(val: &Value) -> Result<Vec<GpuJob>> {
    for layer in [Some(val), val.get("data")].into_iter().flatten() {
        ensure!(
            layer.get("ok") != Some(&Value::Bool(false))
                && layer.get("error").is_none_or(Value::is_null)
                && layer.get("unavailable") != Some(&Value::Bool(true)),
            "GPU queue is unavailable"
        );
    }
    let rows = queue_rows(val)
        .or_else(|| val.get("data").and_then(queue_rows))
        .context("GPU queue response is missing its list")?;
    let jobs: Vec<GpuJob> = serde_json::from_value(rows.clone()).context("decoding GPU queue")?;
    ensure!(
        jobs.iter().all(|job| nonempty(&job.id).is_some()),
        "GPU queue contains a job without an ID"
    );
    Ok(jobs)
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
        if !j.worker.trim().is_empty() {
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
            json!({"jobs":null}),
            json!({"jobs":[{}]}),
            json!({"error":"unavailable","jobs":[]}),
            json!({"data":{"ok":false,"jobs":[]}}),
            json!({"unavailable":true,"jobs":[]}),
        ] {
            assert!(decode_queue(&invalid).is_err());
        }
        for empty in [
            json!([]),
            json!({"jobs":[]}),
            json!({"data":{"queue":[]}}),
            json!({"data":[]}),
        ] {
            assert!(decode_queue(&empty).unwrap().is_empty());
        }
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
        let jobs = decode_queue(&json!({"jobs":[
            {"id":"a","status":"completed","gpu":"one","gpu_index":0},
            {"id":"b","status":"completed","worker":"one","gpuIndex":1},
            {"id":"c","status":"completed","device_id":"one"}
        ]}))
        .unwrap();
        assert_eq!(jobs[0].gpu_index, Some(0));
        assert_eq!(jobs[1].gpu_index, Some(1));
        assert_eq!(jobs[2].gpu_index, None);
        assert!(check_queue_scope(&jobs, Some(" ONE "), Some(GpuQueueStatus::Completed)).is_ok());
        assert!(check_queue_scope(&jobs, Some("two"), None).is_err());
        assert!(check_queue_scope(&jobs, None, Some(GpuQueueStatus::Running)).is_err());
        assert!(check_queue_scope(&[GpuJob::default()], Some("one"), None).is_err());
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
