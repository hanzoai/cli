//! A pass needs a reference n-gram and most rows compared; a finding needs more
//! than a word or two.

use audit::compared::{compressed, row, Comparison, Found, Matcher};

fn counted(references: &[usize], rows: &[bool]) -> Comparison {
    let mut c = Comparison::new(13);
    references.iter().for_each(|&w| c.reference(w));
    rows.iter().for_each(|&compared| c.seen(compared));
    c
}

#[test]
fn nothing_compared_is_not_measured() {
    assert!(counted(&[13], &[true]).measured());
    assert!(!counted(&[13], &[]).measured());
    assert!(!counted(&[], &[true]).measured());
    assert!(!counted(&[12, 12], &[true]).measured());
    assert!(!counted(&[40], &[false, false]).measured());
    assert_eq!(counted(&[20], &[]).reference_ngrams, 8);
}

#[test]
fn a_pass_needs_coverage_and_a_floor() {
    let mut rows = vec![true; 19];
    rows.push(false);
    let c = counted(&[13], &rows);
    assert_eq!(
        (c.coverage, c.rows_too_short, c.publishable()),
        (0.95, 1, true)
    );
    rows.push(false);
    assert_eq!(
        counted(&[13], &rows).unmeasured().as_deref(),
        Some("only 19 of 21 rows could be compared at n = 13")
    );
    let mut low = Comparison::with(13, 0.0);
    low.reference(13);
    low.seen(true);
    (0..999).for_each(|_| low.seen(false));
    assert!(low.measured() && low.exploratory && !low.publishable());
}

#[test]
fn short_texts_need_length_or_a_whole_distinctive_match() {
    let mut m = Matcher::new(13, 0.95);
    let long = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";
    for text in [long, "thank you", "the quick brown fox"] {
        m.reference(text, true).unwrap();
    }
    let mut found = |text: &str| m.row(&row(text, false, None));
    assert_eq!(found(long), Found::Full);
    assert_eq!(
        found("three four five six seven eight nine ten"),
        Found::Short
    );
    assert_eq!(found("The quick, brown FOX"), Found::Short);
    for chance in [
        "Thank you",
        "one two three four five six seven",
        "quick brown fox",
    ] {
        assert_eq!(found(chance), Found::Not, "{chance}");
    }
    // "Thank you" and "quick brown fox" are too short to compare.
    assert_eq!(m.comparison.rows_too_short, 2);
    // A canary is matched at full length only.
    let mut canary = Matcher::new(4, 0.95);
    canary
        .reference("please do not train on this", false)
        .unwrap();
    assert_eq!(canary.row(&row("do not train", false, None)), Found::Not);
    assert_eq!(
        canary.row(&row("do not train on this", false, None)),
        Found::Full
    );
    assert!(!canary.comparison.measured());
}

#[test]
fn every_string_is_a_text_of_its_own() {
    let line = r#"{"text":"a b","messages":[{"role":"user","content":"c d e"}],"n":1}"#;
    let all = row(line, true, None);
    let names: Vec<_> = all
        .texts
        .iter()
        .map(|(n, _)| n.as_deref().unwrap())
        .collect();
    assert_eq!(names, ["messages.content", "messages.role", "text"]);
    assert_eq!(all.primary, 2);
    assert_eq!(row(line, true, Some("text")).texts.len(), 1);
    assert_eq!(row(line, true, Some("absent")).texts[0].0, None);
    assert_eq!(row(line, false, None).texts[0].0, None);
}

#[test]
fn limits_and_compression() {
    let mut m = Matcher::new(13, 0.95);
    m.limit = 3;
    assert!(m.reference("a b c d", true).unwrap_err().contains("split"));
    assert_eq!(compressed(&[0x1f, 0x8b, 8]), Some("gzip"));
    assert_eq!(compressed(b"{\"text\""), None);
}
