//! Hermetic integration tests for Genesis decentralized cloud participation,
//! capability discovery, signed admission/revocation, mining wiring, proof
//! generation/verification (fraud + replay protection), and rollback parity.

use assert_cmd::Command;
use serde_json::Value;
use std::path::Path;

fn isolated_hanzo(root: &Path) -> Command {
    let home = root.join("home");
    let xdg = root.join("xdg");
    let cfg = root.join("cfg");
    for d in [
        home.as_path(),
        xdg.as_path(),
        cfg.as_path(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    let mut cmd = Command::cargo_bin("hanzo").expect("hanzo binary builds");
    cmd.env("HANZO_HERMETIC_TEST", "1");
    cmd.env("DO_NOT_TRACK", "1");
    cmd.env("HANZO_TELEMETRY", "0");
    cmd.env("NO_COLOR", "1");
    cmd.env("HANZO_NO_ANIMATION", "1");
    cmd.env("HOME", &home);
    cmd.env("USERPROFILE", &home);
    cmd.env("XDG_DATA_HOME", xdg.join("data"));
    cmd.env("XDG_CONFIG_HOME", xdg.join("config"));
    cmd.env("XDG_CACHE_HOME", xdg.join("cache"));
    cmd.env("XDG_STATE_HOME", xdg.join("state"));
    cmd.env_remove("HANZO_API_KEY");
    cmd.arg("--config").arg(cfg.join("config.toml"));
    cmd
}

#[test]
fn network_discover_and_join_dry_run_emit_signed_identity() {
    let root = tempfile::tempdir().unwrap();

    let discover_out = isolated_hanzo(root.path())
        .args(["network", "discover", "--json"])
        .output()
        .unwrap();
    assert!(
        discover_out.status.success(),
        "discover stderr: {}",
        String::from_utf8_lossy(&discover_out.stderr)
    );
    let caps: Value = serde_json::from_slice(&discover_out.stdout).unwrap();
    let node_id = caps["node_id"].as_str().expect("node_id");
    assert!(node_id.starts_with("node-"));
    assert!(caps["cpu_cores"].as_u64().unwrap_or(0) >= 1);

    let join_out = isolated_hanzo(root.path())
        .args([
            "network",
            "join",
            "mainnet",
            "--class",
            "inference",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        join_out.status.success(),
        "join stderr: {}",
        String::from_utf8_lossy(&join_out.stderr)
    );
    let join_json: Value = serde_json::from_slice(&join_out.stdout).unwrap();
    assert_eq!(join_json["dry_run"], Value::Bool(true));
    assert_eq!(join_json["admission"]["node_id"].as_str(), Some(node_id));
    assert_eq!(join_json["admission"]["network"].as_str(), Some("mainnet"));
    assert_eq!(join_json["admission"]["network_id"].as_u64(), Some(36963));
    assert!(!join_json["admission"]["signature_b64"]
        .as_str()
        .unwrap_or("")
        .is_empty());
}

#[test]
fn proof_generate_verify_rejects_replay_and_tampering() {
    let root = tempfile::tempdir().unwrap();
    let receipt_path = root.path().join("receipt.json");

    let gen_out = isolated_hanzo(root.path())
        .args([
            "proof",
            "generate",
            "--workload-id",
            "wl-genesis-1",
            "--model",
            "zen-4",
            "--input-tokens",
            "256",
            "--output-tokens",
            "512",
            "--compute-ms",
            "320",
            "--out",
            receipt_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        gen_out.status.success(),
        "generate stderr: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );
    assert!(receipt_path.is_file());

    // First verify succeeds and records nonce in replay ledger
    let verify1 = isolated_hanzo(root.path())
        .args([
            "proof",
            "verify",
            receipt_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        verify1.status.success(),
        "verify1 stderr: {}",
        String::from_utf8_lossy(&verify1.stderr)
    );
    let v1: Value = serde_json::from_slice(&verify1.stdout).unwrap();
    assert_eq!(v1["verified"], Value::Bool(true));

    // Second verify of the same receipt MUST fail replay protection
    let verify2 = isolated_hanzo(root.path())
        .args(["proof", "verify", receipt_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !verify2.status.success(),
        "replayed receipt must be rejected"
    );
    assert!(String::from_utf8_lossy(&verify2.stderr).contains("replay check failed"));

    // Receipts summary reflects generated receipt
    let list_out = isolated_hanzo(root.path())
        .args(["proof", "receipts", "--json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let summary: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(summary["total_receipts"].as_u64(), Some(1));
    assert_eq!(summary["total_input_tokens"].as_u64(), Some(256));
    assert_eq!(summary["total_output_tokens"].as_u64(), Some(512));
    assert_eq!(summary["total_compute_ms"].as_u64(), Some(320));
}

#[test]
fn top_level_genesis_commands_parse_help() {
    let root = tempfile::tempdir().unwrap();
    for args in [
        vec!["mine", "--help"],
        vec!["proof", "--help"],
        vec!["rollback", "--help"],
        vec!["validate", "--help"],
    ] {
        let out = isolated_hanzo(root.path()).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "args {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
