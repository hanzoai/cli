//! Evaluates a JSON description of pass thresholds: how often each gate blocks
//! a good model and passes a mediocre one.

use serde::{Deserialize, Serialize};

use crate::stats::{self, Block, Chance, Composite, Interval, Metric, Paired, Term};

/// Largest item count of one rule or metric.
const ITEMS: usize = 100_000;
/// Largest item count of a paired comparison (its cost grows with the square).
const PAIRS: usize = 5_000;
/// Largest item count of a gate made of parts.
const PARTED: usize = 7_000;
/// Most gates; blocks, metrics or members of one gate.
const GATES: usize = 200;
const PARTS: usize = 64;
const METRICS: usize = 16;
/// Most values of `good`, `mediocre` or `rho`; most entries of the other lists.
const LEVELS: usize = 16;
const ENTRIES: usize = 1000;
/// Most sample-size questions: each walks every size up to its answer.
const SAMPLES: usize = 100;
/// Most elementary steps across all gates, and across all pairings.
const WORK: f64 = 2e10;
/// Roughly how often one gate is evaluated: curve, rates and three roots.
const EVALUATIONS: f64 = 400.0;
/// Largest item count tried by the exact sample-size search.
const SEARCH: usize = 20_000;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Per-item accuracies a good model would have.
    #[serde(default = "good")]
    pub good: Vec<f64>,
    /// Per-item accuracies of a model that should not pass.
    #[serde(default = "mediocre")]
    pub mediocre: Vec<f64>,
    /// Intra-set correlations to repeat the table at.
    #[serde(default = "rho")]
    pub rho: Vec<f64>,
    #[serde(default = "confidence")]
    pub confidence: f64,
    #[serde(default)]
    pub gates: Vec<Gate>,
    /// Model qualities at which to report the parts of every `all` gate.
    #[serde(default)]
    pub points: Vec<Point>,
    #[serde(default)]
    pub paired: Vec<Pairing>,
    #[serde(default)]
    pub samples: Vec<Sample>,
    #[serde(default)]
    pub composites: Vec<Mix>,
}

fn good() -> Vec<f64> {
    vec![0.99, 0.97, 0.95]
}
fn mediocre() -> Vec<f64> {
    vec![0.90, 0.85, 0.80]
}
fn rho() -> Vec<f64> {
    vec![0.1, 0.3]
}
fn confidence() -> f64 {
    0.95
}

/// Exactly one of `n` + `k`, `parts`, `metrics` or `all`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub name: String,
    pub n: Option<usize>,
    /// Pass mark: of `n`, or of the total across `parts`.
    pub k: Option<usize>,
    pub parts: Option<Vec<Part>>,
    pub metrics: Option<Vec<Versus>>,
    pub composite: Option<Composite>,
    /// Names of earlier gates that must all pass (independent item sets).
    pub all: Option<Vec<String>>,
    /// The items succeed unless a zero-tolerance defect occurs.
    #[serde(default)]
    pub defect: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub n: usize,
    #[serde(default)]
    pub min: usize,
    #[serde(default)]
    pub defect: bool,
}

/// One metric of a gate that compares a candidate with a control.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Versus {
    pub name: String,
    pub n: usize,
    #[serde(default = "one")]
    pub weight: u64,
    /// Fixes the candidate's accuracy instead of the evaluated one.
    pub candidate: Option<f64>,
    pub control: Option<f64>,
    /// Percentage points the candidate may trail the control by.
    #[serde(default)]
    pub tolerance: f64,
    #[serde(default)]
    pub perfect: bool,
}

fn one() -> u64 {
    1
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub p: f64,
    #[serde(default)]
    pub defect: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pairing {
    pub name: String,
    pub n: usize,
    pub discordance: f64,
    #[serde(default)]
    pub delta: f64,
    /// Non-inferiority rule: pass when net losses are at most this.
    pub net_loss: Option<i64>,
    /// Find the largest net loss for this true shortfall.
    pub margin: Option<f64>,
    #[serde(default = "five")]
    pub alpha: f64,
    #[serde(default = "five")]
    pub beta: f64,
    pub observed: Option<Observed>,
}

fn five() -> f64 {
    0.05
}

/// Discordant items counted on a real paired run.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observed {
    pub candidate_only: usize,
    pub control_only: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub p1: f64,
    pub p0: f64,
    #[serde(default = "five")]
    pub alpha: f64,
    #[serde(default = "five")]
    pub beta: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mix {
    pub name: String,
    pub metrics: Vec<Share>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    pub name: String,
    pub n: usize,
    pub p: f64,
    #[serde(default = "one")]
    pub weight: u64,
}

#[derive(Debug, Serialize)]
pub struct Results {
    pub gates: Vec<GateResult>,
    pub points: Vec<PointResult>,
    pub paired: Vec<PairedResult>,
    pub samples: Vec<SampleResult>,
    pub composites: Vec<MixResult>,
}

#[derive(Debug, Serialize)]
pub struct GateResult {
    pub name: String,
    pub kind: &'static str,
    pub items: usize,
    pub k: Option<usize>,
    /// Per-item accuracy at which the gate passes 5 %, 50 % and 95 % of the time.
    /// Absent for comparisons, whose curve need not rise with accuracy.
    pub p05: Option<f64>,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub good: Vec<Rate>,
    pub mediocre: Vec<Rate>,
    /// Wilson interval of a result exactly at the pass mark.
    pub at_mark: Option<Interval>,
    pub correlated: Vec<Correlated>,
    /// For a comparison: chance that a perfect control makes passing impossible.
    pub saturated: Vec<Saturated>,
    pub curve: Curve,
}

#[derive(Debug, Serialize)]
pub struct Rate {
    pub p: f64,
    pub pass: f64,
    pub block: f64,
    /// Pass chance when one item of the set always fails.
    pub with_bad_item: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct Correlated {
    pub rho: f64,
    pub good: Vec<Rate>,
    pub mediocre: Vec<Rate>,
}

#[derive(Debug, Serialize)]
pub struct Saturated {
    pub p: f64,
    pub chance: f64,
}

#[derive(Debug, Serialize)]
pub struct Curve {
    pub p: Vec<f64>,
    pub pass: Vec<f64>,
}

#[derive(Debug, Serialize)]
pub struct PointResult {
    pub p: f64,
    pub defect: f64,
    pub gate: String,
    pub pass: f64,
    pub block: f64,
    pub parts: Vec<PartShare>,
}

#[derive(Debug, Serialize)]
pub struct PartShare {
    pub name: String,
    pub pass: f64,
    /// Share of the gate's `-ln P(pass)` owed to this part.
    pub share: f64,
}

#[derive(Debug, Serialize)]
pub struct PairedResult {
    pub name: String,
    pub strictly_better: f64,
    pub not_worse: f64,
    /// Pass chance when only a significantly worse McNemar result blocks.
    pub guard: f64,
    pub net_loss: Option<NetLoss>,
    pub margin: Option<Margin>,
    pub observed: Option<ObservedResult>,
}

#[derive(Debug, Serialize)]
pub struct NetLoss {
    pub m: i64,
    pub pass: f64,
    pub block: f64,
}

#[derive(Debug, Serialize)]
pub struct Margin {
    pub margin: f64,
    pub beta: f64,
    /// Largest net loss holding the worse model to `beta`; absent if none does.
    pub m: Option<i64>,
    pub pass_equal: Option<f64>,
    pub pass_worse: Option<f64>,
    /// Items for both error rates to reach `beta` with an equal candidate.
    pub items_needed: u64,
}

#[derive(Debug, Serialize)]
pub struct ObservedResult {
    pub candidate_only: usize,
    pub control_only: usize,
    pub mcnemar: stats::McNemar,
    /// Within the `net_loss` rule, when one is given.
    pub within: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct SampleResult {
    pub p1: f64,
    pub p0: f64,
    pub alpha: f64,
    pub beta: f64,
    pub normal: u64,
    pub exact: Option<usize>,
    pub exact_mark: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct MixResult {
    pub name: String,
    /// Standard deviation of the composite, in percentage points.
    pub sd: f64,
    /// Of the difference between two equal models.
    pub difference_sd: f64,
    pub shares: Vec<MetricShare>,
}

#[derive(Debug, Serialize)]
pub struct MetricShare {
    pub name: String,
    pub share: f64,
}

/// A validated gate, ready to evaluate.
enum Rule {
    Mark {
        n: usize,
        k: usize,
        defect: bool,
    },
    Parts {
        parts: Vec<Part>,
        k: usize,
    },
    Versus {
        metrics: Vec<Versus>,
        composite: Composite,
    },
    All(Vec<usize>),
}

fn unit(name: &str, v: f64) -> Result<(), String> {
    if (0.0..=1.0).contains(&v) {
        Ok(())
    } else {
        Err(format!("{name} must lie in 0..1, got {v}"))
    }
}

fn open(name: &str, v: f64) -> Result<(), String> {
    if v > 0.0 && v < 1.0 {
        Ok(())
    } else {
        Err(format!("{name} must lie strictly between 0 and 1, got {v}"))
    }
}

fn size(name: &str, n: usize, limit: usize) -> Result<(), String> {
    if n >= 1 && n <= limit {
        Ok(())
    } else {
        Err(format!("{name}: item count must be 1..={limit}, got {n}"))
    }
}

fn count(name: &str, len: usize, limit: usize) -> Result<(), String> {
    if len == 0 {
        Err(format!("{name}: empty"))
    } else if len > limit {
        Err(format!("{name}: {len} entries, over {limit}"))
    } else {
        Ok(())
    }
}

/// Steps one evaluation of `rule` takes; an `all` pays for every member anew.
fn cost(rule: &Rule, items: usize, costs: &[f64]) -> f64 {
    match rule {
        Rule::Mark { n, .. } => *n as f64,
        Rule::Parts { .. } => (items as f64).powi(2),
        Rule::Versus { metrics, composite } => {
            let pairs: f64 = metrics.iter().map(|m| (m.n as f64).powi(2)).sum();
            if *composite == Composite::None {
                return pairs;
            }
            // Distinct composite differences are bounded by their range.
            let weights: f64 = metrics.iter().map(|m| m.weight as f64).sum();
            let lcm = metrics.iter().fold(1.0, |l: f64, m| {
                let (mut a, mut b) = (l as u64, m.n as u64);
                while b != 0 {
                    (a, b) = (b, a % b);
                }
                (l / a.max(1) as f64 * m.n as f64).min(1e15)
            });
            let (mut keys, mut steps) = (1.0f64, pairs);
            for m in metrics {
                let width = 2.0 * m.n as f64 + 1.0;
                steps += keys * width;
                keys = (keys * width).min(2.0 * lcm * weights + 1.0).min(2e6);
            }
            steps
        }
        Rule::All(parts) => parts.iter().map(|&j| costs[j]).sum(),
    }
}

fn compile(gates: &[Gate], evaluations: f64) -> Result<Vec<(Rule, usize)>, String> {
    if gates.len() > GATES {
        return Err(format!("over {GATES} gates"));
    }
    let mut costs: Vec<f64> = Vec::with_capacity(gates.len());
    let mut work = 0.0;
    let mut out: Vec<(Rule, usize)> = Vec::with_capacity(gates.len());
    for (i, g) in gates.iter().enumerate() {
        let at = &g.name;
        if gates[..i].iter().any(|o| o.name == g.name) {
            return Err(format!("gate {at}: name used twice"));
        }
        let kinds = [
            g.n.is_some(),
            g.parts.is_some(),
            g.metrics.is_some(),
            g.all.is_some(),
        ];
        if kinds.iter().filter(|k| **k).count() != 1 {
            return Err(format!(
                "gate {at}: give exactly one of n, parts, metrics, all"
            ));
        }
        if g.composite.is_some() != g.metrics.is_some() {
            return Err(format!("gate {at}: composite goes with metrics"));
        }
        if g.defect && g.n.is_none() {
            return Err(format!("gate {at}: defect goes with n (or inside a part)"));
        }
        let compiled = if let Some(n) = g.n {
            size(at, n, ITEMS)?;
            let k = g.k.ok_or_else(|| format!("gate {at}: n needs k"))?;
            if k > n {
                return Err(format!("gate {at}: k exceeds n"));
            }
            (
                Rule::Mark {
                    n,
                    k,
                    defect: g.defect,
                },
                n,
            )
        } else if let Some(parts) = &g.parts {
            count(at, parts.len(), PARTS)?;
            let total = parts
                .iter()
                .try_fold(0usize, |t, p| t.checked_add(p.n))
                .unwrap_or(usize::MAX);
            size(at, total, PARTED)?;
            if parts.iter().any(|p| p.min > p.n) || g.k.is_some_and(|k| k > total) {
                return Err(format!("gate {at}: a pass mark exceeds its items"));
            }
            let k = g.k.unwrap_or(0);
            (
                Rule::Parts {
                    parts: parts.clone(),
                    k,
                },
                total,
            )
        } else if let Some(metrics) = &g.metrics {
            count(at, metrics.len(), METRICS)?;
            for m in metrics {
                size(at, m.n, PAIRS)?;
                unit("tolerance / 100", m.tolerance / 100.0)?;
                for p in [m.candidate, m.control].into_iter().flatten() {
                    unit("metric accuracy", p)?;
                }
                if m.weight == 0 || m.weight > 1000 {
                    return Err(format!("gate {at}: weight must be 1..=1000"));
                }
            }
            let composite = g.composite.unwrap_or(Composite::None);
            let total = metrics.iter().map(|m| m.n).sum();
            (
                Rule::Versus {
                    metrics: metrics.clone(),
                    composite,
                },
                total,
            )
        } else {
            let mut parts = Vec::new();
            let mut total = 0usize;
            let members = g.all.as_deref().unwrap_or_default();
            count(at, members.len(), PARTS)?;
            for name in members {
                let j = gates[..i]
                    .iter()
                    .position(|o| &o.name == name)
                    .ok_or_else(|| format!("gate {at}: {name} is not an earlier gate"))?;
                // The same items twice are not independent.
                if parts.contains(&j) {
                    return Err(format!("gate {at}: {name} is listed twice"));
                }
                parts.push(j);
                total = total.saturating_add(out[j].1);
            }
            (Rule::All(parts), total)
        };
        let step = cost(&compiled.0, compiled.1, &costs);
        work += step * evaluations;
        if work > WORK {
            return Err(format!("gate {at}: too much work to evaluate exactly"));
        }
        costs.push(step);
        out.push(compiled);
    }
    Ok(out)
}

fn eval(
    rules: &[(Rule, usize)],
    i: usize,
    p: f64,
    defect: f64,
    rho: f64,
) -> Result<Chance, String> {
    let quality = |d: bool| if d { 1.0 - defect } else { p };
    let chance = match &rules[i].0 {
        Rule::Mark { n, k, defect: d } => stats::correlated(*n, *k, quality(*d), rho),
        Rule::Parts { parts, k } => {
            let parts: Vec<Block> = parts
                .iter()
                .map(|b| Block {
                    n: b.n,
                    min: b.min,
                    p: quality(b.defect),
                })
                .collect();
            stats::blocks(&parts, *k, rho)
        }
        Rule::Versus { metrics, composite } => {
            let metrics: Vec<Metric> = metrics
                .iter()
                .map(|m| Metric {
                    n: m.n,
                    weight: m.weight,
                    candidate: m.candidate.unwrap_or(p),
                    control: m.control.unwrap_or(p),
                    allowed_loss: (m.tolerance * m.n as f64 / 100.0 + 1e-9).floor() as usize,
                    perfect: m.perfect,
                })
                .collect();
            stats::parity(&metrics, *composite, rho)?
        }
        Rule::All(parts) => {
            let mut c = Chance::SURE;
            for &j in parts {
                c = c.and(eval(rules, j, p, defect, rho)?);
            }
            c
        }
    };
    Ok(chance.clamped())
}

/// Whether pass probability is the same at every accuracy.
fn flat(rules: &[(Rule, usize)], i: usize) -> bool {
    match &rules[i].0 {
        Rule::Versus { .. } => false,
        Rule::Mark { defect, .. } => *defect,
        Rule::Parts { parts, .. } => parts.iter().all(|b| b.defect),
        Rule::All(parts) => parts.iter().all(|&j| flat(rules, j)),
    }
}

/// Whether pass probability can only rise with accuracy.
fn rising(rules: &[(Rule, usize)], i: usize) -> bool {
    match &rules[i].0 {
        Rule::Versus { .. } => false,
        // A gate of zero-tolerance sets alone does not move with accuracy.
        Rule::Mark { defect, .. } => !defect,
        Rule::Parts { parts, .. } => parts.iter().any(|b| !b.defect),
        Rule::All(parts) => {
            parts.iter().any(|&j| rising(rules, j))
                && parts.iter().all(|&j| rising(rules, j) || flat(rules, j))
        }
    }
}

fn rates(rules: &[(Rule, usize)], i: usize, ps: &[f64], rho: f64) -> Result<Vec<Rate>, String> {
    ps.iter()
        .map(|&p| {
            let c = eval(rules, i, p, 0.0, rho)?;
            let with_bad_item = match rules[i].0 {
                Rule::Mark { n, k, .. } if rho == 0.0 => Some(stats::binomial(n - 1, k, p).pass),
                _ => None,
            };
            Ok(Rate {
                p,
                pass: c.pass,
                block: c.fail,
                with_bad_item,
            })
        })
        .collect()
}

fn gate(spec: &Spec, rules: &[(Rule, usize)], i: usize) -> Result<GateResult, String> {
    let (rule, items) = &rules[i];
    let (kind, k) = match rule {
        Rule::Mark { k, .. } => ("mark", Some(*k)),
        Rule::Parts { k, .. } => ("parts", Some(*k)),
        Rule::Versus { .. } => ("versus", None),
        Rule::All(_) => ("all", None),
    };
    let level = |t: f64| {
        rising(rules, i)
            .then(|| stats::solve(|p| eval(rules, i, p, 0.0, 0.0).map_or(1.0, |c| c.pass), t))
    };
    let mut saturated = Vec::new();
    if let Rule::Versus {
        metrics,
        composite: Composite::Strict,
    } = rule
    {
        for &p in &spec.good {
            let chance = metrics
                .iter()
                .map(|m| m.control.unwrap_or(p).powi(m.n as i32))
                .product();
            saturated.push(Saturated { p, chance });
        }
    }
    // A gate of zero-tolerance sets alone has no curve over accuracy: it moves
    // with the defect rate, which `points` gives.
    let still = flat(rules, i);
    let (good, mediocre, rhos): (&[f64], &[f64], &[f64]) = if still {
        (&[], &[], &[])
    } else {
        (&spec.good, &spec.mediocre, &spec.rho)
    };
    let mut correlated = Vec::new();
    for &rho in rhos {
        correlated.push(Correlated {
            rho,
            good: rates(rules, i, good, rho)?,
            mediocre: rates(rules, i, mediocre, rho)?,
        });
    }
    let steps = if still { 0 } else { 101 };
    let grid: Vec<f64> = (0..steps).map(|s| f64::from(s) / 100.0).collect();
    let pass = grid
        .iter()
        .map(|&p| eval(rules, i, p, 0.0, 0.0).map(|c| c.pass))
        .collect::<Result<_, _>>()?;
    Ok(GateResult {
        name: spec.gates[i].name.clone(),
        kind,
        items: *items,
        k,
        p05: level(0.05),
        p50: level(0.5),
        p95: level(0.95),
        good: rates(rules, i, good, 0.0)?,
        mediocre: rates(rules, i, mediocre, 0.0)?,
        at_mark: match rule {
            Rule::Mark { n, k, .. } => {
                Some(stats::wilson(*k as f64 / *n as f64, *n, spec.confidence))
            }
            _ => None,
        },
        correlated,
        saturated,
        curve: Curve { p: grid, pass },
    })
}

fn pairing(s: &Pairing) -> Result<PairedResult, String> {
    size(&s.name, s.n, PAIRS)?;
    if let Some(o) = s.observed {
        if o.candidate_only
            .checked_add(o.control_only)
            .is_none_or(|m| m > s.n)
        {
            return Err(format!("{}: observed discordant items exceed n", s.name));
        }
    }
    unit("discordance", s.discordance)?;
    open("alpha", s.alpha)?;
    open("beta", s.beta)?;
    if s.delta.abs() > s.discordance {
        return Err(format!("{}: |delta| cannot exceed discordance", s.name));
    }
    let x = Paired::new(s.n, s.discordance, s.delta);
    let margin = match s.margin {
        None => None,
        Some(margin) => {
            if margin <= 0.0 || margin > s.discordance {
                return Err(format!("{}: margin must lie in (0, discordance]", s.name));
            }
            let m = stats::largest_net_loss(s.n, s.discordance, margin, s.beta);
            let at =
                |delta: f64| m.map(|m| Paired::new(s.n, s.discordance, delta).net_loss(m).pass);
            let z = stats::quantile(1.0 - s.beta);
            Some(Margin {
                margin,
                beta: s.beta,
                m,
                pass_equal: at(0.0),
                pass_worse: at(-margin),
                items_needed: ((2.0 * z).powi(2) * s.discordance / (margin * margin)).ceil() as u64,
            })
        }
    };
    Ok(PairedResult {
        name: s.name.clone(),
        strictly_better: x.better().pass,
        not_worse: x.not_worse().pass,
        guard: x.guard(s.alpha).pass,
        net_loss: s.net_loss.map(|m| {
            let c = x.net_loss(m);
            NetLoss {
                m,
                pass: c.pass,
                block: c.fail,
            }
        }),
        margin,
        observed: s.observed.map(|o| ObservedResult {
            candidate_only: o.candidate_only,
            control_only: o.control_only,
            mcnemar: stats::mcnemar(o.candidate_only, o.control_only),
            // Both counts are at most n, checked above.
            within: s
                .net_loss
                .map(|m| o.control_only as i64 - o.candidate_only as i64 <= m),
        }),
    })
}

fn mix(m: &Mix) -> Result<MixResult, String> {
    count(&m.name, m.metrics.len(), METRICS)?;
    for t in &m.metrics {
        size(&m.name, t.n, ITEMS)?;
        unit("composite accuracy", t.p)?;
        if t.weight == 0 {
            return Err(format!("{}: weight must be at least 1", m.name));
        }
    }
    let terms: Vec<Term> = m
        .metrics
        .iter()
        .map(|t| Term {
            n: t.n,
            p: t.p,
            weight: t.weight as f64,
        })
        .collect();
    let (var, shares) = stats::composite_variance(&terms);
    Ok(MixResult {
        name: m.name.clone(),
        sd: 100.0 * var.sqrt(),
        difference_sd: 100.0 * (2.0 * var).sqrt(),
        shares: m
            .metrics
            .iter()
            .zip(shares)
            .map(|(t, share)| MetricShare {
                name: t.name.clone(),
                share,
            })
            .collect(),
    })
}

/// Names are keys and are printed: none may hold a control character.
fn names(spec: &Spec) -> Result<(), String> {
    let gates = spec.gates.iter().map(|g| {
        let metrics = g.metrics.iter().flatten().map(|m| &m.name);
        ("gate", std::iter::once(&g.name).chain(metrics).collect())
    });
    let paired = spec.paired.iter().map(|p| ("pairing", vec![&p.name]));
    let mixes = spec.composites.iter().map(|c| {
        let metrics = c.metrics.iter().map(|m| &m.name);
        (
            "composite",
            std::iter::once(&c.name).chain(metrics).collect(),
        )
    });
    let all: Vec<(&str, Vec<&String>)> = gates.chain(paired).chain(mixes).collect();
    let mut number = 0;
    let mut last = "";
    for (kind, held) in all {
        number = if kind == last { number + 1 } else { 1 };
        last = kind;
        if held.iter().any(|n| n.chars().any(char::is_control)) {
            return Err(format!("{kind} {number}: a name holds a control character"));
        }
    }
    Ok(())
}

/// Validate `spec` and compute everything it asks for.
pub fn evaluate(spec: &Spec) -> Result<Results, String> {
    names(spec)?;
    for list in [&spec.good, &spec.mediocre, &spec.rho] {
        if list.len() > LEVELS {
            return Err(format!("over {LEVELS} values of good, mediocre or rho"));
        }
    }
    let entries = [spec.points.len(), spec.paired.len(), spec.composites.len()];
    if entries.iter().any(|&e| e > ENTRIES) || spec.samples.len() > SAMPLES {
        return Err(format!(
            "over {ENTRIES} points, paired or composites, or {SAMPLES} samples"
        ));
    }
    let pairs: f64 = spec.paired.iter().map(|p| (p.n as f64).powi(2)).sum();
    if pairs * 10.0 > WORK {
        return Err("paired: too much work to sum exactly".into());
    }
    for &p in spec.good.iter().chain(&spec.mediocre) {
        unit("good/mediocre", p)?;
    }
    for &r in &spec.rho {
        open("rho", r)?;
    }
    open("confidence", spec.confidence)?;
    // Every point evaluates each `all` gate and its members once more.
    let rules = compile(&spec.gates, EVALUATIONS + 2.0 * spec.points.len() as f64)?;
    let gates = (0..rules.len())
        .map(|i| gate(spec, &rules, i))
        .collect::<Result<_, _>>()?;
    let mut points = Vec::new();
    for at in &spec.points {
        unit("point p", at.p)?;
        unit("point defect", at.defect)?;
        for (i, (rule, _)) in rules.iter().enumerate() {
            let Rule::All(children) = rule else { continue };
            let whole = eval(&rules, i, at.p, at.defect, 0.0)?;
            let mut parts = Vec::new();
            for &j in children {
                let c = eval(&rules, j, at.p, at.defect, 0.0)?;
                // ln of a pass chance near one is read from its complement.
                let ln = |c: Chance| {
                    if c.fail < 0.5 {
                        (-c.fail).ln_1p()
                    } else {
                        c.pass.ln()
                    }
                };
                let share = if ln(whole) < 0.0 {
                    (ln(c) / ln(whole)).clamp(0.0, 1.0) + 0.0
                } else {
                    0.0
                };
                parts.push(PartShare {
                    name: spec.gates[j].name.clone(),
                    pass: c.pass,
                    share,
                });
            }
            points.push(PointResult {
                p: at.p,
                defect: at.defect,
                gate: spec.gates[i].name.clone(),
                pass: whole.pass,
                block: whole.fail,
                parts,
            });
        }
    }
    let samples = spec
        .samples
        .iter()
        .map(|s| {
            open("p1", s.p1)?;
            open("p0", s.p0)?;
            open("alpha", s.alpha)?;
            open("beta", s.beta)?;
            if s.p0 >= s.p1 {
                return Err("samples: p0 must be below p1".to_string());
            }
            let normal = stats::sample_size(s.p1, s.p0, s.alpha, s.beta);
            // The exact search walks every n, so only where it can finish.
            let exact = (normal <= SEARCH as u64 / 2)
                .then(|| stats::exact_sample_size(s.p1, s.p0, s.alpha, s.beta, SEARCH))
                .flatten();
            Ok(SampleResult {
                p1: s.p1,
                p0: s.p0,
                alpha: s.alpha,
                beta: s.beta,
                normal,
                exact: exact.map(|e| e.0),
                exact_mark: exact.map(|e| e.1),
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(Results {
        gates,
        points,
        paired: spec.paired.iter().map(pairing).collect::<Result<_, _>>()?,
        samples,
        composites: spec.composites.iter().map(mix).collect::<Result<_, _>>()?,
    })
}
