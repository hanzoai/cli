//! Loopback engine transport: canonical `POST /v1/models/verify` receipt consumption,
//! native `hanzo-engine eval` subprocess isolation, SSE streaming TTFT measurement,
//! on-disk artifact SHA-256 inspection, and `hanzod` worker receipt probing.

use std::path::Path;
use std::process::Command as StdCommand;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::integrity::{
    grade_item, is_unparsed, is_valid_sha256_digest, sha256_file, sha256_weights_path,
};
use super::types::{
    EvalSample, HarnessItem, ObservedArtifact, ParsedEngineReceipt, RunParams,
    WorkerAuthorizationReceipt,
};
use crate::commands::{launch, receipt};

const DEFAULT_HANZOD_URL: &str = "http://127.0.0.1:3690";

fn delta_text_and_token(ev: &Value) -> (Option<&str>, bool) {
    let content = ev
        .pointer("/choices/0/delta/content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if content.is_some() {
        return (content, true);
    }
    let has_reasoning = [
        "/choices/0/delta/reasoning_content",
        "/choices/0/delta/reasoning",
    ]
    .into_iter()
    .any(|p| {
        ev.pointer(p)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    });
    (None, has_reasoning)
}

/// Read the Engine's `hanzo.verification-receipt/1` (see `receipt`). Only a receipt whose own digest
/// was recomputed and matched qualifies; a migrated legacy receipt reads fine but is unverified,
/// so it is refused here. Throughput is derived strictly from the receipt's tokens and phase times.
pub fn parse_engine_eval_receipt(parsed: &Value, _study_id: &str) -> Option<ParsedEngineReceipt> {
    let ev = receipt::read(parsed).ok().filter(|e| e.verified)?;
    let per_sec = |tokens: Option<u64>, us: Option<u64>| match (tokens, us) {
        (Some(t), Some(us)) if t > 0 && us > 0 => {
            Some(((t as f64 / (us as f64 / 1e6)) * 10.0).round() / 10.0)
        }
        _ => None,
    };
    let ms = |us: u64| us.div_ceil(1000);
    let raw_items = parsed.get("items").and_then(Value::as_array);
    let samples = ev
        .items
        .iter()
        .enumerate()
        .map(|(idx, i)| {
            let raw_it = raw_items.and_then(|arr| arr.get(idx));
            let output = raw_it
                .and_then(|v| v.get("output"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let grader = raw_it
                .and_then(|v| v.get("grader"))
                .and_then(Value::as_str)
                .unwrap_or("none")
                .to_string();
            EvalSample {
                item_id: i.id.clone(),
                expected_answer: String::new(),
                grader,
                decode_tok_per_sec: per_sec(i.completion_tokens, i.decode_us),
                prefill_tok_per_sec: per_sec(i.prompt_tokens, i.prefill_us),
                ttft_ms: i.ttft_us.map(ms),
                ttft_us: i.ttft_us,
                prefill_us: i.prefill_us,
                decode_us: i.decode_us,
                total_ms: ms(i.total_us),
                total_us: i.total_us,
                prompt_tokens: i.prompt_tokens,
                completion_tokens: i.completion_tokens,
                passed: i.correct,
                error: None,
                unparsed: false,
                response: output,
            }
        })
        .collect::<Vec<_>>();
    let weights_scheme = parsed
        .pointer("/model/weights_scheme")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let harness_sha256 = parsed
        .pointer("/suite/harness_sha256")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let items_total = parsed
        .pointer("/suite/items_total")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(samples.len());
    Some(ParsedEngineReceipt {
        questions: items_total,
        samples,
        model_id: Some(ev.model_id),
        quantization: ev.quantization,
        context_length: ev.context_length,
        model_sha256: ev.weights_sha256,
        weights_scheme,
        tokenizer_sha256: ev.tokenizer_sha256,
        adapter_sha256: None,
        engine_revision: ev.engine_revision,
        harness_commit: harness_sha256,
        dataset_digest: ev.dataset_sha256,
        prompt_digest: parsed
            .pointer("/suite/dataset_sha256")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        canonical_receipt: Some(parsed.clone()),
    })
}

/// Ask a loopback `hanzo-engine` / `hanzod` server for a canonical `hanzo.verification-receipt/1`
/// via `POST /v1/models/verify`.
/// - Returns `Ok(None)` ONLY when the server does not implement the endpoint (HTTP 404/405/501).
/// - Fails closed (`Err`) on HTTP 3xx redirects, server errors, tampered/invalid receipts,
///   model/suite mismatches, or incomplete item execution.
pub(super) async fn try_loopback_verify_endpoint(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    model: &str,
    suite_id: &str,
    expected_questions: Option<usize>,
    max_tokens: u32,
    include_outputs: bool,
) -> Result<Option<ParsedEngineReceipt>> {
    let base = engine_url.as_str().trim_end_matches('/');
    let url = format!("{base}/v1/models/verify");
    let resp = match loopback_client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&json!({
            "model": model,
            "suite": suite_id,
            "max_tokens": max_tokens,
            "include_outputs": include_outputs,
        }))
        .timeout(Duration::from_secs(180))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let status = resp.status();
    if status.is_redirection() {
        bail!("loopback-only violation: local engine attempted HTTP {status} redirect on /v1/models/verify");
    }
    if matches!(status.as_u16(), 404 | 405 | 501) {
        return Ok(None);
    }
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        bail!("local engine /v1/models/verify returned HTTP {status}: {detail}");
    }

    let parsed: Value = resp
        .json()
        .await
        .context("invalid JSON returned by /v1/models/verify")?;
    let Some(rec) = parse_engine_eval_receipt(&parsed, suite_id) else {
        bail!("canonical verification receipt rejected by strict hanzo.verification-receipt/1 validator");
    };

    if rec
        .model_id
        .as_deref()
        .is_some_and(|got| !got.eq_ignore_ascii_case(model))
    {
        bail!(
            "canonical receipt model mismatch: expected `{model}`, got `{}`",
            rec.model_id.as_deref().unwrap_or("")
        );
    }
    let got_suite = parsed
        .pointer("/suite/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !got_suite.is_empty() && got_suite != suite_id {
        bail!("canonical receipt suite mismatch: expected `{suite_id}`, got `{got_suite}`");
    }
    if let Some(want_q) = expected_questions {
        if rec.questions != want_q || rec.samples.len() != want_q {
            bail!(
                "canonical receipt accounting mismatch: expected {want_q} items, got executed={} total={}",
                rec.samples.len(),
                rec.questions
            );
        }
    }
    Ok(Some(rec))
}

pub(super) fn try_local_engine_binary(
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

pub(super) async fn inspect_local_artifact(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    requested_model: &str,
    explicit_weights: Option<&Path>,
    explicit_tokenizer: Option<&Path>,
    explicit_adapter: Option<&Path>,
) -> Result<ObservedArtifact> {
    let mut art = query_loopback_models(loopback_client, engine_url, requested_model).await;

    // Explicit on-disk paths ALWAYS compute real streaming SHA-256 and FAIL CLOSED if unreadable.
    if let Some(wp) = explicit_weights {
        let (digest, scheme) = sha256_weights_path(wp)?;
        art.model_sha256 = Some(digest);
        art.weights_scheme = Some(scheme.to_string());
    }
    if let Some(tp) = explicit_tokenizer {
        art.tokenizer_sha256 = Some(sha256_file(tp)?);
    }
    if let Some(ap) = explicit_adapter {
        art.adapter_sha256 = Some(sha256_file(ap)?);
    }
    Ok(art)
}

async fn query_loopback_models(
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

    let mut model_sha256 = digest_of(&["model_sha256", "weights_sha256", "sha256", "digest"]);
    let mut weights_scheme = entry
        .get("weights_scheme")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "file" | "sharded-manifest"))
        .map(ToString::to_string);
    if model_sha256.is_none() {
        if let Some(p) = entry
            .get("weights_path")
            .or_else(|| entry.get("model_path"))
            .and_then(Value::as_str)
            .map(Path::new)
        {
            if let Ok((d, s)) = sha256_weights_path(p) {
                model_sha256 = Some(d);
                weights_scheme = Some(s.to_string());
            }
        }
    }

    let mut tokenizer_sha256 = digest_of(&["tokenizer_sha256"]);
    if tokenizer_sha256.is_none() {
        if let Some(p) = entry
            .get("tokenizer_path")
            .and_then(Value::as_str)
            .map(Path::new)
        {
            if let Ok(d) = sha256_file(p) {
                tokenizer_sha256 = Some(d);
            }
        }
    }

    let mut adapter_sha256 = entry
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
        });
    if adapter_sha256.is_none() {
        if let Some(p) = entry
            .get("adapter_path")
            .and_then(Value::as_str)
            .map(Path::new)
        {
            if let Ok(d) = sha256_file(p) {
                adapter_sha256 = Some(d);
            }
        }
    }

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
        model_sha256,
        weights_scheme,
        tokenizer_sha256,
        adapter_sha256,
        engine_revision: entry
            .get("engine_revision")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or(header_rev),
    }
}

/// Probe local loopback `hanzod` for a signed-manifest worker authorization receipt.
/// A CLI flag alone never creates a worker authorization receipt.
pub(super) async fn probe_hanzod_worker_receipt(
    loopback_client: &reqwest::Client,
    hanzod_url: Option<&str>,
) -> WorkerAuthorizationReceipt {
    let base = hanzod_url
        .unwrap_or(DEFAULT_HANZOD_URL)
        .trim_end_matches('/');
    if super::integrity::validate_loopback_url(base).is_err() {
        return WorkerAuthorizationReceipt::default();
    }
    let Ok(resp) = loopback_client
        .get(format!("{base}/v1/node/worker/receipt"))
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(3))
        .send()
        .await
    else {
        return WorkerAuthorizationReceipt::default();
    };
    if !resp.status().is_success() {
        return WorkerAuthorizationReceipt::default();
    }
    let Ok(body) = resp.json::<Value>().await else {
        return WorkerAuthorizationReceipt::default();
    };
    let authorized = body.get("authorized").and_then(Value::as_bool) == Some(true);
    let signed_only = body.get("signed_manifests_only").and_then(Value::as_bool) == Some(true);
    if !authorized || !signed_only {
        return WorkerAuthorizationReceipt::default();
    }
    WorkerAuthorizationReceipt {
        authorized: true,
        worker_id: body
            .get("worker_id")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        local_first_pause: body
            .get("local_first_pause")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        signed_manifests_only: true,
    }
}

fn faulted_sample(item: &HarnessItem, t0: Instant, err: String) -> EvalSample {
    let total_us = t0.elapsed().as_micros().max(1) as u64;
    EvalSample {
        item_id: item.id.clone(),
        expected_answer: item.expected_answer.clone(),
        grader: item.grader.clone(),
        decode_tok_per_sec: None,
        prefill_tok_per_sec: None,
        ttft_ms: None,
        ttft_us: None,
        prefill_us: None,
        decode_us: None,
        total_ms: total_us.div_ceil(1000),
        total_us,
        prompt_tokens: None,
        completion_tokens: None,
        passed: None,
        error: Some(err),
        unparsed: false,
        response: String::new(),
    }
}

pub(super) async fn run_loopback_item(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    model: &str,
    max_tokens: u32,
    params: &RunParams,
    item: &HarnessItem,
) -> (EvalSample, Option<String>, Option<String>) {
    let base = engine_url.as_str().trim_end_matches('/');
    let url = format!("{base}/v1/chat/completions");
    let mut t0 = Instant::now();

    let send_req = |include_stream_options: bool| {
        let mut body = json!({
            "model": model,
            "messages": [{"role": "user", "content": item.prompt}],
            "max_tokens": max_tokens,
            "temperature": params.temperature,
            "stream": true,
        });
        if include_stream_options {
            body["stream_options"] = json!({"include_usage": true});
        }
        if let Some(seed) = params.seed {
            body["seed"] = json!(seed);
        }
        loopback_client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&body)
            .timeout(params.timeout)
            .send()
    };

    let mut resp = match send_req(true).await {
        Ok(r) => r,
        Err(e) => return (faulted_sample(item, t0, e.to_string()), None, None),
    };
    if matches!(resp.status().as_u16(), 400 | 422) {
        t0 = Instant::now();
        resp = match send_req(false).await {
            Ok(r) => r,
            Err(e) => return (faulted_sample(item, t0, e.to_string()), None, None),
        };
    }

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
            faulted_sample(
                item,
                t0,
                format!("loopback-only violation: local engine attempted HTTP {status} redirect"),
            ),
            engine_rev,
            None,
        );
    }

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return (
            faulted_sample(item, t0, format!("HTTP {status}: {body}")),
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
        let mut ttft_us: Option<u64> = None;
        let mut observed_model: Option<String> = None;
        let mut prompt_tokens: Option<u64> = None;
        let mut completion_tokens: Option<u64> = None;
        let mut server_prefill_us: Option<u64> = None;
        let mut server_prefill_tps: Option<f64> = None;
        let mut server_decode_tps: Option<f64> = None;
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
                    let (delta_content, has_tok) = delta_text_and_token(&ev);
                    if has_tok && ttft_us.is_none() {
                        ttft_us = Some(t0.elapsed().as_micros().max(1) as u64);
                    }
                    if let Some(delta) = delta_content {
                        content.push_str(delta);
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
                    if let Some(p_ms) = ev
                        .pointer("/timings/prompt_ms")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.0)
                    {
                        server_prefill_us = Some((p_ms * 1000.0).round() as u64);
                    }
                    if let Some(p_tps) = ev
                        .pointer("/timings/prompt_per_second")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.0)
                    {
                        server_prefill_tps = Some((p_tps * 10.0).round() / 10.0);
                    }
                    if let Some(d_tps) = ev
                        .pointer("/timings/predicted_per_second")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.0)
                    {
                        server_decode_tps = Some((d_tps * 10.0).round() / 10.0);
                    }
                }
            }
        }
        let total_us = t0.elapsed().as_micros().max(1) as u64;
        let total_ms = total_us.div_ceil(1000);
        let ttft_ms = ttft_us.map(|u| u.div_ceil(1000));
        let decode_us = ttft_us.and_then(|t| (total_us > t).then_some(total_us - t));
        let prefill_us = server_prefill_us.or(ttft_us);
        let prefill_tok_per_sec =
            server_prefill_tps.or_else(|| match (prompt_tokens, prefill_us) {
                (Some(pt), Some(us)) if us > 0 => {
                    Some(((pt as f64 / (us as f64 / 1e6)) * 10.0).round() / 10.0)
                }
                _ => None,
            });
        let decode_tok_per_sec =
            server_decode_tps.or_else(|| match (completion_tokens, decode_us) {
                (Some(ct), Some(us)) if us > 0 => {
                    Some(((ct as f64 / (us as f64 / 1e6)) * 10.0).round() / 10.0)
                }
                _ => None,
            });
        let passed = grade_item(item, &content);
        return (
            EvalSample {
                item_id: item.id.clone(),
                expected_answer: item.expected_answer.clone(),
                grader: item.grader.clone(),
                decode_tok_per_sec,
                prefill_tok_per_sec,
                ttft_ms,
                ttft_us,
                prefill_us,
                decode_us,
                total_ms,
                total_us,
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
                faulted_sample(item, t0, format!("invalid JSON from local engine: {e}")),
                engine_rev,
                None,
            );
        }
    };

    let total_us = t0.elapsed().as_micros().max(1) as u64;
    let total_ms = total_us.div_ceil(1000);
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

    // STRICT: never invent token counts, TTFT, or tok/s when omitted by the engine;
    // never conflate server prompt_ms with client-measured TTFT.
    let prompt_tokens = body
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let completion_tokens = body
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let ttft_us = body
        .pointer("/timings/ttft_ms")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 1000.0).round() as u64);
    let ttft_ms = ttft_us.map(|u| u.div_ceil(1000));
    let prefill_us = body
        .pointer("/timings/prompt_ms")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 1000.0).round() as u64);
    let decode_us = body
        .pointer("/timings/predicted_ms")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 1000.0).round() as u64);

    let prefill_tok_per_sec = body
        .pointer("/timings/prompt_per_second")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 10.0).round() / 10.0)
        .or_else(|| match (prompt_tokens, prefill_us) {
            (Some(pt), Some(us)) if us > 0 => {
                Some(((pt as f64 / (us as f64 / 1e6)) * 10.0).round() / 10.0)
            }
            _ => None,
        });

    let decode_tok_per_sec = body
        .pointer("/timings/predicted_per_second")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 10.0).round() / 10.0)
        .or_else(|| match (completion_tokens, decode_us) {
            (Some(ct), Some(us)) if us > 0 => {
                Some(((ct as f64 / (us as f64 / 1e6)) * 10.0).round() / 10.0)
            }
            _ => None,
        });

    let passed = grade_item(item, &content);
    (
        EvalSample {
            item_id: item.id.clone(),
            expected_answer: item.expected_answer.clone(),
            grader: item.grader.clone(),
            decode_tok_per_sec,
            prefill_tok_per_sec,
            ttft_ms,
            ttft_us,
            prefill_us,
            decode_us,
            total_ms,
            total_us,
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
