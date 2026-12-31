//! When a check of a corpus against a reference may be called a pass: only when
//! something was compared. A check of nothing finds nothing, and that is not a
//! result.

use serde::{Deserialize, Serialize};

/// What an n-gram check had to work with. The counts justify its verdict and
/// travel with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    /// Words per n-gram.
    pub ngram: u64,
    /// Rows of the corpus that were read.
    pub rows_scanned: u64,
    /// Of them, rows of at least `ngram` words.
    pub rows_comparable: u64,
    /// N-grams the reference yielded.
    pub reference_ngrams: u64,
}

impl Comparison {
    pub fn new(ngram: usize) -> Comparison {
        Comparison {
            ngram: ngram as u64,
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

    /// One corpus row of `words` words.
    pub fn row(&mut self, words: usize) {
        self.rows_scanned += 1;
        self.rows_comparable += u64::from(self.ngram > 0 && words as u64 >= self.ngram);
    }

    /// Why this comparison can show nothing; `None` when it can.
    pub fn unmeasured(&self) -> Option<String> {
        if self.rows_scanned == 0 {
            Some("no row was scanned".into())
        } else if self.reference_ngrams == 0 {
            Some(format!(
                "the reference yields no n-gram of {} words",
                self.ngram
            ))
        } else if self.rows_comparable == 0 {
            Some(format!("no row is {} words long", self.ngram))
        } else {
            None
        }
    }

    pub fn measured(&self) -> bool {
        self.unmeasured().is_none()
    }
}
