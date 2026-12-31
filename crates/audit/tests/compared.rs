//! A pass needs a reference n-gram and most rows compared.

use audit::compared::{Comparison, Matcher};

#[test]
fn nothing_compared_is_not_measured() {
    let measured = |references: &[usize], rows: &[usize]| {
        let mut c = Comparison::new(13);
        references.iter().for_each(|&w| c.reference(w));
        rows.iter().for_each(|&w| c.row(w));
        c.measured()
    };
    assert!(measured(&[13], &[13]));
    assert!(measured(&[1, 40], &[20, 20]));
    assert!(!measured(&[13], &[]));
    assert!(!measured(&[], &[40]));
    assert!(!measured(&[12, 12], &[40]));
    assert!(!measured(&[40], &[12, 1, 0]));
    let mut c = Comparison::new(13);
    c.reference(20);
    assert_eq!(c.reference_ngrams, 8);
    assert!(!Comparison::new(0).measured());
}

#[test]
fn a_pass_needs_coverage() {
    let mut c = Comparison::new(13);
    c.reference(13);
    (0..19).for_each(|_| c.row(20));
    c.row(2);
    assert_eq!((c.coverage, c.measured()), (0.95, true));
    c.row(2);
    assert_eq!(
        c.unmeasured().as_deref(),
        Some("only 19 of 21 rows could be compared at n = 13")
    );
    c.min_coverage = 0.0;
    assert!(c.measured());
}

#[test]
fn short_rows_are_compared_as_runs() {
    let mut m = Matcher::new(4, 0.95);
    m.reference("alpha bravo charlie delta echo", true);
    assert_eq!(m.comparison.reference_ngrams, 2);
    assert!(m.row("Bravo, charlie"));
    assert!(!m.row("charlie bravo"));
    assert!(m.row("x bravo charlie delta echo"));
    assert!(!m.row("alpha bravo delta echo"));
    assert!(!m.row("!!!"));
    assert_eq!(
        (m.comparison.rows_scanned, m.comparison.rows_comparable),
        (5, 4)
    );
    // Text that is no reference set shows a leak and supports no pass.
    let mut canary = Matcher::new(2, 0.95);
    canary.reference("do not train", false);
    assert!(canary.row("not train") && !canary.comparison.measured());
}
