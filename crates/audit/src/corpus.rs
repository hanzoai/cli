//! The profile of one item set: size, labels, lengths and duplicates. Items are
//! named by id and hash; their text never leaves this module.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::Serialize;

use crate::items::{self, Fields, Names, Source};
use crate::overlap::{MAX_ITEMS, MAX_WORDS};
use crate::{near, ngram};

#[derive(Clone, Debug)]
pub struct Options {
    /// Labels with fewer items than this are listed.
    pub min_per_label: u64,
    /// Jaccard at which two items are near duplicates; `None` skips the search.
    pub near: Option<f64>,
    /// Duplicate groups named in the profile.
    pub examples: usize,
    pub chars_per_token: f64,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            min_per_label: 10,
            near: Some(0.8),
            examples: 20,
            chars_per_token: 4.0,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Profile {
    pub source: Source,
    /// Items that could be read.
    pub items: u64,
    /// Items with no words, which cannot be compared.
    pub wordless: u64,
    pub text_bytes: u64,
    pub tokens_estimated: u64,
    /// Every label, most frequent first.
    pub labels: Vec<Label>,
    pub unlabelled: u64,
    pub balance: Option<Balance>,
    pub lengths: Lengths,
    /// Items whose normalised text is identical.
    pub exact: Duplicates,
    pub near: Option<Near>,
}

#[derive(Debug, Serialize)]
pub struct Label {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct Balance {
    pub classes: u64,
    /// Largest share over smallest share.
    pub ratio: f64,
    /// Bits.
    pub entropy: f64,
    pub max_entropy: f64,
    /// Entropy over its maximum: 1 is perfectly even.
    pub evenness: f64,
    pub below_minimum: Vec<String>,
}

/// Lengths in characters.
#[derive(Debug, Default, Serialize)]
pub struct Lengths {
    pub min: u64,
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    pub max: u64,
    pub mean: f64,
    /// Items per power of two.
    pub histogram: Vec<Bin>,
}

#[derive(Debug, Serialize)]
pub struct Bin {
    pub up_to: u64,
    pub items: u64,
}

#[derive(Debug, Serialize)]
pub struct Duplicates {
    pub groups: u64,
    /// Items beyond the first of each group.
    pub redundant: u64,
    pub examples: Vec<Group>,
}

#[derive(Debug, Serialize)]
pub struct Group {
    /// SHA-256 of the first member's normalised text.
    pub hash: String,
    pub size: u64,
    pub ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Near {
    pub threshold: f64,
    #[serde(flatten)]
    pub duplicates: Duplicates,
    /// Buckets too crowded to compare in full; above zero the count is a floor.
    pub capped_buckets: u64,
}

struct Class {
    first: u32,
    size: u64,
    /// The next few members, to name them.
    others: Vec<u32>,
}

/// Longest label, in characters, and most distinct labels.
pub const LABEL: usize = 64;
pub const LABELS: usize = 1000;
const FREE_TEXT: &str = "this column does not look like a label";

/// Members named per group.
const NAMED: usize = 10;

fn summarise(
    mut groups: Vec<(u64, [u8; 32], Vec<u32>)>,
    names: &Names,
    examples: usize,
) -> Duplicates {
    let redundant = groups.iter().map(|g| g.0 - 1).sum();
    let count = groups.len() as u64;
    // Largest first, then by content, so the order of the input does not matter.
    groups.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let examples = groups
        .into_iter()
        .take(examples)
        .map(|(size, hash, members)| Group {
            hash: items::hex(&hash),
            size,
            ids: members
                .iter()
                .take(NAMED)
                .map(|&i| names.get(i as usize).to_string())
                .collect(),
        })
        .collect();
    Duplicates {
        groups: count,
        redundant,
        examples,
    }
}

fn lengths(counts: &BTreeMap<u64, u64>, total: u64) -> Lengths {
    if total == 0 {
        return Lengths::default();
    }
    let at = |q: f64| {
        let rank = ((q * total as f64).ceil() as u64).max(1);
        let mut seen = 0;
        counts
            .iter()
            .find(|(_, n)| {
                seen += **n;
                seen >= rank
            })
            .map_or(0, |(len, _)| *len)
    };
    let mut bins: BTreeMap<u64, u64> = BTreeMap::new();
    for (&len, &n) in counts {
        *bins.entry(len.max(1).next_power_of_two()).or_default() += n;
    }
    Lengths {
        min: at(0.0),
        p50: at(0.5),
        p90: at(0.9),
        p99: at(0.99),
        max: at(1.0),
        mean: counts.iter().map(|(l, n)| l * n).sum::<u64>() as f64 / total as f64,
        histogram: bins
            .into_iter()
            .map(|(up_to, items)| Bin { up_to, items })
            .collect(),
    }
}

fn balance(labels: &[Label], minimum: u64) -> Option<Balance> {
    let total: u64 = labels.iter().map(|l| l.count).sum();
    let (most, least) = (labels.first()?.count, labels.last()?.count);
    let entropy: f64 = labels
        .iter()
        .map(|l| {
            let p = l.count as f64 / total as f64;
            -p * p.log2()
        })
        .sum::<f64>()
        .max(0.0);
    let max_entropy = (labels.len() as f64).log2();
    Some(Balance {
        classes: labels.len() as u64,
        ratio: most as f64 / least as f64,
        entropy,
        max_entropy,
        // One class only is no balance at all.
        evenness: if labels.len() > 1 {
            (entropy / max_entropy).min(1.0)
        } else {
            0.0
        },
        below_minimum: labels
            .iter()
            .filter(|l| l.count < minimum)
            .map(|l| l.name.clone())
            .collect(),
    })
}

/// Profile the item set at `path`.
pub fn profile(path: &Path, fields: &Fields, options: &Options) -> Result<Profile, String> {
    if options.near.is_some_and(|t| !(t > 0.0 && t <= 1.0)) {
        return Err("the near-duplicate threshold must lie in (0, 1]".into());
    }
    let mut names = Names::default();
    let mut classes: HashMap<[u8; 32], Class> = HashMap::new();
    let mut labels: HashMap<String, u64> = HashMap::new();
    let mut sizes: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut text_bytes, mut chars, mut unlabelled) = (0u64, 0u64, 0u64);
    let (mut wordless, mut words) = (0u64, 0u64);
    let mut index = options.near.map(|_| near::Index::new());
    let source = items::read(path, fields, |item| {
        let ordinal = names.len() as u32;
        names.push(&item.id);
        let length = item.text.chars().count() as u64;
        text_bytes += item.text.len() as u64;
        chars += length;
        *sizes.entry(length).or_default() += 1;
        match &item.label {
            Some(label) => {
                if label.chars().any(char::is_control) {
                    return Err(format!(
                        "line {}: a label holds a control character",
                        item.line
                    ));
                }
                let long = label.chars().count() > LABEL;
                if long || (labels.len() >= LABELS && !labels.contains_key(label)) {
                    return Err(format!(
                        "{FREE_TEXT} (over {LABEL} characters or {LABELS} distinct values): \
                         name another with --label"
                    ));
                }
                *labels.entry(label.clone()).or_default() += 1;
            }
            None => unlabelled += 1,
        }
        let normal = ngram::normalise(&item.text);
        // A text with no words has nothing to be a duplicate of.
        words += normal.split(' ').count() as u64;
        if names.len() > MAX_ITEMS || words > MAX_WORDS {
            return Err(format!(
                "the item set is over {MAX_ITEMS} items or {MAX_WORDS} words: split it"
            ));
        }
        if normal.is_empty() {
            wordless += 1;
            return Ok(());
        }
        match classes.get_mut(&ngram::digest(&normal)) {
            Some(class) => {
                class.size += 1;
                if class.others.len() < NAMED {
                    class.others.push(ordinal);
                }
            }
            None => {
                classes.insert(
                    ngram::digest(&normal),
                    Class {
                        first: ordinal,
                        size: 1,
                        others: Vec::new(),
                    },
                );
                if let Some(index) = &mut index {
                    index.add(ordinal, &near::shingles(&ngram::words(&normal)));
                }
            }
        }
        Ok(())
    })?;

    let exact = summarise(
        classes
            .iter()
            .filter(|(_, c)| c.size > 1)
            .map(|(hash, c)| {
                let members = std::iter::once(c.first).chain(c.others.iter().copied());
                (c.size, *hash, members.collect())
            })
            .collect(),
        &names,
        options.examples,
    );
    drop(classes);

    let near = match (index, options.near) {
        (Some(index), Some(threshold)) => {
            let buckets = index.buckets();
            drop(index);
            let wanted: HashSet<u32> = buckets.iter().flatten().copied().collect();
            let mut sets: HashMap<u32, Vec<u64>> = HashMap::with_capacity(wanted.len());
            let mut hashes: HashMap<u32, [u8; 32]> = HashMap::with_capacity(wanted.len());
            // A second pass holds the shingles of candidates only.
            if !wanted.is_empty() {
                let mut ordinal = 0u32;
                let again = items::read(path, fields, |item| {
                    if wanted.contains(&ordinal) {
                        let normal = ngram::normalise(&item.text);
                        sets.insert(ordinal, near::shingles(&ngram::words(&normal)));
                        hashes.insert(ordinal, ngram::digest(&normal));
                    }
                    ordinal += 1;
                    Ok(())
                })?;
                if again != source {
                    return Err("the input changed while it was being read".into());
                }
            }
            let (clusters, capped_buckets) = near::cluster(&buckets, &sets, threshold);
            let groups = clusters
                .into_iter()
                .map(|members| {
                    let hash = members.iter().filter_map(|i| hashes.get(i)).min();
                    (
                        members.len() as u64,
                        hash.copied().unwrap_or_default(),
                        members,
                    )
                })
                .collect();
            Some(Near {
                threshold,
                duplicates: summarise(groups, &names, options.examples),
                capped_buckets,
            })
        }
        _ => None,
    };

    let mut labels: Vec<Label> = labels
        .into_iter()
        .map(|(name, count)| Label {
            name: items::short(&name, LABEL),
            count,
        })
        .collect();
    labels.sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    Ok(Profile {
        items: names.len() as u64,
        wordless,
        text_bytes,
        tokens_estimated: (chars as f64 / options.chars_per_token).ceil() as u64,
        balance: balance(&labels, options.min_per_label),
        labels,
        unlabelled,
        lengths: lengths(&sizes, names.len() as u64),
        exact,
        near,
        source,
    })
}
