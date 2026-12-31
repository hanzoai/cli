//! The one n-gram core: how text is spelled for matching, split into words, and
//! how runs of words are keyed.
//!
//! Matching ignores compatibility forms (NFKC), case and invisible characters.
//! A word is a run of letters and digits; in scripts written without spaces,
//! each character is a word of its own.

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

/// Characters that show nothing and must not break or join a match
/// (Unicode's default ignorable code points).
fn invisible(c: char) -> bool {
    matches!(u32::from(c),
        0x00AD | 0x034F | 0x061C | 0x115F..=0x1160 | 0x17B4..=0x17B5 | 0x180B..=0x180F
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
        | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFF8 | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF)
}

/// Scripts that do not separate words: Thai, Lao, Tibetan, Myanmar, Khmer,
/// kana, Bopomofo, Han and Yi.
fn unspaced(c: char) -> bool {
    matches!(u32::from(c),
        0x0E00..=0x0FFF | 0x1000..=0x109F | 0x1780..=0x17FF | 0x3040..=0x312F
        | 0x31A0..=0x31FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF
        | 0xF900..=0xFAFF | 0x20000..=0x3FFFF)
}

/// NFKC, case folded, without invisible characters.
fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| !invisible(*c))
        .nfkc()
        // Down, up, down folds what lowering alone keeps apart: the two Greek
        // sigmas, the sharp s and its capital, the long s.
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .filter(|c| !invisible(*c))
        .nfkc()
        .collect()
}

/// The ways `text` can be read for matching. The first strips invisible
/// characters. Text holding any is also read with them as word breaks, since
/// they are used in place of spaces: with every one a break, and with all but
/// the soft hyphen, which also hides inside words. A match under any reading
/// counts.
pub fn readings(text: &str) -> Vec<String> {
    let mut out = vec![normalise(text)];
    if text.chars().any(invisible) {
        for keep in [Some('\u{ad}'), None] {
            let broken: String = text
                .chars()
                .map(|c| {
                    if invisible(c) && Some(c) != keep {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            let reading = normalise(&broken);
            if !out.contains(&reading) {
                out.push(reading);
            }
        }
    }
    out
}

/// The words of `text` as matched, joined by single spaces.
pub fn normalise(text: &str) -> String {
    let folded = if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        fold(text)
    };
    let mut out = String::with_capacity(folded.len());
    let mut joined = false;
    for c in folded.chars() {
        if !c.is_alphanumeric() {
            joined = false;
            continue;
        }
        let alone = unspaced(c);
        if !out.is_empty() && (!joined || alone) {
            out.push(' ');
        }
        out.push(c);
        joined = !alone;
    }
    out
}

/// SHA-256 of a normalised text: the identity used for exact matches.
pub fn digest(normalised: &str) -> [u8; 32] {
    Sha256::digest(normalised.as_bytes()).into()
}

/// One 64-bit key per word of a normalised text.
pub fn words(normalised: &str) -> Vec<u64> {
    normalised
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(|w| {
            w.bytes().fold(0xcbf2_9ce4_8422_2325, |h: u64, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            })
        })
        .collect()
}

/// Scramble a key so that every bit depends on every other (splitmix64).
pub fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

const SEED: u64 = 0x2545_f491_4f6c_dd1d;

fn extend(run: u64, word: u64) -> u64 {
    mix(run ^ word)
}

/// The key of a whole run of words.
pub fn key(words: &[u64]) -> u64 {
    words.iter().fold(SEED, |h, &w| extend(h, w))
}

/// Visit every run of 1 to `longest` words with its length and key.
pub fn runs(words: &[u64], longest: usize, mut each: impl FnMut(usize, u64)) {
    for start in 0..words.len() {
        let mut h = SEED;
        for (i, &w) in words[start..].iter().take(longest).enumerate() {
            h = extend(h, w);
            each(i + 1, h);
        }
    }
}

/// The distinct keys of every run of `n` words, sorted. Empty when the text is
/// shorter than `n` words.
pub fn grams(words: &[u64], n: usize) -> Vec<u64> {
    if n == 0 || words.len() < n {
        return Vec::new();
    }
    let mut out: Vec<u64> = words.windows(n).map(key).collect();
    out.sort_unstable();
    out.dedup();
    out
}
