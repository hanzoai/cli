//! Persist local evaluations and verify optional private Research artifacts.
//! Acknowledging content never grants rights or scores a run.

use anyhow::{bail, Context, Result};
use colored::*;
use serde_json::{json, Value};

use super::integrity::{has_verified_provenance, is_valid_sha256_digest};
use super::types::{EvalReport, EvalSample, SubmissionReceipt, CANONICAL_RECEIPT_SCHEMA};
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

pub(super) fn validate_submission(args: &super::types::EvalArgs) -> Result<()> {
    if args.public || args.trainable {
        bail!("Local diagnostics cannot authorize --public or --trainable. Use Cloud Eval for scoring and request each grant separately");
    }
    // Research derives the destination from the IAM claim. A placement flag
    // cannot change or independently validate that claim.
    if args.submit && args.exec.project.is_some() {
        bail!("--submit files in the active Hanzo IAM project. Confirm that project first and omit the --project override");
    }
    if args.share_raw && !args.submit {
        bail!("--share-raw requires explicit --submit");
    }
    Ok(())
}

/// Local measurements are diagnostics. Only Cloud Eval can issue a scored run.
/// Never forward a local receipt, prompt, machine, path or arbitrary engine metadata.
pub(super) fn summary(report: &EvalReport, local_sha256: &str) -> Result<Vec<u8>> {
    anyhow::ensure!(
        !report.offline
            && !report.consent.publish_verified_results
            && !report.consent.participate_distributed_training,
        "only explicitly requested private diagnostics may be filed"
    );
    let digest = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|d| is_valid_sha256_digest(d))
            .map(|s| s.trim().to_owned())
    };
    anyhow::ensure!(
        is_valid_sha256_digest(&format!("sha256:{local_sha256}")),
        "missing digest for the retained measurement"
    );
    let study = &report.study;
    let p = &report.provenance;
    // A locally supplied path can measure a different file, and a locally
    // constructed receipt cannot prove which weights the Engine loaded.
    let is_engine = study.source == "hanzo-engine-verify";
    let mut engine = None;
    if is_engine {
        let doc = report
            .verification_receipt
            .as_ref()
            .context("missing Engine receipt")?;
        let ev = crate::commands::receipt::read(doc)
            .map_err(|_| anyhow::anyhow!("invalid Engine receipt"))?;
        anyhow::ensure!(
            ev.verified
                && doc["schema"] == CANONICAL_RECEIPT_SCHEMA
                && ev.model_id == report.model
                && doc["suite"]["id"] == study.id
                && ev.dataset_sha256 == study.dataset_digest
                && doc["suite"]["items_total"].as_f64() == Some(report.metrics.questions as f64)
                && ev.items.len() == report.metrics.answered
                && ev.items.iter().filter(|i| i.correct.is_some()).count() == report.metrics.graded
                && ev.items.iter().filter(|i| i.correct == Some(true)).count()
                    == report.metrics.passed
                && ev.weights_sha256 == p.model_sha256
                && doc["model"]["weights_scheme"].as_str() == p.weights_scheme.as_deref()
                && ev.tokenizer_sha256 == p.tokenizer_sha256
                && p.adapter_sha256.is_none(),
            "Engine receipt does not match the local measurement"
        );
        engine = Some(json!({
            "receipt_sha256": ev.digest,
            "weights_sha256": ev.weights_sha256,
            "weights_scheme": doc["model"]["weights_scheme"],
            "tokenizer_sha256": ev.tokenizer_sha256,
            "harness_sha256": doc["suite"]["harness_sha256"],
            "max_tokens": doc["sampling"]["max_tokens"],
        }));
    }
    let mut body = json!({
        "schema": "hanzo.local-eval-report/1",
        "run_id": report.run_id,
        "mode": "exploratory",
        "qualification_status": "unverified_exploratory",
        "publishable": false,
        "trainable": false,
        "local_sha256": local_sha256,
        "engine": engine,
        "local": {
            "weights_sha256": digest(&p.model_sha256),
            "tokenizer_sha256": digest(&p.tokenizer_sha256),
            "adapter_sha256": digest(&p.adapter_sha256),
            "provenance_fields_complete": has_verified_provenance(p),
            "dataset_sha256": digest(&study.dataset_digest),
            // Native receipts record the dataset digest. They do not identify a separate prompt set.
            "prompt_sha256": if is_engine { None } else { digest(&study.prompt_digest) },
            "seed": study.seed,
            "temperature": study.temperature,
            "requested_max_tokens": study.max_tokens,
        },
        "harness_wall_us": report.harness_wall_us,
        "metrics": report.metrics,
    });
    if let Some(served) = &p.served_engine {
        anyhow::ensure!(
            !is_engine,
            "Unexpected response identity on a native receipt"
        );
        served.validate()?;
        body["local"]["served_engine"] = json!(served);
    }
    Ok(serde_json::to_vec(&body)?)
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

struct Artifact {
    bytes: Vec<u8>,
    digest: String,
    request: Value,
}

impl Artifact {
    fn new(run_id: &str, kind: &str, media_type: &str, bytes: Vec<u8>) -> Result<Self> {
        use base64::Engine as _;
        if bytes.is_empty() || bytes.len() > 16 << 20 {
            bail!("Research artifacts must be between one byte and 16 MiB");
        }
        let digest = sha256(&bytes);
        let request = json!({
            "kind": kind,
            "artifact_id": format!("{run_id}.{kind}"),
            "run_id": run_id,
            "visibility": "private",
            "media_type": media_type,
            "sha256": digest,
            "content": base64::engine::general_purpose::STANDARD.encode(&bytes),
        });
        Ok(Self {
            bytes,
            digest,
            request,
        })
    }

    fn verify_ack(&self, ack: &Value) -> Result<bool> {
        // A duplicate can retain another run's original metadata. Acknowledge
        // only this exact artifact. The API does not attest a run or a grant.
        anyhow::ensure!(
            ack["kind"] == self.request["kind"]
                && ack["artifact_id"] == self.request["artifact_id"]
                && ack["media_type"] == self.request["media_type"]
                && ack["sha256"] == self.digest
                && ack["content_sha256"] == self.digest
                && ack["ref"] == format!("sha256:{}", self.digest)
                && ack["uncompressed_size"] == self.bytes.len()
                && ack["received_at"].as_u64().is_some_and(|n| n > 0)
                && ack.get("resolved_ids").is_none(),
            "Research did not acknowledge the exact artifact"
        );
        ack["created"]
            .as_bool()
            .context("Research creation status missing")
    }

    async fn upload(
        &self,
        client: &reqwest::Client,
        base: &str,
        token: &str,
    ) -> Result<(u16, bool)> {
        let url = format!("{base}/v1/research/artifacts");
        let current = crate::iam::run_credential::current()?;
        let posted = client
            .post(&url)
            .bearer_auth(current.as_deref().unwrap_or(token))
            .json(&self.request)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Research delivery unconfirmed"))?;
        let status = posted.status();
        if !status.is_success() {
            bail!(
                "Research artifact submission returned HTTP {}",
                status.as_u16()
            );
        }
        let ack = posted
            .json::<Value>()
            .await
            .map_err(|_| anyhow::anyhow!("invalid Research acknowledgment"))?;
        let created = self.verify_ack(&ack)?;

        let current = crate::iam::run_credential::current()?;
        let mut read = client
            .get(format!("{url}/{}", self.digest))
            .bearer_auth(current.as_deref().unwrap_or(token))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Research artifact readback failed"))?;
        if read.status() != reqwest::StatusCode::OK {
            bail!(
                "Research artifact readback returned HTTP {}",
                read.status().as_u16()
            );
        }
        let mut expected = self.bytes.as_slice();
        while let Some(chunk) = read
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("incomplete Research artifact readback"))?
        {
            expected = consume_chunk(expected, chunk.as_ref())?;
        }
        anyhow::ensure!(expected.is_empty(), "truncated Research artifact readback");
        Ok((status.as_u16(), created))
    }
}

fn consume_chunk<'a>(expected: &'a [u8], chunk: &[u8]) -> Result<&'a [u8]> {
    expected
        .strip_prefix(chunk)
        .context("Research artifact readback mismatch")
}

pub(super) async fn submit_report(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    report: &EvalReport,
    local_sha256: &str,
) -> Result<SubmissionReceipt> {
    let aggregate = Artifact::new(
        &report.run_id,
        "report",
        "application/json",
        summary(report, local_sha256)?,
    )?;
    let (status, created) = aggregate.upload(client, api_base, token).await?;
    let mut receipt = SubmissionReceipt {
        run_id: report.run_id.clone(),
        report_status: Some(status),
        report_created: Some(created),
        report_sha256: Some(aggregate.digest),
        local_sha256: Some(local_sha256.to_owned()),
        runs_status: None,
        experiments_status: None,
        grant_status: None,
        // The acknowledgment never describes prior grants on existing bytes.
        visibility: if created { "private" } else { "unknown" }.to_owned(),
        trainable: false,
        publish_blocked_reason: None,
        trainable_blocked_reason: None,
        shared_raw_samples: false,
        raw_artifact_status: None,
        raw_artifact_sha256: None,
        raw_artifact_error: None,
    };
    if report.consent.share_raw_samples {
        // Once the summary is filed, retain its receipt even if raw upload fails.
        let Ok(bytes) = upload_samples(&report.raw_samples) else {
            receipt.raw_artifact_error =
                Some("raw samples incomplete or unavailable, no raw upload attempted".into());
            return Ok(receipt);
        };
        let send = async {
            let raw = Artifact::new(&report.run_id, "artifact", "application/x-ndjson", bytes)?;
            let (code, _) = raw.upload(client, api_base, token).await?;
            anyhow::Ok((code, raw.digest))
        };
        match send.await {
            Ok((code, digest)) => {
                receipt.shared_raw_samples = true;
                receipt.raw_artifact_status = Some(code);
                receipt.raw_artifact_sha256 = Some(digest);
            }
            Err(_) => receipt.raw_artifact_error = Some("private raw delivery unconfirmed".into()),
        }
    }
    Ok(receipt)
}

/// Engine faults can include an HTTP body, URL or internal diagnostics.
/// Retain the error locally but send only its occurrence with explicit raw consent.
fn upload_samples(samples: &[EvalSample]) -> Result<Vec<u8>> {
    anyhow::ensure!(
        !samples.is_empty() && samples.iter().all(|s| s.response.is_some()),
        "an output digest alone cannot supply raw samples"
    );
    let mut bytes = Vec::new();
    for sample in samples {
        if sample.error.is_some() {
            let mut redacted = sample.clone();
            redacted.error = Some("engine error".into());
            serde_json::to_writer(&mut bytes, &redacted)?;
        } else {
            serde_json::to_writer(&mut bytes, sample)?;
        }
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// One local JSON line per item with only the responses and answers observed.
pub fn raw_jsonl(samples: &[EvalSample]) -> Result<String> {
    let mut out = String::new();
    for s in samples {
        out.push_str(&serde_json::to_string(s)?);
        out.push('\n');
    }
    Ok(out)
}

/// Make evidence durable before a network attempt. Never replace a prior run.
fn save(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let dir = path.parent().context("missing evidence directory")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("cannot save {}", path.display()))?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub(super) fn output_dir(args: &super::types::EvalArgs) -> Result<std::path::PathBuf> {
    if let Some(path) = &args.out {
        return Ok(path.clone());
    }
    anyhow::ensure!(args.submit, "no local output requested");
    Ok(hanzo_gen::Root::need()?.hanzo().join("research/wal/eval"))
}

fn private_dir(dir: &std::path::Path) -> Result<()> {
    let mut dirs = std::fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dirs.mode(0o700);
    }
    dirs.create(dir)?;
    Ok(())
}

/// Keep the original Engine document for diagnosis, outside all upload paths.
pub(super) fn retain_rejected(
    args: &super::types::EvalArgs,
    doc: &Value,
) -> Result<std::path::PathBuf> {
    let dir = output_dir(args)?;
    private_dir(&dir)?;
    let bytes = serde_json::to_vec_pretty(doc)?;
    let path = dir.join(format!("{}.rejected-engine.json", sha256(&bytes)));
    save(&path, &bytes)?;
    Ok(path)
}

pub(super) fn write_outputs(
    report: &mut EvalReport,
    dir: &std::path::Path,
    retain_raw: bool,
) -> Result<(std::path::PathBuf, String)> {
    private_dir(dir)?;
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
    if retain_raw {
        let raw = dir.join(format!("{stem}.raw.jsonl"));
        save(&raw, raw_jsonl(&report.raw_samples)?.as_bytes())?;
        report.raw_outputs = Some(raw.display().to_string());
    }
    if let Some(rcpt) = &report.verification_receipt {
        save(
            &dir.join(format!("{stem}.receipt.json")),
            &serde_json::to_vec_pretty(rcpt)?,
        )?;
    }
    let suffix = if report.offline {
        "report"
    } else {
        "measurement"
    };
    let path = dir.join(format!("{stem}.{suffix}.json"));
    let bytes = serde_json::to_vec_pretty(&*report)?;
    save(&path, &bytes)?;
    Ok((path, sha256(&bytes)))
}

pub(super) fn save_delivery(report: &EvalReport, dir: &std::path::Path) -> Result<()> {
    let path = dir.join(format!("{}.report.json", report.run_id));
    save(&path, &serde_json::to_vec_pretty(report)?)
}

pub fn format_report(report: &EvalReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} ({})\n",
        "Open Science Local Verification".bold(),
        if report.offline {
            "offline · zero auth"
        } else {
            "exploratory"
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

    if let Some(us) = report.harness_wall_us {
        out.push_str(&format!(
            "  harness     {us} µs elapsed including transport\n"
        ));
    }
    if report.local_files.is_some() {
        out.push_str("  local files recorded separately from Engine identity\n");
    }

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
        if let Some(digest) = &sub.report_sha256 {
            out.push_str(&format!(
                "  Research    {} diagnostic sha256:{digest} · raw samples {} · no Cloud score or grant\n",
                match sub.report_created { Some(true) => "filed private", Some(false) => "found existing", None => "retained" },
                if sub.shared_raw_samples { "shared" } else if sub.raw_artifact_error.is_some() { "unconfirmed" } else { "omitted" }
            ));
        } else {
            let status =
                |code: Option<u16>| code.map(|n| n.to_string()).unwrap_or_else(|| "none".into());
            out.push_str(&format!(
                "  legacy      visibility={} trainable={} raw_samples={} (runs={}, experiments={}, grant={}){}\n",
                sub.visibility, sub.trainable, sub.shared_raw_samples,
                status(sub.runs_status), status(sub.experiments_status), status(sub.grant_status),
                sub.publish_blocked_reason.as_deref().or(sub.trainable_blocked_reason.as_deref())
                    .map(|r| format!(" — {r}")).unwrap_or_default()
            ));
        }
    } else if report.offline {
        out.push_str("  visibility  local only\n");
    } else {
        out.push_str("  delivery    unconfirmed\n");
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
        out.push_str(&format!("  raw upload  failed (aggregate retained): {e}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::eval::tests::base_args;

    #[test]
    fn native_digest_only_items_cannot_be_shared_as_raw_outputs() -> Result<()> {
        use crate::commands::eval::{engine::parse_engine_eval_receipt, tests::fixture};
        let mut args = base_args();
        assert!(!args.include_outputs());
        let dir = tempfile::tempdir()?;
        args.out = Some(dir.path().to_owned());
        assert!(args.include_outputs());
        assert!(!args.consent().share_raw_samples);
        args.out = None;
        args.submit = true;
        assert!(!args.include_outputs());
        args.share_raw = true;
        assert!(args.include_outputs() && args.consent().share_raw_samples);

        for name in ["p-graded.json", "p-ungraded.json", "p-outputs.json"] {
            let doc = fixture(name);
            let rec =
                parse_engine_eval_receipt(&doc, doc["suite"]["id"].as_str().unwrap()).unwrap();
            assert_eq!(rec.canonical_receipt.as_ref(), Some(&doc));
            let local = raw_jsonl(&rec.samples)?;
            let present = name == "p-outputs.json";
            assert_eq!(local.lines().count(), rec.samples.len());
            for (line, item) in local.lines().zip(doc["items"].as_array().unwrap()) {
                let row: Value = serde_json::from_str(line)?;
                assert!(row.get("expected_answer").is_none());
                assert_eq!(row.get("response").is_some(), present);
                assert_eq!(row.get("response"), item.get("output"));
            }
            if present {
                assert_eq!(upload_samples(&rec.samples)?, local.as_bytes());
                let mut incomplete = rec.samples;
                incomplete.last_mut().unwrap().response = None;
                assert!(upload_samples(&incomplete).is_err());
            } else {
                assert!(upload_samples(&rec.samples).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn private_measurement_persists_before_delivery_and_stays_unscored() -> Result<()> {
        use base64::Engine as _;
        let mut report: EvalReport = serde_json::from_value(json!({
            "schema_version": super::super::RECEIPT_SCHEMA_VERSION,
            "run_id": "local-partial", "model": "private-model",
            "study": {"id":"private-study","title":"private-title","benchmark":"private-suite",
                "split":"private-split","max_tokens":128,"seed":42,"harness_required":true,
                "source":"harness-manifest"},
            "started_at":"", "ended_at":"",
            "hardware":{"os":"","arch":"","cpu_cores":0,"backend":"","gpu":"private-device"},
            "provenance":{"checkpoint":"private-path","raw_digest":""},
            "metrics":{"questions":1,"answered":0,"graded":0,"grading_status":"ungraded",
                "completion":"partial","n":0,"passed":0},
            "offline":false,
            "raw_samples":[{"item_id":"private-item","expected_answer":"private-answer",
                "error":"private-error","total_ms":0,"response":""}]
        }))?;
        let dir = tempfile::tempdir()?;
        let (path, digest) = write_outputs(&mut report, dir.path(), false)?;
        let local_bytes = std::fs::read(&path)?;
        assert_eq!(sha256(&local_bytes), digest);
        let saved: EvalReport = serde_json::from_slice(&local_bytes)?;
        assert!(saved.submission.is_none() && saved.raw_outputs.is_none());
        assert!(saved.metrics.pass_rate.is_none());
        assert!(saved.raw_samples.is_empty());
        assert!(write_outputs(&mut report, dir.path(), false).is_err());
        assert_eq!(std::fs::read(path)?, local_bytes);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        let aggregate = Artifact::new(
            &report.run_id,
            "report",
            "application/json",
            summary(&report, &digest)?,
        )?;
        let posted = base64::engine::general_purpose::STANDARD
            .decode(aggregate.request["content"].as_str().unwrap())?;
        let body: Value = serde_json::from_slice(&posted)?;
        assert_eq!(body["local_sha256"], digest);
        assert_eq!(body["metrics"]["completion"], "partial");
        assert_eq!(body["metrics"]["answered"], 0);
        assert_eq!(body["local"]["seed"], 42);
        assert_eq!(body["qualification_status"], "unverified_exploratory");
        assert_eq!(body["publishable"], false);
        assert_eq!(body["trainable"], false);
        assert!(body["engine"].is_null());
        assert!(saved.harness_wall_us.is_none() && body["harness_wall_us"].is_null());
        assert!(!body.to_string().contains("private-"));
        assert!(aggregate.verify_ack(&aggregate.request).is_err());
        let (first, rest) = posted.split_at(posted.len() / 2);
        let remaining = consume_chunk(&posted, first)?;
        assert!(!remaining.is_empty());
        assert!(consume_chunk(remaining, rest)?.is_empty());
        assert!(consume_chunk(remaining, &posted).is_err());
        assert!(consume_chunk(&posted, b"{}").is_err());
        assert!(aggregate.verify_ack(&json!({})).is_err());
        assert!(summary(&report, "").is_err());
        assert!(aggregate
            .verify_ack(&json!({"pre_registered":true}))
            .is_err());
        assert!(Artifact::new("empty", "artifact", "application/x-ndjson", Vec::new()).is_err());

        // Preserve the existing opt-in local raw file separately from the aggregate.
        let out = dir.path().join("explicit");
        write_outputs(&mut report, &out, true)?;
        let raw = std::fs::read_to_string(report.raw_outputs.as_ref().unwrap())?;
        assert_eq!(raw, raw_jsonl(&report.raw_samples)?);
        assert!(raw.contains("private-error"));
        let upload: Value = serde_json::from_slice(&upload_samples(&report.raw_samples)?)?;
        assert_eq!(upload["error"], "engine error");
        assert!(!upload.to_string().contains("private-error"));
        let mut missing = report.clone();
        missing.study.source = "hanzo-engine-verify".into();
        assert!(summary(&missing, &digest).is_err());
        report.consent.share_raw_samples = true;
        assert!(report
            .check_outcome(None)
            .unwrap_err()
            .to_string()
            .contains("Raw delivery unconfirmed"));
        report.consent.share_raw_samples = false;
        report.offline = true;
        assert!(summary(&report, &digest).is_err());
        report.offline = false;
        report.consent.publish_verified_results = true;
        assert!(summary(&report, &digest).is_err());
        Ok(())
    }

    #[test]
    fn grants_and_raw_are_independent_of_private_submission() {
        let mut args = base_args();
        assert!(validate_submission(&args).is_ok());
        args.share_raw = true;
        assert!(validate_submission(&args).is_err());
        args.submit = true;
        assert!(validate_submission(&args).is_ok());
        args.public = true;
        assert!(validate_submission(&args).is_err());
        args.public = false;
        args.trainable = true;
        assert!(validate_submission(&args).is_err());
    }

    #[test]
    fn old_runs_and_experiments_are_readable_without_artifact_claims() -> Result<()> {
        let legacy: SubmissionReceipt = serde_json::from_value(json!({
            "run_id": "old", "runs_status": 422, "experiments_status": 409,
            "visibility": "private", "shared_raw_samples": false,
        }))?;
        assert_eq!(legacy.runs_status, Some(422));
        assert_eq!(legacy.experiments_status, Some(409));
        assert!(legacy.report_status.is_none() && legacy.report_sha256.is_none());
        Ok(())
    }
}
