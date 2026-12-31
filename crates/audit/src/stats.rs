//! Exact statistics of pass rules. Both tails of every probability are summed
//! directly, so a blocking chance of 1e-70 is 1e-70 and not rounding noise.

use std::collections::BTreeMap;
use std::f64::consts::PI;

/// A decision's two complementary probabilities, each computed on its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chance {
    pub pass: f64,
    pub fail: f64,
}

impl Chance {
    pub const SURE: Chance = Chance {
        pass: 1.0,
        fail: 0.0,
    };
    pub const NEVER: Chance = Chance {
        pass: 0.0,
        fail: 1.0,
    };

    /// Long sums can step an ulp past the range of a probability, and an empty
    /// one is `-0.0`.
    pub fn clamped(self) -> Chance {
        Chance {
            pass: self.pass.clamp(0.0, 1.0) + 0.0,
            fail: self.fail.clamp(0.0, 1.0) + 0.0,
        }
    }

    /// Both of two independent decisions pass.
    pub fn and(self, other: Chance) -> Chance {
        Chance {
            pass: self.pass * other.pass,
            fail: self.fail + self.pass * other.fail,
        }
    }
}

/// Natural log of the gamma function for `x > 0` (Stirling with a shift).
pub fn ln_gamma(x: f64) -> f64 {
    let mut x = x;
    let mut shift = 1.0;
    while x < 15.0 {
        shift *= x;
        x += 1.0;
    }
    let i = 1.0 / x;
    let i2 = i * i;
    let series = i
        * (1.0 / 12.0
            - i2 * (1.0 / 360.0 - i2 * (1.0 / 1260.0 - i2 * (1.0 / 1680.0 - i2 / 1188.0))));
    (x - 0.5) * x.ln() - x + 0.5 * (2.0 * PI).ln() + series - shift.ln()
}

/// Natural log of the binomial coefficient, `k <= n`.
pub fn ln_choose(n: usize, k: usize) -> f64 {
    let k = k.min(n - k);
    if k <= 64 {
        return (1..=k)
            .map(|i| (((n - k + i) as f64) / i as f64).ln())
            .sum();
    }
    ln_gamma(n as f64 + 1.0) - ln_gamma(k as f64 + 1.0) - ln_gamma((n - k) as f64 + 1.0)
}

/// Probability of exactly `k` successes in `n` trials.
pub fn mass(n: usize, k: usize, p: f64) -> f64 {
    if k > n {
        return 0.0;
    }
    if p <= 0.0 {
        return f64::from(u8::from(k == 0));
    }
    if p >= 1.0 {
        return f64::from(u8::from(k == n));
    }
    (ln_choose(n, k) + k as f64 * p.ln() + (n - k) as f64 * (-p).ln_1p()).exp()
}

/// The rule "at least `k` of `n`" at per-item success probability `p`.
pub fn binomial(n: usize, k: usize, p: f64) -> Chance {
    if k == 0 {
        return Chance::SURE;
    }
    if k > n {
        return Chance::NEVER;
    }
    if p <= 0.0 {
        return Chance::NEVER;
    }
    if p >= 1.0 {
        return Chance::SURE;
    }
    // Sum the side that does not hold the mode: its terms only shrink.
    let odds = p / (1.0 - p);
    let upper = k as f64 > (n as f64 + 1.0) * p;
    let mut i = if upper { k } else { k - 1 };
    let mut term = mass(n, i, p);
    let mut sum = 0.0;
    loop {
        sum += term;
        if term <= sum * 1e-18 || i == if upper { n } else { 0 } {
            break;
        }
        if upper {
            term *= (n - i) as f64 / (i + 1) as f64 * odds;
            i += 1;
        } else {
            term *= i as f64 / (n - i + 1) as f64 / odds;
            i -= 1;
        }
    }
    let sum = sum.min(1.0);
    if upper {
        Chance {
            pass: sum,
            fail: 1.0 - sum,
        }
    } else {
        Chance {
            pass: 1.0 - sum,
            fail: sum,
        }
    }
}

/// Distribution of the success count. `rho` is the correlation between any two
/// items of the set (beta-binomial); zero is the binomial.
pub fn distribution(n: usize, p: f64, rho: f64) -> Vec<f64> {
    if rho <= 0.0 || p <= 0.0 || p >= 1.0 {
        return (0..=n).map(|i| mass(n, i, p)).collect();
    }
    let s = 1.0 / rho - 1.0;
    let (a, b) = (p * s, (1.0 - p) * s);
    let mut ln: f64 = (0..n)
        .map(|j| ((b + j as f64) / (a + b + j as f64)).ln())
        .sum();
    let mut out = Vec::with_capacity(n + 1);
    for i in 0..=n {
        out.push(ln.exp());
        if i < n {
            let (i, rest) = (i as f64, (n - i) as f64);
            ln += (rest / (i + 1.0) * (a + i) / (b + rest - 1.0)).ln();
        }
    }
    out
}

/// "At least `k` of `n`" with intra-set correlation `rho`.
pub fn correlated(n: usize, k: usize, p: f64, rho: f64) -> Chance {
    if rho <= 0.0 {
        return binomial(n, k, p);
    }
    let d = distribution(n, p, rho);
    let k = k.min(n + 1);
    Chance {
        pass: d[k..].iter().sum(),
        fail: d[..k].iter().sum(),
    }
    .clamped()
}

/// One block of items inside a rule: `n` items of which at least `min` must succeed.
#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub n: usize,
    pub min: usize,
    pub p: f64,
}

/// Disjoint blocks, each with its own floor, and a floor `k` on the total.
pub fn blocks(parts: &[Block], k: usize, rho: f64) -> Chance {
    let mut alive = vec![1.0];
    let mut fail = 0.0;
    for part in parts {
        let d = distribution(part.n, part.p, rho);
        let mut next = vec![0.0; alive.len() + part.n];
        for (s, a) in alive.iter().enumerate() {
            for (x, b) in d.iter().enumerate() {
                if x < part.min {
                    fail += a * b;
                } else {
                    next[s + x] += a * b;
                }
            }
        }
        alive = next;
    }
    let k = k.min(alive.len());
    Chance {
        pass: alive[k..].iter().sum(),
        fail: fail + alive[..k].iter().sum::<f64>(),
    }
    .clamped()
}

/// The `p` in `[0, 1]` where a non-decreasing `f` reaches `target`; exactly 0
/// or 1 when it is there already, or never.
pub fn solve(f: impl Fn(f64) -> f64, target: f64) -> f64 {
    if f(0.0) >= target {
        return 0.0;
    }
    if f(1.0) < target {
        return 1.0;
    }
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for _ in 0..60 {
        let m = (lo + hi) / 2.0;
        if f(m) < target {
            lo = m;
        } else {
            hi = m;
        }
    }
    (lo + hi) / 2.0
}

/// Standard normal quantile (Wichura, AS241, PPND16).
// The coefficients are kept exactly as AS241 prints them.
#[allow(clippy::excessive_precision)]
pub fn quantile(p: f64) -> f64 {
    fn ratio(x: f64, num: &[f64; 8], den: &[f64; 8]) -> f64 {
        let poly = |c: &[f64; 8]| c.iter().rev().fold(0.0, |acc, v| acc * x + v);
        poly(num) / poly(den)
    }
    const A: [f64; 8] = [
        3.3871328727963665,
        133.14166789178438,
        1971.5909503065513,
        13731.693765509461,
        45921.95393154987,
        67265.7709270087,
        33430.57558358813,
        2509.0809287301227,
    ];
    const B: [f64; 8] = [
        1.0,
        42.31333070160091,
        687.1870074920579,
        5394.196021424751,
        21213.794301586597,
        39307.89580009271,
        28729.085735721943,
        5226.495278852854,
    ];
    const C: [f64; 8] = [
        1.4234371107496835,
        4.630337846156546,
        5.769497221460691,
        3.6478483247632045,
        1.2704582524523684,
        0.2417807251774506,
        0.022723844989269184,
        0.0007745450142783414,
    ];
    const D: [f64; 8] = [
        1.0,
        2.053191626637759,
        1.6763848301838038,
        0.6897673349851,
        0.14810397642748008,
        0.015198666563616457,
        0.0005475938084995345,
        1.0507500716444169e-9,
    ];
    const E: [f64; 8] = [
        6.657904643501103,
        5.463784911164114,
        1.7848265399172913,
        0.29656057182850487,
        0.026532189526576124,
        0.0012426609473880784,
        2.7115555687434876e-5,
        2.0103343992922881e-7,
    ];
    const F: [f64; 8] = [
        1.0,
        0.599832206555888,
        0.1369298809227358,
        0.014875361290850615,
        0.0007868691311456133,
        1.8463183175100548e-5,
        1.421511758316446e-7,
        2.0442631033899397e-15,
    ];
    let q = p - 0.5;
    if q.abs() <= 0.425 {
        return q * ratio(0.180625 - q * q, &A, &B);
    }
    let r = (-(p.min(1.0 - p)).ln()).sqrt();
    let v = if r <= 5.0 {
        ratio(r - 1.6, &C, &D)
    } else {
        ratio(r - 5.0, &E, &F)
    };
    if q < 0.0 {
        -v
    } else {
        v
    }
}

/// Wilson score interval for `rate` measured on `n` items.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Interval {
    pub low: f64,
    pub high: f64,
    pub half_width: f64,
}

pub fn wilson(rate: f64, n: usize, confidence: f64) -> Interval {
    let z = quantile(0.5 + confidence / 2.0);
    let n = n as f64;
    let denom = 1.0 + z * z / n;
    let centre = (rate + z * z / (2.0 * n)) / denom;
    let half = z / denom * (rate * (1.0 - rate) / n + z * z / (4.0 * n * n)).sqrt();
    // At the ends the bound is exactly the end; rounding must not say otherwise.
    Interval {
        low: if rate <= 0.0 {
            0.0
        } else {
            (centre - half).max(0.0)
        },
        high: if rate >= 1.0 {
            1.0
        } else {
            (centre + half).min(1.0)
        },
        half_width: half,
    }
}

/// Items needed to tell `p1` from a worse `p0` (one-sided, normal approximation).
pub fn sample_size(p1: f64, p0: f64, alpha: f64, beta: f64) -> u64 {
    let za = quantile(1.0 - alpha);
    let zb = quantile(1.0 - beta);
    let top = za * (p0 * (1.0 - p0)).sqrt() + zb * (p1 * (1.0 - p1)).sqrt();
    (top / (p1 - p0)).powi(2).ceil() as u64
}

/// The first `n <= limit` with an exact binomial test meeting both error rates,
/// and its pass mark.
pub fn exact_sample_size(
    p1: f64,
    p0: f64,
    alpha: f64,
    beta: f64,
    limit: usize,
) -> Option<(usize, usize)> {
    (1..=limit).find_map(|n| {
        let (mut lo, mut hi) = (0, n + 1);
        while lo < hi {
            let m = (lo + hi) / 2;
            if binomial(n, m, p0).pass <= alpha {
                hi = m;
            } else {
                lo = m + 1;
            }
        }
        (lo <= n && binomial(n, lo, p1).fail <= beta).then_some((n, lo))
    })
}

/// Exact McNemar test on the discordant items of a paired run.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct McNemar {
    /// Chance of at least this many control-only successes between equal models.
    pub worse: f64,
    pub two_sided: f64,
}

pub fn mcnemar(candidate_only: usize, control_only: usize) -> McNemar {
    let m = candidate_only + control_only;
    let extreme = binomial(m, candidate_only.max(control_only), 0.5).pass;
    McNemar {
        worse: binomial(m, control_only, 0.5).pass,
        two_sided: (2.0 * extreme).min(1.0),
    }
}

/// Candidate and control graded on the same `n` items. `discordance` is the share
/// of items exactly one of them gets right; `delta` is candidate minus control.
#[derive(Clone, Debug)]
pub struct Paired {
    n: usize,
    only: (f64, f64),
    /// Distribution of (candidate-only minus control-only), offset by `n`.
    net: Vec<f64>,
}

impl Paired {
    pub fn new(n: usize, discordance: f64, delta: f64) -> Paired {
        let up = ((discordance + delta) / 2.0).max(0.0);
        let down = ((discordance - delta) / 2.0).max(0.0);
        let same = (1.0 - up - down).max(0.0);
        let mut net = vec![0.0; 2 * n + 1];
        net[n] = 1.0;
        for step in 0..n {
            let mut next = vec![0.0; 2 * n + 1];
            for i in n - step..=n + step {
                next[i] += net[i] * same;
                next[i + 1] += net[i] * up;
                next[i - 1] += net[i] * down;
            }
            net = next;
        }
        Paired {
            n,
            only: (up, down),
            net,
        }
    }

    fn at_least(&self, value: i64) -> Chance {
        let cut = (value + self.n as i64).clamp(0, self.net.len() as i64) as usize;
        Chance {
            pass: self.net[cut..].iter().sum(),
            fail: self.net[..cut].iter().sum(),
        }
        .clamped()
    }

    /// The candidate is strictly better.
    pub fn better(&self) -> Chance {
        self.at_least(1)
    }

    pub fn not_worse(&self) -> Chance {
        self.at_least(0)
    }

    /// Pass when control-only minus candidate-only is at most `m`.
    pub fn net_loss(&self, m: i64) -> Chance {
        self.at_least(-m)
    }

    /// Block only on significant one-sided evidence that the candidate is worse.
    pub fn guard(&self, alpha: f64) -> Chance {
        // Fewest control-only successes that block, per count of discordant items.
        let block: Vec<usize> = (0..=self.n)
            .map(|m| {
                let (mut lo, mut hi) = (0, m + 1);
                while lo < hi {
                    let c = (lo + hi) / 2;
                    if binomial(m, c, 0.5).pass <= alpha {
                        hi = c;
                    } else {
                        lo = c + 1;
                    }
                }
                lo
            })
            .collect();
        let (up, down) = self.only;
        let rest = if up < 1.0 {
            (down / (1.0 - up)).min(1.0)
        } else {
            0.0
        };
        let mut out = Chance {
            pass: 0.0,
            fail: 0.0,
        };
        for b in 0..=self.n {
            let first = mass(self.n, b, up);
            if first == 0.0 {
                continue;
            }
            for c in 0..=self.n - b {
                let joint = first * mass(self.n - b, c, rest);
                if c > 0 && c >= block[b + c] {
                    out.fail += joint;
                } else {
                    out.pass += joint;
                }
            }
        }
        out.clamped()
    }
}

/// The largest allowed net loss that still passes a candidate `margin` worse
/// than its control with probability at most `beta`.
pub fn largest_net_loss(n: usize, discordance: f64, margin: f64, beta: f64) -> Option<i64> {
    let worse = Paired::new(n, discordance, -margin);
    let n = n as i64;
    (-n..=n)
        .take_while(|&m| worse.net_loss(m).pass <= beta)
        .last()
}

/// One metric of a weighted composite.
#[derive(Clone, Copy, Debug)]
pub struct Term {
    pub n: usize,
    pub p: f64,
    pub weight: f64,
}

/// Variance of the weighted mean of independent proportions, and the share of
/// it each metric carries.
pub fn composite_variance(terms: &[Term]) -> (f64, Vec<f64>) {
    let total: f64 = terms.iter().map(|t| t.weight).sum();
    let parts: Vec<f64> = terms
        .iter()
        .map(|t| (t.weight / total).powi(2) * t.p * (1.0 - t.p) / t.n as f64)
        .collect();
    let var: f64 = parts.iter().sum();
    let shares = parts
        .iter()
        .map(|v| if var > 0.0 { v / var } else { 0.0 })
        .collect();
    (var, shares)
}

/// One metric of a candidate-against-control gate.
#[derive(Clone, Copy, Debug)]
pub struct Metric {
    pub n: usize,
    pub weight: u64,
    pub candidate: f64,
    pub control: f64,
    /// Items the candidate may trail the control by.
    pub allowed_loss: usize,
    /// The candidate must succeed on every item.
    pub perfect: bool,
}

/// How the composite of candidate and control must compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Composite {
    /// Candidate strictly above control.
    Strict,
    /// Candidate at least equal to control.
    NotWorse,
    /// Only the per-metric floors apply.
    None,
}

/// Upper bound on the distinct composite differences one gate may produce.
const SPREAD: usize = 2_000_000;

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Exact pass chance of a parity gate with independent candidate and control
/// runs. Composite differences are compared in exact integer units.
pub fn parity(metrics: &[Metric], composite: Composite, rho: f64) -> Result<Chance, String> {
    let lcm = metrics.iter().try_fold(1u64, |l, m| {
        (l / gcd(l, m.n as u64))
            .checked_mul(m.n as u64)
            .filter(|v| *v < 1 << 40)
            .ok_or_else(|| "metric sizes have too large a common multiple".to_string())
    })?;
    let mut joint: BTreeMap<i64, f64> = BTreeMap::from([(0, 1.0)]);
    let mut floors = Chance::SURE;
    for m in metrics {
        let candidate = distribution(m.n, m.candidate, rho);
        let control = distribution(m.n, m.control, rho);
        let mut diff = vec![0.0; 2 * m.n + 1];
        let mut feasible = Chance {
            pass: 0.0,
            fail: 0.0,
        };
        for (x, a) in candidate.iter().enumerate() {
            for (y, b) in control.iter().enumerate() {
                if (m.perfect && x < m.n) || y > x + m.allowed_loss {
                    feasible.fail += a * b;
                } else {
                    feasible.pass += a * b;
                    diff[m.n + x - y] += a * b;
                }
            }
        }
        floors = floors.and(feasible);
        if composite == Composite::None {
            continue;
        }
        let unit = (m.weight * (lcm / m.n as u64)) as i64;
        let mut next = BTreeMap::new();
        for (d, a) in &joint {
            for (i, b) in diff.iter().enumerate().filter(|(_, b)| **b > 0.0) {
                *next
                    .entry(d + unit * (i as i64 - m.n as i64))
                    .or_insert(0.0) += a * b;
            }
        }
        if next.len() > SPREAD {
            return Err("composite has too many distinct differences to sum exactly".into());
        }
        joint = next;
    }
    if composite == Composite::None {
        return Ok(floors.clamped());
    }
    let lowest = i64::from(composite == Composite::Strict);
    let pass: f64 = joint.range(lowest..).map(|(_, v)| v).sum();
    let short: f64 = joint.range(..lowest).map(|(_, v)| v).sum();
    Ok(Chance {
        pass,
        fail: floors.fail + short,
    }
    .clamped())
}
