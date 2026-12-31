//! The Science run is the experiment. Its Fleet receipt names the physical
//! execution. Never infer either ID, or retry an unacknowledged write.
use super::{describe_activity, jobs, Seam};
use anyhow::{ensure, Context, Result};
use hanzo_client::Method;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

const RUNS: &str = "/v1/science/runs";

#[derive(Deserialize)]
struct Run {
    run_id: String,
    kind: String,
    dispatched: bool,
    machine: String,
    factory_task_id: String,
    factory_response: Execution,
}

#[derive(Deserialize)]
struct Execution {
    id: String,
    #[serde(rename = "runId")]
    run: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    gpu: String,
    namespace: Option<String>,
}

pub(super) struct Submitted {
    pub(super) response: Value,
    pub(super) job: String,
    pub(super) machine: String,
    handler: String,
}

pub(super) fn run_id(id: Option<String>, key: Option<&str>) -> String {
    id.unwrap_or_else(|| {
        key.map(keyed_id)
            .unwrap_or_else(|| format!("run-{:032x}", rand::random::<u128>()))
    })
}

pub(super) fn idle_policy(kind: &str, backend: Option<&str>) -> Option<bool> {
    let cpu = backend.map_or(matches!(kind, "build" | "test"), |b| {
        b.eq_ignore_ascii_case("cpu")
    });
    (!cpu).then_some(true)
}

// Repositories, builds and registered studies share the same Science endpoint
// with managed commands. A caller's explicit constraints must survive intact.
pub(super) fn named_request(args: super::DispatchJobArgs) -> Result<Value> {
    use super::{non_empty_opt, validate_run_identity, ExecTarget};
    use serde_json::json;
    args.exec.validate_managed_worker()?;
    let kind = args
        .kind
        .as_deref()
        .context("use --kind for a repository or measured workload")?;
    ensure!(
        super::DISPATCH_KINDS.contains(&kind),
        "unsupported Science workload kind"
    );
    ensure!(
        !args.fanout && !args.force_new && args.activity_type.is_none() && args.namespace.is_none(),
        "a named run has one Science-selected execution. Use a distinct run ID for another run"
    );
    ensure!(
        !args.allow_when_busy
            && args.max_gpu_util_pct.is_none()
            && args.peak_memory_gb.is_none()
            && args.min_memory_gb.is_none()
            && args.exec.vram.is_none()
            && args.exec.gpu.is_none(),
        "explicit GPU admission options require a managed command"
    );
    ensure!(
        args.budget_micro_usd.is_none() && args.exec.budget.is_none(),
        "Science cannot enforce a monetary budget for this workload"
    );
    ensure!(
        args.zoo_family.is_none() && args.lineage_id.is_none() && args.species.is_none(),
        "model lineage options require a managed command"
    );
    let study = non_empty_opt(args.study_id);
    let benchmark = non_empty_opt(args.benchmark);
    if matches!(kind, "bench" | "train") {
        validate_run_identity(
            study.as_deref().context("--study is required")?,
            benchmark.as_deref().context("--benchmark is required")?,
            "confirmatory",
        )?;
    }
    let mut target = non_empty_opt(args.target);
    match args.exec.effective_on() {
        ExecTarget::Local => anyhow::bail!("Science cannot schedule a local process"),
        ExecTarget::Node(id) => {
            ensure!(
                target.as_ref().is_none_or(|s| s == &id),
                "conflicting target devices"
            );
            target = Some(id);
        }
        _ => {}
    }
    let command = non_empty_opt(args.command).context("--command is required")?;
    let id = run_id(
        non_empty_opt(args.experiment_id),
        args.idempotency_key.as_deref(),
    );
    let attr = super::resolve_agent_attribution(
        args.agent_model,
        args.agent_harness,
        args.mcp_client,
        args.experiment_group,
    );
    let seconds = args
        .max_compute_seconds
        .or(args.timeout_seconds)
        .or(args.exec.timeout_secs()?);
    let mut body = json!({
        "kind":kind, "run_id":id,"dispatch":true, "command":command,
        "study_id":study, "benchmark_id":benchmark, "hypothesis_id":args.hypothesis_id,
        "repo":non_empty_opt(args.repo),"ref":non_empty_opt(args.git_ref),
        "required_backend":args.backend, "target":target.filter(|t| !super::shared_target(t)),
        "when_idle_only":idle_policy(kind,args.backend.as_deref()), "idempotency_key":args.idempotency_key, "timeout_seconds":seconds,
        "agent_model":attr.agent_model,"agent_harness":attr.agent_harness,
        "mcp_client":attr.mcp_client,"experiment_group":attr.experiment_group,
    });
    body.as_object_mut()
        .context("expected Science object")?
        .retain(|_, v| !v.is_null());
    Ok(body)
}

fn keyed_id(key: &str) -> String {
    format!("run-{:x}", Sha256::digest(key.as_bytes()))
}

fn validate(response: Value, request: &Value) -> Result<Submitted> {
    let run: Run = serde_json::from_value(response.clone())
        .context("Science dispatch did not return an execution receipt")?;
    ensure!(
        run.dispatched && request["run_id"] == run.run_id && request["kind"] == run.kind,
        "Science receipt does not match the requested run"
    );
    let execution = run.factory_response;
    let handler = match run.kind.as_str() {
        "build" | "test" | "serve" => "hanzod.run",
        "bench" | "train" | "eval" => "research.bench",
        "command" => request["activity_type"]
            .as_str()
            .context("missing worker command type")?,
        _ => anyhow::bail!("unknown Science workload kind"),
    };
    ensure!(
        execution.kind == handler
            && execution
                .namespace
                .as_deref()
                .is_none_or(|ns| ns == jobs::DEFAULT_WORKFLOW_NAMESPACE)
            && execution.id == run.factory_task_id
            && execution.id == execution.run
            && super::idempotency::science_id(&execution.id)
            && matches!(
                execution.status.as_str(),
                "queued" | "running" | "completed"
            ),
        "Science returned an inconsistent execution receipt"
    );
    jobs::activity::segment(&execution.id)?;
    ensure!(
        super::selection::device_id(&run.machine) && run.machine == execution.gpu,
        "Science returned an inconsistent placement"
    );
    if let Some(target) = request["target"]
        .as_str()
        .filter(|t| super::selection::device_id(t))
    {
        ensure!(
            target == run.machine,
            "Science changed the requested device"
        );
    }
    Ok(Submitted {
        response,
        job: execution.id,
        machine: run.machine,
        handler: execution.kind,
    })
}

pub(super) async fn submit(seam: &Seam, body: Value) -> Result<Submitted> {
    let run = body["run_id"].as_str().context("missing Science run ID")?;
    jobs::activity::segment(run)?;
    ensure!(
        body["dispatch"] == true
            && body["command"]
                .as_str()
                .is_some_and(|cmd| !cmd.trim().is_empty()),
        "a Science dispatch requires --command"
    );
    let reconcile = || format!("unconfirmed Science run {run}. Check its status before retrying");
    let response = seam
        .send_json(
            Method::POST,
            RUNS,
            &[],
            Some(body.clone()),
            "dispatch Science run",
        )
        .await
        .with_context(reconcile)?;
    validate(response, &body).with_context(reconcile)
}

impl Submitted {
    pub(super) fn check_placement(&self, row: &Value) -> Result<()> {
        let queue = format!("gpu:{}", self.machine);
        ensure!(
            row["taskQueue"]
                .as_str()
                .or_else(|| row["task_queue"].as_str())
                == Some(queue.as_str())
                && row["input"]["target_machine"] == self.machine,
            "Science placement disagrees with the execution"
        );
        Ok(())
    }

    pub(super) async fn remember(&self, seam: &Seam) -> Result<()> {
        let row = describe_activity(seam, jobs::DEFAULT_WORKFLOW_NAMESPACE, &self.job, &self.job)
            .await
            .with_context(|| {
                format!(
                    "Science accepted job {} but its current execution could not be verified",
                    self.job
                )
            })?;
        self.check_placement(&row)?;
        let actual = super::gpu_activity_kind(&row)?;
        ensure!(
            actual == self.handler && row["input"]["run_id"] == self.response["run_id"],
            "Science job {} does not match its registered execution",
            self.job
        );
        jobs::record_last_activity(
            &row,
            Some(&self.machine),
            &self.handler,
            seam.org.as_deref(),
        )
        .with_context(|| {
            format!(
                "job {} confirmed but local history could not be updated",
                self.job
            )
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn admission_matches_logical_run_handler_and_device() {
        let device = "dev_11111111111111111111111111111111";
        let id = format!("science-{}", "a".repeat(64));
        let request = json!({
            "kind":"command", "activity_type":"hanzod.run", "target":device, "run_id":"run-1"
        });
        let response = json!({
            "kind":"command", "run_id":"run-1", "dispatched":true, "machine":device,
            "factory_task_id":id,
            "factory_response":{
                "id":id, "runId":id, "namespace":"gpu", "type":"hanzod.run",
                "status":"queued", "gpu":device
            }
        });
        let submission = validate(response.clone(), &request).unwrap();
        assert_eq!(submission.job, id);
        let mut row =
            json!({"taskQueue":format!("gpu:{device}"),"input":{"target_machine":device}});
        submission.check_placement(&row).unwrap();
        row["taskQueue"] = json!("gpu");
        assert!(submission.check_placement(&row).is_err());
        for (field, changed) in [
            ("/dispatched", json!(false)),
            ("/kind", json!("train")),
            ("/run_id", json!("run-2")),
            ("/factory_task_id", json!("another")),
            ("/factory_response/runId", json!("other")),
            ("/factory_response/type", json!("research.bench")),
            ("/factory_response/namespace", json!("gpu-jobs")),
            ("/factory_response/status", json!("cancelled")),
            (
                "/factory_response/gpu",
                json!("src_22222222222222222222222222222222"),
            ),
            ("/machine", json!("other")),
        ] {
            let mut candidate = response.clone();
            *candidate.pointer_mut(field).unwrap() = changed;
            assert!(validate(candidate, &request).is_err(), "accepted {field}");
        }
        let mut invalid = response.clone();
        for field in [
            "/factory_task_id",
            "/factory_response/id",
            "/factory_response/runId",
        ] {
            *invalid.pointer_mut(field).unwrap() = json!("run-1");
        }
        assert!(validate(invalid, &request).is_err());
        let mut other = request;
        other["target"] = json!("src_22222222222222222222222222222222");
        assert!(validate(response, &other).is_err());
    }
}
