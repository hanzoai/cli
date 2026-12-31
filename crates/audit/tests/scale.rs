//! One million items. Run with `cargo test --release --test scale -- --ignored`.

mod seed;

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use audit::corpus::{profile, Options};
use audit::items::Fields;
use audit::overlap::{Distinct, Index};
use seed::{sentence, Scratch, Seed};

const ITEMS: usize = 1_000_000;

/// Every hundredth item repeats the one before it; the one after that changes
/// its last word only.
fn generate(path: &Path, seed: u64) {
    let mut seed = Seed::new(seed);
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut last = String::new();
    for i in 0..ITEMS {
        let text = match i % 100 {
            1 => last.clone(),
            2 => format!("{} changed", last.rsplit_once(' ').unwrap().0),
            _ => sentence(&mut seed, 24, 50_000),
        };
        writeln!(out, "{{\"id\":\"i{i}\",\"text\":\"{text}\"}}").unwrap();
        last = text;
    }
}

#[test]
#[ignore = "one million items; release build"]
fn one_million() {
    let dir = Scratch::new("scale");
    let (set, other) = (dir.0.join("set.jsonl"), dir.0.join("other.jsonl"));
    generate(&set, 1);
    generate(&other, 2);

    let start = Instant::now();
    let p = profile(&set, &Fields::default(), &Options::default()).unwrap();
    println!("corpus: {:.1?}", start.elapsed());
    assert_eq!(p.items, ITEMS as u64);
    assert_eq!(p.exact.redundant, ITEMS as u64 / 100);
    // Each edited copy keeps 19 of 21 shingles of its source.
    let near = p.near.unwrap().duplicates.redundant;
    assert!(near > ITEMS as u64 * 95 / 10_000, "{near}");

    let start = Instant::now();
    let index = Index::build(&set, &Fields::default(), &[8, 13], Distinct::default()).unwrap();
    let apart = index.scan(&other, &Fields::default(), 20).unwrap();
    println!("contamination: {:.1?}", start.elapsed());
    assert_eq!(apart.rows_hit, 0);
}
