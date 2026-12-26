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
pub(super) const VALID_TOK_SHA: &str =
    "sha256:1029384756abcdef1029384756abcdef1029384756abcdef1029384756abcdef";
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
        assert_eq!(
            reqs.iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/chat/completions")
                .count(),
            3
        );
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

    // Qualification study without --manifest MUST fail closed when /v1/models/verify is absent
    let mut study_args = base_args();
    study_args.study = Some("zen7-sovereign-qualification".to_string());
    let err = execute_eval(&study_args, &engine_url, None, None, false)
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

    // 2. Complete + verified run with --submit --public (without --share-raw or --trainable)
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
    assert!(!sub_pub.trainable);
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
        assert_eq!(reqs[2].body["visibility"], "public");
        assert_eq!(reqs[2].body["publishable"], true);
        assert!(reqs[2].body["trainable"].is_null());
    }

    // 3. Complete + verified run with --submit --share-raw (without --public)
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
    assert!(!sub_raw.trainable);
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
    assert!(r_pub
        .raw_outputs
        .as_ref()
        .is_some_and(|p| std::path::Path::new(p).exists()));
    let report_json = std::path::Path::new(r_raw.raw_outputs.as_ref().unwrap())
        .with_file_name(format!("{}.report.json", r_raw.run_id));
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
async fn outputs_are_opt_in_a_failed_write_keeps_the_run_and_a_failed_upload_keeps_the_receipt() {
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

    let mut args = base_args();
    args.manifest = Some(manifest_path.clone());
    let r = execute_eval(&args, &engine_url, None, None, false)
        .await
        .unwrap();
    assert!(r.raw_outputs.is_none() && r.output_error.is_none());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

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

    let sub = r.submission.as_ref().unwrap();
    assert_eq!(sub.runs_status, 200);
    assert_eq!(sub.raw_artifact_status, None);
    assert!(sub.raw_artifact_error.as_deref().unwrap().contains("503"));
    let reqs = api_reqs.lock().unwrap();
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
    assert!(report.metrics.ttft_ms.is_some());
    assert!(report.metrics.decode_tok_per_sec.is_some());
    assert!(report.metrics.prefill_tok_per_sec.is_some());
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
