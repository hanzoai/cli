//! Authenticated HIP-0512 submission (with 4 strictly independent consent gates),
//! disk output writers (`<run_id>.receipt.json`, `<run_id>.report.json`, `<run_id>.raw.jsonl`),
//! and human-readable report formatting.

use anyhow::{bail, Context, Result};
use colored::*;
use serde_json::{json, Value};

use super::integrity::{has_verified_provenance, is_valid_sha256_digest};
use super::types::{
    EvalConsent, EvalReport, EvalSample, SubmissionReceipt, CANONICAL_RECEIPT_SCHEMA,
};
use crate::config::Config;
use crate::iam::{paths, store};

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

pub(super) async fn submit_report(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    report: &EvalReport,
    consent: EvalConsent,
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

    let qualification_block = if !is_complete {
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
    };

    let publish_blocked_reason = if consent.publish_verified_results {
        qualification_block.clone()
    } else {
        None
    };
    let trainable_blocked_reason = if consent.participate_distributed_training {
        qualification_block
    } else {
        None
    };
    let can_publish = consent.publish_verified_results && publish_blocked_reason.is_none();
    let can_train = consent.participate_distributed_training && trainable_blocked_reason.is_none();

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
    if let Some(s) = &report.provenance.weights_scheme {
        notes_map.insert("weights_scheme".to_string(), json!(s));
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
    if let Some(rcpt) = &report.verification_receipt {
        notes_map.insert(
            "verification_receipt_schema".to_string(),
            json!(CANONICAL_RECEIPT_SCHEMA),
        );
        if let Some(sha) = rcpt.get("receipt_sha256").and_then(Value::as_str) {
            notes_map.insert("receipt_sha256".to_string(), json!(sha));
        }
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
        let (lo, hi) = report
            .metrics
            .ttft_ms_ci
            .as_ref()
            .map(|ci| (Some(ci.lo), Some(ci.hi)))
            .unwrap_or((None, None));
        let ttft_n = report
            .raw_samples
            .iter()
            .filter(|s| s.error.is_none() && s.ttft_ms.is_some())
            .count();
        measures.push(json!({
            "category": "all",
            "metric": "ttft_ms",
            "value": ttft as f64,
            "lo": lo,
            "hi": hi,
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

    // STRICT CONSENT SCOPE (b): raw sample outputs transmitted ONLY when `--share-raw` is set.
    let attempts: Vec<Value> = if consent.share_raw_samples {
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

    // STRICT CONSENT SCOPES (a) & (d): publish and trainable are independently gated on `/grants`.
    let grant_status = if can_publish || can_train {
        let current = crate::iam::run_credential::current()?;
        let grant_resp = client
            .post(format!("{api_base}/v1/research/grants"))
            .bearer_auth(current.as_deref().unwrap_or(token))
            .json(&json!({
                "id": report.run_id,
                "kind": "run",
                "visibility": if can_publish { json!("public") } else { Value::Null },
                "publishable": if can_publish { json!(true) } else { Value::Null },
                "trainable": if can_train { json!(true) } else { Value::Null },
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
    let (raw_artifact_status, raw_artifact_error) = if consent.share_raw_samples {
        let current = crate::iam::run_credential::current()?;
        match upload_raw_outputs(
            client,
            api_base,
            current.as_deref().unwrap_or(token),
            report,
        )
        .await
        {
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
        trainable: can_train,
        publish_blocked_reason,
        trainable_blocked_reason,
        shared_raw_samples: consent.share_raw_samples,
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

/// Write `<run_id>.raw.jsonl`, `<run_id>.receipt.json` (when canonical), then `<run_id>.report.json`.
pub(super) fn write_outputs(report: &mut EvalReport, dir: &std::path::Path) -> Result<()> {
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
    if let Some(rcpt) = &report.verification_receipt {
        let rcpt_path = dir.join(format!("{stem}.receipt.json"));
        std::fs::write(&rcpt_path, serde_json::to_string_pretty(rcpt)?)
            .with_context(|| format!("failed to write {}", rcpt_path.display()))?;
    }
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
            "  submitted   visibility={} trainable={} raw_samples={} (runs={}, experiments={}, grant={}){}\n",
            sub.visibility,
            sub.trainable,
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
                .or(sub.trainable_blocked_reason.as_deref())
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
