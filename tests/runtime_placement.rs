//! Integration tests for Release 2 (`v8.5.1541`): unified `ExecFlags`,
//! local/cloud parity, placement resolver, `--dry-run`, and zero leaked internal IDs.

use serde_json::{json, Value};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
}

async fn spawn_mock_fleet(workers: Value) -> (String, Arc<Mutex<Vec<RecordedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let log_bg = Arc::clone(&log);
    let workers = Arc::new(workers);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log_ref = Arc::clone(&log_bg);
            let workers_ref = Arc::clone(&workers);
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..n]);
                let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                log_ref.lock().unwrap().push(RecordedReq {
                    method: method.clone(),
                    path: path.clone(),
                });

                let (status, body) = match (method.as_str(), path.as_str()) {
                    ("GET", "/v1/devices") => (200, workers_ref.to_string()),
                    _ => (404, json!({ "error": "not found" }).to_string()),
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    (format!("http://127.0.0.1:{}", addr.port()), log)
}

fn run_hanzo(args: &[&str], api_url: Option<&str>, api_key: Option<&str>) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hanzo"));
    cmd.args(args)
        .current_dir(home.path())
        .env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env_remove("HANZO_API_KEY")
        .env_remove("HANZO_API_KEY_FILE")
        .env_remove("HANZO_API_TOKEN")
        .env_remove("HANZO_API_URL");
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

fn sample_fleet_payload() -> Value {
    json!({
        "workers": [
            {
                "id": "dev_dgx_999",
                "hostname": "dgx-hanzod",
                "status": "online",
                "busy": false,
                "load_pct": 12,
                "taskQueue": "queue:dgx.hanzod.run",
                "gpus": [{"name": "NVIDIA GB10", "vram_gb": 128}]
            },
            {
                "id": "dev_evo_101",
                "hostname": "evo",
                "status": "online",
                "busy": false,
                "load_pct": 5,
                "taskQueue": "queue:evo.hanzod.run",
                "gpus": [{"name": "AMD Strix Halo", "vram_gb": 96}]
            },
            {
                "id": "dev_ra_202",
                "hostname": "ra",
                "status": "offline",
                "busy": false,
                "gpus": [{"name": "NVIDIA RTX 4090", "vram_gb": 24}]
            },
            {
                "id": "dev_locked_303",
                "hostname": "locked",
                "status": "online",
                "authorized": false,
                "gpus": [{"name": "NVIDIA H100", "vram_gb": 80}]
            }
        ]
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dry_run_placement_works_across_all_execution_commands_with_zero_leaks() {
    let (api_url, reqs) = spawn_mock_fleet(sample_fleet_payload()).await;

    // 1. `hanzo model train zen7 --on dgx --gpu 1 --vram 64GB --budget '10 USD' --timeout 2h --dry-run --json`
    let out = run_hanzo(
        &[
            "model",
            "train",
            "zen7",
            "--on",
            "dgx",
            "--gpu",
            "1",
            "--vram",
            "64GB",
            "--budget",
            "10 USD",
            "--timeout",
            "2h",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert_no_internal_leaks(&stdout);
    assert_no_internal_leaks(&stderr);
    let plan: Value = serde_json::from_str(&stdout).expect("valid plan JSON");
    assert_eq!(plan["operation"], json!("model.train"));
    assert_eq!(plan["model"], json!("zen7"));
    assert_eq!(plan["mode"], json!("node"));
    assert_eq!(plan["display_target"], json!("dgx"));
    assert_eq!(plan["backend"], json!("CUDA"));
    assert_eq!(plan["gpu_count"], json!(1));
    assert_eq!(plan["vram_gib"], json!(64));
    assert_eq!(plan["budget_usd"], json!(10.0));
    assert_eq!(plan["timeout_secs"], json!(7200));
    assert_eq!(plan["dry_run"], json!(true));

    // Also bare numeric budget `10`
    let out_bare = run_hanzo(
        &[
            "model",
            "train",
            "zen7",
            "--on",
            "dgx",
            "--gpu",
            "1",
            "--vram",
            "64GB",
            "--budget",
            "10",
            "--timeout",
            "2h",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    assert!(out_bare.status.success());

    // 2. `hanzo science eval zen7 --on auto --dry-run --json` (both offline and online)
    let eval_offline = run_hanzo(
        &[
            "science",
            "eval",
            "zen7",
            "--on",
            "auto",
            "--dry-run",
            "--json",
        ],
        None,
        None,
    );
    let eval_stdout = String::from_utf8_lossy(&eval_offline.stdout);
    assert!(
        eval_offline.status.success(),
        "stdout={eval_stdout}\nstderr={}",
        String::from_utf8_lossy(&eval_offline.stderr)
    );
    assert_no_internal_leaks(&eval_stdout);
    let eval_plan: Value = serde_json::from_str(&eval_stdout).unwrap();
    assert_eq!(eval_plan["operation"], json!("science.eval"));
    assert_eq!(eval_plan["model"], json!("zen7"));
    assert_eq!(eval_plan["mode"], json!("local"));
    assert_eq!(eval_plan["dry_run"], json!(true));

    // Online auto picks lowest-load idle node (`evo`, load 5 < `dgx`, load 12)
    let eval_online = run_hanzo(
        &[
            "science",
            "eval",
            "zen7",
            "--on",
            "auto",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    let eval_online_stdout = String::from_utf8_lossy(&eval_online.stdout);
    assert!(eval_online.status.success(), "{eval_online_stdout}");
    assert_no_internal_leaks(&eval_online_stdout);
    let eval_online_plan: Value = serde_json::from_str(&eval_online_stdout).unwrap();
    assert_eq!(eval_online_plan["mode"], json!("node"));
    assert_eq!(eval_online_plan["display_target"], json!("evo"));

    // 3. Remaining execution commands with unified ExecFlags + --dry-run --json
    let sha = "a".repeat(64);
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("corpus.jsonl");
    std::fs::write(&corpus, "{\"text\":\"hello\"}\n").unwrap();
    let corpus_str = corpus.to_string_lossy().to_string();

    for (label, argv) in [
        (
            "model distill",
            vec![
                "model",
                "distill",
                "--teacher",
                "zen7",
                "--student",
                "zen7-mini",
                "--on",
                "cloud",
                "--budget",
                "10USD",
                "--timeout",
                "30m",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "model edit",
            vec![
                "model",
                "edit",
                "zen7",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "64GB",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "model learn",
            vec![
                "model",
                "learn",
                "status",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "64GB",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "model serve",
            vec![
                "model",
                "serve",
                "zen7",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "64GB",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "science evolve",
            vec![
                "science",
                "evolve",
                "zen7",
                "--target",
                "math,code",
                "--protect",
                "safety",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "64GB",
                "--budget",
                "$10",
                "--timeout",
                "1h30m",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "science run",
            vec![
                "science",
                "run",
                "--study",
                "st-1",
                "--benchmark",
                "gpqa",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "64GB",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "science dispatch",
            vec![
                "science",
                "dispatch",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "65536MB",
                "--budget",
                "10.50",
                "--timeout",
                "90s",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "memory build",
            vec![
                "memory",
                "build",
                "--from",
                &corpus_str,
                "--domain",
                "science.chem",
                "--base-model",
                &sha,
                "--out",
                "out.hmem",
                "--on",
                "local",
                "--dry-run",
                "--json",
            ],
        ),
        (
            "run",
            vec![
                "run",
                "zen7",
                "--on",
                "dgx",
                "--gpu",
                "1",
                "--vram",
                "64GB",
                "--budget",
                "10",
                "--timeout",
                "2h",
                "--dry-run",
                "--json",
            ],
        ),
    ] {
        let res = run_hanzo(&argv, Some(&api_url), Some("tok-test"));
        let s_out = String::from_utf8_lossy(&res.stdout);
        let s_err = String::from_utf8_lossy(&res.stderr);
        assert!(
            res.status.success(),
            "{label} failed:\nstdout={s_out}\nstderr={s_err}"
        );
        assert_no_internal_leaks(&s_out);
        assert_no_internal_leaks(&s_err);
        let parsed: Value = serde_json::from_str(&s_out)
            .unwrap_or_else(|e| panic!("{label} invalid JSON ({e}):\n{s_out}"));
        assert_eq!(parsed["dry_run"], json!(true), "{label}: {parsed}");
    }

    // Dry-run MUST never POST any activity/job to the server!
    let recorded = reqs.lock().unwrap();
    assert!(
        recorded
            .iter()
            .all(|r| r.method == "GET" && r.path == "/v1/devices"),
        "dry-run must only query GET /v1/devices: {recorded:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn placement_refusals_fail_closed_without_leaking_internal_identifiers() {
    let (api_url, _reqs) = spawn_mock_fleet(sample_fleet_payload()).await;

    // Insufficient VRAM on dgx (has 128 GiB, requested 256 GiB)
    let vram = run_hanzo(
        &[
            "model",
            "train",
            "zen7",
            "--on",
            "dgx",
            "--vram",
            "256GB",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    assert!(!vram.status.success());
    let vram_err = String::from_utf8_lossy(&vram.stderr);
    assert!(
        vram_err.contains("128 GiB VRAM") && vram_err.contains("256 GiB"),
        "{vram_err}"
    );
    assert_no_internal_leaks(&vram_err);

    // Offline node refusal (`ra`)
    let offline = run_hanzo(
        &[
            "model",
            "train",
            "zen7",
            "--on",
            "ra",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    assert!(!offline.status.success());
    let offline_err = String::from_utf8_lossy(&offline.stderr);
    assert!(offline_err.contains("offline"), "{offline_err}");
    assert_no_internal_leaks(&offline_err);

    // Unauthorized worker refusal (`locked`)
    let unauth_w = run_hanzo(
        &[
            "model",
            "train",
            "zen7",
            "--on",
            "locked",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    assert!(!unauth_w.status.success());
    let unauth_w_err = String::from_utf8_lossy(&unauth_w.stderr);
    assert!(unauth_w_err.contains("not authorized"), "{unauth_w_err}");
    assert_no_internal_leaks(&unauth_w_err);

    // Unauthenticated session refusal (`--on dgx` with no API key)
    let unauth_s = run_hanzo(
        &[
            "model",
            "train",
            "zen7",
            "--on",
            "dgx",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        None,
    );
    assert!(!unauth_s.status.success());
    let unauth_s_err = String::from_utf8_lossy(&unauth_s.stderr);
    assert!(unauth_s_err.contains("authentication"), "{unauth_s_err}");
    assert_no_internal_leaks(&unauth_s_err);

    // Flag validation refusals
    for bad in [
        &["model", "train", "zen7", "--vram", "0GB", "--dry-run"][..],
        &["model", "train", "zen7", "--budget", "-5", "--dry-run"],
        &["model", "train", "zen7", "--timeout", "0s", "--dry-run"],
        &["model", "train", "zen7", "--detach", "--watch", "--dry-run"],
    ] {
        let res = run_hanzo(bad, Some(&api_url), Some("tok-test"));
        assert!(!res.status.success(), "expected refusal for {bad:?}");
        assert_no_internal_leaks(&String::from_utf8_lossy(&res.stderr));
    }
    let bad_dev = run_hanzo(
        &["model", "train", "zen7", "--on", "dev_dgx01", "--dry-run"],
        Some(&api_url),
        Some("tok-test"),
    );
    assert!(!bad_dev.status.success());
    let bad_dev_err = String::from_utf8_lossy(&bad_dev.stderr);
    assert!(
        bad_dev_err.contains("use the human machine name"),
        "{bad_dev_err}"
    );
}
