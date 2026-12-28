use super::table::render_fleet_at;
use super::*;
use crate::commands::science::{ScienceArgs, ScienceCommand};
use chrono::Utc;
use clap::Parser;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Parser)]
struct TestScienceCli {
    #[command(flatten)]
    science: ScienceArgs,
}

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    target: String,
    authorization: Option<String>,
    org: Option<String>,
    body: Value,
}

async fn spawn_mock_zoo_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedReq>>>)
where
    F: Fn(&RecordedReq) -> (u16, Option<Value>) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded_bg);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    return;
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let content_len: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let req_line = head.lines().next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let header_val = |name: &str| {
                    head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                    })
                };
                let body_bytes = &raw[header_end..raw.len().min(header_end + content_len)];
                let body = if body_bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(body_bytes).unwrap_or(Value::Null)
                };
                let req = RecordedReq {
                    method,
                    target,
                    authorization: header_val("authorization"),
                    org: header_val("x-org-id"),
                    body,
                };
                let (status, resp_body) = handler(&req);
                recorded.lock().unwrap().push(req);

                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Error",
                };
                let payload = resp_body
                    .map(|v| serde_json::to_string(&v).unwrap())
                    .unwrap_or_default();
                let resp = if status == 204 {
                    format!(
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), recorded)
}

#[test]
fn step_progress_parses_valid_and_rejects_invalid() {
    let s = StepProgress::parse("42/100").unwrap();
    assert_eq!(
        s,
        StepProgress {
            current: 42,
            total: 100
        }
    );
    assert_eq!(s.progress_pct(), 42.0);

    let spaced = StepProgress::parse(" 3 / 12 ").unwrap();
    assert_eq!(
        spaced,
        StepProgress {
            current: 3,
            total: 12
        }
    );
    assert_eq!(spaced.progress_pct(), 25.0);

    let zero = StepProgress::parse("0/10").unwrap();
    assert_eq!(zero.progress_pct(), 0.0);

    let done = StepProgress::parse("1000/1000").unwrap();
    assert_eq!(done.progress_pct(), 100.0);

    for bad in [
        "", "42", "42/", "/100", "5/0", "11/10", "1/2/3", "-1/10", "abc/10", "10/xyz",
    ] {
        assert!(
            StepProgress::parse(bad).is_err(),
            "expected StepProgress::parse({bad:?}) to fail"
        );
    }
}

#[test]
fn cli_parses_all_heartbeat_and_fleet_flags_and_rejects_invalid() {
    let parsed = TestScienceCli::try_parse_from([
        "hanzo",
        "heartbeat",
        "--agent",
        "dgx-track24",
        "--session",
        "zen7-qat",
        "--harness",
        "codex",
        "--llm",
        "claude-opus-4-6",
        "--machine",
        "dgx",
        "--hardware",
        "gb10-blackwell",
        "--backend",
        "CUDA",
        "--model",
        "zen7-35b-a3b",
        "--study",
        "study-10k",
        "--phase",
        "Quantize",
        "--step",
        "42/100",
        "--metric",
        "ppl=4.12 tok/s=68.4",
        "--job",
        "job-99",
        "--eta",
        "12m",
        "--ttl",
        "600",
    ])
    .unwrap();

    match parsed.science.command {
        Some(ScienceCommand::Heartbeat(h)) => {
            assert_eq!(h.agent.as_deref(), Some("dgx-track24"));
            assert_eq!(h.session.as_deref(), Some("zen7-qat"));
            assert_eq!(h.harness, "codex");
            assert_eq!(h.llm.as_deref(), Some("claude-opus-4-6"));
            assert_eq!(h.machine.as_deref(), Some("dgx"));
            assert_eq!(h.hardware.as_deref(), Some("gb10-blackwell"));
            assert_eq!(h.backend.as_deref(), Some("cuda"));
            assert_eq!(h.model.as_deref(), Some("zen7-35b-a3b"));
            assert_eq!(h.study.as_deref(), Some("study-10k"));
            assert_eq!(h.phase.as_deref(), Some("quantize"));
            assert_eq!(
                h.step,
                Some(StepProgress {
                    current: 42,
                    total: 100
                })
            );
            assert_eq!(h.metric.as_deref(), Some("ppl=4.12 tok/s=68.4"));
            assert_eq!(h.job.as_deref(), Some("job-99"));
            assert_eq!(h.eta.as_deref(), Some("12m"));
            assert_eq!(h.ttl, 600);
            assert!(!h.done);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Defaults check
    let minimal = TestScienceCli::try_parse_from(["hanzo", "heartbeat"]).unwrap();
    match minimal.science.command {
        Some(ScienceCommand::Heartbeat(h)) => {
            assert_eq!(h.harness, DEFAULT_HARNESS);
            assert_eq!(h.ttl, DEFAULT_HEARTBEAT_TTL_SECS);
            assert!(!h.done);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Fleet flags check
    let fleet = TestScienceCli::try_parse_from([
        "hanzo",
        "fleet",
        "--machine",
        "dgx",
        "--model",
        "zen7-35b-a3b",
        "--phase",
        "TRAIN",
        "--json",
    ])
    .unwrap();
    match fleet.science.command {
        Some(ScienceCommand::Fleet(f)) => {
            assert_eq!(f.machine.as_deref(), Some("dgx"));
            assert_eq!(f.model.as_deref(), Some("zen7-35b-a3b"));
            assert_eq!(f.phase.as_deref(), Some("train"));
            assert!(f.json);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Invalid values fail closed
    for bad in [
        vec!["hanzo", "heartbeat", "--backend", "tpu"],
        vec!["hanzo", "heartbeat", "--phase", "deploy"],
        vec!["hanzo", "heartbeat", "--step", "15/10"],
        vec!["hanzo", "heartbeat", "--ttl", "0"],
        vec!["hanzo", "heartbeat", "--agent", "   "],
        vec!["hanzo", "fleet", "--phase", "bogus"],
    ] {
        assert!(
            TestScienceCli::try_parse_from(&bad).is_err(),
            "expected invalid CLI args {bad:?} to fail"
        );
    }
}

#[test]
fn resolve_agent_id_precedence_and_delete_path_encoding() {
    assert_eq!(
        resolve_agent_id(Some("  explicit-1  "), Some("env-1"), "dgx", 42),
        "explicit-1"
    );
    assert_eq!(
        resolve_agent_id(None, Some("  env-agent "), "dgx", 42),
        "env-agent"
    );
    assert_eq!(resolve_agent_id(None, Some("   "), "dgx", 42), "dgx-42");
    assert_eq!(resolve_agent_id(None, None, "", 99), "localhost-99");

    assert_eq!(agent_delete_path("dgx-1"), "/v1/zoo/agents/dgx-1");
    assert_eq!(
        agent_delete_path("org/agent 1?x=1"),
        "/v1/zoo/agents/org%2Fagent%201%3Fx%3D1"
    );
}

#[test]
fn build_heartbeat_payload_constructs_minimal_and_full_json() {
    let minimal = HeartbeatArgs {
        agent: None,
        session: None,
        harness: DEFAULT_HARNESS.to_string(),
        llm: None,
        machine: None,
        hardware: None,
        backend: None,
        model: None,
        study: None,
        phase: None,
        step: None,
        metric: None,
        job: None,
        eta: None,
        ttl: DEFAULT_HEARTBEAT_TTL_SECS,
        done: false,
        json: false,
    };
    let p = build_heartbeat_payload(&minimal, "isis-1234");
    assert_eq!(
        p,
        json!({
            "agent_id": "isis-1234",
            "ttl_seconds": 300,
        })
    );

    let full = HeartbeatArgs {
        agent: Some("dgx-a".to_string()),
        session: Some("track-24".to_string()),
        harness: "hanzo-agent".to_string(),
        llm: Some("claude-opus-4-6".to_string()),
        machine: Some("dgx".to_string()),
        hardware: Some("gb10-blackwell".to_string()),
        backend: Some("cuda".to_string()),
        model: Some("zen7-35b-a3b".to_string()),
        study: Some("study-zen7".to_string()),
        phase: Some("distill".to_string()),
        step: Some(StepProgress {
            current: 25,
            total: 100,
        }),
        metric: Some("kl=0.042".to_string()),
        job: Some("job-77".to_string()),
        eta: Some("18m".to_string()),
        ttl: 450,
        done: false,
        json: false,
    };
    let fp = build_heartbeat_payload(&full, "dgx-a");
    assert!(validate_payload(&p).is_err());
    validate_payload(&fp).unwrap();
    assert_eq!(
        fp,
        json!({
            "agent_id": "dgx-a",
            "agent_harness": "hanzo-agent",
            "ttl_seconds": 450,
            "session_name": "track-24",
            "agent_llm": "claude-opus-4-6",
            "machine_id": "dgx",
            "hardware_class": "gb10-blackwell",
            "gpu_backend": "cuda",
            "target_model": "zen7-35b-a3b",
            "study_id": "study-zen7",
            "phase": "distill",
            "step_current": 25,
            "step_total": 100,
            "last_metric": "kl=0.042",
            "job_id": "job-77",
            "eta": "18m",
        })
    );
}

#[test]
fn render_fleet_formats_table_and_collision_and_stale_alerts() {
    let now = DateTime::parse_from_rfc3339("2026-12-27T20:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let raw = json!({
        "agents": [
            {
                "agent_id": "dgx-worker-1",
                "session": "rung1",
                "harness": "hanzo-cli",
                "llm": "claude-opus-4-6",
                "machine": "dgx",
                "hardware": "gb10-blackwell",
                "backend": "cuda",
                "model": "zen7-35b-a3b",
                "study": "s-10k",
                "phase": "train",
                "step_current": 42,
                "step_total": 100,
                "progress_pct": 42.0,
                "metric": "loss=0.412",
                "eta": "12m",
                "lease_health": "healthy",
                "ttl_remaining_seconds": 240
            },
            {
                "agent_id": "isis-gate-2",
                "harness": "codex",
                "llm": "gpt-5.4",
                "machine": "isis",
                "hardware": "m4-max-128gb",
                "backend": "metal",
                "model": "zen6-9b-ptq1",
                "phase": "gate",
                "step": "9/12",
                "metric": "9/12 PASS",
                "stale": true,
                "ttl_remaining_seconds": -45
            }
        ],
        "alerts": [
            {
                "kind": "collision",
                "message": "dgx-worker-1 and dgx-worker-2 both hold zen7-35b-a3b on dgx"
            }
        ]
    });

    let snapshot = FleetSnapshot::from_value(&raw);
    assert_eq!(snapshot.agents.len(), 2);
    assert_eq!(snapshot.alerts.len(), 1);

    let rendered = render_fleet_at(&snapshot, now);
    for expected in [
        "AGENT",
        "DRIVING LLM",
        "MACHINE / GPU",
        "TARGET MODEL",
        "PHASE / PROGRESS",
        "METRIC",
        "REPORT STATUS",
        "dgx-worker-1 (rung1)",
        "claude-opus-4-6 [hanzo-cli]",
        "dgx · gb10-blackwell (cuda)",
        "zen7-35b-a3b [s-10k]",
        "train 42/100 (42%) ETA 12m",
        "loss=0.412",
        "healthy (240s)",
        "isis-gate-2",
        "gpt-5.4 [codex]",
        "isis · m4-max-128gb (metal)",
        "gate 9/12 (75%)",
        "STALE (45s ago)",
        "ACTIVE ALERTS (1):",
        "[COLLISION] dgx-worker-1 and dgx-worker-2 both hold zen7-35b-a3b on dgx",
    ] {
        assert!(
            rendered.contains(expected),
            "rendered fleet table missing {expected:?}:\n{rendered}"
        );
    }

    // Empty fleet renders cleanly
    let empty = FleetSnapshot::from_value(&json!({"agents": []}));
    let empty_out = render_fleet_at(&empty, now);
    assert!(empty_out.contains("No matching heartbeat reports"));
    assert!(!empty_out.contains("healthy"));
}

#[test]
fn shared_target_is_not_evidence_of_a_lease_collision() {
    let raw = json!({
        "data": {
            "agents": [
                {
                    "agent_id": "a1",
                    "machine": "dgx",
                    "model": "zen7-35b-a3b",
                    "phase": "train",
                    "ttl_remaining_seconds": 200
                },
                {
                    "agent_id": "a2",
                    "machine": "dgx",
                    "model": "zen7-35b-a3b",
                    "phase": "quantize",
                    "ttl_remaining_seconds": 180
                }
            ]
        }
    });
    let snapshot = FleetSnapshot::from_value(&raw);
    assert_eq!(snapshot.agents.len(), 2);
    assert!(snapshot.alerts.is_empty());
}

#[test]
fn reject_unknown_scope_or_unverified_acknowledgements() {
    let no_scope = json!({"agents":[],"alerts":[]});
    assert!(verify_fleet(&no_scope, &FleetArgs::default()).is_err());
    assert!(verify_fleet(
        &json!({"visibility":"private_included","data":[],"alerts":[]}),
        &FleetArgs::default()
    )
    .is_err());
    assert!(verify_delete(&Value::Null, "agent-a").is_err());
    assert!(verify_delete(
        &json!({"agent_id":"agent-b","deleted":true,"status":"completed"}),
        "agent-a"
    )
    .is_err());
    assert!(verify_ack(&json!({"ok":true}), &json!({"agent_id":"agent-a"})).is_err());
    assert!(validate_id("agent/a").is_err());
}

#[test]
fn private_heartbeat_endpoint_arguments_use_server_keys() {
    use clap::FromArgMatches;
    let cmd = HeartbeatArgs::augment_args(clap::Command::new("heartbeat"));
    cmd.clone().debug_assert();
    let args = HeartbeatArgs::from_arg_matches(
        &cmd.try_get_matches_from([
            "heartbeat",
            "--agent",
            "agent",
            "--harness",
            "codex",
            "--llm",
            "team/investigator",
            "--model",
            "team/subject",
            "--machine",
            "node",
            "--phase",
            "train",
            "--step",
            "0/10",
        ])
        .unwrap(),
    )
    .unwrap();
    let payload = build_heartbeat_payload(&args, "agent");
    validate_payload(&payload).unwrap();
    assert_eq!(payload["target_model"], "team/subject");
    assert_eq!(payload["agent_llm"], "team/investigator");
    assert_eq!(payload["machine_id"], "node");
    assert_eq!(payload["agent_harness"], "codex");
    assert_eq!(payload["step_current"], 0);
    let cmd = FleetArgs::augment_args(clap::Command::new("fleet"));
    cmd.clone().debug_assert();
    let filters = FleetArgs::from_arg_matches(
        &cmd.try_get_matches_from([
            "fleet",
            "--model",
            "team/subject",
            "--machine",
            "node",
            "--phase",
            "TRAIN",
        ])
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        build_fleet_query(&filters),
        vec![
            "machine_id=node",
            "target_model=team%2Fsubject",
            "phase=train"
        ]
    );
}

#[tokio::test]
async fn mock_http_roundtrip_heartbeat_done_and_fleet() {
    let (base_url, reqs) = spawn_mock_zoo_server(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/v1/zoo/agents/heartbeat") => {
            let mut agent=req.body.clone();
            agent["source"]=json!("declared");
            agent["status"]=json!("active");
            agent["last_heartbeat_at"]=json!("2026-12-27T20:00:00Z");
            (200,Some(json!({"visibility":"private_included","agent":agent})))
        },
        ("DELETE","/v1/zoo/agents/dgx-track24") => (200, Some(json!({"agent_id":"dgx-track24","status":"completed","deleted":true}))),
        ("GET", target) if target.starts_with("/v1/zoo/fleet") => (
            200,
            Some(json!({
                "visibility":"private_included",
                "agents":[{
                    "agent_id":"dgx-track24","agent_llm":"claude-opus-4-6",
                    "machine_id":"dgx","hardware_class":"gb10-blackwell","gpu_backend":"cuda",
                    "target_model":"zen7-35b-a3b","phase":"bench","step_current":7,"step_total":10,
                    "last_metric":"68.4 tok/s","status":"active","source":"declared",
                    "last_heartbeat_at":"2026-12-27T20:00:00Z"
                }],
                "alerts":[]
            })),
        ),
        _ => (404, Some(json!({"error": "not found"}))),
    })
    .await;

    let seam = Seam::for_http_test(&base_url, "test-bearer-token", Some("hanzo".to_string()));

    // 1. POST /v1/zoo/agents/heartbeat
    let hb_args = HeartbeatArgs {
        agent: Some("dgx-track24".to_string()),
        session: Some("t24".to_string()),
        harness: DEFAULT_HARNESS.to_string(),
        llm: Some("claude-opus-4-6".to_string()),
        machine: Some("dgx".to_string()),
        hardware: Some("gb10-blackwell".to_string()),
        backend: Some("cuda".to_string()),
        model: Some("zen7-35b-a3b".to_string()),
        study: Some("s-24".to_string()),
        phase: Some("bench".to_string()),
        step: Some(StepProgress {
            current: 7,
            total: 10,
        }),
        metric: Some("68.4 tok/s".to_string()),
        job: Some("job-24".to_string()),
        eta: Some("5m".to_string()),
        ttl: 300,
        done: false,
        json: false,
    };
    let mut out = Vec::new();
    execute_heartbeat(&seam, hb_args, false, &mut out)
        .await
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("heartbeat ok: agent=dgx-track24"));
    assert!(text.contains("step=7/10 (70%)"));

    // 2. DELETE /v1/zoo/agents/<id> via --done
    let done_args = HeartbeatArgs {
        agent: Some("dgx-track24".to_string()),
        session: None,
        harness: DEFAULT_HARNESS.to_string(),
        llm: None,
        machine: None,
        hardware: None,
        backend: None,
        model: None,
        study: None,
        phase: None,
        step: None,
        metric: None,
        job: None,
        eta: None,
        ttl: 300,
        done: true,
        json: true,
    };
    let mut done_out = Vec::new();
    execute_heartbeat(&seam, done_args, false, &mut done_out)
        .await
        .unwrap();
    let done_json: Value = serde_json::from_slice(&done_out).unwrap();
    assert_eq!(done_json["deleted"], json!(true));
    assert_eq!(done_json["status"], json!("completed"));

    // 3. GET /v1/zoo/fleet (table output + query params)
    let fleet_args = FleetArgs {
        machine: Some("dgx".to_string()),
        model: None,
        phase: Some("bench".to_string()),
        json: false,
    };
    let mut fleet_out = Vec::new();
    execute_fleet(&seam, fleet_args, false, &mut fleet_out)
        .await
        .unwrap();
    let fleet_text = String::from_utf8(fleet_out).unwrap();
    assert!(fleet_text.contains("dgx-track24"));
    assert!(fleet_text.contains("68.4 tok/s"));
    assert!(fleet_text.contains("No alerts returned."));

    // 4. GET /v1/zoo/fleet --json
    let mut fleet_json_out = Vec::new();
    execute_fleet(
        &seam,
        FleetArgs {
            json: true,
            ..Default::default()
        },
        false,
        &mut fleet_json_out,
    )
    .await
    .unwrap();
    let fleet_json: Value = serde_json::from_slice(&fleet_json_out).unwrap();
    assert_eq!(fleet_json["agents"][0]["agent_id"], json!("dgx-track24"));

    // Verify recorded HTTP requests & auth headers
    let log = reqs.lock().unwrap();
    assert_eq!(log.len(), 4);
    assert_eq!(log[0].method, "POST");
    assert_eq!(log[0].target, "/v1/zoo/agents/heartbeat");
    assert_eq!(
        log[0].authorization.as_deref(),
        Some("Bearer test-bearer-token")
    );
    assert_eq!(log[0].org.as_deref(), Some("hanzo"));
    assert_eq!(log[0].body["step_current"], json!(7));
    assert_eq!(log[0].body["step_total"], json!(10));
    assert_eq!(log[0].body["machine_id"], "dgx");
    assert_eq!(log[0].body["agent_llm"], "claude-opus-4-6");

    assert_eq!(log[1].method, "DELETE");
    assert_eq!(log[1].target, "/v1/zoo/agents/dgx-track24");
    assert_eq!(
        log[1].authorization.as_deref(),
        Some("Bearer test-bearer-token")
    );

    assert_eq!(log[2].method, "GET");
    assert_eq!(log[2].target, "/v1/zoo/fleet?machine_id=dgx&phase=bench");

    assert_eq!(log[3].method, "GET");
    assert_eq!(log[3].target, "/v1/zoo/fleet");
}
