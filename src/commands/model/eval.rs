//! Managed native suite dispatch and independent, offline inspection of saved results.
//! Dispatch receipts and diagnostic plans never qualify a release.
mod evidence;
mod inspect;

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::commands::launch;
use crate::commands::product::Seam;
use crate::commands::science::{dispatch_gpu_queue, EvalLease, GpuQueueDispatchOptions};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::config::Config;
use crate::runtime::{self, ExecFlags, ExecTarget, PlacementMode};

pub const EVAL_REPORT_SCHEMA: &str = "hanzo.model-eval-report/v1";
pub const REQUIRED_GATES_TOTAL: u32 = 12;

const GATE_ENV: &str = "HANZO_GATE_BIN";
const GATE_BINS: &[&str] = &["hanzo-gate"];

#[derive(Args, Debug, Clone)]
pub struct ModelEvalArgs {
    /// Model ID or exact --checkpoint-dir path. For a path, also supply --model
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,

    /// Checkpoint directory. Managed execution requires an absolute worker path.
    #[arg(long = "checkpoint-dir", value_name = "DIR")]
    pub checkpoint_dir: Option<PathBuf>,

    /// Inspect the command for an existing server diagnostic with --dry-run
    #[arg(long = "base-url", value_name = "URL")]
    pub base_url: Option<String>,

    /// Weight format target (`bf16`, `nvfp4`, `mlx`, `gguf`)
    #[arg(long, default_value = "bf16")]
    pub format: String,

    /// Model variant (flagship, mini, coder, cyber, research)
    #[arg(long, default_value = "flagship")]
    pub variant: String,

    /// Native suite steps. Use all or a comma-separated list of preflight, 2 through 11, check.
    #[arg(long, default_value = "all")]
    pub gates: String,

    /// Gate profile name or file. Use an absolute worker path for managed files.
    #[arg(long = "profile", value_name = "FILE")]
    pub gate_config: Option<PathBuf>,

    /// Expected profile family. Also selects the named profile when --profile is omitted
    #[arg(long)]
    pub family: Option<String>,

    /// Request concurrency for gate prompts
    #[arg(long, default_value_t = 4)]
    pub concurrency: u32,

    /// Independently measured checkpoint digest for live execution or offline inspection
    #[arg(long, value_name = "HEX")]
    pub checkpoint_sha256: Option<String>,

    /// Inspect a native suite report offline. Never runs inference.
    #[arg(long, value_name = "FILE")]
    pub summary: Option<PathBuf>,

    /// Managed report defaults to the task directory. Overrides require absolute worker paths.
    #[arg(long, default_value = "eval_report.json", value_name = "FILE")]
    pub out: PathBuf,

    /// Queue gate execution on the remote Science idle-only GPU pool
    #[arg(long)]
    pub remote: bool,

    /// Science study ID to link the evaluation run
    #[arg(long)]
    pub study: Option<String>,

    /// Required for managed execution. Existing Science scored Eval arm ID
    /// (ev_ followed by 32 lowercase hex digits, a hyphen and 1–8 lowercase
    /// letters or digits). For a prior job, even with an offline worker, use its task receipt
    /// IDs with hanzo science status JOB_ID --run-id RUN_ID --namespace gpu-jobs.
    #[arg(long = "run-id", value_name = "EVAL_ARM_ID")]
    pub run_id: Option<String>,

    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,

    /// Native suite data, engine and control options
    #[arg(last = true, allow_hyphen_values = true)]
    pub passthrough: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PropagandaEvalSummary {
    pub enabled: bool,
    /// Reported count per mode, only when both modes measured the same count.
    pub prompt_count: Option<u32>,
    pub thinking_off_items: Option<u32>,
    pub thinking_on_items: Option<u32>,
    pub passed: bool,
}

/// Canonical machine-readable `eval_report.json` emitted by `hanzo model eval`
/// for evaluation review. Publishing requires independent receipts for every required format.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelEvalReport {
    pub schema: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_dir: Option<String>,
    pub format: String,
    pub variant: String,
    pub gates_requested: String,
    pub gates_passed: u32,
    pub gates_total: u32,
    pub all_passed: bool,
    pub propaganda_eval: PropagandaEvalSummary,
    pub gate_runner: String,
    pub exit_code: i32,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_gate_output: Option<Value>,
    pub report_sha256: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Compute canonical SHA-256 over a `ModelEvalReport` with `report_sha256` zeroed.
pub fn compute_report_sha256(report: &ModelEvalReport) -> Result<String> {
    let mut clone = report.clone();
    clone.report_sha256 = String::new();
    let val = serde_json::to_value(&clone)?;
    let canon = serde_json::to_vec(&val)?;
    Ok(format!("sha256:{}", sha256_hex(&canon)))
}

/// Seal a `ModelEvalReport` with its canonical `report_sha256` digest.
pub fn seal_report(mut report: ModelEvalReport) -> Result<ModelEvalReport> {
    report.report_sha256 = compute_report_sha256(&report)?;
    Ok(report)
}

/// Native command, using a profile path or name, never a worker-side CLI recursion.
pub fn build_gate_argv(args: &ModelEvalArgs, target_label: &str) -> Vec<String> {
    let component = args.base_url.is_some();
    let mut argv = vec![(if component { "run-gate" } else { "run-suite" }).to_owned()];
    if let Some(cfg) = &args.gate_config {
        argv.extend(["--profile".into(), cfg.display().to_string()]);
    } else if let Some(family) = &args.family {
        argv.extend(["--profile".into(), family.clone()]);
    }
    argv.extend([
        "--target".into(),
        args.format.clone(),
        "--variant".into(),
        args.variant.clone(),
    ]);
    if let Some(ckpt) = &args.checkpoint_dir {
        argv.extend(["--checkpoint-dir".into(), ckpt.display().to_string()]);
    }
    if let Some(url) = &args.base_url {
        argv.extend([
            "--gate".into(),
            args.gates.clone(),
            "--base-url".into(),
            url.trim().to_owned(),
            "--model".into(),
            target_label.to_owned(),
            "--format".into(),
            args.format.clone(),
        ]);
    } else {
        argv.extend(["--gates".into(), args.gates.clone()]);
        if let Some(family) = &args.family {
            argv.extend(["--expect-family".into(), family.clone()]);
        }
        if let Some(digest) = &args.checkpoint_sha256 {
            argv.extend(["--checkpoint-sha256".into(), digest.clone()]);
        }
        // With no managed placement the evaluator may only produce a plan.
        argv.push("--dry-run".into());
    }
    argv.extend(["--concurrency".into(), args.concurrency.to_string()]);
    argv.extend(args.passthrough.iter().cloned());
    argv
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && s.bytes().any(|b| b != b'0')
}

// apps/research/scored.go evalRunRE. Syntax does not establish that the
// ledger has a matching signed arm. Native Science verifies that evidence.
fn eval_arm(s: &str) -> bool {
    let Some((id, arm)) = s.strip_prefix("ev_").and_then(|v| v.split_once('-')) else {
        return false;
    };
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && (1..=8).contains(&arm.len())
        && arm
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn model_label(args: &ModelEvalArgs, configured: Option<&str>) -> Result<String> {
    // Never project a checkpoint path, profile family or study into target_model.
    let valid = |s: &str| crate::commands::science::target::label(s).as_deref() == Some(s);
    let named = match args.target.as_deref() {
        Some(s) if valid(s) => Some(s),
        Some(s) if args.checkpoint_dir.as_deref().and_then(Path::to_str) == Some(s) => None,
        Some(_) => bail!("the target must be a model ID or match --checkpoint-dir exactly"),
        None => None,
    };
    let model = args.exec.model.as_deref();
    if named.zip(model).is_some_and(|(a, b)| a != b) {
        bail!("the target and --model identify different models");
    }
    named
        .or(model)
        .or(configured)
        .filter(|s| valid(s))
        .map(str::to_owned)
        .context("provide a model ID as the target or --model, and a separate --checkpoint-dir")
}

const SCIENCE_PROJECT: &str = "default";

// A scope is issued for this request only. Its source is the private
// Research response, never the local project name or a placement hint.
struct ScienceScope {
    org: String,
}
impl ScienceScope {
    fn from_private(body: &Value, selected: Option<&str>) -> Result<Self> {
        let org = body["org"]
            .as_str()
            .filter(|s| {
                !s.contains('/')
                    && crate::commands::science::target::label(s).as_deref() == Some(*s)
            })
            .context("the active Science organization could not be verified")?;
        if body["visibility"] != "private_included"
            || body["project"] != SCIENCE_PROJECT
            || selected.is_some_and(|s| s != org)
        {
            bail!("Hanzo IAM did not confirm the selected organization in the default Science project");
        }
        Ok(Self {
            org: org.to_owned(),
        })
    }
}

// Gate's run-suite grammar (hanzo_gate::suite_runner::parse_suite_steps).
// These are step names only. The worker resolves the profile and all gate policies.
fn native_steps(raw: &str) -> bool {
    if raw.eq_ignore_ascii_case("all") {
        return true;
    }
    let mut seen = std::collections::HashSet::new();
    raw.split(',').all(|part| {
        let step = part.to_ascii_lowercase();
        (matches!(step.as_str(), "preflight" | "check")
            || (2..REQUIRED_GATES_TOTAL).any(|id| step == id.to_string()))
            && seen.insert(step)
    })
}

// A managed worker starts in its own empty task directory. Its Linux/macOS
// path syntax is independent of the client OS. Never inspect the local host.
fn worker_path(value: &str) -> bool {
    value.starts_with('/')
        && !value.starts_with("//")
        && value.len() > 1
        && !value.chars().any(char::is_control)
        && !value.split('/').any(|part| matches!(part, "." | ".."))
}

fn managed_inputs(args: &ModelEvalArgs) -> Result<()> {
    if !native_steps(&args.gates) {
        bail!("use --gates all or distinct native suite steps (preflight, 2 through 11, check)");
    }
    if !args
        .checkpoint_dir
        .as_deref()
        .and_then(Path::to_str)
        .is_some_and(worker_path)
    {
        bail!("--checkpoint-dir must be an absolute path on the selected worker");
    }
    if let Some(profile) = &args.gate_config {
        let name = profile.to_str().context("invalid worker profile")?;
        if !worker_path(name)
            && (name.contains('/')
                || crate::commands::science::target::label(name).as_deref() != Some(name))
        {
            bail!("--profile requires a registered short name or absolute worker path");
        }
    }
    if args.out != Path::new("eval_report.json") && !args.out.to_str().is_some_and(worker_path) {
        bail!("use the default task-local report or an absolute worker path for --out");
    }
    for pair in args.passthrough.windows(2) {
        match pair[0].as_str() {
            "--diagnostic-dir" => {
                if !worker_path(&pair[1])
                    || args.out != Path::new(&pair[1]).join("report.json")
                    || args.gates != "7,8"
                    || !args.passthrough.iter().any(|s| s == "--no-resume")
                    || !args.passthrough.iter().any(|s| s == "--engine-bin")
                {
                    bail!("use --gates 7,8 --no-resume --engine-bin <file> --diagnostic-dir <dir> with --out <dir>/report.json");
                }
            }
            "--propaganda-items"
            | "--data-dir"
            | "--engine-bin"
            | "--qwen4-control"
            | "--control-summary-json"
                if !worker_path(&pair[1]) =>
            {
                bail!("{} requires an absolute worker path", pair[0])
            }
            "--port" if pair[1].parse::<u16>().is_err() => bail!("invalid native --port"),
            _ => (),
        }
    }
    Ok(())
}

fn require_managed(args: &ModelEvalArgs) -> Result<&str> {
    if args.summary.is_some() || args.base_url.is_some() || args.exec.dry_run {
        bail!("a managed suite must run against its own checkpoint");
    }
    if args.checkpoint_dir.is_none() || args.checkpoint_sha256.is_none() || args.family.is_none() {
        bail!("live evaluation requires --family, --checkpoint-dir and --checkpoint-sha256");
    }
    managed_inputs(args)?;
    if args.passthrough.iter().any(|flag| flag == "--candidate-id") {
        bail!("managed evaluation uses the candidate associated with the Science arm");
    }
    args.run_id
        .as_deref()
        .filter(|s| eval_arm(s))
        .context("live evaluation requires --run-id with a scored Science Eval arm ID")
}

fn validate_args(args: &ModelEvalArgs) -> Result<()> {
    if args.run_id.as_deref().is_some_and(|s| !eval_arm(s)) {
        bail!("--run-id requires a scored Science Eval arm ID");
    }
    if args
        .exec
        .project
        .as_deref()
        .is_some_and(|p| p != SCIENCE_PROJECT)
    {
        bail!("managed evaluation supports only the default Science project");
    }
    if (args.remote || args.exec.gpu.is_some()) && matches!(args.exec.on, Some(ExecTarget::Local)) {
        bail!("--on local conflicts with --remote and --gpu");
    }
    if args.family.as_deref().is_some_and(|f| {
        f.contains('/') || crate::commands::science::target::label(f).as_deref() != Some(f)
    }) {
        bail!("--family requires a profile family name");
    }
    if args.target.is_some() || args.exec.model.is_some() {
        model_label(args, None)?;
    }
    if args
        .checkpoint_sha256
        .as_deref()
        .is_some_and(|d| !valid_digest(d))
    {
        bail!("--checkpoint-sha256 requires the independently measured lowercase SHA-256 digest");
    }
    if args.concurrency == 0 {
        bail!("--concurrency must be positive");
    }
    for value in [args.gates.as_str(), &args.variant, &args.format]
        .into_iter()
        .chain(args.family.as_deref())
    {
        if value.is_empty() || value.starts_with('-') || value.contains(char::is_whitespace) {
            bail!("invalid evaluation selector");
        }
    }
    for file in [
        args.checkpoint_dir.as_deref(),
        args.gate_config.as_deref(),
        Some(args.out.as_path()),
        args.summary.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if file
            .to_str()
            .is_none_or(|s| s.trim().is_empty() || s.starts_with('-') || s.contains(['\n', '\r']))
        {
            bail!("expected a nonempty UTF-8 path");
        }
    }
    if args.summary.is_some()
        && (args.base_url.is_some()
            || !args.passthrough.is_empty()
            || args.remote
            || args.run_id.is_some()
            || args.study.is_some()
            || args.target.is_some()
            || args.exec.model.is_some()
            || args.exec.project.is_some()
            || args.checkpoint_dir.is_some()
            || args.exec.has_placement_override()
            || args.gate_config.is_some()
            || args.gates != "all"
            || args.checkpoint_sha256.is_none())
    {
        bail!("--summary inspects a saved full suite locally with --checkpoint-sha256");
    }
    if args.base_url.is_some() && !args.exec.dry_run {
        bail!("A pre-existing model server can only produce a diagnostic. Use a managed suite with --checkpoint-dir for qualification");
    }
    // These are data and runtime selectors. The wrapper owns the target,
    // scope, output, Science policy and live-execution flags.
    let mut options = args.passthrough.iter();
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = options.next() {
        if !seen.insert(flag) {
            bail!("duplicate gate option");
        }
        match flag.as_str() {
            "--no-resume" => (),
            "--diagnostic-dir"
            | "--propaganda-items"
            | "--data-dir"
            | "--qwen4-control"
            | "--hardware"
            | "--engine-commit"
            | "--engine-bin"
            | "--control-summary-json"
            | "--control-model"
            | "--candidate-id"
            | "--port" => {
                if options
                    .next()
                    .is_none_or(|v| v.is_empty() || v.starts_with('-') || v.contains(['\n', '\r']))
                {
                    bail!("missing gate option value");
                }
            }
            _ => bail!("unsupported or conflicting gate option"),
        }
    }
    Ok(())
}

/// Render an unprivileged plan. Live commands require the IAM scope on the dispatch client.
pub fn build_remote_eval_command(args: &ModelEvalArgs, target_label: &str) -> Result<String> {
    validate_args(args)?;
    if !args.exec.dry_run || args.summary.is_some() || args.base_url.is_some() {
        bail!("only a managed suite preview is available without Science authorization");
    }
    let mut command = vec!["hanzo".into(), "science".into(), "gate".into()];
    command.extend(build_gate_argv(args, target_label));
    crate::commands::gpu::format_shell_command(&command)
}

fn managed_command(
    args: &ModelEvalArgs,
    target_label: &str,
    scope: &ScienceScope,
) -> Result<String> {
    validate_args(args)?;
    let arm = require_managed(args)?;
    if model_label(args, None)? != target_label {
        bail!("the selected model changed before managed evaluation");
    }
    let mut command = vec!["hanzo".into(), "science".into(), "gate".into()];
    command.extend(
        build_gate_argv(args, target_label)
            .into_iter()
            .filter(|arg| arg != "--dry-run"),
    );
    command.extend([
        "--live-gpu".into(),
        "--require-science".into(),
        "--require-idle-lease".into(),
        "--expect-org".into(),
        scope.org.clone(),
        "--expect-project".into(),
        SCIENCE_PROJECT.into(),
        "--expect-model".into(),
        target_label.to_owned(),
        "--run-id".into(),
        arm.into(),
        "--verdict-out".into(),
        args.out.display().to_string(),
    ]);
    crate::commands::gpu::format_shell_command(&command)
}

// Tasks deduplicates on namespace, activity ID and request ID. Those IDs
// must survive a different worker, command, timeout or watch preference.
fn eval_slot(scope: &ScienceScope, arm: &str) -> String {
    let key = format!("model.eval.arm/v1\0{}\0{SCIENCE_PROJECT}\0{arm}", scope.org);
    format!("eval-{}", sha256_hex(key.as_bytes()))
}

// Completion describes the queue. Only an explicit hanzod job_result
// can describe the gate process, and it cannot authorize publication.
fn worker_receipt(row: &Value, command: &str, expected: &str, gates: &str) -> Result<Value> {
    let result = &row["result"];
    let receipt = &result["job_result"];
    let full = gates.eq_ignore_ascii_case("all")
        || gates.split(',').any(|s| s.eq_ignore_ascii_case("check"));
    let (job, run) = runtime::jobs::activity_pages::execution(row)?;
    if job != run
        || row["attempt"] != 1
        || result["id"] != format!("task_{job}")
        || result["status"] != "complete"
        || result["completion"] != "complete"
        || result["exit_code"] != 0
        || !result["error"].is_null()
        || !row["failureCause"].is_null()
        || row
            .get("terminal_event")
            .is_some_and(|v| v != "activity.completed")
        || row["input"]["command"] != command
        || result["command"] != command
        || receipt["scope"] != "worker_receipt"
        || receipt["public_release_allowed"] != false
        || receipt["checkpoint_sha256"] != expected
        || !valid_digest(expected)
        || !receipt["summary_sha256"].as_str().is_some_and(valid_digest)
        || receipt["science_recorded"] != true
        || !receipt["candidate_recorded"].is_boolean()
        || if full {
            receipt["outcome"] != "PASS" || receipt["candidate_recorded"] != true
        } else {
            receipt["outcome"] != "PARTIAL" || receipt["candidate_recorded"] != false
        }
    {
        bail!("worker outcome or Science recording unconfirmed. Reconcile this execution before retrying");
    }
    Ok(
        json!({"scope":"worker_receipt","outcome":receipt["outcome"],
        "science_recorded":true,"candidate_recorded":receipt["candidate_recorded"],
        "public_release_allowed":false}),
    )
}

pub async fn run(cfg: &mut Config, args: ModelEvalArgs) -> Result<()> {
    validate_args(&args)?;
    if let Some(path) = &args.summary {
        let bin = launch::resolve_sibling(GATE_ENV, GATE_BINS)
            .context("install a native hanzo-gate with inspect-suite support")?;
        let label = args
            .checkpoint_sha256
            .clone()
            .context("missing checkpoint digest")?;
        return inspect::inspect(&args, path, label, &bin);
    }
    let mut eff_exec = args.exec.clone();
    let wants_remote = args.remote
        || eff_exec.gpu.is_some()
        || matches!(
            eff_exec.on,
            Some(ExecTarget::Cloud) | Some(ExecTarget::Node(_))
        );
    if wants_remote && matches!(eff_exec.on, None | Some(ExecTarget::Auto)) {
        eff_exec.on = Some(ExecTarget::Cloud);
    }
    if eff_exec.dry_run {
        // Validate shell construction without contacting IAM, selecting a
        // worker, printing private paths or emitting an executable live job.
        let label = model_label(&args, None)?;
        if wants_remote {
            build_remote_eval_command(&args, &label)?;
        }
        let plan = json!({"placement":if wants_remote {"managed"}else{"local"},
            "binary":"hanzo-gate","operation":if args.base_url.is_some(){"run-gate"}else{"run-suite"},
            "when_idle_only":wants_remote,"qualification_scope":"plan",
            "measured":false,"public_release_allowed":false,"dispatched":false});
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }
    let managed = wants_remote
        || (eff_exec.has_placement_override() && !matches!(eff_exec.on, Some(ExecTarget::Local)));
    if managed {
        require_managed(&args)?;
    } else if args.run_id.is_some() {
        bail!("--run-id requires a managed evaluation");
    }
    let project = runtime::discover_cwd_project()?;
    let configured = project
        .as_ref()
        .and_then(|p| p.config.model.name.as_deref());
    let target_label = model_label(&args, if managed { None } else { configured })?;
    if managed {
        let req = eff_exec.to_request_with_project(
            "model.eval",
            Some(target_label.clone()),
            false,
            project.as_ref(),
            None,
        )?;
        if req.project.as_deref().is_some_and(|p| p != SCIENCE_PROJECT) {
            bail!("select --project default explicitly for managed evaluation");
        }
        let (mut plan, seam) = runtime::resolve_placement_live(cfg, &req)
            .await
            .context("Cannot resolve managed placement. Check a prior task using hanzo science status JOB_ID --run-id RUN_ID --namespace gpu-jobs with the IDs from its receipt")?;
        if !matches!(plan.mode, PlacementMode::Local) {
            if plan.model.as_deref() != Some(target_label.as_str())
                || plan
                    .project
                    .as_deref()
                    .is_some_and(|p| p != SCIENCE_PROJECT)
            {
                bail!("managed placement does not match the selected model or project");
            }
            // Placement may fill an absent request with the machine's capacity.
            // Only the measured workload peak belongs in a worker reservation.
            let peak_gib = req.vram_gib
                .filter(|v| *v > 0 && Some(*v) == plan.vram_gib)
                .context("managed evaluation requires the measured peak --vram, including unified memory")?;
            if req.timeout_secs != plan.timeout_secs
                || req.timeout_secs.is_none_or(|s| !(1..=86_400).contains(&s))
            {
                bail!("managed evaluation requires --timeout in the worker range of 1 to 86400 seconds");
            }
            let device = match &plan.internal_route {
                runtime::target::InternalRoute::NodeQueue { worker_id, .. } => Some(
                    worker_id
                        .clone()
                        .context("selected node has no registry identity")?,
                ),
                runtime::target::InternalRoute::CloudQueue { .. } => None,
                runtime::target::InternalRoute::Local => bail!("missing remote worker placement"),
            };
            if plan.budget_usd.is_some() {
                bail!("this evaluation route cannot enforce a dollar cap");
            }
            if plan.gpu_count.unwrap_or(1) != 1 {
                bail!("this evaluation route requires one managed GPU");
            }
            let seam = seam.context("managed placement lacks a Hanzo IAM session")?;
            if let Some(pin) = plan.reproducibility.as_ref() {
                if pin.weight_sha256.as_deref().is_some_and(|s| {
                    let hash = s.strip_prefix("sha256:").unwrap_or(s);
                    Some(hash) != args.checkpoint_sha256.as_deref()
                }) || (pin.model_revision.is_some()
                    && configured.is_some_and(|v| v != target_label))
                {
                    bail!("configured model provenance conflicts with the requested evaluation");
                }
            }
            let scope = verified_scope(&seam).await?;
            if project
                .as_ref()
                .and_then(|p| p.config.project.org.as_deref())
                .is_some_and(|org| org != scope.org)
            {
                bail!("Hanzo IAM selected a different organization than the project configuration");
            }
            let cmd = managed_command(&args, &target_label, &scope)?;
            plan.project = Some(SCIENCE_PROJECT.to_owned());
            let dispatch_id = sha256_hex(&serde_json::to_vec(&(
                "model.eval",
                &args.study,
                &plan.project,
                &plan.model,
                plan.dispatch_target(),
                &cmd,
                plan.vram_gib,
                plan.timeout_secs,
                &plan.reproducibility,
            ))?);
            let out = dispatch_gpu_queue(
                &seam,
                &GpuQueueDispatchOptions {
                    target_model: plan.model.clone(),
                    command: cmd.clone(),
                    target: device,
                    allow_when_busy: false, // strict idle-only managed lease
                    max_compute_seconds: plan.timeout_secs,
                    activity_type: Some("research.bench".to_string()),
                    namespace: Some(DEFAULT_FLOW_NAMESPACE.to_string()),
                    study_id: args.study.clone(),
                    zoo_family: args.family.clone(),
                    eval_slot: Some(EvalLease {
                        id: eval_slot(&scope, require_managed(&args)?),
                        peak_gib,
                    }),
                    idempotency_key: Some(format!("model-eval-{dispatch_id}")),
                    wait: plan.watch && !plan.detach,
                    wait_timeout_seconds: plan.timeout_secs,
                    reproducibility: plan.reproducibility.clone(),
                    ..Default::default()
                },
            )
            .await?;
            let mut receipt = runtime::receipt_from_dispatch(&plan, &out)?;
            let (state, active) = runtime::jobs::activity_pages::lifecycle(&receipt.status);
            let evidence = (state == "Completed").then(|| {
                worker_receipt(
                    &out,
                    &cmd,
                    args.checkpoint_sha256.as_deref().unwrap_or_default(),
                    &args.gates,
                )
            });
            if let Some(check) = &evidence {
                let details = receipt.details.get_or_insert_with(|| json!({}));
                details["evaluation"] = check
                    .as_ref()
                    .cloned()
                    .unwrap_or_else(|_| json!({"status":"unconfirmed"}));
            }
            runtime::emit_receipt(&receipt, eff_exec.json)?;
            if let Some(outcome) = evidence {
                outcome?;
            }
            if state == "Unknown" || (state != "Completed" && (!active || !receipt.detached)) {
                bail!("managed evaluation {state}. Reconcile this job ID before retrying");
            }
            return Ok(());
        }
        bail!("managed evaluation did not resolve to a remote worker queue");
    }

    let argv = build_gate_argv(&args, &target_label);
    if args.base_url.is_some() {
        bail!("live diagnostics require managed execution");
    }
    let bin = launch::resolve_sibling(GATE_ENV, GATE_BINS)
        .context("install the native hanzo-gate binary")?;
    let output = Command::new(bin)
        .args(argv)
        .output()
        .context("running CPU-only gate preflight")?;
    let plan: Value =
        serde_json::from_slice(&output.stdout).context("no structured CPU preflight result")?;
    if plan["qualification_scope"] != "plan"
        || plan["mode"] != "DRY_RUN_CPU_ONLY"
        || plan["public_release_allowed"] != false
    {
        bail!("unexpected preflight output. No measurements accepted");
    }
    println!(
        "{}",
        json!({"qualification_scope":"plan","measured":false,
        "preflight_passed":output.status.success(),"public_release_allowed":false})
    );
    bail!("preflight only. Use --remote with a managed lease, or --summary to inspect a recorded suite");
}

async fn verified_scope(seam: &Seam) -> Result<ScienceScope> {
    let query = [
        format!("project={SCIENCE_PROJECT}"),
        "status=active".to_string(),
        "recent_limit=1".to_string(),
    ];
    let body = seam
        .send_json(
            hanzo_client::Method::GET,
            "/v1/research/scientists/live",
            &query,
            None,
            "check Science project",
        )
        .await
        .map_err(|_| {
            anyhow!("could not verify the active Science workspace. No evaluation dispatched")
        })?;
    ScienceScope::from_private(&body, seam.org.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct EvalCli {
        #[command(flatten)]
        args: ModelEvalArgs,
    }

    fn parse(flags: &[&str]) -> ModelEvalArgs {
        EvalCli::try_parse_from(std::iter::once("eval").chain(flags.iter().copied()))
            .unwrap()
            .args
    }

    #[test]
    fn scored_arm_syntax_has_an_exact_digest_and_bounded_suffix() {
        let hex = sha256_hex(EVAL_REPORT_SCHEMA.as_bytes());
        let prefix = format!("ev_{}-", &hex[..32]);
        for suffix in ["a", "12345678"] {
            assert!(eval_arm(&format!("{prefix}{suffix}")));
        }
        for suffix in ["", "A", "x-y", "a ", "123456789"] {
            assert!(!eval_arm(&format!("{prefix}{suffix}")));
        }
        for n in [31, 33] {
            assert!(!eval_arm(&format!("ev_{}-a", &hex[..n])));
        }
        assert!(!eval_arm(&hex));
    }

    #[test]
    fn previews_never_request_execution_or_forward_scope() {
        let hex = sha256_hex(EVAL_REPORT_SCHEMA.as_bytes());
        let arm = format!("ev_{}-a", &hex[..32]);
        let mut args = parse(&[
            "zen7",
            "--remote",
            "--watch",
            "--project",
            "default",
            "--run-id",
            &arm,
            "--dry-run",
        ]);
        let preview = build_remote_eval_command(&args, "zen7").unwrap();
        assert!(preview.contains("--dry-run"));
        for key in [
            "--live-gpu",
            "--require-science",
            "--require-idle-lease",
            "--expect-org",
            "--expect-project",
            "--expect-model",
            "--run-id",
            arm.as_str(),
        ] {
            assert!(!preview.contains(key));
        }
        args.exec.dry_run = false;
        assert!(build_remote_eval_command(&args, "zen7").is_err());
        assert!(ScienceScope::from_private(&Value::Null, None).is_err());
    }

    #[test]
    fn managed_eval_cannot_select_another_candidate_or_attach_a_plain_summary() {
        let digest = sha256_hex(EVAL_REPORT_SCHEMA.as_bytes());
        let id = format!("ev_{}-a", &digest[..32]);
        let mut args = parse(&[
            "zen7",
            "--remote",
            "--run-id",
            &id,
            "--checkpoint-dir",
            "/weights",
            "--family",
            "zen7",
            "--checkpoint-sha256",
            &digest,
        ]);
        assert!(require_managed(&args).is_ok());
        args.passthrough = vec!["--candidate-id".into(), "other".into()];
        assert!(require_managed(&args).is_err());
        assert!(worker_receipt(&Value::Null, "", &digest, "all").is_err());
    }

    #[test]
    fn native_steps_and_paths_are_validated_before_a_managed_dispatch() {
        for valid in ["ALL", "preflight", "PREflight,5,11,Check", "2,3", "check"] {
            assert!(native_steps(valid));
        }
        for invalid in [
            "",
            "1",
            "12",
            "02",
            "+2",
            "2,",
            "2,,3",
            "2,2",
            "check,Check",
            "all,2",
        ] {
            assert!(!native_steps(invalid));
        }
        let mut args = parse(&["zen7", "--checkpoint-dir", "./weights"]);
        assert!(validate_args(&args).is_ok());
        assert!(managed_inputs(&args).is_err());
        args.checkpoint_dir = Some("/models/with spaces/weights".into());
        args.gate_config = Some("zen7".into());
        managed_inputs(&args).unwrap();
        args.gate_config = Some("profiles/zen7.json".into());
        assert!(managed_inputs(&args).is_err());
        args.gate_config = Some("/profiles/zen7.json".into());
        for flag in [
            "--engine-bin",
            "--data-dir",
            "--propaganda-items",
            "--qwen4-control",
            "--control-summary-json",
        ] {
            args.passthrough = vec![flag.into(), "../input".into()];
            assert!(managed_inputs(&args).is_err());
            args.passthrough[1] = "/data/worker's file".into();
            managed_inputs(&args).unwrap();
        }
        args.out = "out.json".into();
        assert!(managed_inputs(&args).is_err());
    }

    #[test]
    fn diagnostics_require_fresh_measurements_in_one_private_scope() {
        let mut args = parse(&["zen6-nano-2b", "--gates", "7,8"]);
        args.checkpoint_dir = Some("/weights".into());
        args.out = "/work/diag/report.json".into();
        args.passthrough = "--engine-bin /engine --no-resume --diagnostic-dir /work/diag"
            .split_ascii_whitespace()
            .map(String::from)
            .collect();
        validate_args(&args).unwrap();
        managed_inputs(&args).unwrap();
        args.out = "/other/report.json".into();
        assert!(managed_inputs(&args).is_err());
        args.out = "/work/diag/report.json".into();
        args.gates = "all".into();
        assert!(managed_inputs(&args).is_err());
        args.gates = "7,8".into();
        args.passthrough.remove(2);
        assert!(managed_inputs(&args).is_err());
    }

    #[test]
    fn placement_and_selectors_fail_closed_before_dispatch() {
        for flags in [
            &["zen7", "--model", "zen6"][..],
            &["zen7", "--project", "other"],
            &["zen7", "--remote", "--on", "local"],
            &[
                "./weights",
                "--model",
                "zen7",
                "--checkpoint-dir",
                "./different",
            ],
        ] {
            assert!(validate_args(&parse(flags)).is_err());
        }
        let mut named = parse(&[
            "./weights",
            "--model",
            "zen7",
            "--checkpoint-dir",
            "./weights",
            "--family",
            "zen7",
        ]);
        assert_eq!(model_label(&named, None).unwrap(), "zen7");
        named.checkpoint_sha256 = Some(sha256_hex(EVAL_REPORT_SCHEMA.as_bytes()));
        assert!(require_managed(&named).is_err());
        for key in [
            "--run-id",
            "--expect-org",
            "--expect-project",
            "--no-science",
            "--live-gpu",
            "--model",
            "--unknown",
        ] {
            assert!(validate_args(&parse(&["zen7", "--", key])).is_err());
        }
    }
}
