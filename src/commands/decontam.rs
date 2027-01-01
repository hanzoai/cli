//! The 13-gram decontamination check and what may be said about its result: a
//! corpus compared with nothing is not measured, and passes nowhere.

use anyhow::{bail, Context, Result};
use audit::compared::{self, Comparison, Found, Matcher, MIN_COVERAGE, RUN_WORDS};
use audit::items::MAX_LINE;
use chrono::Utc;
use hanzo_gen::learning::corpus;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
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
    /// What of each row was matched: fields, or raw lines.
    pub matched: String,
    /// Rows too short to compare; they are neither findings nor compared.
    pub rows_too_short: usize,
    /// A shorter text is looked for inside reference text from this length.
    pub run_words: usize,
    /// Below it, only a whole reference text of this many words or characters.
    pub distinct_words: usize,
    pub distinct_chars: usize,
    /// `--min-coverage` below the floor: nothing is certified.
    pub exploratory: bool,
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

/// The first bytes of a file, which say whether it is compressed.
fn head(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(8).read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(bytes)
}

/// Each non-blank line of a file, one at a time.
fn lines(path: &Path, mut each: impl FnMut(&str) -> Result<()>) -> Result<()> {
    let file = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if read > MAX_LINE {
            return Err(Exit {
                code: 2,
                message: format!(
                    "{}: a line is longer than {} MiB",
                    path.display(),
                    MAX_LINE >> 20
                ),
            }
            .into());
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        if !text.trim().is_empty() {
            each(text)?;
        }
    }
}

fn json_lines(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("ndjson"))
}

fn licence_file(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| matches!(&*s.to_ascii_uppercase(), "LICENSE" | "COPYING" | "NOTICE"))
}

fn files(path: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    collect_files(path, &mut found)?;
    Ok(found)
}

/// Why a compressed file leaves a check unmade.
fn compression(path: &Path) -> Result<Option<String>> {
    Ok(compared::compressed(&head(path)?)
        .map(|kind| format!("a compressed file ({kind}): decompress it first")))
}

fn within(matcher: &mut Matcher, text: &str, counts: bool) -> Result<()> {
    matcher
        .reference(text, counts)
        .map_err(|message| Exit { code: 2, message }.into())
}

/// Which fields were matched, as the result says it.
fn described(named: Option<&str>, fields: &BTreeSet<String>, raw: usize) -> String {
    let listed: Vec<&str> = fields.iter().take(16).map(String::as_str).collect();
    let fields = match (named, listed.is_empty()) {
        (_, true) => return "raw lines".to_string(),
        (Some(name), false) => format!("field: {name}"),
        (None, false) => format!("every string field: {}", listed.join(", ")),
    };
    if raw > 0 {
        format!("{fields} and raw lines")
    } else {
        fields
    }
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
    let field = check.field.as_deref();
    let stats = hash_dataset_path(input)?;
    let real = Path::new(manifest).is_file();
    let mut matcher = Matcher::new(ngram, min_coverage);
    let mut skipped = None;
    if real {
        let reference = Path::new(manifest);
        skipped = compression(reference)?;
        if skipped.is_none() {
            // Every string of a reference row is reference text.
            lines(reference, |line| {
                for (_, text) in compared::row(line, json_lines(reference), None).texts {
                    within(&mut matcher, &text, true)?;
                }
                Ok(())
            })?;
        }
    } else if manifest == DEFAULT_EXCLUSION_MANIFEST {
        for sentinel in SENTINELS {
            within(&mut matcher, sentinel, false)?;
        }
    } else {
        bail!(
            "exclusion manifest {manifest:?} not found (pass a file path or {DEFAULT_EXCLUSION_MANIFEST:?})"
        );
    }
    let (mut contaminated_records, mut raw, mut fields) = (0usize, 0usize, BTreeSet::new());
    for file in files(input)? {
        if let Some(why) = compression(&file)? {
            skipped = Some(why);
            continue;
        }
        let json = json_lines(&file);
        // A licence beside the rows is searched, and is no row of the set.
        let licence = input.is_dir() && licence_file(&file);
        lines(&file, |line| {
            let row = compared::row(line, json, field);
            for (name, _) in &row.texts {
                match name {
                    Some(name) => {
                        fields.insert(audit::items::short(name, 64));
                    }
                    None => raw += 1,
                }
            }
            let found = if licence {
                matcher.find(&row)
            } else {
                matcher.row(&row)
            };
            contaminated_records += usize::from(found != Found::Not);
            Ok(())
        })?;
    }
    if let Some(named) = field {
        if fields.is_empty() && raw > 0 {
            return Err(Exit {
                code: 2,
                message: format!("no JSON Lines row has the field {named:?} named by --text"),
            }
            .into());
        }
    }
    let matched = described(field, &fields, raw);
    let comparison = matcher.comparison;
    let reason = if !real {
        Some("no reference set".to_string())
    } else {
        skipped.or_else(|| comparison.unmeasured())
    };
    let measured = reason.is_none();
    let exploratory = comparison.is_exploratory();
    let passed = measured && !exploratory && contaminated_records == 0;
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
        rows_too_short: comparison.rows_too_short as usize,
        run_words: RUN_WORDS,
        distinct_words: matcher.distinct.words,
        distinct_chars: matcher.distinct.chars,
        exploratory,
        proof_sha256: (measured && !exploratory).then_some(proof_sha256),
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
            rows_too_short: self.rows_too_short as u64,
            exploratory: self.exploratory,
        }
    }

    pub fn why(&self) -> &str {
        self.reason.as_deref().unwrap_or("no reference set")
    }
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

/// Largest reference the harness is given to load.
const REFERENCE_BYTES: u64 = 256 << 20;

/// The harness certifies what it filters as free of contamination, even against
/// nothing: it is started only for a comparison that can show something. It
/// removes rows that share a run of `n` words and never looks at shorter ones,
/// so those are matched here first and any copy refuses the run.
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
    let mut bytes = 0;
    for source in [dir, manifest].into_iter().flatten().filter(|p| p.exists()) {
        for file in files(source)? {
            if let Some(why) = compression(&file)? {
                return Err(unmeasured(what, &why, GIVE));
            }
            bytes += std::fs::metadata(&file)?.len();
        }
    }
    if bytes > REFERENCE_BYTES {
        return Err(unmeasured(
            what,
            "the reference is over 256 MiB: split it",
            GIVE,
        ));
    }
    let mut matcher = Matcher::new(DEFAULT_NGRAM_SIZE, min_coverage);
    for doc in &corpus::load_decontam_references(dir, manifest)?.docs {
        within(&mut matcher, &doc.text, true)?;
    }
    if matcher.comparison.reference_ngrams == 0 {
        return Err(unmeasured(what, "no reference set", GIVE));
    }
    let partition = corpus::LicensePartition::from_str(partition)?;
    let mut copied = 0;
    for record in corpus::read_corpus_rows(input, partition, limit).await? {
        let fields = [&record.question, &record.expected_answer, &record.solution];
        let mut texts: Vec<(Option<String>, String)> = fields
            .into_iter()
            .filter(|t| !t.is_empty())
            .map(|t| (None, t.clone()))
            .collect();
        texts.push((None, record.decontam_text()));
        let primary = texts.len() - 1;
        let row = compared::Row { texts, primary };
        copied += usize::from(matcher.row(&row) == Found::Short);
    }
    if copied > 0 {
        return Err(Exit {
            code: 1,
            message: format!(
                "{what}: {copied} rows shorter than {DEFAULT_NGRAM_SIZE} words copy reference \
                 text, which the harness's filter would keep: take them out"
            ),
        }
        .into());
    }
    match matcher.comparison.unmeasured() {
        Some(why) => Err(unmeasured(what, &why, GIVE)),
        None => Ok(matcher.comparison),
    }
}

/// What the certifying paths match, as their output says it.
const CERTIFIED_MATCH: &str = "record fields";

/// Put the counts that justify it, and what was not looked at, into the
/// certificate and the output.
pub fn counted(rendered: String, cert: Option<&Path>, comparison: Comparison) -> Result<String> {
    let uncovered = format!("{} rows too short to compare", comparison.rows_too_short);
    let add = |mut value: Value, certificate: &str| -> Result<String> {
        if let Some(object) = value.as_object_mut() {
            object.insert("comparison".into(), serde_json::to_value(comparison)?);
            object.insert("matched".into(), json!(CERTIFIED_MATCH));
            object.insert("uncovered".into(), json!(uncovered));
        }
        if comparison.is_exploratory() {
            let pointer = if certificate.is_empty() {
                Some(&mut value)
            } else {
                value.pointer_mut(certificate)
            };
            if let Some(object) = pointer.and_then(Value::as_object_mut) {
                object.insert("status".into(), json!("EXPLORATORY"));
                object.insert("passed".into(), json!(false));
            }
        }
        Ok(serde_json::to_string_pretty(&value)?)
    };
    if let Some(path) = cert {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading certificate {}", path.display()))?;
        std::fs::write(path, add(serde_json::from_str(&text)?, "")?)?;
    }
    match serde_json::from_str::<Value>(&rendered) {
        Ok(value) => add(value, "/certificate"),
        Err(_) => Ok(format!(
            "{rendered}\ncompared {} of {} rows (coverage {:.3}, minimum {}{}), {uncovered}, \
             matched {CERTIFIED_MATCH}",
            comparison.rows_comparable,
            comparison.rows_scanned,
            comparison.coverage,
            comparison.min_coverage,
            if comparison.is_exploratory() {
                ", exploratory"
            } else {
                ""
            }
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
