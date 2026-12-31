//! Plain text for a terminal. It names items by id and hash, never by content.

use std::fmt::Write as _;

use crate::corpus::{Duplicates, Profile};
use crate::grading::{Errors, Graded, Grading};
use crate::overlap::Measured;
use crate::thresholds::Results;

/// Said when no reference set was given: nothing was checked.
pub const UNMEASURED: &str = "contamination: not measured: no reference set";

fn percent(x: f64) -> String {
    if x > 0.0 && x < 0.0005 {
        format!("{:.1e}%", 100.0 * x)
    } else {
        format!("{:.1}%", 100.0 * x)
    }
}

fn groups(out: &mut String, title: &str, d: &Duplicates) {
    let _ = writeln!(
        out,
        "{title}: {} redundant in {} groups",
        d.redundant, d.groups
    );
    for g in &d.examples {
        let _ = writeln!(out, "  {} x{}  {}", &g.hash[..16], g.size, g.ids.join(" "));
    }
}

pub fn profile(p: &Profile) -> String {
    let mut out = String::new();
    let s = &p.source;
    let _ = writeln!(
        out,
        "rows {}  invalid {}  items {}  bytes {}  text bytes {}  tokens ~{}\nsha256 {}",
        s.rows, s.invalid, p.items, s.bytes, p.text_bytes, p.tokens_estimated, s.sha256
    );
    let l = &p.lengths;
    let _ = writeln!(
        out,
        "characters: min {} p50 {} p90 {} p99 {} max {} mean {:.1}",
        l.min, l.p50, l.p90, l.p99, l.max, l.mean
    );
    if let Some(b) = &p.balance {
        let _ = writeln!(
            out,
            "labels: {} classes, {} unlabelled, largest/smallest {:.2}, entropy {:.3} of {:.3} bits, {} below minimum",
            b.classes,
            p.unlabelled,
            b.ratio,
            b.entropy,
            b.max_entropy,
            b.below_minimum.len()
        );
        for label in p.labels.iter().take(20) {
            let _ = writeln!(out, "  {:>8}  {}", label.count, label.name);
        }
    }
    groups(&mut out, "exact duplicates", &p.exact);
    match &p.near {
        Some(n) => {
            let title = format!("near duplicates (Jaccard >= {})", n.threshold);
            groups(&mut out, &title, &n.duplicates);
            if n.capped_buckets > 0 {
                let _ = writeln!(
                    out,
                    "  {} crowded buckets: a floor, not a count",
                    n.capped_buckets
                );
            }
        }
        None => out.push_str("near duplicates: not searched\n"),
    }
    if p.wordless > 0 {
        let _ = writeln!(out, "items without words, not compared: {}", p.wordless);
    }
    let _ = writeln!(out, "{UNMEASURED}");
    out
}

pub fn contamination(reference: &str, m: &Measured) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "against {reference}: {} of {} items hit ({}); rows invalid {}, skipped {}, hidden {}, links followed {}, files identical to the item set {}, too short {}",
        m.rows_hit,
        m.items,
        percent(m.rate),
        m.source.invalid,
        m.source.skipped,
        m.source.skipped_hidden,
        m.source.links_followed,
        m.source.same_as_dataset,
        m.short
    );
    for g in &m.ngrams {
        let levels: Vec<String> = g
            .levels
            .iter()
            .map(|l| format!(">={} {}", l.at, percent(l.share)))
            .collect();
        let _ = writeln!(
            out,
            "  {}-gram: {} hit ({})  {}  mean {:.4}  shorter than n {}",
            g.n,
            g.rows_hit,
            percent(g.rate),
            levels.join("  "),
            g.mean,
            g.too_short
        );
        for hit in &g.top {
            let _ = writeln!(
                out,
                "    {:.3}  {}  {}",
                hit.overlap,
                &hit.hash[..16],
                hit.id
            );
        }
    }
    let e = &m.prompts_exact;
    let _ = writeln!(
        out,
        "  prompts repeated whole: {} of {}  {}",
        e.items,
        e.of,
        e.ids.join(" ")
    );
    let a = &m.answers;
    if a.of == 0 {
        out.push_str("  answers: not measured (no item has one)\n");
    } else {
        for (what, found) in [
            ("in a row with their prompt", &a.prompt_with_answer),
            ("alone, distinctive", &a.answer_alone),
            ("alone, short (chance)", &a.short_answer_alone),
        ] {
            let _ = writeln!(
                out,
                "  answers {what}: {} of {}  {}",
                found.items,
                a.of,
                found.ids.join(" ")
            );
        }
    }
    out
}

fn errors(e: &Option<Errors>) -> String {
    match e {
        None => "no probes".into(),
        Some(e) => format!(
            "{}/{} [{:.2},{:.2}]",
            e.errors, e.of, e.interval.low, e.interval.high
        ),
    }
}

fn graded(out: &mut String, c: &Graded) {
    let verdict = serde_json::to_value(c.verdict).unwrap_or_default();
    let _ = write!(
        out,
        "  {:<14} rejected {:<18} accepted {:<18} {}",
        verdict.as_str().unwrap_or_default(),
        errors(&c.false_fail),
        errors(&c.false_pass),
        c.name
    );
    if let Some(suite) = &c.suite {
        let _ = write!(out, " [{suite}]");
    }
    if let Some(h) = &c.headroom {
        let _ = write!(out, "  (headroom {}, cut {})", h.least, h.truncated);
    }
    out.push('\n');
}

pub fn grading(g: &Grading) -> String {
    let mut out = String::new();
    for (title, rows) in [("cases", &g.cases), ("suites", &g.suites)] {
        if !rows.is_empty() {
            let _ = writeln!(out, "{title}:");
            rows.iter().for_each(|c| graded(&mut out, c));
        }
    }
    out.push_str("total:\n");
    graded(&mut out, &g.total);
    out
}

pub fn thresholds(r: &Results) -> String {
    let mut out = String::new();
    for g in &r.gates {
        let mark = g.k.map_or(String::new(), |k| format!(" k={k}"));
        let name = crate::items::short(&g.name, 128);
        let _ = write!(out, "{name} (n={}{mark})", g.items);
        if let (Some(a), Some(b), Some(c)) = (g.p05, g.p50, g.p95) {
            let _ = write!(out, "  p05/p50/p95 {a:.3}/{b:.3}/{c:.3}");
        }
        if g.curve.p.is_empty() {
            out.push_str("\n  moves with the defect rate only (give points)\n");
            continue;
        }
        let block: Vec<String> = g
            .good
            .iter()
            .map(|x| format!("{}: {}", x.p, percent(x.block)))
            .collect();
        let pass: Vec<String> = g
            .mediocre
            .iter()
            .map(|x| format!("{}: {}", x.p, percent(x.pass)))
            .collect();
        let _ = writeln!(
            out,
            "\n  good blocked  {}\n  mediocre pass {}",
            block.join("  "),
            pass.join("  ")
        );
    }
    for x in &r.points {
        let _ = writeln!(
            out,
            "{} at p={} defect={}: pass {}",
            x.gate,
            x.p,
            x.defect,
            percent(x.pass)
        );
        for part in &x.parts {
            let _ = writeln!(
                out,
                "  {}: pass {} ({} of the blocking)",
                part.name,
                percent(part.pass),
                percent(part.share)
            );
        }
    }
    for x in &r.paired {
        let _ = writeln!(
            out,
            "paired {}: strictly better {}, not worse {}, McNemar guard passes {}",
            x.name,
            percent(x.strictly_better),
            percent(x.not_worse),
            percent(x.guard)
        );
        if let Some(n) = &x.net_loss {
            let _ = writeln!(
                out,
                "  net loss <= {}: pass {}, block {}",
                n.m,
                percent(n.pass),
                percent(n.block)
            );
        }
        if let Some(m) = &x.margin {
            let rule = m.m.map_or("no rule".into(), |v| format!("net loss <= {v}"));
            let _ = writeln!(
                out,
                "  margin {}: {rule}; equal passes {}, worse passes {}; items needed {}",
                m.margin,
                m.pass_equal.map_or("-".into(), percent),
                m.pass_worse.map_or("-".into(), percent),
                m.items_needed
            );
        }
        if let Some(o) = &x.observed {
            let _ = writeln!(
                out,
                "  observed {}/{}: McNemar p={:.4} (worse p={:.4}){}",
                o.candidate_only,
                o.control_only,
                o.mcnemar.two_sided,
                o.mcnemar.worse,
                o.within
                    .map_or("", |w| if w { ", within rule" } else { ", fails rule" })
            );
        }
    }
    for s in &r.samples {
        let exact = s.exact.map_or("-".into(), |n| n.to_string());
        let _ = writeln!(
            out,
            "tell {} from {}: n {} (normal), {exact} (exact)",
            s.p1, s.p0, s.normal
        );
    }
    for c in &r.composites {
        let shares: Vec<String> = c
            .shares
            .iter()
            .map(|s| format!("{} {}", s.name, percent(s.share)))
            .collect();
        let _ = writeln!(
            out,
            "composite {}: sd {:.2} pt, of a difference {:.2} pt; variance {}",
            c.name,
            c.sd,
            c.difference_sd,
            shares.join(", ")
        );
    }
    out
}
