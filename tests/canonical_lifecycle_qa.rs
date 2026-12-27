//! Hermetic canonical CLI lifecycle QA covering `start`, `up`, `ps`, `down`,
//! `restart`, `stop`, `status`, `doctor`, and `reset` (`#112`).

use assert_cmd::Command;
use serde_json::Value;
use std::path::Path;
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::{Duration, Instant};

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
#[ignore]
fn qa_owned_sleeper_helper() {
    if std::env::var_os("HANZO_QA_HELPER").is_some() {
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn spawn_exited_owned_pid() -> u32 {
    let exe = std::env::current_exe().expect("test binary path");
    let mut child = StdCommand::new(exe)
        .args(["--exact", "__nonexistent_qa_filter__"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived helper");
    let pid = child.id();
    let _ = child.wait();
    pid
}

fn spawn_live_owned_helper() -> Child {
    let exe = std::env::current_exe().expect("test binary path");
    StdCommand::new(exe)
        .env("HANZO_QA_HELPER", "1")
        .args([
            "--ignored",
            "--exact",
            "qa_owned_sleeper_helper",
            "--nocapture",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn owned sleeper helper")
}

fn isolated_hanzo(
    root: &Path,
    home: &Path,
    lifecycle_dir: &Path,
    cfg_dir: &Path,
    empty_bin: &Path,
) -> Command {
    let mut cmd = Command::cargo_bin("hanzo").expect("hanzo binary builds");
    cmd.env("HANZO_HERMETIC_TEST", "1");
    cmd.env("DO_NOT_TRACK", "1");
    cmd.env("HANZO_TELEMETRY", "0");
    cmd.env("NO_COLOR", "1");
    cmd.env("HANZO_NO_ANIMATION", "1");
    cmd.env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home);
    cmd.env("USERPROFILE", home);
    cmd.env("HANZO_VM_HOME", root.join("vm"));
    cmd.env("HANZO_LIFECYCLE_DIR", lifecycle_dir);
    cmd.env("PATH", empty_bin);
    let xdg = root.join("xdg");
    cmd.env("XDG_DATA_HOME", xdg.join("data"));
    cmd.env("XDG_CONFIG_HOME", xdg.join("config"));
    cmd.env("XDG_CACHE_HOME", xdg.join("cache"));
    cmd.env("XDG_STATE_HOME", xdg.join("state"));
    cmd.env_remove("HANZO_API_KEY");
    cmd.arg("--config").arg(cfg_dir.join("config.toml"));
    cmd
}

#[test]
fn canonical_lifecycle_commands_and_state_transitions_qa() {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let lc = root.path().join("lifecycle");
    let cfg = root.path().join("cfg");
    let empty_bin = root.path().join("empty-bin");
    for d in [
        home.as_path(),
        lc.as_path(),
        cfg.as_path(),
        empty_bin.as_path(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Obtain an exited owned child PID (read-only `ps --json` check, cleared before `down`).
    let dead_pid = spawn_exited_owned_pid();

    let mut seeded_state = serde_json::json!({
        "runtime": {
            "cpus": 4,
            "memory_mb": 4096,
            "disk_mb": 32768,
            "backend": "auto",
            "desired_running": true,
            "strict_registry": false
        },
        "platform": {
            "cloud_enabled": true,
            "cloud_image": "ghcr.io/hanzoai/cloud:main",
            "engine_enabled": true
        },
        "apps": {
            "dead-host-app": {
                "slug": "dead-host-app",
                "name": "Dead Host App",
                "project_dir": root.path().to_string_lossy(),
                "namespace": "hanzo-app-dead-host-app",
                "kind": "package.json",
                "image": null,
                "command": "node server.js",
                "container_port": 3111,
                "node_port": 31111,
                "desired_running": true,
                "local_pid": dead_pid
            },
            "stopped-k8s-app": {
                "slug": "stopped-k8s-app",
                "name": "Stopped K8s App",
                "project_dir": root.path().to_string_lossy(),
                "namespace": "hanzo-app-stopped-k8s-app",
                "kind": "Dockerfile",
                "image": "hanzo.local/stopped-k8s-app:dev",
                "command": null,
                "container_port": 8080,
                "node_port": 31222,
                "desired_running": false,
                "local_pid": null
            }
        }
    });
    let state_file = lc.join("state.json");
    std::fs::write(
        &state_file,
        serde_json::to_string_pretty(&seeded_state).unwrap(),
    )
    .unwrap();

    // Verify canonical CLI subcommand help surfaces hermetically.
    for sub in [
        vec!["cloud", "start", "--help"],
        vec!["cloud", "up", "--help"],
        vec!["cloud", "restart", "--help"],
        vec!["cloud", "down", "--help"],
        vec!["stop", "--help"],
        vec!["cloud", "reset", "--help"],
    ] {
        let t0 = Instant::now();
        isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
            .args(&sub)
            .assert()
            .success();
        eprintln!(
            "[TIMING] hanzo {:?} -> {:.2} ms",
            sub,
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }

    // `hanzo ps --json`: exited owned PID and offline k3s must report "Stopped".
    let t_ps = Instant::now();
    let ps_out = isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
        .args(["ps", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    eprintln!(
        "[TIMING] hanzo ps --json -> {:.2} ms",
        t_ps.elapsed().as_secs_f64() * 1000.0
    );
    let ps_json: Value = serde_json::from_slice(&ps_out).expect("valid ps json");
    let rows = ps_json["rows"].as_array().expect("rows array");
    let dead_row = rows
        .iter()
        .find(|r| r["component"] == "Dead Host App")
        .expect("Dead Host App row present");
    assert_eq!(dead_row["status"], "Stopped");
    assert_eq!(dead_row["endpoint"], "http://127.0.0.1:3111");

    let k8s_row = rows
        .iter()
        .find(|r| r["component"] == "Stopped K8s App")
        .expect("Stopped K8s App row present");
    assert_eq!(k8s_row["endpoint"], "http://127.0.0.1:31222");

    // Clear the reaped PID before mutating commands so it is never signaled, and
    // spawn a live owned child process held un-waited across `down --all-workloads`.
    seeded_state["apps"]["dead-host-app"]["local_pid"] = Value::Null;
    seeded_state["apps"]["dead-host-app"]["desired_running"] = Value::Bool(false);
    let mut live_guard = ChildGuard(Some(spawn_live_owned_helper()));
    let live_pid = live_guard.0.as_ref().expect("live child").id();
    seeded_state["apps"]["live-host-app"] = serde_json::json!({
        "slug": "live-host-app",
        "name": "Live Host App",
        "project_dir": root.path().to_string_lossy(),
        "namespace": "hanzo-app-live-host-app",
        "kind": "package.json",
        "image": null,
        "command": "sleep",
        "container_port": 3112,
        "node_port": 31112,
        "desired_running": true,
        "local_pid": live_pid
    });
    std::fs::write(
        &state_file,
        serde_json::to_string_pretty(&seeded_state).unwrap(),
    )
    .unwrap();

    // `hanzo status --local` and `hanzo doctor --offline` (empty PATH, no host binary lookup)
    let t_status = Instant::now();
    isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
        .args(["compute", "status", "--local"])
        .assert()
        .success();
    eprintln!(
        "[TIMING] hanzo status --local -> {:.2} ms",
        t_status.elapsed().as_secs_f64() * 1000.0
    );

    let t_doc = Instant::now();
    isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
        .args(["doctor", "--offline"])
        .assert()
        .success();
    eprintln!(
        "[TIMING] hanzo doctor --offline -> {:.2} ms",
        t_doc.elapsed().as_secs_f64() * 1000.0
    );

    // `hanzo down --all-workloads` must clear `cloud_enabled`, `engine_enabled` (calling
    // `engine::down()` since `engine_enabled` was `true`), and app `desired_running`/`local_pid`,
    // while keeping runtime allocation and `~/.hanzo/up` warm state files intact.
    let warm_marker = {
        let up_dir = home.join(".hanzo").join("up");
        std::fs::create_dir_all(&up_dir).unwrap();
        let marker = up_dir.join("warm-cache.sentinel");
        std::fs::write(&marker, "cached\n").unwrap();
        marker
    };

    let t_down = Instant::now();
    let down_assert = isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
        .args(["cloud", "down", "--all-workloads"])
        .current_dir(root.path())
        .assert()
        .success();
    let down_stdout = String::from_utf8_lossy(&down_assert.get_output().stdout).into_owned();
    eprintln!(
        "[TIMING] hanzo down --all-workloads -> {:.2} ms",
        t_down.elapsed().as_secs_f64() * 1000.0
    );
    assert!(
        down_stdout.contains("Stopping native bare-metal GPU inference engine"),
        "down --all-workloads must invoke engine::down() when engine_enabled was true:\n{down_stdout}"
    );

    if let Some(mut child) = live_guard.0.take() {
        let _ = child.kill();
        let _ = child.wait();
    }

    let after_down: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(after_down["platform"]["cloud_enabled"], false);
    assert_eq!(after_down["platform"]["engine_enabled"], false);
    assert_eq!(
        after_down["apps"]["live-host-app"]["desired_running"],
        false
    );
    assert!(
        after_down["apps"]["live-host-app"]["local_pid"].is_null(),
        "live-host-app local_pid must be cleared on down"
    );
    assert!(
        state_file.is_file(),
        "down must preserve lifecycle state.json"
    );
    assert!(
        warm_marker.is_file(),
        "down must preserve warm cache under isolated HOME/.hanzo/up"
    );

    // `hanzo stop`: now that `engine_enabled` is `false`, `engine::down()` must NOT run.
    let t_stop = Instant::now();
    let stop_assert = isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
        .args(["stop"])
        .assert()
        .success();
    let stop_stdout = String::from_utf8_lossy(&stop_assert.get_output().stdout).into_owned();
    eprintln!(
        "[TIMING] hanzo stop -> {:.2} ms",
        t_stop.elapsed().as_secs_f64() * 1000.0
    );
    assert!(
        !stop_stdout.contains("Stopping native bare-metal GPU inference engine"),
        "stop must skip engine::down() when engine_enabled was false:\n{stop_stdout}"
    );

    // `hanzo cloud reset` wipes isolated HOME/lifecycle state cleanly.
    let t_reset = Instant::now();
    isolated_hanzo(root.path(), &home, &lc, &cfg, &empty_bin)
        .args(["cloud", "reset"])
        .assert()
        .success();
    eprintln!(
        "[TIMING] hanzo reset -> {:.2} ms",
        t_reset.elapsed().as_secs_f64() * 1000.0
    );
    assert!(!lc.exists(), "reset should remove isolated lifecycle dir");
    assert!(
        !home.join(".hanzo").join("up").exists(),
        "reset should remove isolated up cache dir"
    );
}
