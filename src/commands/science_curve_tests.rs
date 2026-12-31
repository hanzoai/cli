use super::eval::{
    mcnemar_exact_p, validate_direct_engine_target, verify_engine_identity, wilson_ci_95,
    MatchedArmSpec,
};
use super::*;
use clap::{CommandFactory, Parser};
use std::path::Path;
use std::sync::{Arc, Mutex};

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Parser)]
struct TestCli {
    #[command(flatten)]
    curve: CurveArgs,
}

async fn spawn_http<F>(handler: F) -> (String, Arc<Mutex<Vec<(String, String, Value)>>>)
where
    F: Fn(&str, &str, &Value) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (log, h) = (Arc::new(Mutex::new(Vec::new())), Arc::new(handler));
    let log_bg = Arc::clone(&log);
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (log_bg, h) = (Arc::clone(&log_bg), Arc::clone(&h));
            tokio::spawn(async move {
                let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
                let Some(end) = (loop {
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(p + 4);
                    }
                }) else {
                    return;
                };
                let head = String::from_utf8_lossy(&raw[..end]).into_owned();
                let cl: usize = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while raw.len() < end + cl {
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let mut p = head.lines().next().unwrap_or("").split_whitespace();
                let (m, path) = (
                    p.next().unwrap_or("").to_string(),
                    p.next().unwrap_or("").to_string(),
                );
                let body: Value = serde_json::from_slice(&raw[end..raw.len().min(end + cl)])
                    .unwrap_or(Value::Null);
                let (st, ct, payload) = h(&m, &path, &body);
                log_bg.lock().unwrap().push((m, path, body));
                let resp = format!(
                    "HTTP/1.1 {st} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), log)
}

#[test]
fn gateway_alias_refusal_and_registry() {
    for bad in [
        "https://api.hanzo.ai",
        "https://api.hanzo.ai/v1",
        "http://gateway.hanzo.ai:8080",
        "https://api.openai.com",
    ] {
        assert!(
            validate_direct_engine_target(bad, "Qwen/Qwen4-35B-A3B").is_err(),
            "{bad}"
        );
    }
    assert!(validate_direct_engine_target("http://127.0.0.1:36900", "zen7").is_err());
    assert_eq!(
        validate_direct_engine_target("http://127.0.0.1:36900/", "zen7_10k").unwrap(),
        "http://127.0.0.1:36900"
    );
    assert_eq!(CURVE_CHECKPOINTS.len(), 6);
    assert_eq!(find_checkpoint("qwen4_35b").unwrap().model_ref, QWEN4_REF);
}

#[tokio::test]
async fn identity_sha_mismatch_refusal() {
    let (url, _) = spawn_http(|_, path, _| match path {
        "/v1/learning/identity" => (
            200,
            "application/json",
            json!({"base_model_sha256": SHA_A, "engine_build": "1.7.116", "model_id": "zen7_10k"})
                .to_string(),
        ),
        _ => (404, "application/json", "{}".into()),
    })
    .await;
    assert!(verify_engine_identity(&url, SHA_B, None)
        .await
        .unwrap_err()
        .to_string()
        .contains("SHA mismatch"));
    assert_eq!(
        verify_engine_identity(&url, SHA_A, None)
            .await
            .unwrap()
            .base_model_sha256,
        SHA_A
    );
}

#[test]
fn mismatched_arm_params_refusal() {
    let b = MatchedArmSpec {
        prompt_digest: SHA_A.into(),
        max_tokens: 1024,
        temperature: 0.0,
        top_p: 1.0,
        seed: 42,
        tools_digest: SHA_B.into(),
        timeout_secs: 120,
    };
    assert!(b.verify_matched(&b).is_ok());
    for (mut m, f) in [
        (
            MatchedArmSpec {
                prompt_digest: SHA_B.into(),
                ..b.clone()
            },
            "prompt_digest",
        ),
        (
            MatchedArmSpec {
                max_tokens: 512,
                ..b.clone()
            },
            "max_tokens",
        ),
        (
            MatchedArmSpec {
                temperature: 0.1,
                ..b.clone()
            },
            "temperature",
        ),
        (
            MatchedArmSpec {
                top_p: 0.9,
                ..b.clone()
            },
            "top_p",
        ),
        (
            MatchedArmSpec {
                seed: 7,
                ..b.clone()
            },
            "seed",
        ),
        (
            MatchedArmSpec {
                tools_digest: SHA_A.into(),
                ..b.clone()
            },
            "tools_digest",
        ),
        (
            MatchedArmSpec {
                timeout_secs: 60,
                ..b.clone()
            },
            "timeout_secs",
        ),
    ] {
        assert!(b.verify_matched(&m).unwrap_err().to_string().contains(f));
        m.temperature = f64::NAN;
        assert!(b.verify_matched(&m).is_err());
    }
}

#[test]
fn promotion_gate_blocks_100k_until_10k_and_canary_pass() {
    let all: Vec<String> = CURVE_SUITES.iter().map(|s| (*s).to_string()).collect();
    let g = |ev, su, d| PromotionGate {
        zen7_10k_evaluated: ev,
        evaluated_suites: su,
        protected_canary_drift_pp: d,
    };
    assert!(g(false, vec![], Some(0.2)).check("zen7_100k").is_err());
    assert!(g(true, vec!["aime_2025".into()], Some(0.2))
        .check("zen7_100k")
        .is_err());
    assert!(g(true, all.clone(), None).check("zen7_100k").is_err());
    assert!(g(true, all.clone(), Some(1.01)).check("zen7_100k").is_err());
    assert!(g(true, all, Some(1.0)).check("zen7_100k").is_ok());
}

#[test]
fn wilson_ci_and_exact_mcnemar_math() {
    let (lo, hi) = wilson_ci_95(50, 100);
    assert!((lo - 0.403_831_5).abs() < 1e-5 && (hi - 0.596_168_5).abs() < 1e-5);
    assert_eq!(wilson_ci_95(0, 0), (0.0, 1.0));
    assert!((mcnemar_exact_p(10, 0) - 2.0 / 1024.0).abs() < 1e-12);
    assert!((mcnemar_exact_p(9, 1) - 22.0 / 1024.0).abs() < 1e-12);
    assert!((mcnemar_exact_p(5, 5) - 1.0).abs() < 1e-12);
    assert_eq!(mcnemar_exact_p(0, 0), 1.0);
}

#[test]
fn reconcile_the_original_rung_slots_without_inventing_retries() {
    let ids = rung_ids("s1").unwrap();
    assert_eq!(
        ids,
        [
            "s1-rung1-10k-train",
            "s1-rung1-10k-eval-aime_2025",
            "s1-rung1-10k-eval-ifbench",
            "s1-rung1-10k-eval-gpqa_diamond",
            "s1-rung1-10k-eval-oss_40_replication",
        ]
    );
    assert!(rung_ids("").is_err());
    assert!(rung_ids("s1/other").is_err());
    let missing = [ids[0].as_str()];
    let failed = [ids[1].as_str()];
    assert_eq!(rung_blockers(&missing, &[]), [MISSING_INPUTS]);
    assert_eq!(rung_blockers(&[], &failed), [FAILED_RUNG]);
    assert_eq!(
        rung_blockers(&missing, &failed),
        [MISSING_INPUTS, FAILED_RUNG]
    );
    assert!(rung_blockers(&[], &[]).is_empty());
}

#[test]
fn rung_declarations_must_match_study_role_attempt_exclusions_and_target() {
    let args = ResumeRung1Args {
        namespace: DEFAULT_JOBS_NAMESPACE.into(),
        study: "s1".into(),
        target: Some("worker".into()),
        timeout_secs: 5,
        dry_run: true,
        no_wait: true,
        json: true,
    };
    // Historical declaration only. It contains neither a result nor any
    // evidence of admission, execution or completion.
    let mut declaration = json!({
        "attempt": 1,
        "activityType": {"name": "research.bench"},
        "taskQueue": "gpu:worker",
        "input": {
            "study_id": args.study,
            "checkpoint": "zen7_10k",
            "trainable": false,
            "exclusion_manifest": EXCLUSION_MANIFEST,
            "sealed_benchmarks_excluded": CURVE_SUITES
        }
    });
    validate_rung(&declaration, &args, false, 1).unwrap();
    assert!(validate_rung(&declaration, &args, true, 1).is_err());
    assert!(validate_rung(&declaration, &args, false, 2).is_err());
    for (path, invalid) in [
        ("/input/study_id", json!("s2")),
        ("/input/exclusion_manifest", Value::Null),
        ("/input/sealed_benchmarks_excluded", json!([])),
        ("/input/checkpoint", json!("zen7_current")),
        ("/taskQueue", json!("gpu:other")),
    ] {
        let original = std::mem::replace(declaration.pointer_mut(path).unwrap(), invalid);
        assert!(
            validate_rung(&declaration, &args, false, 1).is_err(),
            "{path}"
        );
        *declaration.pointer_mut(path).unwrap() = original;
    }
}

#[tokio::test]
async fn sse_parser_resume_rung1_streaming_eval_and_wal_spool() {
    let mut p = jobs::SseEventParser::default();
    assert!(p.feed_line(": keepalive").is_none());
    assert!(p.feed_line("event: activity.completed").is_none());
    assert!(p.feed_line("id: 7").is_none());
    assert!(p
        .feed_line(r#"data: {"namespace":"runs","workflow_id":"job-1","run_id":"r1"}"#)
        .is_none());
    let ev = p.feed_line("").unwrap();
    assert!(ev.is_terminal() && ev.id.as_deref() == Some("7") && ev.workflow_id == "job-1");

    let (url, reqs) = spawn_http(|m, path, _| match (m, path) {
        ("GET", "/v1/learning/identity") => (
            200,
            "application/json",
            json!({"base_model_sha256": SHA_A, "engine_build": "1.7.116", "model_id": "zen7_10k"})
                .to_string(),
        ),
        ("POST", "/v1/chat/completions") => (
            200,
            "text/event-stream",
            "data: {\"id\":\"req-1\",\"choices\":[{\"delta\":{\"content\":\"42\"}}]}\n\ndata: {\"usage\":{\"completion_tokens\":2},\"choices\":[]}\n\ndata: [DONE]\n\n"
                .to_string(),
        ),
        ("GET", p) if p.starts_with("/v1/workflow/namespaces/gpu-jobs/activities") => (
            200,
            "application/json",
            json!({"activities": [
                {"activityId": "s1-rung1-10k-train", "status": "ACTIVITY_TASK_STATE_COMPLETED"},
                {"activityId": "s1-rung1-10k-eval-aime_2025", "status": "ACTIVITY_TASK_STATE_RUNNING"}
            ],"nextCursor":""})
            .to_string(),
        ),
        ("POST", "/v1/science/runs") => (503, "application/json", json!({"error": "transient"}).to_string()),
        _ => (404, "application/json", "{}".into()),
    })
    .await;

    let seam = Seam::for_http_test(&url, "tok", None);
    // The historical test listing has no run ID or attempt. Its apparent
    // completions cannot authorize a wait, a new launch or a retry.
    let err = resume_rung1(
        &seam,
        &ResumeRung1Args {
            namespace: jobs::LEGACY_GPU_NAMESPACE.into(),
            study: "s1".into(),
            target: Some("dgx".into()),
            timeout_secs: 5,
            dry_run: false,
            no_wait: false,
            json: true,
        },
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("missing activity field"));
    {
        let read = reqs.lock().unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].0, "GET");
        assert!(read[0]
            .1
            .starts_with("/v1/workflow/namespaces/gpu-jobs/activities?"));
    }

    // Streaming SSE eval + WAL spool fallback (never touches $HOME).
    let tmp = tempfile::tempdir().unwrap();
    let items_path = tmp.path().join("items.jsonl");
    std::fs::write(
        &items_path,
        "{\"id\":\"q1\",\"prompt\":\"6*7\",\"expected\":\"42\"}\n",
    )
    .unwrap();
    let eval_out = eval_curve(
        &seam,
        &CurveEvalArgs {
            checkpoint: "zen7_10k".into(),
            suite: "aime_2025".into(),
            engine_url: url.clone(),
            expected_sha256: SHA_A.into(),
            model: "zen7_10k".into(),
            study: "s1".into(),
            items: items_path,
            baseline_results: None,
            canary_drift_pp: None,
            max_tokens: 64,
            temperature: 0.0,
            top_p: 1.0,
            seed: 42,
            timeout_secs: 10,
            out: None,
            json: true,
        },
        tmp.path(),
    )
    .await
    .unwrap();
    assert_eq!(eval_out["filed"], json!(false));
    assert_eq!(eval_out["run"]["passed"], json!(1));
    assert_eq!(eval_out["run"]["samples"][0]["request_id"], json!("req-1"));
    assert!(Path::new(eval_out["spooled_wal"].as_str().unwrap()).is_file());
}

#[test]
fn one_verb_per_operation_cli_parsing() {
    let root = crate::Cli::command();
    let curve = root
        .find_subcommand("science")
        .unwrap()
        .find_subcommand("curve")
        .unwrap();
    assert_eq!(
        (
            curve.get_visible_aliases().count(),
            curve.get_all_aliases().count()
        ),
        (0, 0)
    );
    let names: Vec<&str> = curve
        .get_subcommands()
        .map(|s| {
            assert_eq!(
                (s.get_visible_aliases().count(), s.get_all_aliases().count()),
                (0, 0),
                "`{}` has alias",
                s.get_name()
            );
            s.get_name()
        })
        .collect();
    assert_eq!(names, vec!["status", "eval", "resume-rung1"]);
    assert!(matches!(
        TestCli::try_parse_from(["curve", "ls"])
            .unwrap()
            .curve
            .command,
        Some(CurveCommand::Other(_))
    ));
    assert!(matches!(
        TestCli::try_parse_from(["curve", "resume-rung1", "--dry-run"])
            .unwrap()
            .curve
            .command,
        Some(CurveCommand::ResumeRung1(_))
    ));
    // `watch` is NOT a `science curve` verb — it is exclusively top-level `hanzo watch`.
    assert!(matches!(
        TestCli::try_parse_from(["curve", "watch", "--job", "j1"])
            .unwrap()
            .curve
            .command,
        Some(CurveCommand::Other(_))
    ));
}
