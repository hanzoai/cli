//! The command line, so that another binary can mount it unchanged.

use std::io::{Read, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::json;

use crate::grading::Verdict;
use crate::items::{Fields, Source};
use crate::report::{Report, Role};
use crate::{corpus, grading, items, near as dup, overlap, render, report, thresholds};

/// The arguments of `hanzo dataset audit`, for any binary to mount.
#[derive(Args, Debug, Clone)]
pub struct Audit {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    output: Output,
}

#[derive(Args, Debug, Clone)]
#[group(multiple = false)]
struct Output {
    /// Print the canonical hanzo.audit/1 report
    #[arg(long, global = true)]
    json: bool,
    /// Print the SHA-256 of that report
    #[arg(long, global = true)]
    digest: bool,
    /// Print every computed figure, with item ids, as JSON (not for publishing)
    #[arg(long, global = true)]
    detail: bool,
}

#[derive(Args, Debug, Clone)]
struct Columns {
    /// JSON field holding the item id [default: id]
    #[arg(long)]
    id: Option<String>,
    /// [default: text]
    #[arg(long)]
    text: Option<String>,
    /// [default: label]
    #[arg(long)]
    label: Option<String>,
    /// [default: answer]
    #[arg(long)]
    answer: Option<String>,
}

impl Columns {
    fn fields(&self) -> Fields {
        let or = |named: &Option<String>, usual: String| named.clone().unwrap_or(usual);
        let usual = Fields::default();
        Fields {
            id: or(&self.id, usual.id),
            text: or(&self.text, usual.text),
            label: or(&self.label, usual.label),
            answer: or(&self.answer, usual.answer),
        }
    }

    /// A column the caller named must be in some row.
    fn check(&self, source: &Source) -> Result<(), String> {
        let has = source.columns;
        present(source, "--id", &self.id, has.id)?;
        present(source, "--text", &self.text, has.text)?;
        present(source, "--label", &self.label, has.label)?;
        present(source, "--answer", &self.answer, has.answer)
    }
}

fn present(source: &Source, flag: &str, named: &Option<String>, found: bool) -> Result<(), String> {
    match named {
        Some(name) if !found && source.rows > 0 => {
            Err(format!("no row has the column {name:?} named by {flag}"))
        }
        _ => Ok(()),
    }
}

/// How an audit ended, and the process exit code that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Measured, and nothing above the stated limits.
    Clean = 0,
    /// A leak above the limit, or a broken grader.
    Finding = 1,
    /// Something could not be measured. Bad input ends with the same code.
    Unmeasured = 2,
}

/// Share of an input that was not read or not comparable.
fn unread(source: &Source, wordless: u64) -> f64 {
    let all = source.rows + source.skipped;
    if all == 0 {
        0.0
    } else {
        (source.invalid + source.skipped + wordless) as f64 / all as f64
    }
}

fn share(name: &str, v: f64) -> Result<(), String> {
    if (0.0..=1.0).contains(&v) {
        Ok(())
    } else {
        Err(format!("{name} must lie in 0..1"))
    }
}

/// The dataset a report is stored under, when the command does not read one.
#[derive(Args, Debug, Clone)]
struct Beside {
    /// JSON Lines file this audit belongs to
    #[arg(long)]
    dataset: Option<PathBuf>,
    #[arg(long, default_value = "dataset", requires = "dataset")]
    dataset_name: String,
}

impl Beside {
    fn record(&self, report: &mut Report) -> Result<(), String> {
        let Some(path) = &self.dataset else {
            return Ok(());
        };
        let source = items::read(path, &Fields::default(), |_| Ok(()))?;
        report.input(Role::Dataset, &self.dataset_name, &source, false, None)
    }
}

#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// Counts, labels, lengths and duplicates of an item set
    Corpus {
        /// JSON Lines file, or a directory of text files
        path: PathBuf,
        /// Label of the dataset in the report
        #[arg(long, default_value = "dataset")]
        name: String,
        #[command(flatten)]
        columns: Columns,
        #[arg(long, default_value_t = 10)]
        min_per_label: u64,
        /// Jaccard of word 5-grams at which two items are near duplicates
        #[arg(long, default_value_t = 0.8)]
        near: f64,
        #[arg(long, conflicts_with = "near")]
        no_near: bool,
        /// Groups named in text and detail output
        #[arg(long, default_value_t = 20)]
        examples: usize,
        #[arg(long, default_value_t = 4.0)]
        chars_per_token: f64,
        /// Share of rows that may be unreadable or without words
        #[arg(long, default_value_t = 0.0)]
        tolerate: f64,
    },
    /// How much of one item set also occurs in reference sets
    Contamination {
        /// The item set being checked
        path: PathBuf,
        /// Reference set (repeatable); without one nothing is measured
        #[arg(long)]
        against: Vec<PathBuf>,
        /// Label of each reference, in order
        #[arg(long)]
        ref_name: Vec<String>,
        #[arg(long, default_value = "dataset")]
        name: String,
        /// Words per n-gram (repeatable); the largest decides rows_hit
        #[arg(long = "n", default_values_t = [8, 13])]
        sizes: Vec<usize>,
        #[command(flatten)]
        columns: Columns,
        /// Text field of the references, if it differs
        #[arg(long)]
        ref_text: Option<String>,
        #[arg(long)]
        ref_answer: Option<String>,
        #[arg(long, default_value_t = 20)]
        examples: usize,
        /// Share of rows that may be unreadable, skipped or without words
        #[arg(long, default_value_t = 0.0)]
        tolerate: f64,
        /// Share of items that may be hit before it is a finding (exit 1)
        #[arg(long, default_value_t = 0.0)]
        max_rate: f64,
        /// The same for answers found in the same row as their prompt
        #[arg(long, default_value_t = 0.0)]
        max_answer_rate: f64,
        /// An answer of this many words is distinctive on its own
        #[arg(long, default_value_t = 4)]
        answer_words: usize,
        /// So is one of this many characters
        #[arg(long, default_value_t = 24)]
        answer_chars: usize,
        /// Count distinctive answers found alone towards --max-answer-rate
        #[arg(long)]
        count_answer_alone: bool,
    },
    /// Error rates of a grader on labelled probes
    Probes {
        /// JSON Lines: case, expected, got, suite?, max_tokens?, needed_tokens?
        path: PathBuf,
        #[arg(long, default_value = "probes")]
        name: String,
        /// Largest error rate of a balanced grader
        #[arg(long, default_value_t = 0.05)]
        tolerance: f64,
        /// Error rate that is broken on either side
        #[arg(long, default_value_t = 0.5)]
        broken: f64,
        #[command(flatten)]
        beside: Beside,
    },
    /// What pass rules block and admit
    Thresholds {
        /// JSON spec of gates, pairings and sample sizes
        spec: PathBuf,
        #[command(flatten)]
        beside: Beside,
    },
}

fn print(
    output: &Output,
    text: impl FnOnce() -> String,
    detail: &impl Serialize,
    report: impl FnOnce() -> Result<Report, String>,
) -> Result<(), String> {
    let body = if output.json {
        // No trailing newline: these bytes are the ones the digest covers.
        report()?.canonical()?
    } else if output.digest {
        report()?.digest()? + "\n"
    } else if output.detail {
        serde_json::to_string_pretty(detail).map_err(|e| e.to_string())? + "\n"
    } else {
        text()
    };
    match std::io::stdout().write_all(body.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// Largest thresholds spec.
const SPEC: usize = 1 << 20;

fn fields_json(f: &Fields) -> serde_json::Value {
    json!({"id": f.id, "text": f.text, "label": f.label, "answer": f.answer})
}

pub fn run(cli: Audit) -> Result<Outcome, String> {
    let output = cli.output;
    match cli.command {
        Command::Corpus {
            path,
            name,
            columns,
            min_per_label,
            near,
            no_near,
            examples,
            chars_per_token,
            tolerate,
        } => {
            share("tolerate", tolerate)?;
            if !chars_per_token.is_finite() || chars_per_token <= 0.0 {
                return Err("chars-per-token must be above 0".into());
            }
            let fields = columns.fields();
            let options = corpus::Options {
                min_per_label,
                near: (!no_near).then_some(near),
                examples,
                chars_per_token,
            };
            let profile = corpus::profile(&path, &fields, &options)?;
            columns.check(&profile.source)?;
            let why = if profile.items == profile.wordless {
                Some("no item has any words")
            } else if unread(&profile.source, profile.wordless) > tolerate {
                Some("rows unreadable, skipped or without words exceed the tolerance")
            } else {
                None
            };
            print(
                &output,
                || {
                    let note = why.map_or(String::new(), |w| format!("NOT MEASURED: {w}\n"));
                    note + &render::profile(&profile)
                },
                &json!({"profile": profile, "not_measured": why}),
                || {
                    let mut report = Report::new();
                    report.param("fields", fields_json(&fields));
                    if let Some(t) = options.near {
                        report.param("near_jaccard", t);
                        report.param("shingle", dup::SHINGLE);
                    }
                    if tolerate > 0.0 {
                        report.param("tolerate", tolerate);
                    }
                    report.input(Role::Dataset, &name, &profile.source, true, None)?;
                    report.corpus(&profile, why.is_none());
                    if let Some(why) = why {
                        report.unmeasured("corpus.duplicates", why);
                    }
                    Ok(report)
                },
            )?;
            Ok(why.map_or(Outcome::Clean, |_| Outcome::Unmeasured))
        }
        Command::Contamination {
            path,
            against,
            ref_name,
            name,
            sizes,
            columns,
            ref_text,
            ref_answer,
            examples,
            tolerate,
            max_rate,
            max_answer_rate,
            answer_words,
            answer_chars,
            count_answer_alone,
        } => {
            if against.is_empty() {
                return Err(
                    "contamination: not measured: no reference set (give --against)".into(),
                );
            }
            if !ref_name.is_empty() && ref_name.len() != against.len() {
                return Err("give one --ref-name per --against, or none".into());
            }
            share("tolerate", tolerate)?;
            share("max-rate", max_rate)?;
            share("max-answer-rate", max_answer_rate)?;
            let fields = columns.fields();
            let mut theirs = fields.clone();
            theirs.text = ref_text.clone().unwrap_or(theirs.text);
            theirs.answer = ref_answer.clone().unwrap_or(theirs.answer);
            let distinct = overlap::Distinct {
                words: answer_words,
                chars: answer_chars,
            };
            let index = overlap::Index::build(&path, &fields, &sizes, distinct)?;
            columns.check(index.source())?;
            let own = unread(index.source(), index.wordless()) > tolerate;
            let mut measured = Vec::new();
            let mut any = items::Columns::default();
            for (i, reference) in against.iter().enumerate() {
                let m = index.scan(reference, &theirs, examples)?;
                // A reference of objects must itself have the column.
                let has = m.source.columns;
                if m.source.objects > 0 {
                    present(&m.source, "--ref-text", &ref_text, has.text)?;
                    present(&m.source, "--ref-answer", &ref_answer, has.answer)?;
                }
                any.text |= has.text;
                any.answer |= has.answer;
                // Unnamed, a reference is called by its content, not its place.
                let label = ref_name
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| m.source.sha256[..12].to_string());
                report::label(&label)?;
                let over = |m: &overlap::Measured| {
                    let a = &m.answers;
                    let mut leaked = a.prompt_with_answer.items;
                    if count_answer_alone {
                        leaked += a.answer_alone.items;
                    }
                    m.rate > max_rate || (a.of > 0 && leaked as f64 / a.of as f64 > max_answer_rate)
                };
                let leak = over(&m);
                let why = if own {
                    Some(("contamination.dataset", "the item set is partly unreadable"))
                } else if unread(&m.source, 0) > tolerate {
                    Some((
                        "contamination.reference",
                        "a reference is partly unreadable",
                    ))
                } else {
                    None
                };
                measured.push((label, m, why, leak));
            }
            // And one of them must: plain text has no columns at all.
            for (flag, named, found) in [
                ("--ref-text", &ref_text, any.text),
                ("--ref-answer", &ref_answer, any.answer),
            ] {
                if let Some(name) = named.as_ref().filter(|_| !found) {
                    return Err(format!(
                        "no reference has the column {name:?} named by {flag}"
                    ));
                }
            }
            measured.sort_by(|a, b| (&a.1.source.sha256, &a.0).cmp(&(&b.1.source.sha256, &b.0)));
            // A copy of the item set is contamination whatever the limits, and
            // whatever else could not be read.
            let found = measured
                .iter()
                .any(|(_, m, why, leak)| m.source.same_as_dataset > 0 || why.is_none() && *leak);
            let missing = measured.iter().any(|(_, _, why, _)| why.is_some());
            print(
                &output,
                || {
                    measured
                        .iter()
                        .map(|(label, m, why, _)| {
                            let note = why.map_or(String::new(), |(_, w)| {
                                format!("NOT MEASURED: {w}; what follows is only what was read\n")
                            });
                            note + &render::contamination(label, m)
                        })
                        .collect()
                },
                &measured
                    .iter()
                    .map(|(label, m, why, _)| {
                        json!({"reference": label, "not_measured": why.map(|w| w.1), "measured": m})
                    })
                    .collect::<Vec<_>>(),
                || {
                    let mut report = Report::new();
                    report.param("ngram", sizes.clone());
                    report.param("answer_min_words", index.distinct().words);
                    report.param("answer_min_chars", index.distinct().chars);
                    report.param("fields", fields_json(&fields));
                    report.param("reference_fields", fields_json(&theirs));
                    if tolerate > 0.0 {
                        report.param("tolerate", tolerate);
                    }
                    report.input(
                        Role::Dataset,
                        &name,
                        index.source(),
                        true,
                        Some(index.short() + index.wordless()),
                    )?;
                    for (label, m, why, _) in &measured {
                        report.input(Role::Reference, label, &m.source, true, Some(m.short))?;
                        match why {
                            Some((what, reason)) => report.unmeasured(what, reason),
                            None => report.contamination(label, m),
                        }
                    }
                    Ok(report)
                },
            )?;
            Ok(match (found, missing) {
                (true, _) => Outcome::Finding,
                (false, true) => Outcome::Unmeasured,
                (false, false) => Outcome::Clean,
            })
        }
        Command::Probes {
            path,
            name,
            tolerance,
            broken,
            beside,
        } => {
            let cut = grading::Cutoffs {
                tolerance,
                broken,
                ..grading::Cutoffs::default()
            };
            let graded = grading::grade(&path, &cut)?;
            print(
                &output,
                || render::grading(&graded),
                &graded,
                || {
                    let mut report = Report::new();
                    report.param("confidence", cut.confidence);
                    beside.record(&mut report)?;
                    report.input(Role::Probes, &name, &graded.source, false, None)?;
                    report.grading(&graded);
                    Ok(report)
                },
            )?;
            let verdicts = || {
                graded
                    .cases
                    .iter()
                    .chain([&graded.total])
                    .map(|c| c.verdict)
            };
            Ok(if verdicts().any(|v| v == Verdict::Broken) {
                Outcome::Finding
            } else if verdicts().any(|v| v == Verdict::Unmeasured) {
                Outcome::Unmeasured
            } else {
                Outcome::Clean
            })
        }
        Command::Thresholds { spec, beside } => {
            let mut body = Vec::new();
            std::fs::File::open(&spec)
                .and_then(|f| f.take(SPEC as u64 + 1).read_to_end(&mut body))
                .map_err(|e| format!("cannot read {}: {e}", spec.display()))?;
            if body.len() > SPEC {
                return Err("spec: over 1 MiB".into());
            }
            let spec: thresholds::Spec =
                serde_json::from_slice(&body).map_err(|e| format!("spec: {e}"))?;
            let results = thresholds::evaluate(&spec)?;
            print(
                &output,
                || render::thresholds(&results),
                &results,
                || {
                    let mut report = Report::new();
                    // Of the spec as parsed: spacing and key order do not count.
                    let parsed = serde_json::to_vec(&spec).map_err(|e| e.to_string())?;
                    report.param("spec_sha256", items::sha256(&parsed));
                    let gates = &spec.gates;
                    if gates
                        .iter()
                        .any(|g| g.defect || g.parts.iter().flatten().any(|p| p.defect))
                    {
                        // The curves are over accuracy with no defects at all.
                        report.param("curve_defect_rate", 0);
                    }
                    beside.record(&mut report)?;
                    report.thresholds(&results);
                    Ok(report)
                },
            )?;
            Ok(Outcome::Clean)
        }
    }
}
