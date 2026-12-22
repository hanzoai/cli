//! `hanzo eval <model>` — one-command independent Open Science model verification
//! (evidence-integrity hardened).
//!
//! Reuses local `hanzo-engine eval` / loopback OpenAI-compatible engine (`127.0.0.1:36900`
//! or `127.0.0.1:3690`) for offline zero-auth execution, and existing HIP-0512
//! `/v1/research/{studies,runs,experiments,grants}` endpoints for opt-in authenticated
//! submission. No new backend or scheduler.
//!
//! Evidence-integrity invariants:
//! 1. Executes EVERY item in the selected suite with deterministic per-item grading
//!    (never `!content.is_empty()`). Qualification studies without a verified harness
//!    manifest fail closed instead of submitting a smoke probe under a study ID.
//! 2. Real cryptographic SHA-256 (`sha2::Sha256`) over actual bytes only — NEVER hashes
//!    model/tokenizer label strings. Missing artifact digests remain `None`.
//! 3. Zero fabricated performance numbers: token counts, TTFT, and prefill/decode tok/s
//!    are strictly `Option` values populated only from actual engine usage/timings
//!    (omitted from `measures[]` when unmeasured).
//! 4. Strict loopback-only validation (`127.0.0.1` / `[::1]` / `localhost`) with
//!    `.no_proxy()`, `Policy::none()` (zero redirects), and zero auth headers on offline calls.
//! 5. Private by default: `POST /v1/research/grants` requires `--public` AND fails closed
//!    for partial runs (`answered < questions`) or unverified provenance; raw sample
//!    outputs (`attempts[]`) require explicit `--share-raw`.

use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use clap::{Args, Subcommand};
use colored::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::commands::science::{dispatch_gpu_queue, GpuQueueDispatchOptions};
use crate::commands::watch::DEFAULT_FLOW_NAMESPACE;
use crate::commands::{launch, network, receipt};
use crate::config::Config;
use crate::iam::{paths, store};
use crate::runtime::{self, ExecFlags, PlacementMode};

// Identifies this command's own run report. The Engine receipt is `hanzo.verification-receipt/1` (see `receipt`).
pub const RECEIPT_SCHEMA_VERSION: &str = "hanzo.open_science.receipt.v1";
const DEFAULT_LOOPBACK_ENGINE_URL: &str = "http://127.0.0.1:36900";
const DEFAULT_HANZOD_URL: &str = "http://127.0.0.1:3690";
const Z_95: f64 = 1.959_963_984_540_054;

/// Two-sided 95% Student-t critical values for df = 1..=30 (alpha = 0.05).
const STUDENT_T_95: [f64; 31] = [
    0.0, 12.7062, 4.3027, 3.1824, 2.7764, 2.5706, 2.4469, 2.3646, 2.3060, 2.2622, 2.2281, 2.2010,
    2.1788, 2.1604, 2.1448, 2.1314, 2.1199, 2.1098, 2.1009, 2.0930, 2.0860, 2.0796, 2.0739, 2.0687,
    2.0639, 2.0595, 2.0555, 2.0518, 2.0484, 2.0452, 2.0423,
];

/// Built-in Hanzo Gen eval subcommands executed directly in-process via `hanzo_gen`.
#[derive(Debug, Clone, Subcommand)]
pub enum EvalSubcommand {
    /// Run a Hanzo Gen eval suite (`core`, `quick`, or a JSON/JSONL file). A measured run needs `--engine-url` and `--checkpoint-sha256` together (the engine's own URL, never a gateway alias, and the base model it must serve); a file suite is sealed and runs only that way. Opt-in limits (none unless set): `--max-steps`, `--run-max-cost-usd`, `--run-max-tokens`, `--run-max-wall-secs`
    #[command(disable_help_flag = true)]
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List built-in Hanzo Gen eval suites
    #[command(disable_help_flag = true)]
    Suites {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Fetch and aggregate Hanzo Gen results from Hanzo Cloud
    #[command(disable_help_flag = true)]
    Results {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Inspect effective Hanzo Gen execution profile and sandbox boundaries
    #[command(disable_help_flag = true)]
    Inspect {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run local Hanzo Gen minimal vs structured mock benchmark
    #[command(disable_help_flag = true)]
    Bench {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Generate a Lux BFV keypair for blind FHE cohort submissions
    #[command(name = "fhe-keygen", disable_help_flag = true)]
    FheKeygen {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a Pure-Rust Frontier Wedge evaluator (`omniscience`, `gdp-pdf-mirror`, `terminal-bench`)
    #[command(disable_help_flag = true)]
    Wedge {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Args)]
pub struct EvalArgs {
    #[command(subcommand)]
    pub subcommand: Option<EvalSubcommand>,

    /// Model ID or alias to verify locally (e.g. `zen7`, `zen7-mini`, `zen7-coder`, `zen7-cyber`)
    #[arg(id = "target_model", value_name = "MODEL")]
    pub model: Option<String>,

    /// Benchmark suite name (e.g. `core`, `gpqa`, `aime_2025`, `satori`)
    #[arg(long, value_name = "SUITE")]
    pub suite: Option<String>,

    /// Study ID to pull and reproduce (e.g. `zen7-sovereign-qualification`)
    #[arg(long, value_name = "STUDY_ID")]
    pub study: Option<String>,

    /// Path to a revision-pinned local harness manifest JSON (required for qualification studies)
    #[arg(long, value_name = "FILE")]
    pub manifest: Option<PathBuf>,

    /// Submit verified run privately to `/v1/research/runs` & `/v1/research/experiments`
    #[arg(long)]
    pub submit: bool,

    /// Explicitly grant public visibility via `POST /v1/research/grants` (requires `--submit`)
    #[arg(long, requires = "submit")]
    pub public: bool,

    /// Explicitly share raw sample outputs in `POST /v1/research/experiments` (requires `--submit`)
    #[arg(long = "share-raw", requires = "submit")]
    pub share_raw: bool,

    /// Local loopback engine URL (defaults to `HANZO_ENGINE_URL` or `http://127.0.0.1:36900`)
    #[arg(long = "engine-url", value_name = "URL")]
    pub engine_url: Option<String>,

    /// Maximum items to run from the suite (defaults to ALL items in the suite; partial subset is marked `partial`)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub samples: Option<u32>,

    /// Directory for `<run_id>.report.json` and `<run_id>.raw.jsonl` (written only when given)
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,

    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,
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
pub struct HarnessItem {
    pub id: String,
    pub prompt: String,
    pub expected_answer: String,
    /// Grading strategy: `"contains_exact"` | `"numbers_csv"` | `"json_status_count"` |
    /// `"choice_last"` (the last line starting `ANSWER: <A-J>` equals `expected_answer`)
    #[serde(default = "default_grader")]
    pub grader: String,
}

fn default_grader() -> String {
    "contains_exact".to_string()
}

/// Seconds a single item may take when the manifest names no `timeout_secs`.
const DEFAULT_ITEM_TIMEOUT_SECS: u64 = 60;
/// A reasoning benchmark may think for hours; nothing longer is a measurement.
const MAX_ITEM_TIMEOUT_SECS: u64 = 86_400;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HarnessManifest {
    pub study_id: String,
    pub benchmark: String,
    pub split: String,
    pub harness_commit: String,
    pub dataset_digest: String,
    pub prompt_digest: String,
    pub max_tokens: u32,
    /// Per-item HTTP timeout in seconds (default 60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Sampling temperature (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Sampling seed, sent to the engine when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    pub items: Vec<HarnessItem>,
}

/// What the engine is asked for every item of a run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunParams {
    pub timeout: Duration,
    pub temperature: f64,
    pub seed: Option<u64>,
}

impl Default for RunParams {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_ITEM_TIMEOUT_SECS),
            temperature: 0.0,
            seed: None,
        }
    }
}

impl HarnessManifest {
    pub fn params(&self) -> RunParams {
        RunParams {
            timeout: Duration::from_secs(self.timeout_secs.unwrap_or(DEFAULT_ITEM_TIMEOUT_SECS)),
            temperature: self.temperature.unwrap_or(0.0),
            seed: self.seed,
        }
    }

    /// Refuse a manifest whose knobs or answers cannot be honoured.
    pub fn validate(&self) -> Result<()> {
        if let Some(t) = self.timeout_secs {
            if t == 0 || t > MAX_ITEM_TIMEOUT_SECS {
                bail!("timeout_secs must be between 1 and {MAX_ITEM_TIMEOUT_SECS} (got {t})");
            }
        }
        if let Some(t) = self.temperature {
            if !t.is_finite() || !(0.0..=2.0).contains(&t) {
                bail!("temperature must be between 0 and 2 (got {t})");
            }
        }
        for item in self.items.iter().filter(|i| i.grader == "choice_last") {
            if choice_letter(&item.expected_answer).is_none() {
                bail!(
                    "item {} uses grader choice_last, so expected_answer must be one letter A-J (got {:?})",
                    item.id,
                    item.expected_answer
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StudySpec {
    pub id: String,
    pub title: String,
    pub benchmark: String,
    pub split: String,
    pub max_tokens: u32,
    #[serde(default)]
    pub temperature: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    pub prompt_digest: Option<String>,
    pub dataset_digest: Option<String>,
    pub harness_required: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalProvenance {
    pub checkpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenizer_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_commit: Option<String>,
    pub raw_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSample {
    pub item_id: String,
    pub expected_answer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tok_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill_tok_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    pub total_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The response held no readable answer for its grader; it was graded wrong.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unparsed: bool,
    pub response: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalMetrics {
    pub questions: usize,
    pub answered: usize,
    pub graded: usize,
    pub grading_status: String,
    pub completion: String,
    pub n: usize,
    pub passed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_rate_ci: Option<ConfidenceInterval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tok_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tok_per_sec_ci: Option<SampleConfidenceInterval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill_tok_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionReceipt {
    pub run_id: String,
    pub runs_status: u16,
    pub experiments_status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_status: Option<u16>,
    pub visibility: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_blocked_reason: Option<String>,
    pub shared_raw_samples: bool,
    /// Status of the raw-outputs artifact upload; present only with `--share-raw`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_artifact_status: Option<u16>,
    /// Why the upload failed, when `--share-raw` was asked and it did; the run itself was posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_artifact_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub schema_version: String,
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
    /// Where the per-item outputs were written, as JSON lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_outputs: Option<String>,
    /// Why `--out` could not be written, when it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_error: Option<String>,
    #[serde(skip_serializing)]
    pub raw_samples: Vec<EvalSample>,
}

#[derive(Debug, Clone, Default)]
struct ObservedArtifact {
    model_id: Option<String>,
    quantization: Option<String>,
    context_length: Option<u64>,
    model_sha256: Option<String>,
    tokenizer_sha256: Option<String>,
    adapter_sha256: Option<String>,
    engine_revision: Option<String>,
}

/// Strictly validate that a local evaluation URL targets HTTP loopback only,
/// with zero embedded credentials.
pub fn validate_loopback_url(raw: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw.trim())
        .with_context(|| format!("invalid local engine URL: {raw}"))?;
    if parsed.scheme() != "http" {
        bail!(
            "loopback-only violation: local eval requires http:// loopback, got {}://",
            parsed.scheme()
        );
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("loopback-only violation: refusing local engine URL with embedded credentials");
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1") {
        bail!("loopback-only violation: refusing non-loopback local engine host `{host}`");
    }
    Ok(parsed)
}

/// Returns true only for a genuine `sha256:<64 lowercase hex>` digest (rejects zero-padded fakes).
pub fn is_valid_sha256_digest(value: &str) -> bool {
    let Some(hex) = value.trim().strip_prefix("sha256:") else {
        return false;
    };
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    !hex.ends_with("000000000000000000000000")
}

/// Returns true only when all required artifact/harness/raw provenance digests are present and valid.
pub fn has_verified_provenance(p: &EvalProvenance) -> bool {
    p.model_sha256
        .as_deref()
        .is_some_and(is_valid_sha256_digest)
        && p.tokenizer_sha256
            .as_deref()
            .is_some_and(is_valid_sha256_digest)
        && is_valid_sha256_digest(&p.raw_digest)
        && p.engine_revision
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        && p.harness_commit
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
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

/// `A`-`J` from a one-letter answer, any case.
fn choice_letter(raw: &str) -> Option<char> {
    let mut it = raw.trim().chars();
    let c = it.next()?.to_ascii_uppercase();
    (it.next().is_none() && ('A'..='J').contains(&c)).then_some(c)
}

/// What one line says: `None` when it is not an `ANSWER:` line, `Some(None)` when it
/// is one but names no letter, `Some(Some(c))` when it names `c`.
///
/// The key is `ANSWER:` at the start of the line (leading space, `*` and `#` are
/// markdown), then an UPPERCASE `A`-`J`, optionally wrapped in `*`, `**` or `( )`,
/// then the end of the line or a non-alphanumeric.
fn answer_line(line: &str) -> Option<Option<char>> {
    let line = line.trim_start_matches(|c: char| c.is_whitespace() || c == '*' || c == '#');
    let rest = line.strip_prefix("ANSWER:")?;
    let rest = rest.trim_start_matches([' ', '\t', '*']);
    let rest = rest.strip_prefix('(').unwrap_or(rest);
    let mut chars = rest.chars();
    let letter = chars
        .next()
        .filter(|c| ('A'..='J').contains(c))
        .filter(|_| !chars.clone().next().is_some_and(char::is_alphanumeric));
    Some(letter)
}

/// The letter of the LAST `ANSWER:` line, so a model that reasons aloud and revises
/// is graded on where it ended. If that line names no letter there is no answer: an
/// earlier line never stands in for it.
pub fn last_choice(response: &str) -> Option<char> {
    response.lines().filter_map(answer_line).next_back().flatten()
}

/// A `choice_last` item whose response gives no readable answer.
fn is_unparsed(item: &HarnessItem, response: &str) -> bool {
    item.grader == "choice_last"
        && !item.expected_answer.trim().is_empty()
        && !response.trim().is_empty()
        && last_choice(response).is_none()
}

/// Deterministic per-item grader — NEVER treats non-empty output as correct.
/// Returns `None` when the item is ungraded (`grader == "none"` or empty `expected_answer`),
/// ensuring perf-only / ungraded items are explicitly recorded as `ungraded`, never `passed`.
pub fn grade_item(item: &HarnessItem, response: &str) -> Option<bool> {
    if item.grader.eq_ignore_ascii_case("none") || item.expected_answer.trim().is_empty() {
        return None;
    }
    let trimmed = response.trim();
    if trimmed.is_empty() {
        return Some(false);
    }
    let verdict = match item.grader.as_str() {
        "numbers_csv" => {
            let expected: Vec<&str> = item
                .expected_answer
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let got: Vec<String> = trimmed
                .split(|c: char| !c.is_ascii_digit())
                .filter(|s| !s.is_empty())
                .take(expected.len())
                .map(ToString::to_string)
                .collect();
            got.len() == expected.len() && got.iter().zip(expected).all(|(a, b)| a == b)
        }
        "choice_last" => choice_letter(&item.expected_answer)
            .is_some_and(|want| last_choice(trimmed) == Some(want)),
        "json_status_count" => {
            let Some(start) = trimmed.find('{') else {
                return Some(false);
            };
            let Some(end) = trimmed.rfind('}') else {
                return Some(false);
            };
            serde_json::from_str::<Value>(&trimmed[start..=end])
                .ok()
                .is_some_and(|v| {
                    v.get("status").and_then(Value::as_str) == Some("verified")
                        && v.get("count").and_then(Value::as_i64) == Some(4)
                })
        }
        _ => {
            let needle = item.expected_answer.trim();
            !needle.is_empty() && trimmed.contains(needle)
        }
    };
    Some(verdict)
}

fn quick_perf_items() -> Vec<HarnessItem> {
    vec![
        HarnessItem {
            id: "quick-arith-1".to_string(),
            prompt: "Compute 17 * 23. Reply with only the integer result.".to_string(),
            expected_answer: "391".to_string(),
            grader: "contains_exact".to_string(),
        },
        HarnessItem {
            id: "quick-primes-2".to_string(),
            prompt: "List the first 6 prime numbers separated by commas.".to_string(),
            expected_answer: "2,3,5,7,11,13".to_string(),
            grader: "numbers_csv".to_string(),
        },
        HarnessItem {
            id: "quick-json-3".to_string(),
            prompt:
                "Return a JSON object with key \"status\" set to \"verified\" and key \"count\" set to 4."
                    .to_string(),
            expected_answer: "{\"status\":\"verified\",\"count\":4}".to_string(),
            grader: "json_status_count".to_string(),
        },
    ]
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
        (
            "CPU".to_string(),
            format!("{os}/{arch} ({cpu_cores} cores)"),
        )
    };

    HardwareProvenance {
        os,
        arch,
        cpu_cores,
        backend,
        gpu,
    }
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

async fn inspect_local_artifact(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    requested_model: &str,
) -> ObservedArtifact {
    let base = engine_url.as_str().trim_end_matches('/');
    let url = format!("{base}/v1/models");
    let Ok(resp) = loopback_client
        .get(&url)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(5))
        .send()
        .await
    else {
        return ObservedArtifact::default();
    };
    if !resp.status().is_success() {
        return ObservedArtifact::default();
    }
    let header_rev = resp
        .headers()
        .get("x-hanzo-engine-version")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let Ok(body) = resp.json::<Value>().await else {
        return ObservedArtifact {
            engine_revision: header_rev,
            ..Default::default()
        };
    };
    let Some(rows) = body.get("data").and_then(Value::as_array) else {
        return ObservedArtifact {
            engine_revision: header_rev,
            ..Default::default()
        };
    };
    let entry = rows
        .iter()
        .find(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.eq_ignore_ascii_case(requested_model))
        })
        .or_else(|| rows.first());
    let Some(entry) = entry else {
        return ObservedArtifact {
            engine_revision: header_rev,
            ..Default::default()
        };
    };

    let digest_of = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(s) = entry.get(*k).and_then(Value::as_str) {
                if is_valid_sha256_digest(s) {
                    return Some(s.trim().to_string());
                }
            }
        }
        None
    };

    ObservedArtifact {
        model_id: entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        quantization: entry
            .get("quantization")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        context_length: entry
            .get("context_length")
            .or_else(|| entry.get("max_model_len"))
            .and_then(Value::as_u64)
            .filter(|&v| v > 0),
        model_sha256: digest_of(&["model_sha256", "weights_sha256", "sha256", "digest"]),
        tokenizer_sha256: digest_of(&["tokenizer_sha256"]),
        adapter_sha256: entry
            .get("adapter_sha256")
            .and_then(Value::as_str)
            .and_then(|s| {
                if s.trim() == "none" {
                    Some("none".to_string())
                } else if is_valid_sha256_digest(s) {
                    Some(s.trim().to_string())
                } else {
                    None
                }
            }),
        engine_revision: entry
            .get("engine_revision")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or(header_rev),
    }
}

#[derive(Debug, Clone)]
pub struct ParsedEngineReceipt {
    pub samples: Vec<EvalSample>,
    pub model_id: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u64>,
    pub model_sha256: Option<String>,
    pub tokenizer_sha256: Option<String>,
    pub adapter_sha256: Option<String>,
    pub engine_revision: Option<String>,
    pub harness_commit: Option<String>,
    pub dataset_digest: Option<String>,
    pub prompt_digest: Option<String>,
    pub questions: usize,
}

/// Read the Engine's `hanzo.verification-receipt/1` (see `receipt`). Only a receipt whose own digest was
/// recomputed and matched qualifies; a migrated legacy receipt reads fine but is unverified, so it is refused here.
/// Throughput is derived from the receipt's own tokens and phase times, never invented.
pub fn parse_engine_eval_receipt(parsed: &Value, _study_id: &str) -> Option<ParsedEngineReceipt> {
    let ev = receipt::read(parsed).ok().filter(|e| e.verified)?;
    let per_sec = |tokens: Option<u64>, us: Option<u64>| match (tokens, us) {
        (Some(t), Some(us)) if t > 0 && us > 0 => {
            Some(((t as f64 / (us as f64 / 1e6)) * 10.0).round() / 10.0)
        }
        _ => None,
    };
    let ms = |us: u64| us.div_ceil(1000);
    let samples = ev
        .items
        .iter()
        .map(|i| EvalSample {
            item_id: i.id.clone(),
            expected_answer: String::new(),
            decode_tok_per_sec: per_sec(i.completion_tokens, i.decode_us),
            prefill_tok_per_sec: per_sec(i.prompt_tokens, i.prefill_us),
            ttft_ms: i.ttft_us.map(ms),
            total_ms: ms(i.total_us),
            prompt_tokens: i.prompt_tokens,
            completion_tokens: i.completion_tokens,
            passed: i.correct,
            error: None,
            unparsed: false,
            response: String::new(),
        })
        .collect::<Vec<_>>();
    Some(ParsedEngineReceipt {
        questions: samples.len(),
        samples,
        model_id: Some(ev.model_id),
        quantization: ev.quantization,
        context_length: ev.context_length,
        model_sha256: ev.weights_sha256,
        tokenizer_sha256: ev.tokenizer_sha256,
        adapter_sha256: None,
        engine_revision: ev.engine_revision,
        harness_commit: None,
        dataset_digest: ev.dataset_sha256,
        prompt_digest: None,
    })
}

fn try_local_engine_binary(
    model: &str,
    study_id: &str,
    engine_url: &reqwest::Url,
) -> Option<ParsedEngineReceipt> {
    let bin = launch::resolve("HANZO_ENGINE_BIN", &["hanzo-engine"])?;
    // Enforce offline isolation on the native subprocess: strip proxy & API-key env vars
    // and bind strictly to the validated loopback URL.
    let out = StdCommand::new(&bin)
        .args([
            "eval",
            "--model",
            model,
            "--study",
            study_id,
            "--engine-url",
            engine_url.as_str(),
            "--json",
        ])
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .env_remove("HANZO_API_KEY")
        .env_remove("HANZO_API_KEY_FILE")
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&out.stdout).ok()?;
    parse_engine_eval_receipt(&parsed, study_id)
}

async fn run_loopback_item(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    model: &str,
    max_tokens: u32,
    params: &RunParams,
    item: &HarnessItem,
) -> (EvalSample, Option<String>, Option<String>) {
    let base = engine_url.as_str().trim_end_matches('/');
    let url = format!("{base}/v1/chat/completions");
    let t0 = Instant::now();

    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": item.prompt}],
        "max_tokens": max_tokens,
        "temperature": params.temperature,
        "stream": false
    });
    if let Some(seed) = params.seed {
        body["seed"] = json!(seed);
    }
    let resp = match loopback_client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&body)
        .timeout(params.timeout)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                EvalSample {
                    item_id: item.id.clone(),
                    expected_answer: item.expected_answer.clone(),
                    decode_tok_per_sec: None,
                    prefill_tok_per_sec: None,
                    ttft_ms: None,
                    total_ms: t0.elapsed().as_millis().max(1) as u64,
                    prompt_tokens: None,
                    completion_tokens: None,
                    passed: None,
                    error: Some(e.to_string()),
                    unparsed: false,
                    response: String::new(),
                },
                None,
                None,
            );
        }
    };

    let status = resp.status();
    let engine_rev = resp
        .headers()
        .get("x-hanzo-engine-version")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if status.is_redirection() {
        return (
            EvalSample {
                item_id: item.id.clone(),
                expected_answer: item.expected_answer.clone(),
                decode_tok_per_sec: None,
                prefill_tok_per_sec: None,
                ttft_ms: None,
                total_ms: t0.elapsed().as_millis().max(1) as u64,
                prompt_tokens: None,
                completion_tokens: None,
                passed: None,
                error: Some(format!(
                    "loopback-only violation: local engine attempted HTTP {status} redirect"
                )),
                unparsed: false,
                response: String::new(),
            },
            engine_rev,
            None,
        );
    }

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return (
            EvalSample {
                item_id: item.id.clone(),
                expected_answer: item.expected_answer.clone(),
                decode_tok_per_sec: None,
                prefill_tok_per_sec: None,
                ttft_ms: None,
                total_ms: t0.elapsed().as_millis().max(1) as u64,
                prompt_tokens: None,
                completion_tokens: None,
                passed: None,
                error: Some(format!("HTTP {status}: {body}")),
                unparsed: false,
                response: String::new(),
            },
            engine_rev,
            None,
        );
    }

    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if is_sse {
        let mut resp = resp;
        let mut buf = String::new();
        let mut content = String::new();
        let mut ttft_ms: Option<u64> = None;
        let mut observed_model: Option<String> = None;
        let mut prompt_tokens: Option<u64> = None;
        let mut completion_tokens: Option<u64> = None;
        while let Ok(Some(chunk)) = resp.chunk().await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<Value>(data) {
                    if observed_model.is_none() {
                        observed_model = ev
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                    }
                    if let Some(delta) = ev
                        .pointer("/choices/0/delta/content")
                        .and_then(Value::as_str)
                    {
                        if !delta.is_empty() {
                            if ttft_ms.is_none() {
                                ttft_ms = Some(t0.elapsed().as_millis().max(1) as u64);
                            }
                            content.push_str(delta);
                        }
                    }
                    if let Some(pt) = ev
                        .pointer("/usage/prompt_tokens")
                        .and_then(Value::as_u64)
                        .filter(|&v| v > 0)
                    {
                        prompt_tokens = Some(pt);
                    }
                    if let Some(ct) = ev
                        .pointer("/usage/completion_tokens")
                        .and_then(Value::as_u64)
                        .filter(|&v| v > 0)
                    {
                        completion_tokens = Some(ct);
                    }
                }
            }
        }
        let total_ms = t0.elapsed().as_millis().max(1) as u64;
        let prefill_tok_per_sec = match (prompt_tokens, ttft_ms) {
            (Some(pt), Some(ms)) if ms > 0 => {
                Some(((pt as f64 / (ms as f64 / 1000.0)) * 10.0).round() / 10.0)
            }
            _ => None,
        };
        let decode_tok_per_sec = completion_tokens.and_then(|ct| {
            let window_ms = match ttft_ms {
                Some(t) if total_ms > t => (total_ms - t) as f64,
                _ => total_ms as f64,
            };
            if window_ms > 0.0 {
                Some(((ct as f64 / (window_ms / 1000.0)) * 10.0).round() / 10.0)
            } else {
                None
            }
        });
        let passed = grade_item(item, &content);
        return (
            EvalSample {
                item_id: item.id.clone(),
                expected_answer: item.expected_answer.clone(),
                decode_tok_per_sec,
                prefill_tok_per_sec,
                ttft_ms,
                total_ms,
                prompt_tokens,
                completion_tokens,
                passed,
                error: None,
                unparsed: is_unparsed(item, &content),
                response: content,
            },
            engine_rev,
            observed_model,
        );
    }

    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return (
                EvalSample {
                    item_id: item.id.clone(),
                    expected_answer: item.expected_answer.clone(),
                    decode_tok_per_sec: None,
                    prefill_tok_per_sec: None,
                    ttft_ms: None,
                    total_ms: t0.elapsed().as_millis().max(1) as u64,
                    prompt_tokens: None,
                    completion_tokens: None,
                    passed: None,
                    error: Some(format!("invalid JSON from local engine: {e}")),
                    unparsed: false,
                    response: String::new(),
                },
                engine_rev,
                None,
            );
        }
    };

    let total_ms = t0.elapsed().as_millis().max(1) as u64;
    let observed_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let content = body
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // STRICT: never invent token counts, TTFT, or tok/s when omitted by the engine.
    let prompt_tokens = body
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let completion_tokens = body
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let ttft_ms = body
        .pointer("/timings/ttft_ms")
        .or_else(|| body.pointer("/timings/prompt_ms"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.round() as u64);

    let prefill_tok_per_sec = body
        .pointer("/timings/prompt_per_second")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 10.0).round() / 10.0)
        .or_else(|| match (prompt_tokens, ttft_ms) {
            (Some(pt), Some(ms)) if ms > 0 => {
                Some(((pt as f64 / (ms as f64 / 1000.0)) * 10.0).round() / 10.0)
            }
            _ => None,
        });

    let decode_tok_per_sec = body
        .pointer("/timings/predicted_per_second")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 10.0).round() / 10.0)
        .or_else(|| {
            let ct = completion_tokens?;
            let predicted_ms = body
                .pointer("/timings/predicted_ms")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0);
            let window_ms = predicted_ms.unwrap_or_else(|| match ttft_ms {
                Some(t) if total_ms > t => (total_ms - t) as f64,
                _ => total_ms as f64,
            });
            if window_ms > 0.0 {
                Some(((ct as f64 / (window_ms / 1000.0)) * 10.0).round() / 10.0)
            } else {
                None
            }
        });

    let passed = grade_item(item, &content);
    (
        EvalSample {
            item_id: item.id.clone(),
            expected_answer: item.expected_answer.clone(),
            decode_tok_per_sec,
            prefill_tok_per_sec,
            ttft_ms,
            total_ms,
            prompt_tokens,
            completion_tokens,
            passed,
            error: None,
            unparsed: is_unparsed(item, &content),
            response: content,
        },
        engine_rev,
        observed_model,
    )
}

/// Core testable execution pipeline for `hanzo eval`.
pub async fn execute_eval(
    args: &EvalArgs,
    engine_url_raw: &str,
    api_base: Option<&str>,
    submit_token: Option<&str>,
    use_engine_binary: bool,
) -> Result<EvalReport> {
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
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to initialize cloud HTTP client")?
    };

    let manifest: Option<HarnessManifest> = match &args.manifest {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read harness manifest {}", path.display()))?;
            let m: HarnessManifest = serde_json::from_str(&text)
                .with_context(|| format!("invalid harness manifest JSON in {}", path.display()))?;
            if m.items.is_empty() {
                bail!("harness manifest {} contains zero items", path.display());
            }
            m.validate()
                .with_context(|| format!("invalid harness manifest {}", path.display()))?;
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
    } else if let Some(study_id) = args
        .study
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // Qualification studies require a verified harness manifest or `hanzo-engine eval` binary.
        if !use_engine_binary {
            bail!(
                "study `{study_id}` requires a revision-pinned `--manifest <FILE>` (refusing to run a smoke probe under `{study_id}`)"
            );
        }
        let Some(rec) = try_local_engine_binary(model, study_id, &engine_url) else {
            bail!(
                "study `{study_id}` requires a revision-pinned `--manifest <FILE>` or local `hanzo-engine eval` harness"
            );
        };
        let hardware = detect_hardware();
        let now = Utc::now().to_rfc3339();
        let study = StudySpec {
            id: study_id.to_string(),
            title: study_id.to_string(),
            benchmark: study_id.to_string(),
            split: "all".to_string(),
            max_tokens: 256,
            temperature: 0.0,
            seed: None,
            prompt_digest: rec.prompt_digest,
            dataset_digest: rec.dataset_digest,
            harness_required: true,
            source: "hanzo-engine-eval".to_string(),
        };
        let bin_art = ObservedArtifact {
            model_id: rec.model_id,
            quantization: rec.quantization,
            context_length: rec.context_length,
            model_sha256: rec.model_sha256,
            tokenizer_sha256: rec.tokenizer_sha256,
            adapter_sha256: rec.adapter_sha256,
            engine_revision: rec.engine_revision,
        };
        return finalize_report(
            args,
            &api_client,
            api_base,
            submit_token,
            model,
            study,
            hardware,
            now.clone(),
            now,
            rec.questions,
            rec.samples,
            bin_art,
            rec.harness_commit,
        )
        .await;
    } else {
        let items = quick_perf_items();
        let prompt_digest = sha256_prefixed(&serde_json::to_string(
            &items
                .iter()
                .map(|i| json!({"id": i.id, "prompt": i.prompt}))
                .collect::<Vec<_>>(),
        )?);
        let dataset_digest = sha256_prefixed(&serde_json::to_string(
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
    let started_at = Utc::now().to_rfc3339();
    let mut observed = inspect_local_artifact(&loopback_client, &engine_url, model).await;

    let questions = items.len();
    let run_count = args
        .samples
        .map(|s| (s as usize).min(questions))
        .unwrap_or(questions);

    let mut samples = Vec::with_capacity(run_count);
    for item in items.iter().take(run_count) {
        let (sample, rev, obs_model) = run_loopback_item(
            &loopback_client,
            &engine_url,
            model,
            study.max_tokens,
            &params,
            item,
        )
        .await;
        if let Some(r) = rev {
            observed.engine_revision = Some(r);
        }
        if let Some(m) = obs_model {
            observed.model_id = Some(m);
        }
        samples.push(sample);
    }

    // Refuse silent harness commit invention if none came from a pinned manifest.
    if harness_commit
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        harness_commit = None;
    }

    let ended_at = Utc::now().to_rfc3339();
    finalize_report(
        args,
        &api_client,
        api_base,
        submit_token,
        model,
        study,
        hardware,
        started_at,
        ended_at,
        questions,
        samples,
        observed,
        harness_commit,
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
    started_at: String,
    ended_at: String,
    questions: usize,
    samples: Vec<EvalSample>,
    observed: ObservedArtifact,
    harness_commit: Option<String>,
) -> Result<EvalReport> {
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
        ttft_ms: ttft_mean,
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
        quantization: observed.quantization,
        context_length: observed.context_length,
        model_sha256: observed.model_sha256,
        tokenizer_sha256: observed.tokenizer_sha256,
        adapter_sha256: observed.adapter_sha256,
        engine_revision: observed.engine_revision,
        harness_commit,
        raw_digest: sha256_prefixed(&canonical),
    };

    let run_id = format!(
        "{}-{}-{}-{}",
        study.benchmark,
        study.split,
        observed_model.replace('/', "-"),
        Utc::now().timestamp_millis()
    );

    let mut report = EvalReport {
        schema_version: RECEIPT_SCHEMA_VERSION.to_string(),
        run_id,
        model: observed_model,
        study,
        started_at,
        ended_at,
        hardware,
        provenance,
        metrics,
        offline: !args.submit,
        submission: None,
        raw_outputs: None,
        output_error: None,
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
            api_client,
            base,
            token,
            &report,
            args.public,
            args.share_raw,
        )
        .await?;
        report.submission = Some(receipt);
    }

    // Files come last, so `report.json` holds the receipt; a failed write is
    // reported and never costs the run its results or its submission.
    if let Some(dir) = args.out.as_deref() {
        if let Err(e) = write_outputs(&mut report, dir) {
            let msg = format!("{e:#}");
            eprintln!("warning: outputs not written: {msg}");
            report.output_error = Some(msg);
        }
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
    let is_complete = report.metrics.completion == "complete"
        && report.metrics.answered == report.metrics.questions
        && report.metrics.questions > 0;
    let provenance_verified = has_verified_provenance(&report.provenance);
    let dataset_verified = report
        .study
        .dataset_digest
        .as_deref()
        .is_some_and(is_valid_sha256_digest)
        && report
            .study
            .prompt_digest
            .as_deref()
            .is_some_and(is_valid_sha256_digest);

    let publish_blocked_reason = if public {
        if !is_complete {
            Some(format!(
                "partial run ({}/{}) cannot be published as verified",
                report.metrics.answered, report.metrics.questions
            ))
        } else if !provenance_verified || !dataset_verified {
            Some(
                "missing verified cryptographic artifact/dataset provenance (model/tokenizer/dataset/engine/harness); staying private"
                    .to_string(),
            )
        } else {
            None
        }
    } else {
        None
    };
    let can_publish = public && publish_blocked_reason.is_none();

    let mut notes_map = serde_json::Map::new();
    notes_map.insert("schema_version".to_string(), json!(report.schema_version));
    notes_map.insert(
        "grading_status".to_string(),
        json!(report.metrics.grading_status),
    );
    notes_map.insert(
        "hardware".to_string(),
        json!(format!(
            "{} ({})",
            report.hardware.gpu, report.hardware.backend
        )),
    );
    if let Some(q) = &report.provenance.quantization {
        notes_map.insert("quantization".to_string(), json!(q));
    }
    if let Some(ctx) = report.provenance.context_length {
        notes_map.insert("context_length".to_string(), json!(ctx));
    }
    if let Some(h) = &report.provenance.model_sha256 {
        notes_map.insert("model_sha256".to_string(), json!(h));
    }
    if let Some(h) = &report.provenance.tokenizer_sha256 {
        notes_map.insert("tokenizer_sha256".to_string(), json!(h));
    }
    if let Some(h) = &report.provenance.adapter_sha256 {
        notes_map.insert("adapter_sha256".to_string(), json!(h));
    }
    if let Some(r) = &report.provenance.engine_revision {
        notes_map.insert("engine_revision".to_string(), json!(r));
    }
    notes_map.insert(
        "raw_digest".to_string(),
        json!(report.provenance.raw_digest),
    );
    let notes = serde_json::to_string(&Value::Object(notes_map))?;

    // STRICT: include ONLY genuinely measured metrics — omit unmeasured ones.
    let mut measures = Vec::new();
    if let Some(pr) = report.metrics.pass_rate {
        let (lo, hi) = report
            .metrics
            .pass_rate_ci
            .as_ref()
            .map(|ci| (Some(ci.lo), Some(ci.hi)))
            .unwrap_or((None, None));
        measures.push(json!({
            "category": "all",
            "metric": "pass_rate",
            "value": pr,
            "lo": lo,
            "hi": hi,
            "n": report.metrics.graded,
            "of": report.metrics.questions,
        }));
    }
    if let Some(tps) = report.metrics.decode_tok_per_sec {
        let (lo, hi) = report
            .metrics
            .decode_tok_per_sec_ci
            .as_ref()
            .map(|ci| (Some(ci.lo), Some(ci.hi)))
            .unwrap_or((None, None));
        let perf_n = report
            .raw_samples
            .iter()
            .filter(|s| s.error.is_none() && s.decode_tok_per_sec.is_some())
            .count();
        measures.push(json!({
            "category": "all",
            "metric": "decode_tok/s",
            "value": tps,
            "lo": lo,
            "hi": hi,
            "n": perf_n,
            "of": report.metrics.questions,
        }));
    }
    if let Some(ttft) = report.metrics.ttft_ms {
        let ttft_n = report
            .raw_samples
            .iter()
            .filter(|s| s.error.is_none() && s.ttft_ms.is_some())
            .count();
        measures.push(json!({
            "category": "all",
            "metric": "ttft_ms",
            "value": ttft as f64,
            "lo": Value::Null,
            "hi": Value::Null,
            "n": ttft_n,
            "of": report.metrics.questions,
        }));
    }

    let runs_body = json!({
        "runs": [{
            "id": report.run_id,
            "benchmark": report.study.benchmark,
            "split": report.study.split,
            "system": report.model,
            "version": report.provenance.engine_revision.clone().unwrap_or_default(),
            "study": report.study.id,
            "reader": report.model,
            "temperature": report.study.temperature,
            "seed": report.study.seed,
            "max_tokens": report.study.max_tokens,
            "prompt": report.study.id,
            "prompt_digest": report.study.prompt_digest.clone().unwrap_or_default(),
            "dataset_digest": report.study.dataset_digest.clone().unwrap_or_default(),
            "store_digest": report.provenance.model_sha256.clone().unwrap_or_default(),
            "facts_digest": report.provenance.tokenizer_sha256.clone().unwrap_or_default(),
            "commit": report.provenance.harness_commit.clone().unwrap_or_default(),
            "questions": report.metrics.questions,
            "answered": report.metrics.answered,
            "when": report.started_at,
            "ended": if is_complete { report.ended_at.clone() } else { String::new() },
            "measures": measures,
            "notes": notes,
        }]
    });

    // The local benchmark may have outlived the token it started with. Read
    // the runner-owned file again before each submission, never a stored login.
    let current = crate::iam::run_credential::current()?;
    let runs_resp = client
        .post(format!("{api_base}/v1/research/runs"))
        .bearer_auth(current.as_deref().unwrap_or(token))
        .json(&runs_body)
        .send()
        .await
        .context("POST /v1/research/runs failed")?;
    let runs_status = runs_resp.status().as_u16();
    if !runs_resp.status().is_success() {
        let detail = runs_resp.text().await.unwrap_or_default();
        bail!("POST /v1/research/runs returned HTTP {runs_status}: {detail}");
    }

    // STRICT CONSENT GATE: raw sample outputs transmitted ONLY when `--share-raw` is passed.
    let attempts: Vec<Value> = if share_raw {
        report
            .raw_samples
            .iter()
            .map(|s| {
                json!({
                    "benchmark": report.study.benchmark,
                    "item": s.item_id,
                    "model": report.model,
                    "status": if s.error.is_some() { "faulted" } else { "complete" },
                    "gold": s.expected_answer,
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

    let (primary_metric, primary_value) = if let Some(pr) = report.metrics.pass_rate {
        ("pass_rate", pr)
    } else if let Some(tps) = report.metrics.decode_tok_per_sec {
        ("decode_tok/s", tps)
    } else {
        ("answered_items", report.metrics.answered as f64)
    };

    let exp_body = json!({
        "experiments": [{
            "id": report.run_id,
            "kind": "benchmark",
            "subject": report.model,
            "task": report.study.benchmark,
            "metric": primary_metric,
            "value": primary_value,
            "n": report.metrics.answered,
            "n_total": report.metrics.questions,
            "git_sha": report.provenance.harness_commit.clone().unwrap_or_default(),
            "lib_versions": {
                "engine": report.provenance.engine_revision.clone().unwrap_or_default(),
                "backend": report.hardware.backend,
            },
            "tags": ["open-science", report.study.id, report.model],
            "meta": {
                "schema_version": report.schema_version,
                "grading_status": report.metrics.grading_status,
                "hardware": report.hardware.gpu,
                "completion": report.metrics.completion,
                "raw_digest": report.provenance.raw_digest,
                "model_sha256": report.provenance.model_sha256,
            }
        }],
        "attempts": attempts,
    });

    let current = crate::iam::run_credential::current()?;
    let exp_resp = client
        .post(format!("{api_base}/v1/research/experiments"))
        .bearer_auth(current.as_deref().unwrap_or(token))
        .json(&exp_body)
        .send()
        .await
        .context("POST /v1/research/experiments failed")?;
    let experiments_status = exp_resp.status().as_u16();
    if !exp_resp.status().is_success() {
        let detail = exp_resp.text().await.unwrap_or_default();
        bail!("POST /v1/research/experiments returned HTTP {experiments_status}: {detail}");
    }

    let grant_status = if can_publish {
        let current = crate::iam::run_credential::current()?;
        let grant_resp = client
            .post(format!("{api_base}/v1/research/grants"))
            .bearer_auth(current.as_deref().unwrap_or(token))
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

    // The run is already posted: a failed upload is recorded, never raised, so a
    // retry of the command cannot duplicate the run.
    let (raw_artifact_status, raw_artifact_error) = if share_raw {
        match upload_raw_outputs(client, api_base, token, report).await {
            Ok(code) => (Some(code), None),
            Err(e) => {
                let msg = format!("{e:#}");
                eprintln!(
                    "warning: raw outputs not uploaded (run {} was submitted): {msg}",
                    report.run_id
                );
                (None, Some(msg))
            }
        }
    } else {
        (None, None)
    };

    Ok(SubmissionReceipt {
        run_id: report.run_id.clone(),
        runs_status,
        experiments_status,
        grant_status,
        visibility: if can_publish { "public" } else { "private" }.to_string(),
        publish_blocked_reason,
        shared_raw_samples: share_raw,
        raw_artifact_status,
        raw_artifact_error,
    })
}

/// One JSON line per item: the response, the gold answer and the grade.
pub fn raw_jsonl(samples: &[EvalSample]) -> Result<String> {
    let mut out = String::new();
    for s in samples {
        out.push_str(&serde_json::to_string(s)?);
        out.push('\n');
    }
    Ok(out)
}

/// Write `<run_id>.raw.jsonl`, then `<run_id>.report.json` (which names it).
fn write_outputs(report: &mut EvalReport, dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create output directory {}", dir.display()))?;
    let stem: String = report
        .run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let raw = dir.join(format!("{stem}.raw.jsonl"));
    std::fs::write(&raw, raw_jsonl(&report.raw_samples)?)
        .with_context(|| format!("failed to write {}", raw.display()))?;
    report.raw_outputs = Some(raw.display().to_string());
    let summary = dir.join(format!("{stem}.report.json"));
    std::fs::write(&summary, serde_json::to_string_pretty(&*report)?)
        .with_context(|| format!("failed to write {}", summary.display()))?;
    Ok(())
}

/// Attach the per-item outputs to the run as a content-addressed artifact.
async fn upload_raw_outputs(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    report: &EvalReport,
) -> Result<u16> {
    use base64::Engine as _;
    let bytes = raw_jsonl(&report.raw_samples)?;
    let resp = client
        .post(format!("{api_base}/v1/research/artifacts"))
        .bearer_auth(token)
        .json(&json!({
            "kind": "result",
            "artifact_id": format!("{}.raw.jsonl", report.run_id),
            "run_id": report.run_id,
            "content": base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes()),
        }))
        .send()
        .await
        .context("POST /v1/research/artifacts failed")?;
    let code = resp.status().as_u16();
    if !resp.status().is_success() {
        let detail = resp.text().await.unwrap_or_default();
        bail!("POST /v1/research/artifacts returned HTTP {code}: {detail}");
    }
    Ok(code)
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
        if report.offline {
            "offline · zero auth"
        } else {
            "verified"
        }
    ));
    out.push_str(&format!("  run_id      {}\n", report.run_id));
    out.push_str(&format!(
        "  model       {} (completion={} {}/{})\n",
        report.model, report.metrics.completion, report.metrics.answered, report.metrics.questions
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
        report
            .provenance
            .engine_revision
            .as_deref()
            .unwrap_or("unverified"),
        report
            .provenance
            .harness_commit
            .as_deref()
            .unwrap_or("unverified"),
        report
            .provenance
            .quantization
            .as_deref()
            .unwrap_or("unreported")
    ));
    out.push_str(&format!(
        "  digests     model={} tokenizer={} raw={}\n",
        report
            .provenance
            .model_sha256
            .as_deref()
            .unwrap_or("unverified"),
        report
            .provenance
            .tokenizer_sha256
            .as_deref()
            .unwrap_or("unverified"),
        report.provenance.raw_digest
    ));

    let pass_line = match (report.metrics.pass_rate, &report.metrics.pass_rate_ci) {
        (Some(pr), Some(ci)) if report.metrics.graded > 1 => format!(
            "{:.1}% (n={} · 95% Wilson CI [{:.1}%, {:.1}%])",
            pr * 100.0,
            report.metrics.graded,
            ci.lo * 100.0,
            ci.hi * 100.0
        ),
        (Some(pr), _) => format!("{:.1}% (n={})", pr * 100.0, report.metrics.graded),
        (None, _) if report.metrics.grading_status == "ungraded" => {
            "ungraded (perf-only)".to_string()
        }
        (None, _) => "unmeasured".to_string(),
    };
    let perf_n = report
        .raw_samples
        .iter()
        .filter(|s| s.error.is_none() && s.decode_tok_per_sec.is_some())
        .count();
    let perf_line = match (
        report.metrics.decode_tok_per_sec,
        &report.metrics.decode_tok_per_sec_ci,
    ) {
        (Some(tps), Some(ci)) if perf_n > 1 => format!(
            "{:.1} tok/s (n={} · 95% CI [{:.1}, {:.1}])",
            tps, perf_n, ci.lo, ci.hi
        ),
        (Some(tps), _) => format!("{:.1} tok/s (n={})", tps, perf_n),
        (None, _) => "unmeasured".to_string(),
    };
    out.push_str(&format!("  pass_rate   {pass_line}\n"));
    out.push_str(&format!(
        "  decode      {perf_line} · ttft {}\n",
        report
            .metrics
            .ttft_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "unmeasured".to_string())
    ));

    if let Some(sub) = &report.submission {
        out.push_str(&format!(
            "  submitted   visibility={} raw_samples={} (runs={}, experiments={}, grant={}){}\n",
            sub.visibility,
            if sub.shared_raw_samples {
                "shared"
            } else {
                "omitted"
            },
            sub.runs_status,
            sub.experiments_status,
            sub.grant_status
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".to_string()),
            sub.publish_blocked_reason
                .as_deref()
                .map(|r| format!(" — {r}"))
                .unwrap_or_default()
        ));
    } else {
        out.push_str("  visibility  local-only (private; re-run with --submit to upload)\n");
    }
    if let Some(raw) = &report.raw_outputs {
        out.push_str(&format!("  raw         {raw}\n"));
    }
    if let Some(e) = &report.output_error {
        out.push_str(&format!("  outputs     not written: {e}\n"));
    }
    if let Some(e) = report
        .submission
        .as_ref()
        .and_then(|s| s.raw_artifact_error.as_ref())
    {
        out.push_str(&format!("  raw upload  failed (run was submitted): {e}\n"));
    }
    out
}

/// Forward an embedded Hanzo Gen eval subcommand (`run`, `suites`, `results`, `inspect`, `bench`, `fhe-keygen`, `wedge`) directly in-process.
pub(crate) async fn run_gen_subcommand(verb: &str, rest: Vec<String>) -> Result<()> {
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push(verb.to_string());
    forwarded.extend(rest);
    hanzo_gen::embedded::minimal::cli::run(&forwarded, hanzo_gen::Root::user()).await
}

/// Entrypoint for `hanzo eval <run|suites|results|inspect|bench|fhe-keygen|wedge>` and
/// `hanzo eval <model> [--study <id>] [--manifest <file>] [--submit [--public] [--share-raw]]`.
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

    let project = runtime::discover_cwd_project()?;
    if args.model.is_none() {
        args.model = args
            .exec
            .model
            .clone()
            .or_else(|| project.as_ref().and_then(|p| p.config.model.name.clone()));
    }
    if args.suite.is_none() {
        if let Some(ref proj) = project {
            if !proj.config.science.benchmarks.is_empty() {
                args.suite = Some(proj.config.science.benchmarks.join(","));
            }
        }
    }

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
                    if let Some(ref suite) = args.suite {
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
            return runtime::emit_plan(&plan, false);
        }
        if !matches!(plan.mode, PlacementMode::Local) {
            let seam = seam.ok_or_else(|| {
                anyhow!("remote evaluation requires authentication — run `hanzo login`")
            })?;
            let model_name = args
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("model ID is required for `hanzo science eval`"))?;
            let mut cmd = format!("hanzo science eval {model_name}");
            if let Some(suite) = args.suite.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                cmd.push_str(&format!(" --suite {suite}"));
            }
            if let Some(study) = args.study.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                cmd.push_str(&format!(" --study {study}"));
            }
            if let Some(samples) = args.samples {
                cmd.push_str(&format!(" --samples {samples}"));
            }
            if args.submit {
                cmd.push_str(" --submit");
            }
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
        let env_api_key = crate::iam::run_credential::current()?
            .or_else(|| std::env::var("HANZO_API_KEY").ok());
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

    if args.exec.json {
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

    const VALID_MODEL_SHA: &str =
        "sha256:a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    const VALID_TOK_SHA: &str =
        "sha256:1029384756abcdef1029384756abcdef1029384756abcdef1029384756abcdef";
    const VALID_DATA_SHA: &str =
        "sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

    #[derive(Debug, Clone)]
    struct RecordedReq {
        method: String,
        path: String,
        auth: Option<String>,
        body: Value,
    }

    async fn spawn_mock_server(
        handler: impl Fn(&RecordedReq) -> (u16, Option<&'static str>, Value) + Send + Sync + 'static,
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
                    let body: Value = serde_json::from_slice(body_slice).unwrap_or(Value::Null);
                    let rec = RecordedReq {
                        method,
                        path,
                        auth,
                        body,
                    };
                    let (status, redirect_loc, resp_json) = handler_ref(&rec);
                    log_ref.lock().unwrap().push(rec);
                    let payload = serde_json::to_string(&resp_json).unwrap();
                    let loc_hdr = redirect_loc
                        .map(|l| format!("Location: {l}\r\n"))
                        .unwrap_or_default();
                    let http = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nX-Hanzo-Engine-Version: v1.7.110\r\n{loc_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            subcommand: None,
            model: Some("zen7".to_string()),
            suite: None,
            study: None,
            manifest: None,
            submit: false,
            public: false,
            share_raw: false,
            engine_url: None,
            samples: None,
            out: None,
            exec: ExecFlags::default(),
        }
    }

    #[test]
    fn loopback_validation_and_sha256_and_ci_invariants() {
        assert!(validate_loopback_url("http://127.0.0.1:36900").is_ok());
        assert!(validate_loopback_url("http://localhost:3690").is_ok());
        assert!(validate_loopback_url("https://api.hanzo.ai").is_err());
        assert!(validate_loopback_url("http://evil.example:36900").is_err());
        assert!(validate_loopback_url("http://10.0.0.5:36900").is_err());
        assert!(validate_loopback_url("http://user:pass@127.0.0.1:36900").is_err());

        assert!(is_valid_sha256_digest(VALID_MODEL_SHA));
        assert!(!is_valid_sha256_digest(
            "sha256:deadbeef12345678000000000000000000000000000000000000000000000000"
        ));
        assert!(!is_valid_sha256_digest("not-a-hash"));

        assert!(wilson_interval(0, 0).is_none());
        assert!(wilson_interval(1, 1).is_none());
        assert!(sample_mean_interval(&[84.5]).is_none());
        let ci = wilson_interval(80, 100).unwrap();
        assert!((ci.lo - 0.7112).abs() < 0.001);
        assert!((ci.hi - 0.8666).abs() < 0.001);
    }

    #[tokio::test]
    async fn offline_executes_all_items_never_fabricates_metrics_or_label_hashes_and_blocks_redirects(
    ) {
        let answers = Arc::new(Mutex::new(vec![
            "391",
            "wrong non-empty output",
            "{\"status\":\"verified\",\"count\":4}",
        ]));
        let answers_ref = answers.clone();
        let (engine_url, engine_reqs) = spawn_mock_server(move |req| {
            if req.path == "/v1/models" {
                return (200, None, json!({"data": [{"id": "zen7"}]}));
            }
            let content = {
                let mut q = answers_ref.lock().unwrap();
                if q.is_empty() {
                    ""
                } else {
                    q.remove(0)
                }
            };
            // Deliberately omit usage & timings — CLI MUST NOT invent 24/64 tokens or 20% TTFT!
            (
                200,
                None,
                json!({
                    "model": "zen7",
                    "choices": [{"message": {"content": content}}]
                }),
            )
        })
        .await;

        let report = execute_eval(&base_args(), &engine_url, None, None, false)
            .await
            .expect("offline eval succeeds with zero auth");

        assert!(report.offline);
        assert_eq!(report.metrics.questions, 3);
        assert_eq!(report.metrics.answered, 3);
        assert_eq!(report.metrics.completion, "complete");
        // Wrong non-empty answer MUST fail deterministic grading
        assert_eq!(report.metrics.passed, 2);
        // Zero fabricated performance metrics
        assert!(report.metrics.ttft_ms.is_none());
        assert!(report.metrics.decode_tok_per_sec.is_none());
        assert!(report.metrics.prefill_tok_per_sec.is_none());
        // Zero label-hashed artifact digests
        assert!(report.provenance.model_sha256.is_none());
        assert!(report.provenance.tokenizer_sha256.is_none());
        assert!(!has_verified_provenance(&report.provenance));

        {
            let reqs = engine_reqs.lock().unwrap();
            assert_eq!(reqs.iter().filter(|r| r.method == "POST").count(), 3);
            assert!(reqs.iter().all(|r| r.auth.is_none()));
        }

        // Non-loopback engine URL MUST be rejected before any network call
        let bad_host = execute_eval(&base_args(), "https://evil.example", None, None, false)
            .await
            .expect_err("non-loopback engine must fail");
        assert!(bad_host.to_string().contains("loopback-only"));

        // --submit without auth token MUST fail
        let mut no_auth_submit = base_args();
        no_auth_submit.submit = true;
        let auth_err = execute_eval(
            &no_auth_submit,
            &engine_url,
            Some("https://api.hanzo.ai"),
            None,
            false,
        )
        .await
        .expect_err("--submit without token must fail");
        assert!(auth_err.to_string().contains("--submit"));

        // Qualification study without --manifest MUST fail closed
        let mut study_args = base_args();
        study_args.study = Some("zen7-sovereign-qualification".to_string());
        let err = execute_eval(&study_args, &engine_url, None, None, false)
            .await
            .expect_err("study without manifest must fail closed");
        assert!(err.to_string().contains("manifest"));

        // Redirect from loopback engine MUST be rejected (not followed)
        let (redir_url, _) = spawn_mock_server(|req| {
            if req.path == "/v1/models" {
                return (200, None, json!({"data": [{"id": "zen7"}]}));
            }
            (302, Some("https://evil.example/steal"), json!({}))
        })
        .await;
        let mut single = base_args();
        single.samples = Some(1);
        let redir_rep = execute_eval(&single, &redir_url, None, None, false)
            .await
            .unwrap();
        assert_eq!(redir_rep.metrics.answered, 0);
        assert_eq!(redir_rep.metrics.completion, "partial");
        assert!(redir_rep.raw_samples[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("redirect"));
    }

    #[tokio::test]
    async fn submit_blocks_partial_and_unverified_publish_and_enforces_independent_public_and_share_raw(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("sovereign-manifest.json");
        let manifest = HarnessManifest {
            study_id: "zen7-sovereign-qualification".to_string(),
            benchmark: "zen7-sovereign-qualification".to_string(),
            split: "all".to_string(),
            harness_commit: "deadbeef12345678".to_string(),
            dataset_digest: VALID_DATA_SHA.to_string(),
            prompt_digest: VALID_DATA_SHA.to_string(),
            max_tokens: 128,
            timeout_secs: None,
            temperature: None,
            seed: None,
            items: vec![
                HarnessItem {
                    id: "q1".to_string(),
                    prompt: "Compute 17*23".to_string(),
                    expected_answer: "391".to_string(),
                    grader: "contains_exact".to_string(),
                },
                HarnessItem {
                    id: "q2".to_string(),
                    prompt: "Primes".to_string(),
                    expected_answer: "2,3,5,7,11,13".to_string(),
                    grader: "numbers_csv".to_string(),
                },
            ],
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let (engine_url, _) = spawn_mock_server(|req| {
            if req.path == "/v1/models" {
                return (
                    200,
                    None,
                    json!({
                        "data": [{
                            "id": "zen7",
                            "quantization": "MLX 4-bit",
                            "context_length": 131072,
                            "model_sha256": VALID_MODEL_SHA,
                            "tokenizer_sha256": VALID_TOK_SHA,
                            "adapter_sha256": "none",
                            "engine_revision": "v1.7.110"
                        }]
                    }),
                );
            }
            (
                200,
                None,
                json!({
                    "model": "zen7",
                    "choices": [{"message": {"content": "391 and 2,3,5,7,11,13"}}],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 18},
                    "timings": {"ttft_ms": 25.0, "predicted_per_second": 91.5, "prompt_per_second": 320.0}
                }),
            )
        })
        .await;

        let (api_url, api_reqs) = spawn_mock_server(|_req| (200, None, json!({"ok": true}))).await;

        // 1. Partial run (1 of 2 items) with --public MUST NOT call /v1/research/grants
        let mut partial_args = base_args();
        partial_args.manifest = Some(manifest_path.clone());
        partial_args.samples = Some(1);
        partial_args.submit = true;
        partial_args.public = true;
        let r_partial = execute_eval(
            &partial_args,
            &engine_url,
            Some(&api_url),
            Some("tok-1"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(r_partial.metrics.completion, "partial");
        assert!(r_partial.metrics.pass_rate_ci.is_none()); // n==1 omits CI
        let sub_p = r_partial.submission.as_ref().unwrap();
        assert_eq!(sub_p.visibility, "private");
        assert!(sub_p.grant_status.is_none());
        assert!(sub_p.publish_blocked_reason.is_some());
        {
            let reqs = api_reqs.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(paths, vec!["/v1/research/runs", "/v1/research/experiments"]);
            assert_eq!(reqs[1].body["attempts"].as_array().map(Vec::len), Some(0));
        }

        // 2. Complete + verified run with --submit --public (without --share-raw) -> grants public, omits raw attempts
        api_reqs.lock().unwrap().clear();
        let mut pub_args = base_args();
        pub_args.manifest = Some(manifest_path.clone());
        pub_args.out = Some(dir.path().join("out"));
        pub_args.submit = true;
        pub_args.public = true;
        let r_pub = execute_eval(&pub_args, &engine_url, Some(&api_url), Some("tok-2"), false)
            .await
            .unwrap();
        assert_eq!(r_pub.metrics.completion, "complete");
        assert!(r_pub.metrics.pass_rate_ci.is_some()); // n==2 emits Wilson CI
        let sub_pub = r_pub.submission.as_ref().unwrap();
        assert_eq!(sub_pub.visibility, "public");
        assert_eq!(sub_pub.grant_status, Some(200));
        assert!(!sub_pub.shared_raw_samples);
        {
            let reqs = api_reqs.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(
                paths,
                vec![
                    "/v1/research/runs",
                    "/v1/research/experiments",
                    "/v1/research/grants",
                ]
            );
            assert_eq!(reqs[1].body["attempts"].as_array().map(Vec::len), Some(0));
        }

        // 3. Complete + verified run with --submit --share-raw (without --public) -> shares attempts, stays private
        api_reqs.lock().unwrap().clear();
        let mut raw_args = base_args();
        raw_args.manifest = Some(manifest_path);
        raw_args.out = Some(dir.path().join("out"));
        raw_args.submit = true;
        raw_args.share_raw = true;
        let r_raw = execute_eval(&raw_args, &engine_url, Some(&api_url), Some("tok-3"), false)
            .await
            .unwrap();
        let sub_raw = r_raw.submission.as_ref().unwrap();
        assert_eq!(sub_raw.visibility, "private");
        assert!(sub_raw.shared_raw_samples);
        assert!(sub_raw.grant_status.is_none());
        assert_eq!(sub_raw.raw_artifact_status, Some(200));
        {
            let reqs = api_reqs.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(
                paths,
                vec![
                    "/v1/research/runs",
                    "/v1/research/experiments",
                    "/v1/research/artifacts"
                ]
            );
            assert_eq!(reqs[1].body["attempts"].as_array().map(Vec::len), Some(2));
            // The artifact is the JSONL on disk, tied to the run.
            let art = &reqs[2].body;
            assert_eq!(art["run_id"], r_raw.run_id.as_str());
            assert_eq!(art["kind"], "result");
            use base64::Engine as _;
            let sent = base64::engine::general_purpose::STANDARD
                .decode(art["content"].as_str().unwrap())
                .unwrap();
            let on_disk = std::fs::read(r_raw.raw_outputs.as_ref().unwrap()).unwrap();
            assert_eq!(sent, on_disk);
            assert_eq!(String::from_utf8(sent).unwrap().lines().count(), 2);
        }
        // Without --share-raw nothing is uploaded, but the file is still written.
        assert!(r_pub
            .raw_outputs
            .as_ref()
            .is_some_and(|p| std::path::Path::new(p).exists()));
        let report_json = std::path::Path::new(r_raw.raw_outputs.as_ref().unwrap())
            .with_file_name(format!("{}.report.json", r_raw.run_id));
        // report.json is written after the submission, so it carries the receipt.
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&report_json).unwrap()).unwrap();
        assert_eq!(on_disk["submission"]["raw_artifact_status"], 200);
    }

    fn choice_item(expected: &str) -> HarnessItem {
        HarnessItem {
            id: "c1".to_string(),
            prompt: "q".to_string(),
            expected_answer: expected.to_string(),
            grader: "choice_last".to_string(),
        }
    }

    #[test]
    fn choice_last_takes_the_last_anchored_answer_line() {
        let item = choice_item("C");
        assert_eq!(grade_item(&item, "think...\nANSWER: C"), Some(true));
        // Markdown around the key and the letter is allowed.
        assert_eq!(grade_item(&item, "**ANSWER: C**"), Some(true));
        assert_eq!(grade_item(&item, "## ANSWER: (C)"), Some(true));
        assert_eq!(grade_item(&item, "  ANSWER: **C**."), Some(true));
        assert_eq!(grade_item(&item, "ANSWER:C"), Some(true));
        // The key is upper case and the letter is upper case.
        assert_eq!(grade_item(&item, "answer: c"), Some(false));
        assert_eq!(grade_item(&item, "ANSWER: (c)"), Some(false));
        // Prose that merely contains the words is not an answer line.
        assert_eq!(last_choice("the answer: a lot of things"), None);
        assert_eq!(last_choice("Answer: I think it is C"), None);
        assert_eq!(last_choice("so ANSWER: C is it"), None);
        // The last answer line wins, even over a right first one.
        assert_eq!(
            grade_item(&item, "ANSWER: B\nrevising\nANSWER: C"),
            Some(true)
        );
        assert_eq!(grade_item(&item, "ANSWER: C\nANSWER: D"), Some(false));
        // A last line that names no letter leaves no answer: the earlier one does not stand in.
        assert_eq!(last_choice("ANSWER: C\nANSWER: unsure"), None);
        assert_eq!(grade_item(&item, "ANSWER: C\nANSWER: unsure"), Some(false));
        assert!(is_unparsed(&item, "ANSWER: C\nANSWER: unsure"));
        assert!(!is_unparsed(&item, "ANSWER: C"));
        // A word that starts with a letter, and letters outside A-J, are not letters.
        assert_eq!(last_choice("ANSWER: Cats"), None);
        assert_eq!(grade_item(&choice_item("J"), "ANSWER: K"), Some(false));
        assert_eq!(grade_item(&choice_item("J"), "ANSWER: J"), Some(true));
        assert_eq!(grade_item(&item, ""), Some(false));
        assert!(!is_unparsed(&item, ""));
    }

    #[tokio::test]
    async fn outputs_are_opt_in_a_failed_write_keeps_the_run_and_a_failed_upload_keeps_the_receipt()
    {
        let (engine_url, _) = spawn_mock_server(|req| {
            if req.path == "/v1/models" {
                return (200, None, json!({"data": [{"id": "zen7"}]}));
            }
            (
                200,
                None,
                json!({"choices": [{"message": {"content": "ANSWER: B"}}],
                       "usage": {"prompt_tokens": 3, "completion_tokens": 4}}),
            )
        })
        .await;
        let (api_url, api_reqs) = spawn_mock_server(|req| {
            if req.path == "/v1/research/artifacts" {
                (503, None, json!({"error": "down"}))
            } else {
                (200, None, json!({"ok": true}))
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("m.json");
        let manifest = HarnessManifest {
            study_id: "reasoning".to_string(),
            benchmark: "reasoning".to_string(),
            split: "all".to_string(),
            harness_commit: "deadbeef12345678".to_string(),
            dataset_digest: VALID_DATA_SHA.to_string(),
            prompt_digest: VALID_DATA_SHA.to_string(),
            max_tokens: 64,
            timeout_secs: None,
            temperature: Some(0.6),
            seed: Some(42),
            items: vec![choice_item("B")],
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        // No --out: nothing but the manifest is in the directory.
        let mut args = base_args();
        args.manifest = Some(manifest_path.clone());
        let r = execute_eval(&args, &engine_url, None, None, false)
            .await
            .unwrap();
        assert!(r.raw_outputs.is_none() && r.output_error.is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // --out under a path that is a file: the write fails, the run is still returned and submitted.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"a file").unwrap();
        args.out = Some(blocked.join("sub"));
        args.submit = true;
        args.share_raw = true;
        let r = execute_eval(&args, &engine_url, Some(&api_url), Some("tok"), false)
            .await
            .unwrap();
        assert!(r.output_error.is_some() && r.raw_outputs.is_none());
        assert_eq!(r.metrics.passed, 1);

        // The artifact upload failed after the run was posted: recorded, not raised.
        let sub = r.submission.as_ref().unwrap();
        assert_eq!(sub.runs_status, 200);
        assert_eq!(sub.raw_artifact_status, None);
        assert!(sub.raw_artifact_error.as_deref().unwrap().contains("503"));
        let reqs = api_reqs.lock().unwrap();
        // The seed rides in the run payload.
        assert_eq!(reqs[0].path, "/v1/research/runs");
        assert_eq!(reqs[0].body["runs"][0]["seed"], 42);
    }

    #[test]
    fn manifest_knobs_default_and_validate() {
        let base = |extra: &str| -> HarnessManifest {
            serde_json::from_str(&format!(
                r#"{{"study_id":"s","benchmark":"b","split":"all","harness_commit":"abc",
                "dataset_digest":"{VALID_DATA_SHA}","prompt_digest":"{VALID_DATA_SHA}",
                "max_tokens":64,{extra}
                "items":[{{"id":"i","prompt":"p","expected_answer":"A","grader":"choice_last"}}]}}"#
            ))
            .unwrap()
        };
        // An existing manifest, with none of the new keys, keeps its old behaviour.
        let old = base("");
        assert_eq!(old.params(), RunParams::default());
        assert_eq!(RunParams::default().timeout, Duration::from_secs(60));
        assert!(old.validate().is_ok());

        let m = base(r#""timeout_secs":900,"temperature":0.6,"seed":7,"#);
        assert_eq!(
            m.params(),
            RunParams {
                timeout: Duration::from_secs(900),
                temperature: 0.6,
                seed: Some(7)
            }
        );
        assert!(m.validate().is_ok());
        assert!(base(r#""timeout_secs":0,"#).validate().is_err());
        assert!(base(r#""timeout_secs":86401,"#).validate().is_err());
        assert!(base(r#""temperature":-0.1,"#).validate().is_err());
        assert!(base(r#""temperature":3,"#).validate().is_err());

        let mut bad = base("");
        bad.items[0].expected_answer = "K".to_string();
        assert!(bad.validate().is_err());
    }

    #[tokio::test]
    async fn manifest_temperature_and_seed_reach_the_engine() {
        let (engine_url, reqs) = spawn_mock_server(|req| {
            if req.path == "/v1/models" {
                return (200, None, json!({"data": [{"id": "zen7"}]}));
            }
            (
                200,
                None,
                json!({"choices": [{"message": {"content": "ANSWER: B"}}],
                       "usage": {"prompt_tokens": 3, "completion_tokens": 4}}),
            )
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("m.json");
        let manifest = HarnessManifest {
            study_id: "reasoning".to_string(),
            benchmark: "reasoning".to_string(),
            split: "all".to_string(),
            harness_commit: "deadbeef12345678".to_string(),
            dataset_digest: VALID_DATA_SHA.to_string(),
            prompt_digest: VALID_DATA_SHA.to_string(),
            max_tokens: 64,
            timeout_secs: Some(600),
            temperature: Some(0.6),
            seed: Some(42),
            items: vec![choice_item("B")],
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        let mut args = base_args();
        args.manifest = Some(manifest_path);
        args.out = Some(dir.path().join("out"));
        let report = execute_eval(&args, &engine_url, None, None, false)
            .await
            .unwrap();
        assert_eq!(report.metrics.passed, 1);
        assert_eq!(report.study.temperature, 0.6);
        assert_eq!(report.study.seed, Some(42));
        let reqs = reqs.lock().unwrap();
        let chat = reqs
            .iter()
            .find(|r| r.path == "/v1/chat/completions")
            .unwrap();
        assert_eq!(chat.body["temperature"], 0.6);
        assert_eq!(chat.body["seed"], 42);
        // The raw output of the item is on disk, one line, graded.
        let line = std::fs::read_to_string(report.raw_outputs.unwrap()).unwrap();
        let row: Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
        assert_eq!(row["response"], "ANSWER: B");
        assert_eq!(row["passed"], true);
    }

    #[tokio::test]
    async fn the_manifest_timeout_bounds_one_item() {
        // An engine that accepts and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let item = choice_item("A");
        let url = reqwest::Url::parse(&engine_url).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let params = RunParams {
            timeout: Duration::from_secs(1),
            ..RunParams::default()
        };
        let t0 = Instant::now();
        let (sample, _, _) = run_loopback_item(&client, &url, "zen7", 8, &params, &item).await;
        let took = t0.elapsed();
        assert!(
            sample.error.is_some(),
            "a silent engine must fault the item"
        );
        assert!(sample.passed.is_none());
        assert!(
            took >= Duration::from_millis(900) && took < Duration::from_secs(10),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn sse_streaming_measures_real_ttft_and_ungraded_items_report_perf_only() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_head = String::from_utf8_lossy(&buf[..n]);
                    if req_head.starts_with("GET /v1/models") {
                        let body = json!({"data": [{"id": "zen7"}]}).to_string();
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(http.as_bytes()).await;
                        return;
                    }
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Hanzo-Engine-Version: v1.7.110\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    tokio::time::sleep(Duration::from_millis(12)).await;
                    let c1 = "data: {\"model\":\"zen7\",\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n";
                    let _ = stream.write_all(c1.as_bytes()).await;
                    tokio::time::sleep(Duration::from_millis(8)).await;
                    let c2 = "data: {\"model\":\"zen7\",\"choices\":[{\"delta\":{\"content\":\"world\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20}}\n\ndata: [DONE]\n\n";
                    let _ = stream.write_all(c2.as_bytes()).await;
                });
            }
        });
        let engine_url = format!("http://127.0.0.1:{}", addr.port());

        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("perf-only.json");
        let manifest = HarnessManifest {
            study_id: "zen7-perf-only".to_string(),
            benchmark: "zen7-perf-only".to_string(),
            split: "perf".to_string(),
            harness_commit: "deadbeef12345678".to_string(),
            dataset_digest: VALID_DATA_SHA.to_string(),
            prompt_digest: VALID_DATA_SHA.to_string(),
            max_tokens: 64,
            timeout_secs: None,
            temperature: None,
            seed: None,
            items: vec![
                HarnessItem {
                    id: "perf-1".to_string(),
                    prompt: "Write a short greeting.".to_string(),
                    expected_answer: String::new(),
                    grader: "none".to_string(),
                },
                HarnessItem {
                    id: "perf-2".to_string(),
                    prompt: "Write another greeting.".to_string(),
                    expected_answer: String::new(),
                    grader: "none".to_string(),
                },
            ],
        };
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let mut args = base_args();
        args.manifest = Some(manifest_path);
        let report = execute_eval(&args, &engine_url, None, None, false)
            .await
            .expect("SSE perf-only eval succeeds");

        assert_eq!(report.schema_version, RECEIPT_SCHEMA_VERSION);
        assert_eq!(report.metrics.questions, 2);
        assert_eq!(report.metrics.answered, 2);
        assert_eq!(report.metrics.graded, 0);
        assert_eq!(report.metrics.grading_status, "ungraded");
        assert_eq!(report.metrics.passed, 0);
        assert!(report.metrics.pass_rate.is_none());
        assert!(report.metrics.pass_rate_ci.is_none());
        assert!(report.raw_samples.iter().all(|s| s.passed.is_none()));
        assert!(report
            .raw_samples
            .iter()
            .all(|s| s.response == "hello world"));
        // Real measured SSE TTFT & token throughput present
        assert!(report.metrics.ttft_ms.is_some());
        assert!(report.metrics.decode_tok_per_sec.is_some());
        assert!(report.metrics.prefill_tok_per_sec.is_some());
        assert!(format_report(&report).contains("ungraded (perf-only)"));
    }

    fn fixture(name: &str) -> Value {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/receipt")
            .join(name);
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn engine_receipt_maps_measured_values_and_keeps_missing_ones_missing() {
        let graded = parse_engine_eval_receipt(&fixture("p-graded.json"), "s")
            .expect("verified receipt parses");
        assert_eq!(graded.questions, 2);
        assert_eq!(graded.samples[0].ttft_ms, Some(100));
        assert_eq!(graded.samples[0].total_ms, 500);
        assert_eq!(graded.samples[0].passed, Some(true));
        assert_eq!(graded.samples[1].passed, Some(false));
        assert!(graded.model_sha256.is_some() && graded.tokenizer_sha256.is_some());
        assert!(graded.dataset_digest.is_some());
        // 40 completion tokens over 400 ms of decode
        assert_eq!(graded.samples[0].decode_tok_per_sec, Some(100.0));

        let ungraded = parse_engine_eval_receipt(&fixture("p-ungraded.json"), "s").unwrap();
        assert!(ungraded.model_sha256.is_none());
        assert_eq!(ungraded.samples[0].ttft_ms, None);
        assert_eq!(ungraded.samples[0].decode_tok_per_sec, None);
        assert!(ungraded.samples.iter().all(|s| s.passed.is_none()));
    }

    #[test]
    fn unverified_and_invalid_receipts_never_qualify() {
        assert!(parse_engine_eval_receipt(&fixture("p-legacy-cli-v1.json"), "s").is_none());
        for bad in [
            "n-tampered-total.json",
            "n-digest-label.json",
            "n-schema-unknown-version.json",
        ] {
            assert!(
                parse_engine_eval_receipt(&fixture(bad), "s").is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn wedge_subcommand_preserves_trailing_flags_including_help() {
        use clap::Parser;
        #[derive(Parser)]
        struct EvalCli {
            #[command(flatten)]
            eval: EvalArgs,
        }

        let parsed = EvalCli::try_parse_from([
            "eval",
            "wedge",
            "omniscience",
            "--suite",
            "items.jsonl",
            "--engine-url",
            "http://127.0.0.1:36900",
            "--checkpoint-sha256",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--abstention",
            "calibrated",
            "--concurrency",
            "2",
            "--resume",
            "--json",
        ])
        .expect("`eval wedge ...` parses");
        match parsed.eval.subcommand {
            Some(EvalSubcommand::Wedge { args }) => {
                assert_eq!(args.first().map(String::as_str), Some("omniscience"));
                assert!(args.iter().any(|a| a == "--abstention"));
                assert!(args.iter().any(|a| a == "--resume"));
                assert!(args.iter().any(|a| a == "--json"));
            }
            other => panic!("expected EvalSubcommand::Wedge, got {other:?}"),
        }

        let help = EvalCli::try_parse_from(["eval", "wedge", "--help"])
            .expect("`eval wedge --help` forwards help flag");
        assert!(matches!(
            help.eval.subcommand,
            Some(EvalSubcommand::Wedge { args }) if args == vec!["--help"]
        ));
    }
}
