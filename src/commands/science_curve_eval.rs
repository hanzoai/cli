//! Direct-engine fail-closed 4-suite evaluator, Wilson 95% CI, exact McNemar p,
//! streaming SSE token latency/throughput reader, and WAL fallback spool.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::Args;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{find_checkpoint, validate_suite, PromotionGate, CURVE_SUITES, EXCLUSION_MANIFEST};
use crate::commands::product::Seam;

#[path = "science_curve_panel.rs"]
mod panel;
#[path = "science_curve_report.rs"]
mod report;
#[path = "science_curve_stream.rs"]
mod stream;

const GATEWAY_HOSTS: &[&str] = &[
    "api.hanzo.ai",
    "gateway.hanzo.ai",
    "router.hanzo.ai",
    "cloud.hanzo.ai",
    "llm.hanzo.ai",
    "ai.hanzo.ai",
    "api.openai.com",
    "api.anthropic.com",
];
const ALIAS_MODELS: &[&str] = &["zen7", "zen", "auto", "default"];

#[derive(Args, Debug, Clone)]
pub struct CurveEvalArgs {
    #[arg(long)]
    pub checkpoint: String,
    #[arg(long)]
    pub suite: String,
    #[arg(long = "engine-url")]
    pub engine_url: String,
    #[arg(long = "expected-sha256")]
    pub expected_sha256: String,
    #[arg(long)]
    pub model: String,
    #[arg(long, default_value = "zen-sota-curve")]
    pub study: String,
    /// JSONL panel. Defaults to exact final text. Numeric and choice_last must be explicit.
    #[arg(long)]
    pub items: PathBuf,
    #[arg(long = "baseline-results")]
    pub baseline_results: Option<PathBuf>,
    /// Raise the drift estimate conservatively. Cannot replace missing evidence.
    /// Local drift can block promotion. Only Science evidence can establish a pass.
    #[arg(long = "canary-drift-pp")]
    pub canary_drift_pp: Option<f64>,
    #[arg(long = "max-tokens", default_value_t = 1024)]
    pub max_tokens: u32,
    #[arg(long, default_value_t = 0.0)]
    pub temperature: f64,
    #[arg(long = "top-p", default_value_t = 1.0)]
    pub top_p: f64,
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
    #[arg(long = "timeout-secs", default_value_t = 120)]
    pub timeout_secs: u64,
    /// New private file for full evidence. Only the aggregate is sent to Research.
    #[arg(long)]
    pub out: Option<PathBuf>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MatchedArmSpec {
    pub prompt_digest: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub top_p: f64,
    pub seed: u64,
    pub tools_digest: String,
    pub timeout_secs: u64,
}

impl MatchedArmSpec {
    pub fn verify_matched(&self, o: &Self) -> Result<()> {
        let finite = [self.temperature, o.temperature, self.top_p, o.top_p];
        if !finite.into_iter().all(f64::is_finite) {
            bail!("matched arm parameters must be finite");
        }
        let checks = [
            (self.prompt_digest == o.prompt_digest, "prompt_digest"),
            (self.max_tokens == o.max_tokens, "max_tokens"),
            (
                self.temperature.to_bits() == o.temperature.to_bits(),
                "temperature",
            ),
            (self.top_p.to_bits() == o.top_p.to_bits(), "top_p"),
            (self.seed == o.seed, "seed"),
            (self.tools_digest == o.tools_digest, "tools_digest"),
            (self.timeout_secs == o.timeout_secs, "timeout_secs"),
        ];
        let diffs: Vec<&str> = checks
            .into_iter()
            .filter(|(ok, _)| !ok)
            .map(|(_, k)| k)
            .collect();
        if !diffs.is_empty() {
            bail!("paired arm parameter mismatch: {}", diffs.join(", "));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineIdentity {
    pub base_model_sha256: String,
    #[serde(alias = "engine_version", alias = "build")]
    pub engine_build: String,
    pub model_id: String,
    pub identity_sha256: Option<String>,
    pub weights_sha256: Option<String>,
    pub weights_scheme: Option<String>,
    pub config_sha256: Option<String>,
    pub tokenizer_sha256: Option<String>,
    pub chat_template_sha256: Option<String>,
    pub adapter_sha256: Option<String>,
    pub binary_sha256: Option<String>,
    pub quantization: Option<String>,
    pub runtime_state: Option<Vec<String>>,
}

fn exact() -> String {
    "exact".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalItem {
    pub id: String,
    pub prompt: String,
    #[serde(alias = "expected_answer")]
    pub expected: String,
    #[serde(default = "exact")]
    pub grader: String,
    #[serde(default)]
    pub tools: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleMeasurement {
    pub id: String,
    pub passed: bool,
    pub first_answer_ms: f64,
    pub throughput_tok_s: f64,
    pub wall_ms: f64,
    pub tokens: u64,
    pub request_id: String,
    pub identity_sha256: Option<String>,
    execution: Option<stream::Execution>,
    pub output: String,
}

pub(crate) fn jstr<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .unwrap_or("")
}

pub(crate) fn jrows<'a>(v: &'a Value, keys: &[&str]) -> &'a [Value] {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

#[path = "science_curve_evidence.rs"]
mod evidence;
pub(crate) use evidence::fetch_promotion_gate;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn normalize_sha256_64(raw: &str, field: &str) -> Result<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if !crate::commands::eval::is_valid_sha256_digest(&format!(
        "sha256:{}",
        hex.to_ascii_lowercase()
    )) {
        bail!("{field} must be a 64-hex SHA-256 digest");
    }
    Ok(hex.to_ascii_lowercase())
}

/// Fail-closed DirectEngineOnly check: refuses `api.hanzo.ai`, gateway hosts, and model aliases.
pub fn validate_direct_engine_target(engine_url: &str, model: &str) -> Result<String> {
    let base = engine_url.trim().trim_end_matches('/');
    let url =
        reqwest::Url::parse(base).map_err(|_| anyhow::anyhow!("invalid direct engine URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        bail!(
            "expected the direct engine origin without user information, query, path or fragment"
        );
    }
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || GATEWAY_HOSTS.contains(&host.as_str())
        || host.ends_with(".api.hanzo.ai")
        || host.ends_with(".gateway.hanzo.ai")
    {
        bail!("DirectEngineOnly: refusing gateway host {host:?}");
    }
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() || ALIAS_MODELS.contains(&m.as_str()) || m.contains("api.hanzo.ai") {
        bail!("DirectEngineOnly: refusing gateway/fallback model alias {model:?}");
    }
    Ok(base.to_string())
}

fn direct_client(base: &str, timeout: Duration) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    let url = reqwest::Url::parse(base)?;
    if url.host_str().is_some_and(|s| {
        matches!(s, "localhost" | "[::1]" | "::1")
            || s.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }) {
        b = b.no_proxy();
    }
    b.build().context("building direct engine HTTP client")
}

/// Pre-flight `GET {engine_url}/v1/learning/identity` 64-hex `base_model_sha256` verification.
pub async fn verify_engine_identity(
    engine_url: &str,
    model: &str,
    expected_sha256: &str,
) -> Result<EngineIdentity> {
    let base = validate_direct_engine_target(engine_url, model)?;
    let expected = normalize_sha256_64(expected_sha256, "expected_sha256")?;
    let url = format!("{base}/v1/learning/identity");
    let req = direct_client(&base, Duration::from_secs(15))?
        .get(&url)
        .query(&[("model", model)]);
    let resp = req
        .send()
        .await
        .with_context(|| format!("identity probe failed at {url}"))?;
    if !resp.status().is_success() {
        bail!(
            "identity probe {url} returned HTTP {}",
            resp.status().as_u16()
        );
    }
    let body: Value = resp
        .json()
        .await
        .with_context(|| format!("invalid JSON from {url}"))?;
    let got = normalize_sha256_64(
        jstr(&body, &["base_model_sha256"]),
        "engine base_model_sha256",
    )?;
    if got != expected {
        bail!("checkpoint SHA mismatch at {url}: expected {expected}, got {got}");
    }
    let mut identity: EngineIdentity =
        serde_json::from_value(body).context("invalid learning identity")?;
    if identity.model_id != model || identity.engine_build.trim().is_empty() {
        bail!("missing engine build or unexpected served model");
    }
    identity.base_model_sha256 = got;
    Ok(identity)
}

/// Exact Wilson score 95% confidence interval (`z = 1.959963984540054`).
pub fn wilson_ci_95(passed: usize, total: usize) -> (f64, f64) {
    if total == 0 {
        return (0.0, 1.0);
    }
    const Z: f64 = 1.959_963_984_540_054;
    let (n, z2) = (total as f64, Z * Z);
    let p = (passed as f64 / n).clamp(0.0, 1.0);
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let half = (Z * ((p * (1.0 - p) / n) + (z2 / (4.0 * n * n))).sqrt()) / denom;
    ((center - half).max(0.0), (center + half).min(1.0))
}

/// Exact two-sided McNemar binomial p-value for discordant pairs `(n10, n01)`.
pub fn mcnemar_exact_p(n10: usize, n01: usize) -> f64 {
    let m = n10.saturating_add(n01);
    if m == 0 {
        return 1.0;
    }
    let mut log_term = -(m as f64) * std::f64::consts::LN_2;
    let mut tail = log_term.exp();
    for i in 1..=n10.min(n01) {
        log_term += ((m - i + 1) as f64).ln() - (i as f64).ln();
        tail += log_term.exp();
    }
    (2.0 * tail).min(1.0)
}

async fn stream_chat_completion(
    client: &reqwest::Client,
    base: &str,
    model: &str,
    item: &EvalItem,
    spec: &MatchedArmSpec,
) -> Result<SampleMeasurement> {
    let mut body = json!({
        "model": model,
        "stream": true,
        "passes": 1,
        "drafter": "serial",
        "adaptive_recovery": {"enabled": false},
        "stream_options": { "include_usage": true },
        "max_tokens": spec.max_tokens,
        "temperature": spec.temperature,
        "top_p": spec.top_p,
        "seed": spec.seed,
        "messages": [{ "role": "user", "content": item.prompt }],
    });
    if let Some(tools) = &item.tools {
        body["tools"] = tools.clone();
    }
    let start = Instant::now();
    let req = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&body);
    let mut resp = req.send().await.context("sending streaming completion")?;
    if resp.status().is_redirection() {
        bail!(
            "DirectEngineOnly: refusing HTTP {} redirect from {base}",
            resp.status().as_u16()
        );
    }
    if !resp.status().is_success() {
        bail!("engine completion returned HTTP {}", resp.status().as_u16());
    }
    let header_id = resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let mut response = stream::Completion::default();
    let mut first_answer = None;
    let deadline = start
        .checked_add(Duration::from_secs(spec.timeout_secs))
        .context("timeout exceeds the clock range")?;
    while let Some(chunk) = tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        resp.chunk(),
    )
    .await??
    {
        response.push(&chunk)?;
        if !response.answer.is_empty() && first_answer.is_none() {
            first_answer = Some(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    let elapsed = start.elapsed();
    if elapsed > Duration::from_secs(spec.timeout_secs) {
        bail!("response exceeded the recorded time budget");
    }
    let wall_ms = elapsed.as_secs_f64() * 1000.0;
    let tokens = response.finish()?;
    if response.model.as_deref().is_some_and(|id| id != model) {
        bail!("completion came from a different model");
    }
    if tokens > u64::from(spec.max_tokens) {
        bail!("response exceeded the recorded token budget");
    }
    if wall_ms <= 0.0 {
        bail!("no measurable response duration");
    }
    Ok(SampleMeasurement {
        id: item.id.clone(),
        passed: item.grade(&response.answer)?,
        first_answer_ms: first_answer.context("missing time to first answer text")?,
        throughput_tok_s: tokens as f64 / (wall_ms / 1000.0),
        wall_ms,
        tokens,
        request_id: response
            .id
            .or(header_id)
            .context("missing engine request ID")?,
        identity_sha256: response.identity,
        execution: response.execution,
        output: response.answer,
    })
}

// POST /v1/science/runs registers planned work. It cannot attest a local
// score. Attach a private report under Research and read its bytes back.
async fn file_report(
    seam: &Seam,
    payload: &Value,
    out: Option<&Path>,
    wal_dir: &Path,
) -> Result<Value> {
    let bytes = serde_json::to_vec_pretty(payload)?;
    let local_digest = sha256_hex(&bytes);
    let file = out
        .map(Path::to_owned)
        .unwrap_or_else(|| wal_dir.join("curve").join(format!("{local_digest}.json")));
    report::save_private(&file, &bytes)?;
    let report = report::Report::new(payload, &bytes)?;
    let write = seam
        .send_json(
            Method::POST,
            "/v1/research/artifacts",
            &[],
            Some(report.request.clone()),
            "file private curve report",
        )
        .await;
    let mut result = json!({
        "filed": false, "report_filed": false, "report_sha256": report.digest,
        "local_file": file, "sha256": local_digest, "run": report.summary,
    });
    let problem = match write {
        Ok(ack) if report.verify_ack(&ack).is_ok() => {
            match crate::commands::science::fetch_artifact(seam, &report.digest).await {
                Ok(read) if read == report.bytes => {
                    result["report_filed"] = json!(true);
                    result["report_ref"] = ack["ref"].clone();
                    return Ok(result);
                }
                _ => "Research report readback failed".to_string(),
            }
        }
        Ok(_) => "Research report acknowledgment did not match".to_string(),
        Err(err) => match crate::commands::product::http_status_error(&err) {
            Some(h) => format!("Research report request returned HTTP {}", h.status),
            None => "Research report delivery unconfirmed".to_string(),
        },
    };
    let spool = wal_dir.join(format!("curve-report-{}.json", report.digest));
    report::save_private(&spool, &serde_json::to_vec(&report.request)?)?;
    result["spooled_wal"] = json!(spool);
    result["error"] = json!(problem);
    Ok(result)
}

pub(crate) async fn eval_curve(seam: &Seam, args: &CurveEvalArgs, wal_dir: &Path) -> Result<Value> {
    let target = find_checkpoint(&args.checkpoint)?;
    target.verify_model(&args.model)?;
    if let Some(out) = &args.out {
        if out.try_exists()? || out.is_symlink() {
            bail!("choose a new path for private curve evidence");
        }
    }
    let suite = validate_suite(&args.suite)?;
    let base = validate_direct_engine_target(&args.engine_url, &args.model)?;
    if args.study.chars().any(char::is_control)
        || args.study.trim().is_empty()
        || args.study.trim() != args.study
        || args.study.contains(['/', '\\'])
        || args.seed > i64::MAX as u64
        || args.max_tokens == 0
        || args.timeout_secs == 0
        || Instant::now()
            .checked_add(Duration::from_secs(args.timeout_secs))
            .is_none()
        || !args.temperature.is_finite()
        || args.temperature < 0.0
        || !(args.top_p > 0.0 && args.top_p <= 1.0)
    {
        bail!("invalid study or decoding budget");
    }
    let panel = panel::Panel::parse(&std::fs::read_to_string(&args.items)?)?;
    let arm_spec = MatchedArmSpec {
        prompt_digest: panel.prompts.clone(),
        max_tokens: args.max_tokens,
        temperature: args.temperature,
        top_p: args.top_p,
        seed: args.seed,
        tools_digest: panel.tools.clone(),
        timeout_secs: args.timeout_secs,
    };
    let baseline = args
        .baseline_results
        .as_ref()
        .map(|path| {
            panel::Baseline::read(&std::fs::read(path)?, &args.study, suite, &panel, &arm_spec)
        })
        .transpose()?;
    if target.gated_by_10k {
        fetch_promotion_gate(seam, &args.study, args.canary_drift_pp)
            .await?
            .check(target.id)?;
    }
    // Direct Engine URLs are caller-selected. Hanzo IAM credentials stay on
    // the authenticated Science and Research transport.
    let identity = verify_engine_identity(&base, &args.model, &args.expected_sha256).await?;
    if let Some(previous) = &baseline {
        previous.check_engine(&identity)?;
    }
    let client = direct_client(&base, Duration::from_secs(args.timeout_secs))?;
    let mut samples = Vec::with_capacity(panel.items.len());
    let mut problem = None;
    let mut requests = HashSet::new();
    for item in &panel.items {
        let sample =
            match stream_chat_completion(&client, &base, &args.model, item, &arm_spec).await {
                Ok(sample) => sample,
                Err(err) => {
                    problem = Some(("incomplete_response", err));
                    break;
                }
            };
        if sample.identity_sha256.is_some() && sample.identity_sha256 != identity.identity_sha256 {
            problem = Some((
                "checkpoint_changed",
                anyhow::anyhow!("served checkpoint changed"),
            ));
            break;
        }
        if sample.request_id.is_empty()
            || sample.request_id.trim() != sample.request_id
            || !requests.insert(sample.request_id.clone())
            || (baseline.is_some() && sample.execution.is_none())
        {
            problem = Some((
                "invalid_execution",
                anyhow::anyhow!("missing execution evidence or duplicate request"),
            ));
            break;
        }
        samples.push(sample);
    }
    let n = samples.len();
    let mut execution_evidence_complete = false;
    let mut mcnemar = None;
    // A legacy text-only stream can support an exploratory diagnostic. Never
    // downgrade a partial or contradictory execution record to a text-only run.
    if problem.is_none() && (baseline.is_some() || samples.iter().any(|s| s.execution.is_some())) {
        match panel.measure(&samples, &identity, &arm_spec) {
            Err(err) => problem = Some(("invalid_execution", err)),
            Ok(measured) => {
                execution_evidence_complete = true;
                if let Some(b) = baseline {
                    match b.compare(measured, &identity) {
                        Ok(result) => mcnemar = Some(result),
                        Err(err) => problem = Some(("incomparable_pair", err)),
                    }
                }
            }
        }
    }
    let run_id = format!(
        "{}-{}-{}-{}",
        args.study,
        target.id,
        suite,
        Utc::now().timestamp_millis()
    );
    let mut receipt = json!({
        "schema": panel::SCHEMA,
        "grading_digest": panel.grading,
        "completion": if problem.is_none() { "complete" } else { "failed" },
        "planned": panel.items.len(),
        "run_id": run_id,
        "study_id": args.study,
        "benchmark_id": suite,
        "candidate_id": target.id,
        "mode": "exploratory",
        "qualification_status": "unverified_exploratory",
        "execution_evidence_complete": execution_evidence_complete,
        "publishable": false,
        "trainable": false,
        "exclusion_manifest": EXCLUSION_MANIFEST,
        "engine_identity": identity,
        "arm_spec": arm_spec,
        "n": n,
        "samples": samples,
    });
    if let Some((reason, err)) = problem {
        // A partial panel has no score. Keep the successful responses for
        // diagnosis and file only the failure category, never the raw error.
        receipt["failure"] = json!(reason);
        let saved = file_report(seam, &receipt, args.out.as_deref(), wal_dir).await?;
        return Err(err).with_context(|| {
            format!(
                "curve stopped after {n} of {} responses. Private evidence {}. Report verified: {}",
                panel.items.len(),
                saved["local_file"],
                saved["report_filed"]
            )
        });
    }
    let passed = samples.iter().filter(|s| s.passed).count();
    let mut latencies: Vec<f64> = samples.iter().map(|s| s.first_answer_ms).collect();
    latencies.sort_by(f64::total_cmp);
    let upper = latencies.len() / 2;
    receipt["passed"] = json!(passed);
    receipt["pass_rate"] = json!(passed as f64 / n as f64);
    receipt["wilson_95_ci"] = json!(wilson_ci_95(passed, n));
    receipt["mcnemar"] = json!(mcnemar);
    receipt["first_answer_ms_p50"] = json!((latencies[upper] + latencies[(n - 1) / 2]) / 2.0);
    receipt["throughput_tok_s_mean"] =
        json!(samples.iter().map(|s| s.throughput_tok_s).sum::<f64>() / n as f64);
    receipt["wall_ms_total"] = json!(samples.iter().map(|s| s.wall_ms).sum::<f64>());
    file_report(seam, &receipt, args.out.as_deref(), wal_dir).await
}
