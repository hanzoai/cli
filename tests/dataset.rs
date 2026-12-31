//! `hanzo dataset`: no pass without a reference, no invented licence, no file
//! registration on the event-snapshot plane.

use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hanzo"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("HANZO_TELEMETRY", "0")
        .env_remove("HANZO_DATA_MANIFEST")
        .env_remove("HANZO_DATA_REGISTRY")
        .output()
        .expect("execute hanzo binary")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn parsed(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(out)))
}

const ROW: &str = "{\"text\":\"a plain synthetic row about rivers that runs on long enough to be compared at thirteen words\"}\n";

/// A directory holding a licensed corpus and a reference unlike it.
fn workspace(licence: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("corpus")).unwrap();
    std::fs::write(dir.path().join("corpus/rows.jsonl"), ROW).unwrap();
    if licence {
        std::fs::write(
            dir.path().join("corpus/LICENSE"),
            "SPDX-License-Identifier: MIT\n",
        )
        .unwrap();
    }
    std::fs::write(
        dir.path().join("reference.txt"),
        "one two three four five six seven eight nine ten eleven twelve thirteen fourteen\n",
    )
    .unwrap();
    dir
}

#[test]
fn without_a_reference_nothing_passes() {
    let dir = workspace(true);
    let add = run(dir.path(), &["dataset", "add", "corpus", "--json"]);
    assert_eq!(add.status.code(), Some(2), "{}", text(&add));
    let record = parsed(&add);
    assert_eq!(record["decontam_passed"], json!(false));
    assert_eq!(record["decontam_proof_sha256"], json!(null));
    assert!(record["decontam_policy"]
        .as_str()
        .unwrap()
        .contains("not measured: no reference set"));

    for args in [
        ["dataset", "inspect", "--json"].as_slice(),
        ["dataset", "inspect", "corpus", "--json"].as_slice(),
    ] {
        let out = run(dir.path(), args);
        assert_eq!(
            parsed(&out)["decontam_status"],
            json!("NOT_MEASURED"),
            "{args:?}"
        );
    }
    for args in [
        ["dataset", "verify"].as_slice(),
        ["dataset", "verify", "corpus"].as_slice(),
    ] {
        let out = run(dir.path(), args);
        assert_eq!(out.status.code(), Some(2), "{}", text(&out));
        let said = text(&out);
        assert!(said.contains("not measured: no reference set"), "{said}");
        assert!(
            !said.contains("PASS") && !said.contains("VERIFIED"),
            "{said}"
        );
    }
}

#[test]
fn with_a_reference_it_passes() {
    let dir = workspace(true);
    let add = run(
        dir.path(),
        &[
            "dataset",
            "add",
            "corpus",
            "--manifest",
            "reference.txt",
            "--json",
        ],
    );
    assert!(add.status.success(), "{}", text(&add));
    assert_eq!(parsed(&add)["decontam_passed"], json!(true));
    let inspect = run(dir.path(), &["dataset", "inspect", "--json"]);
    assert_eq!(parsed(&inspect)["decontam_status"], json!("PASS"));
    let verify = run(
        dir.path(),
        &["dataset", "verify", "--manifest", "reference.txt"],
    );
    assert!(verify.status.success(), "{}", text(&verify));
    assert!(text(&verify).contains("VERIFIED"));
}

#[test]
fn an_undetected_licence_is_unknown_and_not_compliant() {
    let dir = workspace(false);
    let add = run(
        dir.path(),
        &[
            "dataset",
            "add",
            "corpus",
            "--manifest",
            "reference.txt",
            "--json",
        ],
    );
    assert!(add.status.success(), "{}", text(&add));
    let record = parsed(&add);
    assert_eq!(record["license"], json!("unknown"));
    assert_eq!(record["files"][0]["license"], json!("unknown"));
    for args in [
        ["dataset", "verify", "--manifest", "reference.txt"].as_slice(),
        [
            "dataset",
            "verify",
            "corpus/rows.jsonl",
            "--manifest",
            "reference.txt",
        ]
        .as_slice(),
    ] {
        let out = run(dir.path(), args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("unknown"), "{}", text(&out));
    }
}

/// A server that answers every request 200 and hands back what it was sent.
fn served() -> (String, std::sync::mpsc::Receiver<(String, String)>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let reply = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: 2\r\nconnection: close\r\n\r\n{}";
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
            let body = String::from_utf8(body).unwrap();
            if sent.send((request.trim().to_string(), body)).is_err() {
                break;
            }
        }
    });
    (url, received)
}

#[test]
fn a_remote_record_claims_nothing_that_was_not_measured() {
    let dir = workspace(false);
    let (url, received) = served();
    let remote = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_hanzo"))
            .args(args)
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join(".config"))
            .env("XDG_DATA_HOME", dir.path().join(".local/share"))
            .env("HANZO_TELEMETRY", "0")
            .env("HANZO_API_URL", &url)
            .env("HANZO_API_KEY", "test-key")
            .output()
            .unwrap()
    };
    let next = || {
        received
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
    };

    let add = remote(&["dataset", "add", "corpus", "--remote"]);
    assert_eq!(add.status.code(), Some(2), "{}", text(&add));
    let (line, body) = next();
    assert!(line.starts_with("POST /v1/train/datasets "), "{line}");
    let record: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(record["decontam_passed"], json!(false), "{record}");
    assert_eq!(record["decontam_proof_sha256"], json!(null), "{record}");
    assert_eq!(record["license"], json!("unknown"), "{record}");

    for (args, path) in [
        (
            ["dataset", "inspect", "corpus", "--remote"].as_slice(),
            "GET /v1/train/datasets/corpus ",
        ),
        (
            ["dataset", "list", "--remote"].as_slice(),
            "GET /v1/train/datasets ",
        ),
    ] {
        let out = remote(args);
        assert!(out.status.success(), "{}", text(&out));
        let (line, _) = next();
        assert!(line.starts_with(path), "{line}");
    }
    let help = text(&run(dir.path(), &["dataset", "add", "--help"]));
    assert!(help.contains("/v1/train/datasets"), "{help}");
    assert!(!help.contains("train/artifacts"), "{help}");
}

#[test]
fn audit_is_mounted_with_its_exit_codes() {
    let dir = workspace(true);
    let path = dir.path();
    std::fs::write(path.join("leak.jsonl"), ROW).unwrap();
    let help = text(&run(path, &["dataset", "audit", "--help"]));
    for verb in ["corpus", "contamination", "probes", "thresholds"] {
        assert!(help.contains(verb), "{help}");
    }
    let items = "corpus/rows.jsonl";
    let code = |args: &[&str]| run(path, args).status.code();
    let against = |reference: &str| {
        code(&[
            "dataset",
            "audit",
            "contamination",
            items,
            "--against",
            reference,
        ])
    };
    assert_eq!(code(&["dataset", "audit", "corpus", items]), Some(0));
    assert_eq!(against("leak.jsonl"), Some(1));
    assert_eq!(code(&["dataset", "audit", "contamination", items]), Some(2));
    assert_eq!(
        code(&["dataset", "audit", "corpus", "absent.jsonl"]),
        Some(2)
    );
}

/// A run of the binary with a session pointed at a closed port, so that a
/// command that passes its gates fails on the network and nothing is sent.
fn signed_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hanzo"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("HANZO_TELEMETRY", "0")
        .env("HANZO_API_URL", "http://127.0.0.1:9")
        .env("HANZO_API_KEY", "test-key")
        .env_remove("HANZO_MEMORY_STORE_DIR")
        .output()
        .expect("execute hanzo binary")
}

#[test]
fn no_unmeasured_output_claims_a_pass() {
    let dir = workspace(true);
    let verify = run(dir.path(), &["dataset", "verify", "corpus", "--json"]);
    let report = parsed(&verify);
    assert_eq!(report["verified"], json!(false), "{report}");
    assert_eq!(report["decontam"]["passed"], json!(false), "{report}");
    assert_eq!(report["decontam"]["proof_sha256"], json!(null), "{report}");
}

#[test]
fn filter_without_a_reference_is_not_measured() {
    let dir = workspace(true);
    let filter = run(dir.path(), &["dataset", "filter", "corpus", "--json"]);
    assert_eq!(filter.status.code(), Some(2), "{}", text(&filter));
    let report = parsed(&filter);
    assert_eq!(report["passed"], json!(false), "{report}");
    assert_eq!(report["measured"], json!(false), "{report}");
    let said = text(&run(dir.path(), &["dataset", "filter", "corpus"]));
    assert!(said.contains("not measured: no reference set"), "{said}");
    assert!(!said.contains("PASS"), "{said}");

    let with = ["dataset", "filter", "corpus", "--manifest", "reference.txt"];
    let ok = run(dir.path(), &with);
    assert!(
        ok.status.success() && text(&ok).contains("PASS"),
        "{}",
        text(&ok)
    );
}

#[test]
fn the_certifying_paths_need_a_reference() {
    let dir = workspace(true);
    let row = "{\"text\":\"a plain synthetic row\",\"license\":\"mit\",\"repo_id\":\"o/r\"}\n";
    std::fs::write(dir.path().join("rows.jsonl"), row).unwrap();
    for args in [
        [
            "dataset",
            "filter",
            "rows.jsonl",
            "--out",
            "clean.jsonl",
            "--limit",
            "5",
        ]
        .as_slice(),
        [
            "dataset",
            "filter",
            "rows.jsonl",
            "--out",
            "clean.jsonl",
            "--cert-out",
            "cert.json",
        ]
        .as_slice(),
        ["dataset", "compile", "rows.jsonl", "--out", "bank.hmem"].as_slice(),
    ] {
        let out = run(dir.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
        assert!(
            text(&out).contains("not measured: no reference set"),
            "{}",
            text(&out)
        );
    }
    for written in ["clean.jsonl", "cert.json", "bank.hmem"] {
        assert!(!dir.path().join(written).exists(), "{written} was written");
    }
}

#[test]
fn a_bank_built_without_a_reference_says_so_and_cannot_be_published() {
    let dir = workspace(true);
    let build = run(
        dir.path(),
        &["memory", "build", "kb", "--from", "corpus", "--json"],
    );
    assert_eq!(build.status.code(), Some(2), "{}", text(&build));
    assert!(text(&build).contains("not measured: no reference set"));
    let manifest =
        std::fs::read_to_string(dir.path().join(".hanzo/memory/packages/kb.manifest.json"))
            .unwrap_or_else(|e| panic!("{e}: {}", text(&build)));
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(manifest["decontam_passed"], json!(false), "{manifest}");
    assert_eq!(manifest["decontam_proof_sha256"], json!(null), "{manifest}");
    let publish = signed_in(dir.path(), &["memory", "publish", "kb"]);
    assert_eq!(publish.status.code(), Some(2), "{}", text(&publish));
    assert!(
        text(&publish).contains("not measured"),
        "{}",
        text(&publish)
    );

    let measured = run(
        dir.path(),
        &[
            "memory",
            "build",
            "ok",
            "--from",
            "corpus",
            "--manifest",
            "reference.txt",
        ],
    );
    assert!(measured.status.success(), "{}", text(&measured));
    let publish = signed_in(dir.path(), &["memory", "publish", "ok"]);
    assert!(
        !text(&publish).contains("not measured"),
        "{}",
        text(&publish)
    );
    assert!(!text(&publish).contains("decontam"), "{}", text(&publish));
}

/// A bank made before: its certificate names only the built-in sentences.
#[test]
fn an_earlier_certificate_from_nothing_is_not_published() {
    let dir = workspace(true);
    let meta = json!({
        "bank_id": "old", "license": "mit", "decontam_passed": true,
        "decontam_manifest": "gpqa-exclusion-manifest-v1",
        "decontam_proof_sha256": "a".repeat(64),
    })
    .to_string();
    let mut bytes = b"HMEM".to_vec();
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&(meta.len() as u64).to_le_bytes());
    bytes.extend_from_slice(meta.as_bytes());
    std::fs::write(dir.path().join("old.hmem"), bytes).unwrap();
    let out = signed_in(dir.path(), &["memory", "publish", "old.hmem"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("not measured"), "{}", text(&out));
}

#[test]
fn memory_build_invents_no_licence() {
    let dir = workspace(false);
    let base = [
        "memory",
        "build",
        "kb",
        "--from",
        "corpus",
        "--manifest",
        "reference.txt",
    ];
    let out = run(dir.path(), &base);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("unknown"), "{}", text(&out));
    // A plan makes nothing, so it needs no licence.
    let plan = run(dir.path(), &[&base[..], &["--dry-run"]].concat());
    assert!(plan.status.success(), "{}", text(&plan));
    let named = run(dir.path(), &[&base[..], &["--license", "mit"]].concat());
    assert!(named.status.success(), "{}", text(&named));
}

/// Every command that can say PASS or write a proof, over `corpus` against the
/// reference file `reference`: none may.
fn nothing_passes(dir: &Path, corpus: &str, reference: &str, more: &[&str]) {
    let calls: [Vec<&str>; 4] = [
        vec!["dataset", "add", corpus, "--manifest", reference, "--json"],
        vec!["dataset", "verify", corpus, "--manifest", reference],
        [
            &[
                "dataset",
                "filter",
                corpus,
                "--manifest",
                reference,
                "--json",
            ][..],
            more,
        ]
        .concat(),
        vec![
            "memory",
            "build",
            "kb",
            "--from",
            corpus,
            "--manifest",
            reference,
            "--license",
            "mit",
        ],
    ];
    for args in &calls {
        if args[1] != "filter" && !more.is_empty() {
            continue;
        }
        let out = run(dir, args);
        let said = text(&out);
        assert_eq!(out.status.code(), Some(2), "{reference} {args:?}: {said}");
        assert!(
            !said.contains("PASS") && !said.contains("VERIFIED "),
            "{args:?}: {said}"
        );
        if args[1] == "filter" {
            assert_eq!(parsed(&out)["proof_sha256"], json!(null), "{said}");
        }
    }
}

#[test]
fn a_reference_that_holds_nothing_to_compare_is_not_a_reference() {
    let dir = workspace(true);
    for (name, body) in [("z.txt", "zzz\n"), ("x.jsonl", "{\"text\":\"x\"}\n")] {
        std::fs::write(dir.path().join(name), body).unwrap();
        nothing_passes(dir.path(), "corpus/rows.jsonl", name, &[]);
    }
}

#[test]
fn a_corpus_with_nothing_to_compare_does_not_pass() {
    let dir = workspace(true);
    std::fs::write(dir.path().join("LICENSE"), "SPDX-License-Identifier: MIT\n").unwrap();
    std::fs::write(dir.path().join("empty.jsonl"), "").unwrap();
    std::fs::write(dir.path().join("marks.jsonl"), "{\"text\":\"!!!\"}\n").unwrap();
    for corpus in ["empty.jsonl", "marks.jsonl"] {
        nothing_passes(dir.path(), corpus, "reference.txt", &[]);
    }
    // Identical corpus and reference, at a length neither has: found, not passed.
    let same = "corpus/rows.jsonl";
    let out = run(
        dir.path(),
        &[
            "dataset",
            "filter",
            same,
            "--manifest",
            same,
            "--ngram",
            "1000",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("PASS"), "{}", text(&out));
}

#[test]
fn a_decontam_directory_without_an_ngram_certifies_nothing() {
    let dir = workspace(true);
    std::fs::create_dir(dir.path().join("bench")).unwrap();
    std::fs::write(dir.path().join("bench/a.jsonl"), "{\"question\":\"zzz\"}\n").unwrap();
    std::fs::write(
        dir.path().join("rows.jsonl"),
        "{\"text\":\"a plain synthetic row\",\"license\":\"mit\",\"repo_id\":\"o/r\"}\n",
    )
    .unwrap();
    for args in [
        [
            "dataset",
            "filter",
            "rows.jsonl",
            "--out",
            "c.jsonl",
            "--decontam-dir",
            "bench",
        ]
        .as_slice(),
        [
            "dataset",
            "compile",
            "rows.jsonl",
            "--out",
            "b.hmem",
            "--decontam-dir",
            "bench",
        ]
        .as_slice(),
    ] {
        let out = run(dir.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
    }
    assert!(!dir.path().join("c.jsonl").exists() && !dir.path().join("b.hmem").exists());
    // With an item long enough, the certificate carries what justified it.
    std::fs::write(
        dir.path().join("bench/a.jsonl"),
        "{\"question\":\"one two three four five six seven eight nine ten eleven twelve thirteen fourteen\"}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("rows.jsonl"),
        "{\"question\":\"a plain synthetic row about rivers that runs on long enough to be compared here\",\
         \"license\":\"mit\",\"repo_id\":\"o/r\"}\n",
    )
    .unwrap();
    let out = run(
        dir.path(),
        &[
            "dataset",
            "filter",
            "rows.jsonl",
            "--out",
            "c.jsonl",
            "--decontam-dir",
            "bench",
            "--cert-out",
            "cert.json",
            "--json",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let cert = std::fs::read_to_string(dir.path().join("cert.json")).unwrap();
    let cert: Value = serde_json::from_str(&cert).unwrap();
    for value in [&parsed(&out)["comparison"], &cert["comparison"]] {
        assert!(value["rows_comparable"].as_u64().unwrap() > 0, "{value}");
    }
}

#[test]
fn a_pass_carries_the_counts_that_justify_it() {
    let dir = workspace(true);
    let out = run(
        dir.path(),
        &[
            "dataset",
            "filter",
            "corpus",
            "--manifest",
            "reference.txt",
            "--json",
        ],
    );
    let report = parsed(&out);
    for count in ["records_scanned", "rows_comparable", "exclusion_ngrams"] {
        assert!(report[count].as_u64().unwrap() > 0, "{count}: {report}");
    }
    let add = run(
        dir.path(),
        &[
            "dataset",
            "add",
            "corpus",
            "--manifest",
            "reference.txt",
            "--json",
        ],
    );
    let comparison = &parsed(&add)["comparison"];
    for count in ["rows_scanned", "rows_comparable", "reference_ngrams"] {
        assert!(
            comparison[count].as_u64().unwrap() > 0,
            "{count}: {comparison}"
        );
    }
}

/// The registry as the released CLI reads it: every field it requires, and the
/// proof as text.
#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct Released {
    name: String,
    path: String,
    manifest_path: String,
    domain: String,
    quant: String,
    size_bytes: u64,
    sha256: String,
    dataset_sha256: String,
    license: String,
    decontam_policy: String,
    decontam_passed: bool,
    decontam_proof_sha256: String,
    built_at: String,
}

#[test]
fn the_released_cli_can_still_read_the_registry() {
    let dir = workspace(true);
    run(dir.path(), &["memory", "build", "kb", "--from", "corpus"]);
    let raw = std::fs::read_to_string(dir.path().join(".hanzo/memory/registry.json")).unwrap();
    let registry: Value = serde_json::from_str(&raw).unwrap();
    let entry: Released = serde_json::from_value(registry["packages"]["kb"].clone())
        .unwrap_or_else(|e| panic!("{e}: {raw}"));
    assert!(!entry.decontam_passed && entry.decontam_proof_sha256.is_empty());
}

/// Records as the released CLI wrote them.
fn old_records(dir: &Path) {
    let file = dir.join("corpus/rows.jsonl");
    let record = |name: &str, policy: &str, license: &str, detected: bool| {
        json!({
            "name": name, "path": file, "sha256": sha(&file), "size_bytes": ROW.len(),
            "file_count": 1, "record_count": 1, "license": license,
            "license_detected": detected, "files": [], "decontam_policy": policy,
            "decontam_passed": true, "decontam_proof_sha256": "a".repeat(64),
            "registered_at": "2026-01-01T00:00:00Z",
        })
    };
    let canary = "pure-rust-13gram:gpqa-exclusion-manifest-v1";
    let entries = json!({
        "canary": record("canary", canary, "mit", true),
        "uncounted": record("uncounted", "pure-rust-13gram:some.txt", "mit", true),
        "assumed": record("assumed", canary, "apache-2.0", false),
        "detected": record("detected", canary, "apache-2.0", true),
    });
    std::fs::create_dir_all(dir.join(".hanzo/data")).unwrap();
    std::fs::write(
        dir.join(".hanzo/data/manifest.json"),
        json!({"version": 1, "updated_at": "", "entries": entries}).to_string(),
    )
    .unwrap();
    let mut package = record("kb", "dual-13gram-embedding:x", "apache-2.0", false);
    for (key, value) in [
        ("manifest_path", json!("kb.manifest.json")),
        ("domain", json!("general")),
        ("quant", json!("int4")),
        ("dataset_sha256", json!("b".repeat(64))),
        ("built_at", json!("2026-01-01T00:00:00Z")),
    ] {
        package[key] = value;
    }
    std::fs::create_dir_all(dir.join(".hanzo/memory")).unwrap();
    std::fs::write(
        dir.join(".hanzo/memory/registry.json"),
        json!({"version": 1, "updated_at": "", "packages": {"kb": package}}).to_string(),
    )
    .unwrap();
}

fn sha(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn old_entries_do_not_keep_their_pass() {
    let dir = workspace(true);
    old_records(dir.path());
    let listed = parsed(&run(dir.path(), &["dataset", "list", "--json"]));
    for entry in listed.as_array().unwrap() {
        assert_eq!(entry["decontam_passed"], json!(false), "{entry}");
        assert_eq!(entry["decontam_status"], json!("NOT_MEASURED"), "{entry}");
        assert_eq!(entry["decontam_proof_sha256"], json!(null), "{entry}");
    }
    let table = text(&run(dir.path(), &["dataset", "list"]));
    assert!(
        table.contains("NOT_MEASURED") && !table.contains("PASS"),
        "{table}"
    );

    let packages = parsed(&run(dir.path(), &["memory", "list", "--json"]));
    let package = &packages["packages"][0];
    assert_eq!(package["decontam_passed"], json!(false), "{package}");
    assert_eq!(
        package["decontam_status"],
        json!("NOT_MEASURED"),
        "{package}"
    );
    assert_eq!(package["license"], json!("unverified"), "{package}");
    let table = text(&run(dir.path(), &["memory", "list"]));
    assert!(
        table.contains("NOT_MEASURED") && table.contains("unverified"),
        "{table}"
    );
}

#[test]
fn an_assumed_licence_does_not_verify() {
    let dir = workspace(true);
    old_records(dir.path());
    let listed = parsed(&run(dir.path(), &["dataset", "list", "--json"]));
    let license = |name: &str| {
        let entries = listed.as_array().unwrap();
        entries.iter().find(|e| e["name"] == name).unwrap()["license"].clone()
    };
    assert_eq!(license("assumed"), json!("unverified"));
    assert_eq!(license("detected"), json!("apache-2.0"));
    let with = ["--manifest", "reference.txt"];
    let verify = |name: &str| {
        run(
            dir.path(),
            &[&["dataset", "verify", name][..], &with].concat(),
        )
    };
    let assumed = verify("assumed");
    assert_eq!(assumed.status.code(), Some(1), "{}", text(&assumed));
    assert!(text(&assumed).contains("unverified"), "{}", text(&assumed));
    let detected = verify("detected");
    assert!(detected.status.success(), "{}", text(&detected));
}

#[test]
fn a_dry_run_says_what_would_be_refused() {
    let dir = workspace(false);
    run(
        dir.path(),
        &["dataset", "add", "corpus", "--manifest", "reference.txt"],
    );
    let plan = run(
        dir.path(),
        &["memory", "build", "kb", "--dry-run", "--json"],
    );
    assert!(plan.status.success(), "{}", text(&plan));
    let said = text(&plan);
    assert!(
        said.contains("would refuse") && said.contains("unknown"),
        "{said}"
    );
    parsed(&plan);
}

const LONG: &str =
    "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";

fn rows(dir: &Path, name: &str, texts: &[&str]) {
    let body: String = texts
        .iter()
        .map(|t| format!("{}\n", json!({"text": t})))
        .collect();
    std::fs::write(dir.join(name), body).unwrap();
}

/// One row in ten compared is not a check of the set.
#[test]
fn a_pass_needs_most_rows_compared() {
    let dir = workspace(true);
    let marks = ["!!!"; 9];
    let one = "a plain synthetic row about rivers that runs on long enough to be compared at thirteen words";
    rows(dir.path(), "thin.jsonl", &[&[one][..], &marks].concat());
    let base = [
        "dataset",
        "filter",
        "thin.jsonl",
        "--manifest",
        "reference.txt",
        "--json",
    ];
    let out = run(dir.path(), &base);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        text(&out).contains("only 1 of 10 rows could be compared at n = 13"),
        "{}",
        text(&out)
    );
    assert!(text(&out).contains("--ngram") && text(&out).contains("dataset audit contamination"));
    assert_eq!(parsed(&out)["proof_sha256"], json!(null));
    let low = run(
        dir.path(),
        &[&base[..], &["--min-coverage", "0.1"]].concat(),
    );
    assert!(low.status.success(), "{}", text(&low));
    let report = parsed(&low);
    assert_eq!(report["min_coverage"], json!(0.1), "{report}");
    assert_eq!(report["coverage"], json!(0.1), "{report}");
    for args in [
        [
            "dataset",
            "verify",
            "thin.jsonl",
            "--manifest",
            "reference.txt",
            "--license",
            "mit",
        ]
        .as_slice(),
        [
            "dataset",
            "add",
            "thin.jsonl",
            "--manifest",
            "reference.txt",
            "--license",
            "mit",
        ]
        .as_slice(),
        [
            "memory",
            "build",
            "kb",
            "--from",
            "thin.jsonl",
            "--manifest",
            "reference.txt",
            "--license",
            "mit",
        ]
        .as_slice(),
    ] {
        let out = run(dir.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
        assert!(
            text(&out).contains("only 1 of 10"),
            "{args:?}: {}",
            text(&out)
        );
    }
    let bad = run(
        dir.path(),
        &[&base[..], &["--min-coverage", "1.5"]].concat(),
    );
    assert!(!bad.status.success() && !text(&bad).contains("PASS"));
}

/// The harness's matcher skips short rows, so they do not count there.
#[test]
fn the_certifying_paths_need_coverage_too() {
    let dir = workspace(true);
    std::fs::create_dir(dir.path().join("bench")).unwrap();
    std::fs::write(
        dir.path().join("bench/a.jsonl"),
        format!("{}\n", json!({"question": LONG})),
    )
    .unwrap();
    let row = |q: String| {
        format!(
            "{}\n",
            json!({"question": q, "license": "mit", "repo_id": "o/r"})
        )
    };
    let mut body = row(
        "a plain synthetic row about rivers that runs on long enough to be compared here".into(),
    );
    for i in 0..9 {
        body += &row(format!("short row {i}"));
    }
    std::fs::write(dir.path().join("rows.jsonl"), body).unwrap();
    for base in [
        [
            "dataset",
            "filter",
            "rows.jsonl",
            "--out",
            "c.jsonl",
            "--decontam-dir",
            "bench",
        ],
        [
            "dataset",
            "compile",
            "rows.jsonl",
            "--out",
            "c.hmem",
            "--decontam-dir",
            "bench",
        ],
    ] {
        let out = run(dir.path(), &base);
        assert_eq!(out.status.code(), Some(2), "{base:?}: {}", text(&out));
        assert!(text(&out).contains("only 1 of 10"), "{}", text(&out));
        let low = run(
            dir.path(),
            &[&base[..], &["--min-coverage", "0.1"]].concat(),
        );
        assert!(low.status.success(), "{base:?}: {}", text(&low));
        assert!(text(&low).contains("record fields"), "{}", text(&low));
    }
}

#[test]
fn short_rows_are_compared_as_runs_of_words() {
    let dir = workspace(true);
    rows(dir.path(), "inside.jsonl", &["three four five"]);
    rows(dir.path(), "apart.jsonl", &["five four three"]);
    let verify = |corpus: &str| {
        run(
            dir.path(),
            &[
                "dataset",
                "verify",
                corpus,
                "--manifest",
                "reference.txt",
                "--license",
                "mit",
            ],
        )
    };
    let inside = verify("inside.jsonl");
    assert_eq!(inside.status.code(), Some(1), "{}", text(&inside));
    assert!(text(&inside).contains("contaminated"), "{}", text(&inside));
    let apart = verify("apart.jsonl");
    assert!(apart.status.success(), "{}", text(&apart));
}

#[test]
fn a_json_row_is_matched_by_its_text_field() {
    let dir = workspace(true);
    let broken = LONG.replace(' ', "\n");
    rows(dir.path(), "lines.jsonl", &[&broken]);
    let filter = |args: &[&str]| {
        run(
            dir.path(),
            &[
                &["dataset", "filter", "--manifest", "reference.txt"][..],
                args,
            ]
            .concat(),
        )
    };
    let found = filter(&["lines.jsonl", "--json"]);
    assert_eq!(found.status.code(), Some(1), "{}", text(&found));
    assert_eq!(parsed(&found)["matched"], json!("field \"text\""));
    let body = format!("{}\n", json!({"body": broken, "note": "x"}));
    std::fs::write(dir.path().join("body.jsonl"), body).unwrap();
    assert_eq!(
        filter(&["body.jsonl", "--text", "body"]).status.code(),
        Some(1)
    );
    let raw = filter(&["body.jsonl"]);
    assert!(text(&raw).contains("matched raw lines"), "{}", text(&raw));
    let typo = filter(&["body.jsonl", "--text", "bdoy"]);
    assert_eq!(typo.status.code(), Some(2), "{}", text(&typo));
    assert!(
        text(&typo).contains("bdoy") && !text(&typo).contains("PASS"),
        "{}",
        text(&typo)
    );
}
