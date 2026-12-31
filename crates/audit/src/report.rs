//! The one document a server stores beside a dataset version: `hanzo.audit/1`.
//!
//! It is deterministic. It holds no time, host, user, path, item text or item
//! id, its keys are sorted and its numbers are written one way, so the same
//! inputs and parameters give the same bytes and therefore the same digest.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::corpus::Profile;
use crate::grading::{Errors, Graded, Grading, Verdict};
use crate::items::{self, Source};
use crate::overlap::Measured;
use crate::thresholds::Results;

pub const SCHEMA: &str = "hanzo.audit/1";
/// Largest canonical report.
pub const LIMIT: usize = 1 << 20;
const CASES: usize = 1000;

#[derive(Debug, Serialize)]
pub struct Tool {
    pub name: &'static str,
    pub version: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Dataset,
    Reference,
    Probes,
}

#[derive(Debug, Serialize)]
pub struct Input {
    pub role: Role,
    /// A label the caller chose, never a path.
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
    pub rows: u64,
    /// Rows that could not be read; absent when the input was only hashed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid: Option<u64>,
    /// Directory entries that could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_hidden: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links_followed: Option<u64>,
    /// Reference files identical to the dataset; above zero is contamination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same_as_dataset: Option<u64>,
    /// Rows with fewer words than the smallest n-gram.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Count {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct Duplicates {
    /// Rows beyond the first of each group of identical texts.
    pub exact: u64,
    /// The same for near duplicates among the distinct texts, when searched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Corpus {
    pub rows: u64,
    pub invalid: u64,
    pub items: u64,
    pub labels: Vec<Count>,
    /// Label entropy over its maximum; absent without labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicates: Option<Duplicates>,
}

#[derive(Debug, Serialize)]
pub struct Contamination {
    pub reference: String,
    /// Items hit at any `n`, or repeated whole, and their share.
    pub rows_hit: u64,
    pub rate: f64,
    pub ngrams: Vec<Size>,
    pub prompts_exact: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answers: Option<Answers>,
}

#[derive(Debug, Serialize)]
pub struct Size {
    pub n: u64,
    pub rows_hit: u64,
    pub rate: f64,
    pub too_short: u64,
}

#[derive(Debug, Serialize)]
pub struct Answers {
    /// Items with an expected answer. Each counts in at most one of the three.
    pub of: u64,
    /// One reference row holds a run of the prompt and the answer.
    pub prompt_with_answer: u64,
    /// A distinctive answer on its own.
    pub answer_alone: u64,
    /// A short answer on its own: no evidence of anything.
    pub short_answer_alone: u64,
    /// `prompt_with_answer` over `of`.
    pub rate: f64,
}

#[derive(Debug, Serialize)]
pub struct Case {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    pub case: String,
    /// Probes with a known right verdict.
    pub probes: u64,
    /// Of them, how many should pass and how many should fail.
    pub expect_pass: u64,
    pub expect_fail: u64,
    /// Wrong answers accepted; absent when none was probed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub false_pass: Option<u64>,
    /// Correct answers rejected; absent when none was probed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub false_fail: Option<u64>,
    /// Errors of both kinds over `probes`; absent unless both sides were probed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lo: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hi: Option<f64>,
    pub verdict: Verdict,
}

/// A quantity that was not measured, and why. It is never written as zero.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Unmeasured {
    pub what: String,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Point {
    pub rate: f64,
    pub pass: f64,
}

#[derive(Debug, Serialize)]
pub struct Gate {
    pub gate: String,
    pub n: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub k: Option<u64>,
    pub curve: Vec<Point>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema: &'static str,
    pub tool: Tool,
    pub params: BTreeMap<String, Value>,
    pub inputs: Vec<Input>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corpus: Option<Corpus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contamination: Option<Vec<Contamination>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grading: Option<Vec<Case>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<Vec<Gate>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_measured: Vec<Unmeasured>,
}

/// Whether `name` is a label and not a path.
pub fn label(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.chars().count() > 100
        || name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
    {
        return Err("a name is a label of 1 to 100 characters, not a path".into());
    }
    Ok(())
}

impl Default for Report {
    fn default() -> Report {
        Report::new()
    }
}

impl Report {
    pub fn new() -> Report {
        Report {
            schema: SCHEMA,
            tool: Tool {
                name: "hanzo-audit",
                version: env!("CARGO_PKG_VERSION"),
            },
            params: BTreeMap::new(),
            inputs: Vec::new(),
            corpus: None,
            contamination: None,
            grading: None,
            thresholds: None,
            not_measured: Vec::new(),
        }
    }

    pub fn param(&mut self, name: &str, value: impl Into<Value>) {
        self.params.insert(name.to_string(), value.into());
    }

    /// Record that `what` was not measured. The list stays sorted and distinct.
    pub fn unmeasured(&mut self, what: &str, reason: &str) {
        let entry = Unmeasured {
            what: what.into(),
            reason: reason.into(),
        };
        if let Err(at) = self.not_measured.binary_search(&entry) {
            self.not_measured.insert(at, entry);
        }
    }

    /// Record an input. A dataset is one file, so that its digest is the file's.
    /// `short` is given for inputs that were read item by item.
    pub fn input(
        &mut self,
        role: Role,
        name: &str,
        source: &Source,
        read: bool,
        short: Option<u64>,
    ) -> Result<(), String> {
        label(name)?;
        if role == Role::Dataset && source.directory {
            return Err(
                "a directory is not a dataset to publish: audit each file on its own".into(),
            );
        }
        // Ordered by role and content, so the order of arguments does not show.
        let at = self.inputs.partition_point(|i| {
            (i.role, i.sha256.as_str(), i.name.as_str()) <= (role, &source.sha256, name)
        });
        self.inputs.insert(
            at,
            Input {
                role,
                name: name.to_string(),
                sha256: source.sha256.clone(),
                bytes: source.bytes,
                rows: source.rows,
                invalid: read.then_some(source.invalid),
                skipped: read.then_some(source.skipped),
                skipped_hidden: read.then_some(source.skipped_hidden),
                links_followed: read.then_some(source.links_followed),
                same_as_dataset: (read && role == Role::Reference)
                    .then_some(source.same_as_dataset),
                short,
            },
        );
        Ok(())
    }

    /// The profile; `complete` says enough of the file was read to count
    /// duplicates.
    pub fn corpus(&mut self, profile: &Profile, complete: bool) {
        // Above zero, the near-duplicate count is a floor.
        if let Some(n) = profile.near.as_ref().filter(|n| n.capped_buckets > 0) {
            self.param("near_capped_buckets", n.capped_buckets);
        }
        if profile.balance.is_none() {
            self.unmeasured("corpus.balance", "no item has a label");
        }
        if profile.near.is_none() {
            self.unmeasured("corpus.duplicates.near", "not searched");
        }
        self.unmeasured("contamination", "no reference set");
        self.corpus = Some(Corpus {
            rows: profile.source.rows,
            invalid: profile.source.invalid,
            items: profile.items,
            labels: profile
                .labels
                .iter()
                .map(|l| Count {
                    name: l.name.clone(),
                    count: l.count,
                })
                .collect(),
            balance: profile.balance.as_ref().map(|b| b.evenness),
            duplicates: complete.then(|| Duplicates {
                exact: profile.exact.redundant,
                near: profile.near.as_ref().map(|n| n.duplicates.redundant),
            }),
        });
    }

    pub fn contamination(&mut self, reference: &str, m: &Measured) {
        if m.answers.of == 0 {
            self.unmeasured("contamination.answers", "no item has an answer");
        }
        self.contamination
            .get_or_insert_with(Vec::new)
            .push(Contamination {
                reference: reference.to_string(),
                rows_hit: m.rows_hit,
                rate: m.rate,
                ngrams: m
                    .ngrams
                    .iter()
                    .map(|g| Size {
                        n: g.n as u64,
                        rows_hit: g.rows_hit,
                        rate: g.rate,
                        too_short: g.too_short,
                    })
                    .collect(),
                prompts_exact: m.prompts_exact.items,
                answers: (m.answers.of > 0).then(|| Answers {
                    of: m.answers.of,
                    prompt_with_answer: m.answers.prompt_with_answer.items,
                    answer_alone: m.answers.answer_alone.items,
                    short_answer_alone: m.answers.short_answer_alone.items,
                    rate: m.answers.prompt_with_answer.items as f64 / m.answers.of as f64,
                }),
            });
    }

    /// The worst cases, by the larger of their two error rates.
    pub fn grading(&mut self, grading: &Grading) {
        let mut graded: Vec<&Graded> = grading.cases.iter().collect();
        let worst = |c: &Graded| {
            let rate = |e: &Option<Errors>| e.as_ref().map_or(0.0, |e| e.rate);
            rate(&c.false_pass).max(rate(&c.false_fail))
        };
        graded.sort_by(|a, b| {
            worst(b)
                .total_cmp(&worst(a))
                .then_with(|| (&a.suite, &a.name).cmp(&(&b.suite, &b.name)))
        });
        for (what, missing) in [
            (
                "grading.false_pass",
                graded.iter().any(|c| c.false_pass.is_none()),
            ),
            (
                "grading.false_fail",
                graded.iter().any(|c| c.false_fail.is_none()),
            ),
        ] {
            if missing {
                self.unmeasured(what, "some case has no probe on that side");
            }
        }
        if graded.len() > CASES {
            self.param("cases_omitted", graded.len() - CASES);
        }
        if grading.total.unclear > 0 {
            self.param("unclear", grading.total.unclear);
        }
        self.grading = Some(
            graded
                .into_iter()
                .take(CASES)
                .map(|c| {
                    let of = |e: &Option<Errors>| e.as_ref().map_or(0, |e| e.of);
                    let both = c
                        .overall
                        .as_ref()
                        .filter(|_| c.false_pass.is_some() && c.false_fail.is_some());
                    Case {
                        suite: c.suite.clone(),
                        case: c.name.clone(),
                        probes: c.probes - c.unclear,
                        expect_pass: of(&c.false_fail),
                        expect_fail: of(&c.false_pass),
                        false_pass: c.false_pass.as_ref().map(|e| e.errors),
                        false_fail: c.false_fail.as_ref().map(|e| e.errors),
                        rate: both.map(|e| e.rate),
                        lo: both.map(|e| e.interval.low),
                        hi: both.map(|e| e.interval.high),
                        verdict: c.verdict,
                    }
                })
                .collect(),
        );
    }

    pub fn thresholds(&mut self, results: &Results) {
        self.thresholds = Some(
            results
                .gates
                .iter()
                .map(|g| Gate {
                    gate: items::short(&g.name, 128),
                    n: g.items as u64,
                    k: g.k.map(|k| k as u64),
                    curve: g
                        .curve
                        .p
                        .iter()
                        .zip(&g.curve.pass)
                        .map(|(&rate, &pass)| Point { rate, pass })
                        .collect(),
                })
                .collect(),
        );
    }

    /// The canonical bytes: compact, keys sorted, one spelling per number.
    pub fn canonical(&self) -> Result<String, String> {
        let value = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let mut out = String::new();
        write(&value, &mut out);
        if out.len() > LIMIT {
            return Err(format!(
                "the report is {} bytes, over the {LIMIT} limit",
                out.len()
            ));
        }
        Ok(out)
    }

    /// SHA-256 of the canonical bytes.
    pub fn digest(&self) -> Result<String, String> {
        Ok(items::hex(&Sha256::digest(self.canonical()?.as_bytes())))
    }
}

/// Ten significant digits, so that the last bits of one platform's `ln` do not
/// change a digest; spelled as RFC 8785 spells it.
fn number(x: f64) -> String {
    let x: f64 = format!("{x:.9e}").parse().unwrap_or(x);
    if x == 0.0 {
        "0".into()
    } else if (1e-6..1e21).contains(&x.abs()) {
        format!("{x}")
    } else {
        let e = format!("{x:e}");
        if e.contains("e-") {
            e
        } else {
            e.replace('e', "e+")
        }
    }
}

fn write(value: &Value, out: &mut String) {
    match value {
        Value::Number(n) if n.is_f64() => out.push_str(&number(n.as_f64().unwrap_or(0.0))),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            // Sorted here: a dependent may switch serde_json to insertion order.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(&Value::String(key.clone()), out);
                out.push(':');
                write(&map[key], out);
            }
            out.push('}');
        }
        other => {
            let _ = write!(out, "{other}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::number;

    #[test]
    fn numbers_have_one_spelling() {
        for (x, spelled) in [
            (1.0, "1"),
            (-0.0, "0"),
            (0.25, "0.25"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-80, "1.5e-80"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (2.0 / 3.0, "0.6666666667"),
            (-12.5, "-12.5"),
        ] {
            assert_eq!(number(x), spelled);
        }
    }
}
