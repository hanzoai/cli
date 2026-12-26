//! Cryptographic disk hashing, loopback URL enforcement, deterministic grading,
//! statistical confidence intervals, and canonical `hanzo.verification-receipt/1` emission.

use std::fs::File;
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::types::{
    ConfidenceInterval, EvalProvenance, EvalSample, HardwareProvenance, HarnessItem,
    SampleConfidenceInterval, StudySpec,
};
use crate::commands::receipt;

const Z_95: f64 = 1.959_963_984_540_054;
const WEIGHT_EXTENSIONS: &[&str] = &["safetensors", "gguf", "bin", "npz", "pt"];

/// Two-sided 95% Student-t critical values for df = 1..=30 (alpha = 0.05).
const STUDENT_T_95: [f64; 31] = [
    0.0, 12.7062, 4.3027, 3.1824, 2.7764, 2.5706, 2.4469, 2.3646, 2.3060, 2.2622, 2.2281, 2.2010,
    2.1788, 2.1604, 2.1448, 2.1314, 2.1199, 2.1098, 2.1009, 2.0930, 2.0860, 2.0796, 2.0739, 2.0687,
    2.0639, 2.0595, 2.0555, 2.0518, 2.0484, 2.0452, 2.0423,
];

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
    let is_v4_loopback = host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
    if !(is_v4_loopback || matches!(host.as_str(), "localhost" | "[::1]" | "::1")) {
        bail!("loopback-only violation: refusing non-loopback local engine host `{host}`");
    }
    Ok(parsed)
}

/// Returns true only for a genuine `sha256:<64 lowercase hex>` digest
/// (rejects labels, non-hex strings, and zero-padded fake digests).
pub fn is_valid_sha256_digest(value: &str) -> bool {
    let Some(hex) = value.trim().strip_prefix("sha256:") else {
        return false;
    };
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    !hex.ends_with("000000000000000000000000") && !hex.starts_with("000000000000000000000000")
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

pub(super) fn sha256_prefixed(input: &str) -> String {
    receipt::sha256_hex(input.as_bytes())
}

/// Compute streaming cryptographic SHA-256 over the actual bytes of a file on disk.
/// Fails closed if the file does not exist, is not a regular file, or cannot be read.
pub fn sha256_file(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot stat artifact file {}", path.display()))?;
    if !meta.is_file() {
        bail!(
            "cannot hash artifact {}: expected a regular file",
            path.display()
        );
    }
    let mut file =
        File::open(path).with_context(|| format!("cannot open artifact {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("cannot read artifact {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(7 + digest.len() * 2);
    hex.push_str("sha256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Hash local model weights on disk: single file -> `("sha256:...", "file")`, or directory of
/// weight shards -> deterministic `("sha256:...", "sharded-manifest")`.
/// Strictly fails closed if missing, empty, or unreadable (NEVER hashes model labels).
pub fn sha256_weights_path(path: &Path) -> Result<(String, &'static str)> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot stat model weights {}", path.display()))?;
    if meta.is_file() {
        return Ok((sha256_file(path)?, "file"));
    }
    if !meta.is_dir() {
        bail!(
            "cannot hash model weights {}: neither a file nor directory",
            path.display()
        );
    }

    let mut shards: Vec<(String, PathBuf, u64)> = Vec::new();
    collect_weight_shards(path, path, &mut shards)?;
    if shards.is_empty() {
        bail!(
            "cannot hash model weights {}: directory contains no weight files",
            path.display()
        );
    }
    shards.sort_by(|a, b| a.0.cmp(&b.0));

    let mut manifest = Sha256::new();
    for (rel, full, size) in shards {
        let digest = sha256_file(&full)?;
        manifest.update(rel.as_bytes());
        manifest.update(b"\0");
        manifest.update(digest.as_bytes());
        manifest.update(b"\0");
        manifest.update(size.to_string().as_bytes());
        manifest.update(b"\n");
    }
    let digest = manifest.finalize();
    let mut hex = String::with_capacity(7 + digest.len() * 2);
    hex.push_str("sha256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((hex, "sharded-manifest"))
}

fn collect_weight_shards(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf, u64)>,
) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read weights directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let p = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_weight_shards(root, &p, out)?;
        } else if meta.is_file() {
            let ext_ok = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| WEIGHT_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
            if ext_ok {
                let rel = p
                    .strip_prefix(root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, p, meta.len()));
            }
        }
    }
    Ok(())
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

/// `A`-`J` from a one-letter answer, any case.
pub(super) fn choice_letter(raw: &str) -> Option<char> {
    let mut it = raw.trim().chars();
    let c = it.next()?.to_ascii_uppercase();
    (it.next().is_none() && ('A'..='J').contains(&c)).then_some(c)
}

/// Parse a finite number from a raw string (stripping outer commas/whitespace/trailing period).
pub(super) fn parse_numeric(raw: &str) -> Option<f64> {
    let clean = raw
        .trim()
        .trim_end_matches(['.', ',', ';'])
        .replace(',', "");
    if clean.is_empty() {
        return None;
    }
    clean.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn last_numeric_token(response: &str) -> Option<f64> {
    let mut last: Option<f64> = None;
    for tok in response.split_whitespace() {
        let stripped = tok.trim_matches(|c: char| {
            !c.is_ascii_digit() && c != '-' && c != '+' && c != '.' && c != ','
        });
        if let Some(v) = parse_numeric(stripped) {
            last = Some(v);
        }
    }
    last
}

/// What one line says: `None` when it is not an `ANSWER:` line, `Some(None)` when it
/// is one but names no letter, `Some(Some(c))` when it names `c`.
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
/// is graded on where it ended.
pub fn last_choice(response: &str) -> Option<char> {
    response
        .lines()
        .filter_map(answer_line)
        .next_back()
        .flatten()
}

/// A `choice_last` item whose response gives no readable answer.
pub(super) fn is_unparsed(item: &HarnessItem, response: &str) -> bool {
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
        "exact" => trimmed == item.expected_answer.trim(),
        "numeric" => match (
            parse_numeric(&item.expected_answer),
            last_numeric_token(trimmed),
        ) {
            (Some(want), Some(got)) => (want - got).abs() <= 1e-9_f64.max(want.abs() * 1e-9),
            _ => false,
        },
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
        "contains_exact" => {
            let needle = item.expected_answer.trim();
            !needle.is_empty() && trimmed.contains(needle)
        }
        _ => false,
    };
    Some(verdict)
}

pub(super) fn quick_perf_items() -> Vec<HarnessItem> {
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

/// Emit a canonical, self-verified `hanzo.verification-receipt/1` JSON document from a
/// deterministic (`temperature == 0`) completed run. Returns `None` if sampling was
/// non-deterministic or zero items succeeded (never coerces non-zero temperature to 0).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_canonical_receipt(
    model_id: &str,
    study: &StudySpec,
    provenance: &EvalProvenance,
    started_at: &str,
    ended_at: &str,
    questions: usize,
    samples: &[EvalSample],
    include_outputs: bool,
) -> Option<Value> {
    if study.temperature != 0.0 || questions == 0 {
        return None;
    }
    let succeeded: Vec<&EvalSample> = samples.iter().filter(|s| s.error.is_none()).collect();
    if succeeded.is_empty() {
        return None;
    }
    let dataset_sha256 = study
        .dataset_digest
        .as_deref()
        .filter(|d| receipt::is_digest(d))
        .map(ToString::to_string)?;
    let harness_sha256 = provenance
        .harness_commit
        .as_deref()
        .filter(|d| receipt::is_digest(d))
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            sha256_prefixed(
                &serde_json::to_string(&json!({
                    "harness": provenance.harness_commit.as_deref().unwrap_or(study.source.as_str()),
                    "benchmark": study.benchmark,
                    "split": study.split,
                }))
                .unwrap_or_default(),
            )
        });

    let weights = match (
        provenance
            .model_sha256
            .as_deref()
            .filter(|d| receipt::is_digest(d)),
        provenance.weights_scheme.as_deref(),
    ) {
        (Some(sha), Some("sharded-manifest")) => Some(receipt::Weights {
            sha256: sha.to_string(),
            scheme: receipt::WeightsScheme::ShardedManifest,
        }),
        (Some(sha), _) => Some(receipt::Weights {
            sha256: sha.to_string(),
            scheme: receipt::WeightsScheme::File,
        }),
        _ => None,
    };

    let items: Vec<receipt::Measured> = succeeded
        .iter()
        .map(|s| {
            let grade = match s.passed {
                None => receipt::Grade::None,
                Some(ok) => receipt::Grade::Exact(ok),
            };
            let total_us = if s.total_us > 0 {
                s.total_us
            } else {
                s.total_ms.saturating_mul(1000)
            };
            receipt::Measured {
                id: s.item_id.clone(),
                prompt_tokens: s.prompt_tokens,
                completion_tokens: s.completion_tokens,
                cached_prompt_tokens: None,
                ttft_us: s
                    .ttft_us
                    .or_else(|| s.ttft_ms.map(|m| m.saturating_mul(1000))),
                prefill_us: s.prefill_us,
                decode_us: s.decode_us,
                total_us,
                grade,
                output: s.response.clone(),
            }
        })
        .collect();

    let run = receipt::Run {
        engine_version: provenance
            .engine_revision
            .clone()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
        engine_revision: provenance.engine_revision.clone(),
        model_id: model_id.to_string(),
        weights,
        tokenizer_sha256: provenance
            .tokenizer_sha256
            .as_deref()
            .filter(|d| receipt::is_digest(d))
            .map(ToString::to_string),
        quantization: provenance.quantization.clone(),
        context_length: provenance.context_length,
        suite_id: study.id.clone(),
        dataset_sha256,
        harness_sha256,
        items_total: questions as u64,
        max_tokens: study.max_tokens as u64,
        started_at: started_at.to_string(),
        ended_at: ended_at.to_string(),
        items,
    };
    receipt::emit(&run, include_outputs).ok()
}
