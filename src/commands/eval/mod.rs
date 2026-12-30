//! `hanzo eval <model>` — one-command independent Open Science model verification
//! (evidence-integrity hardened).
//!
//! Consumes and emits the canonical `hanzo-engine` verification receipt
//! (`hanzo.verification-receipt/1`), executes offline over strict loopback
//! (`127.0.0.0/8` / `::1` / `localhost`) with zero redirects and zero auth headers,
//! computes real streaming SHA-256 over on-disk model/tokenizer/adapter/dataset bytes,
//! and optionally retains exploratory reports in the active Research project.
//! Local evaluation cannot score a Cloud run or grant publication or training rights.

mod engine;
mod integrity;
mod submit;
mod types;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_integrity;

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use serde_json::{json, Value};

use crate::commands::network;
use crate::commands::science::{dispatch_gpu_queue, GpuQueueDispatchOptions};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::config::Config;
use crate::runtime::{self, PlacementMode};

#[cfg(test)]
pub use engine::parse_engine_eval_receipt;
pub use integrity::{
    detect_hardware, is_valid_sha256_digest, sample_mean_interval, sha256_file,
    sha256_weights_path, validate_loopback_url, wilson_interval,
};
#[cfg(test)]
pub use integrity::{grade_item, has_verified_provenance, last_choice};
pub use submit::{format_report, resolve_submit_token};
pub use types::{
    EvalArgs, EvalMetrics, EvalProvenance, EvalReport, EvalSample, EvalSubcommand,
    HardwareProvenance, HarnessManifest, RunParams, StudySpec, RECEIPT_SCHEMA_VERSION,
};
#[cfg(test)]
pub use types::{EvalConsent, HarnessItem, CANONICAL_RECEIPT_SCHEMA};

const DEFAULT_LOOPBACK_ENGINE_URL: &str = "http://127.0.0.1:36900";
const DEFAULT_HANZOD_URL: &str = "http://127.0.0.1:3690";

/// Core testable execution pipeline for `hanzo eval`.
pub async fn execute_eval(
    args: &EvalArgs,
    engine_url_raw: &str,
    api_base: Option<&str>,
    submit_token: Option<&str>,
) -> Result<EvalReport> {
    submit::validate_submission(args)?;
    validate_selection(args)?;
    let model = args.model.as_deref().unwrap_or("").trim();
    if model.is_empty() {
        bail!("model name cannot be empty (pass a model ID like `hanzo eval zen7`, or use `hanzo eval run|suites|results`)");
    }
    if args.submit && submit_token.map(str::trim).unwrap_or("").is_empty() {
        bail!("`--submit` requires authentication (`HANZO_API_KEY` or `hanzo auth login`)");
    }

    // Strict loopback-only validation BEFORE issuing any HTTP request.
    let engine_url = validate_loopback_url(engine_url_raw)?;

    let loopback_client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .context("failed to initialize local loopback HTTP client")?;
    let is_loopback_api = api_base.is_some_and(|u| {
        u.starts_with("http://127.0.0.1")
            || u.starts_with("http://localhost")
            || u.starts_with("http://[::1]")
    });
    let api_client = if is_loopback_api {
        loopback_client.clone()
    } else {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to initialize cloud HTTP client")?
    };

    let consent = args.consent();
    let idle_compute_authorized = if consent.contribute_idle_compute {
        engine::probe_hanzod_worker_receipt(&loopback_client, None)
            .await
            .authorized
    } else {
        false
    };

    let manifest: Option<HarnessManifest> = match &args.manifest {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read harness manifest {}", path.display()))?;
            let m: HarnessManifest = serde_json::from_str(&text)
                .with_context(|| format!("invalid harness manifest JSON in {}", path.display()))?;
            m.validate()
                .with_context(|| format!("invalid harness manifest {}", path.display()))?;
            if args
                .study
                .as_deref()
                .is_some_and(|s| s.trim() != m.study_id)
                || args
                    .suite
                    .as_deref()
                    .is_some_and(|s| s.trim() != m.benchmark)
            {
                bail!("Selected study or suite disagrees with the supplied manifest");
            }
            if !is_valid_sha256_digest(&m.dataset_digest)
                || !is_valid_sha256_digest(&m.prompt_digest)
            {
                bail!("harness manifest must carry valid cryptographic sha256 dataset_digest & prompt_digest");
            }
            Some(m)
        }
        None => None,
    };

    let (items, study, mut harness_commit, params) = if let Some(m) = manifest {
        let params = m.params();
        let study = StudySpec {
            id: m.study_id.clone(),
            title: m.study_id.clone(),
            benchmark: m.benchmark.clone(),
            split: m.split.clone(),
            max_tokens: m.max_tokens,
            temperature: params.temperature,
            seed: params.seed,
            prompt_digest: Some(m.prompt_digest.clone()),
            dataset_digest: Some(m.dataset_digest.clone()),
            harness_required: true,
            source: "harness-manifest".to_string(),
        };
        (m.items, study, Some(m.harness_commit), params)
    } else {
        let suite_id = args
            .study
            .as_deref()
            .or(args.suite.as_deref())
            .map(str::trim)
            .unwrap_or("quick-perf");
        if args.samples.is_none() {
            let clock = HarnessClock::start();
            if let Some(rec) = engine::try_loopback_verify_endpoint(
                &loopback_client,
                &engine_url,
                model,
                suite_id,
                if args.study.is_some() { 256 } else { 128 },
                consent.share_raw_samples,
            )
            .await?
            {
                return finalize_engine(
                    args,
                    &api_client,
                    api_base,
                    submit_token,
                    model,
                    suite_id,
                    rec,
                    clock.finish(),
                    idle_compute_authorized,
                )
                .await;
            }
        }

        // The only local fallback is the quick diagnostic. A different study
        // cannot be reproduced by changing either the harness or the panel.
        if !quick_diagnostic(args) {
            bail!("This study or suite requires a revision-pinned --manifest or a canonical /v1/models/verify receipt");
        }
        let items = integrity::quick_perf_items();
        let prompt_digest = integrity::sha256_prefixed(&serde_json::to_string(
            &items
                .iter()
                .map(|i| json!({"id": i.id, "prompt": i.prompt}))
                .collect::<Vec<_>>(),
        )?);
        let dataset_digest = integrity::sha256_prefixed(&serde_json::to_string(
            &items
                .iter()
                .map(|i| json!({"id": i.id, "expected": i.expected_answer}))
                .collect::<Vec<_>>(),
        )?);
        let study = StudySpec {
            id: "zen7-open-verification".to_string(),
            title: "Quick Performance & Determinism Verification".to_string(),
            benchmark: "zen7-quick-perf".to_string(),
            split: "smoke-3".to_string(),
            max_tokens: 128,
            temperature: 0.0,
            seed: None,
            prompt_digest: Some(prompt_digest),
            dataset_digest: Some(dataset_digest),
            harness_required: false,
            source: "builtin-quick".to_string(),
        };
        (items, study, None, RunParams::default())
    };

    let hardware = detect_hardware();
    let inventory = engine::query_loopback_models(&loopback_client, &engine_url, model).await?;
    let files = check_files(args, &inventory)?;

    let questions = items.len();
    let run_count = args
        .samples
        .map(|s| (s as usize).min(questions))
        .unwrap_or(questions);

    let mut samples = Vec::with_capacity(run_count);
    let mut identity = engine::Responses::default();
    let clock = HarnessClock::start();
    for item in items.iter().take(run_count) {
        let sample = engine::run_loopback_item(
            &loopback_client,
            &engine_url,
            model,
            study.max_tokens,
            &params,
            item,
            &mut identity,
        )
        .await?;
        samples.push(sample);
    }
    let interval = clock.finish();
    let observed = identity.finish();

    if harness_commit
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        harness_commit = None;
    }

    finalize_report(
        args,
        &api_client,
        api_base,
        submit_token,
        model,
        study,
        hardware,
        interval,
        files,
        questions,
        samples,
        observed,
        harness_commit,
        None,
        idle_compute_authorized,
    )
    .await
}

fn quick_diagnostic(args: &EvalArgs) -> bool {
    args.study.is_none()
        && args
            .suite
            .as_deref()
            .is_none_or(|suite| suite.trim() == "quick-perf")
}

fn validate_selection(args: &EvalArgs) -> Result<()> {
    if args.samples == Some(0) {
        bail!("--samples must be positive");
    }
    if args.study.as_deref().is_some_and(|s| s.trim().is_empty())
        || args.suite.as_deref().is_some_and(|s| s.trim().is_empty())
    {
        bail!("An explicit --study or --suite cannot be empty");
    }
    if args.manifest.is_none() {
        if args.suite.as_deref().is_some_and(|s| s.contains(',')) {
            bail!("Select one --suite per evaluation");
        }
        if args.study.is_some() && args.suite.is_some() {
            bail!("Select a single --study or --suite");
        }
        if args.samples.is_some() && !quick_diagnostic(args) {
            bail!("A sample limit on a named benchmark requires a revision-pinned --manifest");
        }
    }
    Ok(())
}

/// Return a display label only for a multi-benchmark plan. The executable
/// selector must always name one suite, even on a remote worker.
fn select_project_suite(args: &mut EvalArgs, benchmarks: &[String]) -> Result<Option<String>> {
    if args.suite.is_none() && args.study.is_none() && args.manifest.is_none() {
        match benchmarks {
            [] => {}
            [one] => args.suite = Some(one.trim().to_owned()),
            _ if args.exec.dry_run && args.samples.is_none() => {
                return Ok(Some(benchmarks.join(",")));
            }
            _ => bail!("Project declares multiple benchmarks. Select one --suite, --study or --manifest. For a smoke sample, specify --suite quick-perf"),
        }
    }
    validate_selection(args)?;
    Ok(None)
}

/// The CLI clock brackets dispatch and response, including transport.
/// Device execution times belong to the Engine receipt.
struct HarnessClock {
    started_at: String,
    monotonic: std::time::Instant,
}

struct Interval {
    started_at: String,
    ended_at: String,
    wall_us: Option<u64>,
}

impl HarnessClock {
    fn start() -> Self {
        Self {
            started_at: Utc::now().to_rfc3339(),
            monotonic: std::time::Instant::now(),
        }
    }

    fn finish(self) -> Interval {
        let elapsed = std::time::Instant::now().checked_duration_since(self.monotonic);
        Interval {
            started_at: self.started_at,
            ended_at: Utc::now().to_rfc3339(),
            wall_us: elapsed.and_then(|d| u64::try_from(d.as_micros()).ok()),
        }
    }
}

/// File paths supplied to this CLI describe local bytes. They cannot fill a
/// missing Engine identity, including adapters absent from the v1 receipt.
fn check_files(
    args: &EvalArgs,
    measured: &types::ObservedArtifact,
) -> Result<Option<types::LocalFiles>> {
    if args.weights_path.is_none() && args.tokenizer_path.is_none() && args.adapter_path.is_none() {
        return Ok(None);
    }
    let mut files = types::LocalFiles::default();
    if let Some(path) = args.weights_path.as_deref() {
        let (digest, scheme) = sha256_weights_path(path)?;
        if let Some(expected) = &measured.model_sha256 {
            if expected != &digest || measured.weights_scheme.as_deref() != Some(scheme) {
                bail!("local weights or hash scheme disagree with the Engine receipt");
            }
        }
        files.weights_sha256 = Some(digest);
        files.weights_scheme = Some(scheme.to_owned());
    }
    if let Some(path) = args.tokenizer_path.as_deref() {
        let digest = sha256_file(path)?;
        if measured
            .tokenizer_sha256
            .as_ref()
            .is_some_and(|d| d != &digest)
        {
            bail!("local tokenizer disagrees with the Engine receipt");
        }
        files.tokenizer_sha256 = Some(digest);
    }
    if let Some(path) = args.adapter_path.as_deref() {
        let digest = sha256_file(path)?;
        if measured
            .adapter_sha256
            .as_ref()
            .is_some_and(|d| d != &digest)
        {
            bail!("local adapter disagrees with the Engine receipt");
        }
        files.adapter_sha256 = Some(digest);
    }
    Ok(Some(files))
}

#[allow(clippy::too_many_arguments)]
async fn finalize_engine(
    args: &EvalArgs,
    client: &reqwest::Client,
    api_base: Option<&str>,
    submit_token: Option<&str>,
    model: &str,
    suite: &str,
    rec: types::ParsedEngineReceipt,
    interval: Interval,
    idle_compute_authorized: bool,
) -> Result<EvalReport> {
    let doc = rec
        .canonical_receipt
        .as_ref()
        .context("missing Engine receipt")?;
    let observed = types::ObservedArtifact {
        model_id: rec.model_id,
        engine_version: None,
        served_engine: None,
        quantization: rec.quantization,
        context_length: rec.context_length,
        model_sha256: rec.model_sha256,
        weights_scheme: rec.weights_scheme,
        tokenizer_sha256: rec.tokenizer_sha256,
        adapter_sha256: rec.adapter_sha256,
        engine_revision: rec.engine_revision,
    };
    let checked = if !observed
        .model_id
        .as_deref()
        .is_some_and(|id| engine::matches_model(model, id))
        || doc["suite"]["id"] != suite
    {
        Err(anyhow!(
            "Engine receipt does not match the requested model or suite"
        ))
    } else {
        check_files(args, &observed)
    };
    let files = match checked {
        Ok(files) => files,
        Err(error) => {
            if args.out.is_some() || args.submit {
                return Err(match submit::retain_rejected(args, doc) {
                    Ok(path) => error.context(format!(
                        "Engine measurement rejected. Original receipt retained at {}",
                        path.display()
                    )),
                    Err(save) => error.context(format!(
                        "Engine measurement rejected. Could not preserve receipt: {save}"
                    )),
                });
            }
            return Err(error);
        }
    };
    let named_study = args.study.as_deref().is_some_and(|s| !s.trim().is_empty());
    let study = StudySpec {
        id: suite.to_owned(),
        title: if named_study {
            suite.to_owned()
        } else {
            format!("Canonical Engine Verification ({suite})")
        },
        benchmark: suite.to_owned(),
        split: if named_study { "all" } else { "canonical" }.to_owned(),
        max_tokens: if named_study { 256 } else { 128 },
        temperature: 0.0,
        seed: None,
        // Native v1 reports the dataset digest, with no independent prompt digest.
        prompt_digest: rec
            .prompt_digest
            .filter(|d| Some(d) != rec.dataset_digest.as_ref()),
        dataset_digest: rec.dataset_digest,
        harness_required: named_study,
        source: "hanzo-engine-verify".to_owned(),
    };
    finalize_report(
        args,
        client,
        api_base,
        submit_token,
        model,
        study,
        detect_hardware(),
        interval,
        files,
        rec.questions,
        rec.samples,
        observed,
        rec.harness_commit,
        rec.canonical_receipt,
        idle_compute_authorized,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finalize_report(
    args: &EvalArgs,
    api_client: &reqwest::Client,
    api_base: Option<&str>,
    submit_token: Option<&str>,
    model: &str,
    study: StudySpec,
    hardware: HardwareProvenance,
    interval: Interval,
    local_files: Option<types::LocalFiles>,
    questions: usize,
    samples: Vec<EvalSample>,
    observed: types::ObservedArtifact,
    harness_commit: Option<String>,
    existing_canonical_receipt: Option<Value>,
    idle_compute_authorized: bool,
) -> Result<EvalReport> {
    let Interval {
        started_at,
        ended_at,
        wall_us: harness_wall_us,
    } = interval;
    let succeeded: Vec<&EvalSample> = samples.iter().filter(|s| s.error.is_none()).collect();
    let answered = succeeded.len();
    let graded = succeeded.iter().filter(|s| s.passed.is_some()).count();
    let passed = succeeded.iter().filter(|s| s.passed == Some(true)).count();
    let grading_status = if graded == 0 {
        "ungraded".to_string()
    } else if graded == answered {
        "graded".to_string()
    } else {
        "partial".to_string()
    };
    let completion = if answered == questions && questions > 0 {
        "complete".to_string()
    } else {
        "partial".to_string()
    };
    let pass_rate = if graded > 0 {
        Some((passed as f64) / (graded as f64))
    } else {
        None
    };

    let decode_vals: Vec<f64> = succeeded
        .iter()
        .filter_map(|s| s.decode_tok_per_sec)
        .collect();
    let prefill_vals: Vec<f64> = succeeded
        .iter()
        .filter_map(|s| s.prefill_tok_per_sec)
        .collect();
    let ttft_vals: Vec<u64> = succeeded.iter().filter_map(|s| s.ttft_ms).collect();
    let ttft_f64: Vec<f64> = ttft_vals.iter().map(|&v| v as f64).collect();

    let mean_f64 = |vals: &[f64]| -> Option<f64> {
        if vals.is_empty() {
            None
        } else {
            let m = vals.iter().sum::<f64>() / (vals.len() as f64);
            Some((m * 10.0).round() / 10.0)
        }
    };
    let ttft_mean = if ttft_vals.is_empty() {
        None
    } else {
        Some((ttft_vals.iter().sum::<u64>() as f64 / (ttft_vals.len() as f64)).round() as u64)
    };

    let metrics = EvalMetrics {
        questions,
        answered,
        graded,
        grading_status,
        completion,
        n: answered,
        passed,
        pass_rate,
        pass_rate_ci: wilson_interval(passed, graded),
        decode_tok_per_sec: mean_f64(&decode_vals),
        decode_tok_per_sec_ci: sample_mean_interval(&decode_vals),
        prefill_tok_per_sec: mean_f64(&prefill_vals),
        prefill_tok_per_sec_ci: sample_mean_interval(&prefill_vals),
        ttft_ms: ttft_mean,
        ttft_ms_ci: sample_mean_interval(&ttft_f64),
    };

    let observed_model = observed.model_id.unwrap_or_else(|| model.to_string());
    let canonical = serde_json::to_string(&json!({
        "model": observed_model,
        "study": study.id,
        "benchmark": study.benchmark,
        "questions": metrics.questions,
        "answered": metrics.answered,
        "passed": metrics.passed,
        "completion": metrics.completion,
        "decode_tok_per_sec": metrics.decode_tok_per_sec,
        "prefill_tok_per_sec": metrics.prefill_tok_per_sec,
        "ttft_ms": metrics.ttft_ms,
        "hardware": hardware.gpu,
        "backend": hardware.backend,
        "ended_at": ended_at,
    }))?;

    // NEVER hash model/tokenizer label strings — keep unverified digests as None.
    let provenance = EvalProvenance {
        checkpoint: observed_model.clone(),
        requested_model: (model != observed_model).then(|| model.to_owned()),
        served_engine: observed.served_engine,
        quantization: observed.quantization,
        context_length: observed.context_length,
        model_sha256: observed.model_sha256,
        weights_scheme: observed.weights_scheme,
        tokenizer_sha256: observed.tokenizer_sha256,
        adapter_sha256: observed.adapter_sha256,
        engine_revision: observed.engine_revision,
        harness_commit,
        raw_digest: integrity::sha256_prefixed(&canonical),
    };

    let consent = args.consent();
    anyhow::ensure!(
        study.source != "hanzo-engine-verify" || existing_canonical_receipt.is_some(),
        "missing Engine receipt"
    );
    let verification_receipt = existing_canonical_receipt.or_else(|| {
        integrity::build_canonical_receipt(
            &observed_model,
            observed.engine_version.as_deref()?,
            &study,
            &provenance,
            &started_at,
            &ended_at,
            questions,
            &samples,
            consent.share_raw_samples,
        )
    });

    let run_id = if args.submit {
        // Model labels and study names can contain local paths. Their opaque ID
        // identifies this measurement only. It is never a Cloud Eval arm ID.
        format!(
            "local-{}",
            provenance.raw_digest.trim_start_matches("sha256:")
        )
    } else {
        format!(
            "{}-{}-{}-{}",
            study.benchmark,
            study.split,
            observed_model.replace('/', "-"),
            Utc::now().timestamp_millis()
        )
    };

    let mut report = EvalReport {
        schema_version: RECEIPT_SCHEMA_VERSION.to_string(),
        run_id,
        model: observed_model,
        study,
        started_at,
        ended_at,
        harness_wall_us,
        local_files,
        hardware,
        provenance,
        metrics,
        offline: !args.submit,
        consent,
        idle_compute_authorized,
        verification_receipt,
        submission: None,
        raw_outputs: None,
        output_error: None,
        raw_samples: samples,
    };

    if args.submit {
        let dir = submit::output_dir(args)?;
        let (path, digest) = submit::write_outputs(
            &mut report,
            &dir,
            args.out.is_some() || consent.share_raw_samples,
        )
        .context("cannot preserve local measurements, nothing submitted")?;
        let delivery = async {
            let base = api_base
                .map(|s| s.trim_end_matches('/'))
                .filter(|s| !s.is_empty())
                .context("no Hanzo API origin configured for --submit")?;
            let token = submit_token
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("missing authentication token for --submit")?;
            submit::submit_report(api_client, base, token, &report, &digest).await
        }
        .await
        .with_context(|| {
            format!(
                "private Research delivery unconfirmed, local measurements retained at {}",
                path.display()
            )
        })?;
        report.submission = Some(delivery);
        submit::save_delivery(&report, &dir).with_context(|| format!(
            "private report delivered but could not save delivery receipt, measurements retained at {}", path.display()
        ))?;
    } else if let Some(dir) = args.out.as_deref() {
        if let Err(e) = submit::write_outputs(&mut report, dir, true) {
            let msg = format!("{e:#}");
            eprintln!("warning: outputs not written: {msg}");
            report.output_error = Some(msg);
        }
    }

    Ok(report)
}

fn remote_command(args: &EvalArgs) -> Result<String> {
    submit::validate_submission(args)?;
    validate_selection(args)?;
    if args.share_raw {
        bail!(
            "--share-raw requires local evaluation. Remote jobs cannot request sample disclosure"
        );
    }
    if args.contribute_idle {
        bail!("Remote evaluation cannot forward local idle compute consent");
    }
    if args.out.is_some()
        || args.manifest.is_some()
        || args.weights_path.is_some()
        || args.tokenizer_path.is_some()
        || args.adapter_path.is_some()
        || args.engine_url.is_some()
    {
        bail!("remote evaluation cannot honor local file or engine options");
    }
    let model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .context("a model ID is required for remote evaluation")?;
    // Keep user-supplied labels as individual arguments. In particular a model
    // or study name cannot append a consent flag on the worker.
    let mut argv = vec![
        "hanzo".into(),
        "science".into(),
        "eval".into(),
        model.into(),
    ];
    for (flag, value) in [("--suite", &args.suite), ("--study", &args.study)] {
        if let Some(value) = value.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            anyhow::ensure!(!value.starts_with('-'), "invalid {flag} value");
            argv.extend([flag.to_owned(), value.to_owned()]);
        }
    }
    // The worker may have its own hanzo.toml. Bind the submitter's selection.
    if args.suite.is_none() && args.study.is_none() {
        argv.extend(["--suite".to_owned(), "quick-perf".to_owned()]);
    }
    if let Some(count) = args.samples {
        argv.extend(["--samples".to_owned(), count.to_string()]);
    }
    if args.submit {
        argv.push("--submit".into());
    }
    crate::commands::gpu::format_shell_command(&argv)
}

fn resolve_engine_url(explicit: Option<&str>) -> String {
    if let Some(u) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    if let Ok(u) = std::env::var("HANZO_ENGINE_URL") {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if std::net::TcpStream::connect_timeout(
        &"127.0.0.1:36900".parse().expect("valid loopback addr"),
        Duration::from_millis(120),
    )
    .is_ok()
    {
        return DEFAULT_LOOPBACK_ENGINE_URL.to_string();
    }
    if std::net::TcpStream::connect_timeout(
        &"127.0.0.1:3690".parse().expect("valid loopback addr"),
        Duration::from_millis(120),
    )
    .is_ok()
    {
        return DEFAULT_HANZOD_URL.to_string();
    }
    DEFAULT_LOOPBACK_ENGINE_URL.to_string()
}

/// Forward an embedded Hanzo Gen eval subcommand (`run`, `suites`, `results`, `inspect`, `bench`, `fhe-keygen`, `wedge`) directly in-process.
pub(crate) async fn run_gen_subcommand(verb: &str, rest: Vec<String>) -> Result<()> {
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push(verb.to_string());
    forwarded.extend(rest);
    hanzo_gen::embedded::minimal::cli::run(&forwarded, hanzo_gen::Root::user()).await
}

/// Entrypoint for `hanzo eval <run|suites|results|inspect|bench|fhe-keygen|wedge>` and
/// `hanzo eval <model> [--study <id>] [--manifest <file>] [--submit [--share-raw]]`.
pub async fn run(cfg: &mut Config, mut args: EvalArgs) -> Result<()> {
    if let Some(sub) = args.subcommand {
        let (verb, rest) = match sub {
            EvalSubcommand::Run { args } => ("run", args),
            EvalSubcommand::Suites { args } => ("suites", args),
            EvalSubcommand::Results { args } => ("results", args),
            EvalSubcommand::Inspect { args } => ("inspect", args),
            EvalSubcommand::Bench { args } => ("bench", args),
            EvalSubcommand::FheKeygen { args } => ("fhe-keygen", args),
            EvalSubcommand::Wedge { args } => ("wedge", args),
        };
        return run_gen_subcommand(verb, rest).await;
    }

    submit::validate_submission(&args)?;
    let project = runtime::discover_cwd_project()?;
    if args.model.is_none() {
        args.model = args
            .exec
            .model
            .clone()
            .or_else(|| project.as_ref().and_then(|p| p.config.model.name.clone()));
    }
    let suite_preview = select_project_suite(
        &mut args,
        project
            .as_ref()
            .map(|p| p.config.science.benchmarks.as_slice())
            .unwrap_or_default(),
    )?;

    if args.exec.has_placement_override() {
        let req = args.exec.to_request_with_project(
            "science.eval",
            args.model.clone(),
            false,
            project.as_ref(),
            None,
        )?;
        let (plan, seam) = runtime::resolve_placement_live(cfg, &req).await?;
        if args.exec.dry_run {
            if args.exec.json {
                let mut v = serde_json::to_value(&plan)?;
                if let Some(obj) = v.as_object_mut() {
                    if let Some(ref label) = suite_preview {
                        obj.insert("suite".to_string(), json!(label));
                        obj.insert("selection_required".to_string(), json!(true));
                    } else if let Some(ref suite) = args.suite {
                        obj.insert("suite".to_string(), json!(suite));
                    }
                    if let Some(ref proj) = project {
                        if !proj.config.science.benchmarks.is_empty() {
                            obj.insert(
                                "benchmarks".to_string(),
                                json!(proj.config.science.benchmarks),
                            );
                        }
                    }
                }
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            if suite_preview.is_some() {
                eprintln!("Select one --suite, --study or --manifest before running this plan.");
            }
            return runtime::emit_plan(&plan, false);
        }
        if !matches!(plan.mode, PlacementMode::Local) {
            let seam = seam.ok_or_else(|| {
                anyhow!("remote evaluation requires authentication — run `hanzo login`")
            })?;
            let cmd = remote_command(&args)?;
            let out = dispatch_gpu_queue(
                &seam,
                &GpuQueueDispatchOptions {
                    command: cmd,
                    target: plan.dispatch_target(),
                    min_memory_gb: plan.vram_gib.map(|v| v as f64),
                    max_compute_seconds: plan.timeout_secs,
                    activity_type: Some("research.bench".to_string()),
                    namespace: Some(DEFAULT_FLOW_NAMESPACE.to_string()),
                    study_id: args.study.clone(),
                    wait: plan.watch && !plan.detach,
                    wait_timeout_seconds: plan.timeout_secs,
                    reproducibility: plan.reproducibility.clone(),
                    ..Default::default()
                },
            )
            .await?;
            let receipt = runtime::receipt_from_dispatch(&plan, &out);
            let _ = runtime::jobs::record_last_run(
                &receipt.run_id,
                DEFAULT_FLOW_NAMESPACE,
                Some(&plan.display_target),
                "science.eval",
            );
            return runtime::emit_receipt(&receipt, args.exec.json);
        }
    }

    let token = if args.submit {
        let env_api_key =
            crate::iam::run_credential::current()?.or_else(|| std::env::var("HANZO_API_KEY").ok());
        Some(resolve_submit_token(cfg, env_api_key.as_deref()).await?)
    } else {
        None
    };

    let api_origin = {
        let active = network::active(cfg);
        if active.api.is_empty() {
            None
        } else {
            Some(active.api)
        }
    };
    let engine_url = resolve_engine_url(args.engine_url.as_deref());
    let report = execute_eval(&args, &engine_url, api_origin.as_deref(), token.as_deref()).await?;

    if args.exec.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    report.check_outcome(args.samples)
}
