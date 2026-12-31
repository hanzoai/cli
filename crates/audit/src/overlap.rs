//! Contamination of an item set by a reference: how much of each item's wording
//! occurs in the reference as runs of words, and whether its expected answer
//! does, in the same row as its prompt or on its own.
//!
//! Only the item set is held in memory; the reference is streamed, so it may be
//! of any size.

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;

use crate::items::{self, Fields, Names, Source};
use crate::ngram;

/// Overlap levels whose share of items is reported.
pub const LEVELS: [f64; 4] = [0.25, 0.5, 0.9, 1.0];
/// Longest and most n-gram sizes.
pub const MAX_N: usize = 64;
const MAX_SIZES: usize = 8;
/// Largest item set indexed, in items and in words.
pub const MAX_ITEMS: usize = 10_000_000;
pub const MAX_WORDS: u64 = 200_000_000;

/// How long an answer must be for its presence alone to mean something.
#[derive(Clone, Copy, Debug)]
pub struct Distinct {
    pub words: usize,
    pub chars: usize,
}

impl Default for Distinct {
    fn default() -> Distinct {
        Distinct {
            words: 4,
            chars: 24,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Measured {
    pub source: Source,
    /// Items with at least one word: the denominator of every share.
    pub items: u64,
    /// Reference rows too short for the smallest `n`.
    pub short: u64,
    /// Items hit at any `n`, or repeated whole.
    pub rows_hit: u64,
    pub rate: f64,
    pub ngrams: Vec<Gram>,
    pub prompts_exact: Exact,
    pub answers: Answers,
}

#[derive(Debug, Serialize)]
pub struct Gram {
    pub n: usize,
    /// Items shorter than `n` words, matched whole as one run of words.
    pub too_short: u64,
    /// Items sharing a run of `n` words, or held whole if shorter.
    pub rows_hit: u64,
    pub rate: f64,
    pub levels: Vec<Level>,
    pub mean: f64,
    /// Items per tenth of overlap; 1.0 falls in the last.
    pub histogram: [u64; 10],
    pub top: Vec<Hit>,
}

#[derive(Debug, Serialize)]
pub struct Level {
    pub at: f64,
    pub items: u64,
    pub share: f64,
}

#[derive(Debug, Serialize)]
pub struct Exact {
    /// Items that have the field: the denominator.
    pub of: u64,
    pub items: u64,
    pub ids: Vec<String>,
}

/// Where expected answers were found. Each item counts in at most one.
#[derive(Debug, Serialize)]
pub struct Answers {
    /// Items with an expected answer: the denominator.
    pub of: u64,
    /// One reference row holds both a run of the prompt and the answer.
    pub prompt_with_answer: Found,
    /// Otherwise, a distinctive answer occurs somewhere.
    pub answer_alone: Found,
    /// Otherwise, a short answer occurs somewhere: expected by chance.
    pub short_answer_alone: Found,
}

#[derive(Debug, Serialize)]
pub struct Found {
    pub items: u64,
    pub ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Hit {
    pub id: String,
    pub hash: String,
    pub overlap: f64,
}

/// One reading of one item. An item with invisible characters has several.
struct Variant {
    item: u32,
    words: u32,
    hash: [u8; 32],
}

/// Runs held per entry, end to end.
#[derive(Default)]
struct Held {
    runs: Vec<u32>,
    ends: Vec<usize>,
}

impl Held {
    fn get(&self, i: usize) -> &[u32] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.runs[start..self.ends[i]]
    }
}

/// The distinct runs of each length that the item set asks about, numbered
/// across all lengths.
struct Tables {
    by_length: Vec<HashMap<u64, u32>>,
    runs: u32,
}

impl Tables {
    fn hold(&mut self, held: &mut Held, length: usize, key: u64) {
        let next = self.runs;
        let id = *self.by_length[length].entry(key).or_insert(next);
        self.runs += u32::from(id == next);
        held.runs.push(id);
    }

    /// Hold the runs of `n` words, or the whole of a shorter text.
    fn hold_all(&mut self, held: &mut Held, words: &[u64], n: usize) {
        if words.len() > n {
            for key in ngram::grams(words, n) {
                self.hold(held, n, key);
            }
        } else if !words.is_empty() {
            self.hold(held, words.len(), ngram::key(words));
        }
    }
}

/// The distinct expected answers.
#[derive(Default)]
struct Expected {
    ids: HashMap<[u8; 32], u32>,
    /// The runs that must all be present for the answer to be.
    runs: Held,
    /// Answers by their first run.
    starts: HashMap<u32, Vec<u32>>,
}

/// The item set, indexed once and scanned against any number of references.
pub struct Index {
    source: Source,
    sizes: Vec<usize>,
    distinct: Distinct,
    names: Names,
    tables: Tables,
    variants: Vec<Variant>,
    /// Per size, what each variant holds.
    held: Vec<Held>,
    prompts: HashMap<[u8; 32], u32>,
    prompt_of: Vec<u32>,
    expected: Expected,
    /// The answer readings of each item, and whether it is distinctive.
    answers: Vec<(Vec<u32>, bool)>,
    /// (prompt run, answer, item), sorted.
    pairs: Vec<(u32, u32, u32)>,
    /// Items with no words, which nothing can be said about.
    wordless: u64,
    /// Items with fewer words than the smallest size.
    short: u64,
}

/// What one scan has seen.
struct Seen {
    /// The last reference row each run occurred in; 0 for none.
    runs: Vec<u32>,
    prompts: Vec<bool>,
    answers: Vec<bool>,
    /// Entries of `pairs` whose items are already flagged, by first of a range.
    paired: Vec<bool>,
    strong: Vec<bool>,
}

impl Index {
    pub fn build(
        path: &Path,
        fields: &Fields,
        sizes: &[usize],
        distinct: Distinct,
    ) -> Result<Index, String> {
        let mut sizes = sizes.to_vec();
        sizes.sort_unstable();
        sizes.dedup();
        if sizes.is_empty()
            || sizes.len() > MAX_SIZES
            || sizes[0] == 0
            || sizes[sizes.len() - 1] > MAX_N
        {
            return Err(format!(
                "give 1 to {MAX_SIZES} n-gram sizes of 1 to {MAX_N} words"
            ));
        }
        let longest = sizes[sizes.len() - 1];
        let mut index = Index {
            source: Source::default(),
            distinct,
            names: Names::default(),
            tables: Tables {
                by_length: vec![HashMap::new(); longest + 1],
                runs: 0,
            },
            variants: Vec::new(),
            held: sizes.iter().map(|_| Held::default()).collect(),
            prompts: HashMap::new(),
            prompt_of: Vec::new(),
            expected: Expected::default(),
            answers: Vec::new(),
            pairs: Vec::new(),
            wordless: 0,
            short: 0,
            sizes,
        };
        let mut total = 0u64;
        let source = items::read(path, fields, |item| index.add(item, &mut total))?;
        index.source = source;
        if index.names.is_empty() {
            return Err(format!(
                "not measured: the item set has no items with text in field {:?}",
                fields.text
            ));
        }
        index.pairs.sort_unstable();
        index.pairs.dedup();
        Ok(index)
    }

    fn add(&mut self, item: items::Item, total: &mut u64) -> Result<(), String> {
        let longest = self.sizes[self.sizes.len() - 1];
        let readings: Vec<(String, Vec<u64>)> = ngram::readings(&item.text)
            .into_iter()
            .map(|r| {
                let words = ngram::words(&r);
                (r, words)
            })
            .filter(|(_, words)| !words.is_empty())
            .collect();
        let Some(most) = readings.iter().map(|r| r.1.len()).max() else {
            self.wordless += 1;
            return Ok(());
        };
        *total += most as u64;
        if self.names.len() >= MAX_ITEMS || *total > MAX_WORDS {
            return Err(format!(
                "the item set is over {MAX_ITEMS} items or {MAX_WORDS} words: split it"
            ));
        }
        let number = self.names.len() as u32;
        self.short += u64::from(most < self.sizes[0]);
        self.names.push(&item.id);

        let mut answers = Vec::new();
        let mut distinctive = false;
        for reading in item
            .answer
            .as_deref()
            .map_or_else(Vec::new, ngram::readings)
        {
            let words = ngram::words(&reading);
            if words.is_empty() {
                continue;
            }
            // The first reading says how long the answer is.
            if answers.is_empty() {
                distinctive = words.len() >= self.distinct.words
                    || reading.chars().count() >= self.distinct.chars;
            }
            let next = self.expected.ids.len() as u32;
            let id = *self
                .expected
                .ids
                .entry(ngram::digest(&reading))
                .or_insert(next);
            if id == next {
                // Longer than the longest size: all of its runs of that size.
                self.tables
                    .hold_all(&mut self.expected.runs, &words, longest);
                self.expected.runs.ends.push(self.expected.runs.runs.len());
                let first = self.expected.runs.get(id as usize)[0];
                self.expected.starts.entry(first).or_default().push(id);
            }
            answers.push(id);
        }

        for (reading, words) in readings {
            let hash = ngram::digest(&reading);
            let next = self.prompts.len() as u32;
            self.prompt_of
                .push(*self.prompts.entry(hash).or_insert(next));
            self.variants.push(Variant {
                item: number,
                words: words.len() as u32,
                hash,
            });
            for (held, &n) in self.held.iter_mut().zip(&self.sizes) {
                let start = held.runs.len();
                self.tables.hold_all(held, &words, n);
                held.ends.push(held.runs.len());
                for &run in &held.runs[start..] {
                    self.pairs.extend(answers.iter().map(|&a| (run, a, number)));
                }
            }
        }
        self.answers.push((answers, distinctive));
        Ok(())
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn distinct(&self) -> Distinct {
        self.distinct
    }

    pub fn wordless(&self) -> u64 {
        self.wordless
    }

    pub fn short(&self) -> u64 {
        self.short
    }

    /// Stream `reference` past the index. `fields` names the reference's columns.
    pub fn scan(
        &self,
        reference: &Path,
        fields: &Fields,
        examples: usize,
    ) -> Result<Measured, String> {
        let mut seen = Seen {
            runs: vec![0; self.tables.runs as usize],
            prompts: vec![false; self.prompts.len()],
            answers: vec![false; self.expected.ids.len()],
            paired: vec![false; self.pairs.len()],
            strong: vec![false; self.names.len()],
        };
        let longest = self
            .tables
            .by_length
            .iter()
            .rposition(|t| !t.is_empty())
            .unwrap_or(0);
        let (mut row, mut usable, mut short) = (0u32, 0u64, 0u64);
        // The runs of the item set that occur in the current row.
        let mut found: Vec<u32> = Vec::new();
        let own = Some((self.source.bytes, self.source.sha256.as_str()));
        let source = items::read_counting(reference, fields, own, |item| {
            row = row
                .checked_add(1)
                .ok_or("the reference has too many rows")?;
            found.clear();
            let texts = ngram::readings(&item.text);
            short += u64::from(ngram::words(&texts[0]).len() < self.sizes[0]);
            for text in &texts {
                if let Some(&s) = self.prompts.get(&ngram::digest(text)) {
                    seen.prompts[s as usize] = true;
                }
            }
            let answers = item
                .answer
                .as_deref()
                .map_or_else(Vec::new, ngram::readings);
            // Runs never cross two fields, nor two readings.
            for normal in texts.iter().chain(&answers) {
                let words = ngram::words(normal);
                usable += u64::from(!words.is_empty());
                ngram::runs(&words, longest, |length, key| {
                    if let Some(&g) = self.tables.by_length[length].get(&key) {
                        if seen.runs[g as usize] != row {
                            seen.runs[g as usize] = row;
                            found.push(g);
                        }
                    }
                });
            }
            self.row(row, &found, &mut seen);
            Ok(())
        })?;
        if usable == 0 && source.invalid + source.skipped == 0 {
            return Err(
                "not measured: the reference has no text (check --ref-text and the file)".into(),
            );
        }
        Ok(self.tally(source, short, &seen, examples))
    }

    /// Which answers a row holds, and which items it holds prompt and answer of.
    fn row(&self, row: u32, found: &[u32], seen: &mut Seen) {
        let mut here: Vec<u32> = found
            .iter()
            .filter_map(|g| self.expected.starts.get(g))
            .flatten()
            .copied()
            .filter(|&a| {
                let runs = self.expected.runs.get(a as usize);
                runs.iter().all(|&g| seen.runs[g as usize] == row)
            })
            .collect();
        if here.is_empty() {
            return;
        }
        here.sort_unstable();
        for &a in &here {
            seen.answers[a as usize] = true;
        }
        for &g in found {
            let from = self.pairs.partition_point(|p| p.0 < g);
            let to = from + self.pairs[from..].partition_point(|p| p.0 == g);
            // Walk the shorter of the two lists.
            if to - from <= here.len() {
                for &(_, a, item) in &self.pairs[from..to] {
                    if here.binary_search(&a).is_ok() {
                        seen.strong[item as usize] = true;
                    }
                }
                continue;
            }
            for &a in &here {
                let at = from + self.pairs[from..to].partition_point(|p| p.1 < a);
                // Every item of a range is flagged at once, so each is walked once.
                if at < to && self.pairs[at].1 == a && !seen.paired[at] {
                    seen.paired[at] = true;
                    for p in self.pairs[at..to].iter().take_while(|p| p.1 == a) {
                        seen.strong[p.2 as usize] = true;
                    }
                }
            }
        }
    }

    fn tally(&self, source: Source, short: u64, seen: &Seen, examples: usize) -> Measured {
        let items = self.names.len();
        let share = |count: u64| count as f64 / items as f64;
        let mut whole = vec![false; items];
        // The first reading of each item names it.
        let mut hashes = vec![[0u8; 32]; items];
        let mut words = vec![0usize; items];
        for (v, variant) in self.variants.iter().enumerate().rev() {
            let i = variant.item as usize;
            whole[i] |= seen.prompts[self.prompt_of[v] as usize];
            hashes[i] = variant.hash;
            words[i] = words[i].max(variant.words as usize);
        }
        let mut hit = whole.clone();
        let mut ngrams = Vec::new();
        for (held, &n) in self.held.iter().zip(&self.sizes) {
            let mut overlaps = vec![0.0f64; items];
            for (v, variant) in self.variants.iter().enumerate() {
                let runs = held.get(v);
                let found = runs.iter().filter(|&&g| seen.runs[g as usize] != 0).count();
                let i = variant.item as usize;
                overlaps[i] = overlaps[i].max(found as f64 / runs.len() as f64);
            }
            let mut histogram = [0u64; 10];
            for (i, &o) in overlaps.iter().enumerate() {
                histogram[((o * 10.0) as usize).min(9)] += 1;
                hit[i] |= o > 0.0;
            }
            let count = |f: &dyn Fn(f64) -> bool| overlaps.iter().filter(|o| f(**o)).count() as u64;
            let mut top: Vec<usize> = (0..items).filter(|&i| overlaps[i] > 0.0).collect();
            top.sort_by(|&a, &b| {
                overlaps[b]
                    .total_cmp(&overlaps[a])
                    .then_with(|| hashes[a].cmp(&hashes[b]))
                    .then_with(|| self.names.get(a).cmp(self.names.get(b)))
            });
            let rows_hit = count(&|o| o > 0.0);
            ngrams.push(Gram {
                n,
                too_short: words.iter().filter(|&&w| w < n).count() as u64,
                rows_hit,
                rate: share(rows_hit),
                levels: LEVELS
                    .iter()
                    .map(|&at| {
                        let found = count(&|o| o >= at);
                        Level {
                            at,
                            items: found,
                            share: share(found),
                        }
                    })
                    .collect(),
                mean: overlaps.iter().sum::<f64>() / items as f64,
                histogram,
                top: top
                    .into_iter()
                    .take(examples)
                    .map(|i| Hit {
                        id: self.names.get(i).to_string(),
                        hash: items::hex(&hashes[i]),
                        overlap: overlaps[i],
                    })
                    .collect(),
            });
        }
        let ids = |found: &[usize]| {
            found
                .iter()
                .take(examples)
                .map(|&i| self.names.get(i).to_string())
                .collect()
        };
        let found = |list: Vec<usize>| Found {
            items: list.len() as u64,
            ids: ids(&list),
        };
        let (mut strong, mut alone, mut chance) = (Vec::new(), Vec::new(), Vec::new());
        let mut answered = 0;
        for (i, (readings, distinctive)) in self.answers.iter().enumerate() {
            if readings.is_empty() {
                continue;
            }
            answered += 1;
            if seen.strong[i] {
                strong.push(i);
            } else if readings.iter().any(|&a| seen.answers[a as usize]) {
                if *distinctive {
                    alone.push(i);
                } else {
                    chance.push(i);
                }
            }
        }
        let prompts: Vec<usize> = (0..items).filter(|&i| whole[i]).collect();
        let rows_hit = hit.iter().filter(|h| **h).count() as u64;
        Measured {
            source,
            items: items as u64,
            short,
            rows_hit,
            rate: share(rows_hit),
            ngrams,
            prompts_exact: Exact {
                of: items as u64,
                items: prompts.len() as u64,
                ids: ids(&prompts),
            },
            answers: Answers {
                of: answered,
                prompt_with_answer: found(strong),
                answer_alone: found(alone),
                short_answer_alone: found(chance),
            },
        }
    }
}
