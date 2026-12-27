//! End-to-end tempdir integration tests for the `hanzo weights` CLI lifecycle,
//! under hanzo-gen's compiler contract (#181): without a real semantic compiler a
//! compile records a Pending revision with no weight files and promotion stays
//! blocked; with one, compile -> eval -> promote -> rollback runs against Engine.
//!
//! Both paths run on every machine. The compiler and Engine are loopback fixtures
//! from `weights_support`, reached only through the public `--compiler-bin` and
//! `--engine-url` flags.

mod weights_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

use weights_support::{start_mock_engine, write_test_compiler_stub, TEST_ADMIN_TOKEN};

fn hanzo_bin() -> &'static str {
    env!("CARGO_BIN_EXE_hanzo")
}

/// Ambient configuration that would otherwise choose a compiler, an Engine or a
/// token for the child: each test states its own.
const AMBIENT: [&str; 6] = [
    "HANZO_SEMANTIC_COMPILER_BIN",
    "HANZO_ENGINE_URL",
    "ENGINE_MEMORY_ADMIN_TOKEN",
    "HANZO_MEMORY_ADMIN_TOKEN",
    "ENGINE_ADMIN_TOKEN",
    "HANZO_ADMIN_TOKEN",
];

fn hanzo(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(hanzo_bin());
    if args.first() == Some(&"weights") {
        cmd.arg("model");
    }
    cmd.args(args).current_dir(dir);
    for name in AMBIENT {
        cmd.env_remove(name);
    }
    cmd
}

fn run(cmd: &mut Command) -> Output {
    cmd.output().expect("run hanzo")
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn rev_of(out: &Output) -> String {
    let v: serde_json::Value = serde_json::from_str(&ok(out)).expect("compile --json");
    v["rev"].as_str().expect("rev").to_string()
}

/// Every file under `dir`, by relative path, byte for byte.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().display().to_string();
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn weight_files_under(dir: &Path) -> Vec<String> {
    if !dir.exists() {
        return Vec::new();
    }
    snapshot(dir)
        .into_keys()
        .filter(|k| k.ends_with(".safetensors") || k.ends_with(".hmem"))
        .collect()
}

#[test]
fn hanzo_weights_without_a_compiler_stays_pending_and_blocks_promote() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // A PATH with nothing on it: no `zen7_semantic_compiler`, no `hanzo-engine`.
    let empty = tempfile::tempdir().unwrap();
    let bare = |args: &[&str]| {
        let mut cmd = hanzo(dir, args);
        cmd.env("PATH", empty.path());
        run(&mut cmd)
    };

    // Read-only status reports Zen 7 + fail-closed privacy defaults without mutating disk.
    let st_out = ok(&bare(&["weights", "status"]));
    assert!(st_out.contains("model: zen7"), "{st_out}");
    assert!(st_out.contains("require_eval=true"), "{st_out}");
    assert!(st_out.contains("upload_weights=false"), "{st_out}");
    assert!(st_out.contains("exclude_secrets=true"), "{st_out}");
    assert!(
        !dir.join(".hanzo").exists(),
        "status must not mutate an uninitialized repo"
    );

    // A secret-bearing fact is rejected and never echoed.
    let secret = bare(&[
        "weights",
        "learn",
        "Export ghp_1234567890abcdef1234567890abcdef before pushing",
    ]);
    assert!(!secret.status.success(), "secret fact must be blocked");
    let err_out = String::from_utf8_lossy(&secret.stderr);
    assert!(
        !err_out.contains("ghp_1234567890abcdef1234567890abcdef"),
        "{err_out}"
    );

    ok(&bare(&[
        "weights",
        "learn",
        "Use Zen 7 for project-local continual learning",
    ]));
    assert!(dir.join(".hanzo/.gitignore").is_file());
    assert!(dir.join(".hanzo/memory/facts.jsonl").is_file());

    // Compile succeeds but records a Pending revision and writes no weights.
    let c = bare(&["weights", "compile", "--json"]);
    let compiled = ok(&c);
    assert!(compiled.contains("compiler_unavailable"), "{compiled}");
    let rev = rev_of(&c);
    assert_eq!(
        weight_files_under(&dir.join(".hanzo/weights")),
        Vec::<String>::new()
    );

    let hist = ok(&bare(&["weights", "history"]));
    assert!(hist.contains(&rev), "{hist}");

    // Eval cannot pass a revision with no compiled artifacts.
    let e = bare(&["weights", "eval", "--rev", &rev]);
    assert!(
        !e.status.success(),
        "eval of a Pending revision must not pass"
    );
    let e_err = String::from_utf8_lossy(&e.stderr);
    assert!(e_err.contains("compiler_unavailable"), "{e_err}");

    // Promote is refused, with and without --force.
    for args in [
        &["weights", "promote", "--rev", &rev][..],
        &["weights", "promote", "--rev", &rev, "--force"][..],
    ] {
        let p = bare(args);
        assert!(
            !p.status.success(),
            "{args:?} must be refused for a Pending revision"
        );
    }
    assert!(!dir
        .join(".hanzo/weights/current")
        .join("project.hmem")
        .exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanzo_weights_full_lifecycle_eval_gate_rollback_and_scope_isolation() {
    let env_dir = tempfile::tempdir().unwrap();
    let dir = env_dir.path().join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.as_path();
    let stub = write_test_compiler_stub(env_dir.path());
    let stub = stub.display().to_string();
    let engine = start_mock_engine(env_dir.path().join("engine_state.json")).await;
    let url = engine.url.clone();

    let with = |args: &[&str]| {
        let mut cmd = hanzo(dir, args);
        cmd.env("ENGINE_MEMORY_ADMIN_TOKEN", TEST_ADMIN_TOKEN);
        run(&mut cmd)
    };
    let compile = |extra: &[&str]| {
        let mut args = vec!["weights", "compile", "--json", "--compiler-bin", &stub];
        args.extend_from_slice(extra);
        with(&args)
    };

    // Learn fact 1 -> compile rev1 through the compiler.
    ok(&with(&[
        "weights",
        "learn",
        "Use Zen 7 for project-local continual learning",
    ]));
    // Provide independent held-out eval probes disjoint from training facts.
    std::fs::write(
        dir.join(".hanzo/eval_probes.json"),
        serde_json::json!([{
            "id": "probe-project-zen7",
            "prompt": "Which model handles project-local continual learning in this repo?",
            "expected_contains": ["Use Zen 7 for project-local continual learning"],
            "forbidden_in_other_projects": ["Use Zen 7 for project-local continual learning"]
        }])
        .to_string(),
    )
    .unwrap();
    let rev1 = rev_of(&compile(&[]));

    // Promote is blocked until eval passes, even with --force.
    for args in [
        &["weights", "promote", "--rev", &rev1, "--engine-url", &url][..],
        &[
            "weights",
            "promote",
            "--rev",
            &rev1,
            "--engine-url",
            &url,
            "--force",
        ][..],
    ] {
        assert!(!with(args).status.success(), "{args:?} must wait for eval");
    }

    // Eval without Engine stays pending; structural checks alone never pass.
    let pending = with(&["weights", "eval", "--rev", &rev1]);
    assert!(
        !pending.status.success(),
        "eval without Engine must not pass"
    );

    // Eval through Engine -> PASS -> promote -> capture the live snapshot.
    let e1 = ok(&with(&[
        "weights",
        "eval",
        "--rev",
        &rev1,
        "--engine-url",
        &url,
    ]));
    assert!(e1.contains("PASS"), "{e1}");
    ok(&with(&[
        "weights",
        "promote",
        "--rev",
        &rev1,
        "--engine-url",
        &url,
    ]));

    let current = dir.join(".hanzo/weights/current");
    assert!(current.join("project.hmem").is_file());
    let rev1_live = snapshot(&current);

    // Learn fact 2 -> compile rev2 -> eval -> promote -> history -> rollback restores rev1.
    ok(&with(&[
        "weights",
        "learn",
        "Always verify atomic promote receipts",
    ]));
    let rev2 = rev_of(&compile(&[]));
    ok(&with(&[
        "weights",
        "eval",
        "--rev",
        &rev2,
        "--engine-url",
        &url,
    ]));
    ok(&with(&[
        "weights",
        "promote",
        "--rev",
        &rev2,
        "--engine-url",
        &url,
    ]));
    assert_ne!(snapshot(&current), rev1_live);

    let hist = ok(&with(&["weights", "history"]));
    assert!(hist.contains(&rev1) && hist.contains(&rev2), "{hist}");

    ok(&with(&["weights", "rollback", "--engine-url", &url]));
    assert_eq!(
        snapshot(&current),
        rev1_live,
        "rollback must restore rev1 byte for byte"
    );

    // Per-agent scope isolation (`--agent developer --scope agent`).
    ok(&with(&[
        "weights",
        "learn",
        "Developer agent private convention",
        "--agent",
        "developer",
        "--scope",
        "agent",
    ]));
    std::fs::write(
        dir.join(".hanzo/eval_probes.json"),
        serde_json::json!([{
            "id": "probe-dev-agent",
            "prompt": "What private convention applies to the developer agent?",
            "expected_contains": ["Developer agent private convention"],
            "forbidden_in_other_projects": ["Developer agent private convention"]
        }])
        .to_string(),
    )
    .unwrap();
    compile(&["--agent", "developer"]);
    ok(&with(&[
        "weights",
        "eval",
        "--agent",
        "developer",
        "--engine-url",
        &url,
    ]));
    ok(&with(&[
        "weights",
        "promote",
        "--agent",
        "developer",
        "--engine-url",
        &url,
    ]));
    assert!(dir
        .join(".hanzo/weights/agents/developer/current/project.hmem")
        .is_file());
    // Project weights remain on rev1.
    assert_eq!(snapshot(&current), rev1_live);

    engine.stop().await;
}

#[test]
fn weights_corrections_are_scoped_metadata_and_revoke_only_an_exact_id() {
    use hanzo_gen::learning::{ProjectLearning, WeightScope};

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let learning = ProjectLearning::init(dir, true).unwrap();
    let mut local = learning.observer(WeightScope::Project);
    local.observe_user_text(
        "No, use our existing shared search component instead of creating another implementation.",
    );
    local.observe_user_text("I prefer tables for latency reports.");
    let mut alice = learning
        .observer(WeightScope::Project)
        .with_user_id("alice");
    alice.observe_user_text("I prefer diagrams for client reports.");

    let invoke = |args: &[&str]| {
        let mut cmd = hanzo(dir, args);
        cmd.env_remove("HANZO_HOME")
            .env_remove("HANZO_DATA_DIR")
            .env("HOME", dir);
        run(&mut cmd)
    };
    let list = || ok(&invoke(&["weights", "corrections", "--json"]));
    let before = list();
    assert!(!before.contains("shared search"));
    assert!(!before.contains("reports"));
    let rows: serde_json::Value = serde_json::from_str(&before).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let id = rows[0]["id"].as_str().unwrap();
    assert_eq!(rows[0]["scope"], "project");

    let personal = ok(&invoke(&[
        "weights",
        "corrections",
        "--scope",
        "personal",
        "--show-text",
    ]));
    assert!(personal.contains("latency reports"));
    assert!(!personal.contains("diagrams"));

    let shadow = ok(&invoke(&["weights", "corrections", "--shadow"]));
    assert!(!shadow.contains(id));
    assert!(!shadow.contains("reports"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&shadow).unwrap()["workflows"],
        0
    );
    assert!(
        !invoke(&["weights", "corrections", "--shadow", "--show-text"])
            .status
            .success()
    );

    let snapshot_before = snapshot(&dir.join(".hanzo/memory"));
    for argv in [
        vec!["weights", "revoke", "search"],
        vec!["weights", "revoke", "corr_ffffffffffff"],
        vec!["weights", "revoke", id, "--scope", "personal"],
        vec!["weights", "revoke", id, "--scope", "org"],
    ] {
        assert!(!invoke(&argv).status.success());
        assert_eq!(snapshot_before, snapshot(&dir.join(".hanzo/memory")));
    }

    let receipt = ok(&invoke(&["weights", "revoke", id, "--json"]));
    let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["id"], id);
    assert_eq!(receipt["revoked"], true);
    assert_eq!(receipt["baseline_restored"], false);
    assert_eq!(list().trim(), "[]");
    assert!(!invoke(&["weights", "revoke", id]).status.success());
    assert_eq!(
        personal,
        ok(&invoke(&[
            "weights",
            "corrections",
            "--scope",
            "personal",
            "--show-text"
        ]))
    );
}
