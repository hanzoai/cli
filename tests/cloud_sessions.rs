use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn cloud_entry_points_are_exposed() {
    Command::cargo_bin("hanzo")
        .unwrap()
        .args(["dev", "-h"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("--cloud")
                .and(predicate::str::contains("--teleport"))
                .and(predicate::str::contains("--await-followup"))
                .and(predicate::str::contains("--target"))
                .and(predicate::str::contains("--timeout-seconds"))
                .and(predicate::str::contains("--budget-micro-usd"))
                .and(predicate::str::contains("--idempotency-key"))
                .and(predicate::str::contains("--effort"))
                .and(predicate::str::contains("--watch")),
        );
}

#[test]
fn cloud_controls_require_a_cloud_session_and_valid_bounds() {
    for args in [
        vec!["--await-followup"],
        vec!["--cloud", "--await-followup"],
        vec!["--target", "machine"],
        vec!["--effort", "extreme"],
        vec!["--cloud", "--effort", "extreme", "task"],
        vec!["--cloud", "--timeout-seconds", "0", "task"],
        vec!["--cloud", "--timeout-seconds", "1801", "task"],
        vec!["--cloud", "--budget-micro-usd", "0", "task"],
        vec!["--cloud", "--budget-micro-usd", "-1", "task"],
        vec!["--budget-micro-usd", "500000", "task"],
        vec!["--cloud", "--idempotency-key", "", "task"],
        vec!["--idempotency-key", "k1", "task"],
    ] {
        Command::cargo_bin("hanzo")
            .unwrap()
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

#[test]
fn cloud_does_not_silently_ignore_local_execution_options() {
    for option in ["--no-link", "--metered", "--no-sandbox", "--ask"] {
        Command::cargo_bin("hanzo")
            .unwrap()
            .args(["--cloud", option, "task"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("cannot be used"));
    }
    Command::cargo_bin("hanzo")
        .unwrap()
        .args(["--mode", "plan", "task"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--cloud"));
}

#[test]
fn help_advertises_expanded_reasoning_effort_ladder() {
    Command::cargo_bin("hanzo")
        .unwrap()
        .args(["dev", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--effort"));

    let home = tempfile::tempdir().unwrap();
    Command::cargo_bin("hanzo")
        .unwrap()
        .env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home.path())
        .args(["compute", "sandbox", "explore"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("Available Hanzo Container & MicroVM Environments")
                .and(predicate::str::contains("Enso Free").not()),
        );
}
