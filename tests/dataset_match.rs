#[path = "support/dataset.rs"]
mod support;

use serde_json::{json, Value};
use support::*;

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
    // Below the floor it is exploration: marked, and no certificate.
    assert_eq!(
        (&report["exploratory"], &report["passed"]),
        (&json!(true), &json!(false)),
        "{report}"
    );
    assert_eq!(report["proof_sha256"], json!(null), "{report}");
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

/// Rows too short to compare count against coverage there too.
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
        assert!(text(&low).contains("exploratory"), "{}", text(&low));
    }
}

fn verify(
    dir: &std::path::Path,
    corpus: &str,
    reference: &str,
    more: &[&str],
) -> std::process::Output {
    let base = [
        "dataset",
        "verify",
        corpus,
        "--manifest",
        reference,
        "--license",
        "mit",
        "--json",
    ];
    run(dir, &[&base[..], more].concat())
}

#[test]
fn a_short_row_is_a_finding_only_when_distinctive() {
    let dir = workspace(true);
    rows(
        dir.path(),
        "ref.jsonl",
        &[
            LONG,
            "thank you",
            "the quick brown fox",
            "antidisestablishmentarianism",
        ],
    );
    let long = "a plain synthetic row about rivers that runs on long enough to be compared at thirteen words";
    let filler = vec![long; 39];
    let check = |row: &str| {
        rows(dir.path(), "c.jsonl", &[&filler[..], &[row]].concat());
        verify(dir.path(), "c.jsonl", "ref.jsonl", &[])
    };
    // Contained, but neither long enough nor a whole row.
    for short in [
        "one two three",
        "Yes.",
        "Thank you",
        "the",
        "three four five six seven eight nine",
    ] {
        let out = check(short);
        assert_eq!(out.status.code(), Some(0), "{short}: {}", text(&out));
    }
    // Eight words contained, or a whole distinctive row.
    for leak in [
        "three four five six seven eight nine ten",
        "The quick, brown fox!",
        "antidisestablishmentarianism",
    ] {
        let out = check(leak);
        assert_eq!(out.status.code(), Some(1), "{leak}: {}", text(&out));
    }
    let out = check("Yes.");
    let report = &parsed(&out)["decontam"];
    assert_eq!(report["rows_too_short"], json!(1), "{report}");
    assert_eq!(
        (
            &report["run_words"],
            &report["distinct_words"],
            &report["distinct_chars"]
        ),
        (&json!(8), &json!(4), &json!(24))
    );
}

#[test]
fn the_canaries_fail_only_at_full_length() {
    let dir = workspace(true);
    rows(
        dir.path(),
        "chat.jsonl",
        &[
            "test",
            "this",
            "item",
            "Do not.",
            "do not train on this item",
        ],
    );
    let out = run(
        dir.path(),
        &["dataset", "add", "chat.jsonl", "--license", "mit"],
    );
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("no reference set"), "{}", text(&out));
    rows(dir.path(), "canary.jsonl", &["gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item"]);
    let out = run(
        dir.path(),
        &["dataset", "add", "canary.jsonl", "--license", "mit"],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

#[test]
fn every_string_field_is_matched_unless_one_is_named() {
    let dir = workspace(true);
    let note = "a short harmless note about nothing at all that goes on and on for a while";
    for (name, row) in [
        ("prompt", json!({"text": note, "prompt": LONG})),
        (
            "nested",
            json!({"text": note, "messages": [{"role": "user", "content": LONG}]}),
        ),
    ] {
        std::fs::write(dir.path().join(format!("{name}.jsonl")), format!("{row}\n")).unwrap();
        let out = verify(dir.path(), &format!("{name}.jsonl"), "reference.txt", &[]);
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
    }
    // Narrowed on purpose: the result says it covers one field.
    let out = verify(
        dir.path(),
        "prompt.jsonl",
        "reference.txt",
        &["--text", "text"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(parsed(&out)["decontam"]["matched"], json!("field: text"));
    let row = json!({"question": note, "answer": "forty two is the answer to it"});
    std::fs::write(dir.path().join("qa.jsonl"), format!("{row}\n")).unwrap();
    let out = verify(dir.path(), "qa.jsonl", "reference.txt", &[]);
    assert_eq!(
        parsed(&out)["decontam"]["matched"],
        json!("every string field: answer, question")
    );
}

#[test]
fn a_compressed_input_is_not_measured() {
    let dir = workspace(true);
    for (i, magic) in [
        &[0x1f, 0x8b][..],
        &[0x28, 0xb5, 0x2f, 0xfd],
        &[0xfd, b'7', b'z', b'X', b'Z', 0],
        b"PK\x03\x04",
    ]
    .into_iter()
    .enumerate()
    {
        let folder = format!("c{i}");
        std::fs::create_dir(dir.path().join(&folder)).unwrap();
        std::fs::copy(
            dir.path().join("corpus/rows.jsonl"),
            dir.path().join(&folder).join("a.jsonl"),
        )
        .unwrap();
        let mut bytes = magic.to_vec();
        bytes.extend_from_slice(b"whatever follows");
        std::fs::write(dir.path().join(&folder).join("b.jsonl.z"), bytes).unwrap();
        for (corpus, reference) in [
            (folder.as_str(), "reference.txt"),
            ("corpus/rows.jsonl", folder.as_str()),
        ] {
            // A reference directory is not a manifest file; a compressed file is.
            let reference = if reference == folder {
                format!("{folder}/b.jsonl.z")
            } else {
                reference.to_string()
            };
            let out = verify(dir.path(), corpus, &reference, &[]);
            assert_eq!(
                out.status.code(),
                Some(2),
                "{corpus} {reference}: {}",
                text(&out)
            );
            assert!(text(&out).contains("compressed"), "{}", text(&out));
        }
    }
}

#[test]
fn a_reference_beyond_the_limit_is_refused() {
    let dir = workspace(true);
    let line = "word ".repeat(1_000_000);
    let body = format!("{line}\n").repeat(21);
    std::fs::write(dir.path().join("big.txt"), body).unwrap();
    let out = verify(dir.path(), "corpus/rows.jsonl", "big.txt", &[]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        text(&out).contains("20000000 words") && text(&out).contains("split"),
        "{}",
        text(&out)
    );
}

#[test]
fn the_certifying_paths_catch_a_copied_short_row() {
    let dir = workspace(true);
    std::fs::create_dir(dir.path().join("bench")).unwrap();
    std::fs::write(
        dir.path().join("bench/a.jsonl"),
        format!("{}\n", json!({"question": LONG})),
    )
    .unwrap();
    let row = |q: &str| {
        format!(
            "{}\n",
            json!({"question": q, "license": "mit", "repo_id": "o/r"})
        )
    };
    let long = "a plain synthetic row about rivers that runs on long enough to be compared here";
    let mut body: String = (0..19)
        .map(|i| row(&format!("{long} number {i}")))
        .collect();
    body += &row("three four five six seven eight nine ten");
    std::fs::write(dir.path().join("rows.jsonl"), body).unwrap();
    for verb in ["filter", "compile"] {
        let out = run(
            dir.path(),
            &[
                "dataset",
                verb,
                "rows.jsonl",
                "--out",
                "x.out",
                "--decontam-dir",
                "bench",
            ],
        );
        assert_eq!(out.status.code(), Some(1), "{verb}: {}", text(&out));
        assert!(!dir.path().join("x.out").exists(), "{verb} wrote output");
    }
    // What is left uncovered is stated in the certificate.
    let body: String = (0..19)
        .map(|i| row(&format!("{long} number {i}")))
        .collect::<String>()
        + &row("short one");
    std::fs::write(dir.path().join("rows.jsonl"), body).unwrap();
    let out = run(
        dir.path(),
        &[
            "dataset",
            "filter",
            "rows.jsonl",
            "--out",
            "x.out",
            "--decontam-dir",
            "bench",
            "--cert-out",
            "c.json",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let cert: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("c.json")).unwrap()).unwrap();
    assert_eq!(
        cert["uncovered"],
        json!("1 rows too short to compare"),
        "{cert}"
    );
}

#[test]
fn an_exploratory_bank_cannot_be_published() {
    let dir = workspace(true);
    let long = "a plain synthetic row about rivers that runs on long enough to be compared at thirteen words";
    rows(dir.path(), "thin.jsonl", &[long, "x", "y", "z"]);
    let out = run(
        dir.path(),
        &[
            "memory",
            "build",
            "kb",
            "--from",
            "thin.jsonl",
            "--manifest",
            "reference.txt",
            "--license",
            "mit",
            "--min-coverage",
            "0",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("exploratory"), "{}", text(&out));
    let listed = parsed(&run(dir.path(), &["memory", "list", "--json"]));
    let package = &listed["packages"][0];
    assert_eq!(
        (&package["decontam_status"], &package["decontam_passed"]),
        (&json!("EXPLORATORY"), &json!(false)),
        "{package}"
    );
    let publish = std::process::Command::new(env!("CARGO_BIN_EXE_hanzo"))
        .args(["memory", "publish", "kb"])
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("HANZO_API_URL", "http://127.0.0.1:9")
        .env("HANZO_API_KEY", "test-key")
        .output()
        .unwrap();
    assert_eq!(publish.status.code(), Some(2), "{}", text(&publish));
}

#[test]
fn records_from_earlier_versions_are_not_rewritten() {
    let dir = workspace(true);
    let manifest = dir.path().join(".hanzo/data/manifest.json");
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    let old = r#"{
      "name": "old", "path": "gone.jsonl", "sha256": "aa", "size_bytes": 1, "file_count": 1,
      "record_count": 1, "license": "apache-2.0", "license_detected": false, "files": [],
      "decontam_policy": "pure-rust-13gram:gpqa-exclusion-manifest-v1", "decontam_passed": true,
      "decontam_proof_sha256": "bb", "registered_at": "2026-01-01T00:00:00Z"
    }"#;
    std::fs::write(
        &manifest,
        format!("{{\"version\": 1, \"updated_at\": \"\", \"entries\": {{\"old\": {old}}}}}"),
    )
    .unwrap();
    let listed = parsed(&run(dir.path(), &["dataset", "list", "--json"]));
    assert_eq!(
        listed[0]["license"],
        json!("unverified (declared or assumed)"),
        "{listed}"
    );
    let add = run(
        dir.path(),
        &["dataset", "add", "corpus", "--manifest", "reference.txt"],
    );
    assert!(add.status.success(), "{}", text(&add));
    let after = std::fs::read_to_string(&manifest).unwrap();
    assert!(after.contains(old), "the old record changed:\n{after}");
}

#[test]
fn a_json_row_is_read_not_matched_as_a_raw_line() {
    let dir = workspace(true);
    let broken = LONG.replace(' ', "\n");
    rows(dir.path(), "lines.jsonl", &[&broken]);
    let found = verify(dir.path(), "lines.jsonl", "reference.txt", &[]);
    assert_eq!(found.status.code(), Some(1), "{}", text(&found));
    let body = format!("{}\n", json!({"body": broken}));
    std::fs::write(dir.path().join("body.jsonl"), body).unwrap();
    let named = verify(
        dir.path(),
        "body.jsonl",
        "reference.txt",
        &["--text", "body"],
    );
    assert_eq!(named.status.code(), Some(1), "{}", text(&named));
    let typo = verify(
        dir.path(),
        "body.jsonl",
        "reference.txt",
        &["--text", "bdoy"],
    );
    assert_eq!(typo.status.code(), Some(2), "{}", text(&typo));
    assert!(text(&typo).contains("bdoy"), "{}", text(&typo));
}

/// A licence beside the rows is not a row of the set, and hides nothing.
#[test]
fn a_licence_file_is_checked_but_is_not_a_row() {
    let dir = workspace(true);
    let licence = dir.path().join("corpus/LICENSE");
    let head = "MIT License\n\nCopyright\n\nSPDX-License-Identifier: MIT\n";
    std::fs::write(&licence, head).unwrap();
    let out = verify(dir.path(), "corpus", "reference.txt", &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(parsed(&out)["decontam"]["records_scanned"], json!(1));
    std::fs::write(&licence, format!("{head}{LONG}\n")).unwrap();
    let out = verify(dir.path(), "corpus", "reference.txt", &[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}
