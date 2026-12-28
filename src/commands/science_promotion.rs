//! Read-only screening. The HIP-1401 promotion decision, its independent
//! approver, and the receipt belong to the Research transaction on Cloud.
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn candidate_id(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(digest)
}

fn rows(value: &Value) -> Result<&[Value]> {
    let data = value["data"]
        .as_array()
        .context("missing Research records")?;
    ensure!(
        value["total"].as_u64() == Some(data.len() as u64) && value.get("next").is_none(),
        "incomplete Research listing"
    );
    Ok(data)
}

// apps/research/do.go returns derived flags on a read. They can change after
// qualification. Only the server can recompute its complete gate in a transaction.
pub(super) fn qualified<'a>(
    page: &'a Value,
    project: &str,
    id: &str,
    baseline: bool,
) -> Result<&'a Value> {
    let [r] = rows(page)? else {
        bail!("expected one Research candidate in the selected project");
    };
    ensure!(
        !project.trim().is_empty()
            && candidate_id(id)
            && r["project"] == project
            && r["candidate_id"] == id
            && r["content_hash"].as_str().is_some_and(digest),
        "candidate scope or state hash mismatch"
    );
    ensure!(
        (r["status"] == "qualified" || (baseline && r["status"] == "promoted"))
            && r["was_qualified"] == true
            && r.get("retracted_by").is_none()
            && r["evidence_refs"].as_array().is_some_and(|refs| refs
                .iter()
                .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))),
        "candidate has no current independent qualification"
    );
    let checks = r["derived"]
        .as_array()
        .context("missing Research derivations")?;
    for name in ["holdout_blind", "provenance_clean", "was_replicated"] {
        let mut fields = checks.iter().filter(|d| d["flag"] == name);
        ensure!(
            fields.next().is_some_and(|d| d["value"] == true) && fields.next().is_none(),
            "missing or conflicting Research derivation for {name}"
        );
    }
    ensure!(
        r["holdout_blind"] == true
            && r["was_replicated"] == true
            && r["provenance_clean"] == true
            && r.get("holdout_influenced_selection")
                .is_none_or(|value| value == false)
            && r["product_fitness"]["safety"].as_f64() == Some(1.0),
        "Research lacks clean provenance, blind holdout, replication, or safety evidence"
    );
    Ok(r)
}

// Check every expected run. A study or benchmark filter adds a requirement,
// never a way to skip an unresolved run filed against the same candidate.
pub(super) fn expected(
    page: &Value,
    project: &str,
    id: &str,
    study: Option<&str>,
    benchmarks: &[String],
) -> Result<usize> {
    let rows = rows(page)?;
    ensure!(
        !rows.is_empty()
            && page["missing"] == 0
            && page["unresolved"] == 0
            && page["complete"].as_u64() == Some(rows.len() as u64),
        "no complete preregistered set of Research runs"
    );
    let mut seen = BTreeSet::new();
    let mut observed = BTreeSet::new();
    for row in rows {
        let name = |k: &str| {
            row[k]
                .as_str()
                .filter(|v| !v.trim().is_empty())
                .context("missing expected run identity")
        };
        let scope = name("study")?;
        let benchmark = name("benchmark")?;
        ensure!(
            row["project"] == project
                && row["candidate"] == id
                && row["status"] == "complete"
                && matches!(row["revision"].as_str(), Some("original" | "corrected"))
                && scope != benchmark
                && seen.insert(name("run_id")?),
            "inconsistent expected Research run"
        );
        if study.is_none_or(|s| s == scope) {
            observed.insert(benchmark);
        }
    }
    ensure!(
        study.is_none() || !observed.is_empty(),
        "study has no matched expected run"
    );
    for benchmark in benchmarks {
        ensure!(
            observed.contains(benchmark.as_str()),
            "no complete expected run for {benchmark}"
        );
    }
    Ok(rows.len())
}

pub(super) fn assessment(
    candidate: &Value,
    baseline: Option<&Value>,
    protected: &[String],
    expected_count: usize,
) -> Result<Value> {
    let mut deltas = serde_json::Map::new();
    if let Some(base) = baseline {
        ensure!(
            candidate["candidate_id"] != base["candidate_id"]
                && candidate["project"] == base["project"]
                && ["gate_ref", "mutation_surface", "spec_version"].iter().all(|field| {
                    candidate[*field].as_str().is_some_and(|s| !s.is_empty()) && candidate[*field] == base[*field]
                }),
            "baseline must be a distinct candidate evaluated on the same project, surface, version and gate"
        );
    }
    for dim in protected {
        let base = baseline.context("a protected comparison requires --baseline")?;
        let direction = match dim.as_str() {
            "safety" | "verified_success" | "robustness" => 1.0,
            "latency_p50_ms" | "latency_p95_ms" | "cost_per_success_usd" => -1.0,
            _ => bail!("no comparable Research product fitness metric for {dim}"),
        };
        let metric = |row: &Value| {
            row["product_fitness"][dim]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0 && (direction < 0.0 || *v <= 1.0))
                .with_context(|| format!("missing or invalid {dim} measurement"))
        };
        let gain = (metric(candidate)? - metric(base)?) * direction;
        ensure!(gain >= 0.0, "protected metric {dim} regressed");
        deltas.insert(dim.clone(), json!(gain));
    }
    Ok(json!({
        "assessment_only": true, "promoted": false, "source": "research",
        "candidate": candidate["candidate_id"], "project": candidate["project"],
        "content_hash": candidate["content_hash"], "candidate_status": candidate["status"],
        "expected_runs_complete": expected_count, "protected_gains": deltas,
        "baseline": baseline.map(|row| &row["candidate_id"]),
        "approval_required": true
    }))
}

// A review-only server can screen named models. Its verdict cannot stand in
// for the ledger's immutable candidate ID or a committed promotion receipt.
pub(super) fn review(
    id: &str,
    project: &str,
    verdict: &Value,
    protected: &[String],
) -> Result<Value> {
    ensure!(
        verdict["candidate_id"] == id
            && verdict["project"] == project
            && verdict["passed"] == true
            && verdict["qualification_tier"] == "qualified_verified"
            && verdict["provenance_verified"] == true
            && verdict.get("promoted").is_none_or(|v| v == false)
            && verdict
                .get("regressions")
                .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
        "review failed or did not identify the requested candidate and project"
    );
    if !protected.is_empty() || verdict.get("protected_deltas").is_some() {
        let deltas = verdict["protected_deltas"]
            .as_object()
            .context("missing protected measurements")?;
        ensure!(
            protected.iter().all(|name| deltas.contains_key(name))
                && deltas
                    .values()
                    .all(|v| v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0)),
            "missing or regressed protected measurement"
        );
    }
    Ok(json!({
        "assessment_only": true, "promoted": false, "source": "science_review",
        "candidate": id, "project": project, "qualification_tier": "qualified_verified",
        "provenance_verified": true, "protected_dimensions": protected, "approval_required": true
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualification_is_not_a_promotion() {
        let mut verdict = json!({
            "candidate_id": "candidate", "project": "default", "passed": true,
            "qualification_tier": "qualified_verified", "provenance_verified": true,
            "protected_deltas": {"safety": 0}
        });
        let check = |v: &Value| review("candidate", "default", v, &["safety".into()]);
        let result = check(&verdict).unwrap();
        assert_eq!(result["promoted"], false);
        assert_eq!(result["approval_required"], true);
        assert_eq!(result["assessment_only"], true);
        for key in [
            "candidate_id",
            "project",
            "passed",
            "qualification_tier",
            "provenance_verified",
            "protected_deltas",
        ] {
            let mut incomplete = verdict.clone();
            incomplete.as_object_mut().unwrap().remove(key);
            assert!(check(&incomplete).is_err(), "{key}");
        }
        verdict["promoted"] = json!(true);
        assert!(check(&verdict).is_err());
        verdict["promoted"] = json!(false);
        verdict["protected_deltas"]["safety"] = json!(-1);
        assert!(check(&verdict).is_err());
    }

    #[test]
    fn missing_or_unreconciled_runs_cannot_pass() {
        let mut page = json!({"complete":0, "missing":0, "unresolved":0, "total":0, "data":[]});
        let check = |p: &Value| expected(p, "default", "candidate", None, &[]);
        assert!(check(&page).is_err());
        page["data"] = json!([{"run_id":"r","project":"default","candidate":"candidate",
            "study":"s","benchmark":"b","status":"complete","revision":"original"}]);
        assert!(check(&page).is_err());
        page["total"] = json!(1);
        page["complete"] = json!(1);
        assert_eq!(check(&page).unwrap(), 1);
        assert!(expected(&page, "other", "candidate", None, &[]).is_err());
        assert!(expected(&page, "default", "candidate", Some("other"), &[]).is_err());
        assert!(expected(&page, "default", "candidate", None, &["missing".into()]).is_err());
        for key in [
            "project",
            "candidate",
            "study",
            "benchmark",
            "run_id",
            "revision",
            "status",
        ] {
            let mut invalid = page.clone();
            invalid["data"][0].as_object_mut().unwrap().remove(key);
            assert!(check(&invalid).is_err(), "{key}");
        }
        page["unresolved"] = json!(1);
        assert!(check(&page).is_err());
    }

    #[test]
    fn protected_metrics_must_be_measured_in_the_same_gate_and_direction() {
        let base = json!({"project":"default","candidate_id":"base","gate_ref":"g",
            "spec_version":"1","mutation_surface":"engine.strategy","product_fitness":{"latency_p50_ms":2}});
        let mut current = base.clone();
        current["candidate_id"] = json!("current");
        let assess = |v: &Value| assessment(v, Some(&base), &["latency_p50_ms".into()], 1);
        assert!(assess(&base).is_err());
        current["product_fitness"]["latency_p50_ms"] = json!(3);
        assert!(assess(&current).is_err());
        current["product_fitness"]["latency_p50_ms"] = json!(1);
        let answer = assess(&current).unwrap();
        assert_eq!(answer["promoted"], false);
        assert_eq!(answer["protected_gains"]["latency_p50_ms"], 1.0);
        assert!(assessment(&current, None, &["latency_p50_ms".into()], 1).is_err());
        assert!(assessment(&current, Some(&base), &["robustness".into()], 1).is_err());
        current["gate_ref"] = json!("other");
        assert!(assess(&current).is_err());
    }
}
