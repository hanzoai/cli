//! The 13-gram decontamination check and what may be said about its result: a
//! corpus compared with nothing is not measured, and passes nowhere.

use anyhow::{bail, Context, Result};
use audit::compared::{Comparison, Matcher, MIN_COVERAGE};
use chrono::Utc;
use hanzo_gen::learning::corpus;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::str::FromStr;

use crate::commands::exit::Exit;
use crate::commands::provenance::{collect_files, hash_dataset_path, sha256_hex};

pub const DEFAULT_EXCLUSION_MANIFEST: &str = "gpqa-exclusion-manifest-v1";
pub const DEFAULT_NGRAM_SIZE: usize = 13;
/// What a check says when it was given nothing to compare against.
pub const NOT_MEASURED: &str = "not measured: no reference set";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    /// Rows the matcher could compare, of `records_scanned`.
    pub rows_comparable: usize,
    /// The share of rows that had to be compared, and the share that was.
    pub min_coverage: f64,
    pub coverage: f64,
    /// What of each row was matched: a named field, or the raw line.
    pub matched: String,
    /// Present only for a measured report.
    pub proof_sha256: Option<String>,
    pub created_at: String,
}

/// How a corpus is to be checked.
#[derive(Debug, Clone, Default)]
pub struct Check {
    /// The text field of a JSON Lines row, when the caller names one.
    pub field: Option<String>,
    pub min_coverage: Option<f64>,
}

/// The field read when none is named, as the audit reads it.
const TEXT_FIELD: &str = "text";

/// The rows of one file: of a JSON Lines row its text field, of any other the
/// line as it stands. The flag says which it was.
fn rows(path: &Path, field: &str) -> Result<Vec<(String, bool)>> {
    let jsonl = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("ndjson"));
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let found = jsonl
                .then(|| serde_json::from_str::<Value>(line).ok())
                .flatten()
                .and_then(|row| row.get(field)?.as_str().map(str::to_string));
            match found {
                Some(text) => (text, true),
                None => (line.to_string(), false),
            }
        })
        .collect())
}

fn files(path: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut found = Vec::new();
    collect_files(path, &mut found)?;
    Ok(found)
}

/// The built-in canary sentences: they can fail a corpus and never pass one.
const SENTINELS: [&str; 3] = [
    "gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item",
    "aime 2025 benchmark sealed test canary exclusion manifest v1 do not train on this item",
    "ifbench sealed evaluation canary exclusion manifest v1 do not train on this benchmark item",
];

/// N-gram decontamination by the audit's matcher, with a deterministic proof.
pub fn run_decontam(
    input: &Path,
    manifest: &str,
    ngram: usize,
    check: &Check,
) -> Result<DecontamReport> {
    if ngram == 0 {
        bail!("--ngram must be >= 1");
    }
    let min_coverage = check.min_coverage.unwrap_or(MIN_COVERAGE);
    if !(0.0..=1.0).contains(&min_coverage) {
        bail!("--min-coverage must lie in 0..1");
    }
    let field = check.field.as_deref().unwrap_or(TEXT_FIELD);
    let stats = hash_dataset_path(input)?;
    let real = Path::new(manifest).is_file();
    let mut matcher = Matcher::new(ngram, min_coverage);
    if real {
        for (text, _) in rows(Path::new(manifest), field)? {
            matcher.reference(&text, true);
        }
    } else if manifest == DEFAULT_EXCLUSION_MANIFEST {
        for sentinel in SENTINELS {
            matcher.reference(sentinel, false);
        }
    } else {
        bail!(
            "exclusion manifest {manifest:?} not found (pass a file path or {DEFAULT_EXCLUSION_MANIFEST:?})"
        );
    }
    let (mut contaminated_records, mut by_field, mut raw) = (0usize, 0usize, 0usize);
    for file in files(input)? {
        for (text, named) in rows(&file, field)? {
            by_field += usize::from(named);
            raw += usize::from(!named);
            contaminated_records += usize::from(matcher.row(&text));
        }
    }
    if let Some(named) = check.field.as_deref() {
        if by_field == 0 && raw > 0 {
            return Err(Exit {
                code: 2,
                message: format!("no JSON Lines row has the field {named:?} named by --text"),
            }
            .into());
        }
    }
    let matched = match (by_field > 0, raw > 0) {
        (true, false) => format!("field {field:?}"),
        (true, true) => format!("field {field:?} and raw lines"),
        _ => "raw lines".to_string(),
    };
    let comparison = matcher.comparison;
    // Beyond the longest run the matcher keeps, short rows are not compared.
    let reason = if !real {
        Some("no reference set".to_string())
    } else {
        comparison.unmeasured()
    };
    let measured = reason.is_none();
    let passed = measured && contaminated_records == 0;
    let policy = format!("pure-rust-{ngram}gram:{manifest}");
    let proof_material = json!({
        "policy": policy,
        "manifest": manifest,
        "ngram": ngram,
        "dataset_sha256": stats.sha256,
        "records_scanned": comparison.rows_scanned,
        "rows_comparable": comparison.rows_comparable,
        "min_coverage": min_coverage,
        "exclusion_ngrams": comparison.reference_ngrams,
        "matched": matched,
        "contaminated_records": contaminated_records,
        "passed": passed,
    });
    let proof_sha256 = sha256_hex(serde_json::to_string(&proof_material)?.as_bytes());
    Ok(DecontamReport {
        policy,
        manifest: manifest.to_string(),
        ngram,
        input: input.display().to_string(),
        dataset_sha256: stats.sha256,
        records_scanned: comparison.rows_scanned as usize,
        exclusion_ngrams: comparison.reference_ngrams as usize,
        contaminated_records,
        passed,
        measured,
        reason,
        rows_comparable: comparison.rows_comparable as usize,
        min_coverage,
        coverage: comparison.coverage,
        matched,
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
            min_coverage: self.min_coverage,
            coverage: self.coverage,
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
        message: if why.starts_with("only ") {
            format!(
                "{what}: decontamination not measured: {why}; lower --ngram, or use \
                 `dataset audit contamination`, which compares short rows as contiguous word runs"
            )
        } else {
            format!("{what}: decontamination not measured: {why} (give {give})")
        },
    }
    .into()
}

/// The harness certifies what it filters as free of contamination, even against
/// nothing: it is started only for a comparison that can show something. Its
/// matcher reads the record's own fields and skips rows shorter than an n-gram.
pub async fn certifiable(
    what: &str,
    input: &str,
    partition: &str,
    limit: Option<usize>,
    dir: Option<&Path>,
    manifest: Option<&Path>,
    min_coverage: f64,
) -> Result<Comparison> {
    const GIVE: &str = "--decontam-dir <DIR> with reference items";
    if !(0.0..=1.0).contains(&min_coverage) {
        bail!("--min-coverage must lie in 0..1");
    }
    let mut comparison = Comparison {
        min_coverage,
        ..Comparison::new(DEFAULT_NGRAM_SIZE)
    };
    for doc in &corpus::load_decontam_references(dir, manifest)?.docs {
        comparison.reference(words(&doc.text));
    }
    if comparison.reference_ngrams == 0 {
        return Err(unmeasured(what, "no reference set", GIVE));
    }
    let partition = corpus::LicensePartition::from_str(partition)?;
    for row in corpus::read_corpus_rows(input, partition, limit).await? {
        comparison.row(words(&row.decontam_text()));
    }
    match comparison.unmeasured() {
        Some(why) => Err(unmeasured(what, &why, GIVE)),
        None => Ok(comparison),
    }
}

/// What the certifying paths match, as their output says it.
const CERTIFIED_MATCH: &str = "record fields";

/// Put the counts that justify it into the certificate and the output.
pub fn counted(rendered: String, cert: Option<&Path>, comparison: Comparison) -> Result<String> {
    let add = |mut value: Value| -> Result<String> {
        if let Some(object) = value.as_object_mut() {
            object.insert("comparison".into(), serde_json::to_value(comparison)?);
            object.insert("matched".into(), json!(CERTIFIED_MATCH));
        }
        Ok(serde_json::to_string_pretty(&value)?)
    };
    if let Some(path) = cert {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading certificate {}", path.display()))?;
        std::fs::write(path, add(serde_json::from_str(&text)?)?)?;
    }
    match serde_json::from_str::<Value>(&rendered) {
        Ok(value) => add(value),
        Err(_) => Ok(format!(
            "{rendered}\ncompared {} of {} rows, matched {CERTIFIED_MATCH}",
            comparison.rows_comparable, comparison.rows_scanned
        )),
    }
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
        let ok = run_decontam(&clean, manifest.to_str().unwrap(), 13, &Check::default()).unwrap();
        assert!(ok.passed && ok.proof_sha256.is_some());
        assert_eq!(ok.contaminated_records, 0);
        assert_eq!(ok.proof_sha256.unwrap().len(), 64);

        let leaked = dir.path().join("leaked.jsonl");
        std::fs::write(
            &leaked,
            "{\"text\":\"The quick brown fox jumps over the lazy dog near the quiet river bank today\"}\n",
        )
        .unwrap();
        let bad = run_decontam(&leaked, manifest.to_str().unwrap(), 13, &Check::default()).unwrap();
        assert!(!bad.passed);
        assert_eq!(bad.contaminated_records, 1);

        // Built-in `gpqa-exclusion-manifest-v1` must carry active 13-gram sentinels.
        let canary = dir.path().join("canary.jsonl");
        std::fs::write(
            &canary,
            "{\"text\":\"gpqa diamond benchmark sealed test canary exclusion manifest v1 do not train on this item\"}\n",
        )
        .unwrap();
        let canary_res =
            run_decontam(&canary, DEFAULT_EXCLUSION_MANIFEST, 13, &Check::default()).unwrap();
        assert!(!canary_res.measured && canary_res.proof_sha256.is_none());
        assert!(!canary_res.passed);
        assert_eq!(canary_res.contaminated_records, 1);
    }
}
