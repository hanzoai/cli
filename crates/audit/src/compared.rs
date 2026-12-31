//! When a check of a corpus against a reference may be called a pass: only when
//! enough of it was compared. A check of nothing, or of one row in ten
//! thousand, finds nothing, and that is not a result.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{ngram, overlap};

/// The share of rows that must have been compared for a pass, unless a caller
/// states another.
pub const MIN_COVERAGE: f64 = 0.95;

fn min_coverage() -> f64 {
    MIN_COVERAGE
}

/// What an n-gram check had to work with. The counts justify its verdict and
/// travel with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    /// Words per n-gram.
    pub ngram: u64,
    /// Rows of the corpus that were read.
    pub rows_scanned: u64,
    /// Of them, rows the matcher could compare.
    pub rows_comparable: u64,
    /// N-grams the reference yielded.
    pub reference_ngrams: u64,
    /// The share of rows that must be compared.
    #[serde(default = "min_coverage")]
    pub min_coverage: f64,
    /// `rows_comparable` over `rows_scanned`.
    #[serde(default)]
    pub coverage: f64,
}

impl Comparison {
    pub fn new(ngram: usize) -> Comparison {
        Comparison {
            ngram: ngram as u64,
            min_coverage: MIN_COVERAGE,
            ..Comparison::default()
        }
    }

    /// One reference text of `words` words, counted as the caller's matcher
    /// splits them.
    pub fn reference(&mut self, words: usize) {
        let words = words as u64;
        if self.ngram > 0 && words >= self.ngram {
            self.reference_ngrams += words - self.ngram + 1;
        }
    }

    /// One corpus row of `words` words, for a matcher that skips rows shorter
    /// than an n-gram.
    pub fn row(&mut self, words: usize) {
        self.seen(self.ngram > 0 && words as u64 >= self.ngram);
    }

    /// One corpus row, and whether it was compared.
    pub fn seen(&mut self, compared: bool) {
        self.rows_scanned += 1;
        self.rows_comparable += u64::from(compared);
        self.cover();
    }

    /// The rows of another corpus checked against the same reference.
    pub fn add(&mut self, other: &Comparison) {
        self.rows_scanned += other.rows_scanned;
        self.rows_comparable += other.rows_comparable;
        self.cover();
    }

    fn cover(&mut self) {
        self.coverage = self.rows_comparable as f64 / self.rows_scanned.max(1) as f64;
    }

    /// Why this comparison can show nothing; `None` when it can.
    pub fn unmeasured(&self) -> Option<String> {
        if self.rows_scanned == 0 {
            return Some("no row was scanned".into());
        }
        if self.reference_ngrams == 0 {
            return Some(format!(
                "the reference yields no n-gram of {} words",
                self.ngram
            ));
        }
        let share = self.rows_comparable as f64 / self.rows_scanned as f64;
        (self.rows_comparable == 0 || share < self.min_coverage).then(|| {
            format!(
                "only {} of {} rows could be compared at n = {}",
                self.rows_comparable, self.rows_scanned, self.ngram
            )
        })
    }

    pub fn measured(&self) -> bool {
        self.unmeasured().is_none()
    }
}

/// A reference held as runs of words, for a corpus streamed past it. A row of
/// at least `n` words is compared by its n-grams; a shorter one as one
/// contiguous run, so it is compared too.
pub struct Matcher {
    n: usize,
    /// Keys of the reference's runs of `n` words.
    grams: HashSet<u64>,
    /// Keys of its runs of each shorter length, at most [`overlap::MAX_N`].
    runs: Vec<HashSet<u64>>,
    pub comparison: Comparison,
}

impl Matcher {
    pub fn new(n: usize, min_coverage: f64) -> Matcher {
        let short = n.saturating_sub(1).min(overlap::MAX_N);
        Matcher {
            n,
            grams: HashSet::new(),
            runs: vec![HashSet::new(); short + 1],
            comparison: Comparison {
                min_coverage,
                ..Comparison::new(n)
            },
        }
    }

    /// One reference text. `counts` is false for text that can show a leak but
    /// is no reference set, so never supports a pass.
    pub fn reference(&mut self, text: &str, counts: bool) {
        let longest = self.runs.len() - 1;
        for (i, reading) in ngram::readings(text).iter().enumerate() {
            let words = ngram::words(reading);
            if counts && i == 0 {
                self.comparison.reference(words.len());
            }
            ngram::runs(&words, longest, |length, key| {
                self.runs[length].insert(key);
            });
            if self.n > 0 && words.len() >= self.n {
                self.grams.extend(words.windows(self.n).map(ngram::key));
            }
        }
    }

    /// Compare one corpus row: whether the reference holds a run of it.
    pub fn row(&mut self, text: &str) -> bool {
        let (mut compared, mut found) = (false, false);
        for reading in ngram::readings(text) {
            let words = ngram::words(&reading);
            if self.n > 0 && words.len() >= self.n {
                compared = true;
                found |= words
                    .windows(self.n)
                    .any(|w| self.grams.contains(&ngram::key(w)));
            } else if let Some(runs) = self.runs.get(words.len()).filter(|_| !words.is_empty()) {
                compared = true;
                found |= runs.contains(&ngram::key(&words));
            }
        }
        self.comparison.seen(compared);
        found
    }
}
