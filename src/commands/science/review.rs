//! Research runs provide diagnostic coverage. Only Science can verify a study
//! and authorize a candidate transition.
use super::{
    mode_satisfies_confirmatory, validate_run_identity, LocalReviewIssue, LocalReviewVerdict,
};
use crate::commands::science_highlevel::is_retracted_run;
use anyhow::{ensure, Result};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) fn validate_request(
    study: &str,
    candidate: &str,
    mode: &str,
    expected: &[String],
) -> Result<()> {
    ensure!(!candidate.trim().is_empty(), "candidate ID is required");
    ensure!(
        !expected.is_empty(),
        "expected_benchmarks must be non-empty"
    );
    let mut seen = HashSet::new();
    for b in expected {
        validate_run_identity(study, b, mode)?;
        ensure!(seen.insert(b.trim()), "repeated benchmark ID in review");
    }
    Ok(())
}

pub fn reconcile_runs_locally(
    study_id: &str,
    candidate_id: &str,
    required_mode: &str,
    expected: &[String],
    runs: &[Value],
) -> Result<LocalReviewVerdict> {
    let (study_id, candidate_id, required_mode) =
        (study_id.trim(), candidate_id.trim(), required_mode.trim());
    validate_request(study_id, candidate_id, required_mode, expected)?;
    let mut issues = Vec::new();
    let mut matched_runs = Vec::new();
    let mut project = None;
    for b in expected.iter().map(|s| s.trim()) {
        let mut issue = |code: &str, detail: &str| {
            issues.push(LocalReviewIssue {
                benchmark_id: b.to_owned(),
                code: code.to_owned(),
                detail: detail.to_owned(),
            })
        };
        let mut candidates = runs.iter().filter(|r| {
            r["study"] == study_id
                && r["benchmark"] == b
                && r["candidate"] == candidate_id
                && r["baseline"] != true
        });
        let Some(row) = candidates.next() else {
            issue(
                "missing_run",
                "No run matches the exact study, candidate and benchmark.",
            );
            continue;
        };
        if candidates.next().is_some() {
            issue(
                "ambiguous_run",
                "Reconcile the registered run IDs in Research before review.",
            );
            continue;
        }
        let nonempty = |s: &&str| !s.is_empty() && s.trim() == *s;
        let (Some(id), Some(p)) = (
            row["id"].as_str().filter(nonempty),
            row["project"].as_str().filter(nonempty),
        ) else {
            issue("unbound_run", "The project or run ID is missing.");
            continue;
        };
        if *project.get_or_insert(p) != p || matched_runs.iter().any(|s| s == id) {
            issue(
                "ambiguous_identity",
                "A review must use one project and distinct runs.",
            );
            continue;
        }
        if row["canonical"] != true
            || is_retracted_run(row)
            || row["holdout_influenced_selection"] == true
            || row["provenance_clean"] == false
        {
            issue(
                "ineligible_run",
                "The run is noncanonical, retracted or has a provenance conflict.",
            );
            continue;
        }
        // Historical CLI records wrote a declaration at the start of notes.
        // It is useful for coverage but cannot establish qualification.
        let mode = row
            .get("mode")
            .map(|v| v.as_str().unwrap_or_default())
            .or_else(|| {
                row["notes"]
                    .as_str()?
                    .split(" | ")
                    .next()?
                    .strip_prefix("mode=")
            })
            .unwrap_or_default();
        if mode != required_mode
            && !(mode_satisfies_confirmatory(required_mode) && mode_satisfies_confirmatory(mode))
        {
            issue(
                "mode_violation",
                "The recorded mode does not satisfy this review.",
            );
            continue;
        }
        let q = row["questions"].as_u64().filter(|n| *n > 0);
        if row["completion"] != "complete"
            || q.is_none()
            || row["answered"].as_u64() != q
            || !row["ended"].as_str().is_some_and(|s| !s.trim().is_empty())
        {
            issue(
                "incomplete_run",
                "Expected an end time and equal positive answered and question counts.",
            );
            continue;
        }
        matched_runs.push(id.to_owned());
    }
    if mode_satisfies_confirmatory(required_mode) {
        issues.push(LocalReviewIssue {
            benchmark_id: String::new(),
            code: "server_review_required".to_owned(),
            detail: "Research coverage cannot verify receipts or grant Science qualification."
                .to_owned(),
        });
    }
    Ok(LocalReviewVerdict {
        study_id: study_id.into(),
        candidate_id: candidate_id.into(),
        required_mode: required_mode.into(),
        passed: issues.is_empty() && matched_runs.len() == expected.len(),
        matched_runs,
        issues,
    })
}

/// A successful HTTP exchange alone cannot establish a state transition.
pub(crate) fn applied(
    v: &Value,
    study: &str,
    candidate: &str,
    mode: &str,
    expected: &[String],
    action: &str,
) -> Result<()> {
    let status = match action {
        "qualify" => "qualified",
        "promote" => "promoted",
        _ => anyhow::bail!("invalid candidate action"),
    };
    validate_request(study, candidate, mode, expected)?;
    let candidate_row = &v["action_response"];
    let acknowledged = v["study_id"] == study.trim()
        && v["candidate_id"] == candidate.trim()
        && v["required_mode"] == mode.trim()
        && mode_satisfies_confirmatory(mode)
        && v["passed"] == true
        && v["qualification_status"] == "qualified_verified"
        && v["action_applied"] == action
        && candidate_row["candidate_id"] == candidate.trim()
        && candidate_row["status"] == status
        && candidate_row["was_qualified"] == true;
    let clean = [
        "unchecked_claims",
        "issues",
        "failed_codes",
        "anti_forgery_reasons",
        "integrity_reasons",
    ]
    .iter()
    .all(|k| {
        v.get(k)
            .is_none_or(|a| a.as_array().is_some_and(Vec::is_empty))
    });
    ensure!(
        acknowledged && clean,
        "Science did not confirm the requested action. Read the current candidate state before retrying."
    );
    let mut ids = HashSet::new();
    ensure!(
        v["matched_runs"]
            .as_array()
            .is_some_and(|rows| rows.len() == expected.len()
                && rows.iter().all(|id| id
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && ids.insert(s.trim())))),
        "Science did not confirm distinct evidence for every benchmark. Reconcile before retrying."
    );
    Ok(())
}
