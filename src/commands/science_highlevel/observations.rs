//! Views over Research rows. The listing is evidence of a record, not proof of
//! a receipt or authorization to release. Eval owns the full-item denominator
//! (Cloud apps/research/scored.go, scoredMeasures). Never derive a score from cost,
//! tokens, a latency measure, or the subset that happened to return an answer.
use super::{
    exact_mcnemar_p, extract_pinned_provenance, is_retracted_run, is_valid_hex_sha256, str_path,
    PinnedProvenance,
};
use crate::commands::eval::wilson_interval;
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn subject(r: &Value) -> Option<&str> {
    // The agent may be the controller of a different model's evaluation.
    // A candidate is shared by multiple arms of a scored Eval experiment.
    for field in [
        "system",
        "model",
        "model_id",
        "reader",
        "checkpoint",
        "candidate",
        "candidate_id",
    ] {
        if let Some(label) = r[field]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "none")
        {
            return Some(label);
        }
    }
    None
}
fn run_matches_model(r: &Value, model: &str) -> bool {
    !model.trim().is_empty()
        && subject(r).is_some_and(|name| name.eq_ignore_ascii_case(model.trim()))
}
fn run_benchmark(run: &Value) -> Option<&str> {
    str_path(run, &["benchmark", "benchmark_id", "suite"])
}
fn selected(r: &Value, query: &str) -> bool {
    let q = query.trim();
    !q.is_empty() && (run_matches_model(r, q) || r["candidate"] == q || r["candidate_id"] == q)
}
fn retracted_row(r: &Value) -> bool {
    is_retracted_run(r) || is_retracted_run(&r["provenance"])
}
fn inactive(r: &Value) -> bool {
    retracted_row(r)
        || [r, &r["provenance"]].iter().any(|v| {
            v.get("canonical").is_some_and(|flag| flag != true)
                || v["revision"]
                    .as_str()
                    .is_some_and(|revision| revision.trim().eq_ignore_ascii_case("superseded"))
        })
}

fn number(run: &Value, keys: &[&str]) -> Option<usize> {
    let mut value = None;
    for holder in [run, &run["metrics"]] {
        for &key in keys {
            if let Some(raw) = holder.get(key) {
                if raw.is_null() {
                    continue;
                }
                let n = usize::try_from(raw.as_u64()?).ok()?;
                if value.replace(n).is_some_and(|prev| prev != n) {
                    return None;
                }
            }
        }
    }
    value
}

fn run_is_complete(r: &Value) -> bool {
    let Some(n) = number(r, &["questions", "total_samples", "n"]).filter(|&n| n > 0) else {
        return false;
    };
    r["questions"].as_u64().is_some()
        && number(r, &["answered"]) == Some(n)
        && r["completion"] == "complete"
        && r["ended"]
            .as_str()
            .is_some_and(|v| chrono::DateTime::parse_from_rfc3339(v).is_ok())
        && ["state", "status"].iter().all(|k| {
            r.get(*k)
                .is_none_or(|v| matches!(v.as_str(), Some("complete" | "completed" | "succeeded")))
        })
        && r.get("infra_errors")
            .is_none_or(|v| v.is_null() || v.as_u64() == Some(0))
        && !inactive(r)
}

#[derive(Clone, Copy)]
struct Accuracy {
    n: usize,
    passed: Option<usize>,
    score: f64,
    bounds: Option<(f64, f64)>,
}

fn accuracy(r: &Value) -> Option<Accuracy> {
    if !run_is_complete(r) {
        return None;
    }
    let n = number(r, &["questions"])?;
    let passed = if [r, &r["metrics"]]
        .iter()
        .any(|v| !v["passed"].is_null() || !v["correct"].is_null())
    {
        Some(number(r, &["passed", "correct"]).filter(|&x| x <= n)?)
    } else {
        None
    };
    let fraction = passed.map(|p| p as f64 / n as f64);
    // A generic measure's scale is caller-defined. Only the Eval contract
    // binds "all" accuracy to the complete draw as a fraction.
    let mut bounds = None;
    let mut score = fraction;
    if r["kind"] == "eval" {
        if r["total_samples"].as_u64() != Some(n as u64) || r["infra_errors"].as_u64() != Some(0) {
            return None;
        }
        let mut all = r["measures"]
            .as_array()?
            .iter()
            .filter(|m| m["category"] == "all" && m["metric"] == "accuracy");
        let m = all.next()?;
        if all.next().is_some()
            || m["of"].as_u64() != Some(n as u64)
            || m["n"].as_u64() != Some(n as u64)
        {
            return None;
        }
        let value = m["value"].as_f64()?;
        if fraction.is_some_and(|p| (p - value).abs() > f64::EPSILON) {
            return None;
        }
        score = Some(value);
        if let (Some(lo), Some(hi)) = (m["lo"].as_f64(), m["hi"].as_f64()) {
            if 0.0 <= lo && lo <= value && value <= hi && hi <= 1.0 {
                bounds = Some((lo, hi));
            }
        }
    }
    let score = score.filter(|v| (0.0..=1.0).contains(v))?;
    Some(Accuracy {
        n,
        passed,
        score,
        bounds,
    })
}

impl Accuracy {
    fn interval(self) -> Option<Value> {
        if let Some((lo, hi)) = self.bounds {
            return Some(json!({"lo":lo,"hi":hi,"n":self.n,"method":"wilson-95","source":"eval"}));
        }
        wilson_interval(self.passed?, self.n).map(|ci| json!(ci))
    }
}
fn pins(r: &Value) -> Option<PinnedProvenance> {
    if r["canonical"] != true
        || r["holdout_influenced_selection"] == true
        || r["provenance_clean"] == false
        || inactive(r)
    {
        return None;
    }
    extract_pinned_provenance(r["id"].as_str()?, r).ok()
}
fn has_receipt(r: &Value) -> bool {
    r["kind"] == "eval"
        && r["receipt_sha256"]
            .as_str()
            .is_some_and(is_valid_hex_sha256)
}

fn track(r: &Value) -> Option<&str> {
    // Do not infer a track from generation, agent, or prompt text.
    let mut track = None;
    for key in ["track", "evaluation_track"] {
        if let Some(v) = r.get(key) {
            let t = v
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.trim() == *s)?;
            if track.replace(t).is_some_and(|prev| prev != t) {
                return None;
            }
        }
    }
    track
}

// Compare only explicitly matched conditions. A missing budget or track
// remains visible in report but cannot enter a local frontier.
fn conditions(r: &Value) -> Option<String> {
    let p = pins(r)?;
    if !has_receipt(r)
        || accuracy(r).is_none()
        || r["provenance_clean"] != true
        || r["holdout_blind"] != true
        || r.get("holdout_influenced_selection")
            .is_some_and(|v| v != false)
    {
        return None;
    }
    let field = |key: &str| r[key].as_str().filter(|s| !s.trim().is_empty());
    let prompt = field("prompt_digest").filter(|v| is_valid_hex_sha256(v))?;
    let budget = r["max_tokens"].as_u64().filter(|v| *v > 0)?;
    let temp = r["temperature"]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let key = json!([
        p.project,
        field("study")?,
        field("hypothesis_id")?,
        run_benchmark(r)?,
        field("split")?,
        p.dataset_sha256,
        p.commit,
        p.harness_commit,
        p.harness_sha256,
        track(r)?,
        prompt,
        budget,
        temp,
        r["k"],
        r["store_digest"],
        r["facts_digest"],
        r["embedder"],
        r["questions"],
        r["no_dflash"].as_bool()?
    ]);
    Some(key.to_string())
}

fn missing(r: &Value) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    for (ok, name) in [
        (run_is_complete(r), "completion"),
        (accuracy(r).is_some(), "full_accuracy"),
        (pins(r).is_some(), "reproduction_pins"),
        (has_receipt(r), "eval_receipt_reference"),
        (
            r["holdout_blind"] == true
                && r.get("holdout_influenced_selection")
                    .is_none_or(|v| v == false),
            "blind_holdout",
        ),
        (r["provenance_clean"] == true, "clean_provenance"),
        (track(r).is_some(), "evaluation_track"),
        (r["no_dflash"].is_boolean(), "decoding_policy"),
        (
            r["prompt_digest"].as_str().is_some_and(is_valid_hex_sha256),
            "prompt_digest",
        ),
        (
            r["temperature"].as_f64().is_some_and(|v| v >= 0.0)
                && r["max_tokens"].as_u64().is_some_and(|n| n > 0),
            "generation_budget",
        ),
        (
            ["study", "hypothesis_id", "split", "benchmark"]
                .iter()
                .all(|k| r[*k].as_str().is_some_and(|s| !s.trim().is_empty())),
            "study_and_task",
        ),
    ] {
        if !ok {
            reasons.push(name)
        }
    }
    reasons
}
fn counts(run: &Value) -> Value {
    let n = number(run, &["questions"]);
    let result = accuracy(run);
    let passed = result.and_then(|x| x.passed);
    let ci = result.and_then(Accuracy::interval);
    json!({"n":n,"passed":passed,"score":result.map(|x|x.score),"wilson_ci_95":ci})
}
fn shortlist<'a>(runs: &'a [Value], label: &str, bm: Option<&str>) -> Vec<&'a Value> {
    if label.trim().is_empty() {
        return Vec::new();
    }
    // An exact ID cannot fall through to a model label when that run was retracted.
    let exact = runs.iter().any(|r| r["id"] == label);
    runs.iter()
        .filter(|r| {
            !inactive(r)
                && (if exact {
                    r["id"] == label
                } else {
                    run_matches_model(r, label) || r["candidate"] == label
                })
                && bm.is_none_or(|key| run_benchmark(r) == Some(key))
        })
        .collect()
}

fn item_map(r: &Value) -> Option<BTreeMap<&str, bool>> {
    let a = accuracy(r)?;
    let mut map = BTreeMap::new();
    for item in r["items"].as_array()? {
        let id = item["id"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.trim() == *s)?;
        if map.insert(id, item["passed"].as_bool()?).is_some() {
            return None;
        }
    }
    if map.len() != a.n
        || (map.values().filter(|v| **v).count() as f64 / a.n as f64 - a.score).abs() > f64::EPSILON
    {
        return None;
    }
    Some(map)
}

fn paired(ra: &Value, rb: &Value) -> Option<Value> {
    let a = item_map(ra)?;
    let b = item_map(rb)?;
    if !a.keys().eq(b.keys()) {
        return None;
    }
    let (mut left, mut right) = (0usize, 0usize);
    for (pa, pb) in a.values().zip(b.values()) {
        left += usize::from(*pa && !*pb);
        right += usize::from(!*pa && *pb);
    }
    Some(
        json!({"method":"exact-binomial-two-sided","paired_n":a.len(),"b":left,"c":right,"p_value":exact_mcnemar_p(left,right)}),
    )
}

pub fn compute_local_compare(
    arm_a: &str,
    arm_b: &str,
    benchmark: Option<&str>,
    runs: &[Value],
) -> Value {
    let a = shortlist(runs, arm_a, benchmark);
    let b = shortlist(runs, arm_b, benchmark);
    let describe = |label: &str, list: &[&Value]| {
        let [run] = list else {
            return json!({"label":label,"found":false,"matches":list.len()});
        };
        let mut out = counts(run);
        out["label"] = json!(label);
        out["found"] = json!(true);
        out["run_id"] = run["id"].clone();
        out["benchmark"] = json!(run_benchmark(run));
        out["track"] = json!(track(run));
        out["missing_or_invalid"] = json!(missing(run));
        out
    };
    let same = || -> Option<(f64, Option<Value>)> {
        let ([ra], [rb]) = (a.as_slice(), b.as_slice()) else {
            return None;
        };
        if ra["id"] == rb["id"] || conditions(ra)? != conditions(rb)? {
            return None;
        }
        Some((accuracy(rb)?.score - accuracy(ra)?.score, paired(ra, rb)))
    };
    let comparison = same();
    let (delta, test) = match comparison {
        Some((d, t)) => (Some(d), t),
        None => (None, None),
    };
    json!({"a":describe(arm_a,&a),"b":describe(arm_b,&b),"diagnostic_only":true,
        "comparable":delta.is_some(),"scope":"one complete run per arm with matched settings","delta_b_minus_a":delta,"mcnemar":test,
        "mcnemar_p":test.as_ref().and_then(|m|m.get("p_value"))})
}

fn metrics(r: &Value) -> Vec<Value> {
    // Preserve producer units and slice labels. Do not normalize arbitrary
    // numbers to percentages or use a partial measurement as a ranked score.
    r["measures"].as_array().into_iter().flatten().filter_map(|m| {
        let metric=m["metric"].as_str()?;
        let category=m["category"].as_str()?;
        let value=m["value"].as_f64().filter(|v|v.is_finite())?;
        Some(json!({"metric":metric,"category":category,"value":value,"n":m["n"].as_u64(),"of":m["of"].as_u64(),
            "lo":m["lo"].as_f64(),"hi":m["hi"].as_f64()}))
    }).collect()
}
pub fn build_scientific_report(model: &str, runs: &[Value]) -> Value {
    let mut entries = Vec::new();
    let mut retracted_ids = Vec::new();
    let mut other_excluded = Vec::new();
    let mut checkpoints = BTreeSet::new();
    let mut datasets = BTreeSet::new();
    let mut commits = BTreeSet::new();
    let mut all_bound = true;
    for r in runs.iter().filter(|r| selected(r, model)) {
        if inactive(r) {
            if retracted_row(r) {
                retracted_ids.push(r["id"].clone());
            } else {
                other_excluded.push(r["id"].clone());
            }
            continue;
        }
        let pinned = pins(r);
        let bound = r["checkpoint_sha256"]
            .as_str()
            .is_some_and(is_valid_hex_sha256)
            && r["receipt_sha256"]
                .as_str()
                .is_some_and(is_valid_hex_sha256);
        if let Some(ref p) = pinned {
            checkpoints.insert(p.model_sha256.clone());
            datasets.insert(p.dataset_sha256.clone());
            if let Some(commit) = &p.harness_commit {
                commits.insert(commit.clone());
            }
        }
        let complete = run_is_complete(r);
        let comparable = conditions(r).is_some();
        all_bound &= bound && complete && comparable;
        let mut entry = counts(r);
        let mut meta = json!({
            "run_id":r["id"],"study":r["study"],"subject":subject(r),
            "baseline":r["baseline"].as_bool(),"split":r["split"].as_str(),"candidate":r["candidate"].as_str(),"revision":r["revision"].as_str(),
            "benchmark":run_benchmark(r),"mode":r["mode"].as_str(),"track":track(r),
            "complete":complete,"completion":r["completion"].as_str(),"answered":r["answered"].as_u64(),
            "infra_errors":r["infra_errors"].as_u64(),"measures":metrics(r),
            "has_checkpoint_and_receipt":bound,"provenance_verified":false,
            "matched_conditions_available":comparable,"missing_or_invalid":missing(r),"pins":pinned,
        });
        if let (Some(dst), Some(src)) = (entry.as_object_mut(), meta.as_object_mut()) {
            dst.append(src);
        }
        entries.push(entry);
    }
    let tier = if entries.is_empty() {
        "no_runs"
    } else if all_bound && checkpoints.len() == 1 {
        "candidate"
    } else {
        "unverified"
    };
    json!({"model":model,"generated_at":Utc::now().to_rfc3339(),"source":"/v1/research/runs",
        "qualification_tier":tier,"diagnostic_only":true,"provenance_verified":false,
        "retracted_excluded":retracted_ids.len(),"retracted_run_ids":retracted_ids,
        "other_excluded":other_excluded.len(),"other_excluded_run_ids":other_excluded,
        "provenance_pins":{"model_sha256":checkpoints,"dataset_sha256":datasets,"harness_commit":commits},
        "run_count":entries.len(),"runs":entries})
}

pub fn build_frontier_report(model: &str, runs: &[Value]) -> Value {
    let mut groups: BTreeMap<String, Vec<(&Value, Accuracy)>> = BTreeMap::new();
    let mut retracted = 0;
    let mut withheld = 0;
    let mut other_excluded = 0;
    for r in runs {
        if inactive(r) {
            if retracted_row(r) {
                retracted += 1
            } else {
                other_excluded += 1
            }
            continue;
        }
        if let (Some(key), Some(score), Some(_)) = (conditions(r), accuracy(r), subject(r)) {
            groups.entry(key).or_default().push((r, score));
        } else {
            withheld += 1
        }
    }
    let mut rows = Vec::new();
    for group in groups.values() {
        // Avoid picking the best of repeated attempts for the same subject.
        let mut seen = BTreeSet::new();
        if group.len() < 2
            || group
                .iter()
                .any(|(r, _)| !seen.insert(subject(r).unwrap_or_default().to_ascii_lowercase()))
        {
            withheld += group.len();
            continue;
        }
        let Some((mr, ms)) = group.iter().find(|(r, _)| run_matches_model(r, model)) else {
            continue;
        };
        let Some((best, bs)) = group.iter().max_by(|a, b| a.1.score.total_cmp(&b.1.score)) else {
            continue;
        };
        let gap = ms.score - bs.score;
        rows.push(
            json!({"benchmark":run_benchmark(mr),"split":mr["split"],"track":track(mr),
            "study":mr["study"],"hypothesis_id":mr["hypothesis_id"],
            "model_score":ms.score,"frontier_score":bs.score,"frontier_model":subject(best),
            "frontier_run_id":best["id"],"gap":gap,"n":ms.n,"passed":ms.passed,
            "wilson_ci_95":ms.interval(),
            "run_id":mr["id"],"provenance_verified":false}),
        );
    }
    json!({"model":model,"source":"/v1/research/runs","diagnostic_only":true,
        "retracted_excluded":retracted,"other_excluded":other_excluded,"withheld":withheld,"benchmarks":rows})
}

/// A dimension belongs to one observed arm. Coverage is over that selection
/// only. Repeated runs are retained for inspection, never averaged or ranked.
pub fn build_radar_report(model: &str, runs: &[Value]) -> Value {
    let mut dimensions = Vec::new();
    let mut covered = 0;
    let mut retracted = 0;
    let mut other_excluded = 0;
    let mut no_identity = 0;
    let mut repeated = 0;
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct Arm<'a> {
        name: &'a str,
        baseline: Option<bool>,
        study: Option<&'a str>,
        benchmark: &'a str,
        split: Option<&'a str>,
        track: Option<&'a str>,
    }
    let mut groups: BTreeMap<Arm<'_>, Vec<&Value>> = BTreeMap::new();
    for r in runs.iter().filter(|r| selected(r, model)) {
        if inactive(r) {
            if retracted_row(r) {
                retracted += 1
            } else {
                other_excluded += 1
            }
            continue;
        }
        let (Some(name), Some(benchmark)) = (subject(r), run_benchmark(r)) else {
            no_identity += 1;
            continue;
        };
        let key = Arm {
            name,
            baseline: r["baseline"].as_bool(),
            study: r["study"].as_str(),
            benchmark,
            split: r["split"].as_str(),
            track: track(r),
        };
        groups.entry(key).or_default().push(r);
    }
    for (arm, candidates) in &groups {
        let single = match candidates.as_slice() {
            [r] => Some(*r),
            _ => None,
        };
        let result = single.and_then(accuracy);
        let status = match (single, result) {
            (None, _) => {
                repeated += 1;
                "multiple_runs"
            }
            (Some(_), None) => "insufficient_evidence",
            (Some(_), Some(_)) => "measured",
        };
        let ci = result.and_then(Accuracy::interval);
        covered += usize::from(result.is_some());
        let ids: Vec<_> = candidates.iter().map(|c| &c["id"]).collect();
        dimensions.push(
            json!({"dimension":arm.benchmark,"subject":arm.name,"baseline":arm.baseline,"study":arm.study,"split":arm.split,
            "track":arm.track,"matches":candidates.len(),"status":status,"run_ids":ids,
            "measured":result.is_some(),"run_id":single.map(|r|&r["id"]),"score":result.map(|a|a.score),
            "passed":result.and_then(|a|a.passed),"n":result.map(|a|a.n),"wilson_ci_95":ci}),
        );
    }
    let total = groups.len();
    let coverage = (total > 0).then(|| covered as f64 / total as f64);
    json!({"model":model,"source":"/v1/research/runs","diagnostic_only":true,
        "scope":"observed subject, role, study, benchmark, split and track",
        "retracted_excluded":retracted,"other_excluded":other_excluded,"missing_identity":no_identity,
        "repeated_dimensions":repeated,"covered_dimensions":covered,"total_dimensions":total,
        "coverage":coverage,"dimensions":dimensions})
}
