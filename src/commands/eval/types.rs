//! Data models, CLI flags, and 4-scope runtime consent definitions for `hanzo eval`.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::receipt;
use crate::runtime::ExecFlags;

/// Canonical Engine verification receipt schema (`hanzo.verification-receipt/1`).
pub const CANONICAL_RECEIPT_SCHEMA: &str = receipt::SCHEMA;
/// Report wrapper schema version (kept for backward compatibility; canonical `verification_receipt`
/// always carries `hanzo.verification-receipt/1`).
pub const RECEIPT_SCHEMA_VERSION: &str = "hanzo.open_science.receipt.v1";

pub(super) const DEFAULT_ITEM_TIMEOUT_SECS: u64 = 60;
pub(super) const MAX_ITEM_TIMEOUT_SECS: u64 = 86_400;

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

/// Four strictly independent runtime consent scopes (all private/off by default).
/// Enabling any one scope NEVER implies or enables any other scope.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalConsent {
    /// (a) Public grant requested by legacy callers, unsupported for local diagnostics.
    pub publish_verified_results: bool,
    /// (b) Separately opt into private upload of per-item outputs.
    pub share_raw_samples: bool,
    /// (c) Opt into local `hanzod` idle compute contribution (requires verified worker receipt).
    pub contribute_idle_compute: bool,
    /// (d) Training grant requested by legacy callers, unsupported for local diagnostics.
    pub participate_distributed_training: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerAuthorizationReceipt {
    pub authorized: bool,
    pub worker_id: Option<String>,
    pub local_first_pause: bool,
    pub signed_manifests_only: bool,
}

impl Default for WorkerAuthorizationReceipt {
    fn default() -> Self {
        Self {
            authorized: false,
            worker_id: None,
            local_first_pause: true,
            signed_manifests_only: true,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct EvalArgs {
    #[command(subcommand)]
    pub subcommand: Option<EvalSubcommand>,

    /// Model ID or alias to verify locally (e.g. `zen7`, `zen7-mini`, `zen7-coder`, `zen7-cyber`)
    #[arg(id = "target_model", value_name = "MODEL")]
    pub model: Option<String>,

    /// Benchmark suite name. Only the default quick-perf may use the built-in diagnostic.
    #[arg(long, value_name = "SUITE")]
    pub suite: Option<String>,

    /// Study ID to pull and reproduce (e.g. `zen7-sovereign-qualification`)
    #[arg(long, value_name = "STUDY_ID")]
    pub study: Option<String>,

    /// Path to a revision-pinned local harness manifest JSON (required for qualification studies)
    #[arg(long, value_name = "FILE")]
    pub manifest: Option<PathBuf>,

    /// Local model weights file or sharded directory on disk to hash with real streaming SHA-256
    #[arg(long = "weights-path", value_name = "PATH")]
    pub weights_path: Option<PathBuf>,

    /// Local tokenizer file on disk to hash with real streaming SHA-256
    #[arg(long = "tokenizer-path", value_name = "FILE")]
    pub tokenizer_path: Option<PathBuf>,

    /// Local adapter file on disk to hash with real streaming SHA-256
    #[arg(long = "adapter-path", value_name = "FILE")]
    pub adapter_path: Option<PathBuf>,

    /// File a private aggregate in the active IAM project via /v1/research/artifacts.
    /// Only Cloud Eval can create scored runs. Raw samples require --share-raw.
    /// Local evidence is saved first under --out or the Hanzo research/wal/eval directory.
    #[arg(long)]
    pub submit: bool,

    /// Public grants require a separate authorized action and cannot be issued by local eval.
    #[arg(long, requires = "submit")]
    pub public: bool,

    /// Also upload private responses, grades and available answers (requires --submit).
    /// Missing output leaves the aggregate filed and reports a raw delivery failure.
    #[arg(long = "share-raw", requires = "submit")]
    pub share_raw: bool,

    /// Consent scope (c): opt into local `hanzod` idle compute (verified against local worker receipt)
    #[arg(long = "contribute-idle")]
    pub contribute_idle: bool,

    /// Training grants require a separate authorized action and cannot be issued by local eval.
    #[arg(long, requires = "submit")]
    pub trainable: bool,

    /// Local loopback engine URL (defaults to `HANZO_ENGINE_URL` or `http://127.0.0.1:36900`)
    #[arg(long = "engine-url", value_name = "URL")]
    pub engine_url: Option<String>,

    /// Run a subset of quick-perf or a pinned manifest. Named Engine suites require a full run.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub samples: Option<u32>,

    /// Save the local report and raw samples in <run_id>.report.json and <run_id>.raw.jsonl.
    /// <run_id>.receipt.json is optional. Chat responses without X-Hanzo-Engine-Version
    /// produce diagnostics only. Native verification preserves the Engine receipt.
    /// With --submit, the pre-delivery report is preserved as <run_id>.measurement.json.
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,

    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,
}

impl EvalArgs {
    /// Request local output independently of permission to send it to Research.
    pub(super) fn include_outputs(&self) -> bool {
        self.out.is_some() || self.share_raw
    }

    pub fn consent(&self) -> EvalConsent {
        EvalConsent {
            publish_verified_results: self.public,
            share_raw_samples: self.share_raw,
            contribute_idle_compute: self.contribute_idle,
            participate_distributed_training: self.trainable,
        }
    }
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
    /// Grading strategy: `"exact"` | `"contains_exact"` | `"numeric"` | `"numbers_csv"` |
    /// `"json_status_count"` | `"choice_last"` | `"none"`
    #[serde(default = "default_grader")]
    pub grader: String,
}

fn default_grader() -> String {
    "contains_exact".to_string()
}

pub(super) const VALID_GRADERS: &[&str] = &[
    "exact",
    "contains_exact",
    "numeric",
    "numbers_csv",
    "json_status_count",
    "choice_last",
    "none",
];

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

    /// Refuse a manifest whose knobs, graders, IDs, or answers cannot be honoured.
    pub fn validate(&self) -> Result<()> {
        if self.items.is_empty() {
            bail!("harness manifest contains zero items");
        }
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
        let mut seen = std::collections::HashSet::with_capacity(self.items.len());
        for item in &self.items {
            if item.id.trim().is_empty() {
                bail!("harness item has an empty id");
            }
            if !seen.insert(item.id.as_str()) {
                bail!("harness manifest has duplicate item id `{}`", item.id);
            }
            if !VALID_GRADERS.contains(&item.grader.as_str()) {
                bail!("item {} uses unknown grader {:?}", item.id, item.grader);
            }
            if item.grader == "choice_last"
                && super::integrity::choice_letter(&item.expected_answer).is_none()
            {
                bail!(
                    "item {} uses grader choice_last, so expected_answer must be one letter A-J (got {:?})",
                    item.id,
                    item.expected_answer
                );
            }
            if item.grader == "numeric"
                && super::integrity::parse_numeric(&item.expected_answer).is_none()
            {
                bail!(
                    "item {} uses grader numeric, so expected_answer must be a finite number (got {:?})",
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

/// The Engine's measured response identity. The base checkpoint includes
/// loader inputs beyond the weight files, and a stack has one adapter digest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServedEngine {
    pub checkpoint_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
}

impl ServedEngine {
    pub(super) fn validate(&self) -> Result<()> {
        for raw in [
            Some(&self.checkpoint_sha256),
            self.adapter_sha256.as_ref(),
            self.binary_sha256.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if raw.len() != 64
                || !super::integrity::is_valid_sha256_digest(&format!("sha256:{raw}"))
            {
                bail!("Invalid served digest");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalProvenance {
    pub checkpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_engine: Option<ServedEngine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights_scheme: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_answer: Option<String>,
    #[serde(default)]
    pub grader: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tok_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill_tok_per_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_us: Option<u64>,
    pub total_ms: u64,
    #[serde(default)]
    pub total_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The response held no readable answer for its grader; it was graded wrong.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unparsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_tok_per_sec_ci: Option<SampleConfidenceInterval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms_ci: Option<SampleConfidenceInterval>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionReceipt {
    pub run_id: String,
    /// Legacy submissions only. Never infer a scored run from private artifact storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiments_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_status: Option<u16>,
    /// False signals byte-identical material already present in this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_created: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_artifact_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_status: Option<u16>,
    pub visibility: String,
    #[serde(default)]
    pub trainable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_blocked_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trainable_blocked_reason: Option<String>,
    pub shared_raw_samples: bool,
    /// Status of the raw-outputs artifact upload; present only with `--share-raw`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_artifact_status: Option<u16>,
    /// Why the upload failed, when the private aggregate was already filed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_artifact_error: Option<String>,
}

/// The files explicitly named by the caller, independent of which artifacts
/// the Engine reports as loaded. Local paths never enter a submitted report.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalFiles {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights_scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenizer_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub schema_version: String,
    pub run_id: String,
    pub model: String,
    pub study: StudySpec,
    pub started_at: String,
    pub ended_at: String,
    /// Monotonic CLI dispatch-to-response interval in microseconds. Includes
    /// transport overhead, excludes local file checks, persistence and upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_wall_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_files: Option<LocalFiles>,
    pub hardware: HardwareProvenance,
    pub provenance: EvalProvenance,
    pub metrics: EvalMetrics,
    pub offline: bool,
    #[serde(default)]
    pub consent: EvalConsent,
    #[serde(default)]
    pub idle_compute_authorized: bool,
    /// Canonical `hanzo.verification-receipt/1` document verified through `commands::receipt::read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_receipt: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission: Option<SubmissionReceipt>,
    /// Where the per-item outputs were written, as JSON lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_outputs: Option<String>,
    /// Why `--out` could not be written, when it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_error: Option<String>,
    #[serde(default, skip_serializing)]
    pub raw_samples: Vec<EvalSample>,
}

impl EvalReport {
    /// Report diagnostics first, then tell a managed worker whether all requested
    /// answers arrived. Wrong answers are valid measurements. Transport failures
    /// and missing outputs must never look like successful job completion.
    pub(super) fn check_outcome(&self, sample_limit: Option<u32>) -> Result<()> {
        if self.consent.share_raw_samples
            && !self
                .submission
                .as_ref()
                .is_some_and(|s| s.shared_raw_samples && s.raw_artifact_error.is_none())
        {
            bail!("Raw delivery unconfirmed. Check the retained report before retrying");
        }
        if self.output_error.is_some() {
            bail!("could not save the requested evaluation outputs");
        }
        let expected = sample_limit.map_or(self.metrics.questions, |n| {
            self.metrics.questions.min(n as usize)
        });
        let answered = self
            .raw_samples
            .iter()
            .filter(|sample| sample.error.is_none())
            .count();
        if expected == 0
            || self.raw_samples.len() != expected
            || answered != expected
            || answered != self.metrics.answered
        {
            bail!("incomplete evaluation, {answered} of {expected} requested items answered");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ObservedArtifact {
    pub engine_version: Option<String>,
    pub served_engine: Option<ServedEngine>,
    pub model_id: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u64>,
    pub model_sha256: Option<String>,
    pub weights_scheme: Option<String>,
    pub tokenizer_sha256: Option<String>,
    pub adapter_sha256: Option<String>,
    pub engine_revision: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ParsedEngineReceipt {
    pub samples: Vec<EvalSample>,
    pub model_id: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u64>,
    pub model_sha256: Option<String>,
    pub weights_scheme: Option<String>,
    pub tokenizer_sha256: Option<String>,
    pub adapter_sha256: Option<String>,
    pub engine_revision: Option<String>,
    pub harness_commit: Option<String>,
    pub dataset_digest: Option<String>,
    pub prompt_digest: Option<String>,
    pub questions: usize,
    pub canonical_receipt: Option<Value>,
}
