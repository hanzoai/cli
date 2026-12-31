//! `hanzo gen`, `hanzo rsi`, `hanzo model edit`, `hanzo autopilot` and
//! `hanzo science eval run`: the binary hands its
//! arguments to `hanzo-gen` unchanged, so what a user reads and is refused is Gen's.

use std::process::{Command, Output};

use serde_json::Value;

fn hanzo(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_hanzo"))
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("HANZO_ENGINE_URL")
        .output()
        .expect("run hanzo")
}

fn out(o: &Output) -> String {
    assert!(
        o.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn refused(o: &Output) -> String {
    assert!(
        !o.status.success(),
        "expected a refusal: {}",
        String::from_utf8_lossy(&o.stdout)
    );
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn gen_is_the_harness_by_either_name() {
    let help = out(&hanzo(&["gen", "--help"]));
    assert!(help.contains("gen app-server"), "{help}");
    assert_eq!(help, out(&hanzo(&["harness", "--help"])));
    let err = refused(&hanzo(&["gen", "eval", "run", "--mock", "--max-steps", "0"]));
    assert!(err.contains("--max-steps"), "{err}");
}

#[test]
fn rsi_prints_gens_help_and_matrix() {
    let help = out(&hanzo(&["rsi", "--help"]));
    assert!(help.contains("Usage: hanzo rsi") || help.contains("rsi"), "{help}");
    let run = out(&hanzo(&["rsi", "run", "--help"]));
    assert!(
        run.contains("--engine-url")
            && run.contains("--checkpoint-sha256")
            && run.contains("--run-max-cost-usd"),
        "{run}"
    );
    let matrix: Value = serde_json::from_str(&out(&hanzo(&["rsi", "matrix", "--json"]))).unwrap();
    assert_eq!(matrix["tracks"].as_array().unwrap().len(), 6);
    assert_eq!(matrix["arms"].as_array().unwrap().len(), 6);
}

#[test]
fn rsi_run_without_an_engine_and_its_checkpoint_is_refused() {
    let err = refused(&hanzo(&["rsi", "run", "--tasks", "none.json"]));
    assert!(
        err.contains("--engine-url") && err.contains("--checkpoint-sha256"),
        "{err}"
    );
}

#[test]
fn wsp_and_autopilot_print_gens_schemas() {
    let wsp: Value = serde_json::from_str(&out(&hanzo(&["model", "edit", "schema"]))).unwrap();
    assert_eq!(wsp["tools"].as_array().unwrap().len(), 12);
    assert!(out(&hanzo(&["model", "edit", "--help"])).contains("Usage: hanzo wsp"));
    let autopilot: Value = serde_json::from_str(&out(&hanzo(&["autopilot", "schema"]))).unwrap();
    assert_eq!(autopilot["protocol"], "surgical-1by1-autopilot-v1");
    assert!(out(&hanzo(&["autopilot", "--help"])).contains("Usage: hanzo autopilot"));
}

#[test]
fn eval_run_states_the_engine_requirement_and_forwards_the_limits() {
    let help = out(&hanzo(&["science", "eval", "run", "--help"]));
    for flag in [
        "--engine-url",
        "--checkpoint-sha256",
        "--max-steps",
        "--run-max-cost-usd",
        "--run-max-tokens",
        "--run-max-wall-secs",
    ] {
        assert!(
            help.contains(flag),
            "`hanzo science eval run --help` leaves out {flag}:\n{help}"
        );
    }
    let err = refused(&hanzo(&["science", "eval", "run", "--mock", "--max-steps", "0"]));
    assert!(err.contains("--max-steps"), "{err}");
}
