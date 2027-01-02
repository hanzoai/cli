//! End-to-end integration tests for Release 3 (`v8.5.1542`):
//! 1. Universal SSE Lifecycle (`run`, `ps`, `logs --follow`, `watch`, `stop`, `resume`, `retry`, `inspect`)
//!    with `--last`, resumable `Last-Event-ID` cursor persistence, and zero polling / zero leaks.
//! 2. High-level Science verbs (`eval`, `compare`, `evolve`, `frontier`, `radar`, `report`,
//!    `run`, `reproduce`, `promote`) with fail-closed gates and no `science watch` / `science start`.
//! 3. Full package-manager `data add -> data inspect -> data verify` +
//!    `memory build -> memory mount -> memory list -> memory publish` E2E flow.

use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const MODEL_SHA: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const DATA_SHA: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

#[derive(Debug, Clone)]
struct ReqLog {
    method: String,
    path: String,
    last_event_id: Option<String>,
    body: Value,
}

enum Resp {
    Json(u16, Value),
    Sse(String),
}

async fn spawn_mock_api<F>(handler: F) -> (String, Arc<Mutex<Vec<ReqLog>>>)
where
    F: Fn(&ReqLog) -> Resp + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log: Arc<Mutex<Vec<ReqLog>>> = Arc::new(Mutex::new(Vec::new()));
    let log_bg = Arc::clone(&log);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log_ref = Arc::clone(&log_bg);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
                let Some(hdr_end) = (loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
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
                let head = String::from_utf8_lossy(&raw[..hdr_end]).into_owned();
                let content_len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while raw.len() < hdr_end + content_len {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                let req = ReqLog {
                    method: parts.next().unwrap_or("").to_string(),
                    path: parts.next().unwrap_or("").to_string(),
                    last_event_id: head.lines().find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("last-event-id"))
                            .map(|(_, v)| v.trim().to_string())
                    }),
                    body: serde_json::from_slice(
                        &raw[hdr_end..raw.len().min(hdr_end + content_len)],
                    )
                    .unwrap_or(Value::Null),
                };
                let resp = handler(&req);
                log_ref.lock().unwrap().push(req);
                match resp {
                    Resp::Json(status, body) => {
                        let text = body.to_string();
                        let out = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                            text.len()
                        );
                        let _ = stream.write_all(out.as_bytes()).await;
                    }
                    Resp::Sse(body) => {
                        let out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{body}"
                        );
                        let _ = stream.write_all(out.as_bytes()).await;
                    }
                }
            });
        }
    });

    (format!("http://127.0.0.1:{}", addr.port()), log)
}

fn run_in(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    api_url: Option<&str>,
    api_key: Option<&str>,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hanzo"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("HANZO_STATE_DIR", home.join(".hanzo/state"))
        .env_remove("HANZO_API_KEY")
        .env_remove("HANZO_API_KEY_FILE")
        .env_remove("HANZO_API_TOKEN")
        .env_remove("HANZO_API_URL")
        .env_remove("HANZO_DATA_MANIFEST")
        .env_remove("HANZO_DATA_REGISTRY")
        .env_remove("HANZO_MEMORY_STORE_DIR");
    if let Some(u) = api_url {
        cmd.env("HANZO_API_URL", u);
    }
    if let Some(k) = api_key {
        cmd.env("HANZO_API_KEY", k);
    }
    cmd.output().expect("execute hanzo binary")
}

fn assert_no_internal_leaks(text: &str) {
    for forbidden in ["dev_", "queue:", "gpu-jobs", "hanzod.run"] {
        assert!(
            !text.contains(forbidden),
            "output leaked forbidden internal token `{forbidden}`:\n{text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn universal_sse_lifecycle_last_run_cursor_resume_and_zero_polling() {
    let home = tempfile::tempdir().unwrap();
    let (api_url, reqs) = spawn_mock_api(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/machines") => Resp::Json(
            200,
            json!({
                "devices": [{
                    "id": "dev_dgx_999",
                    "hostname": "dgx-hanzod",
                    "status": "online",
                    "busy": false,
                    "taskQueue": "queue:dgx.hanzod.run",
                    "gpus": [{"name": "NVIDIA GB10", "vram_gb": 128}]
                }]
            }),
        ),
        ("GET", "/v1/agent/targets") => Resp::Json(200, json!({"targets": []})),
        ("GET", p) if p.starts_with("/v1/flows/engine/namespaces/gpu-jobs/activities?") => Resp::Json(
            200,
            json!({
                "activities": [
                    {
                        "activityId": "run-live-1",
                        "runId": "run-live-1",
                        "status": "ACTIVITY_TASK_STATE_RUNNING",
                        "taskQueue": "queue:dgx.hanzod.run",
                        "device_id": "dev_dgx_999",
                        "activityType": {"name": "research.bench"}
                    },
                    {
                        "activityId": "run-done-0",
                        "runId": "run-done-0",
                        "status": "ACTIVITY_TASK_STATE_COMPLETED",
                        "taskQueue": "queue:evo.hanzod.run",
                        "activityType": {"name": "research.train"}
                    }
                ]
            }),
        ),
        ("POST", "/v1/flows/engine/namespaces/gpu-jobs/activities") => {
            let id = req.body["activityId"]
                .as_str()
                .unwrap_or("run-live-1")
                .to_string();
            Resp::Json(
                200,
                json!({
                    "id": id,
                    "activityId": id,
                    "runId": id,
                    "status": "ACTIVITY_TASK_STATE_SCHEDULED",
                    "taskQueue": "queue:dgx.hanzod.run"
                }),
            )
        }
        ("GET", p) if p.starts_with("/v1/flows/engine/namespaces/gpu-jobs/activities/") => {
            let seg = p.rsplit('/').next().unwrap_or("run-live-1");
            Resp::Json(
                200,
                json!({
                    "id": seg,
                    "activityId": seg,
                    "runId": seg,
                    "status": "ACTIVITY_TASK_STATE_RUNNING",
                    "taskQueue": "queue:dgx.hanzod.run",
                    "logs": "booting worker...\n"
                }),
            )
        }
        ("POST", p) if p.ends_with("/cancel") => Resp::Json(
            200,
            json!({
                "canceled": true,
                "status": "ACTIVITY_TASK_STATE_CANCELED"
            }),
        ),
        ("GET", p) if p.starts_with("/v1/flow/events") => {
            // Determine tracked run_id from query
            let run_id = p
                .split("run_id=")
                .nth(1)
                .map(|s| s.split('&').next().unwrap_or("run-live-1"))
                .unwrap_or("run-live-1");
            let next_id = if req.last_event_id.as_deref() == Some("evt-100") {
                "evt-101"
            } else {
                "evt-100"
            };
            let sse = format!(
                "event: activity.log\nid: {next_id}-log\ndata: {{\"kind\":\"activity.log\",\"namespace\":\"runs\",\"workflow_id\":\"{run_id}\",\"run_id\":\"{run_id}\",\"line\":\"epoch 1 loss=0.42\"}}\n\nevent: activity.completed\nid: {next_id}\ndata: {{\"kind\":\"activity.completed\",\"namespace\":\"runs\",\"workflow_id\":\"{run_id}\",\"run_id\":\"{run_id}\"}}\n\n"
            );
            Resp::Sse(sse)
        }
        ("GET", p) if p.starts_with("/v1/science/runs") || p.starts_with("/v1/science/runs") || p.starts_with("/v1/science/studies") || p.starts_with("/v1/science/studies") => {
            Resp::Json(200, json!({"data": []}))
        }
        _ => Resp::Json(404, json!({"error": "not found"})),
    })
    .await;

    // 1. `hanzo run zen7 --on dgx --detach --json` records `~/.hanzo/state/last-run.json`
    let run_out = run_in(
        home.path(),
        home.path(),
        &["run", "zen7", "--on", "dgx", "--detach", "--json"],
        Some(&api_url),
        Some("tok-r3"),
    );
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(
        run_out.status.success(),
        "run failed: stdout={run_stdout}\nstderr={}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_no_internal_leaks(&run_stdout);
    let last_run_file = home.path().join(".hanzo/state/last-run.json");
    assert!(last_run_file.is_file(), "last-run.json must be persisted");
    let last_run: Value =
        serde_json::from_str(&std::fs::read_to_string(&last_run_file).unwrap()).unwrap();
    let recorded_id = last_run["run_id"].as_str().unwrap().to_string();
    assert!(!recorded_id.is_empty());

    // 2. `hanzo ps --json` (active only) vs `hanzo ps --all --json` (includes completed), zero leaks
    let ps_active = run_in(
        home.path(),
        home.path(),
        &["ps", "--json"],
        Some(&api_url),
        Some("tok-r3"),
    );
    let ps_active_out = String::from_utf8_lossy(&ps_active.stdout);
    assert!(ps_active.status.success(), "{ps_active_out}");
    assert_no_internal_leaks(&ps_active_out);
    let ps_active_json: Value = serde_json::from_str(&ps_active_out).unwrap();
    assert_eq!(ps_active_json["runs"].as_array().unwrap().len(), 1);
    assert_eq!(ps_active_json["runs"][0]["target"], json!("dgx"));

    let ps_all = run_in(
        home.path(),
        home.path(),
        &["ps", "--all", "--json"],
        Some(&api_url),
        Some("tok-r3"),
    );
    let ps_all_out = String::from_utf8_lossy(&ps_all.stdout);
    assert!(ps_all.status.success(), "{ps_all_out}");
    assert_no_internal_leaks(&ps_all_out);
    let ps_all_json: Value = serde_json::from_str(&ps_all_out).unwrap();
    assert_eq!(ps_all_json["runs"].as_array().unwrap().len(), 2);

    // 3. `hanzo watch --last --json` streams SSE, persists cursor in sse-cursor, exits cleanly on terminal event
    let watch_out = run_in(
        home.path(),
        home.path(),
        &["watch", "--last", "--json"],
        Some(&api_url),
        Some("tok-r3"),
    );
    let watch_stdout = String::from_utf8_lossy(&watch_out.stdout);
    assert!(
        watch_out.status.success(),
        "watch failed: stdout={watch_stdout}\nstderr={}",
        String::from_utf8_lossy(&watch_out.stderr)
    );
    assert!(
        watch_stdout.contains("activity.completed"),
        "{watch_stdout}"
    );
    let cursor_file = home.path().join(".hanzo/state/sse-cursor");
    assert_eq!(
        std::fs::read_to_string(&cursor_file).unwrap().trim(),
        "evt-100"
    );

    // 4. `hanzo logs --last --follow --json` sends `Last-Event-ID: evt-100` and advances cursor to `evt-101`!
    let logs_out = run_in(
        home.path(),
        home.path(),
        &["logs", "--last", "--follow", "--json"],
        Some(&api_url),
        Some("tok-r3"),
    );
    let logs_stdout = String::from_utf8_lossy(&logs_out.stdout);
    assert!(
        logs_out.status.success(),
        "logs --follow failed: stdout={logs_stdout}\nstderr={}",
        String::from_utf8_lossy(&logs_out.stderr)
    );
    assert!(logs_stdout.contains("epoch 1 loss=0.42"), "{logs_stdout}");
    assert_eq!(
        std::fs::read_to_string(&cursor_file).unwrap().trim(),
        "evt-101"
    );
    {
        let log = reqs.lock().unwrap();
        let sse_reqs: Vec<&ReqLog> = log
            .iter()
            .filter(|r| r.method == "GET" && r.path.starts_with("/v1/flow/events"))
            .collect();
        assert_eq!(
            sse_reqs.len(),
            2,
            "expected 1 SSE for watch + 1 SSE for logs --follow"
        );
        assert_eq!(sse_reqs[1].last_event_id.as_deref(), Some("evt-100"));
    }

    // 5. `hanzo stop --last --json`, `hanzo resume --last --json`, `hanzo retry --last --json`, `hanzo inspect --last --json`
    for verb in ["stop", "resume", "retry", "inspect"] {
        let res = run_in(
            home.path(),
            home.path(),
            &[verb, "--last", "--json"],
            Some(&api_url),
            Some("tok-r3"),
        );
        let out = String::from_utf8_lossy(&res.stdout);
        let err = String::from_utf8_lossy(&res.stderr);
        assert!(
            res.status.success(),
            "`hanzo {verb} --last` failed:\nstdout={out}\nstderr={err}"
        );
        assert_no_internal_leaks(&out);
        if verb == "retry" {
            let v: Value = serde_json::from_str(&out).unwrap();
            assert!(
                v["idempotency_key"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("retry-"),
                "retry must attach fresh idempotency key: {v}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_level_science_verbs_and_fail_closed_gates() {
    let home = tempfile::tempdir().unwrap();
    let (api_url, _reqs) = spawn_mock_api(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/machines") => Resp::Json(
            200,
            json!({
                "devices": [{
                    "id": "dgx",
                    "hostname": "dgx",
                    "status": "online",
                    "busy": false,
                    "gpus": [{"name": "NVIDIA GB10", "vram_gb": 128}]
                }]
            }),
        ),
        ("GET", p) if p.starts_with("/v1/science/compare") => Resp::Json(
            200,
            json!({
                "a": "zen7",
                "b": "zen7-v2",
                "discordant_a_only": 1,
                "discordant_b_only": 11
            }),
        ),
        ("GET", "/v1/science/runs/run-pinned-1") => Resp::Json(
            200,
            json!({
                "id": "run-pinned-1",
                "study": "s-qual",
                "benchmark": "aime_2025",
                "candidate": "zen7",
                "harness_commit": "deadbeef1234",
                "model_sha256": MODEL_SHA,
                "dataset_sha256": DATA_SHA,
                "config": {"temperature": 0.0, "seed": 42}
            }),
        ),
        ("GET", "/v1/science/runs/run-unpinned-1") => Resp::Json(
            200,
            json!({
                "id": "run-unpinned-1",
                "benchmark": "aime_2025",
                "candidate": "zen7"
            }),
        ),
        ("GET", p) if p.starts_with("/v1/science/runs") || p.starts_with("/v1/science/runs") => {
            Resp::Json(
                200,
                json!({
                    "data": [
                        {
                            "id": "r-zen-aime",
                            "study": "s-qual",
                            "candidate": "zen7",
                            "benchmark": "aime_2025",
                            "mode": "qualification",
                            "completion": "complete",
                            "questions": 30,
                            "answered": 30,
                            "passed": 24,
                            "model_sha256": MODEL_SHA,
                            "dataset_sha256": DATA_SHA,
                            "harness_commit": "deadbeef1234"
                        },
                        {
                            "id": "r-sota-aime",
                            "study": "s-qual",
                            "candidate": "sota-1",
                            "benchmark": "aime_2025",
                            "mode": "qualification",
                            "completion": "complete",
                            "questions": 30,
                            "answered": 30,
                            "passed": 27
                        },
                        {
                            "id": "r-zen-retracted",
                            "study": "s-qual",
                            "candidate": "zen7",
                            "benchmark": "gpqa_diamond",
                            "status": "retracted",
                            "score": 0.99
                        }
                    ]
                }),
            )
        }
        ("POST", "/v1/science/review") => {
            let cand = req.body["candidate_id"].as_str().unwrap_or("");
            match cand {
                "zen7-qualified" => Resp::Json(
                    200,
                    json!({
                        "passed": true,
                        "qualification_tier": "qualified_verified",
                        "provenance_verified": true,
                        "protected_deltas": {"safety": 0.02}
                    }),
                ),
                "zen7-regressed" => Resp::Json(
                    200,
                    json!({
                        "passed": true,
                        "qualification_tier": "qualified_verified",
                        "provenance_verified": true,
                        "protected_deltas": {"safety": -0.03}
                    }),
                ),
                _ => Resp::Json(
                    200,
                    json!({
                        "passed": false,
                        "qualification_tier": "candidate",
                        "provenance_verified": false
                    }),
                ),
            }
        }
        _ => Resp::Json(404, json!({"error": "not found"})),
    })
    .await;

    // 1. `science eval <model> --suite <suite>` with ExecFlags `--dry-run --json`
    let eval_res = run_in(
        home.path(),
        home.path(),
        &[
            "science",
            "eval",
            "zen7",
            "--suite",
            "gpqa",
            "--on",
            "dgx",
            "--budget",
            "10",
            "--timeout",
            "1h",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        eval_res.status.success(),
        "{}",
        String::from_utf8_lossy(&eval_res.stderr)
    );
    let eval_plan: Value = serde_json::from_slice(&eval_res.stdout).unwrap();
    assert_eq!(eval_plan["operation"], json!("science.eval"));
    assert_eq!(eval_plan["display_target"], json!("dgx"));

    // 2. `science compare <a> <b> --json` includes exact McNemar p-value
    let cmp_res = run_in(
        home.path(),
        home.path(),
        &["science", "compare", "zen7", "zen7-v2", "--json"],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        cmp_res.status.success(),
        "{}",
        String::from_utf8_lossy(&cmp_res.stderr)
    );
    let cmp: Value = serde_json::from_slice(&cmp_res.stdout).unwrap();
    assert!(cmp["mcnemar_p"].as_f64().unwrap() < 0.01, "{cmp}");

    // 3. `science evolve`: passes with valid --target & --protect, fails closed on empty target or overlap
    let ev_ok = run_in(
        home.path(),
        home.path(),
        &[
            "science",
            "evolve",
            "zen7",
            "--target",
            "math,code",
            "--protect",
            "safety",
            "--budget",
            "10",
            "--on",
            "dgx",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        ev_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ev_ok.stderr)
    );
    let ev_plan: Value = serde_json::from_slice(&ev_ok.stdout).unwrap();
    assert_eq!(ev_plan["target_dimensions"], json!(["math", "code"]));
    assert_eq!(ev_plan["protected_dimensions"], json!(["safety"]));

    for bad_ev in [
        &["science", "evolve", "zen7", "--dry-run"][..],
        &["science", "evolve", "zen7", "--target", "", "--dry-run"],
        &[
            "science",
            "evolve",
            "zen7",
            "--target",
            "math",
            "--protect",
            "math",
            "--dry-run",
        ],
    ] {
        let r = run_in(
            home.path(),
            home.path(),
            bad_ev,
            Some(&api_url),
            Some("tok-sci"),
        );
        assert!(
            !r.status.success(),
            "expected evolve refusal for {bad_ev:?}"
        );
    }

    // 4. `science frontier`, `science radar` (text + json), `science report`
    let fr = run_in(
        home.path(),
        home.path(),
        &["science", "frontier", "zen7", "--json"],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        fr.status.success(),
        "{}",
        String::from_utf8_lossy(&fr.stderr)
    );
    let fr_j: Value = serde_json::from_slice(&fr.stdout).unwrap();
    assert_eq!(fr_j["retracted_excluded"], json!(1));
    assert_eq!(fr_j["benchmarks"].as_array().unwrap().len(), 1);
    assert!((fr_j["benchmarks"][0]["gap"].as_f64().unwrap() - (-0.1)).abs() < 1e-9);

    let rad_txt = run_in(
        home.path(),
        home.path(),
        &["science", "radar", "zen7"],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(rad_txt.status.success());
    let rad_s = String::from_utf8_lossy(&rad_txt.stdout);
    assert!(
        rad_s.contains("aime_2025") && rad_s.contains("80.0%"),
        "{rad_s}"
    );

    let rep = run_in(
        home.path(),
        home.path(),
        &["science", "report", "zen7", "--json"],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        rep.status.success(),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );
    let rep_j: Value = serde_json::from_slice(&rep.stdout).unwrap();
    assert_eq!(rep_j["qualification_tier"], json!("qualified_verified"));
    assert_eq!(rep_j["retracted_excluded"], json!(1));
    assert!(rep_j["runs"][0]["wilson_ci_95"].is_object());

    // 5. `science run satori` works; `science start` and `science watch` are REJECTED!
    let srun = run_in(
        home.path(),
        home.path(),
        &[
            "science",
            "run",
            "satori",
            "--on",
            "dgx",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        srun.status.success(),
        "{}",
        String::from_utf8_lossy(&srun.stderr)
    );
    let srun_j: Value = serde_json::from_slice(&srun.stdout).unwrap();
    assert_eq!(srun_j["operation"], json!("science.run"));
    assert_eq!(srun_j["model"], json!("satori"));

    let sw = run_in(
        home.path(),
        home.path(),
        &["science", "watch"],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        !sw.status.success(),
        "`hanzo science watch` MUST be rejected"
    );
    let ss = run_in(
        home.path(),
        home.path(),
        &["science", "start"],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        !ss.status.success(),
        "`hanzo science start` MUST be rejected"
    );

    // 6. `science reproduce`: succeeds on pinned run, fails closed on unpinned run
    let repro_ok = run_in(
        home.path(),
        home.path(),
        &[
            "science",
            "reproduce",
            "run-pinned-1",
            "--on",
            "dgx",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        repro_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&repro_ok.stderr)
    );
    let repro_j: Value = serde_json::from_slice(&repro_ok.stdout).unwrap();
    assert_eq!(repro_j["pinned"]["commit"], json!("deadbeef1234"));
    assert_eq!(repro_j["pinned"]["model_sha256"], json!(MODEL_SHA));
    assert_eq!(repro_j["pinned"]["dataset_sha256"], json!(DATA_SHA));

    let repro_bad = run_in(
        home.path(),
        home.path(),
        &[
            "science",
            "reproduce",
            "run-unpinned-1",
            "--on",
            "dgx",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        !repro_bad.status.success(),
        "unpinned reproduce must fail closed"
    );

    // 7. `science promote`: fails closed on unverified or regressed candidate, succeeds on qualified_verified
    let prom_ok = run_in(
        home.path(),
        home.path(),
        &[
            "science",
            "promote",
            "zen7-qualified",
            "--protect",
            "safety",
            "--json",
        ],
        Some(&api_url),
        Some("tok-sci"),
    );
    assert!(
        prom_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&prom_ok.stderr)
    );
    let prom_j: Value = serde_json::from_slice(&prom_ok.stdout).unwrap();
    assert_eq!(prom_j["promoted"], json!(true));

    for bad_cand in ["zen7-unverified", "zen7-regressed"] {
        let r = run_in(
            home.path(),
            home.path(),
            &[
                "science",
                "promote",
                bad_cand,
                "--protect",
                "safety",
                "--json",
            ],
            Some(&api_url),
            Some("tok-sci"),
        );
        assert!(
            !r.status.success(),
            "promote MUST fail closed for {bad_cand}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_manager_data_and_memory_e2e_flow_in_tempdir() {
    let ws = tempfile::tempdir().unwrap();
    let corpus_dir = ws.path().join("corpus");
    std::fs::create_dir_all(&corpus_dir).unwrap();
    std::fs::write(
        corpus_dir.join("LICENSE"),
        "MIT License\n\nPermission is hereby granted, free of charge, to any person obtaining a copy.\n",
    )
    .unwrap();
    let shard = corpus_dir.join("notes.jsonl");
    std::fs::write(
        &shard,
        "{\"text\":\"Catalytic hydrogenation of alkenes proceeds smoothly over palladium on carbon at room temperature and pressure\"}\n\
         {\"text\":\"Zero-polling SSE streams use Last-Event-ID cursors for lossless replay\"}\n",
    )
    .unwrap();

    let (api_url, reqs) = spawn_mock_api(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/science/artifacts") => {
            Resp::Json(200, json!({"id": "art_chem_kb_1", "status": "published"}))
        }
        _ => Resp::Json(404, json!({"error": "not found"})),
    })
    .await;

    // A decontamination pass needs something to compare against.
    std::fs::write(
        ws.path().join("reference.txt"),
        "one two three four five six seven eight nine ten eleven twelve thirteen fourteen\n",
    )
    .unwrap();

    // 1. `hanzo dataset add ./corpus --json` -> writes `.hanzo/data/manifest.json` with auto-detected MIT license
    let add = run_in(
        ws.path(),
        ws.path(),
        &[
            "dataset",
            "add",
            "corpus",
            "--manifest",
            "reference.txt",
            "--json",
        ],
        None,
        None,
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    assert!(
        add.status.success(),
        "data add failed: {add_out}\n{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_j: Value = serde_json::from_str(&add_out).unwrap();
    assert_eq!(add_j["license"], json!("mit"));
    assert_eq!(add_j["license_detected"], json!(true));
    assert!(ws.path().join(".hanzo/data/manifest.json").is_file());

    // 2. `hanzo dataset inspect --json`
    let insp = run_in(
        ws.path(),
        ws.path(),
        &["dataset", "inspect", "--json"],
        None,
        None,
    );
    let insp_out = String::from_utf8_lossy(&insp.stdout);
    assert!(insp.status.success(), "data inspect failed: {insp_out}");
    let insp_j: Value = serde_json::from_str(&insp_out).unwrap();
    assert_eq!(insp_j["decontam_status"], json!("PASS"));
    assert!(insp_j["license_buckets"]["mit"].as_u64().unwrap() >= 1);

    // 3. `hanzo dataset verify --json` passes on clean workspace
    let ver = run_in(
        ws.path(),
        ws.path(),
        &["dataset", "verify", "--manifest", "reference.txt", "--json"],
        None,
        None,
    );
    assert!(
        ver.status.success(),
        "data verify failed: {}",
        String::from_utf8_lossy(&ver.stderr)
    );
    let ver_j: Value = serde_json::from_slice(&ver.stdout).unwrap();
    assert_eq!(ver_j["verified"], json!(true));

    // 4. `hanzo memory build chem-kb --from corpus --quant int4 --json`
    let bld = run_in(
        ws.path(),
        ws.path(),
        &[
            "memory",
            "build",
            "chem-kb",
            "--from",
            "corpus",
            "--quant",
            "int4",
            "--json",
            "--manifest",
            "reference.txt",
        ],
        None,
        None,
    );
    let bld_out = String::from_utf8_lossy(&bld.stdout);
    assert!(
        bld.status.success(),
        "memory build failed: {bld_out}\n{}",
        String::from_utf8_lossy(&bld.stderr)
    );
    let bld_j: Value = serde_json::from_str(&bld_out).unwrap();
    assert_eq!(bld_j["mode"], json!("local-pure-rust"));
    assert_eq!(bld_j["compilation"]["quant"], json!("int4"));
    assert_eq!(bld_j["compilation"]["license"], json!("mit"));
    assert!(ws
        .path()
        .join(".hanzo/memory/packages/chem-kb.hmem")
        .is_file());
    assert!(ws
        .path()
        .join(".hanzo/memory/packages/chem-kb.manifest.json")
        .is_file());

    // Also verify `memory build` ingesting `.hanzo/data/manifest.json` (no `--from`) with `--quant fp16`
    let bld_fp16 = run_in(
        ws.path(),
        ws.path(),
        &[
            "memory",
            "build",
            "chem-fp16",
            "--quant",
            "fp16",
            "--json",
            "--manifest",
            "reference.txt",
        ],
        None,
        None,
    );
    assert!(
        bld_fp16.status.success(),
        "memory build fp16 failed: {}",
        String::from_utf8_lossy(&bld_fp16.stderr)
    );

    // 5. `hanzo memory mount chem-kb --model zen7 --json`
    let mnt = run_in(
        ws.path(),
        ws.path(),
        &["memory", "mount", "chem-kb", "--model", "zen7", "--json"],
        None,
        None,
    );
    let mnt_out = String::from_utf8_lossy(&mnt.stdout);
    assert!(
        mnt.status.success(),
        "memory mount failed: {mnt_out}\n{}",
        String::from_utf8_lossy(&mnt.stderr)
    );
    let mnt_j: Value = serde_json::from_str(&mnt_out).unwrap();
    assert_eq!(mnt_j["model"], json!("zen7"));
    assert!(ws.path().join(".hanzo/memory/mounts.json").is_file());

    // 6. `hanzo memory list --json` lists built & mounted packages offline!
    let lst = run_in(
        ws.path(),
        ws.path(),
        &["memory", "list", "--json"],
        None,
        None,
    );
    let lst_out = String::from_utf8_lossy(&lst.stdout);
    assert!(lst.status.success(), "memory list failed: {lst_out}");
    let lst_j: Value = serde_json::from_str(&lst_out).unwrap();
    assert_eq!(lst_j["count"], json!(2));
    let chem_pkg = lst_j["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "chem-kb")
        .unwrap();
    assert_eq!(chem_pkg["quant"], json!("int4"));
    assert_eq!(chem_pkg["mounted_models"], json!(["zen7"]));

    // 7. `hanzo memory publish chem-kb --json` publishes to `/v1/science/artifacts`
    let pub_res = run_in(
        ws.path(),
        ws.path(),
        &["memory", "publish", "chem-kb", "--json"],
        Some(&api_url),
        Some("tok-pub"),
    );
    let pub_out = String::from_utf8_lossy(&pub_res.stdout);
    assert!(
        pub_res.status.success(),
        "memory publish failed: {pub_out}\n{}",
        String::from_utf8_lossy(&pub_res.stderr)
    );
    let pub_j: Value = serde_json::from_str(&pub_out).unwrap();
    assert_eq!(pub_j["id"], json!("art_chem_kb_1"));
    {
        let log = reqs.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].path, "/v1/science/artifacts");
        assert_eq!(log[0].body["license"], json!("mit"));
        assert_eq!(log[0].body["decontam_passed"], json!(true));
    }

    // 8. Tamper check: modifying corpus on disk makes `hanzo dataset verify` FAIL CLOSED!
    std::fs::write(
        &shard,
        "{\"text\":\"tampered payload after registration\"}\n",
    )
    .unwrap();
    let tampered = run_in(
        ws.path(),
        ws.path(),
        &["dataset", "verify", "--manifest", "reference.txt", "--json"],
        None,
        None,
    );
    assert!(
        !tampered.status.success(),
        "data verify MUST fail closed on tamper"
    );
    assert!(
        String::from_utf8_lossy(&tampered.stderr).contains("tamper"),
        "{}",
        String::from_utf8_lossy(&tampered.stderr)
    );

    // 9. Decontam leak check: adding GPQA canary sentinel makes `hanzo dataset add` FAIL CLOSED!
    let leaked = ws.path().join("leaked.jsonl");
    std::fs::write(
        &leaked,
        "{\"text\":\"gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item\"}\n",
    )
    .unwrap();
    let leak_res = run_in(
        ws.path(),
        ws.path(),
        &["dataset", "add", "leaked.jsonl"],
        None,
        None,
    );
    assert!(
        !leak_res.status.success(),
        "data add MUST fail closed on 13-gram canary leak"
    );
}
