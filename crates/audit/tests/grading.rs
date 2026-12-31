//! Verdicts from generated probe results.

mod seed;

use audit::grading::{grade, Cutoffs, Verdict};
use seed::Scratch;

fn probes(case: &str, expected: &str, got: &str, count: usize) -> String {
    format!(
        "{{\"case\":\"{case}\",\"suite\":\"s\",\"expected\":\"{expected}\",\"got\":\"{got}\"}}\n"
    )
    .repeat(count)
}

#[test]
fn each_verdict() {
    let dir = Scratch::new("grading");
    let mut body = String::new();
    for (case, rejected, accepted) in [
        ("even", 0, 0),
        ("lenient", 0, 2),
        ("strict", 2, 0),
        ("both", 2, 2),
        ("open", 0, 10),
    ] {
        body += &probes(case, "pass", "fail", rejected);
        body += &probes(case, "pass", "pass", 10 - rejected);
        body += &probes(case, "fail", "pass", accepted);
        body += &probes(case, "fail", "fail", 10 - accepted);
    }
    body += &probes("half", "pass", "pass", 3);
    body += &probes("half", "unclear", "fail", 1);
    body += "{\"case\":\"cut\",\"expected\":\"pass\",\"got\":\"fail\",\"max_tokens\":100,\"needed_tokens\":140}\n";
    let g = grade(&dir.write("p.jsonl", &body), &Cutoffs::default()).unwrap();
    let case = |name: &str| g.cases.iter().find(|c| c.name == name).unwrap();
    assert_eq!(case("even").verdict, Verdict::Balanced);
    assert_eq!(case("lenient").verdict, Verdict::LeansLenient);
    assert_eq!(case("strict").verdict, Verdict::LeansStrict);
    assert_eq!(case("both").verdict, Verdict::Broken);
    assert_eq!(case("open").verdict, Verdict::Broken);
    assert_eq!(case("half").verdict, Verdict::Unmeasured);
    assert_eq!(case("half").unclear, 1);
    let cut = case("cut").headroom.as_ref().unwrap();
    assert_eq!((cut.least, cut.truncated), (-40, 1));
    let lenient = case("lenient").false_pass.as_ref().unwrap();
    assert!(lenient.interval.low < 0.2 && 0.2 < lenient.interval.high);
    assert_eq!((g.suites.len(), g.total.probes), (1, g.source.rows));
}

#[test]
fn malformed_results_are_refused_without_echo() {
    let dir = Scratch::new("grading-bad");
    let path = dir.write(
        "p.jsonl",
        "{\"case\":\"a\",\"expected\":\"secret words\",\"got\":\"pass\"}\n",
    );
    let err = grade(&path, &Cutoffs::default()).unwrap_err();
    assert!(err.contains("line 1") && !err.contains("secret"), "{err}");
    let empty = dir.write("e.jsonl", "\n");
    assert!(grade(&empty, &Cutoffs::default())
        .unwrap_err()
        .starts_with("not measured"));
}
