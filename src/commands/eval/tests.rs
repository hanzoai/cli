//! Core unit tests for `hanzo eval` (loopback, offline, manifests, submission, SSE, receipts).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::engine::run_loopback_item;
use super::integrity::is_unparsed;
use super::*;
use crate::runtime::ExecFlags;

pub(super) const VALID_MODEL_SHA: &str =
    "sha256:a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
pub(super) const VALID_DATA_SHA: &str =
    "sha256:0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

#[derive(Debug, Clone)]
pub(super) struct RecordedReq {
    pub method: String,
    pub path: String,
    pub auth: Option<String>,
    pub body: Value,
}

pub(super) async fn spawn_mock_server(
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

pub(super) fn base_args() -> EvalArgs {
    EvalArgs {
        subcommand: None,
        model: Some("zen7".to_string()),
        suite: None,
        study: None,
        manifest: None,
        weights_path: None,
        tokenizer_path: None,
        adapter_path: None,
        submit: false,
        public: false,
        share_raw: false,
        contribute_idle: false,
        trainable: false,
        engine_url: None,
        samples: None,
        out: None,
        exec: ExecFlags::default(),
    }
}

#[test]
fn loopback_validation_and_sha256_and_ci_invariants() {
    assert!(validate_loopback_url("http://127.0.0.1:36900").is_ok());
    assert!(validate_loopback_url("http://127.0.0.2:36900").is_ok());
    assert!(validate_loopback_url("http://localhost:3690").is_ok());
    assert!(validate_loopback_url("http://[::1]:36900").is_ok());
    assert!(validate_loopback_url("https://api.hanzo.ai").is_err());
    assert!(validate_loopback_url("http://evil.example:36900").is_err());
    assert!(validate_loopback_url("http://10.0.0.5:36900").is_err());
    assert!(validate_loopback_url("http://user:pass@127.0.0.1:36900").is_err());

    assert!(is_valid_sha256_digest(VALID_MODEL_SHA));
    assert!(!is_valid_sha256_digest(
        "sha256:deadbeef12345678000000000000000000000000000000000000000000000000"
    ));
    assert!(!is_valid_sha256_digest(
        "sha256:000000000000000000000000deadbeef12345678deadbeef12345678deadbeef"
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
async fn offline_executes_all_items_never_fabricates_metrics_or_label_hashes_and_blocks_redirects()
{
    let answers = Arc::new(Mutex::new(vec![
        "391",
        "wrong non-empty output",
        "{\"status\":\"verified\",\"count\":4}",
    ]));
    let answers_ref = answers.clone();
    let (engine_url, engine_reqs) = spawn_mock_server(move |req| {
        if req.path == "/v1/models/verify" {
            return (404, None, json!({"error": "not implemented"}));
        }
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

    let report = execute_eval(&base_args(), &engine_url, None, None)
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
        assert_eq!(
            reqs.iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/chat/completions")
                .count(),
            3
        );
        assert!(reqs.iter().all(|r| r.auth.is_none()));
    }

    // Non-loopback engine URL MUST be rejected before any network call
    let bad_host = execute_eval(&base_args(), "https://evil.example", None, None)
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
    )
    .await
    .expect_err("--submit without token must fail");
    assert!(auth_err.to_string().contains("--submit"));

    // Qualification study without --manifest MUST fail closed when /v1/models/verify is absent
    let mut study_args = base_args();
    study_args.study = Some("zen7-sovereign-qualification".to_string());
    let err = execute_eval(&study_args, &engine_url, None, None)
        .await
        .expect_err("study without manifest must fail closed");
    assert!(err.to_string().contains("manifest"));

    // Redirect from loopback engine MUST be rejected (not followed)
    let (redir_url, _) = spawn_mock_server(|req| {
        if req.path == "/v1/models/verify" {
            return (404, None, json!({}));
        }
        if req.path == "/v1/models" {
            return (200, None, json!({"data": [{"id": "zen7"}]}));
        }
        (302, Some("https://evil.example/steal"), json!({}))
    })
    .await;
    let mut single = base_args();
    single.samples = Some(1);
    let redir_rep = execute_eval(&single, &redir_url, None, None).await.unwrap();
    assert_eq!(redir_rep.metrics.answered, 0);
    assert_eq!(redir_rep.metrics.completion, "partial");
    assert!(redir_rep.raw_samples[0]
        .error
        .as_deref()
        .unwrap_or("")
        .contains("redirect"));
}

#[tokio::test]
async fn refused_grants_and_overrides_fail_before_eval_or_upload() {
    let mut args = base_args();
    args.submit = true;
    for (publish, train, project) in [
        (true, false, None),
        (false, true, None),
        (false, false, Some("other".to_owned())),
    ] {
        args.public = publish;
        args.trainable = train;
        args.exec.project = project;
        let reason = submit::validate_submission(&args).unwrap_err().to_string();
        let err = execute_eval(&args, "", None, None).await.unwrap_err();
        assert_eq!(err.to_string(), reason);
    }
}

#[tokio::test]
async fn evaluation_retains_partial_engine_measurement_on_delivery_failure() {
    // Time the real fixture read and strict parser here only to check the CLI
    // interval plumbing. The historical Engine times stay in the receipt.
    let clock = HarnessClock::start();
    let doc = fixture("p-partial.json");
    let model = doc["model"]["id"].as_str().unwrap();
    let suite = doc["suite"]["id"].as_str().unwrap();
    let parsed = parse_engine_eval_receipt(&doc, suite).unwrap();
    let interval = clock.finish();
    let elapsed = interval.wall_us.unwrap();
    let started_at = interval.started_at.clone();
    let ended_at = interval.ended_at.clone();
    let mut args = base_args();
    args.submit = true;
    let out = tempfile::tempdir().unwrap();
    args.out = Some(out.path().to_owned());
    args.study = Some(suite.into());
    // A missing API origin is rejected after measurement and before any HTTP request.
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let error = finalize_engine(
        &args, &client, None, None, model, suite, parsed, interval, false,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("measurements retained"));
    let path = std::fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".measurement.json"))
        .unwrap();
    let bytes = std::fs::read(path).unwrap();
    let digest = crate::commands::receipt::sha256_hex(&bytes);
    let digest = digest.strip_prefix("sha256:").unwrap();
    let mut saved: EvalReport = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        saved.metrics.questions,
        doc["suite"]["items_total"].as_u64().unwrap() as usize
    );
    assert_eq!(
        saved.metrics.answered,
        doc["suite"]["items_executed"].as_u64().unwrap() as usize
    );
    assert_eq!(saved.metrics.completion, "partial");
    assert!(saved.submission.is_none());
    assert_eq!(saved.verification_receipt.as_ref(), Some(&doc));
    let body: Value = serde_json::from_slice(&submit::summary(&saved, digest).unwrap()).unwrap();
    assert_eq!(body["engine"]["receipt_sha256"], doc["receipt_sha256"]);
    assert_eq!(
        body["engine"]["weights_sha256"],
        doc["model"]["weights_sha256"]
    );
    assert_eq!(body["metrics"]["completion"], "partial");
    assert_eq!(body["metrics"]["answered"], doc["suite"]["items_executed"]);
    assert!(body["local"]["prompt_sha256"].is_null());
    assert_eq!(saved.started_at, started_at);
    assert_eq!(saved.ended_at, ended_at);
    assert_eq!(saved.harness_wall_us, Some(elapsed));
    assert_eq!(body["harness_wall_us"], elapsed);
    assert!(body["engine"].get("harness_wall_us").is_none());
    assert!(body.get("model").is_none());
    saved.metrics.passed += 1;
    assert!(submit::summary(&saved, digest).is_err());
    saved.metrics.passed -= 1;
    let token_digest = saved.provenance.tokenizer_sha256.take();
    assert!(submit::summary(&saved, digest).is_err());
    saved.provenance.tokenizer_sha256 = token_digest;
    saved.provenance.model_sha256 = Some(crate::commands::receipt::sha256_hex(&bytes));
    assert!(submit::summary(&saved, digest).is_err());
}

#[tokio::test]
async fn engine_file_conflicts_preserve_only_the_original_receipt() {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let unrelated = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/receipt/manifest.json");
    // Each native route must reject either disagreement before a local
    // provenance record or a Research upload can be produced.
    for (named, submit) in [(false, false), (false, true), (true, false), (true, true)] {
        for weights in [false, true] {
            let doc = fixture("p-graded.json");
            let model = doc["model"]["id"].as_str().unwrap();
            let suite = doc["suite"]["id"].as_str().unwrap();
            let parsed = parse_engine_eval_receipt(&doc, suite).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut args = base_args();
            args.out = Some(dir.path().to_owned());
            args.submit = submit;
            if named {
                args.study = Some(suite.to_owned());
            }
            if weights {
                args.weights_path = Some(unrelated.clone());
            } else {
                args.tokenizer_path = Some(unrelated.clone());
            }
            let error = finalize_engine(
                &args,
                &client,
                None,
                None,
                model,
                suite,
                parsed,
                archived_interval(&doc),
                false,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("Original receipt retained"));
            let files = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            assert_eq!(files.len(), 1);
            assert!(files[0]
                .to_string_lossy()
                .ends_with(".rejected-engine.json"));
            let saved: Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
            assert_eq!(saved, doc);
        }
    }
}

fn archived_interval(doc: &Value) -> Interval {
    Interval {
        started_at: doc["started_at"].as_str().unwrap().to_owned(),
        ended_at: doc["ended_at"].as_str().unwrap().to_owned(),
        wall_us: None,
    }
}

#[tokio::test]
async fn local_files_cannot_fill_unknown_engine_identity_or_elapsed_time() {
    let doc = fixture("p-ungraded.json");
    let model = doc["model"]["id"].as_str().unwrap();
    let suite = doc["suite"]["id"].as_str().unwrap();
    let parsed = parse_engine_eval_receipt(&doc, suite).unwrap();
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/receipt/manifest.json");
    let digest = sha256_file(&file).unwrap();
    let mut args = base_args();
    args.weights_path = Some(file.clone());
    args.adapter_path = Some(file.clone());
    args.tokenizer_path = Some(file);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let report = finalize_engine(
        &args,
        &client,
        None,
        None,
        model,
        suite,
        parsed,
        archived_interval(&doc),
        false,
    )
    .await
    .unwrap();
    let files = report.local_files.unwrap();
    assert_eq!(files.weights_sha256.as_ref(), Some(&digest));
    assert_eq!(files.tokenizer_sha256.as_ref(), Some(&digest));
    assert_eq!(files.adapter_sha256.as_ref(), Some(&digest));
    assert!(report.provenance.model_sha256.is_none());
    assert!(report.provenance.tokenizer_sha256.is_none());
    assert!(report.provenance.adapter_sha256.is_none());
    assert!(report.harness_wall_us.is_none());
    assert_eq!(report.verification_receipt.as_ref(), Some(&doc));
}

#[test]
fn remote_delivery_keeps_labels_and_consent_separate() {
    let mut args = base_args();
    args.suite = Some("two words".into());
    assert_eq!(
        remote_command(&args).unwrap(),
        "hanzo science eval zen7 --suite 'two words'"
    );
    args.submit = true;
    args.study = Some("study".into());
    args.samples = Some(2);
    assert!(remote_command(&args).is_err());
    args.suite = None;
    assert!(remote_command(&args).is_err());
    args.samples = None;
    assert_eq!(
        remote_command(&args).unwrap(),
        "hanzo science eval zen7 --study study --submit"
    );
    args.share_raw = true;
    assert!(remote_command(&args).is_err());
    args.share_raw = false;
    args.manifest = Some("local.json".into());
    assert!(remote_command(&args).is_err());
    args.submit = false;
    assert!(remote_command(&args).is_err());
    args.submit = true;
    args.manifest = None;
    args.contribute_idle = true;
    assert!(remote_command(&args).is_err());
    args.contribute_idle = false;
    args.exec.project = Some("another".into());
    assert!(remote_command(&args).is_err());
}

#[test]
fn named_selection_never_substitutes_smoke_or_drops_limits() {
    let mut args = base_args();
    assert!(quick_diagnostic(&args));
    args.suite = Some("quick-perf".into());
    assert!(quick_diagnostic(&args));
    args.suite = Some("named-benchmark".into());
    assert!(!quick_diagnostic(&args));
    args.samples = Some(1);
    assert!(validate_selection(&args).is_err());
    args.suite = None;
    args.study = Some("quick-perf".into());
    assert!(!quick_diagnostic(&args));
    assert!(validate_selection(&args).is_err());
    args.manifest = Some("local.json".into());
    assert!(validate_selection(&args).is_ok());
}

#[test]
fn project_examples_require_an_explicit_single_benchmark() -> Result<()> {
    // The generated hanzo.toml declares three independent benchmarks.
    let benchmarks = ["gpqa", "aime", "swe-bench"].map(str::to_owned);
    let mut args = base_args();
    args.exec.dry_run = true;
    args.exec.json = true;
    assert_eq!(
        select_project_suite(&mut args, &benchmarks)?.as_deref(),
        Some("gpqa,aime,swe-bench")
    );
    assert!(args.suite.is_none());
    args.exec.dry_run = false;
    assert!(select_project_suite(&mut args, &benchmarks).is_err());
    assert!(args.suite.is_none());
    args.samples = Some(1);
    assert!(select_project_suite(&mut args, &benchmarks).is_err());
    args.exec.dry_run = true;
    assert!(select_project_suite(&mut args, &benchmarks).is_err());
    args.exec.dry_run = false;
    assert!(select_project_suite(&mut args, &benchmarks[..1]).is_err());
    args.suite = Some("quick-perf".into());
    select_project_suite(&mut args, &benchmarks)?;
    assert_eq!(
        remote_command(&args)?,
        "hanzo science eval zen7 --suite quick-perf --samples 1"
    );
    args.suite = None;
    args.manifest = Some("local.json".into());
    select_project_suite(&mut args, &benchmarks)?;
    assert!(args.suite.is_none());
    let mut args = base_args();
    select_project_suite(&mut args, &[])?;
    assert_eq!(
        remote_command(&args)?,
        "hanzo science eval zen7 --suite quick-perf"
    );
    select_project_suite(&mut args, &benchmarks[..1])?;
    assert_eq!(args.suite.as_deref(), Some("gpqa"));
    args.suite = Some("aime".into());
    select_project_suite(&mut args, &benchmarks)?;
    assert_eq!(
        remote_command(&args)?,
        "hanzo science eval zen7 --suite aime"
    );
    args.suite = Some(benchmarks.join(","));
    assert!(select_project_suite(&mut args, &benchmarks).is_err());
    Ok(())
}

#[test]
fn local_shards_follow_engine_file_and_manifest_schemes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Exercise real byte hashing with the tracked receipt corpus.
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/receipt");
    let b = dir.path().join("b.bin");
    let a = dir.path().join("a.bin");
    std::fs::copy(corpus.join("p-graded.json"), &b)?;
    assert_eq!(sha256_weights_path(dir.path())?, (sha256_file(&b)?, "file"));
    std::fs::copy(corpus.join("manifest.json"), &a)?;
    let expected = format!(
        "{}  a.bin\n{}  b.bin\n",
        crate::commands::receipt::sha256_hex(&std::fs::read(&a)?).trim_start_matches("sha256:"),
        crate::commands::receipt::sha256_hex(&std::fs::read(&b)?).trim_start_matches("sha256:")
    );
    assert_eq!(
        sha256_weights_path(dir.path())?,
        (integrity::sha256_prefixed(&expected), "sharded-manifest")
    );
    let duplicate = dir.path().join("duplicate");
    std::fs::create_dir(&duplicate)?;
    std::fs::copy(a, duplicate.join("a.bin"))?;
    assert!(sha256_weights_path(dir.path()).is_err());
    Ok(())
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
    assert_eq!(grade_item(&item, "**ANSWER: C**"), Some(true));
    assert_eq!(grade_item(&item, "## ANSWER: (C)"), Some(true));
    assert_eq!(grade_item(&item, "  ANSWER: **C**."), Some(true));
    assert_eq!(grade_item(&item, "ANSWER:C"), Some(true));
    assert_eq!(grade_item(&item, "answer: c"), Some(false));
    assert_eq!(grade_item(&item, "ANSWER: (c)"), Some(false));
    assert_eq!(last_choice("the answer: a lot of things"), None);
    assert_eq!(last_choice("Answer: I think it is C"), None);
    assert_eq!(last_choice("so ANSWER: C is it"), None);
    assert_eq!(
        grade_item(&item, "ANSWER: B\nrevising\nANSWER: C"),
        Some(true)
    );
    assert_eq!(grade_item(&item, "ANSWER: C\nANSWER: D"), Some(false));
    assert_eq!(last_choice("ANSWER: C\nANSWER: unsure"), None);
    assert_eq!(grade_item(&item, "ANSWER: C\nANSWER: unsure"), Some(false));
    assert!(is_unparsed(&item, "ANSWER: C\nANSWER: unsure"));
    assert!(!is_unparsed(&item, "ANSWER: C"));
    assert_eq!(last_choice("ANSWER: Cats"), None);
    assert_eq!(grade_item(&choice_item("J"), "ANSWER: K"), Some(false));
    assert_eq!(grade_item(&choice_item("J"), "ANSWER: J"), Some(true));
    assert_eq!(grade_item(&item, ""), Some(false));
    assert!(!is_unparsed(&item, ""));
}

#[tokio::test]
async fn outputs_are_opt_in_and_a_failed_offline_write_keeps_the_run() {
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

    let mut args = base_args();
    args.manifest = Some(manifest_path.clone());
    let r = execute_eval(&args, &engine_url, None, None).await.unwrap();
    assert!(r.raw_outputs.is_none() && r.output_error.is_none());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"a file").unwrap();
    args.out = Some(blocked.join("sub"));
    let r = execute_eval(&args, &engine_url, None, None).await.unwrap();
    assert!(r.output_error.is_some() && r.raw_outputs.is_none());
    assert_eq!(r.metrics.passed, 1);

    assert!(r.submission.is_none());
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
    let report = execute_eval(&args, &engine_url, None, None).await.unwrap();
    assert_eq!(report.metrics.passed, 1);
    assert_eq!(report.study.temperature, 0.6);
    assert_eq!(report.study.seed, Some(42));
    // Non-zero temperature MUST NOT emit a deterministic hanzo.verification-receipt/1
    assert!(report.verification_receipt.is_none());
    let reqs = reqs.lock().unwrap();
    let chat = reqs
        .iter()
        .find(|r| r.path == "/v1/chat/completions")
        .unwrap();
    assert_eq!(chat.body["temperature"], 0.6);
    assert_eq!(chat.body["seed"], 42);
    let line = std::fs::read_to_string(report.raw_outputs.unwrap()).unwrap();
    let row: Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    assert_eq!(row["response"], "ANSWER: B");
    assert_eq!(row["passed"], true);
}

#[tokio::test]
async fn the_manifest_timeout_bounds_one_item() {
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
    let sample = run_loopback_item(
        &client,
        &url,
        "zen7",
        8,
        &params,
        &item,
        &mut Default::default(),
    )
    .await
    .unwrap();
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
    let report = execute_eval(&args, &engine_url, None, None)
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
        .all(|s| s.response.as_deref() == Some("hello world")));
    assert!(report.metrics.ttft_ms.is_some());
    assert!(report.metrics.decode_tok_per_sec.is_none());
    assert!(report.metrics.prefill_tok_per_sec.is_none());
    assert!(format_report(&report).contains("ungraded (perf-only)"));
}

pub(super) fn fixture(name: &str) -> Value {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/receipt")
        .join(name);
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

#[test]
fn engine_receipt_maps_measured_values_and_keeps_missing_ones_missing() {
    let graded =
        parse_engine_eval_receipt(&fixture("p-graded.json"), "s").expect("verified receipt parses");
    assert_eq!(graded.questions, 2);
    assert_eq!(graded.samples[0].ttft_ms, Some(100));
    assert_eq!(graded.samples[0].cached_prompt_tokens, Some(0));
    assert_eq!(graded.samples[0].prefill_tok_per_sec, Some(200.0));
    assert_eq!(graded.samples[0].total_ms, 500);
    assert_eq!(graded.samples[0].passed, Some(true));
    assert_eq!(graded.samples[1].passed, Some(false));
    assert!(graded.model_sha256.is_some() && graded.tokenizer_sha256.is_some());
    assert!(graded.dataset_digest.is_some());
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
