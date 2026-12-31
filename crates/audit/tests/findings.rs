//! One regression per review finding, all through the binary.

mod seed;

use std::process::Command;

use seed::Scratch;
use serde_json::{json, Value};

/// Exit code, stdout, stderr.
fn run(args: &[&str]) -> (i32, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hanzo-audit"))
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // A refusal must be quick: none of these inputs is worth half a minute.
    let (tx, rx) = std::sync::mpsc::channel();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        let err = std::thread::spawn(move || std::io::read_to_string(err).unwrap());
        let out = std::io::read_to_string(out).unwrap();
        let _ = tx.send((out, err.join().unwrap()));
    });
    let Ok((out, err)) = rx.recv_timeout(std::time::Duration::from_secs(30)) else {
        child.kill().unwrap();
        panic!("still running after 30 s: {args:?}");
    };
    (child.wait().unwrap().code().unwrap_or(-1), out, err)
}

fn parsed(args: &[&str]) -> (i32, Value) {
    let (code, out, err) = run(&[args, &["--json"]].concat());
    (
        code,
        serde_json::from_str(&out).unwrap_or_else(|_| panic!("{code}: {err}")),
    )
}

fn rows(texts: &[&str]) -> String {
    texts
        .iter()
        .map(|t| format!("{}\n", json!({ "text": t })))
        .collect()
}

/// Contamination of the single item `item` by the single row `reference`.
fn against(name: &str, item: &str, reference: &str) -> (i32, Value) {
    let dir = Scratch::new(name);
    let i = dir.write("i.jsonl", &rows(&[item]));
    let r = dir.write("r.jsonl", &rows(&[reference]));
    parsed(&[
        "contamination",
        i.to_str().unwrap(),
        "--against",
        r.to_str().unwrap(),
    ])
}

fn leaked(name: &str, item: &str, reference: &str) {
    let (code, v) = against(name, item, reference);
    assert_eq!(
        (code, &v["contamination"][0]["rows_hit"]),
        (1, &json!(1)),
        "{name}: {v}"
    );
}

const TWELVE: &str = "one two three four five six seven eight nine ten eleven twelve";

#[test]
fn a1_short_item_inside_a_longer_reference() {
    leaked(
        "a1",
        "alpha bravo charlie delta echo",
        "we said alpha bravo charlie delta echo and then went home to sleep it off",
    );
}

#[test]
fn a2_every_n_counts() {
    let item = format!("{TWELVE} red orange yellow green blue");
    let (code, v) = against("a2", &item, &format!("so {TWELVE} indeed"));
    assert_eq!(code, 1);
    assert_eq!(v["contamination"][0]["rows_hit"], 1);
    let per = v["contamination"][0]["ngrams"].as_array().unwrap();
    assert_eq!((&per[0]["n"], &per[0]["rows_hit"]), (&json!(8), &json!(1)));
    assert_eq!((&per[1]["n"], &per[1]["rows_hit"]), (&json!(13), &json!(0)));
}

#[test]
fn a3_scripts_without_spaces() {
    leaked(
        "a3",
        "量子计算机可以在多项式时间内分解大整数",
        "众所周知量子计算机可以在多项式时间内分解大整数这一点很重要",
    );
}

#[test]
fn a4_composed_against_decomposed() {
    leaked(
        "a4",
        "caf\u{e9} cr\u{e8}me br\u{fb}l\u{e9}e",
        "cafe\u{301} cre\u{300}me bru\u{302}le\u{301}e",
    );
}

#[test]
fn a5_invisible_and_fullwidth() {
    let item = "ordinary words hidden badly";
    leaked(
        "a5z",
        item,
        "ordi\u{200b}nary wo\u{200b}rds hid\u{200b}den bad\u{200b}ly",
    );
    leaked(
        "a5s",
        item,
        "ordi\u{ad}nary wo\u{ad}rds hid\u{ad}den bad\u{ad}ly",
    );
    leaked(
        "a5f",
        item,
        "ｏｒｄｉｎａｒｙ　ｗｏｒｄｓ　ｈｉｄｄｅｎ　ｂａｄｌｙ",
    );
}

#[test]
fn a6_case_folding() {
    leaked("a6", "ΟΔΟΣ ΜΑΚΡΗ STRASSE", "οδος μακρη straße");
}

fn contaminate(set: &std::path::Path, reference: &std::path::Path, more: &[&str]) -> (i32, Value) {
    let base = [
        "contamination",
        set.to_str().unwrap(),
        "--against",
        reference.to_str().unwrap(),
    ];
    parsed(&[&base[..], more].concat())
}

#[test]
fn a7_unreadable_reference_rows() {
    let dir = Scratch::new("a7");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let mut body = "not json\n".repeat(999);
    body += &rows(&["nothing alike"]);
    let reference = dir.write("r.jsonl", &body);
    let (code, v) = contaminate(&set, &reference, &[]);
    assert_eq!(code, 2);
    assert!(v.get("contamination").is_none(), "{v}");
    assert_eq!(v["inputs"][1]["invalid"], 999);
    assert_eq!(v["not_measured"][0]["what"], "contamination.reference");
    let (code, v) = contaminate(&set, &reference, &["--tolerate", "1"]);
    assert_eq!((code, &v["params"]["tolerate"]), (0, &json!(1)));
}

#[test]
fn a8_hidden_entries_are_counted_never_fatal() {
    let dir = Scratch::new("a8h");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let folder = dir.0.join("ref");
    std::fs::create_dir_all(folder.join(".cache")).unwrap();
    std::fs::write(folder.join(".DS_Store"), [0u8, 159, 146, 150]).unwrap();
    std::fs::write(folder.join(".cache/x"), "x").unwrap();
    std::fs::write(folder.join("other.txt"), "nothing alike").unwrap();
    let (code, v) = contaminate(&set, &folder, &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["inputs"][1]["skipped_hidden"], 2);
    assert_eq!(v["inputs"][1]["skipped"], 0);
}

/// A model-hub cache: the data files are links into a blob store.
#[cfg(unix)]
#[test]
fn a8_links_are_followed_and_counted() {
    use std::os::unix::fs::symlink;
    let dir = Scratch::new("a8l");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let (blobs, folder) = (dir.0.join("blobs"), dir.0.join("ref"));
    std::fs::create_dir_all(blobs.join("more")).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(blobs.join("abc"), rows(&[TWELVE, "and more"])).unwrap();
    std::fs::write(blobs.join("more/plain.txt"), "nothing alike").unwrap();
    symlink("../blobs/abc", folder.join("train.jsonl")).unwrap();
    symlink("../blobs/more", folder.join("extra")).unwrap();
    symlink("../blobs/more", folder.join("extra-again")).unwrap();
    // A loop: back to the folder itself.
    symlink(".", folder.join("loop")).unwrap();
    let (code, v) = contaminate(&set, &folder, &[]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["inputs"][1]["links_followed"], 2, "{v}");
    assert_eq!(v["inputs"][1]["rows"], 3);
    assert!(!v.to_string().contains("blobs"));
}

#[cfg(unix)]
#[test]
fn a8_broken_and_unreadable_links_are_not_measured() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for name in ["broken", "locked"] {
        let dir = Scratch::new(name);
        let set = dir.write("i.jsonl", &rows(&[TWELVE]));
        let folder = dir.0.join("ref");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("other.txt"), "nothing alike").unwrap();
        let target = dir.0.join("target");
        if name == "locked" {
            std::fs::write(&target, "x").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        symlink(&target, folder.join("data.jsonl")).unwrap();
        let (code, v) = contaminate(&set, &folder, &[]);
        assert_eq!((code, &v["inputs"][1]["skipped"]), (2, &json!(1)), "{v}");
        assert_eq!(contaminate(&set, &folder, &["--tolerate", "0.5"]).0, 0);
    }
}

#[test]
fn a9_unreadable_items() {
    let dir = Scratch::new("a9");
    let body = rows(&[TWELVE]) + &"broken\n".repeat(99);
    let set = dir.write("i.jsonl", &body);
    let reference = dir.write("r.jsonl", &rows(&["nothing alike"]));
    let (code, v) = contaminate(&set, &reference, &[]);
    assert_eq!((code, &v["inputs"][0]["invalid"]), (2, &json!(99)), "{v}");
    assert!(v.get("contamination").is_none());
}

/// Contamination of one item with an answer against several reference rows.
fn answered(name: &str, text: &str, answer: &str, refs: &[&str], more: &[&str]) -> (i32, Value) {
    let dir = Scratch::new(name);
    let body = format!("{}\n", json!({"text": text, "answer": answer}));
    let set = dir.write("i.jsonl", &body);
    let reference = dir.write("r.jsonl", &rows(refs));
    contaminate(&set, &reference, more)
}

fn signals(v: &Value) -> [u64; 3] {
    let a = &v["contamination"][0]["answers"];
    ["prompt_with_answer", "answer_alone", "short_answer_alone"]
        .map(|k| a[k].as_u64().unwrap_or_else(|| panic!("{k}: {v}")))
}

#[test]
fn a10_a_short_answer_alone_never_fails() {
    let refs = ["they moved to zedopolis last spring"];
    let (code, v) = answered("a10", "name the capital", "zedopolis", &refs, &[]);
    assert_eq!((code, signals(&v)), (0, [0, 0, 1]), "{v}");
    let (code, _) = answered(
        "a10c",
        "name the capital",
        "zedopolis",
        &refs,
        &["--count-answer-alone"],
    );
    assert_eq!(code, 0);
}

#[test]
fn a11_prompt_and_answer_in_one_row_is_the_strong_signal() {
    let prompt = "name the capital";
    let both = ["quiz: name the capital . zedopolis"];
    let (code, v) = answered("a11", prompt, "zedopolis", &both, &["--max-rate", "1"]);
    assert_eq!((code, signals(&v)), (1, [1, 0, 0]), "{v}");
    let apart = ["name the capital of nowhere", "zedopolis"];
    let (code, v) = answered("a11b", prompt, "zedopolis", &apart, &["--max-rate", "1"]);
    assert_eq!((code, signals(&v)), (0, [0, 0, 1]), "{v}");
}

#[test]
fn a12_a_distinctive_answer_alone_is_reported() {
    for answer in ["the river runs north here", "antidisestablishmentarianism"] {
        let refs = [format!("notes say {answer} they do")];
        let refs = [refs[0].as_str()];
        let (code, v) = answered("a12", "which way", answer, &refs, &[]);
        assert_eq!((code, signals(&v)), (0, [0, 1, 0]), "{v}");
        assert_eq!(v["params"]["answer_min_words"], 4);
        assert_eq!(v["params"]["answer_min_chars"], 24);
        let (code, _) = answered(
            "a12c",
            "which way",
            answer,
            &refs,
            &["--count-answer-alone"],
        );
        assert_eq!(code, 1);
        let strict = ["--answer-words", "9", "--answer-chars", "99"];
        let (_, v) = answered("a12s", "which way", answer, &refs, &strict);
        assert_eq!(signals(&v), [0, 0, 1], "{v}");
    }
}

#[test]
fn a13_zero_width_characters_as_spaces() {
    let clean = "the leaked text goes here today";
    for (n, mark) in [
        '\u{200b}', '\u{2060}', '\u{200c}', '\u{200d}', '\u{feff}', '\u{ad}',
    ]
    .into_iter()
    .enumerate()
    {
        let marked = clean.replace(' ', &mark.to_string());
        leaked(&format!("a13r{n}"), clean, &marked);
        leaked(&format!("a13i{n}"), &marked, clean);
    }
}

#[test]
fn a14_zero_width_spaces_with_soft_hyphens_inside_words() {
    let marked = "the\u{200b}lea\u{ad}ked\u{200b}te\u{ad}xt\u{200b}goes\u{200b}here";
    leaked("a14", "the leaked text goes here", marked);
}

#[test]
fn b1_empty_corpus_measures_nothing() {
    let dir = Scratch::new("b1");
    for (name, body) in [
        ("e", ""),
        ("bad", "x\ny\n"),
        ("marks", "{\"text\":\"!!!\"}\n"),
    ] {
        let set = dir.write(name, body);
        let (code, v) = parsed(&["corpus", set.to_str().unwrap()]);
        assert_eq!(code, 2, "{name}");
        assert!(v["corpus"].get("duplicates").is_none(), "{name}: {v}");
        assert!(!v["not_measured"].as_array().unwrap().is_empty());
    }
}

#[test]
fn b2_one_sided_probes() {
    let dir = Scratch::new("b2");
    let body = "{\"case\":\"a\",\"expected\":\"pass\",\"got\":\"pass\"}\n".repeat(30);
    let path = dir.write("p.jsonl", &body);
    let (code, v) = parsed(&["probes", path.to_str().unwrap()]);
    let case = &v["grading"][0];
    assert_eq!(code, 2);
    for gone in ["false_pass", "rate", "lo", "hi"] {
        assert!(case.get(gone).is_none(), "{gone}: {v}");
    }
    assert_eq!(
        (&case["false_fail"], &case["expect_fail"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(case["verdict"], "UNMEASURED");
    assert!(!v["not_measured"].as_array().unwrap().is_empty());
}

fn refused(name: &str, spec: &str, why: &str) {
    let dir = Scratch::new(name);
    let path = dir.write("s.json", spec);
    let (code, out, err) = run(&["thresholds", path.to_str().unwrap()]);
    assert_eq!(code, 2, "{spec}: {out}");
    assert!(err.contains(why), "{spec}: {err}");
}

#[test]
fn b3_empty_gates() {
    refused("b3a", r#"{"gates":[{"name":"r","all":[]}]}"#, "empty");
    refused(
        "b3m",
        r#"{"gates":[{"name":"r","metrics":[],"composite":"none"}]}"#,
        "empty",
    );
    refused("b3p", r#"{"gates":[{"name":"r","parts":[]}]}"#, "empty");
    refused(
        "b3c",
        r#"{"composites":[{"name":"c","metrics":[]}]}"#,
        "empty",
    );
    refused(
        "b3r",
        r#"{"gates":[{"name":"g","n":3,"k":3},{"name":"r","all":["g","g"]}]}"#,
        "twice",
    );
}

#[test]
fn b4_exit_codes() {
    assert_eq!(against("b4c", TWELVE, "nothing alike at all").0, 0);
    let (code, _) = against("b4h", TWELVE, TWELVE);
    assert_eq!(code, 1);
    let dir = Scratch::new("b4");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let more = dir.write("m.jsonl", &rows(&[TWELVE, "and more"]));
    assert_eq!(contaminate(&set, &more, &["--max-rate", "1"]).0, 0);
    let body = "{\"case\":\"a\",\"expected\":\"pass\",\"got\":\"fail\"}\n{\"case\":\"a\",\"expected\":\"fail\",\"got\":\"pass\"}\n";
    let probes = dir.write("p.jsonl", body);
    assert_eq!(run(&["probes", probes.to_str().unwrap()]).0, 1);
}

#[test]
fn c1_suite_and_case_are_a_pair() {
    let dir = Scratch::new("c1");
    let mut body = String::new();
    for (suite, case) in [(Some("a"), "b/c"), (Some("a/b"), "c"), (None, "a/b/c")] {
        for (expected, got) in [("pass", "pass"), ("fail", "fail")] {
            let mut row = json!({"case": case, "expected": expected, "got": got});
            if let Some(s) = suite {
                row["suite"] = json!(s);
            }
            body += &format!("{row}\n");
        }
    }
    let path = dir.write("p.jsonl", &body);
    let (_, v) = parsed(&["probes", path.to_str().unwrap()]);
    assert_eq!(v["grading"].as_array().unwrap().len(), 3, "{v}");
}

#[test]
fn c2_counts_are_checked() {
    refused(
        "c2",
        r#"{"paired":[{"name":"x","n":10,"discordance":0.1,"net_loss":1,
            "observed":{"candidate_only":0,"control_only":18446744073709551615}}]}"#,
        "observed",
    );
    refused(
        "c2b",
        r#"{"paired":[{"name":"x","n":10,"discordance":0.1,
            "observed":{"candidate_only":500,"control_only":0}}]}"#,
        "observed",
    );
}

#[test]
fn c3_interval_ends_are_exact() {
    for n in 1..=200 {
        assert_eq!(audit::stats::wilson(0.0, n, 0.95).low, 0.0, "{n}");
        assert_eq!(audit::stats::wilson(1.0, n, 0.95).high, 1.0, "{n}");
    }
}

#[test]
fn f1_a_line_has_a_limit() {
    let dir = Scratch::new("f1");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let long = "a".repeat(17 << 20);
    let reference = dir.write("r.jsonl", &rows(&["short one", &long]));
    let (code, _, err) = run(&[
        "contamination",
        set.to_str().unwrap(),
        "--against",
        reference.to_str().unwrap(),
    ]);
    assert_eq!(code, 2);
    assert!(err.contains("line 2"), "{err}");
}

#[test]
fn f2_work_has_a_limit() {
    refused(
        "f2w",
        r#"{"gates":[{"name":"r","parts":[{"n":18446744073709551615},{"n":2}]}]}"#,
        "item count",
    );
    refused(
        "f2s",
        r#"{"gates":[{"name":"r","parts":[{"n":20000},{"n":20000}]}]}"#,
        "item count",
    );
    // Each gate holds the two before it: evaluating it in full is exponential.
    let mut gates = vec![
        json!({"name": "g0", "n": 3, "k": 3}),
        json!({"name": "g1", "n": 3, "k": 2}),
    ];
    for i in 2..150 {
        let all = [format!("g{}", i - 1), format!("g{}", i - 2)];
        gates.push(json!({"name": format!("g{i}"), "all": all}));
    }
    refused(
        "f2a",
        &json!({ "gates": gates }).to_string(),
        "too much work",
    );
}

#[test]
fn g1_free_text_is_not_a_label() {
    let dir = Scratch::new("g1");
    let sentence = "the patient described in this sentence has a condition that is private to them";
    let long = dir.write("l.jsonl", &format!("{}\n", json!({ "text": sentence })));
    let (code, out, err) = run(&[
        "corpus",
        long.to_str().unwrap(),
        "--label",
        "text",
        "--json",
    ]);
    assert_eq!(code, 2);
    assert!(out.is_empty() && !err.contains("patient"), "{out}{err}");
    assert!(err.contains("does not look like a label"), "{err}");
    let many: String = (0..1001)
        .map(|i| {
            format!(
                "{}\n",
                json!({"text": format!("t {i}"), "label": format!("l{i}")})
            )
        })
        .collect();
    let many = dir.write("m.jsonl", &many);
    let (code, _, err) = run(&["corpus", many.to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains("does not look like a label"), "{err}");
}

#[test]
fn g2_control_characters_never_reach_a_terminal() {
    let dir = Scratch::new("g2");
    let body = format!("{}\n", json!({"id": "a\u{1b}[2J", "text": TWELVE})).repeat(2);
    let set = dir.write("i.jsonl", &body);
    let (_, out, _) = run(&["corpus", set.to_str().unwrap()]);
    assert!(!out.contains('\u{1b}'), "{out:?}");
}

#[test]
fn h1_argument_and_directory_order_do_not_matter() {
    let dir = Scratch::new("h1");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let a = dir.write("a.jsonl", &rows(&[TWELVE, "first"]));
    let b = dir.write("b.jsonl", &rows(&["second"]));
    let c = dir.write("c.jsonl", &rows(&["third one"]));
    let (set, a, b, c) = (
        set.to_str().unwrap(),
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        c.to_str().unwrap(),
    );
    let out = |refs: [&str; 3]| {
        let mut args = vec!["contamination", set, "--json"];
        refs.iter().for_each(|r| args.extend(["--against", r]));
        run(&args).1
    };
    let first = out([a, b, c]);
    assert_eq!(first, out([c, a, b]));
    assert_eq!(first, out([b, c, a]));
    let v: Value = serde_json::from_str(&first).unwrap();
    for input in v["inputs"].as_array().unwrap().iter().skip(1) {
        let name = input["name"].as_str().unwrap();
        assert_eq!(name, &input["sha256"].as_str().unwrap()[..12], "{v}");
    }
    // The same files written in another order.
    let digest = |name: &str, order: [usize; 3]| {
        let folder = dir.0.join(name);
        std::fs::create_dir(&folder).unwrap();
        for i in order {
            std::fs::write(
                folder.join(format!("{i}.jsonl")),
                rows(&[&format!("row {i}")]),
            )
            .unwrap();
        }
        let folder = folder.to_str().unwrap().to_string();
        run(&["contamination", set, "--against", &folder, "--digest"]).1
    };
    assert_eq!(digest("up", [0, 1, 2]), digest("down", [2, 0, 1]));
}

/// Contamination of one item by a directory holding one file.
fn folder(name: &str, file: &str, body: &[u8]) -> (i32, Value) {
    let dir = Scratch::new(name);
    let item = "alpha bravo charlie delta echo foxtrot golf hotel india";
    let set = dir.write("i.jsonl", &rows(&[item]));
    let folder = dir.0.join("ref");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join(file), body).unwrap();
    contaminate(&set, &folder, &[])
}

#[test]
fn h2_rows_are_known_by_content() {
    let row = json!({"text": "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\ngolf\nhotel\nindia"});
    let other = json!({"text": "nothing"});
    let lines = format!("{row}\n{other}\n");
    let array = format!("[\n  {other},\n  {row}\n]\n");
    for (i, (file, body)) in [
        ("LEAK.JSONL", &lines),
        ("leak.json", &lines),
        ("leak.ndjson", &lines),
        ("Leak.Json", &array),
        ("leak.txt", &lines),
        ("leak", &array),
    ]
    .into_iter()
    .enumerate()
    {
        let (code, v) = folder(&format!("h2{i}"), file, body.as_bytes());
        assert_eq!(
            (code, &v["inputs"][1]["rows"]),
            (1, &json!(2)),
            "{file}: {v}"
        );
    }
    // An array given as the reference itself is rows too.
    let dir = Scratch::new("h2f");
    let set = dir.write("i.jsonl", &rows(&["nothing"]));
    let file = dir.write("r.json", &array);
    assert_eq!(contaminate(&set, &file, &[]).0, 1);
    // JSON that is not rows, and bytes that are not text, are not measured.
    let pretty = serde_json::to_string_pretty(&row).unwrap();
    let wide: Vec<u8> = "alpha bravo".bytes().flat_map(|b| [b, 0]).collect();
    for (i, (file, body)) in [
        ("one.json", pretty.as_bytes()),
        ("words.json", b"[\"alpha bravo\"]".as_slice()),
        ("prose.json", b"alpha bravo"),
        ("wide.txt", &wide),
    ]
    .into_iter()
    .enumerate()
    {
        let (code, v) = folder(&format!("h2x{i}"), file, body);
        assert_eq!(code, 2, "{file}: {v}");
    }
}

#[test]
fn h3_control_characters_in_names_are_refused() {
    let dir = Scratch::new("h3");
    let fine = json!({"case": "a", "expected": "pass", "got": "pass"});
    for (i, field) in ["case", "suite"].into_iter().enumerate() {
        let mut bad = fine.clone();
        bad[field] = json!("a\u{1}");
        let path = dir.write(&format!("p{i}"), &format!("{fine}\n{bad}\n"));
        let (code, _, err) = run(&["probes", path.to_str().unwrap()]);
        assert_eq!(code, 2, "{field}: {err}");
        assert!(err.contains("line 2") && err.contains("control"), "{err}");
    }
    let body = format!(
        "{}\n{}\n",
        json!({"text": "x", "label": "a"}),
        json!({"text": "y", "label": "a\u{2}"})
    );
    let path = dir.write("l", &body);
    let (code, _, err) = run(&["corpus", path.to_str().unwrap()]);
    assert_eq!(code, 2);
    assert!(err.contains("line 2") && err.contains("control"), "{err}");
    refused(
        "h3g",
        r#"{"gates":[{"name":"a\u0001","n":3,"k":3}]}"#,
        "control",
    );
}

#[test]
fn h4_a_named_column_must_exist() {
    let dir = Scratch::new("h4");
    let body = format!(
        "{}\n{}\n",
        json!({"text": TWELVE, "answer": "yes"}),
        json!({"text": "another"})
    );
    let set = dir.write("i.jsonl", &body);
    let reference = dir.write("r.jsonl", &rows(&["nothing alike"]));
    let (set, reference) = (set.to_str().unwrap(), reference.to_str().unwrap());
    let base = ["contamination", set, "--against", reference];
    for flag in ["--answer", "--id", "--label", "--ref-answer", "--ref-text"] {
        let (code, out, err) = run(&[&base[..], &[flag, "solutoin"]].concat());
        assert_eq!(code, 2, "{flag}: {out}{err}");
        assert!(out.is_empty() && err.contains("solutoin"), "{flag}: {err}");
    }
    assert_eq!(run(&[&base[..], &["--answer", "answer"]].concat()).0, 0);
    let (code, _, err) = run(&["corpus", set, "--label", "solutoin"]);
    assert_eq!(code, 2);
    assert!(err.contains("solutoin"), "{err}");
}

/// Any number printed with an exponent of -12 or below.
fn noise(out: &str) -> Option<&str> {
    out.match_indices("e-").find_map(|(at, _)| {
        let digits: String = out[at + 2..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let number = out[..at].ends_with(|c: char| c.is_ascii_digit());
        (number && digits.parse::<u32>().is_ok_and(|e| e >= 12))
            .then(|| &out[at.saturating_sub(20)..at + 4])
    })
}

#[test]
fn h5_no_rounding_noise_near_zero() {
    // Nothing here has a true value between 0 and 1e-12.
    let dir = Scratch::new("h5");
    let spec = dir.write(
        "s.json",
        r#"{"good":[1,0.9],"mediocre":[0,0.5],"rho":[0.3],
        "gates":[
          {"name":"none","n":3,"k":0},
          {"name":"whole","n":3,"k":3},
          {"name":"loose","parts":[{"n":2},{"n":3}]},
          {"name":"both","all":["none","loose"]},
          {"name":"cmp","metrics":[{"name":"m","n":3}],"composite":"not_worse"}],
        "points":[{"p":1},{"p":0}],
        "paired":[{"name":"p","n":4,"discordance":0}],
        "composites":[{"name":"c","metrics":[{"name":"m","n":3,"p":1}]}]}"#,
    );
    let probes = dir.write(
        "p.jsonl",
        "{\"case\":\"a\",\"expected\":\"pass\",\"got\":\"pass\"}\n{\"case\":\"a\",\"expected\":\"fail\",\"got\":\"fail\"}\n",
    );
    for (command, path) in [("thresholds", &spec), ("probes", &probes)] {
        for mode in ["--json", "--detail"] {
            let (_, out, err) = run(&[command, path.to_str().unwrap(), mode]);
            assert!(!out.is_empty(), "{err}");
            assert_eq!(noise(&out), None, "{command} {mode}");
        }
    }
}

#[cfg(unix)]
#[test]
fn h6_a_link_upwards_is_not_followed() {
    let dir = Scratch::new("h6");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let folder = dir.0.join("ref");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("other.txt"), "nothing alike").unwrap();
    std::os::unix::fs::symlink("..", folder.join("up")).unwrap();
    let (code, v) = contaminate(&set, &folder, &[]);
    assert_eq!((code, &v["inputs"][1]["rows"]), (0, &json!(1)), "{v}");
}

#[test]
fn h6_a_copy_of_the_item_set_is_a_finding() {
    let dir = Scratch::new("h6c");
    let set = dir.write("i.jsonl", &rows(&[TWELVE, "another item entirely"]));
    let folder = dir.0.join("ref");
    std::fs::create_dir(&folder).unwrap();
    std::fs::copy(&set, folder.join("copy.jsonl")).unwrap();
    // The copy alone, under any limit: found, and the rate is the truth.
    for limit in ["0", "0.2", "1"] {
        let (code, v) = contaminate(&set, &folder, &["--max-rate", limit]);
        assert_eq!(code, 1, "{limit}: {v}");
        assert_eq!(v["contamination"][0]["rate"], 1, "{v}");
        assert_eq!(v["inputs"][1]["same_as_dataset"], 1, "{v}");
    }
    // Beside one copied row the rate is still the whole set.
    std::fs::write(folder.join("some.jsonl"), rows(&[TWELVE])).unwrap();
    let (code, v) = contaminate(&set, &folder, &["--max-rate", "0.2"]);
    assert_eq!(
        (code, &v["contamination"][0]["rate"]),
        (1, &json!(1)),
        "{v}"
    );
    // Named outright it counts as well.
    let (code, v) = contaminate(&set, &set, &["--max-rate", "1"]);
    assert_eq!(
        (code, &v["inputs"][1]["same_as_dataset"]),
        (1, &json!(1)),
        "{v}"
    );
    // And an unreadable neighbour does not hide it.
    std::fs::write(folder.join("broken.jsonl"), "nonsense\n").unwrap();
    assert_eq!(contaminate(&set, &folder, &["--max-rate", "1"]).0, 1);
}

/// Every probability in a JSON document, by the names they go by.
fn outside(v: &Value, key: &str, bad: &mut Vec<String>) {
    const PROBABILITIES: [&str; 17] = [
        "pass",
        "block",
        "fail",
        "guard",
        "strictly_better",
        "not_worse",
        "share",
        "chance",
        "pass_equal",
        "pass_worse",
        "low",
        "high",
        "lo",
        "hi",
        "rate",
        "worse",
        "two_sided",
    ];
    match v {
        Value::Object(map) => map.iter().for_each(|(k, v)| outside(v, k, bad)),
        Value::Array(list) => list.iter().for_each(|v| outside(v, key, bad)),
        Value::Number(n) if PROBABILITIES.contains(&key) => {
            let x = n.as_f64().unwrap_or(-1.0);
            if !(0.0..=1.0).contains(&x) {
                bad.push(format!("{key}={n}"));
            }
        }
        _ => {}
    }
}

#[test]
fn i2_no_probability_leaves_its_range() {
    let dir = Scratch::new("i2");
    let paired: Vec<Value> = [
        (100, 0.1),
        (500, 0.05),
        (1000, 0.3),
        (2000, 0.5),
        (3000, 0.02),
        (777, 0.9),
    ]
    .iter()
    .enumerate()
    .map(|(i, (n, d))| {
        json!({"name": format!("p{i}"), "n": n, "discordance": d, "net_loss": n, "margin": d})
    })
    .collect();
    let metrics: Vec<Value> = [199, 97, 53]
        .iter()
        .map(|n| json!({"name": format!("m{n}"), "n": n, "tolerance": 100}))
        .collect();
    let spec = json!({
        "good": [0.999, 0.9, 0.5], "mediocre": [0.3, 0.01], "rho": [0.001, 0.5],
        "gates": [
            {"name": "floors", "metrics": metrics, "composite": "none"},
            {"name": "parts", "parts": [{"n": 300}, {"n": 500}]},
            {"name": "both", "all": ["floors", "parts"]}],
        "points": [{"p": 0.9}], "paired": paired});
    let path = dir.write("s.json", &spec.to_string());
    let path = path.to_str().unwrap();
    for mode in ["--json", "--detail"] {
        let (code, out, err) = run(&["thresholds", path, mode]);
        assert_eq!(code, 0, "{err}");
        let mut bad = Vec::new();
        outside(&serde_json::from_str(&out).unwrap(), "", &mut bad);
        assert!(bad.is_empty(), "{mode}: {:?}", &bad[..bad.len().min(5)]);
    }
    let text = run(&["thresholds", path]).1;
    assert!(!text.contains("-0.0%") && !text.contains("101."), "{text}");
}

#[test]
fn i3_broken_json_is_never_prose() {
    for (i, (file, body)) in [
        ("cut.txt", "{\"text\": \"alpha bravo"),
        ("cut", "\n  [{\"text\": \"alpha\"},"),
        ("cut.md", "[\n{\"text\": \"alpha\"},\n]"),
    ]
    .into_iter()
    .enumerate()
    {
        let (code, v) = folder(&format!("i3{i}"), file, body.as_bytes());
        assert_eq!(
            (code, &v["inputs"][1]["invalid"]),
            (2, &json!(1)),
            "{file}: {v}"
        );
    }
}

#[test]
fn i4_a_column_plain_text_cannot_have() {
    let dir = Scratch::new("i4");
    let set = dir.write("i.jsonl", &rows(&[TWELVE]));
    let folder = dir.0.join("ref");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), "nothing alike").unwrap();
    let (set, folder) = (set.to_str().unwrap(), folder.to_str().unwrap());
    for flag in ["--ref-answer", "--ref-text"] {
        let (code, out, err) = run(&["contamination", set, "--against", folder, flag, "solutoin"]);
        assert_eq!(code, 2, "{flag}: {out}");
        assert!(out.is_empty() && err.contains("solutoin"), "{flag}: {err}");
    }
    let (code, _, err) = run(&["corpus", folder, "--label", "solutoin"]);
    assert!(code == 2 && err.contains("solutoin"), "{err}");
    // A second reference that does have the column makes it a real one.
    let other = dir.write(
        "r.jsonl",
        &format!("{}\n", json!({"text": "x", "gold": "y"})),
    );
    let mixed = [
        "contamination",
        set,
        "--against",
        folder,
        "--against",
        other.to_str().unwrap(),
    ];
    assert_eq!(run(&[&mixed[..], &["--ref-answer", "gold"]].concat()).0, 0);
}
#[test]
fn h8_the_parts_bound_is_the_stated_one() {
    refused(
        "h8",
        r#"{"gates":[{"name":"r","parts":[{"n":7000},{"n":1}]}]}"#,
        "item count must be 1..=7000",
    );
}
