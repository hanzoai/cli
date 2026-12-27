//! No live runtime, IAM, downloads, or service manager. All tests run in an
//! empty home and never invoke a privileged operation.
use assert_cmd::Command;
use predicates::str::contains;
use serde_json::Value;
use std::path::Path;

fn cli(home: &Path) -> Command {
    let mut c = Command::cargo_bin("hanzo").unwrap();
    c.current_dir(home)
        .env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("HANZO_LIFECYCLE_DIR", home.join("lifecycle"))
        .env("HANZO_HERMETIC_TEST", "1")
        .env("DO_NOT_TRACK", "1")
        .env("HANZO_TELEMETRY", "0")
        .env("NO_COLOR", "1")
        .env("PATH", home)
        .env_remove("HANZO_RUNTIME")
        .env_remove("HANZO_API_KEY")
        .arg("--config")
        .arg(home.join("config.toml"));
    c
}

const WARNING: &str = "Enabling runc runs this workload on the host kernel. A container escape gives the workload control of the node and every tenant on it. Enable it only for system components that cannot run in a microVM, in a namespace approved by a SuperAdmin.";

#[test]
fn host_k3s_is_refused_before_any_desired_state_write() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for argv in [
        &["cloud", "up"][..],
        &["cloud", "start"],
        &["cloud", "restart"],
        &["compute", "vm", "start"],
    ] {
        for env in [false, true] {
            let mut command = cli(home);
            command.args(argv);
            if env {
                command.env("HANZO_RUNTIME", "native-linux");
            } else {
                command.arg("--native");
            }
            command
                .assert()
                .failure()
                .stderr(contains(WARNING))
                .stderr(contains("--allow-runc"));
            assert!(!home.join("lifecycle/state.json").exists());
            assert!(!home.join(".hanzo/up/supervisor.pid").exists());
        }
    }
}

#[test]
fn plan_and_apply_share_the_native_request_without_persisting_consent() {
    let dir = tempfile::tempdir().unwrap();
    let plan = |args: &[&str]| -> Value {
        let result = cli(dir.path())
            .env("HANZO_RUNTIME", "native")
            .args(["cloud", "up"])
            .args(args)
            .args(["plan", "--json"])
            .assert()
            .success();
        serde_json::from_slice(&result.get_output().stdout).unwrap()
    };
    let denied = plan(&[]);
    assert_eq!(denied["blueprint"]["native"], true);
    assert_eq!(denied["warning"], WARNING);
    assert!(denied["blocked"].as_str().unwrap().contains("--allow-runc"));
    assert!(denied["blueprint"].get("allow_runc").is_none());
    let acknowledged = plan(&["--allow-runc"]);
    assert_eq!(denied["digest"], acknowledged["digest"]);
    #[cfg(target_os = "linux")]
    {
        assert_eq!(acknowledged["platform"]["runtime"]["kind"], "native-k3s");
        assert_eq!(acknowledged["steps"][0]["id"], "runtime");
        assert_eq!(acknowledged["steps"][1]["after"][0], "runtime");
        assert!(acknowledged["blocked"].is_null());
    }
    assert_eq!(plan(&[])["blocked"], denied["blocked"]);
}

#[test]
fn vm_help_needs_no_companion_and_lists_both_command_families() {
    let dir = tempfile::tempdir().unwrap();
    cli(dir.path())
        .args(["compute", "vm", "--help"])
        .assert()
        .success()
        .stdout(contains("resize"))
        .stdout(contains("checkpoint"))
        .stdout(contains("vm run"));
    cli(dir.path())
        .args(["compute", "vm", "start", "--help"])
        .assert()
        .success()
        .stdout(contains("--allow-runc"))
        .stdout(contains("Enabling runc"));
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn arm64_rejects_unpatched_companion_even_with_a_newer_version() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("hanzo-vm");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
case "$1" in
    --version) echo "hanzo-vm 99.0.0" ;;
    capabilities) echo '{"exclusive_guest_cid":false}' ;;
    *) echo called > launched ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    for argv in [
        &["compute", "vm", "run", "--", "true"][..],
        &["compute", "sandbox", "exec", "--vm", "--", "true"],
        &["cloud", "start"],
        &["cloud", "restart"],
        &["cloud", "service", "restart", "cloud"],
    ] {
        cli(dir.path())
            .args(argv)
            .assert()
            .failure()
            .stderr(contains("exclusive guest CID"));
        assert!(!dir.path().join("launched").exists());
        assert!(!dir.path().join("lifecycle/state.json").exists());
    }
}

#[test]
fn sandbox_never_records_a_start_or_stop_without_a_runtime() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["compute", "sandbox", "start", "dev"][..],
        &["compute", "sandbox", "start", "dev", "--node", "elsewhere"],
        &["compute", "sandbox", "stop", "dev"],
    ] {
        cli(dir.path()).args(args).assert().failure();
        assert!(!dir.path().join("lifecycle/state.json").exists());
    }
}

#[test]
fn an_image_cannot_fall_back_to_a_host_command_when_k3s_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("hanzo.toml"),
        "[app]\nname = \"demo\"\nimage = \"example.invalid/demo:v1\"\ncommand = \"true\"\n",
    )
    .unwrap();
    cli(dir.path())
        .args(["run", "."])
        .assert()
        .failure()
        .stderr(contains("no local k3s"));
}
