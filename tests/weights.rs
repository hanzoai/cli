//! End-to-end tempdir integration tests for `hanzo weights` CLI lifecycle.

use std::process::Command;

fn hanzo_bin() -> &'static str {
    env!("CARGO_BIN_EXE_hanzo")
}

#[test]
fn hanzo_weights_full_lifecycle_eval_gate_rollback_and_scope_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // 1. Read-only status reports Zen 7 + fail-closed privacy defaults without mutating disk.
    let st = Command::new(hanzo_bin())
        .args(["weights", "status"])
        .current_dir(dir)
        .output()
        .expect("run hanzo weights status");
    assert!(st.status.success(), "stderr: {}", String::from_utf8_lossy(&st.stderr));
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("model: zen7"), "{st_out}");
    assert!(st_out.contains("require_eval=true"), "{st_out}");
    assert!(st_out.contains("upload_weights=false"), "{st_out}");
    assert!(st_out.contains("exclude_secrets=true"), "{st_out}");
    assert!(!dir.join(".hanzo").exists(), "status must not mutate an uninitialized repo");

    // 2. Secret-bearing fact is rejected and never echoed.
    let secret_attempt = Command::new(hanzo_bin())
        .args(["weights", "learn", "Export ghp_1234567890abcdef1234567890abcdef before pushing"])
        .current_dir(dir)
        .output()
        .expect("run hanzo weights learn with secret");
    assert!(!secret_attempt.status.success(), "secret fact must be blocked");
    let err_out = String::from_utf8_lossy(&secret_attempt.stderr);
    assert!(!err_out.contains("ghp_1234567890abcdef1234567890abcdef"), "{err_out}");

    // 3. Learn verified fact 1 -> compile rev1 -> promote blocked before eval (even with --force).
    let l1 = Command::new(hanzo_bin())
        .args(["weights", "learn", "Use Zen 7 for project-local continual learning"])
        .current_dir(dir)
        .output()
        .expect("run hanzo weights learn");
    assert!(l1.status.success(), "stderr: {}", String::from_utf8_lossy(&l1.stderr));
    assert!(dir.join(".hanzo/.gitignore").is_file());
    assert!(dir.join(".hanzo/memory/facts.jsonl").is_file());

    let c1 = Command::new(hanzo_bin())
        .args(["weights", "compile", "--json"])
        .current_dir(dir)
        .output()
        .expect("run hanzo weights compile");
    assert!(c1.status.success(), "stderr: {}", String::from_utf8_lossy(&c1.stderr));
    let rev1_val: serde_json::Value = serde_json::from_slice(&c1.stdout).unwrap();
    let rev1 = rev1_val["rev"].as_str().unwrap().to_string();

    let blocked = Command::new(hanzo_bin())
        .args(["weights", "promote", "--rev", &rev1])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(!blocked.status.success(), "promote must be blocked until eval passes");

    let blocked_force = Command::new(hanzo_bin())
        .args(["weights", "promote", "--rev", &rev1, "--force"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        !blocked_force.status.success(),
        "require_eval=true must still block unverified promote even with --force"
    );

    // 4. Eval rev1 -> promote rev1 -> capture byte-exact snapshot.
    let e1 = Command::new(hanzo_bin())
        .args(["weights", "eval", "--rev", &rev1])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(e1.status.success(), "stderr: {}", String::from_utf8_lossy(&e1.stderr));
    assert!(String::from_utf8_lossy(&e1.stdout).contains("PASS"));

    let p1 = Command::new(hanzo_bin())
        .args(["weights", "promote", "--rev", &rev1])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(p1.status.success(), "stderr: {}", String::from_utf8_lossy(&p1.stderr));

    let current = dir.join(".hanzo/weights/current");
    let rev1_hmem = std::fs::read(current.join("project.hmem")).unwrap();
    let rev1_knowledge = std::fs::read(current.join("knowledge.safetensors")).unwrap();
    let rev1_skills = std::fs::read(current.join("skills.safetensors")).unwrap();

    // 5. Learn fact 2 -> compile rev2 -> eval -> promote -> history -> rollback restores rev1 byte-for-byte.
    assert!(Command::new(hanzo_bin())
        .args(["weights", "learn", "Always verify atomic promote receipts"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    let c2 = Command::new(hanzo_bin())
        .args(["weights", "compile", "--json"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(c2.status.success());
    let rev2_val: serde_json::Value = serde_json::from_slice(&c2.stdout).unwrap();
    let rev2 = rev2_val["rev"].as_str().unwrap().to_string();

    assert!(Command::new(hanzo_bin())
        .args(["weights", "eval", "--rev", &rev2])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new(hanzo_bin())
        .args(["weights", "promote", "--rev", &rev2])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert_ne!(std::fs::read(current.join("project.hmem")).unwrap(), rev1_hmem);

    let hist = Command::new(hanzo_bin())
        .args(["weights", "history"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(hist.status.success());
    let hist_out = String::from_utf8_lossy(&hist.stdout);
    assert!(hist_out.contains(&rev1) && hist_out.contains(&rev2), "{hist_out}");

    let rb = Command::new(hanzo_bin())
        .args(["weights", "rollback"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(rb.status.success(), "stderr: {}", String::from_utf8_lossy(&rb.stderr));
    assert_eq!(std::fs::read(current.join("project.hmem")).unwrap(), rev1_hmem);
    assert_eq!(std::fs::read(current.join("knowledge.safetensors")).unwrap(), rev1_knowledge);
    assert_eq!(std::fs::read(current.join("skills.safetensors")).unwrap(), rev1_skills);

    // 6. Per-agent scope isolation (`--agent developer --scope agent`).
    assert!(Command::new(hanzo_bin())
        .args([
            "weights",
            "learn",
            "Developer agent private convention",
            "--agent",
            "developer",
            "--scope",
            "agent",
        ])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new(hanzo_bin())
        .args(["weights", "compile", "--agent", "developer"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new(hanzo_bin())
        .args(["weights", "eval", "--agent", "developer"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new(hanzo_bin())
        .args(["weights", "promote", "--agent", "developer"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());

    assert!(dir
        .join(".hanzo/weights/agents/developer/current/project.hmem")
        .is_file());
    // Project weights remain untouched on rev1.
    assert_eq!(std::fs::read(current.join("project.hmem")).unwrap(), rev1_hmem);
}
