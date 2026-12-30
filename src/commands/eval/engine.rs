//! Loopback engine transport: canonical `POST /v1/models/verify` receipt consumption,
//! SSE streaming TTFT measurement and `hanzod` worker receipt probing.
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::integrity::{grade_item, is_unparsed, is_valid_sha256_digest};
use super::types::{
    EvalSample, HarnessItem, ObservedArtifact, ParsedEngineReceipt, RunParams, ServedEngine,
    WorkerAuthorizationReceipt,
};
use crate::commands::receipt;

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
    let ms = |us: u64| us.div_ceil(1000);
    let raw_items = parsed.get("items").and_then(Value::as_array);
    let samples = ev
        .items
        .iter()
        .enumerate()
        .map(|(idx, i)| {
            let raw_it = raw_items.and_then(|arr| arr.get(idx));
            let usage = Usage {
                prompt: i.prompt_tokens,
                completion: i.completion_tokens,
                cached: raw_it.and_then(|v| receipt::int(&v["cached_prompt_tokens"])),
                prefill_us: i.prefill_us,
                decode_us: i.decode_us,
                ..Default::default()
            };
            let output = raw_it
                .and_then(|v| v.get("output"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let grader = raw_it
                .and_then(|v| v.get("grader"))
                .and_then(Value::as_str)
                .unwrap_or("none")
                .to_string();
            EvalSample {
                item_id: i.id.clone(),
                expected_answer: None,
                grader,
                decode_tok_per_sec: usage.decode_per_second(),
                prefill_tok_per_sec: usage.prefill_per_second(),
                ttft_ms: i.ttft_us.map(ms),
                ttft_us: i.ttft_us,
                prefill_us: i.prefill_us,
                decode_us: i.decode_us,
                total_ms: ms(i.total_us),
                total_us: i.total_us,
                prompt_tokens: i.prompt_tokens,
                cached_prompt_tokens: usage.cached,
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
    let items_total = usize::try_from(receipt::int(&parsed["suite"]["items_total"])?).ok()?;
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
/// - An interrupted POST has an unknown outcome. Never launch another harness.
/// - Native identity conflicts are retained with the original receipt at finalization.
pub(super) async fn try_loopback_verify_endpoint(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    model: &str,
    suite_id: &str,
    max_tokens: u32,
    include_outputs: bool,
) -> Result<Option<ParsedEngineReceipt>> {
    let base = engine_url.as_str().trim_end_matches('/');
    let url = format!("{base}/v1/models/verify");
    let resp = loopback_client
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
        .map_err(|_| {
            anyhow::anyhow!(
                "Verification outcome unknown. Check the existing execution before retrying"
            )
        })?;

    let status = resp.status();
    if status.is_redirection() {
        bail!("loopback-only violation: local engine attempted HTTP {status} redirect on /v1/models/verify");
    }
    if matches!(status.as_u16(), 404 | 405 | 501) {
        return Ok(None);
    }
    if !status.is_success() {
        bail!("local engine /v1/models/verify returned HTTP {status}");
    }

    let parsed: Value = resp
        .json()
        .await
        .context("invalid JSON returned by /v1/models/verify")?;
    let Some(rec) = parse_engine_eval_receipt(&parsed, suite_id) else {
        bail!("canonical verification receipt rejected by strict hanzo.verification-receipt/1 validator");
    };

    Ok(Some(rec))
}

/// The inventory is optional metadata. Never select another model or follow
/// a reported path on the caller's machine.
pub(super) async fn query_loopback_models(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    requested_model: &str,
) -> Result<ObservedArtifact> {
    let base = engine_url.as_str().trim_end_matches('/');
    let Ok(resp) = loopback_client
        .get(format!("{base}/v1/models"))
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(5))
        .send()
        .await
    else {
        return Ok(ObservedArtifact::default());
    };
    if !resp.status().is_success() {
        return Ok(ObservedArtifact::default());
    }
    let Ok(body) = resp.json::<Value>().await else {
        return Ok(ObservedArtifact::default());
    };
    inventory(&body, requested_model)
}

fn inventory(body: &Value, requested_model: &str) -> Result<ObservedArtifact> {
    let mut matches = body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["id"].as_str() == Some(requested_model));
    let Some(entry) = matches.next() else {
        return Ok(ObservedArtifact::default());
    };
    if matches.next().is_some() {
        bail!("Engine inventory has multiple rows for the requested model");
    }
    let mut model_sha256 = None;
    for key in ["model_sha256", "weights_sha256", "sha256", "digest"] {
        if let Some(digest) = entry[key].as_str().filter(|d| is_valid_sha256_digest(d)) {
            if model_sha256
                .replace(digest.trim().to_owned())
                .as_deref()
                .is_some_and(|d| d != digest.trim())
            {
                bail!("Engine inventory reports conflicting weight digests");
            }
        }
    }
    let label = |key: &str| {
        entry[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Ok(ObservedArtifact {
        model_id: Some(requested_model.to_owned()),
        served_engine: None,
        quantization: label("quantization"),
        context_length: entry
            .get("context_length")
            .or_else(|| entry.get("max_model_len"))
            .and_then(Value::as_u64)
            .filter(|&v| v > 0),
        model_sha256,
        weights_scheme: label("weights_scheme")
            .filter(|s| matches!(s.as_str(), "file" | "sharded-manifest")),
        tokenizer_sha256: label("tokenizer_sha256").filter(|s| is_valid_sha256_digest(s)),
        adapter_sha256: label("adapter_sha256")
            .filter(|s| s == "none" || is_valid_sha256_digest(s)),
        engine_revision: label("engine_revision"),
        engine_version: None,
    })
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
        expected_answer: Some(item.expected_answer.clone()),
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
        cached_prompt_tokens: None,
        completion_tokens: None,
        passed: None,
        error: Some(err),
        unparsed: false,
        response: None,
    }
}

// A model name may survive a reload. Compare the served base, adapter and
// binary separately, without treating the base as a weights-only digest.
#[derive(Default, PartialEq, Eq)]
struct Response {
    model: Option<String>,
    version: Option<String>,
    served: Option<ServedEngine>,
}

// Only the Engine's routing names can legitimately resolve to a different ID.
pub(super) fn matches_model(requested: &str, returned: &str) -> bool {
    !returned.is_empty()
        && returned.trim() == returned
        && (requested == returned || matches!(requested, "default" | "enso"))
}

impl Response {
    fn observe(&mut self, requested: &str, frame: &Value) -> Result<()> {
        if !frame["model"].is_null() {
            let id = frame["model"]
                .as_str()
                .context("Malformed Engine model ID")?;
            if !matches_model(requested, id) || self.model.as_deref().is_some_and(|old| old != id) {
                bail!("Engine response names a different model");
            }
            self.model.get_or_insert_with(|| id.to_owned());
        }
        if !frame["served_identity"].is_null() {
            let engine: ServedEngine =
                serde_json::from_value(frame["served_identity"]["engine"].clone())
                    .map_err(|_| anyhow::anyhow!("Malformed served identity"))?;
            engine.validate()?;
            if self.served.as_ref().is_some_and(|prior| prior != &engine) {
                bail!("Engine identity changed during the response");
            }
            self.served = Some(engine);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Responses(Option<Response>);

impl Responses {
    fn accept(&mut self, response: Response) -> Result<()> {
        if self.0.as_ref().is_some_and(|prior| prior != &response) {
            bail!("Engine identity changed between evaluation items");
        }
        self.0 = Some(response);
        Ok(())
    }

    pub(super) fn finish(self) -> ObservedArtifact {
        // Inventory is a preflight check only. A reload can preserve the name.
        let reply = self.0.unwrap_or_default();
        ObservedArtifact {
            engine_version: reply.model.as_ref().and(reply.version),
            model_id: reply.model,
            served_engine: reply.served,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Usage {
    prompt: Option<u64>,
    cached: Option<u64>,
    completion: Option<u64>,
    processed: Option<u64>,
    predicted: Option<u64>,
    prefill_us: Option<u64>,
    decode_us: Option<u64>,
    prefill_rate: Option<f64>,
    decode_rate: Option<f64>,
}

fn micros(ms: &Value) -> Option<u64> {
    ms.as_f64()
        .filter(|n| *n >= 0.0)
        .map(|n| (n * 1000.0).round() as u64)
}

fn rate(reported: Option<f64>, tokens: Option<u64>, elapsed_us: Option<u64>) -> Option<f64> {
    // Engine timings() emits a zero rate for a phase with no elapsed time.
    // Keep the raw counters, but exclude this phase from throughput statistics.
    if elapsed_us == Some(0) {
        return None;
    }
    let value = reported.or_else(|| Some(tokens? as f64 * 1e6 / elapsed_us? as f64))?;
    Some((value * 10.0).round() / 10.0)
}

impl Usage {
    fn observe(&mut self, frame: &Value) {
        let usage = &frame["usage"];
        let timing = &frame["timings"];
        self.prompt = usage["prompt_tokens"].as_u64().or(self.prompt);
        self.completion = usage["completion_tokens"].as_u64().or(self.completion);
        self.cached = timing["cache_n"]
            .as_u64()
            .or_else(|| usage["prompt_tokens_details"]["cached_tokens"].as_u64())
            .or_else(|| usage["cached_prompt_tokens"].as_u64())
            .or(self.cached);
        self.processed = timing["prompt_n"].as_u64().or(self.processed);
        self.predicted = timing["predicted_n"].as_u64().or(self.predicted);
        self.prefill_us = micros(&timing["prompt_ms"]).or(self.prefill_us);
        self.decode_us = micros(&timing["predicted_ms"]).or(self.decode_us);
        self.prefill_rate = timing["prompt_per_second"]
            .as_f64()
            .filter(|n| *n >= 0.0)
            .or(self.prefill_rate);
        self.decode_rate = timing["predicted_per_second"]
            .as_f64()
            .filter(|n| *n >= 0.0)
            .or(self.decode_rate);
    }

    fn prefill_per_second(&self) -> Option<f64> {
        let processed = self
            .processed
            .or_else(|| self.prompt?.checked_sub(self.cached.unwrap_or(0)));
        rate(self.prefill_rate, processed, self.prefill_us)
    }

    fn decode_per_second(&self) -> Option<f64> {
        rate(
            self.decode_rate,
            self.predicted.or(self.completion),
            self.decode_us,
        )
    }
}

pub(super) async fn run_loopback_item(
    loopback_client: &reqwest::Client,
    engine_url: &reqwest::Url,
    model: &str,
    max_tokens: u32,
    params: &RunParams,
    item: &HarnessItem,
    responses: &mut Responses,
) -> Result<EvalSample> {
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
        Err(e) => return Ok(faulted_sample(item, t0, e.to_string())),
    };
    if matches!(resp.status().as_u16(), 400 | 422) {
        t0 = Instant::now();
        resp = match send_req(false).await {
            Ok(r) => r,
            Err(e) => return Ok(faulted_sample(item, t0, e.to_string())),
        };
    }

    let status = resp.status();
    let version = resp
        .headers()
        .get("x-hanzo-engine-version")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if status.is_redirection() {
        return Ok(faulted_sample(
            item,
            t0,
            format!("loopback-only violation: local engine attempted HTTP {status} redirect"),
        ));
    }

    if !status.is_success() {
        return Ok(faulted_sample(item, t0, format!("HTTP {status}")));
    }

    let mut identity = Response {
        version,
        ..Default::default()
    };
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    let mut usage = Usage::default();
    let mut ttft_us = None;
    let content = if is_sse {
        let mut buf = Vec::new();
        let mut content = String::new();
        'stream: loop {
            let Ok(Some(chunk)) = resp.chunk().await else {
                return Ok(faulted_sample(
                    item,
                    t0,
                    "Engine stream interrupted before [DONE]".into(),
                ));
            };
            buf.extend_from_slice(&chunk);
            while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
                let bytes: Vec<_> = buf.drain(..=nl).collect();
                let line = std::str::from_utf8(&bytes).context("Invalid UTF-8 in Engine stream")?;
                let Some(data) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    break 'stream;
                }
                let ev =
                    serde_json::from_str::<Value>(data).context("Malformed Engine stream event")?;
                identity.observe(model, &ev)?;
                if !ev["error"].is_null() {
                    return Ok(faulted_sample(
                        item,
                        t0,
                        "Engine reported a stream error".into(),
                    ));
                }
                let (delta_content, has_tok) = delta_text_and_token(&ev);
                if has_tok && ttft_us.is_none() {
                    ttft_us = Some(t0.elapsed().as_micros().max(1) as u64);
                }
                if let Some(delta) = delta_content {
                    content.push_str(delta);
                }
                usage.observe(&ev);
            }
        }
        content
    } else {
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return Ok(faulted_sample(
                    item,
                    t0,
                    format!("invalid JSON from local engine: {e}"),
                ))
            }
        };
        if !body["error"].is_null() {
            return Ok(faulted_sample(item, t0, "Engine reported an error".into()));
        }
        identity.observe(model, &body)?;
        usage.observe(&body);
        ttft_us = micros(&body["timings"]["ttft_ms"]);
        body.pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    if matches!(model, "default" | "enso") && identity.model.is_none() && !content.trim().is_empty()
    {
        bail!("Engine did not identify the routed model");
    }
    finish_item(item, t0, identity, responses, usage, content, ttft_us)
}

fn finish_item(
    item: &HarnessItem,
    t0: Instant,
    identity: Response,
    responses: &mut Responses,
    usage: Usage,
    content: String,
    ttft_us: Option<u64>,
) -> Result<EvalSample> {
    if content.trim().is_empty() {
        return Ok(faulted_sample(
            item,
            t0,
            "Engine reply did not contain a text response".into(),
        ));
    }
    let total_us = t0.elapsed().as_micros().max(1) as u64;
    responses.accept(identity)?;

    // TTFT includes transport. Never substitute it for Engine prefill, or
    // the remaining wall time for Engine decode.
    Ok(EvalSample {
        item_id: item.id.clone(),
        expected_answer: Some(item.expected_answer.clone()),
        grader: item.grader.clone(),
        decode_tok_per_sec: usage.decode_per_second(),
        prefill_tok_per_sec: usage.prefill_per_second(),
        ttft_ms: ttft_us.map(|us| us.div_ceil(1000)),
        ttft_us,
        prefill_us: usage.prefill_us,
        decode_us: usage.decode_us,
        total_ms: total_us.div_ceil(1000),
        total_us,
        prompt_tokens: usage.prompt,
        cached_prompt_tokens: usage.cached,
        completion_tokens: usage.completion,
        passed: grade_item(item, &content),
        error: None,
        unparsed: is_unparsed(item, &content),
        response: Some(content),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transport_error_is_not_unsupported() {
        // Reject HTTP locally, before any network operation.
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .build()
            .unwrap();
        let base = reqwest::Url::parse("http://127.0.0.1/").unwrap();
        let error = try_loopback_verify_endpoint(&client, &base, "zen7", "quick-perf", 128, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outcome unknown"));
    }

    #[test]
    fn inventory_requires_a_unique_exact_model_and_consistent_hashes() -> Result<()> {
        let doc = super::super::tests::fixture("p-graded.json");
        let row = &doc["model"];
        let id = row["id"].as_str().unwrap();
        let mut catalog = json!({"data":[row]});
        let observed = inventory(&catalog, id)?;
        assert_eq!(
            observed.model_sha256.as_deref(),
            row["weights_sha256"].as_str()
        );
        assert!(inventory(&catalog, "missing")?.model_sha256.is_none());
        catalog["data"][0]["model_sha256"] = row["tokenizer_sha256"].clone();
        assert!(inventory(&catalog, id).is_err());
        assert!(inventory(&json!({"data":[row, row]}), id).is_err());
        Ok(())
    }

    #[test]
    fn cannot_merge_different_engine_identities() -> Result<()> {
        let doc = super::super::tests::fixture("p-graded.json");
        let id = doc["model"]["id"].as_str().unwrap();
        let mut response = Response::default();
        response.observe(id, &json!({"model":id}))?;
        assert!(response.observe(id, &json!({"model":"other"})).is_err());
        let mut replies = Responses::default();
        replies.accept(response)?;
        assert!(replies.accept(Response::default()).is_err());
        let inventory_row = inventory(&json!({"data":[doc["model"]]}), id)?;
        assert!(inventory_row.model_sha256.is_some());
        let observed = replies.finish();
        assert_eq!(observed.model_id.as_deref(), Some(id));
        assert!(observed.model_sha256.is_none());
        assert!(observed.tokenizer_sha256.is_none());
        Ok(())
    }

    #[test]
    fn routing_names_retain_the_returned_identity_only() -> Result<()> {
        let doc = super::super::tests::fixture("p-graded.json");
        let id = doc["model"]["id"].as_str().unwrap();
        let digest = |input: &Value| {
            receipt::sha256_hex(input.to_string().as_bytes())
                .trim_start_matches("sha256:")
                .to_owned()
        };
        let engine = json!({
            "checkpoint_sha256":digest(&doc["model"]),
            "adapter_sha256":digest(&doc["suite"]),
            "binary_sha256":digest(&doc),
        });
        let frame = json!({"model":id, "served_identity":{"engine":engine}});
        for alias in ["enso", "default"] {
            let mut response = Response::default();
            response.observe(alias, &frame)?;
            assert!(response.observe(alias, &json!({"model":"other"})).is_err());
            let mut replies = Responses::default();
            replies.accept(response)?;
            let observed = replies.finish();
            assert_eq!(observed.model_id.as_deref(), Some(id));
            assert!(observed.engine_version.is_none());
            assert_eq!(json!(observed.served_engine), engine);
            assert!(observed.model_sha256.is_none());
            assert!(observed.adapter_sha256.is_none());
        }
        assert!(Response::default().observe("other", &frame).is_err());
        let bad = json!({"served_identity":{"engine":{"checkpoint_sha256":"invalid"}}});
        assert!(Response::default().observe(id, &bad).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn headerless_chat_saves_diagnostics_without_inventing_a_receipt() -> Result<()> {
        use super::super::{detect_hardware, finalize_report, tests, Interval, StudySpec};

        // Replay the same deterministic samples through chat finalization. A
        // native receipt is never supplied on this path. Only the header varies.
        let doc = tests::fixture("p-outputs.json");
        let model = doc["model"]["id"].as_str().unwrap();
        let suite = doc["suite"]["id"].as_str().unwrap();
        let version = doc["engine"]["version"].as_str().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .https_only(true)
            .build()?;
        for header in [None, Some(version)] {
            let parsed = parse_engine_eval_receipt(&doc, suite).unwrap();
            let mut response = Response {
                version: header.map(str::to_owned),
                ..Default::default()
            };
            response.observe(model, &json!({"model":model, "choices":[]}))?;
            let mut replies = Responses::default();
            replies.accept(response)?;
            let study = StudySpec {
                id: suite.to_owned(),
                title: suite.to_owned(),
                benchmark: suite.to_owned(),
                split: "canonical".into(),
                max_tokens: u32::try_from(doc["sampling"]["max_tokens"].as_u64().unwrap())?,
                temperature: doc["sampling"]["temperature"].as_f64().unwrap(),
                seed: None,
                prompt_digest: None,
                dataset_digest: parsed.dataset_digest,
                harness_required: true,
                source: "harness-manifest".into(),
            };
            let interval = Interval {
                started_at: doc["started_at"].as_str().unwrap().to_owned(),
                ended_at: doc["ended_at"].as_str().unwrap().to_owned(),
                wall_us: None,
            };
            let out = tempfile::tempdir()?;
            let mut args = tests::base_args();
            args.out = Some(out.path().to_owned());
            let report = finalize_report(
                &args,
                &client,
                None,
                None,
                model,
                study,
                detect_hardware(),
                interval,
                None,
                parsed.questions,
                parsed.samples,
                replies.finish(),
                parsed.harness_commit,
                None,
                false,
            )
            .await?;
            let file = |suffix: &str| out.path().join(format!("{}.{suffix}", report.run_id));
            assert!(report.output_error.is_none());
            assert!(file("raw.jsonl").is_file());
            let saved: Value = serde_json::from_slice(&std::fs::read(file("report.json"))?)?;
            assert_eq!(saved["metrics"]["answered"], doc["suite"]["items_executed"]);
            assert_eq!(file("receipt.json").exists(), header.is_some());
            assert_eq!(report.verification_receipt.is_some(), header.is_some());
            if let Some(version) = header {
                let receipt: Value = serde_json::from_slice(&std::fs::read(file("receipt.json"))?)?;
                assert_eq!(receipt["engine"]["version"], version);
                assert_eq!(receipt["schema"], receipt::SCHEMA);
                let verified = receipt::read(&receipt).unwrap();
                assert!(verified.verified);
                assert!(verified.weights_sha256.is_none());
                assert!(verified.tokenizer_sha256.is_none());
                for (i, item) in doc["items"].as_array().unwrap().iter().enumerate() {
                    assert_eq!(receipt["items"][i]["grader"], item["grader"]);
                    assert_eq!(receipt["items"][i]["correct"], item["correct"]);
                }
                check_local_grades(&report, version);
            } else {
                assert!(saved["verification_receipt"].is_null());
            }
            report.check_outcome(None)?;
            let mut limited = report;
            limited.raw_samples.truncate(1);
            limited.metrics.answered = 1;
            limited.metrics.completion = "partial".into();
            assert!(limited.check_outcome(None).is_err());
            limited.check_outcome(Some(1))?;
            limited.raw_samples[0].error = Some("incomplete SSE".into());
            assert!(limited.check_outcome(Some(1)).is_err());
            limited.raw_samples.clear();
            limited.metrics.answered = 0;
            assert!(limited.check_outcome(Some(0)).is_err());
        }
        Ok(())
    }

    // Keep the first exact item. An incompatible second item must suppress
    // the document instead of changing its grader or dropping that item.
    fn check_local_grades(report: &super::super::types::EvalReport, version: &str) {
        use super::super::{integrity::build_canonical_receipt, types::VALID_GRADERS};
        let mut samples = report.raw_samples.clone();
        let emit = |samples: &[EvalSample]| {
            build_canonical_receipt(
                &report.model,
                version,
                &report.study,
                &report.provenance,
                &report.started_at,
                &report.ended_at,
                report.metrics.questions,
                samples,
                false,
            )
        };
        for &grader in VALID_GRADERS {
            if !matches!(grader, "none" | "exact") {
                samples[1].grader = grader.to_owned();
                assert!(emit(&samples).is_none(), "{grader}");
            }
        }
        samples[1].grader = "none".into();
        assert!(emit(&samples).is_none());
        samples[1].passed = None;
        let ungraded = emit(&samples).unwrap();
        assert_eq!(ungraded["items"][1]["grader"], "none");
        assert!(ungraded["items"][1]["correct"].is_null());
        assert!(ungraded["items"][1].get("output").is_none());
        samples[1].grader = "exact".into();
        assert!(emit(&samples).is_none());
    }

    #[test]
    fn empty_or_usage_only_stream_is_not_an_answer() -> Result<()> {
        let item = super::super::integrity::quick_perf_items().remove(0);
        for content in ["", "  \n"] {
            let mut responses = Responses::default();
            let sample = finish_item(
                &item,
                Instant::now(),
                Response::default(),
                &mut responses,
                Usage::default(),
                content.to_owned(),
                None,
            )?;
            assert!(sample.error.is_some());
            assert!(sample.passed.is_none());
            assert!(responses.0.is_none());
        }
        Ok(())
    }

    #[test]
    fn verified_partial_totals_and_cached_counts_preserve_integral_json_numbers() {
        let original = super::super::tests::fixture("p-partial.json");
        for (total, cached) in [("3.0", "0e0"), ("3e0", "0.0")] {
            let mut doc = original.clone();
            doc["suite"]["items_total"] = serde_json::from_str(total).unwrap();
            doc["items"][0]["cached_prompt_tokens"] = serde_json::from_str(cached).unwrap();
            let parsed =
                parse_engine_eval_receipt(&doc, doc["suite"]["id"].as_str().unwrap()).unwrap();
            assert_eq!(parsed.samples.len(), 2);
            assert_eq!(parsed.questions, 3);
            assert_eq!(parsed.samples[0].cached_prompt_tokens, Some(0));
            assert_eq!(
                parsed.canonical_receipt.as_ref().unwrap()["receipt_sha256"],
                original["receipt_sha256"]
            );
            doc["suite"]["items_total"] = json!(3.5);
            assert!(parse_engine_eval_receipt(&doc, "").is_none());
        }
    }

    #[test]
    fn measured_timings_exclude_cached_tokens_and_preserve_zero() {
        // Engine shape.rs, timings_in_llama_server_shape. Token counts alone
        // do not measure throughput.
        let mut usage = Usage::default();
        usage.observe(&json!({"usage":{"prompt_tokens":100,"completion_tokens":20,
            "prompt_tokens_details":{"cached_tokens":60}}}));
        assert_eq!(usage.prefill_per_second(), None);
        assert_eq!(usage.decode_per_second(), None);
        usage.observe(&json!({"timings":{"prompt_ms":500.0,"predicted_ms":2000.0}}));
        assert_eq!(usage.prefill_per_second(), Some(80.0));
        assert_eq!(usage.decode_per_second(), Some(10.0));
        usage.observe(
            &json!({"timings":{"prompt_n":40,"predicted_n":20,"cache_n":60,
            "prompt_per_second":0.0,"predicted_per_second":0.0}}),
        );
        assert_eq!(usage.prefill_per_second(), Some(0.0));
        assert_eq!(usage.decode_per_second(), Some(0.0));
        let mut idle = Usage::default();
        idle.observe(&json!({"usage":{"prompt_tokens":0,"completion_tokens":0},
            "timings":{"prompt_n":0,"predicted_n":0,"cache_n":0,
                "prompt_ms":0.0,"predicted_ms":0.0,
                "prompt_per_second":0.0,"predicted_per_second":0.0}}));
        assert_eq!(
            (idle.prompt, idle.completion, idle.cached),
            (Some(0), Some(0), Some(0))
        );
        assert_eq!((idle.prefill_us, idle.decode_us), (Some(0), Some(0)));
        assert_eq!((idle.processed, idle.predicted), (Some(0), Some(0)));
        assert_eq!(idle.prefill_per_second(), None);
        assert_eq!(idle.decode_per_second(), None);

        // A full prefix-cache hit can still have a measured decode phase.
        idle.observe(&json!({"usage":{"prompt_tokens":60,"completion_tokens":20},
            "timings":{"prompt_n":0,"predicted_n":20,"cache_n":60,
                "prompt_ms":0.0,"predicted_ms":2000.0,
                "prompt_per_second":0.0,"predicted_per_second":10.0}}));
        assert_eq!(idle.prefill_per_second(), None);
        assert_eq!(idle.decode_per_second(), Some(10.0));
        assert_eq!(rate(Some(0.0), Some(0), Some(1)), Some(0.0));
        assert_eq!(rate(Some(10.0), Some(1), Some(0)), None);
    }

    #[test]
    fn served_checkpoint_change_is_rejected_even_under_the_same_model_name() -> Result<()> {
        // Compare two distinct digests of tracked corpus files. This checks
        // identity consistency only and issues no execution record.
        let digest = |file: &str| -> Result<String> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/receipt")
                .join(file);
            Ok(receipt::sha256_hex(&std::fs::read(path)?)
                .trim_start_matches("sha256:")
                .to_owned())
        };
        let mut frame =
            json!({"served_identity":{"engine":{"checkpoint_sha256":digest("manifest.json")?}}});
        let mut response = Response::default();
        response.observe("same", &frame)?;
        frame["served_identity"]["engine"]["checkpoint_sha256"] = json!(digest("p-graded.json")?);
        assert!(response.observe("same", &frame).is_err());
        let mut replies = Responses::default();
        replies.accept(response)?;
        let mut next = Response::default();
        next.observe("same", &frame)?;
        assert!(replies.accept(next).is_err());
        Ok(())
    }
}
