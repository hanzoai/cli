//! `gpu run` translates its older arguments and receipt only. Science owns
//! placement, idempotency, admission declarations and the single submission.

use super::{format_json, inventory, open, Config, GpuBackend, GpuLineage, GpuQueueStatus};
use crate::commands::science::{self, GpuQueueDispatchOptions};
use crate::runtime::jobs::{self, activity};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

/// `hanzod` reads one command string (tasks_worker/exec.rs).
///
/// - A single argument (`hanzo gpu run -- nvidia-smi` or
///   `hanzo gpu run -- "python3 eval.py && echo done"`) is preserved verbatim after trimming.
/// - Multiple arguments (`hanzo gpu run -- python3 train.py --msg "hello world"`) are
///   POSIX single-quoted as needed and space-joined so argv boundaries survive `sh -lc`.
pub(crate) fn format_shell_command(command: &[String]) -> Result<String> {
    ensure!(
        command.iter().all(|word| !word.contains('\0')),
        "command contains a NUL byte"
    );
    if command.is_empty() {
        bail!("a command is required after `--` (e.g. `hanzo gpu run -- nvidia-smi`)");
    }
    if command.len() == 1 {
        let trimmed = command[0].trim();
        if trimmed.is_empty() {
            bail!("a non-empty command is required after `--`");
        }
        return Ok(trimmed.to_string());
    }
    if command[0].trim().is_empty() {
        bail!("a non-empty command is required after `--`");
    }
    Ok(command
        .iter()
        .map(|arg| shell_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" "))
}

fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:=,@%".contains(&b))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

fn target(raw: Option<&str>) -> Result<(Option<String>, Option<u32>)> {
    let Some(raw) = raw else {
        return Ok((None, None));
    };
    let value = inventory::device_filter(Some(raw)).context("empty --gpu target")?;
    let (device, index) = match value.split_once(':') {
        None => (value, None),
        Some((device, suffix)) => {
            let index = suffix
                .parse::<u32>()
                .ok()
                .filter(|n| *n < 64)
                .context("GPU index must be an integer from 0 to 63")?;
            (device, Some(index))
        }
    };
    // A compatibility pin can never expand into a fanout or fall back to shared.
    let device = device.to_ascii_lowercase();
    ensure!(
        !matches!(device.as_str(), "" | "." | "..")
            && device
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && science::resolve_task_queue(Some(&device)) != jobs::DEFAULT_WORKFLOW_NAMESPACE,
        "use --gpu with one linked device or device:index, or omit it for shared work"
    );
    Ok((Some(device), index))
}

pub(super) fn options(
    gpu: Option<&str>,
    backend: Option<GpuBackend>,
    memory_gb: Option<f64>,
    kind: Option<&str>,
    lineage: GpuLineage,
    command: &[String],
) -> Result<GpuQueueDispatchOptions> {
    let (target, gpu_index) = target(gpu)?;
    // Science validates the worker kinds. An explicit empty value must never
    // silently select Science's different default.
    let activity = kind.map(str::trim).unwrap_or("hanzod.run");
    ensure!(!activity.is_empty(), "--type must be non-empty");
    Ok(GpuQueueDispatchOptions {
        command: format_shell_command(command)?,
        target,
        gpu_index,
        backend: backend.map(|b| b.as_str().to_ascii_uppercase()),
        peak_memory_gb: memory_gb
            .map(science::gpu_capacity)
            .transpose()
            .context("invalid --memory-gb reservation")?,
        allow_when_busy: false,
        activity_type: Some(activity.to_owned()),
        zoo_family: lineage.zoo_family,
        species: lineage.species,
        study_id: lineage.study_id,
        experiment_id: lineage.experiment_id,
        hypothesis_id: lineage.hypothesis_id,
        lineage_id: lineage.lineage_id,
        ..Default::default()
    })
}

// Match Cloud's gpuJobStatus. STARTED can outlive the lease. A claimant can
// be an IAM principal, so it never supplies the target or proves a machine.
fn status(row: &Value) -> &'static str {
    match activity::activity_state(row) {
        "ACTIVITY_TASK_STATE_SCHEDULED" => GpuQueueStatus::Queued.as_str(),
        "ACTIVITY_TASK_STATE_STARTED"
            if row["identity"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                && row["leaseEpoch"].as_u64().is_some_and(|n| n > 0)
                && row["leaseExpiry"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|expiry| expiry > chrono::Utc::now()) =>
        {
            "running"
        }
        "ACTIVITY_TASK_STATE_STARTED" | "ACTIVITY_TASK_STATE_RUNNING" => "stalled",
        "ACTIVITY_TASK_STATE_PAUSED" => "paused",
        "ACTIVITY_TASK_STATE_COMPLETED" => "completed",
        "ACTIVITY_TASK_STATE_FAILED" => "failed",
        "ACTIVITY_TASK_STATE_CANCELED" => "canceled",
        "ACTIVITY_TASK_STATE_TIMED_OUT" => "timed_out",
        _ => "unknown",
    }
}

// Preserve the compact submission receipt. The full Tasks row can include
// command text, worker identity, input and output which don't belong here.
pub(super) fn receipt(row: &Value) -> Result<Value> {
    let (id, run) = activity::execution(row)?;
    let ns = activity::required(row, &["/namespace"])?;
    let queue = activity::required(row, &["/taskQueue", "/task_queue"])?;
    let kind = science::gpu_activity_kind(row)?;
    let mut out = json!({
        "id": id, "runId": run, "type": kind, "namespace": ns,
        "status": status(row), "taskQueue": queue,
        "deduplicated": row["deduplicated"].as_bool(),
    });
    if let Some(target) = queue.strip_prefix("gpu:").filter(|id| !id.is_empty()) {
        out["gpu"] = Value::from(target);
        if let Some(index) = row["input"]["gpu_index"].as_u64() {
            out["gpu_index"] = Value::from(index);
        }
    }
    if let Some(run) = row["science_run_id"].as_str().filter(|s| !s.is_empty()) {
        out["science_run_id"] = Value::from(run);
        if out["status"] == GpuQueueStatus::Queued.as_str() {
            if let Some(reason) = science::safe_waiting(ns, &row["waiting"]) {
                out["waiting"] = Value::from(reason);
            }
        }
    }
    Ok(out)
}

pub(super) async fn run(
    cfg: &mut Config,
    opts: &GpuQueueDispatchOptions,
    as_json: bool,
) -> Result<()> {
    let seam = open(cfg).await?;
    let row = science::dispatch_gpu_queue(&seam, opts).await?;
    let out = receipt(&row)
        .context("GPU receipt incomplete. Reconcile with `hanzo science jobs` before retrying")?;
    if as_json {
        println!("{}", format_json(&out)?);
    } else {
        let id = out["id"].as_str().context("missing GPU job ID")?;
        let state = out["status"].as_str().unwrap_or("unknown");
        print!("GPU job {id} ({state})");
        if let Some(target) = out["gpu"].as_str() {
            print!("  target {target}");
            if let Some(index) = out["gpu_index"].as_u64() {
                print!(":{index}");
            }
        }
        if out["deduplicated"] == true {
            print!("  existing job");
        }
        if let Some(reason) = out["waiting"].as_str() {
            print!("  waiting ({reason})");
        }
        println!();
    }
    Ok(())
}
