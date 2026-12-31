//! Near duplicates: MinHash signatures with banding find candidate pairs, and
//! each pair is then confirmed by its exact Jaccard similarity.

use std::collections::HashMap;

use crate::ngram::{self, mix};

/// Words per shingle.
pub const SHINGLE: usize = 5;
const BANDS: usize = 16;
const ROWS: usize = 4;
/// Distinct items a crowded bucket compares each newcomer against.
const HEADS: usize = 32;

/// The shingle set of a normalised text; a text shorter than one shingle is one.
pub fn shingles(words: &[u64]) -> Vec<u64> {
    ngram::grams(words, words.len().min(SHINGLE))
}

pub fn jaccard(a: &[u64], b: &[u64]) -> f64 {
    let (mut i, mut j, mut both) = (0, 0, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                both += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let either = a.len() + b.len() - both;
    if either == 0 {
        0.0
    } else {
        both as f64 / either as f64
    }
}

/// Band keys of the signed items.
pub struct Index {
    hashes: Vec<(u64, u64)>,
    items: Vec<u32>,
    keys: Vec<[u32; BANDS]>,
}

impl Default for Index {
    fn default() -> Index {
        Index::new()
    }
}

impl Index {
    pub fn new() -> Index {
        let hashes = (0..(BANDS * ROWS) as u64)
            .map(|i| (mix(2 * i + 1) | 1, mix(2 * i + 2)))
            .collect();
        Index {
            hashes,
            items: Vec::new(),
            keys: Vec::new(),
        }
    }

    /// Sign item `ordinal`; ordinals must rise.
    pub fn add(&mut self, ordinal: u32, shingles: &[u64]) {
        if shingles.is_empty() {
            return;
        }
        let mut key = [0u32; BANDS];
        for (band, hashes) in self.hashes.chunks(ROWS).enumerate() {
            key[band] = hashes.iter().fold(0u64, |acc, &(a, b)| {
                let least = shingles
                    .iter()
                    .map(|&s| s.wrapping_mul(a).wrapping_add(b) >> 32)
                    .min()
                    .unwrap_or(0);
                mix(acc ^ least)
            }) as u32;
        }
        self.items.push(ordinal);
        self.keys.push(key);
    }

    /// Items sharing a band key: the only ones that can be near each other.
    pub fn buckets(&self) -> Vec<Vec<u32>> {
        let mut out = Vec::new();
        let mut order: Vec<(u32, u32)> = Vec::with_capacity(self.items.len());
        for band in 0..BANDS {
            order.clear();
            order.extend(
                self.keys
                    .iter()
                    .zip(&self.items)
                    .map(|(k, &i)| (k[band], i)),
            );
            order.sort_unstable();
            out.extend(
                order
                    .chunk_by(|a, b| a.0 == b.0)
                    .filter(|run| run.len() > 1)
                    .map(|run| run.iter().map(|&(_, i)| i).collect()),
            );
        }
        out
    }
}

fn root(parent: &mut HashMap<u32, u32>, mut i: u32) -> u32 {
    loop {
        let up = *parent.get(&i).unwrap_or(&i);
        if up == i {
            return i;
        }
        let above = *parent.get(&up).unwrap_or(&up);
        parent.insert(i, above);
        i = above;
    }
}

/// Single-linkage clusters of items whose Jaccard reaches `threshold`, each
/// sorted, in order of first member. The flag counts buckets too crowded to
/// compare in full.
pub fn cluster(
    buckets: &[Vec<u32>],
    shingles: &HashMap<u32, Vec<u64>>,
    threshold: f64,
) -> (Vec<Vec<u32>>, u64) {
    let mut parent = HashMap::new();
    let mut capped = 0;
    for bucket in buckets {
        let mut heads: Vec<u32> = Vec::new();
        let mut full = false;
        for &item in bucket {
            let own = root(&mut parent, item);
            let joined = heads.iter().any(|&head| {
                let other = root(&mut parent, head);
                if other == own {
                    return true;
                }
                let near = jaccard(&shingles[&item], &shingles[&head]) >= threshold;
                if near {
                    parent.insert(own.max(other), own.min(other));
                }
                near
            });
            if !joined {
                if heads.len() < HEADS {
                    heads.push(item);
                } else {
                    full = true;
                }
            }
        }
        capped += u64::from(full);
    }
    let mut groups: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut members: Vec<u32> = shingles.keys().copied().collect();
    members.sort_unstable();
    for item in members {
        groups
            .entry(root(&mut parent, item))
            .or_default()
            .push(item);
    }
    let mut out: Vec<Vec<u32>> = groups.into_values().filter(|g| g.len() > 1).collect();
    out.sort_unstable();
    (out, capped)
}
