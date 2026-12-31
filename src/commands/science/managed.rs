//! The Science run is the experiment. Its Fleet receipt names the physical
//! execution. Never infer either ID, or retry an unacknowledged write.
use super::{describe_activity, jobs, Seam};
use crate::commands::gpu::GpuQueueStatus;
use anyhow::{ensure, Context, Result};
use hanzo_client::Method;
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const RUNS: &str = "/v1/science/runs";
const DEFAULT_MEASURED_MODE: &str = "exploratory";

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
    #[serde(rename = "run_id", alias = "runId")]
    run: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    gpu: String,
    namespace: Option<String>,
}

pub(super) struct Submitted {
    pub(super) response: Value,
    pub(super) run_id: String,
    pub(super) job: String,
    pub(super) machine: String,
    handler: String,
    named: Option<Value>,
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
            DEFAULT_MEASURED_MODE,
        )?;
    } else {
        ensure!(
            args.hypothesis_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty()),
            "a Science build or test cannot register --hypothesis-id"
        );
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

fn measured(kind: &str) -> bool {
    matches!(kind, "bench" | "train" | "eval")
}

// Only Research can rename a colliding measured run. Its one-run receipt
// carries the same mapping on replay, when recorded can be zero.
fn check_registration(request: &Value, response: &Value, run: &Run) -> Result<()> {
    let requested = jobs::activity::required(request, &["/run_id"])?;
    jobs::activity::segment(&run.run_id)?;
    if !measured(&run.kind) {
        ensure!(
            requested == run.run_id
                && response
                    .get("pre_registered")
                    .is_none_or(|v| v.as_bool() == Some(false))
                && response.get("research_response").is_none(),
            "Science receipt does not match the requested run"
        );
        return Ok(());
    }
    let receipt = &response["research_response"];
    let project = jobs::activity::required(receipt, &["/project"])?;
    ensure!(
        response["pre_registered"] == true
            && project == project.trim()
            && matches!(receipt["recorded"].as_u64(), Some(0 | 1)),
        "missing scoped Research registration"
    );
    let resolved = receipt.get("resolved_ids");
    ensure!(
        if requested == run.run_id {
            resolved.is_none_or(|v| v.as_object().is_some_and(Map::is_empty))
        } else {
            resolved.and_then(Value::as_object).is_some_and(|ids| {
                ids.len() == 1
                    && ids.get(requested).and_then(Value::as_str) == Some(run.run_id.as_str())
            })
        },
        "Science run differs from the Research registration"
    );
    Ok(())
}

fn validate(mut response: Value, request: &Value) -> Result<Submitted> {
    let run: Run = serde_json::from_value(response.clone())
        .context("Science dispatch did not return an execution receipt")?;
    ensure!(
        run.dispatched && request["kind"] == run.kind,
        "Science receipt does not match the requested run"
    );
    check_registration(request, &response, &run)?;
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
    // POST describes admission, not the latest state. Its wait reason may
    // include a private worker diagnostic and can be stale on a retry.
    response
        .as_object_mut()
        .context("invalid Science dispatch receipt")?
        .remove("waiting");
    Ok(Submitted {
        response,
        run_id: run.run_id,
        job: execution.id,
        machine: run.machine,
        handler: execution.kind,
        named: (run.kind != "command").then(|| request.clone()),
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

// Historical Tasks inputs omit the project or carry the empty default.
pub(super) fn worker_project(worker: &Value) -> Result<&str> {
    let Some(project) = worker.get("project") else {
        return Ok("default");
    };
    let name = project.as_str().context("invalid Science project")?;
    ensure!(name == name.trim(), "invalid Science project");
    Ok(if name.is_empty() { "default" } else { name })
}

// Science may append the worker's own explanation after the no-worker label.
// Expose only fixed categories produced by run.go and run_history.go.
pub(crate) fn safe_waiting(namespace: &str, raw: &Value) -> Option<&'static str> {
    use crate::runtime::jobs::{DEFAULT_WORKFLOW_NAMESPACE as GPU, LEGACY_GPU_NAMESPACE as LEGACY};
    match (namespace, raw.as_str()?) {
        (GPU | LEGACY, "busy") => Some("busy"),
        (GPU, "reserved") => Some("reserved"),
        (GPU, "machine offline") => Some("machine offline"),
        (GPU, "GPU utilization unavailable") => Some("GPU utilization unavailable"),
        (GPU, s)
            if s == "no worker claims this id" || s.starts_with("no worker claims this id: ") =>
        {
            Some("no worker claims this id")
        }
        (LEGACY, "awaiting claim on legacy queue") => Some("awaiting claim on legacy queue"),
        _ => None,
    }
}

// The Tasks listing is authorized by org and device. For executions without
// a Research receipt, Science resolves the physical ID in the caller's project.
// A lineage-only response contains no job and cannot confirm an execution.
fn check_scope(namespace: &str, row: &Value, run: &Value) -> Result<Option<&'static str>> {
    let (job, execution) = jobs::activity::execution(row)?;
    let input = &row["input"];
    let logical = jobs::activity::required(input, &["/run_id"])?;
    let kind = jobs::activity::required(input, &["/kind"])?;
    // Both views read the persisted timestamp. It is never regenerated from
    // this request, used to pick a retry, or compared against the local clock.
    if input.get("submitted_at").is_some() || run.get("submitted_at").is_some() {
        ensure!(
            run["submitted_at"] == jobs::activity::required(input, &["/submitted_at"])?,
            "Science submission time changed"
        );
    }
    // The scoped Tasks URL owns the namespace. The current Science GET
    // resolves the job uniquely across both queues but omits this field.
    ensure!(
        matches!(
            namespace,
            jobs::DEFAULT_WORKFLOW_NAMESPACE | jobs::LEGACY_GPU_NAMESPACE
        ) && [row, run].iter().all(|v| v
            .get("namespace")
            .is_none_or(|ns| ns.as_str() == Some(namespace)))
            && job == execution
            && run["job_id"] == job
            && run["run_id"] == logical
            && run["kind"] == kind
            && row["attempt"].as_u64().is_some_and(|n| n > 0)
            && run["attempt"] == row["attempt"],
        "Science did not confirm this execution in the active project"
    );
    if jobs::activity::activity_state(row) != "ACTIVITY_TASK_STATE_SCHEDULED"
        || run["state"] != GpuQueueStatus::Queued.as_str()
    {
        return Ok(None);
    }
    Ok(safe_waiting(namespace, &run["waiting"]))
}

pub(super) async fn confirm_scope(
    seam: &Seam,
    namespace: &str,
    row: &Value,
) -> Result<Option<&'static str>> {
    let (job, _) = jobs::activity::execution(row)?;
    ensure!(super::idempotency::science_id(job), "invalid Science job");
    let run = seam
        .send_json(
            Method::GET,
            &format!("{RUNS}/{job}"),
            &[],
            None,
            "confirm Science project",
        )
        .await
        .map_err(|_| anyhow::anyhow!("Science project read unavailable for job {job}"))?;
    check_scope(namespace, row, &run).with_context(|| format!("Science job {job} unconfirmed"))
}

/// A status query and a timed-out watch must explain the same execution as
/// dispatch. An unconfirmed run never inherits another worker's diagnostics.
pub(super) async fn annotate_status(seam: &Seam, ns: &str, id: &str, row: &mut Value) {
    if !super::idempotency::science_id(id) {
        if super::is_scheduled_job(row) {
            super::annotate_waiting_jobs(seam, std::slice::from_mut(row)).await;
        }
        return;
    }
    super::idempotency::clear_waiting(row);
    if super::is_scheduled_job(row) {
        if let Ok(Some(reason)) = confirm_scope(seam, ns, row).await {
            row["waiting_on"] = Value::from(reason);
        }
    }
}

// Science derives the job ID from org, run ID and key, not the command.
// Compare the original request to the stored workerInput, including on replay.
fn check_named_input(request: &Value, response: &Value, worker: &Value) -> Result<()> {
    let kind = request["kind"].as_str().context("missing run kind")?;
    let measured = measured(kind);
    let project = worker_project(worker)?;
    ensure!(
        worker["kind"] == kind
            && worker["run_id"] == jobs::activity::required(response, &["/run_id"])?
            && (!measured || response["research_response"]["project"] == project)
            && worker.get("_dedup_key").is_none()
            && worker.get("target").is_none_or(Value::is_string),
        "Science execution scope differs from the requested run"
    );
    // api.go and run.go::command trim optional strings. fleet.go omits
    // zero counts and supplies CPU for an unspecified build/test backend.
    let field = |key: &str| {
        request[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let echoes = |key: &str| match response.get(key) {
        Some(v) => v.as_str().is_some_and(|s| s == field(key).unwrap_or("")),
        None => field(key).is_none(),
    };
    ensure!(
        echoes("study_id") && echoes("benchmark_id"),
        "Science study or benchmark changed"
    );
    let mut expected = Map::new();
    for key in [
        "command",
        "study_id",
        "candidate_id",
        "split",
        "repo",
        "ref",
        "agent_model",
        "agent_harness",
        "mcp_client",
        "experiment_group",
    ] {
        if let Some(s) = field(key) {
            expected.insert(key.into(), Value::from(s));
        }
    }
    if let Some(benchmark) = field("benchmark_id") {
        expected.insert("benchmark".into(), Value::from(benchmark));
    }
    if let Some(target) = field("target") {
        expected.insert("target_machine".into(), Value::from(target));
    }
    if measured {
        let mode = field("mode").unwrap_or(DEFAULT_MEASURED_MODE);
        ensure!(
            response["mode"] == mode && echoes("candidate_id"),
            "Science candidate or mode changed"
        );
        expected.insert("mode".into(), Value::from(mode));
        if let Some(id) = field("hypothesis_id") {
            ensure!(
                response["hypothesis_id"] == id,
                "Science hypothesis changed"
            );
        }
    }
    if let Some(n) = request["expected_questions"].as_i64().filter(|&n| n != 0) {
        expected.insert("questions".into(), Value::from(n));
    }
    if let Some(backend) = field("required_backend") {
        expected.insert(
            "required_backend".into(),
            Value::from(backend.to_ascii_uppercase()),
        );
    } else if matches!(kind, "build" | "test") {
        expected.insert("required_backend".into(), Value::from("CPU"));
    }
    if let Some(idle) = request["when_idle_only"].as_bool() {
        expected.insert("when_idle_only".into(), Value::from(idle));
    }
    let seconds = request["timeout_seconds"]
        .as_u64()
        .filter(|&s| s > 0)
        .unwrap_or(3600);
    expected.insert("max_compute_seconds".into(), Value::from(seconds));
    if let Some(gb) = request["memory_gb"].as_u64().filter(|&gb| gb > 0) {
        expected.insert("memory_gb".into(), Value::from(gb));
    } else if ["repo", "study_id", "benchmark"]
        .iter()
        .any(|k| expected.contains_key(*k))
    {
        // Only these workloads can inherit a positive reservation from Cloud's
        // prior usage estimate (view.reserve). It is not a caller declaration.
        if let Some(gb) = worker["memory_gb"].as_u64().filter(|&gb| gb > 0) {
            expected.insert("memory_gb".into(), Value::from(gb));
        }
    }
    super::idempotency::check_payload(worker, &expected, true)
}

impl Submitted {
    pub(super) fn check_placement(&self, row: &Value) -> Result<()> {
        let queue = format!("gpu:{}", self.machine);
        ensure!(
            jobs::activity::required(row, &["/taskQueue", "/task_queue"])? == queue
                && row["input"]["target_machine"] == self.machine,
            "Science placement disagrees with the execution"
        );
        Ok(())
    }

    pub(super) async fn remember(&mut self, seam: &Seam) -> Result<()> {
        let row = describe_activity(seam, jobs::DEFAULT_WORKFLOW_NAMESPACE, &self.job, &self.job)
            .await
            .with_context(|| {
                format!(
                    "Science accepted job {} but its current execution could not be verified",
                    self.job
                )
            })?;
        self.check_placement(&row)?;
        ensure!(
            super::gpu_activity_kind(&row)? == self.handler,
            "Science job {} does not match its registered execution",
            self.job
        );
        check_named_input(
            self.named
                .as_ref()
                .context("missing named Science request")?,
            &self.response,
            &row["input"],
        )
        .with_context(|| {
            format!(
                "Science job {} unconfirmed. Reconcile before retrying",
                self.job
            )
        })?;
        if !measured(
            self.response["kind"]
                .as_str()
                .context("missing Science kind")?,
        ) {
            let waiting = confirm_scope(seam, jobs::DEFAULT_WORKFLOW_NAMESPACE, &row).await?;
            if let Some(reason) = waiting {
                if self.response["factory_response"]["status"] == GpuQueueStatus::Queued.as_str() {
                    self.response["waiting"] = Value::from(reason);
                }
            }
        }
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
    fn only_a_scoped_research_receipt_can_resolve_one_measured_run() {
        let device = "dev_11111111111111111111111111111111";
        let job = format!("science-{}", "a".repeat(64));
        let request = json!({
            "kind":"bench","run_id":"run","command":"measure","dispatch":true,
            "study_id":"study","benchmark_id":"suite","when_idle_only":true
        });
        let mut response = json!({
            "kind":"bench","run_id":"run--agent","dispatched":true,"pre_registered":true,
            "study_id":"study","benchmark_id":"suite",
            "research_response":{"project":"study","recorded":1,"resolved_ids":{"run":"run--agent"}},
            "machine":device,"factory_task_id":job,"mode":"exploratory",
            "factory_response":{"id":job,"runId":job,"type":"research.bench","gpu":device,"status":"queued"}
        });
        let mut worker = json!({
            "kind":"bench","run_id":"run--agent","project":"study","command":"measure",
            "study_id":"study","benchmark":"suite","when_idle_only":true,
            "required_backend":"CUDA","max_compute_seconds":3600,"runtime_class":"kvm",
            "target":"","target_machine":device,"mode":"exploratory"
        });
        for recorded in [1, 0] {
            response["research_response"]["recorded"] = json!(recorded);
            let accepted = validate(response.clone(), &request).unwrap();
            assert_eq!(accepted.run_id, "run--agent");
            check_named_input(&request, &accepted.response, &worker).unwrap();
        }
        worker["run_id"] = json!("run");
        assert!(check_named_input(&request, &response, &worker).is_err());
        for (path, change) in [
            ("/pre_registered", json!(false)),
            ("/research_response/project", json!("")),
            ("/research_response/recorded", json!(2)),
            (
                "/research_response/resolved_ids",
                json!({"other":"run--agent"}),
            ),
            (
                "/research_response/resolved_ids",
                json!({"run":"unexpected"}),
            ),
            (
                "/research_response/resolved_ids",
                json!({"run":"run--agent","x":"other"}),
            ),
            ("/research_response/resolved_ids", Value::Null),
        ] {
            let mut changed = response.clone();
            *changed.pointer_mut(path).unwrap() = change;
            assert!(validate(changed, &request).is_err(), "accepted {path}");
        }
        response["research_response"]
            .as_object_mut()
            .unwrap()
            .remove("resolved_ids");
        assert!(validate(response.clone(), &request).is_err());
        response["run_id"] = json!("run");
        validate(response, &request).unwrap();
    }

    #[test]
    fn scoped_run_requires_the_same_tasks_execution_and_attempt() {
        let job = format!("science-{}", "b".repeat(64));
        let row = json!({
            "execution":{"workflowId":job,"runId":job},"attempt":2,
            "input":{"kind":"command","run_id":"logical","project":"study",
                     "submitted_at":"2026-12-30T00:00:00Z"}
        });
        let run = json!({
            "job_id":job,"kind":"command","run_id":"logical","attempt":2,
            "state":"queued","submitted_at":"2026-12-30T00:00:00Z"
        });
        assert_eq!(check_scope("gpu", &row, &run).unwrap(), None);
        let lineage = json!({"run_id":"logical","lineage":{"run_id":"logical"}});
        assert!(check_scope("gpu", &row, &lineage).is_err());
        for (key, value) in [
            ("namespace", json!("gpu-jobs")),
            ("namespace", Value::Null),
            ("run_id", json!("other")),
            ("job_id", json!("other")),
            ("kind", json!("test")),
            ("attempt", json!(3)),
            ("submitted_at", json!("2026-12-30T00:00:01Z")),
        ] {
            let mut changed = run.clone();
            changed[key] = value;
            assert!(
                check_scope("gpu", &row, &changed).is_err(),
                "accepted {key}"
            );
        }
    }

    #[test]
    fn only_current_queued_science_reasons_are_disclosed() {
        let job = format!("science-{}", "a".repeat(64));
        let mut row = json!({
            "execution":{"workflowId":job,"runId":job},"attempt":1,
            "status":"ACTIVITY_TASK_STATE_SCHEDULED",
            "input":{"kind":"command","run_id":"logical"}
        });
        let mut run = json!({
            "job_id":job,"kind":"command","run_id":"logical","attempt":1,"state":"queued"
        });
        for reason in [
            "busy",
            "reserved",
            "machine offline",
            "GPU utilization unavailable",
            "no worker claims this id",
        ] {
            run["waiting"] = json!(reason);
            assert_eq!(check_scope("gpu", &row, &run).unwrap(), Some(reason));
        }
        run["waiting"] = json!("no worker claims this id: worker diagnostic");
        assert_eq!(
            check_scope("gpu", &row, &run).unwrap(),
            Some("no worker claims this id")
        );
        for raw in [
            json!("worker diagnostic"),
            json!("busy: details"),
            Value::Null,
            json!({"busy":true}),
        ] {
            run["waiting"] = raw;
            assert_eq!(check_scope("gpu", &row, &run).unwrap(), None);
        }
        run["waiting"] = json!("awaiting claim on legacy queue");
        assert_eq!(check_scope("gpu", &row, &run).unwrap(), None);
        assert_eq!(
            check_scope("gpu-jobs", &row, &run).unwrap(),
            Some("awaiting claim on legacy queue")
        );
        run["waiting"] = json!("reserved");
        row["namespace"] = json!("gpu");
        run["namespace"] = json!("gpu");
        assert_eq!(check_scope("gpu", &row, &run).unwrap(), Some("reserved"));
        assert!(check_scope("gpu-jobs", &row, &run).is_err());
        run["attempt"] = json!(2);
        assert!(check_scope("gpu", &row, &run).is_err());
        run["attempt"] = json!(1);
        for state in ["running", "stalled", "completed", "failed", "unknown"] {
            run["state"] = json!(state);
            assert_eq!(check_scope("gpu", &row, &run).unwrap(), None);
        }
        run["state"] = json!("queued");
        row["status"] = json!("ACTIVITY_TASK_STATE_STARTED");
        assert_eq!(check_scope("gpu", &row, &run).unwrap(), None);
    }

    #[test]
    fn named_build_cannot_claim_hypothesis_registration() {
        let args = crate::commands::science::DispatchJobArgs {
            kind: Some("build".into()),
            command: Some("cargo check".into()),
            hypothesis_id: Some("hypothesis".into()),
            ..Default::default()
        };
        assert!(named_request(args)
            .unwrap_err()
            .to_string()
            .contains("--hypothesis-id"));
    }

    #[test]
    fn named_build_reuse_checks_the_stored_command_and_cpu_defaults() {
        let request = json!({
            "kind":"build", "run_id":"build", "command":"  cargo check  ",
            "repo":"project", "ref":"main", "timeout_seconds":null,
            "when_idle_only":null, "expected_questions":0, "mode":"confirmatory"
        });
        let worker = json!({
            "kind":"build", "run_id":"build", "command":"cargo check",
            "repo":"project", "ref":"main", "required_backend":"CPU",
            "max_compute_seconds":3600, "runtime_class":"kvm", "target":""
        });
        let check = |input: &Value| check_named_input(&request, &json!({"run_id":"build"}), input);
        check(&worker).unwrap();
        for (key, value) in [
            ("kind", json!("test")),
            ("run_id", json!("test")),
            ("command", json!("cargo test")),
            ("repo", json!("other")),
            ("ref", json!("other")),
            ("required_backend", json!("CUDA")),
            ("max_compute_seconds", json!(1800)),
            ("when_idle_only", json!(false)),
            ("runtime_class", json!("other")),
            ("target", json!("other")),
            ("project", json!(" other ")),
            ("project", Value::Null),
            ("memory_gb", json!(0)),
            ("_dedup_key", json!("unexpected")),
        ] {
            let mut changed = worker.clone();
            changed[key] = value;
            assert!(check(&changed).is_err(), "accepted changed {key}");
        }
    }

    #[test]
    fn named_study_reuse_requires_the_same_scope_budget_and_admission() {
        let mut request = json!({
            "kind":"bench", "run_id":"bench", "command":"measure",
            "study_id":"study", "benchmark_id":"suite", "candidate_id":"candidate",
            "split":"all","expected_questions":2, "hypothesis_id":"hypothesis",
            "agent_model":"controller", "agent_harness":"cli", "mcp_client":"local",
            "experiment_group":"group", "required_backend":"metal", "target":"selected",
            "timeout_seconds":60, "when_idle_only":true
        });
        let receipt = json!({
            "run_id":"bench",
            "research_response":{"project":"project"}, "hypothesis_id":"hypothesis",
            "study_id":"study", "benchmark_id":"suite", "candidate_id":"candidate",
            "mode":"exploratory"
        });
        let mut worker = json!({
            "kind":"bench", "run_id":"bench", "command":"measure",
            "study_id":"study", "benchmark":"suite", "candidate_id":"candidate",
            "split":"all", "questions":2, "mode":"exploratory", "project":"project",
            "agent_model":"controller", "agent_harness":"cli", "mcp_client":"local",
            "experiment_group":"group", "required_backend":"METAL", "target":"selected",
            "max_compute_seconds":60, "when_idle_only":true, "runtime_class":"kvm"
        });
        check_named_input(&request, &receipt, &worker).unwrap();
        for key in [
            "research_response",
            "study_id",
            "benchmark_id",
            "candidate_id",
            "mode",
        ] {
            let mut changed = receipt.clone();
            changed.as_object_mut().unwrap().remove(key);
            assert!(
                check_named_input(&request, &changed, &worker).is_err(),
                "missing receipt field {key}"
            );
        }
        for key in [
            "command",
            "kind",
            "project",
            "study_id",
            "benchmark",
            "candidate_id",
            "split",
            "questions",
            "mode",
            "agent_model",
            "agent_harness",
            "mcp_client",
            "experiment_group",
            "target",
            "when_idle_only",
            "max_compute_seconds",
        ] {
            let mut changed = worker.clone();
            changed.as_object_mut().unwrap().remove(key);
            assert!(
                check_named_input(&request, &receipt, &changed).is_err(),
                "missing {key}"
            );
        }
        worker["when_idle_only"] = json!(false);
        assert!(check_named_input(&request, &receipt, &worker).is_err());
        worker["when_idle_only"] = json!(true);
        worker["required_backend"] = json!("CUDA");
        assert!(check_named_input(&request, &receipt, &worker).is_err());
        request["required_backend"] = Value::Null;
        worker["memory_gb"] = json!(8);
        check_named_input(&request, &receipt, &worker).unwrap();
        request["memory_gb"] = json!(9);
        assert!(check_named_input(&request, &receipt, &worker).is_err());
        request["memory_gb"] = json!(8);
        request["hypothesis_id"] = json!("other");
        assert!(check_named_input(&request, &receipt, &worker).is_err());
    }

    #[test]
    fn admission_matches_logical_run_handler_and_device() {
        let device = "dev_11111111111111111111111111111111";
        let id = format!("science-{}", "a".repeat(64));
        let request = json!({
            "kind":"command", "activity_type":"hanzod.run", "target":device, "run_id":"run-1"
        });
        let response = json!({
            "kind":"command", "run_id":"run-1", "dispatched":true, "machine":device,
            "waiting":"no worker claims this id: stale diagnostic",
            "factory_task_id":id,
            "factory_response":{
                "id":id, "runId":id, "namespace":"gpu", "type":"hanzod.run",
                "status":"queued", "gpu":device
            }
        });
        let submission = validate(response.clone(), &request).unwrap();
        assert_eq!(submission.job, id);
        assert!(submission.response.get("waiting").is_none());
        let mut canonical = response.clone();
        let execution = canonical["factory_response"].as_object_mut().unwrap();
        let run = execution.remove("runId").unwrap();
        execution.insert("run_id".into(), run);
        assert_eq!(validate(canonical.clone(), &request).unwrap().job, id);
        canonical["factory_response"]["runId"] = json!("another");
        assert!(validate(canonical, &request).is_err());
        let mut row =
            json!({"taskQueue":format!("gpu:{device}"),"input":{"target_machine":device}});
        submission.check_placement(&row).unwrap();
        row["task_queue"] = json!("gpu");
        assert!(submission.check_placement(&row).is_err());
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
