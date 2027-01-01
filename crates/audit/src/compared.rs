//! When a check of a corpus against a reference may be called a pass, and the
//! matcher that does the comparing. A check of nothing, or of one row in ten
//! thousand, finds nothing, and that is not a result. A match of a word or two
//! is chance, and that is not a finding.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ngram, overlap};

/// The share of rows that must have been compared for a pass, unless a caller
/// states another.
pub const MIN_COVERAGE: f64 = 0.95;
/// Below this a stated minimum is exploration: it certifies nothing.
pub const COVERAGE_FLOOR: f64 = 0.5;
/// A row shorter than `n` words is looked for inside reference text from this
/// many words on. Shorter ones count only when they are a whole reference text
/// and distinctive, as [`overlap::Distinct`] has it.
pub const RUN_WORDS: usize = 8;
/// Most reference words held: about 6 GB of memory.
pub const MAX_REFERENCE_WORDS: u64 = 20_000_000;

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
    /// The others: too short to compare.
    #[serde(default)]
    pub rows_too_short: u64,
    /// N-grams the reference yielded.
    pub reference_ngrams: u64,
    /// The share of rows that must be compared.
    #[serde(default = "min_coverage")]
    pub min_coverage: f64,
    /// `rows_comparable` over `rows_scanned`.
    #[serde(default)]
    pub coverage: f64,
    /// The stated minimum is below the floor.
    #[serde(default)]
    pub exploratory: bool,
}

impl Comparison {
    pub fn new(ngram: usize) -> Comparison {
        Comparison::with(ngram, MIN_COVERAGE)
    }

    pub fn with(ngram: usize, min_coverage: f64) -> Comparison {
        Comparison {
            ngram: ngram as u64,
            min_coverage,
            exploratory: min_coverage < COVERAGE_FLOOR,
            ..Comparison::default()
        }
    }

    /// One reference text of `words` words.
    pub fn reference(&mut self, words: usize) {
        let words = words as u64;
        if self.ngram > 0 && words >= self.ngram {
            self.reference_ngrams += words - self.ngram + 1;
        }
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
        self.rows_too_short = self.rows_scanned.saturating_sub(self.rows_comparable);
        self.coverage = self.share();
    }

    fn share(&self) -> f64 {
        self.rows_comparable as f64 / self.rows_scanned.max(1) as f64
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
        (self.rows_comparable == 0 || self.share() < self.min_coverage).then(|| {
            format!(
                "only {} of {} rows could be compared at n = {}",
                self.rows_comparable, self.rows_scanned, self.ngram
            )
        })
    }

    pub fn measured(&self) -> bool {
        self.unmeasured().is_none()
    }

    /// The caller asked for less than the floor.
    pub fn is_exploratory(&self) -> bool {
        self.min_coverage < COVERAGE_FLOOR
    }

    /// Whether this may stand behind a certificate.
    pub fn publishable(&self) -> bool {
        self.measured() && !self.is_exploratory() && self.share() >= COVERAGE_FLOOR
    }
}

/// The texts of one corpus or reference line.
#[derive(Debug, PartialEq)]
pub struct Row {
    /// Each text and the field it came from; a raw line has no field.
    pub texts: Vec<(Option<String>, String)>,
    /// The text that says whether the row was compared.
    pub primary: usize,
}

fn strings(value: &Value, path: &str, out: &mut Vec<(Option<String>, String)>) {
    match value {
        Value::String(s) => out.push((Some(path.to_string()), s.clone())),
        Value::Array(items) => items.iter().for_each(|v| strings(v, path, out)),
        Value::Object(map) => map.iter().for_each(|(key, v)| {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            strings(v, &path, out);
        }),
        _ => {}
    }
}

/// Read one line. Of a JSON object every string is a text of its own, or only
/// the one in `field` when that is named; `text`, else the longest, decides
/// whether the row counts as compared. Anything else is one raw line.
pub fn row(line: &str, json: bool, field: Option<&str>) -> Row {
    let object = json
        .then(|| serde_json::from_str::<Value>(line).ok())
        .flatten()
        .filter(Value::is_object);
    let mut texts = Vec::new();
    match (&object, field) {
        (Some(object), Some(field)) => {
            if let Some(text) = object.get(field).and_then(Value::as_str) {
                texts.push((Some(field.to_string()), text.to_string()));
            }
        }
        (Some(object), None) => strings(object, "", &mut texts),
        (None, _) => {}
    }
    if texts.is_empty() {
        return Row {
            texts: vec![(None, line.to_string())],
            primary: 0,
        };
    }
    let primary = texts
        .iter()
        .position(|(name, _)| name.as_deref() == Some("text"))
        .unwrap_or_else(|| {
            let words = |i: &usize| ngram::words(&ngram::normalise(&texts[*i].1)).len();
            (0..texts.len()).max_by_key(words).unwrap_or(0)
        });
    Row { texts, primary }
}

/// What the bytes a file opens with say it is compressed by.
pub fn compressed(head: &[u8]) -> Option<&'static str> {
    [
        (&[0x1f, 0x8b][..], "gzip"),
        (&[0x28, 0xb5, 0x2f, 0xfd], "zstd"),
        (&[0xfd, b'7', b'z', b'X', b'Z', 0], "xz"),
        (b"PK\x03\x04", "zip"),
        (b"PAR1", "parquet"),
    ]
    .into_iter()
    .find(|(magic, _)| head.starts_with(magic))
    .map(|(_, name)| name)
}

/// How a row was found in the reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Found {
    Not,
    /// A text shorter than `n` words: a long enough run, or a whole text.
    Short,
    /// A run of `n` words.
    Full,
}

/// A reference held as runs of words, for a corpus streamed past it.
pub struct Matcher {
    n: usize,
    /// Keys of the reference's runs of `n` words.
    grams: HashSet<u64>,
    /// Keys of its runs of [`RUN_WORDS`] to `n - 1` words.
    runs: HashSet<u64>,
    /// Keys of its whole texts that are short and distinctive.
    whole: HashSet<u64>,
    words: u64,
    /// Most reference words held.
    pub limit: u64,
    pub distinct: overlap::Distinct,
    pub comparison: Comparison,
}

impl Matcher {
    pub fn new(n: usize, min_coverage: f64) -> Matcher {
        Matcher {
            n,
            grams: HashSet::new(),
            runs: HashSet::new(),
            whole: HashSet::new(),
            words: 0,
            limit: MAX_REFERENCE_WORDS,
            distinct: overlap::Distinct::default(),
            comparison: Comparison::with(n, min_coverage),
        }
    }

    fn distinctive(&self, words: usize, reading: &str) -> bool {
        words >= self.distinct.words || reading.chars().count() >= self.distinct.chars
    }

    /// The longest short run held.
    fn longest(&self) -> usize {
        self.n.saturating_sub(1).min(overlap::MAX_N)
    }

    /// One reference text. `counts` is false for a canary: it is matched only
    /// at full length and never supports a pass.
    pub fn reference(&mut self, text: &str, counts: bool) -> Result<(), String> {
        let longest = self.longest();
        for (i, reading) in ngram::readings(text).iter().enumerate() {
            let words = ngram::words(reading);
            if counts && i == 0 {
                self.words += words.len() as u64;
                if self.words > self.limit {
                    return Err(format!(
                        "the reference is over {} words: split it and check against each part",
                        self.limit
                    ));
                }
                self.comparison.reference(words.len());
            }
            if self.n > 0 && words.len() >= self.n {
                self.grams.extend(words.windows(self.n).map(ngram::key));
            }
            if !counts {
                continue;
            }
            for length in RUN_WORDS..=longest {
                if words.len() >= length {
                    self.runs.extend(words.windows(length).map(ngram::key));
                }
            }
            if !words.is_empty() && words.len() < self.n && self.distinctive(words.len(), reading) {
                self.whole.insert(ngram::key(&words));
            }
        }
        Ok(())
    }

    /// Compare one text: whether it was long enough, and how it was found.
    fn text(&self, text: &str) -> (bool, Found) {
        let (mut compared, mut found) = (false, Found::Not);
        for reading in ngram::readings(text) {
            let words = ngram::words(&reading);
            let length = words.len();
            if self.n > 0 && length >= self.n {
                compared = true;
                if words
                    .windows(self.n)
                    .any(|w| self.grams.contains(&ngram::key(w)))
                {
                    found = Found::Full;
                }
                continue;
            }
            if length == 0 || length > overlap::MAX_N {
                continue;
            }
            let held = if length >= RUN_WORDS {
                &self.runs
            } else if self.distinctive(length, &reading) {
                &self.whole
            } else {
                continue;
            };
            compared = true;
            // A long short row may also be a whole text.
            let key = ngram::key(&words);
            if held.contains(&key) || self.whole.contains(&key) {
                found = found.max(Found::Short);
            }
        }
        (compared, found)
    }

    /// Look for a row without counting it: text beside a set, not a row of it.
    pub fn find(&self, row: &Row) -> Found {
        let texts = row.texts.iter().map(|(_, text)| self.text(text).1);
        texts.max().unwrap_or(Found::Not)
    }

    /// Compare one corpus row: every text of it, each on its own.
    pub fn row(&mut self, row: &Row) -> Found {
        let (mut compared, mut found) = (false, Found::Not);
        for (i, (_, text)) in row.texts.iter().enumerate() {
            let (long_enough, how) = self.text(text);
            compared |= long_enough && i == row.primary;
            found = found.max(how);
        }
        self.comparison.seen(compared);
        found
    }
}
