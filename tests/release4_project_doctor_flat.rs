//! Integration tests for Release 4 (`v8.5.1543`):
//! 1. Flat orthogonal top-level `hanzo git`, `hanzo ci`, `hanzo cd` (and rejection of nested `factory git` / `factory ci`)
//! 2. `hanzo init`, `hanzo.toml` upward discovery, default inheritance, CLI override precedence, and `ReproducibilityPin`
//! 3. `hanzo doctor --json` and `hanzo doctor --fix --json` across all 8 domains in a hermetic `HOME`

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..n]);
                let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let (status, body) = match (method, path) {
                    ("GET", "/v1/devices") => (
                        200,
                        json!({
                            "devices": [
                                {
                                    "id": "dev_dgx_999",
                                    "hostname": "dgx",
                                    "status": "online",
                                    "busy": false,
                                    "load_pct": 20,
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
                                }
                            ]
                        })
                        .to_string(),
                    ),
                    ("GET", "/v1/flow/status") => (200, json!({"status": "ok"}).to_string()),
                    ("GET", "/v1/research/runs") => (200, json!({"data": []}).to_string()),
                    ("GET", "/v1/billing/balance") => {
                        (401, json!({"error": "unauthorized"}).to_string())
                    }
                    _ => (404, json!({"error": "not found"}).to_string()),
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    format!("http://127.0.0.1:{}", addr.port())
}

fn run_hanzo_in(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    api_url: Option<&str>,
    api_key: Option<&str>,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hanzo"));
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env_remove("HANZO_STATE_DIR")
        .env_remove("HANZO_API_KEY")
        .env_remove("HANZO_API_KEY_FILE")
        .env_remove("HANZO_API_TOKEN")
        .env_remove("HANZO_API_URL")
        .env_remove("HANZO_ENGINE_URL")
        .env("HANZO_TELEMETRY", "0");
    if let Some(u) = api_url {
        cmd.env("HANZO_API_URL", u);
    }
    if let Some(k) = api_key {
        cmd.env("HANZO_API_KEY", k);
    }
    cmd.output().expect("execute hanzo binary")
}

#[test]
fn flat_git_ci_cd_top_level_commands_exist_and_nested_factory_git_ci_are_rejected() {
    let home = tempfile::tempdir().unwrap();

    // `hanzo --help` lists git, ci, cd at top level
    let root_help = run_hanzo_in(home.path(), home.path(), &["--help"], None, None);
    assert!(root_help.status.success());
    let root_text = String::from_utf8_lossy(&root_help.stdout);
    for cmd in ["git", "ci", "cd", "factory"] {
        assert!(
            root_text.contains(cmd),
            "root help missing `{cmd}`:\n{root_text}"
        );
    }

    // `hanzo git --help` exposes repos, keys, workflows, runners, pulls
    let git_help = run_hanzo_in(home.path(), home.path(), &["git", "--help"], None, None);
    assert!(git_help.status.success());
    let git_text = String::from_utf8_lossy(&git_help.stdout);
    for sub in ["repos", "keys", "workflows", "runners", "pools"] {
        assert!(
            git_text.contains(sub),
            "git help missing `{sub}`:\n{git_text}"
        );
    }

    // `hanzo ci --help` exposes runs, status, build, cancel, rerun, runners, pools, workflows
    let ci_help = run_hanzo_in(home.path(), home.path(), &["ci", "--help"], None, None);
    assert!(ci_help.status.success());
    let ci_text = String::from_utf8_lossy(&ci_help.stdout);
    for sub in [
        "runs",
        "status",
        "build",
        "cancel",
        "rerun",
        "runners",
        "pools",
        "workflows",
    ] {
        assert!(ci_text.contains(sub), "ci help missing `{sub}`:\n{ci_text}");
    }

    // `hanzo cd --help` exposes applications, clusters, health, live, projects, release, pin, checksums
    let cd_help = run_hanzo_in(home.path(), home.path(), &["cd", "--help"], None, None);
    assert!(cd_help.status.success());
    let cd_text = String::from_utf8_lossy(&cd_help.stdout);
    for sub in [
        "applications",
        "clusters",
        "health",
        "live",
        "projects",
        "release",
        "pin",
        "checksums",
    ] {
        assert!(cd_text.contains(sub), "cd help missing `{sub}`:\n{cd_text}");
    }

    // Nested `hanzo factory git` and `hanzo factory ci` MUST be rejected (strict one-way!)
    for forbidden in [
        &["factory", "git", "--help"][..],
        &["factory", "git", "repos", "list"][..],
        &["factory", "ci", "--help"][..],
        &["factory", "ci", "runs"][..],
    ] {
        let out = run_hanzo_in(home.path(), home.path(), forbidden, None, None);
        assert!(
            !out.status.success(),
            "nested command `{forbidden:?}` must be rejected, got stdout:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // `hanzo factory --help` keeps status/runs/build/cancel/rerun and does NOT list git or ci
    let factory_help = run_hanzo_in(home.path(), home.path(), &["factory", "--help"], None, None);
    assert!(factory_help.status.success());
    let factory_text = String::from_utf8_lossy(&factory_help.stdout);
    for keep in ["status", "runs", "cancel", "rerun", "build"] {
        assert!(factory_text.contains(keep), "factory help missing `{keep}`");
    }
    for line in factory_text.lines() {
        let first = line.split_whitespace().next();
        assert_ne!(
            first,
            Some("git"),
            "factory help must not list `git`:\n{factory_text}"
        );
        assert_ne!(
            first,
            Some("ci"),
            "factory help must not list `ci`:\n{factory_text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanzo_init_and_toml_upward_discovery_inheritance_override_and_reproducibility_pin() {
    let api_url = spawn_mock_api().await;
    let home = tempfile::tempdir().unwrap();
    let project_root = home.path().join("zen7-lab");
    std::fs::create_dir_all(&project_root).unwrap();

    // 1. `hanzo init` scaffolds `hanzo.toml` in cwd
    let init_ok = run_hanzo_in(&project_root, home.path(), &["init"], None, None);
    assert!(
        init_ok.status.success(),
        "hanzo init failed: {}",
        String::from_utf8_lossy(&init_ok.stderr)
    );
    let toml_path = project_root.join("hanzo.toml");
    assert!(toml_path.is_file(), "hanzo.toml must be created in cwd");
    let scaffolded = std::fs::read_to_string(&toml_path).unwrap();
    assert!(scaffolded.contains("name = \"zen7-lab\""), "{scaffolded}");

    // 2. Second `hanzo init` without `--force` refuses overwrite
    let init_dup = run_hanzo_in(&project_root, home.path(), &["init"], None, None);
    assert!(
        !init_dup.status.success(),
        "must refuse overwrite without --force"
    );
    assert!(
        String::from_utf8_lossy(&init_dup.stderr).contains("--force"),
        "{}",
        String::from_utf8_lossy(&init_dup.stderr)
    );

    // 3. `hanzo init --force` overwrites cleanly
    let init_force = run_hanzo_in(&project_root, home.path(), &["init", "--force"], None, None);
    assert!(init_force.status.success());

    // Write custom `hanzo.toml` matching the exact Release 4 schema
    std::fs::write(
        &toml_path,
        r#"
[project]
name = "zen7"
org = "hanzo"

[model]
name = "zen7"
source = "huggingface"
revision = "rev-2026-q4"

[compute]
target = "auto"
prefer = ["dgx", "evo", "local"]
vram = "64GB"

[science]
ledger = true
benchmarks = ["gpqa", "aime", "swe-bench"]
protect = ["reasoning", "coding", "language"]

[learning]
memory = true
decontamination = true
licenses = ["Apache-2.0", "MIT"]

[budget]
max_usd = 100
"#,
    )
    .unwrap();

    let nested = project_root.join("experiments").join("math").join("run01");
    std::fs::create_dir_all(&nested).unwrap();
    let dataset = nested.join("corpus.jsonl");
    std::fs::write(&dataset, "{\"prompt\":\"2+2\",\"answer\":\"4\"}\n").unwrap();

    // 4. `hanzo model train --dry-run --json` from nested subdir inherits ALL defaults + ReproducibilityPin
    //    Notice `prefer = ["dgx", "evo", "local"]` selects `dgx` even though `evo` has lower load!
    let train_out = run_hanzo_in(
        &nested,
        home.path(),
        &[
            "model",
            "train",
            "--from",
            dataset.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    let train_stdout = String::from_utf8_lossy(&train_out.stdout);
    let train_stderr = String::from_utf8_lossy(&train_out.stderr);
    assert!(
        train_out.status.success(),
        "train dry-run failed:\nstdout={train_stdout}\nstderr={train_stderr}"
    );
    let train_plan: Value = serde_json::from_str(&train_stdout).expect("valid train JSON");
    assert_eq!(train_plan["model"], json!("zen7"));
    assert_eq!(train_plan["project"], json!("zen7"));
    assert_eq!(train_plan["mode"], json!("node"));
    assert_eq!(train_plan["display_target"], json!("dgx"));
    assert_eq!(train_plan["vram_gib"], json!(64));
    assert_eq!(train_plan["budget_usd"], json!(100.0));
    let pin = &train_plan["reproducibility"];
    assert!(pin.is_object(), "reproducibility pin missing: {train_plan}");
    let sha_train = pin["config_sha256"].as_str().expect("config_sha256");
    assert_eq!(sha_train.len(), 64);
    assert_eq!(pin["model"], json!("zen7"));
    assert_eq!(pin["model_revision"], json!("rev-2026-q4"));
    assert_eq!(pin["dataset_sha256"].as_str().map(str::len), Some(64));
    assert_eq!(pin["cli_version"], json!(env!("CARGO_PKG_VERSION")));
    assert!(pin["harness_version"].as_str().is_some());

    // 5. `hanzo science eval --dry-run --json` from nested subdir inherits model, suite, benchmarks, vram, budget, pin
    let eval_out = run_hanzo_in(
        &nested,
        home.path(),
        &["science", "eval", "--dry-run", "--json"],
        Some(&api_url),
        Some("tok-test"),
    );
    let eval_stdout = String::from_utf8_lossy(&eval_out.stdout);
    assert!(
        eval_out.status.success(),
        "eval dry-run failed: {}",
        String::from_utf8_lossy(&eval_out.stderr)
    );
    let eval_plan: Value = serde_json::from_str(&eval_stdout).expect("valid eval JSON");
    assert_eq!(eval_plan["model"], json!("zen7"));
    assert_eq!(eval_plan["project"], json!("zen7"));
    assert_eq!(eval_plan["display_target"], json!("dgx"));
    assert_eq!(eval_plan["vram_gib"], json!(64));
    assert_eq!(eval_plan["budget_usd"], json!(100.0));
    assert_eq!(eval_plan["suite"], json!("gpqa,aime,swe-bench"));
    assert_eq!(
        eval_plan["benchmarks"],
        json!(["gpqa", "aime", "swe-bench"])
    );
    assert_eq!(
        eval_plan["reproducibility"]["config_sha256"],
        json!(sha_train)
    );

    // 6. `hanzo science evolve --target math --dry-run --json` inherits model, protect, vram, budget, pin
    let evolve_out = run_hanzo_in(
        &nested,
        home.path(),
        &[
            "science",
            "evolve",
            "--target",
            "math",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    let evolve_stdout = String::from_utf8_lossy(&evolve_out.stdout);
    assert!(
        evolve_out.status.success(),
        "evolve dry-run failed: {}",
        String::from_utf8_lossy(&evolve_out.stderr)
    );
    let evolve_plan: Value = serde_json::from_str(&evolve_stdout).expect("valid evolve JSON");
    assert_eq!(evolve_plan["model"], json!("zen7"));
    assert_eq!(evolve_plan["project"], json!("zen7"));
    assert_eq!(evolve_plan["display_target"], json!("dgx"));
    assert_eq!(evolve_plan["target_dimensions"], json!(["math"]));
    assert_eq!(
        evolve_plan["protected_dimensions"],
        json!(["reasoning", "coding", "language"])
    );
    assert_eq!(
        evolve_plan["reproducibility"]["config_sha256"],
        json!(sha_train)
    );

    // 7. CLI flags ALWAYS win over `hanzo.toml` defaults
    let override_out = run_hanzo_in(
        &nested,
        home.path(),
        &[
            "model",
            "train",
            "zen7-override",
            "--project",
            "custom-proj",
            "--on",
            "evo",
            "--vram",
            "32GB",
            "--budget",
            "25 USD",
            "--dry-run",
            "--json",
        ],
        Some(&api_url),
        Some("tok-test"),
    );
    let override_stdout = String::from_utf8_lossy(&override_out.stdout);
    assert!(override_out.status.success(), "{override_stdout}");
    let ov: Value = serde_json::from_str(&override_stdout).unwrap();
    assert_eq!(ov["model"], json!("zen7-override"));
    assert_eq!(ov["project"], json!("custom-proj"));
    assert_eq!(ov["display_target"], json!("evo"));
    assert_eq!(ov["vram_gib"], json!(32));
    assert_eq!(ov["budget_usd"], json!(25.0));
    assert_eq!(ov["reproducibility"]["model"], json!("zen7-override"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanzo_doctor_json_and_fix_covers_all_8_domains_and_repairs_safe_local_issues_only() {
    let api_url = spawn_mock_api().await;
    let home = tempfile::tempdir().unwrap();
    let hanzo_dir = home.path().join(".hanzo");
    std::fs::create_dir_all(&hanzo_dir).unwrap();

    // Seed a permissive 0644 credential file (missing ~/.hanzo/state dir initially)
    let cred_path = hanzo_dir.join("credentials");
    std::fs::write(&cred_path, "{}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    // 1. `hanzo doctor --json` detects all 8 domains + permissive creds + missing state dir + unauthenticated IAM
    let before = run_hanzo_in(
        home.path(),
        home.path(),
        &["doctor", "--json"],
        Some(&api_url),
        None,
    );
    let before_stdout = String::from_utf8_lossy(&before.stdout);
    let before_stderr = String::from_utf8_lossy(&before.stderr);
    assert!(
        before.status.success(),
        "doctor --json failed:\nstdout={before_stdout}\nstderr={before_stderr}"
    );
    assert!(
        !before_stdout.contains("/v1/workflow"),
        "doctor must never reference /v1/workflow"
    );

    let report_before: Value = serde_json::from_str(&before_stdout).expect("valid doctor JSON");
    let checks_before = report_before["checks"].as_array().expect("checks array");
    let categories: BTreeSet<&str> = checks_before
        .iter()
        .filter_map(|c| c["category"].as_str())
        .collect();
    for required in [
        "auth",
        "devices",
        "gpu",
        "models",
        "runtimes",
        "endpoints",
        "project",
        "permissions",
    ] {
        assert!(
            categories.contains(required),
            "missing doctor category `{required}` in {categories:?}"
        );
    }

    let find_check = |arr: &[Value], id: &str| -> Value {
        arr.iter()
            .find(|c| c["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("missing check id `{id}`"))
            .clone()
    };

    #[cfg(unix)]
    {
        let creds_before = find_check(checks_before, "auth.credentials_permissions");
        assert_eq!(creds_before["status"], json!("warn"));
        assert_eq!(creds_before["fixable"], json!(true));
        assert_eq!(creds_before["fixed"], json!(false));
    }

    let state_before = find_check(checks_before, "permissions.state_dir");
    assert_eq!(state_before["status"], json!("warn"));
    assert_eq!(state_before["fixable"], json!(true));
    assert_eq!(state_before["fixed"], json!(false));

    let iam_before = find_check(checks_before, "auth.iam");
    assert_eq!(iam_before["status"], json!("warn"));
    assert_eq!(iam_before["fixable"], json!(false));
    assert_eq!(iam_before["fixed"], json!(false));
    assert!(
        iam_before["detail"]
            .as_str()
            .unwrap_or("")
            .contains("hanzo login"),
        "unauthenticated IAM must guide user to `hanzo login`: {iam_before}"
    );

    // 2. Run `hanzo doctor --fix --json` — creates state dir & tightens credentials to 0600,
    //    NEVER auto-fixes or bypasses IAM auth!
    let fixed1 = run_hanzo_in(
        home.path(),
        home.path(),
        &["doctor", "--fix", "--json"],
        Some(&api_url),
        None,
    );
    let fixed1_stdout = String::from_utf8_lossy(&fixed1.stdout);
    assert!(
        fixed1.status.success(),
        "doctor --fix --json failed:\nstdout={fixed1_stdout}\nstderr={}",
        String::from_utf8_lossy(&fixed1.stderr)
    );
    let rep_fixed1: Value = serde_json::from_str(&fixed1_stdout).unwrap();
    let checks_fixed1 = rep_fixed1["checks"].as_array().unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let creds_after = find_check(checks_fixed1, "auth.credentials_permissions");
        assert_eq!(creds_after["status"], json!("pass"));
        assert_eq!(creds_after["fixed"], json!(true));
        let mode = std::fs::metadata(&cred_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credential file must be tightened to 0600");
    }

    let state_after = find_check(checks_fixed1, "permissions.state_dir");
    assert_eq!(state_after["status"], json!("pass"));
    assert_eq!(state_after["fixed"], json!(true));
    let state_dir = hanzo_dir.join("state");
    assert!(state_dir.is_dir());

    // Auth remains non-auto-fixable with clear `hanzo login` guidance.
    let iam_after = find_check(checks_fixed1, "auth.iam");
    assert_eq!(iam_after["status"], json!("warn"));
    assert_eq!(iam_after["fixable"], json!(false));
    assert_eq!(iam_after["fixed"], json!(false));

    // 3. Seed a corrupt SSE cursor in `~/.hanzo/state/sse-cursor` and verify detection + `--fix` cleanup
    let cursor_path = state_dir.join("sse-cursor");
    std::fs::write(&cursor_path, b"corrupt\x00cursor\nsecond-line").unwrap();

    let cur_check = run_hanzo_in(
        home.path(),
        home.path(),
        &["doctor", "--offline", "--json"],
        None,
        None,
    );
    assert!(cur_check.status.success());
    let rep_cur: Value =
        serde_json::from_slice(&cur_check.stdout).expect("valid offline doctor JSON");
    let sf_before = find_check(
        rep_cur["checks"].as_array().unwrap(),
        "permissions.state_files",
    );
    assert_eq!(sf_before["status"], json!("warn"));
    assert_eq!(sf_before["fixable"], json!(true));
    assert_eq!(sf_before["fixed"], json!(false));

    let cur_fix = run_hanzo_in(
        home.path(),
        home.path(),
        &["doctor", "--offline", "--fix", "--json"],
        None,
        None,
    );
    assert!(cur_fix.status.success());
    let rep_cur_fix: Value = serde_json::from_slice(&cur_fix.stdout).unwrap();
    let sf_after = find_check(
        rep_cur_fix["checks"].as_array().unwrap(),
        "permissions.state_files",
    );
    assert_eq!(sf_after["status"], json!("pass"));
    assert_eq!(sf_after["fixed"], json!(true));
    assert!(!cursor_path.exists(), "corrupt SSE cursor must be removed");
}
