//! A pass needs rows, a reference n-gram and a row long enough to hold one.

use audit::compared::Comparison;

#[test]
fn nothing_compared_is_not_measured() {
    let measured = |references: &[usize], rows: &[usize]| {
        let mut c = Comparison::new(13);
        references.iter().for_each(|&w| c.reference(w));
        rows.iter().for_each(|&w| c.row(w));
        c.measured()
    };
    assert!(measured(&[13], &[13]));
    assert!(measured(&[1, 40], &[2, 20]));
    assert!(!measured(&[13], &[]));
    assert!(!measured(&[], &[40]));
    assert!(!measured(&[12, 12], &[40]));
    assert!(!measured(&[40], &[12, 1, 0]));
    let mut c = Comparison::new(13);
    c.reference(20);
    assert_eq!(c.reference_ngrams, 8);
    assert!(!Comparison::new(0).measured());
}
