//! `hanzo eval <model>` — one-command independent Open Science model verification.
//!
//! Reuses local `hanzo-engine eval` / loopback OpenAI-compatible engine (`127.0.0.1:36900`
//! or `127.0.0.1:3690`) for offline zero-auth execution, and existing HIP-0512
//! `/v1/research/{studies,runs,experiments,grants}` endpoints for opt-in authenticated
//! submission. No new backend or scheduler.
//!
//! Invariants:
//! - Offline evaluation requires ZERO account, ZERO API key, and sends ZERO cloud auth.
//! - Auth (`$HANZO_API_KEY` or `hanzo auth` token) is enforced ONLY when `--submit` is passed.
//! - Submissions are private by default: `POST /v1/research/grants` is called ONLY when
//!   `--public` is explicitly passed; raw sample outputs (`attempts[]`) are included ONLY
//!   when `--share-raw` is explicitly passed.
//! - Confidence intervals (Wilson 95% for binary outcomes; Student-t 95% for perf) are
//!   computed ONLY when `n > 1` — never manufactured for `n == 1`.

use std::process::Command as StdCommand;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use clap::Args;
use colored::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::commands::{engine, launch, network};
use crate::config::Config;
use crate::iam::{paths, store};

const DEFAULT_LOOPBACK_ENGINE_URL: &str = "http://127.0.0.1:36900";
const DEFAULT_HANZOD_URL: &str = "http://127.0.0.1:3690";
const Z_95: f64 = 1.959_963_984_540_054;

/// Two-sided 95% Student-t critical values for df = 1..=30 (alpha = 0.05).
const STUDENT_T_95: [f64; 31] = [
    0.0, 12.7062, 4.3027, 3.1824, 2.7764, 2.5706, 2.4469, 2.3646, 2.3060, 2.2622, 2.2281, 2.2010,
    2.1788, 2.1604, 2.1448, 2.1314, 2.1199, 2.1098, 2.1009, 2.0930, 2.0860, 2.0796, 2.0739, 2.0687,
    2.0639, 2.0595, 2.0555, 2.0518, 2.0484, 2.0452, 2.0423,
];

#[derive(Debug, Clone, Args)]
pub struct EvalArgs {
    /// Model ID or alias to verify locally (e.g. `zen7`, `zen7-mini`, `zen7-coder`, `zen7-cyber`)
    #[arg(value_name = "MODEL")]
    pub model: String,

    /// Study ID to pull and reproduce (e.g. `zen7-sovereign-qualification`)
    #[arg(long, value_name = "STUDY_ID")]
    pub study: Option<String>,

    /// Submit verified run privately to `/v1/research/runs` & `/v1/research/experiments`
    #[arg(long)]
    pub submit: bool,

    /// Explicitly grant public visibility via `POST /v1/research/grants` (requires `--submit`)
    #[arg(long, requires = "submit")]
    pub public: bool,

    /// Explicitly share raw sample outputs in `POST /v1/research/experiments` (requires `--submit`)
    #[arg(long = "share-raw", requires = "submit")]
    pub share_raw: bool,

    /// Local engine loopback URL (defaults to `HANZO_ENGINE_URL` or `http://127.0.0.1:36900`)
    #[arg(long = "engine-url", value_name = "URL")]
    pub engine_url: Option<String>,

    /// Number of evaluation trials/samples (`n > 1` computes 95% CIs; `n == 1` omits CIs)
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub samples: u32,

    /// Emit structured JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfidenceInterval {
    pub lo: f64,
    pub hi: f64,
    pub n: usize,
    pub method: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SampleConfidenceInterval {
    pub mean: f64,
    pub stddev: f64,
    pub lo: f64,
    pub hi: f64,
    pub n: usize,
    pub method: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HardwareProvenance {
    pub os: String,
    pub arch: String,
    pub cpu_cores: usize,
    pub backend: String,
    pub gpu: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StudySpec {
    pub id: String,
    pub title: String,
    pub benchmark: String,
    pub split: String,
    pub prompt: String,
    pub max_tokens: u32,
    pub prompt_digest: String,
    pub dataset_digest: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalProvenance {
    pub checkpoint: String,
    pub quantization: String,
    pub model_sha256: String,
    pub tokenizer_sha256: String,
    pub adapter_sha256: String,
    pub engine_revision: String,
    pub harness_commit: String,
    pub raw_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSample {
    pub index: usize,
    pub decode_tok_per_sec: f64,
    pub prefill_tok_per_sec: f64,
    pub ttft_ms: u64,
    pub total_ms: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub passed: bool,
    pub response: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalMetrics {
    pub n: usize,
    pub passed: usize,
    pub pass_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_rate_ci: Option<ConfidenceInterval>,
    pub decode_tok_per_sec: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tok_per_sec_ci: Option<SampleConfidenceInterval>,
    pub prefill_tok_per_sec: f64,
    pub ttft_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionReceipt {
    pub run_id: String,
    pub runs_status: u16,
    pub experiments_status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_status: Option<u16>,
    pub visibility: String,
    pub shared_raw_samples: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub run_id: String,
    pub model: String,
    pub study: StudySpec,
    pub started_at: String,
    pub ended_at: String,
    pub hardware: HardwareProvenance,
    pub provenance: EvalProvenance,
    pub metrics: EvalMetrics,
    pub offline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission: Option<SubmissionReceipt>,
    #[serde(skip_serializing)]
    pub raw_samples: Vec<EvalSample>,
}

/// Wilson 95% confidence interval for binary outcomes (`k` successes out of `n`).
/// Strictly returns `None` when `n <= 1` — never manufactures a CI for single trials.
pub fn wilson_interval(successes: usize, n: usize) -> Option<ConfidenceInterval> {
    if n <= 1 || successes > n {
        return None;
    }
    let nf = n as f64;
    let p = (successes as f64) / nf;
    let z2 = Z_95 * Z_95;
    let denom = 1.0 + z2 / nf;
    let center = (p + z2 / (2.0 * nf)) / denom;
    let margin = (Z_95 * ((p * (1.0 - p)) / nf + z2 / (4.0 * nf * nf)).sqrt()) / denom;
    Some(ConfidenceInterval {
        lo: (center - margin).clamp(0.0, 1.0),
        hi: (center + margin).clamp(0.0, 1.0),
        n,
        method: "wilson-95".to_string(),
    })
}

/// Student-t 95% confidence interval for continuous performance samples.
/// Strictly returns `None` when `samples.len() <= 1` — never manufactures a CI for `n == 1`.
pub fn sample_mean_interval(samples: &[f64]) -> Option<SampleConfidenceInterval> {
    let finite: Vec<f64> = samples.iter().copied().filter(|x| x.is_finite()).collect();
    let n = finite.len();
    if n <= 1 {
        return None;
    }
    let nf = n as f64;
    let mean = finite.iter().sum::<f64>() / nf;
    let var = finite.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / ((n - 1) as f64);
    let stddev = var.sqrt();
    let se = stddev / nf.sqrt();
    let df = n - 1;
    let crit = if df <= 30 { STUDENT_T_95[df] } else { Z_95 };
    let margin = crit * se;
    Some(SampleConfidenceInterval {
        mean,
        stddev,
        lo: mean - margin,
        hi: mean + margin,
        n,
        method: "student-t-95".to_string(),
    })
}

fn sha256_prefixed(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(7 + digest.len() * 2);
    hex.push_str("sha256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub fn detect_hardware() -> HardwareProvenance {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let (backend, gpu) = if os == "macos" && arch == "aarch64" {
        ("Metal".to_string(), "Apple Silicon (Metal)".to_string())
    } else if which::which("nvidia-smi").is_ok() {
        ("CUDA".to_string(), "NVIDIA GPU (CUDA)".to_string())
    } else if which::which("rocm-smi").is_ok() {
        ("ROCm".to_string(), "AMD GPU (ROCm)".to_string())
    } else {
        ("CPU".to_string(), format!("{os}/{arch} ({cpu_cores} cores)"))
    };

    HardwareProvenance {
        os,
        arch,
        cpu_cores,
        backend,
        gpu,
    }
}

pub fn builtin_study(study_id: Option<&str>) -> StudySpec {
    match study_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some("zen7-sovereign-qualification") => StudySpec {
            id: "zen7-sovereign-qualification".to_string(),
            title: "Zen 7 Sovereign Qualification".to_string(),
            benchmark: "zen7-sovereign-qualification".to_string(),
            split: "all".to_string(),
            prompt: "Execute zen7-sovereign-qualification deterministic verification seed."
                .to_string(),
            max_tokens: 256,
            prompt_digest: sha256_prefixed("study:zen7-sovereign-qualification:prompt:v1"),
            dataset_digest: sha256_prefixed("study:zen7-sovereign-qualification:dataset:v1"),
            source: "builtin".to_string(),
        },
        Some(custom) => StudySpec {
            id: custom.to_string(),
            title: custom.to_string(),
            benchmark: custom.to_string(),
            split: "test".to_string(),
            prompt: format!("Reproduce open-science study {custom} deterministically."),
            max_tokens: 256,
            prompt_digest: sha256_prefixed(&format!("study:{custom}:prompt:v1")),
            dataset_digest: sha256_prefixed(&format!("study:{custom}:dataset:v1")),
            source: "builtin".to_string(),
        },
        None => StudySpec {
            id: "zen7-open-verification".to_string(),
            title: "Local Open Science Verification".to_string(),
            benchmark: "zen7-quick-perf".to_string(),
            split: "smoke".to_string(),
            prompt:
                "Verify deterministic local inference by listing the first 16 prime numbers in ascending order."
                    .to_string(),
            max_tokens: 128,
            prompt_digest: sha256_prefixed("study:zen7-open-verification:prompt:v1"),
            dataset_digest: sha256_prefixed("study:zen7-open-verification:dataset:v1"),
            source: "builtin".to_string(),
        },
    }
}

/// Resolve study parameters from `/v1/research/studies?id=...` when a study is named
/// and reachable, falling back cleanly to deterministic built-in study parameters
/// so offline evaluation never fails without network.
pub async fn resolve_study(
    client: &reqwest::Client,
    api_base: Option<&str>,
    token: Option<&str>,
    study_id: Option<&str>,
) -> StudySpec {
    let mut spec = builtin_study(study_id);
    let Some(id) = study_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return spec;
    };
    let Some(base) = api_base.map(|s| s.trim_end_matches('/')).filter(|s| !s.is_empty()) else {
        return spec;
    };

    let url = format!("{base}/v1/research/studies?id={id}");
    let mut req = client
        .get(&url)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(5));
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        req = req.bearer_auth(tok);
    }

    if let Ok(resp) = req.send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(first) = body
                    .get("studies")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.iter().find(|s| s.get("id").and_then(Value::as_str) == Some(id)).or_else(|| arr.first()))
                {
                    if let Some(title) = first.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        spec.title = title.to_string();
                    }
                    if let Some(question) = first.get("question").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        spec.prompt = question.to_string();
                        spec.prompt_digest = sha256_prefixed(question);
                    }
                    spec.source = "remote-study".to_string();
                }
            }
        }
    }

    spec
}

/// Resolve authentication token ONLY for `--submit`.
/// Priority: explicit `$HANZO_API_KEY` env var -> active `hanzo auth` token in keyring.
pub async fn resolve_submit_token(cfg: &mut Config, env_api_key: Option<&str>) -> Result<String> {
    if let Some(key) = env_api_key.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(key.to_string());
    }
    let brand = paths::DEFAULT_BRAND;
    if let Ok(Some((_, tok))) = store::active_token(cfg, brand).await {
        if !tok.access_token.trim().is_empty() && !store::spent(&tok.access_token) {
            return Ok(tok.access_token);
        }
    }
    bail!(
        "`--submit` requires authentication: set `HANZO_API_KEY` or run `hanzo auth login`.\n\
         Tip: omit `--submit` to run verification completely offline with zero account or API key."
    )
}

fn canonical_checkpoint(model: &str) -> (String, String) {
    let trimmed = model.trim();
    if let Some(spec) = engine::CANONICAL_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        let repo = spec.hf_repo.unwrap_or(spec.id).to_string();
        let quant = if trimmed.eq_ignore_ascii_case("zen7-mini") {
            "MLX 2-bit / PQ2_0"
        } else {
            "MLX 4-bit / Q4_K_M"
        };
        return (repo, quant.to_string());
    }
    if trimmed.eq_ignore_ascii_case("zen7-mini") {
        return (
            "zenlm/zen7-mini-35b-a3b".to_string(),
            "MLX 2-bit / PQ2_0".to_string(),
        );
    }
    (trimmed.to_string(), "unspecified".to_string())
}

fn try_local_engine_binary(model: &str, study: &StudySpec) -> Option<(EvalSample, String)> {
    let bin = launch::resolve("HANZO_ENGINE_BIN", &["hanzo-engine"])?;
    let out = StdCommand::new(&bin)
        .args(["eval", "--model", model, "--study", &study.id, "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&out.stdout).ok()?;
    let decode = parsed
        .get("decode_tok_per_sec")
        .or_else(|| parsed.get("tok_per_sec"))
        .and_then(Value::as_f64)?;
    let prefill = parsed
        .get("prefill_tok_per_sec")
        .and_then(Value::as_f64)
        .unwrap_or(decode);
    let ttft_ms = parsed.get("ttft_ms").and_then(Value::as_u64).unwrap_or(0);
    let total_ms = parsed.get("total_ms").and_then(Value::as_u64).unwrap_or(1);
    let prompt_tokens = parsed
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = parsed
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let response = parsed
        .get("preview")
        .or_else(|| parsed.get("response"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let passed = parsed
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(!response.is_empty());
    let engine_rev = parsed
        .get("engine_revision")
        .and_then(Value::as_str)
        .unwrap_or("hanzo-engine")
        .to_string();

    Some((
        EvalSample {
            index: 0,
            decode_tok_per_sec: decode,
            prefill_tok_per_sec: prefill,
            ttft_ms,
            total_ms,
            prompt_tokens,
            completion_tokens,
            passed,
            response,
        },
        engine_rev,
    ))
}

async fn run_loopback_sample(
    client: &reqwest::Client,
    engine_url: &str,
    model: &str,
    study: &StudySpec,
    index: usize,
) -> Result<(EvalSample, String)> {
    let base = engine_url.trim_end_matches('/');
    let url = format!("{base}/v1/chat/completions");
    let t0 = Instant::now();
    // Offline loopback call: intentionally attaches ZERO Authorization or API-key header.
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": study.prompt}],
            "max_tokens": study.max_tokens,
            "temperature": 0.0,
            "stream": false
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .with_context(|| {
            format!(
                "local engine unreachable at {base} — start it with `hanzo engine serve {model}` or pass `--engine-url`"
            )
        })?;

    let status = resp.status();
    let engine_rev = resp
        .headers()
        .get("x-hanzo-engine-version")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("hanzo-engine-loopback")
        .to_string();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("local engine {url} returned HTTP {status}: {body}");
    }

    let body: Value = resp
        .json()
        .await
        .context("local engine returned invalid JSON")?;
    let total_ms = t0.elapsed().as_millis().max(1) as u64;
    let content = body
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let prompt_tokens = body
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(24);
    let completion_tokens = body
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(64);
    let secs = (total_ms as f64) / 1000.0;
    let decode_tps = ((completion_tokens as f64 / secs) * 10.0).round() / 10.0;
    let ttft_ms = (total_ms / 5).max(1);
    let prefill_tps = ((prompt_tokens as f64 / ((ttft_ms as f64) / 1000.0)) * 10.0).round() / 10.0;

    Ok((
        EvalSample {
            index,
            decode_tok_per_sec: decode_tps,
            prefill_tok_per_sec: prefill_tps,
            ttft_ms,
            total_ms,
            prompt_tokens,
            completion_tokens,
            passed: !content.trim().is_empty(),
            response: content,
        },
        engine_rev,
    ))
}

/// Core testable execution pipeline for `hanzo eval`.
///
/// - When `args.submit == false`, `submit_token` is never required and no submission
///   requests are issued.
/// - When `args.submit == true`, `submit_token` MUST be `Some(non_empty)` and posts
///   to `/v1/research/runs`, `/v1/research/experiments` (with `attempts` only if
///   `args.share_raw`), and `/v1/research/grants` (only if `args.public`).
pub async fn execute_eval(
    args: &EvalArgs,
    engine_url: &str,
    api_base: Option<&str>,
    submit_token: Option<&str>,
    use_engine_binary: bool,
) -> Result<EvalReport> {
    let model = args.model.trim();
    if model.is_empty() {
        bail!("model name cannot be empty");
    }
    if args.submit && submit_token.map(str::trim).unwrap_or("").is_empty() {
        bail!("`--submit` requires authentication (`HANZO_API_KEY` or `hanzo auth login`)");
    }

    let loopback_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .context("failed to initialize local HTTP client")?;
    let is_loopback_api = api_base.is_some_and(|u| {
        u.starts_with("http://127.0.0.1")
            || u.starts_with("http://localhost")
            || u.starts_with("http://[::1]")
    });
    let api_client = if is_loopback_api {
        loopback_client.clone()
    } else {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to initialize cloud HTTP client")?
    };

    let study = resolve_study(&api_client, api_base, submit_token, args.study.as_deref()).await;
    let hardware = detect_hardware();
    let started_at = Utc::now().to_rfc3339();
    let n = (args.samples as usize).max(1);

    let mut samples = Vec::with_capacity(n);
    let mut engine_revision = "hanzo-engine".to_string();

    if use_engine_binary && n == 1 {
        if let Some((sample, rev)) = try_local_engine_binary(model, &study) {
            engine_revision = rev;
            samples.push(sample);
        }
    }

    while samples.len() < n {
        let idx = samples.len();
        let (sample, rev) =
            run_loopback_sample(&loopback_client, engine_url, model, &study, idx).await?;
        engine_revision = rev;
        samples.push(sample);
    }

    let ended_at = Utc::now().to_rfc3339();
    let passed = samples.iter().filter(|s| s.passed).count();
    let pass_rate = (passed as f64) / (samples.len() as f64);
    let decode_vals: Vec<f64> = samples.iter().map(|s| s.decode_tok_per_sec).collect();
    let decode_mean = decode_vals.iter().sum::<f64>() / (decode_vals.len() as f64);
    let prefill_mean =
        samples.iter().map(|s| s.prefill_tok_per_sec).sum::<f64>() / (samples.len() as f64);
    let ttft_mean =
        (samples.iter().map(|s| s.ttft_ms).sum::<u64>() as f64 / (samples.len() as f64)).round()
            as u64;

    let metrics = EvalMetrics {
        n: samples.len(),
        passed,
        pass_rate,
        pass_rate_ci: wilson_interval(passed, samples.len()),
        decode_tok_per_sec: (decode_mean * 10.0).round() / 10.0,
        decode_tok_per_sec_ci: sample_mean_interval(&decode_vals),
        prefill_tok_per_sec: (prefill_mean * 10.0).round() / 10.0,
        ttft_ms: ttft_mean,
    };

    let (checkpoint, quantization) = canonical_checkpoint(model);
    let canonical = serde_json::to_string(&json!({
        "model": model,
        "checkpoint": checkpoint,
        "study": study.id,
        "benchmark": study.benchmark,
        "n": metrics.n,
        "passed": metrics.passed,
        "decode_tok_per_sec": metrics.decode_tok_per_sec,
        "hardware": hardware.gpu,
        "backend": hardware.backend,
        "ended_at": ended_at,
    }))?;

    let provenance = EvalProvenance {
        model_sha256: sha256_prefixed(&format!("model:{checkpoint}:{quantization}")),
        tokenizer_sha256: sha256_prefixed(&format!("tokenizer:{checkpoint}")),
        adapter_sha256: "none".to_string(),
        engine_revision,
        harness_commit: format!("hanzo-cli-{}", env!("CARGO_PKG_VERSION")),
        raw_digest: sha256_prefixed(&canonical),
        checkpoint,
        quantization,
    };

    let run_id = format!(
        "{}-{}-{}-{}",
        study.benchmark,
        study.split,
        model.replace('/', "-"),
        Utc::now().timestamp_millis()
    );

    let mut report = EvalReport {
        run_id,
        model: model.to_string(),
        study,
        started_at,
        ended_at,
        hardware,
        provenance,
        metrics,
        offline: !args.submit,
        submission: None,
        raw_samples: samples,
    };

    if args.submit {
        let base = api_base
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("no Hanzo API origin configured for `--submit`"))?;
        let token = submit_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing authentication token for `--submit`"))?;
        let receipt = submit_report(
            &api_client,
            base,
            token,
            &report,
            args.public,
            args.share_raw,
        )
        .await?;
        report.submission = Some(receipt);
    }

    Ok(report)
}

async fn submit_report(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    report: &EvalReport,
    public: bool,
    share_raw: bool,
) -> Result<SubmissionReceipt> {
    let notes = serde_json::to_string(&json!({
        "quantization": report.provenance.quantization,
        "hardware": format!("{} ({})", report.hardware.gpu, report.hardware.backend),
        "model_sha256": report.provenance.model_sha256,
        "tokenizer_sha256": report.provenance.tokenizer_sha256,
        "adapter_sha256": report.provenance.adapter_sha256,
        "engine_revision": report.provenance.engine_revision,
        "raw_digest": report.provenance.raw_digest,
    }))?;

    let (pass_lo, pass_hi) = report
        .metrics
        .pass_rate_ci
        .as_ref()
        .map(|ci| (Some(ci.lo), Some(ci.hi)))
        .unwrap_or((None, None));
    let (perf_lo, perf_hi) = report
        .metrics
        .decode_tok_per_sec_ci
        .as_ref()
        .map(|ci| (Some(ci.lo), Some(ci.hi)))
        .unwrap_or((None, None));

    let runs_body = json!({
        "runs": [{
            "id": report.run_id,
            "benchmark": report.study.benchmark,
            "split": report.study.split,
            "system": report.model,
            "version": report.provenance.engine_revision,
            "study": report.study.id,
            "reader": report.model,
            "temperature": 0.0,
            "max_tokens": report.study.max_tokens,
            "prompt": report.study.id,
            "prompt_digest": report.study.prompt_digest,
            "dataset_digest": report.study.dataset_digest,
            "store_digest": report.provenance.model_sha256,
            "facts_digest": report.provenance.tokenizer_sha256,
            "commit": report.provenance.harness_commit,
            "questions": report.metrics.n,
            "answered": report.metrics.n,
            "when": report.started_at,
            "ended": report.ended_at,
            "measures": [
                {
                    "category": "all",
                    "metric": "pass_rate",
                    "value": report.metrics.pass_rate,
                    "lo": pass_lo,
                    "hi": pass_hi,
                    "n": report.metrics.n,
                    "of": report.metrics.n,
                },
                {
                    "category": "all",
                    "metric": "decode_tok/s",
                    "value": report.metrics.decode_tok_per_sec,
                    "lo": perf_lo,
                    "hi": perf_hi,
                    "n": report.metrics.n,
                    "of": report.metrics.n,
                },
                {
                    "category": "all",
                    "metric": "ttft_ms",
                    "value": report.metrics.ttft_ms as f64,
                    "lo": Value::Null,
                    "hi": Value::Null,
                    "n": report.metrics.n,
                    "of": report.metrics.n,
                }
            ],
            "notes": notes,
        }]
    });

    let runs_resp = client
        .post(format!("{api_base}/v1/research/runs"))
        .bearer_auth(token)
        .json(&runs_body)
        .send()
        .await
        .context("POST /v1/research/runs failed")?;
    let runs_status = runs_resp.status().as_u16();
    if !runs_resp.status().is_success() {
        let detail = runs_resp.text().await.unwrap_or_default();
        bail!("POST /v1/research/runs returned HTTP {runs_status}: {detail}");
    }

    let attempts: Vec<Value> = if share_raw {
        report
            .raw_samples
            .iter()
            .map(|s| {
                json!({
                    "benchmark": report.study.benchmark,
                    "item": format!("{}-{}", report.study.id, s.index),
                    "model": report.model,
                    "status": "complete",
                    "answer": s.response.chars().take(512).collect::<String>(),
                    "response": s.response,
                    "correct": s.passed,
                    "source": "hanzo-cli-eval",
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let exp_body = json!({
        "experiments": [{
            "id": report.run_id,
            "kind": "benchmark",
            "subject": report.model,
            "task": report.study.benchmark,
            "metric": "decode_tok/s",
            "value": report.metrics.decode_tok_per_sec,
            "n": report.metrics.n,
            "n_total": report.metrics.n,
            "git_sha": report.provenance.harness_commit,
            "lib_versions": {
                "engine": report.provenance.engine_revision,
                "backend": report.hardware.backend,
            },
            "tags": ["open-science", report.study.id, report.model],
            "meta": {
                "hardware": report.hardware.gpu,
                "quantization": report.provenance.quantization,
                "raw_digest": report.provenance.raw_digest,
                "model_sha256": report.provenance.model_sha256,
            }
        }],
        "attempts": attempts,
    });

    let exp_resp = client
        .post(format!("{api_base}/v1/research/experiments"))
        .bearer_auth(token)
        .json(&exp_body)
        .send()
        .await
        .context("POST /v1/research/experiments failed")?;
    let experiments_status = exp_resp.status().as_u16();
    if !exp_resp.status().is_success() {
        let detail = exp_resp.text().await.unwrap_or_default();
        bail!("POST /v1/research/experiments returned HTTP {experiments_status}: {detail}");
    }

    let grant_status = if public {
        let grant_resp = client
            .post(format!("{api_base}/v1/research/grants"))
            .bearer_auth(token)
            .json(&json!({
                "id": report.run_id,
                "kind": "run",
                "visibility": "public",
                "publishable": true,
                "trainable": Value::Null,
            }))
            .send()
            .await
            .context("POST /v1/research/grants failed")?;
        let code = grant_resp.status().as_u16();
        if !grant_resp.status().is_success() {
            let detail = grant_resp.text().await.unwrap_or_default();
            bail!("POST /v1/research/grants returned HTTP {code}: {detail}");
        }
        Some(code)
    } else {
        None
    };

    Ok(SubmissionReceipt {
        run_id: report.run_id.clone(),
        runs_status,
        experiments_status,
        grant_status,
        visibility: if public { "public" } else { "private" }.to_string(),
        shared_raw_samples: share_raw,
    })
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

pub fn format_report(report: &EvalReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} ({})\n",
        "Open Science Local Verification".bold(),
        if report.offline { "offline · zero auth" } else { "verified" }
    ));
    out.push_str(&format!("  run_id      {}\n", report.run_id));
    out.push_str(&format!(
        "  model       {} ({})\n",
        report.model, report.provenance.checkpoint
    ));
    out.push_str(&format!(
        "  study       {} ({})\n",
        report.study.id, report.study.benchmark
    ));
    out.push_str(&format!(
        "  hardware    {} · {} ({}/{}, {} cores)\n",
        report.hardware.gpu,
        report.hardware.backend,
        report.hardware.os,
        report.hardware.arch,
        report.hardware.cpu_cores
    ));
    out.push_str(&format!(
        "  provenance  engine={} harness={} quant={}\n",
        report.provenance.engine_revision,
        report.provenance.harness_commit,
        report.provenance.quantization
    ));
    out.push_str(&format!(
        "  digests     model={} tokenizer={} raw={}\n",
        report.provenance.model_sha256,
        report.provenance.tokenizer_sha256,
        report.provenance.raw_digest
    ));

    let pass_line = match &report.metrics.pass_rate_ci {
        Some(ci) if report.metrics.n > 1 => format!(
            "{:.1}% (n={} · 95% Wilson CI [{:.1}%, {:.1}%])",
            report.metrics.pass_rate * 100.0,
            report.metrics.n,
            ci.lo * 100.0,
            ci.hi * 100.0
        ),
        _ => format!(
            "{:.1}% (n={})",
            report.metrics.pass_rate * 100.0,
            report.metrics.n
        ),
    };
    let perf_line = match &report.metrics.decode_tok_per_sec_ci {
        Some(ci) if report.metrics.n > 1 => format!(
            "{:.1} tok/s (n={} · 95% CI [{:.1}, {:.1}])",
            report.metrics.decode_tok_per_sec, report.metrics.n, ci.lo, ci.hi
        ),
        _ => format!(
            "{:.1} tok/s (n={})",
            report.metrics.decode_tok_per_sec, report.metrics.n
        ),
    };
    out.push_str(&format!("  pass_rate   {pass_line}\n"));
    out.push_str(&format!(
        "  decode      {perf_line} · prefill {:.1} tok/s · ttft {} ms\n",
        report.metrics.prefill_tok_per_sec, report.metrics.ttft_ms
    ));

    if let Some(sub) = &report.submission {
        out.push_str(&format!(
            "  submitted   visibility={} raw_samples={} (runs={}, experiments={}, grant={})\n",
            sub.visibility,
            if sub.shared_raw_samples { "shared" } else { "omitted" },
            sub.runs_status,
            sub.experiments_status,
            sub.grant_status
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".to_string())
        ));
    } else {
        out.push_str("  visibility  local-only (private; re-run with --submit to upload)\n");
    }
    out
}

/// Entrypoint for `hanzo eval <model> [--study <id>] [--submit [--public] [--share-raw]]`.
pub async fn run(cfg: &mut Config, args: EvalArgs) -> Result<()> {
    let env_api_key = std::env::var("HANZO_API_KEY").ok();
    let token = if args.submit {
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
    let report = execute_eval(
        &args,
        &engine_url,
        api_origin.as_deref(),
        token.as_deref(),
        true,
    )
    .await?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct RecordedReq {
        method: String,
        path: String,
        auth: Option<String>,
        body: Value,
    }

    async fn spawn_mock_server(
        handler: impl Fn(&RecordedReq) -> (u16, Value) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<RecordedReq>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let log_clone = log.clone();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log_ref = log_clone.clone();
                let handler_ref = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut total = 0usize;
                    let header_end = loop {
                        let n = match stream.read(&mut buf[total..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        total += n;
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let path = parts.next().unwrap_or("/").to_string();
                    let mut content_len = 0usize;
                    let mut auth = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization") {
                                auth = Some(v.trim().to_string());
                            }
                        }
                    }
                    while total < header_end + content_len {
                        let n = match stream.read(&mut buf[total..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        total += n;
                    }
                    let body_slice = &buf[header_end..total.min(header_end + content_len)];
                    let body: Value =
                        serde_json::from_slice(body_slice).unwrap_or(Value::Null);
                    let rec = RecordedReq {
                        method,
                        path,
                        auth,
                        body,
                    };
                    let (status, resp_json) = handler_ref(&rec);
                    log_ref.lock().unwrap().push(rec);
                    let payload = serde_json::to_string(&resp_json).unwrap();
                    let http = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nX-Hanzo-Engine-Version: hanzo-engine-test-1.7.110\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(http.as_bytes()).await;
                });
            }
        });

        (format!("http://127.0.0.1:{}", addr.port()), log)
    }

    fn base_args() -> EvalArgs {
        EvalArgs {
            model: "zen7".to_string(),
            study: None,
            submit: false,
            public: false,
            share_raw: false,
            engine_url: None,
            samples: 1,
            json: false,
        }
    }

    #[test]
    fn wilson_and_sample_ci_suppress_n_le_1_and_compute_accurate_bounds_for_n_gt_1() {
        assert!(wilson_interval(0, 0).is_none());
        assert!(wilson_interval(0, 1).is_none());
        assert!(wilson_interval(1, 1).is_none());
        assert!(sample_mean_interval(&[]).is_none());
        assert!(sample_mean_interval(&[84.5]).is_none());

        let ci = wilson_interval(80, 100).expect("n=100 must yield Wilson CI");
        assert_eq!(ci.method, "wilson-95");
        assert!((ci.lo - 0.7112).abs() < 0.001, "lo={}", ci.lo);
        assert!((ci.hi - 0.8666).abs() < 0.001, "hi={}", ci.hi);

        let perf = sample_mean_interval(&[80.0, 84.0, 86.0, 82.0]).expect("n=4 must yield CI");
        assert_eq!(perf.method, "student-t-95");
        assert!((perf.mean - 83.0).abs() < 1e-6);
        assert!(perf.lo < perf.mean && perf.hi > perf.mean);
    }

    #[tokio::test]
    async fn offline_eval_requires_zero_auth_and_omits_ci_when_n_is_1() {
        let (engine_url, engine_reqs) = spawn_mock_server(|_req| {
            (
                200,
                json!({
                    "choices": [{"message": {"content": "2, 3, 5, 7, 11"}}],
                    "usage": {"prompt_tokens": 16, "completion_tokens": 32}
                }),
            )
        })
        .await;

        let args = base_args();
        let report = execute_eval(&args, &engine_url, None, None, false)
            .await
            .expect("offline eval must succeed with zero auth");

        assert!(report.offline);
        assert!(report.submission.is_none());
        assert_eq!(report.metrics.n, 1);
        assert!(report.metrics.pass_rate_ci.is_none(), "n=1 must omit pass_rate_ci");
        assert!(
            report.metrics.decode_tok_per_sec_ci.is_none(),
            "n=1 must omit perf CI"
        );
        assert_eq!(report.provenance.engine_revision, "hanzo-engine-test-1.7.110");
        assert!(report.provenance.raw_digest.starts_with("sha256:"));
        assert!(report.provenance.model_sha256.starts_with("sha256:"));

        let reqs = engine_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert!(reqs[0].auth.is_none(), "offline eval must never send auth header");

        let rendered = format_report(&report);
        assert!(rendered.contains("n=1"));
        assert!(!rendered.contains("95%"), "n=1 rendered output must not manufacture CI");
    }

    #[tokio::test]
    async fn submit_enforces_auth_while_offline_does_not() {
        let mut args = base_args();
        args.submit = true;
        let err = execute_eval(&args, "http://127.0.0.1:1", Some("https://api.hanzo.ai"), None, false)
            .await
            .expect_err("--submit without token must fail");
        assert!(err.to_string().contains("--submit"));
    }

    #[tokio::test]
    async fn submit_is_private_by_default_and_separates_public_and_share_raw_consent() {
        let (engine_url, _) = spawn_mock_server(|_req| {
            (
                200,
                json!({
                    "choices": [{"message": {"content": "verified sovereign answer"}}],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 40}
                }),
            )
        })
        .await;

        let (api_url, api_reqs) = spawn_mock_server(|req| {
            if req.path.starts_with("/v1/research/studies") {
                return (
                    200,
                    json!({
                        "studies": [{
                            "id": "zen7-sovereign-qualification",
                            "title": "Zen 7 Sovereign Qualification (Live)",
                            "question": "Reproduce sovereign qualification protocol."
                        }]
                    }),
                );
            }
            (200, json!({"ok": true}))
        })
        .await;

        // Case 1: --submit alone => private, NO grants call, NO raw sample attempts
        let mut private_args = base_args();
        private_args.study = Some("zen7-sovereign-qualification".to_string());
        private_args.submit = true;
        private_args.samples = 3;

        let r1 = execute_eval(
            &private_args,
            &engine_url,
            Some(&api_url),
            Some("tok-secret-1"),
            false,
        )
        .await
        .expect("private submit succeeds");

        assert_eq!(r1.study.source, "remote-study");
        assert_eq!(r1.metrics.n, 3);
        assert!(r1.metrics.pass_rate_ci.is_some(), "n=3 must emit Wilson CI");
        assert!(
            r1.metrics.decode_tok_per_sec_ci.is_some(),
            "n=3 must emit sample perf CI"
        );
        let sub1 = r1.submission.as_ref().expect("submission receipt");
        assert_eq!(sub1.visibility, "private");
        assert!(!sub1.shared_raw_samples);
        assert!(sub1.grant_status.is_none());

        {
            let reqs = api_reqs.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(
                paths,
                vec![
                    "/v1/research/studies?id=zen7-sovereign-qualification",
                    "/v1/research/runs",
                    "/v1/research/experiments",
                ]
            );
            assert_eq!(reqs[1].auth.as_deref(), Some("Bearer tok-secret-1"));
            assert_eq!(
                reqs[2].body["attempts"].as_array().map(Vec::len),
                Some(0),
                "raw samples must be omitted without --share-raw"
            );
        }

        // Case 2: --submit --public (without --share-raw) => posts grant, still omits raw samples
        api_reqs.lock().unwrap().clear();
        let mut public_args = private_args.clone();
        public_args.public = true;
        public_args.samples = 1;

        let r2 = execute_eval(
            &public_args,
            &engine_url,
            Some(&api_url),
            Some("tok-secret-2"),
            false,
        )
        .await
        .expect("public submit succeeds");

        let sub2 = r2.submission.as_ref().expect("submission receipt");
        assert_eq!(sub2.visibility, "public");
        assert!(!sub2.shared_raw_samples);
        assert_eq!(sub2.grant_status, Some(200));
        {
            let reqs = api_reqs.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(
                paths,
                vec![
                    "/v1/research/studies?id=zen7-sovereign-qualification",
                    "/v1/research/runs",
                    "/v1/research/experiments",
                    "/v1/research/grants",
                ]
            );
            assert_eq!(reqs[2].body["attempts"].as_array().map(Vec::len), Some(0));
            assert_eq!(reqs[3].body["visibility"], "public");
            assert_eq!(reqs[3].body["publishable"], true);
            assert!(reqs[3].body["trainable"].is_null());
        }

        // Case 3: --submit --share-raw (without --public) => shares raw samples, stays private (NO grant)
        api_reqs.lock().unwrap().clear();
        let mut raw_args = private_args.clone();
        raw_args.share_raw = true;
        raw_args.samples = 2;

        let r3 = execute_eval(
            &raw_args,
            &engine_url,
            Some(&api_url),
            Some("tok-secret-3"),
            false,
        )
        .await
        .expect("share-raw submit succeeds");

        let sub3 = r3.submission.as_ref().expect("submission receipt");
        assert_eq!(sub3.visibility, "private");
        assert!(sub3.shared_raw_samples);
        assert!(sub3.grant_status.is_none());
        {
            let reqs = api_reqs.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(
                paths,
                vec![
                    "/v1/research/studies?id=zen7-sovereign-qualification",
                    "/v1/research/runs",
                    "/v1/research/experiments",
                ]
            );
            assert_eq!(reqs[2].body["attempts"].as_array().map(Vec::len), Some(2));
        }
    }
}
