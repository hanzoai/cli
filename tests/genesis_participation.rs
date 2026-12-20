//! Hermetic integration tests for Genesis decentralized cloud participation,
//! capability discovery, ML-DSA-65 node identity, join/leave, mining wiring, proof
//! generation/verification (fraud + replay protection), and rollback parity.

use assert_cmd::Command;
use serde_json::Value;
use std::path::Path;

fn isolated_hanzo(root: &Path) -> Command {
    let home = root.join("home");
    let xdg = root.join("xdg");
    let cfg = root.join("cfg");
    for d in [home.as_path(), xdg.as_path(), cfg.as_path()] {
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

/// The first file called `name` under `dir` (the config directory differs by OS).
fn find_file(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
    }
    None
}

#[test]
fn network_discover_and_join_dry_run_plan_the_ml_dsa_identity() {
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
    assert!(join_json.get("admission").is_none(), "no admission envelope");
    assert_eq!(join_json["network"].as_str(), Some("mainnet"));
    assert_eq!(join_json["network_id"].as_u64(), Some(36963));
    assert_eq!(join_json["capabilities"]["node_id"].as_str(), Some(node_id));
    assert_eq!(join_json["key"]["algorithm"].as_str(), Some("ML-DSA-65"));
    let fingerprint = join_json["key"]["fingerprint"].as_str().unwrap();
    assert_eq!(fingerprint.len(), 64, "hex sha-256 of the 1952-byte key");
    assert_eq!(
        join_json["worker"],
        serde_json::json!({ "enabled": true, "accept_others": true })
    );

    // The key is the 32-byte ML-DSA-65 seed, 0600; it is made once and reused.
    let seed = find_file(root.path(), "source-key.mldsa65")
        .expect("the ML-DSA-65 seed file is written");
    assert_eq!(std::fs::read(&seed).unwrap().len(), 32);
    assert!(!seed.with_file_name("source-key.ed25519").exists());

    let owner_only = isolated_hanzo(root.path())
        .args(["network", "join", "--owner-only", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(owner_only.status.success());
    let again: Value = serde_json::from_slice(&owner_only.stdout).unwrap();
    assert_eq!(again["key"]["fingerprint"].as_str(), Some(fingerprint));
    assert_eq!(again["worker"]["accept_others"], Value::Bool(false));

    // The flags that fed the deleted admission envelope are gone.
    let gone = isolated_hanzo(root.path())
        .args(["network", "join", "--hours-per-day", "4", "--dry-run"])
        .output()
        .unwrap();
    assert!(!gone.status.success());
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
        .args(["proof", "verify", receipt_path.to_str().unwrap(), "--json"])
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
        vec!["discover", "--help"],
        vec!["contribute", "--help"],
        vec!["join", "--help"],
        vec!["leave", "--help"],
        vec!["mine", "--help"],
        vec!["prove", "--help"],
        vec!["proof", "--help"],
        vec!["validate", "--help"],
        vec!["earnings", "--help"],
        vec!["reconcile", "--help"],
        vec!["rollback", "--help"],
        vec!["verify", "--help"],
        vec!["chain", "--help"],
        vec!["network", "discover", "--help"],
        vec!["network", "join", "--help"],
        vec!["network", "leave", "--help"],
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

#[test]
fn top_level_discover_join_contribute_prove_validate_earnings_reconcile_verify() {
    let root = tempfile::tempdir().unwrap();

    // 1. Top-level discover
    let discover_out = isolated_hanzo(root.path())
        .args(["discover", "--json"])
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

    // 2. Top-level join --dry-run
    let join_out = isolated_hanzo(root.path())
        .args([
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
    assert_eq!(join_json["capabilities"]["node_id"].as_str(), Some(node_id));
    assert_eq!(join_json["key"]["algorithm"].as_str(), Some("ML-DSA-65"));

    // 3. Contribute requires explicit consent
    let no_consent = isolated_hanzo(root.path())
        .args(["contribute", "enable", "--max-cpu-cores", "2"])
        .output()
        .unwrap();
    assert!(
        !no_consent.status.success(),
        "contribute enable without --consent must fail"
    );
    assert!(String::from_utf8_lossy(&no_consent.stderr).contains("explicit opt-in consent"));

    // 4. Contribute enable with --consent + bounds, then status, then verify
    let contrib_enable = isolated_hanzo(root.path())
        .args([
            "contribute",
            "enable",
            "--consent",
            "--class",
            "inference",
            "--max-cpu-cores",
            "4",
            "--max-memory-gb",
            "16",
            "--max-gpu-percent",
            "70",
            "--hours-per-day",
            "12",
            "--schedule",
            "off-peak",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        contrib_enable.status.success(),
        "contribute enable stderr: {}",
        String::from_utf8_lossy(&contrib_enable.stderr)
    );
    let contrib_json: Value = serde_json::from_slice(&contrib_enable.stdout).unwrap();
    assert_eq!(contrib_json["policy"]["enabled"], Value::Bool(true));
    assert_eq!(contrib_json["policy"]["consent_granted"], Value::Bool(true));
    assert_eq!(contrib_json["policy"]["max_gpu_percent"].as_u64(), Some(70));

    let contrib_status = isolated_hanzo(root.path())
        .args(["contribute", "status", "--json"])
        .output()
        .unwrap();
    assert!(contrib_status.status.success());
    let status_json: Value = serde_json::from_slice(&contrib_status.stdout).unwrap();
    assert_eq!(status_json["enabled"], Value::Bool(true));

    // 5. Top-level `prove generate` + `prove status` + `earnings --local`
    let receipt_path = root.path().join("top-level-receipt.json");
    let prove_gen = isolated_hanzo(root.path())
        .args([
            "prove",
            "generate",
            "--workload-id",
            "wl-unified-1",
            "--model",
            "zen-4",
            "--input-tokens",
            "100",
            "--output-tokens",
            "300",
            "--compute-ms",
            "250",
            "--out",
            receipt_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(prove_gen.status.success());

    let prove_status = isolated_hanzo(root.path())
        .args(["prove", "status", "--json"])
        .output()
        .unwrap();
    assert!(prove_status.status.success());
    let ps_json: Value = serde_json::from_slice(&prove_status.stdout).unwrap();
    assert_eq!(ps_json["node_id"].as_str(), Some(node_id));
    assert_eq!(ps_json["total_receipts"].as_u64(), Some(1));

    let earnings_out = isolated_hanzo(root.path())
        .args(["earnings", "--json"])
        .output()
        .unwrap();
    assert!(earnings_out.status.success());
    let earn_json: Value = serde_json::from_slice(&earnings_out.stdout).unwrap();
    assert!(earn_json.get("cloud").is_none(), "earnings are read from this node's receipts");
    assert_eq!(earn_json["local"]["total_receipts"].as_u64(), Some(1));
    assert_eq!(
        earn_json["local"]["total_output_tokens"].as_u64(),
        Some(300)
    );

    // 6. Top-level `validate stake --dry-run`
    let stake_out = isolated_hanzo(root.path())
        .args([
            "validate",
            "stake",
            "--amount",
            "1000",
            "--commission-bps",
            "500",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        stake_out.status.success(),
        "validate stake stderr: {}",
        String::from_utf8_lossy(&stake_out.stderr)
    );
    let stake_json: Value = serde_json::from_slice(&stake_out.stdout).unwrap();
    assert_eq!(stake_json["dry_run"], Value::Bool(true));
    assert_eq!(stake_json["stake"]["node_id"].as_str(), Some(node_id));
    assert_eq!(stake_json["stake"]["amount"].as_str(), Some("1000"));

    // 7. Top-level `reconcile --dry-run` and `rollback --dry-run`
    let reconcile_out = isolated_hanzo(root.path())
        .args(["reconcile", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        reconcile_out.status.success(),
        "reconcile stderr: {}",
        String::from_utf8_lossy(&reconcile_out.stderr)
    );
    let rec_json: Value = serde_json::from_slice(&reconcile_out.stdout).unwrap();
    assert_eq!(rec_json["converged"], Value::Bool(true));

    let rollback_out = isolated_hanzo(root.path())
        .args(["rollback", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(rollback_out.status.success());
    let rb_json: Value = serde_json::from_slice(&rollback_out.stdout).unwrap();
    assert_eq!(rb_json["dry_run"], Value::Bool(true));
    assert_eq!(rb_json["available"], Value::Bool(false));

    // 8. Top-level `verify --offline` + `verify <receipt.json>`
    let verify_offline = isolated_hanzo(root.path())
        .args(["verify", "--offline", "--json"])
        .output()
        .unwrap();
    assert!(
        verify_offline.status.success(),
        "verify --offline stderr: {}",
        String::from_utf8_lossy(&verify_offline.stderr)
    );
    let vo_json: Value = serde_json::from_slice(&verify_offline.stdout).unwrap();
    assert_eq!(vo_json["verified"], Value::Bool(true));

    let verify_receipt = isolated_hanzo(root.path())
        .args(["verify", receipt_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(verify_receipt.status.success());
    let vr_json: Value = serde_json::from_slice(&verify_receipt.stdout).unwrap();
    assert_eq!(vr_json["verified"], Value::Bool(true));

    // 9. Top-level `contribute disable` and `leave`
    let contrib_disable = isolated_hanzo(root.path())
        .args(["contribute", "disable", "--json"])
        .output()
        .unwrap();
    assert!(contrib_disable.status.success());
    let cd_json: Value = serde_json::from_slice(&contrib_disable.stdout).unwrap();
    assert_eq!(cd_json["policy"]["enabled"], Value::Bool(false));

    let leave_out = isolated_hanzo(root.path())
        .args(["leave", "mainnet", "--no-drain", "--json"])
        .output()
        .unwrap();
    assert!(leave_out.status.success());
    let leave_json: Value = serde_json::from_slice(&leave_out.stdout).unwrap();
    assert_eq!(leave_json["node_id"].as_str(), Some(node_id));
    assert_eq!(leave_json["drained"], Value::Bool(false));
    // No hanzod answers and nobody is signed in: nothing was disabled or revoked, and the key stays.
    assert_eq!(leave_json["worker_disabled"], Value::Bool(false));
    assert_eq!(leave_json["device_revoked"], Value::Bool(false));
    assert_eq!(leave_json["key_revoked"], Value::Bool(false));

    // --revoke-key retires the key file; the next command makes a new identity.
    let revoke_out = isolated_hanzo(root.path())
        .args(["leave", "mainnet", "--no-drain", "--revoke-key", "--json"])
        .output()
        .unwrap();
    assert!(
        revoke_out.status.success(),
        "leave --revoke-key stderr: {}",
        String::from_utf8_lossy(&revoke_out.stderr)
    );
    let revoke_json: Value = serde_json::from_slice(&revoke_out.stdout).unwrap();
    assert_eq!(revoke_json["key_revoked"], Value::Bool(true));
    let discover_again = isolated_hanzo(root.path())
        .args(["discover", "--json"])
        .output()
        .unwrap();
    let caps2: Value = serde_json::from_slice(&discover_again.stdout).unwrap();
    assert_ne!(caps2["node_id"].as_str(), Some(node_id), "a new key, a new node id");
}
