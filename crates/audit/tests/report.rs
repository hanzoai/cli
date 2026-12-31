//! The published document: byte identity, what it leaves out, and the binary.

mod seed;

use std::process::Command;

use seed::{sentence, Scratch, Seed};

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_hanzo-audit"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn fixture(name: &str) -> (Scratch, String, String) {
    let dir = Scratch::new(name);
    let mut seed = Seed::new(20);
    let mut body = String::new();
    for i in 0..400 {
        let text = format!("zebra{} {}", i % 390, sentence(&mut seed, 20, 50));
        body += &format!(
            "{{\"id\":\"item-{i}\",\"text\":\"{text}\",\"label\":\"c{}\",\"answer\":\"yak {i}\"}}\n",
            seed.below(7)
        );
    }
    let set = dir.write("set.jsonl", &body);
    let half: String = body.lines().take(100).map(|l| format!("{l}\n")).collect();
    let reference = dir.write("ref.jsonl", &half.replace("item-", "sealed-"));
    let path = |p: std::path::PathBuf| p.to_str().unwrap().to_string();
    (dir, path(set), path(reference))
}

#[test]
fn same_inputs_give_the_same_bytes() {
    let (dir, set, reference) = fixture("identity");
    let spec = dir.write(
        "spec.json",
        r#"{"gates":[{"name":"g","n":30,"k":27},{"name":"h","n":5,"k":4},{"name":"both","all":["g","h"]}]}"#,
    );
    let probes = dir.write(
        "probes.jsonl",
        "{\"case\":\"a\",\"expected\":\"pass\",\"got\":\"fail\"}\n{\"case\":\"b\",\"expected\":\"fail\",\"got\":\"fail\"}\n",
    );
    let (spec, probes) = (spec.to_str().unwrap(), probes.to_str().unwrap());
    let commands: [&[&str]; 4] = [
        &["corpus", &set, "--name", "train"],
        &["contamination", &set, "--against", &reference],
        &["probes", probes, "--dataset", &set],
        &["thresholds", spec, "--dataset", &set],
    ];
    for command in commands {
        let json = [command, &["--json"]].concat();
        let (_, first, err) = run(&json);
        assert!(!first.is_empty(), "{err}");
        assert_eq!(first, run(&json).1, "{command:?}");
        let value: serde_json::Value = serde_json::from_str(&first).unwrap();
        // Compact, and whole numbers have one spelling.
        assert!(!first.contains('\n') && !first.contains(".0,") && !first.contains(".0}"));
        assert_eq!(value["schema"], "hanzo.audit/1");
        assert_eq!(value["inputs"][0]["role"], "dataset");
        for secret in [
            "zebra",
            "yak",
            "item-",
            "sealed-",
            "set.jsonl",
            dir.0.to_str().unwrap(),
        ] {
            assert!(!first.contains(secret), "{command:?} leaks {secret}");
        }
        let digest = run(&[command, &["--digest"]].concat()).1;
        assert_eq!(digest.trim(), audit::items::sha256(first.as_bytes()));
        // The text output never echoes an item either.
        let text = run(command).1;
        assert!(!text.contains("zebra") && !text.contains("yak") && !text.contains("sealed-"));
    }
}

#[test]
fn the_shape_and_the_refusals() {
    let (dir, set, reference) = fixture("shape");
    let (_, out, _) = run(&["contamination", &set, "--against", &reference, "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["contamination", "inputs", "params", "schema", "tool"]
    );
    assert_eq!(v["params"]["ngram"], serde_json::json!([8, 13]));
    assert_eq!(v["contamination"][0]["rows_hit"], 100);
    assert_eq!(v["contamination"][0]["rate"], 0.25);
    let file = std::fs::read(&set).unwrap();
    assert_eq!(v["inputs"][0]["sha256"], audit::items::sha256(&file));
    assert_eq!(v["inputs"][0]["bytes"], file.len() as u64);
    assert_eq!(v["inputs"][0]["rows"], 400);

    let (_, text, _) = run(&["corpus", &set]);
    assert!(text.contains("not measured: no reference set"));
    assert!(!text.to_lowercase().contains("clean"));
    let (ok, _, err) = run(&["contamination", &set]);
    assert!(
        !ok && err.contains("not measured: no reference set"),
        "{err}"
    );

    let folder = dir.0.to_str().unwrap();
    let (ok, out, err) = run(&["corpus", folder, "--json"]);
    assert!(
        !ok && out.is_empty() && err.contains("audit each file"),
        "{err}"
    );
    assert!(run(&["corpus", folder]).0, "a directory can still be read");
    let (ok, _, err) = run(&["corpus", &set, "--name", "a/b", "--json"]);
    assert!(!ok && err.contains("not a path"), "{err}");
}

#[test]
fn long_lists_are_bounded() {
    let dir = Scratch::new("bounded");
    let probes: String = (0..1500)
        .map(|i| {
            let got = if i == 1400 { "fail" } else { "pass" };
            format!("{{\"case\":\"case{i}\",\"expected\":\"pass\",\"got\":\"{got}\"}}\n")
        })
        .collect();
    let probes = dir.write("probes.jsonl", &probes);
    let (_, out, err) = run(&["probes", probes.to_str().unwrap(), "--json"]);
    assert!(!out.is_empty() && out.len() < audit::report::LIMIT, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["grading"].as_array().unwrap().len(), 1000);
    assert_eq!(v["grading"][0]["case"], "case1400", "the worst comes first");
    assert_eq!(v["params"]["cases_omitted"], 500);
}

/// Pinned: a change here changes what a server has stored under. The input
/// is chosen so that every number in the report is exact (counts, and an even
/// label split whose entropy is exactly one bit), and the bytes are written
/// here, so the digest does not depend on a platform's mathematics library,
/// line endings or paths. The tool's version is part of it.
#[test]
fn the_digest_of_a_fixed_input() {
    let dir = Scratch::new("pinned");
    let body = "{\"text\":\"one two three\",\"label\":\"a\"}\n\
                {\"text\":\"one two three\",\"label\":\"b\"}\n";
    let set = dir.write("set.jsonl", body);
    let (ok, out, err) = run(&["corpus", set.to_str().unwrap(), "--digest"]);
    assert!(ok, "{err}");
    let (_, json, _) = run(&["corpus", set.to_str().unwrap(), "--json"]);
    assert!(json.contains("\"balance\":1,"), "{json}");
    assert_eq!(
        out.trim(),
        "8295f657c322ccd921c10f803f203d80c67de3150ac27a8fb094f136b132c570"
    );
}
