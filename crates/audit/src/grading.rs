//! How a grader errs, measured on probes whose right verdict is known. Running
//! the grader is the grader's business; this reads only its results.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::items::{self, Source};
use crate::stats::{self, Interval};

/// Most distinct cases, and suites, in one file.
const CASES: usize = 100_000;

#[derive(Clone, Copy, Debug)]
pub struct Cutoffs {
    /// Largest error rate, on either side, of a balanced grader.
    pub tolerance: f64,
    /// An error rate this high is broken whatever the other side does.
    pub broken: f64,
    pub confidence: f64,
}

impl Default for Cutoffs {
    fn default() -> Cutoffs {
        Cutoffs {
            tolerance: 0.05,
            broken: 0.5,
            confidence: 0.95,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Expected {
    Pass,
    Fail,
    Unclear,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Got {
    Pass,
    Fail,
}

#[derive(Debug, Deserialize)]
struct Probe {
    case: String,
    expected: Expected,
    got: Got,
    suite: Option<String>,
    /// Token limit the case is run with, and what a complete answer needs.
    max_tokens: Option<u64>,
    needed_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Verdict {
    Balanced,
    /// Wrong answers are accepted.
    LeansLenient,
    /// Correct answers are rejected.
    LeansStrict,
    Broken,
    /// No probes on one side, and nothing wrong on the other.
    Unmeasured,
}

#[derive(Debug, Serialize)]
pub struct Errors {
    pub errors: u64,
    pub of: u64,
    pub rate: f64,
    pub interval: Interval,
}

#[derive(Debug, Serialize)]
pub struct Headroom {
    /// Smallest `max_tokens - needed_tokens`; negative means a cut answer.
    pub least: i64,
    pub truncated: u64,
}

#[derive(Debug, Serialize)]
pub struct Graded {
    pub suite: Option<String>,
    pub name: String,
    pub probes: u64,
    /// Probes with no agreed right verdict; they count in no rate.
    pub unclear: u64,
    /// Correct answers rejected.
    pub false_fail: Option<Errors>,
    /// Wrong answers accepted.
    pub false_pass: Option<Errors>,
    /// Both kinds over every probe with a known verdict.
    pub overall: Option<Errors>,
    pub verdict: Verdict,
    pub headroom: Option<Headroom>,
}

#[derive(Debug, Serialize)]
pub struct Grading {
    pub source: Source,
    pub cases: Vec<Graded>,
    pub suites: Vec<Graded>,
    pub total: Graded,
}

#[derive(Default)]
struct Count {
    right: u64,
    rejected: u64,
    wrong: u64,
    accepted: u64,
    unclear: u64,
    headroom: Option<(i64, u64)>,
}

impl Count {
    fn add(&mut self, probe: &Probe) {
        match (&probe.expected, &probe.got) {
            (Expected::Pass, got) => {
                self.right += 1;
                self.rejected += u64::from(matches!(got, Got::Fail));
            }
            (Expected::Fail, got) => {
                self.wrong += 1;
                self.accepted += u64::from(matches!(got, Got::Pass));
            }
            (Expected::Unclear, _) => self.unclear += 1,
        }
        if let (Some(max), Some(needed)) = (probe.max_tokens, probe.needed_tokens) {
            let spare = (i128::from(max) - i128::from(needed))
                .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            let (least, cut) = self.headroom.get_or_insert((spare, 0));
            *least = (*least).min(spare);
            *cut += u64::from(spare < 0);
        }
    }

    fn graded(&self, suite: Option<String>, name: String, cut: &Cutoffs) -> Graded {
        let errors = |errors: u64, of: u64| {
            (of > 0).then(|| {
                let rate = errors as f64 / of as f64;
                Errors {
                    errors,
                    of,
                    rate,
                    interval: stats::wilson(rate, of as usize, cut.confidence),
                }
            })
        };
        let false_fail = errors(self.rejected, self.right);
        let false_pass = errors(self.accepted, self.wrong);
        let rate = |e: &Option<Errors>| e.as_ref().map_or(0.0, |e| e.rate);
        let (strict, lenient) = (rate(&false_fail), rate(&false_pass));
        let (strict_bad, lenient_bad) = (strict > cut.tolerance, lenient > cut.tolerance);
        let verdict = if strict >= cut.broken || lenient >= cut.broken {
            Verdict::Broken
        } else {
            match (strict_bad, lenient_bad) {
                (true, true) => Verdict::Broken,
                (true, false) => Verdict::LeansStrict,
                (false, true) => Verdict::LeansLenient,
                (false, false) if false_fail.is_none() || false_pass.is_none() => {
                    Verdict::Unmeasured
                }
                (false, false) => Verdict::Balanced,
            }
        };
        Graded {
            suite,
            name,
            probes: self.right + self.wrong + self.unclear,
            unclear: self.unclear,
            false_fail,
            false_pass,
            overall: errors(self.rejected + self.accepted, self.right + self.wrong),
            verdict,
            headroom: self
                .headroom
                .map(|(least, truncated)| Headroom { least, truncated }),
        }
    }
}

/// Grade the probe results at `path`. Any malformed line is an error: a results
/// file is a tool's output, and a dropped probe would flatter the grader.
pub fn grade(path: &Path, cut: &Cutoffs) -> Result<Grading, String> {
    if !(0.0..1.0).contains(&cut.tolerance) || !(cut.broken > 0.0 && cut.broken <= 1.0) {
        return Err("tolerance must lie in [0, 1) and broken in (0, 1]".into());
    }
    // A case is the pair of its suite and its name: neither is joined to the other.
    let mut cases: BTreeMap<(Option<String>, String), Count> = BTreeMap::new();
    let mut suites: BTreeMap<String, Count> = BTreeMap::new();
    let mut total = Count::default();
    let mut hasher = Sha256::new();
    let mut rows = 0;
    let bytes = items::lines(path, &mut hasher, |number, line| {
        // The parser's own message can quote the line, so it is not passed on.
        let probe: Probe = serde_json::from_slice(line).map_err(|_| {
            format!("line {number}: not a probe (case, expected pass|fail|unclear, got pass|fail)")
        })?;
        rows += 1;
        let names = [Some(&probe.case), probe.suite.as_ref()];
        if names
            .into_iter()
            .flatten()
            .any(|n| n.chars().any(char::is_control))
        {
            return Err(format!(
                "line {number}: a case or suite name holds a control character"
            ));
        }
        let case = items::short(&probe.case, 128);
        let suite = probe.suite.as_deref().map(|s| items::short(s, 64));
        if let Some(suite) = &suite {
            suites.entry(suite.clone()).or_default().add(&probe);
        }
        cases.entry((suite, case)).or_default().add(&probe);
        if cases.len() > CASES || suites.len() > CASES {
            return Err(format!("over {CASES} distinct cases"));
        }
        total.add(&probe);
        Ok(())
    })?;
    if rows == 0 {
        return Err("not measured: the file holds no probes".into());
    }
    Ok(Grading {
        source: Source {
            sha256: items::hex(&hasher.finalize()),
            bytes,
            rows,
            invalid: 0,
            skipped: 0,
            skipped_hidden: 0,
            links_followed: 0,
            same_as_dataset: 0,
            columns: items::Columns::default(),
            objects: rows,
            directory: false,
        },
        cases: cases
            .into_iter()
            .map(|((suite, name), count)| count.graded(suite, name, cut))
            .collect(),
        suites: suites
            .into_iter()
            .map(|(name, count)| count.graded(None, name, cut))
            .collect(),
        total: total.graded(None, "total".into(), cut),
    })
}
