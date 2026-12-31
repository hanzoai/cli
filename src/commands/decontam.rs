//! The 13-gram decontamination check and what may be said about its result: a
//! corpus compared with nothing is not measured, and passes nowhere.

use anyhow::{bail, Context, Result};
use audit::compared::Comparison;
use chrono::Utc;
use hanzo_gen::autopilot::decontam::{verify_decontamination, DecontamDocument};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;

use crate::commands::exit::Exit;
use crate::commands::provenance::{collect_files, hash_dataset_path, sha256_hex};

pub const DEFAULT_EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
pub const DEFAULT_NGRAM_SIZE: usize = 13;
/// What a check says when it was given nothing to compare against.
pub const NOT_MEASURED: &str = "not measured: no reference set";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecontamReport {
    pub policy: String,
    pub manifest: String,
    pub ngram: usize,
    pub input: String,
    pub dataset_sha256: String,
    pub records_scanned: usize,
    pub exclusion_ngrams: usize,
    pub contaminated_records: usize,
    /// Compared with a reference set, and nothing of it found.
    pub passed: bool,
    /// False when no reference set was given: only the built-in canary
    /// sentences were looked for, which can fail a corpus and never pass one.
    pub measured: bool,
    /// Why it was not measured.
    pub reason: Option<String>,
    /// Rows of at least `ngram` words, of `records_scanned`.
    pub rows_comparable: usize,
    /// Present only for a measured report.
    pub proof_sha256: Option<String>,
    pub created_at: String,
}

fn load_exclusion_documents(manifest: &str, n: usize) -> Result<(Vec<DecontamDocument>, usize)> {
    let p = Path::new(manifest);
    let mut docs = Vec::new();
    let mut total_ngrams = 0usize;
    if p.is_file() {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("reading exclusion manifest {}", p.display()))?;
        for (i, line) in raw.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            let tok_count = words(line);
            total_ngrams += tok_count.saturating_sub(n.saturating_sub(1));
            docs.push(DecontamDocument {
                id: format!("res:{i}"),
                split: "reserved".to_string(),
                text: line.to_string(),
            });
        }
        return Ok((docs, total_ngrams));
    }
    if manifest == DEFAULT_EXCLUSION_MANIFEST {
        for (i, sentinel) in [
            "gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item",
            "aime 2025 benchmark sealed test canary exclusion manifest v1 do not train on this item",
            "ifbench sealed evaluation canary exclusion manifest v1 do not train on this benchmark item",
        ]
        .iter()
        .enumerate()
        {
            let tok_count = sentinel.split_whitespace().count();
            total_ngrams += tok_count.saturating_sub(n.saturating_sub(1));
            docs.push(DecontamDocument {
                id: format!("sentinel:{i}"),
                split: "reserved".to_string(),
                text: (*sentinel).to_string(),
            });
        }
        return Ok((docs, total_ngrams));
    }
    bail!(
        "exclusion manifest {manifest:?} not found (pass a file path or {DEFAULT_EXCLUSION_MANIFEST:?})"
    );
}

/// Pure-Rust inverted-index 13-gram decontamination check powered by `hanzo-gen`,
/// producing a deterministic SHA-256 proof.
pub fn run_decontam(input: &Path, manifest: &str, ngram: usize) -> Result<DecontamReport> {
    if ngram == 0 {
        bail!("--ngram must be >= 1");
    }
    let stats = hash_dataset_path(input)?;
    let (reserved_docs, exclusion_ngrams) = load_exclusion_documents(manifest, ngram)?;
    // The built-in canary sentences are no reference set.
    let real = Path::new(manifest).is_file();
    let mut comparison = Comparison::new(ngram);
    if real {
        for doc in &reserved_docs {
            comparison.reference(words(&doc.text));
        }
    }
    let mut files = Vec::new();
    collect_files(input, &mut files)?;
    let mut dev_docs = Vec::new();
    for (fi, file) in files.iter().enumerate() {
        let bytes = std::fs::read(file)?;
        let text = String::from_utf8_lossy(&bytes);
        for (li, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            dev_docs.push(DecontamDocument {
                id: format!("dev:{fi}:{li}"),
                split: "train".to_string(),
                text: line.to_string(),
            });
        }
    }
    let records_scanned = dev_docs.len();
    // Use `hanzo-gen`'s integer-interned inverted-index engine for exact N-gram overlap.
    // Set semantic threshold > 1.0 here so lexical N-gram gate semantics remain exact.
    let gen_report = verify_decontamination(&dev_docs, &reserved_docs, ngram, 1.01);
    let contaminated_ids: HashSet<&str> = gen_report
        .hits
        .iter()
        .filter(|h| h.lexical_13gram_matches > 0)
        .map(|h| h.dev_id.as_str())
        .collect();
    let contaminated_records = contaminated_ids.len();
    for doc in &dev_docs {
        comparison.row(words(&doc.text));
    }
    let reason = if real {
        comparison.unmeasured()
    } else {
        Some("no reference set".to_string())
    };
    let measured = reason.is_none();
    let passed = measured && contaminated_records == 0;
    let policy = format!("pure-rust-{ngram}gram:{manifest}");
    let proof_material = json!({
        "policy": policy,
        "manifest": manifest,
        "ngram": ngram,
        "dataset_sha256": stats.sha256,
        "records_scanned": records_scanned,
        "exclusion_ngrams": exclusion_ngrams,
        "contaminated_records": contaminated_records,
        "rows_comparable": comparison.rows_comparable,
        "passed": passed,
    });
    let proof_sha256 = sha256_hex(serde_json::to_string(&proof_material)?.as_bytes());
    Ok(DecontamReport {
        policy,
        manifest: manifest.to_string(),
        ngram,
        input: input.display().to_string(),
        dataset_sha256: stats.sha256,
        records_scanned,
        exclusion_ngrams,
        contaminated_records,
        passed,
        measured,
        reason,
        rows_comparable: comparison.rows_comparable as usize,
        proof_sha256: measured.then_some(proof_sha256),
        created_at: Utc::now().to_rfc3339(),
    })
}

impl DecontamReport {
    /// The counts that justify the verdict, to be kept beside it.
    pub fn comparison(&self) -> Comparison {
        Comparison {
            ngram: self.ngram as u64,
            rows_scanned: self.records_scanned as u64,
            rows_comparable: self.rows_comparable as u64,
            reference_ngrams: self.exclusion_ngrams as u64,
        }
    }

    pub fn why(&self) -> &str {
        self.reason.as_deref().unwrap_or("no reference set")
    }
}

/// The words of a text as the matcher splits them.
pub fn words(text: &str) -> usize {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .count()
}

/// The refusal of anything that would claim a comparison that did not happen.
pub fn unmeasured(what: &str, why: &str, give: &str) -> anyhow::Error {
    Exit {
        code: 2,
        message: format!("{what}: decontamination not measured: {why} (give {give})"),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decontam_passes_clean_corpus_and_blocks_13gram_leak() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest.txt");
        std::fs::write(
            &manifest,
            "the quick brown fox jumps over the lazy dog near the quiet river bank today\n",
        )
        .unwrap();

        let clean = dir.path().join("clean.jsonl");
        std::fs::write(
            &clean,
            "{\"text\":\"Rust compiles safe native binaries without Python bridges and ships them to every supported machine\"}\n",
        )
        .unwrap();
        let ok = run_decontam(&clean, manifest.to_str().unwrap(), 13).unwrap();
        assert!(ok.passed && ok.proof_sha256.is_some());
        assert_eq!(ok.contaminated_records, 0);
        assert_eq!(ok.proof_sha256.unwrap().len(), 64);

        let leaked = dir.path().join("leaked.jsonl");
        std::fs::write(
            &leaked,
            "{\"text\":\"The quick brown fox jumps over the lazy dog near the quiet river bank today\"}\n",
        )
        .unwrap();
        let bad = run_decontam(&leaked, manifest.to_str().unwrap(), 13).unwrap();
        assert!(!bad.passed);
        assert_eq!(bad.contaminated_records, 1);

        // Built-in `gpqa-exclusion-manifest-v1` must carry active 13-gram sentinels.
        let canary = dir.path().join("canary.jsonl");
        std::fs::write(
            &canary,
            "{\"text\":\"gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item\"}\n",
        )
        .unwrap();
        let canary_res = run_decontam(&canary, DEFAULT_EXCLUSION_MANIFEST, 13).unwrap();
        assert!(canary_res.exclusion_ngrams >= 3);
        assert!(!canary_res.passed);
        assert_eq!(canary_res.contaminated_records, 1);
    }
}
