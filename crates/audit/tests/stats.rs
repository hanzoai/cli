//! Properties of the statistics on seeded synthetic parameters.

mod seed;

use audit::stats::*;
use seed::Seed;

fn close(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol * a.abs().max(b.abs()).max(1e-300)
}

/// Exact "at least k of n" at p = num/den, from integer arithmetic alone.
fn exact(n: u32, k: u32, num: u128, den: u128) -> (f64, f64) {
    let (mut pass, mut fail, mut choose) = (0u128, 0u128, 1u128);
    for i in 0..=n {
        let term = choose * num.pow(i) * (den - num).pow(n - i);
        if i >= k {
            pass += term;
        } else {
            fail += term;
        }
        choose = choose * u128::from(n - i) / u128::from(i + 1);
    }
    let whole = den.pow(n) as f64;
    (pass as f64 / whole, fail as f64 / whole)
}

#[test]
fn tails_match_integer_arithmetic_and_sum_to_one() {
    for (num, den) in [(1, 2), (9, 10), (99, 100), (1, 4)] {
        for n in 1..=18u32 {
            for k in 0..=n {
                let c = binomial(n as usize, k as usize, num as f64 / den as f64);
                let (pass, fail) = exact(n, k, num, den);
                assert!(close(c.pass, pass, 1e-12), "{n} {k} {num}/{den}");
                assert!(close(c.fail, fail, 1e-12), "{n} {k} {num}/{den}");
            }
        }
    }
    let mut seed = Seed::new(1);
    for _ in 0..500 {
        let n = 1 + seed.below(3000);
        let (k, p, rho) = (seed.below(n + 2), seed.unit(), seed.unit() * 0.6);
        for c in [binomial(n, k, p), correlated(n, k, p, rho)] {
            assert!(
                (c.pass + c.fail - 1.0).abs() < 1e-9,
                "{n} {k} {p} {rho} {c:?}"
            );
        }
        let total: f64 = distribution(n, p, rho).iter().sum();
        assert!((total - 1.0).abs() < 1e-9, "{n} {p} {rho} {total}");
    }
}

#[test]
fn curve_is_monotone_in_p_and_k() {
    let mut seed = Seed::new(2);
    for _ in 0..300 {
        let n = 1 + seed.below(500);
        let k = seed.below(n + 1);
        let (mut a, mut b) = (seed.unit(), seed.unit());
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        for rho in [0.0, 0.2] {
            assert!(correlated(n, k, a, rho).pass <= correlated(n, k, b, rho).pass + 1e-10);
            assert!(correlated(n, k + 1, a, rho).pass <= correlated(n, k, a, rho).pass + 1e-10);
        }
    }
    let p = solve(|p| binomial(30, 27, p).pass, 0.5);
    assert!((binomial(30, 27, p).pass - 0.5).abs() < 1e-9);
}

#[test]
fn far_tail_is_not_rounding_noise() {
    // Fewer than 1 of 40 at p = .99 is exactly 1e-80.
    assert!(close(binomial(40, 1, 0.99).fail, 1e-80, 1e-9));
}

#[test]
fn quantile_and_wilson() {
    assert!(close(quantile(0.975), 1.959963984540054, 1e-14));
    assert!(close(quantile(0.95), 1.6448536269514722, 1e-14));
    assert!(close(quantile(1e-9), -5.997807015007687, 1e-12));
    let mut seed = Seed::new(3);
    for _ in 0..1000 {
        let n = 1 + seed.below(5000);
        let rate = seed.below(n + 1) as f64 / n as f64;
        let w = wilson(rate, n, 0.95);
        assert!(
            w.low <= rate + 1e-12 && rate <= w.high + 1e-12,
            "{rate} {n} {w:?}"
        );
        assert!((0.0..=1.0).contains(&w.low) && (0.0..=1.0).contains(&w.high));
    }
}

#[test]
fn mcnemar_is_symmetric() {
    let mut seed = Seed::new(4);
    for _ in 0..300 {
        let (b, c) = (seed.below(200), seed.below(200));
        assert_eq!(mcnemar(b, c).two_sided, mcnemar(c, b).two_sided);
    }
    // 0 against 5 discordant: 2 * (1/2)^5.
    assert!(close(mcnemar(5, 0).two_sided, 0.0625, 1e-12));
    let even = Paired::new(40, 0.1, 0.0);
    assert!(close(even.better().pass, even.not_worse().fail, 1e-12));
}

#[test]
fn paired_matches_direct_enumeration() {
    let (n, d, delta) = (12, 0.3_f64, 0.1);
    let (up, down) = ((d + delta) / 2.0, (d - delta) / 2.0);
    let fact = |k: usize| (1..=k).map(|v| v as f64).product::<f64>();
    let (mut better, mut loss, mut guard) = (0.0, 0.0, 0.0);
    for b in 0..=n {
        for c in 0..=n - b {
            let same = n - b - c;
            let v = fact(n) / (fact(b) * fact(c) * fact(same))
                * up.powi(b as i32)
                * down.powi(c as i32)
                * (1.0 - d).powi(same as i32);
            if b > c {
                better += v;
            }
            if c as i64 - b as i64 <= 1 {
                loss += v;
            }
            if b + c == 0 || mcnemar(b, c).worse > 0.05 {
                guard += v;
            }
        }
    }
    let x = Paired::new(n, d, delta);
    assert!(close(x.better().pass, better, 1e-12));
    assert!(close(x.net_loss(1).pass, loss, 1e-12));
    assert!(close(x.guard(0.05).pass, guard, 1e-12));
}

#[test]
fn blocks_and_parity_reduce_to_simple_cases() {
    let one = blocks(
        &[Block {
            n: 30,
            min: 0,
            p: 0.9,
        }],
        27,
        0.0,
    );
    assert!(close(one.pass, binomial(30, 27, 0.9).pass, 1e-12));
    let two = blocks(
        &[
            Block {
                n: 5,
                min: 5,
                p: 0.9,
            },
            Block {
                n: 11,
                min: 9,
                p: 0.9,
            },
        ],
        0,
        0.0,
    );
    let and = binomial(5, 5, 0.9).and(binomial(11, 9, 0.9));
    assert!(close(two.pass, and.pass, 1e-12) && close(two.fail, and.fail, 1e-12));

    // One metric, strict composite: P(candidate count > control count).
    let m = Metric {
        n: 9,
        weight: 1,
        candidate: 0.8,
        control: 0.7,
        allowed_loss: 9,
        perfect: false,
    };
    let direct: f64 = (0..=9)
        .flat_map(|x| (0..x).map(move |y| mass(9, x, 0.8) * mass(9, y, 0.7)))
        .sum();
    let c = parity(&[m], Composite::Strict, 0.0).unwrap();
    assert!(close(c.pass, direct, 1e-12));
    assert!((c.pass + c.fail - 1.0).abs() < 1e-12);
    // A perfect control cannot be strictly beaten.
    let saturated = Metric {
        control: 1.0,
        candidate: 1.0,
        ..m
    };
    assert_eq!(
        parity(&[saturated], Composite::Strict, 0.0).unwrap().pass,
        0.0
    );
}

#[test]
fn sample_sizes() {
    assert_eq!(sample_size(0.99, 0.97, 0.05, 0.05), 494);
    let (n, k) = exact_sample_size(0.95, 0.80, 0.05, 0.05, 1000).unwrap();
    assert!(binomial(n, k, 0.80).pass <= 0.05 && binomial(n, k, 0.95).fail <= 0.05);
}

#[test]
fn exact_values_derived_by_hand() {
    // rho = 1/3 at p = 1/2 makes a = b = 1: every count of four is as likely.
    assert!(close(correlated(4, 3, 0.5, 1.0 / 3.0).pass, 0.4, 1e-14));
    // Weights 1 and 3 on 10 and 40 fair coins: 1/640 + 9/2560.
    let terms = [
        Term {
            n: 10,
            p: 0.5,
            weight: 1.0,
        },
        Term {
            n: 40,
            p: 0.5,
            weight: 3.0,
        },
    ];
    let (var, shares) = composite_variance(&terms);
    assert!(close(var, 0.005078125, 1e-14));
    assert!(close(shares[0], 4.0 / 13.0, 1e-14) && close(shares[1], 9.0 / 13.0, 1e-14));
    // One item the worse model always loses: only a net loss of 0 holds it.
    assert_eq!(largest_net_loss(1, 1.0, 1.0, 0.05), Some(0));
}
