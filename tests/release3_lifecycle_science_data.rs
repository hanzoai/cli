//! End-to-end integration tests for Release 3 (`v8.5.1542`):
//! 1. Universal SSE Lifecycle (`run`, `ps`, `logs --follow`, `watch`, `stop`, `resume`, `retry`, `inspect`)
//!    with `--last`, resumable `Last-Event-ID` cursor persistence, and zero polling / zero leaks.
//! 2. High-level Science verbs (`eval`, `compare`, `evolve`, `frontier`, `radar`, `report`,
//!    `run`, `reproduce`, `promote`) with fail-closed gates and no `science watch` / `science start`.
//! 3. Full package-manager `data add -> data inspect -> data verify` +
//!    `memory build -> memory mount -> memory list -> memory publish` E2E flow.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const MODEL_SHA: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const DATA_SHA: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

const DEVICE: &str = "dev_11111111111111111111111111111111";
const ACTIVITIES: &str = "/v1/workflow/namespaces/gpu/activities/";

fn devices() -> Resp {
    Resp::Json(
        200,
        json!({"devices": [{
            "id":DEVICE, "hostname":"dgx-hanzod", "status":"online", "busy":false, "backends":["CUDA"],
            "taskQueue":format!("gpu:{DEVICE}"), "gpus":[{"name":"NVIDIA GB10","vram_gb":128}]
        }]}),
    )
}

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
    for forbidden in ["dev_", "src_", "queue:", "gpu-jobs", "hanzod.run"] {
        assert!(
            !text.contains(forbidden),
            "output leaked forbidden internal token `{forbidden}`:\n{text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn universal_sse_lifecycle_last_run_cursor_resume_and_zero_polling() {
    let home = tempfile::tempdir().unwrap();
    let completed = json!({
        "namespace":"gpu", "execution":{"workflowId":"run-done-0","runId":"run-done-0"},
        "status":"ACTIVITY_TASK_STATE_COMPLETED", "attempt":1, "type":{"name":"research.train"},
        "taskQueue":"gpu:src_22222222222222222222222222222222"
    });
    let submitted = Mutex::new(std::collections::BTreeMap::from([(
        "run-done-0/run-done-0".to_owned(),
        completed,
    )]));
    let (api_url, reqs) = spawn_mock_api(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/devices") => devices(),
        ("GET", "/v1/workflow/namespaces/gpu-jobs/activities?pageSize=100") => {
            Resp::Json(200, json!({"nextCursor": "", "activities": []}))
        }
        ("GET", p) if p.starts_with("/v1/workflow/namespaces/gpu-jobs/activities/") => {
            Resp::Json(404, json!({"error": "activity not found", "code": 404}))
        }
        ("GET", "/v1/workflow/namespaces/gpu/activities?pageSize=100") => {
            let rows = submitted.lock().unwrap();
            Resp::Json(200, json!({"nextCursor":"", "activities":rows.values().collect::<Vec<_>>()}))
        }
        ("GET", "/v1/gpus/queue") => {
            // One history. Project the Tasks rows without a worker or a lease.
            let jobs: Vec<_> = submitted.lock().unwrap().values().map(|row| {
                let status = row["status"].as_str().unwrap().strip_prefix("ACTIVITY_TASK_STATE_").unwrap();
                let gpu = row["taskQueue"].as_str().unwrap().strip_prefix("gpu:").unwrap();
                json!({
                    "id":row["execution"]["workflowId"], "runId":row["execution"]["runId"],
                    "namespace":row["namespace"], "attempt":row["attempt"], "type":row["type"]["name"],
                    "status":status.to_ascii_lowercase(), "gpu":gpu
                })
            }).collect();
            Resp::Json(200, json!({"jobs":jobs}))
        }
        ("POST", "/v1/science/runs") => {
            let body = &req.body;
            let logical = body["run_id"].as_str().unwrap();
            let key = body["idempotency_key"].as_str().unwrap();
            let id = format!("science-{:x}", Sha256::digest(format!("hanzo\0{logical}\0{key}")));
            let mut input = json!({
                "kind":"command", "project":"default", "run_id":logical, "_dedup_key":body["dedup_key"],
                "target":DEVICE, "target_machine":DEVICE, "command":body["command"],
                "required_backend":"CUDA", "runtime_class":"kvm", "max_compute_seconds":body["timeout_seconds"],
                "when_idle_only":true, "allow_when_busy":false
            });
            if let Some(gb) = body["min_memory_gb"].as_f64() {
                input["min_memory_gb"] = json!(gb.ceil() as u64);
            }
            // Paused after submission, before Tasks readback. The reply must use the latter.
            submitted.lock().unwrap().insert(format!("{id}/{id}"), json!({
                "namespace":"gpu", "execution":{"workflowId":id,"runId":id},
                "type":{"name":"research.bench"}, "taskQueue":format!("gpu:{DEVICE}"),
                "status":"ACTIVITY_TASK_STATE_PAUSED", "attempt":1, "input":input
            }));
            Resp::Json(200, json!({
                "kind":"command", "run_id":logical, "dispatched":true, "machine":DEVICE, "factory_task_id":id,
                "factory_response":{"id":id, "runId":id, "gpu":DEVICE, "type":"research.bench", "namespace":"gpu", "status":"queued"}
            }))
        }
        ("GET", p) if p.starts_with("/v1/science/runs/") => {
            let job = p.trim_start_matches("/v1/science/runs/");
            let rows = submitted.lock().unwrap();
            let Some(row) = rows.get(&format!("{job}/{job}")) else {
                return Resp::Json(404, json!({"error":"run not found"}));
            };
            Resp::Json(200, json!({
                "run_id":row["input"]["run_id"], "job_id":row["execution"]["workflowId"],
                "kind":row["input"]["kind"], "attempt":row["attempt"], "state":"paused"
            }))
        }
        ("GET", p) if p.starts_with(ACTIVITIES) => {
            let key = p.trim_start_matches(ACTIVITIES);
            match submitted.lock().unwrap().get(key) {
                Some(row) => Resp::Json(200, row.clone()),
                None => Resp::Json(404, json!({"error": "activity not found", "code": 404})),
            }
        }
        ("POST", p) if p.starts_with(ACTIVITIES) => {
            let path = p.trim_start_matches(ACTIVITIES);
            let (key, action) = path.rsplit_once('/').unwrap();
            let mut rows = submitted.lock().unwrap();
            let row = rows.get_mut(key).unwrap();
            let (status, attempt) = match (action, row["status"].as_str()) {
                ("resume", Some("ACTIVITY_TASK_STATE_PAUSED")) => ("SCHEDULED", 1),
                ("cancel", Some("ACTIVITY_TASK_STATE_SCHEDULED")) => ("CANCELED", 1),
                ("retry", Some("ACTIVITY_TASK_STATE_CANCELED")) => ("SCHEDULED", 2),
                _ => return Resp::Json(409, json!({"code":409,"error":"activity conflict"})),
            };
            row["status"] = json!(format!("ACTIVITY_TASK_STATE_{status}"));
            row["attempt"] = json!(attempt);
            Resp::Json(200, row.clone())
        }
        ("GET", p) if p.starts_with("/v1/flow/events") => {
            let run_id = p
                .split("run_id=")
                .nth(1)
                .map(|s| s.split('&').next().unwrap())
                .unwrap();
            if let Some(row) = submitted.lock().unwrap().get_mut(&format!("{run_id}/{run_id}")) {
                row["status"] = json!("ACTIVITY_TASK_STATE_COMPLETED");
            }
            let next_id = if req.last_event_id.as_deref() == Some("evt-100") {
                "evt-101"
            } else {
                "evt-100"
            };
            let sse = format!(
                "event: activity.log\nid: {next_id}-log\ndata: {{\"kind\":\"activity.log\",\"namespace\":\"gpu\",\"workflow_id\":\"{run_id}\",\"run_id\":\"{run_id}\",\"line\":\"epoch 1 loss=0.42\"}}\n\nevent: activity.completed\nid: {next_id}\ndata: {{\"kind\":\"activity.completed\",\"namespace\":\"gpu\",\"workflow_id\":\"{run_id}\",\"run_id\":\"{run_id}\"}}\n\n"
            );
            Resp::Sse(sse)
        }
        ("GET", p) if p.starts_with("/v1/science/runs") || p.starts_with("/v1/research/runs") || p.starts_with("/v1/science/studies") || p.starts_with("/v1/research/studies") => {
            Resp::Json(200, json!({"total": 0, "data": []}))
        }
        _ => Resp::Json(404, json!({"error": "not found"})),
    })
    .await;

    // 1. The saved lookup retains the specific Tasks execution and selected org.
    let home = home.path();
    let cli = |args: &[&str]| {
        let args = [&["--as", "hanzo"][..], args].concat();
        run_in(home, home, &args, Some(&api_url), Some("tok-r3"))
    };
    let run_out = cli(&["run", "zen7", "--on", "dgx", "--detach", "--json"]);
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(run_out.status.success(), "{run_stderr}");
    assert_no_internal_leaks(&run_stdout);
    let bytes = std::fs::read(home.join(".hanzo/state/last-run.json")).unwrap();
    let last_run: Value = serde_json::from_slice(&bytes).unwrap();
    let recorded_id = last_run["run_id"].as_str().unwrap().to_string();
    let receipt: Value = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(receipt["run_id"], recorded_id);
    assert_eq!(receipt["display_target"], "dgx");
    assert_eq!(receipt["status"], "ACTIVITY_TASK_STATE_PAUSED");
    assert_eq!(receipt["details"]["attempt"], 1);
    let path = format!("{ACTIVITIES}{recorded_id}/{recorded_id}");
    {
        let log = reqs.lock().unwrap();
        let post = log.iter().find(|r| r.method == "POST").unwrap();
        assert_eq!(post.path, "/v1/science/runs");
        let body = &post.body;
        assert_eq!(body["dispatch"], true);
        assert_eq!(body["kind"], "command");
        assert_eq!(body["activity_type"], "research.bench");
        assert_eq!(body["target"], DEVICE);
        assert_eq!(body["command"], "hanzo run --on local zen7");
        let logical = body["run_id"].as_str().unwrap();
        assert_eq!(body["idempotency_key"], format!("req-{logical}"));
        assert_ne!(logical, recorded_id);
        assert!(recorded_id.starts_with("science-"));
        let scope = format!("/v1/science/runs/{recorded_id}");
        let reads = &log[log.len() - 2..];
        assert!(reads.iter().all(|r| r.method == "GET"));
        assert_eq!([&reads[0].path, &reads[1].path], [&path, &scope]);
    }
    assert_eq!(last_run["namespace"], "gpu");
    assert_eq!(last_run["origin"], "workflow");
    assert_eq!(last_run["org"], "hanzo");
    assert_eq!(last_run["execution_run_id"], recorded_id);

    // 2. `hanzo ps --json` (active only) vs `hanzo ps --all --json` (includes completed), zero leaks
    let before_ps = reqs.lock().unwrap().len();
    let ps_active = cli(&["ps", "--json"]);
    let ps_active_out = String::from_utf8_lossy(&ps_active.stdout);
    assert!(ps_active.status.success(), "{ps_active_out}");
    assert_no_internal_leaks(&ps_active_out);
    let ps_active_json: Value = serde_json::from_str(&ps_active_out).unwrap();
    assert_eq!(ps_active_json["remote"], "complete");
    assert_eq!(ps_active_json["runs"].as_array().unwrap().len(), 1);
    assert_eq!(ps_active_json["runs"][0]["id"], recorded_id);
    assert_eq!(ps_active_json["runs"][0]["run_id"], recorded_id);
    assert_eq!(ps_active_json["runs"][0]["namespace"], "gpu");
    assert_eq!(ps_active_json["runs"][0]["status"], "Paused");
    assert!(ps_active_json["runs"][0].get("target").is_none());
    assert_eq!(reqs.lock().unwrap().len(), before_ps + 1);

    let ps_all = cli(&["ps", "--all", "--json"]);
    let ps_all_out = String::from_utf8_lossy(&ps_all.stdout);
    assert!(ps_all.status.success(), "{ps_all_out}");
    assert_no_internal_leaks(&ps_all_out);
    let ps_all_json: Value = serde_json::from_str(&ps_all_out).unwrap();
    let all = ps_all_json["runs"].as_array().unwrap();
    assert_eq!(all.len(), 2);
    assert!(all
        .iter()
        .any(|row| row["id"] == "run-done-0" && row["status"] == "Completed"));
    {
        let log = reqs.lock().unwrap();
        let reads = &log[before_ps..];
        assert_eq!(reads.len(), 2, "one Cloud queue read per ps invocation");
        assert!(reads
            .iter()
            .all(|r| r.method == "GET" && r.path == "/v1/gpus/queue"));
    }

    // 3. Control one execution. Only retry may advance the attempt.
    for (verb, expected, attempt) in [
        ("resume", "SCHEDULED", 1),
        ("stop", "CANCELED", 1),
        ("resume", "", 1),
        ("retry", "SCHEDULED", 2),
        ("inspect", "SCHEDULED", 2),
    ] {
        let res = cli(&[verb, "--last", "--json"]);
        let out = String::from_utf8_lossy(&res.stdout);
        let err = String::from_utf8_lossy(&res.stderr);
        assert_no_internal_leaks(&out);
        if expected.is_empty() {
            assert!(
                !res.status.success() && err.contains("ineligible for resume"),
                "{err}"
            );
            continue;
        }
        assert!(res.status.success(), "{verb}: {err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let row = if verb == "inspect" { &v["data"] } else { &v };
        assert_eq!(row["activityId"], recorded_id);
        assert_eq!(row["runId"], recorded_id);
        assert_eq!(row["attempt"], attempt);
        assert_eq!(row["status"], format!("ACTIVITY_TASK_STATE_{expected}"));
    }
    {
        let log = reqs.lock().unwrap();
        let posts: Vec<_> = log
            .iter()
            .filter(|r| r.method == "POST")
            .map(|r| r.path.clone())
            .collect();
        assert_eq!(
            posts,
            [
                "/v1/science/runs".to_owned(),
                format!("{path}/resume"),
                format!("{path}/cancel"),
                format!("{path}/retry")
            ]
        );
    }

    // 4. A watch follows the exact execution and retains its SSE cursor.
    let watch_out = cli(&["watch", "--last", "--json"]);
    let watch_stdout = String::from_utf8_lossy(&watch_out.stdout);
    assert!(
        watch_out.status.success(),
        "{}",
        String::from_utf8_lossy(&watch_out.stderr)
    );
    assert!(
        watch_stdout.contains("activity.completed"),
        "{watch_stdout}"
    );
    let cursor = || std::fs::read_to_string(home.join(".hanzo/state/sse-cursor")).unwrap();
    assert_eq!(cursor().trim(), "evt-100");

    // 5. The execution is already terminal. Exact logs use the Tasks snapshot
    // and must not consume the generic watch cursor or open a second stream.
    let before_logs = reqs.lock().unwrap().len();
    let logs_out = cli(&["logs", "--last", "--follow", "--json"]);
    let logs_stdout = String::from_utf8_lossy(&logs_out.stdout);
    assert!(
        logs_out.status.success(),
        "logs --follow failed: stdout={logs_stdout}\nstderr={}",
        String::from_utf8_lossy(&logs_out.stderr)
    );
    let snapshot: Value = serde_json::from_str(&logs_stdout).unwrap();
    assert_eq!(snapshot["namespace"], "gpu");
    assert_eq!(snapshot["execution"]["workflowId"], recorded_id);
    assert_eq!(snapshot["execution"]["runId"], recorded_id);
    assert_eq!(snapshot["status"], "ACTIVITY_TASK_STATE_COMPLETED");
    assert_no_internal_leaks(&logs_stdout);
    {
        let requests = reqs.lock().unwrap();
        let reads = &requests[before_logs..];
        assert!(reads.iter().any(|r| r.method == "GET" && r.path == path));
        assert!(!reads.iter().any(|r| r.path.contains("/events")));
    }
    assert_eq!(cursor().trim(), "evt-100");

    // Only a subsequent generic watch resumes from its own Last-Event-ID.
    let resumed = cli(&["watch", "--last", "--json"]);
    assert!(resumed.status.success());
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("epoch 1 loss=0.42"));
    assert_eq!(cursor().trim(), "evt-101");
    {
        let log = reqs.lock().unwrap();
        let sse_reqs: Vec<&ReqLog> = log
            .iter()
            .filter(|r| r.method == "GET" && r.path.starts_with("/v1/flow/events"))
            .collect();
        assert_eq!(sse_reqs.len(), 2, "only generic watches use the Flow SSE");
        assert_eq!(sse_reqs[1].last_event_id.as_deref(), Some("evt-100"));
        assert!(sse_reqs.iter().all(|r| r.path.ends_with(&recorded_id)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_level_science_verbs_and_fail_closed_gates() {
    let home = tempfile::tempdir().unwrap();
    let (api_url, reqs) = spawn_mock_api(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/devices") => devices(),
        ("GET", p) if p.starts_with("/v1/research/runs") || p.starts_with("/v1/science/runs") => {
            let id = p
                .split_once('?')
                .and_then(|(_, q)| q.split('&').find_map(|pair| pair.strip_prefix("id=")));
            if id == Some("run-pinned-1") {
                return Resp::Json(
                    200,
                    json!({"total": 1, "data": [{
                        "project": "default", "canonical": true,
                        "id": "run-pinned-1",
                        "study": "s-qual",
                        "benchmark": "aime_2025",
                        "candidate": "zen7",
                        "commit": "deadbeef1234deadbeef1234deadbeef1234aaaa",
                        "checkpoint_sha256": MODEL_SHA,
                        "dataset_sha256": DATA_SHA,
                        "config": {"temperature": 0.0, "seed": 42}
                    }]}),
                );
            }
            if id == Some("run-unpinned-1") {
                return Resp::Json(
                    200,
                    json!({"total": 1, "data": [{
                        "project": "default", "canonical": true,
                        "id": "run-unpinned-1",
                        "benchmark": "aime_2025",
                        "candidate": "zen7"
                    }]}),
                );
            }
            Resp::Json(
                200,
                json!({
                    "total": 3,
                    "data": [
                        {
                            "id": "r-zen-aime",
                            "project": "default",
                            "study": "s-qual",
                            "candidate": "zen7",
                            "benchmark": "aime_2025",
                            "mode": "qualification",
                            "completion": "complete",
                            "ended": "2000-01-01T00:00:00Z",
                            "questions": 30,
                            "answered": 30,
                            "passed": 24,
                            "model_sha256": MODEL_SHA,
                            "dataset_sha256": DATA_SHA,
                            "harness_commit": "deadbeef1234"
                        },
                        {
                            "id": "r-sota-aime",
                            "project": "default",
                            "study": "s-qual",
                            "candidate": "sota-1",
                            "benchmark": "aime_2025",
                            "mode": "qualification",
                            "completion": "complete",
                            "ended": "2000-01-01T00:00:00Z",
                            "questions": 30,
                            "answered": 30,
                            "passed": 27
                        },
                        {
                            "id": "r-zen-retracted",
                            "project": "default",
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
        _ => Resp::Json(404, json!({"error": "not found"})),
    })
    .await;

    let cli = |args: &[&str]| {
        run_in(
            home.path(),
            home.path(),
            args,
            Some(&api_url),
            Some("tok-sci"),
        )
    };

    // 1. `science eval <model> --suite <suite>` with ExecFlags `--dry-run --json`
    let eval_res = cli(&[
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
    ]);
    assert!(
        eval_res.status.success(),
        "{}",
        String::from_utf8_lossy(&eval_res.stderr)
    );
    let eval_plan: Value = serde_json::from_slice(&eval_res.stdout).unwrap();
    assert_eq!(eval_plan["operation"], json!("science.eval"));
    assert_eq!(eval_plan["display_target"], json!("dgx"));

    // 2. `science compare <a> <b> --json` withholds tests without an exact paired item set
    let cmp_res = cli(&["science", "compare", "zen7", "zen7-v2", "--json"]);
    assert!(
        cmp_res.status.success(),
        "{}",
        String::from_utf8_lossy(&cmp_res.stderr)
    );
    let cmp: Value = serde_json::from_slice(&cmp_res.stdout).unwrap();
    assert_eq!(cmp["comparable"], false);
    assert!(cmp["mcnemar_p"].is_null());
    assert_eq!(cmp["b"]["found"], false);

    // 3. `science evolve`: passes with valid --target & --protect, fails closed on empty target or overlap
    let ev_ok = cli(&[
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
    ]);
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
        let r = cli(bad_ev);
        assert!(
            !r.status.success(),
            "expected evolve refusal for {bad_ev:?}"
        );
    }

    // 4. `science frontier`, `science radar` (text + json), `science report`
    let fr = cli(&["science", "frontier", "zen7", "--json"]);
    assert!(
        fr.status.success(),
        "{}",
        String::from_utf8_lossy(&fr.stderr)
    );
    let fr_j: Value = serde_json::from_slice(&fr.stdout).unwrap();
    assert_eq!(fr_j["retracted_excluded"], json!(1));
    assert!(fr_j["benchmarks"].as_array().unwrap().is_empty());
    assert_eq!(fr_j["withheld"], 2);
    assert_eq!(fr_j["diagnostic_only"], true);

    let rad_txt = cli(&["science", "radar", "zen7"]);
    assert!(rad_txt.status.success());
    let rad_s = String::from_utf8_lossy(&rad_txt.stdout);
    assert!(
        rad_s.contains("aime_2025") && rad_s.contains("80.0%"),
        "{rad_s}"
    );

    let rep = cli(&["science", "report", "zen7", "--json"]);
    assert!(
        rep.status.success(),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );
    let rep_j: Value = serde_json::from_slice(&rep.stdout).unwrap();
    assert_eq!(rep_j["qualification_tier"], json!("unverified"));
    assert_eq!(rep_j["provenance_verified"], false);
    assert_eq!(rep_j["diagnostic_only"], true);
    assert_eq!(rep_j["retracted_excluded"], json!(1));
    assert!(rep_j["runs"][0]["wilson_ci_95"].is_object());

    // 5. `science run satori` works; `science start` and `science watch` are REJECTED!
    let srun = cli(&[
        "science",
        "run",
        "satori",
        "--on",
        "dgx",
        "--dry-run",
        "--json",
    ]);
    assert!(
        srun.status.success(),
        "{}",
        String::from_utf8_lossy(&srun.stderr)
    );
    let srun_j: Value = serde_json::from_slice(&srun.stdout).unwrap();
    assert_eq!(srun_j["operation"], json!("science.run"));
    assert_eq!(srun_j["model"], json!("satori"));

    let sw = cli(&["science", "watch"]);
    assert!(
        !sw.status.success(),
        "`hanzo science watch` MUST be rejected"
    );
    let ss = cli(&["science", "start"]);
    assert!(
        !ss.status.success(),
        "`hanzo science start` MUST be rejected"
    );

    // 6. `science reproduce`: succeeds on pinned run, fails closed on unpinned run
    let repro_ok = cli(&[
        "science",
        "reproduce",
        "run-pinned-1",
        "--on",
        "dgx",
        "--dry-run",
        "--json",
    ]);
    assert!(
        repro_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&repro_ok.stderr)
    );
    let repro_j: Value = serde_json::from_slice(&repro_ok.stdout).unwrap();
    assert_eq!(repro_j["status"], "metadata_only");
    assert_eq!(repro_j["dispatch_supported"], false);
    assert_eq!(
        repro_j["pinned"]["commit"],
        "deadbeef1234deadbeef1234deadbeef1234aaaa"
    );
    assert_eq!(repro_j["pinned"]["model_sha256"], json!(MODEL_SHA));
    assert_eq!(repro_j["pinned"]["dataset_sha256"], json!(DATA_SHA));

    let repro_bad = cli(&[
        "science",
        "reproduce",
        "run-unpinned-1",
        "--on",
        "dgx",
        "--dry-run",
        "--json",
    ]);
    assert!(
        !repro_bad.status.success(),
        "unpinned reproduce must fail closed"
    );

    // Require server-side protection before any candidate mutation.
    for bad_cand in ["zen7-qualified", "zen7-unverified", "zen7-regressed"] {
        let r = cli(&[
            "science",
            "promote",
            bad_cand,
            "--study",
            "s-qual",
            "--benchmarks",
            "aime_2025",
            "--protect",
            "safety",
            "--json",
        ]);
        assert!(
            !r.status.success(),
            "promote MUST fail closed for {bad_cand}"
        );
    }
    assert!(!reqs
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.path == "/v1/science/review"));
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
        "{\"text\":\"Catalytic hydrogenation of alkenes proceeds smoothly over palladium on carbon\"}\n\
         {\"text\":\"Zero-polling SSE streams use Last-Event-ID cursors for lossless replay\"}\n",
    )
    .unwrap();

    let (api_url, reqs) = spawn_mock_api(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/research/artifacts") => {
            Resp::Json(200, json!({"id": "art_chem_kb_1", "status": "published"}))
        }
        _ => Resp::Json(404, json!({"error": "not found"})),
    })
    .await;

    // 1. `hanzo data add ./corpus --json` -> writes `.hanzo/data/manifest.json` with auto-detected MIT license
    let add = run_in(
        ws.path(),
        ws.path(),
        &["data", "add", "corpus", "--json"],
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

    // 2. `hanzo data inspect --json`
    let insp = run_in(
        ws.path(),
        ws.path(),
        &["data", "inspect", "--json"],
        None,
        None,
    );
    let insp_out = String::from_utf8_lossy(&insp.stdout);
    assert!(insp.status.success(), "data inspect failed: {insp_out}");
    let insp_j: Value = serde_json::from_str(&insp_out).unwrap();
    assert_eq!(insp_j["decontam_status"], json!("PASS"));
    assert!(insp_j["license_buckets"]["mit"].as_u64().unwrap() >= 1);

    // 3. `hanzo data verify --json` passes on clean workspace
    let ver = run_in(
        ws.path(),
        ws.path(),
        &["data", "verify", "--json"],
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
            "memory", "build", "chem-kb", "--from", "corpus", "--quant", "int4", "--json",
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
        &["memory", "build", "chem-fp16", "--quant", "fp16", "--json"],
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

    // 7. `hanzo memory publish chem-kb --json` publishes to `/v1/research/artifacts`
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
        assert_eq!(log[0].path, "/v1/research/artifacts");
        assert_eq!(log[0].body["license"], json!("mit"));
        assert_eq!(log[0].body["decontam_passed"], json!(true));
    }

    // 8. Tamper check: modifying corpus on disk makes `hanzo data verify` FAIL CLOSED!
    std::fs::write(
        &shard,
        "{\"text\":\"tampered payload after registration\"}\n",
    )
    .unwrap();
    let tampered = run_in(
        ws.path(),
        ws.path(),
        &["data", "verify", "--json"],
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

    // 9. Decontam leak check: adding GPQA canary sentinel makes `hanzo data add` FAIL CLOSED!
    let leaked = ws.path().join("leaked.jsonl");
    std::fs::write(
        &leaked,
        "{\"text\":\"gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item\"}\n",
    )
    .unwrap();
    let leak_res = run_in(
        ws.path(),
        ws.path(),
        &["data", "add", "leaked.jsonl"],
        None,
        None,
    );
    assert!(
        !leak_res.status.success(),
        "data add MUST fail closed on 13-gram canary leak"
    );
}
