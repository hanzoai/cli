//! Display the recorded release audit independently of its publication status.

use super::{dash_if_empty, render_table, truncate};
use colored::*;
use hanzo_client::zoo_types::{AuditOut, ReleaseAuditRecord, ReleaseIndexOut};
use serde_json::Value;

fn check_cell(a: &ReleaseAuditRecord, keys: &[&str]) -> String {
    for key in keys {
        if let Some(v) = a.checks.get(*key) {
            return match v {
                Value::String(s) if !s.trim().is_empty() => truncate(s.trim(), 12),
                Value::Bool(b) => if *b { "PASS" } else { "FAIL" }.to_string(),
                Value::Number(n) => n.to_string(),
                Value::Object(obj) => obj
                    .get("status")
                    .or_else(|| obj.get("result"))
                    .and_then(Value::as_str)
                    .map(|s| truncate(s, 12))
                    .unwrap_or_else(|| "set".to_string()),
                _ => "-".to_string(),
            };
        }
    }
    "-".to_string()
}

fn format_perf(a: &ReleaseAuditRecord) -> String {
    match (a.decode_tok_s, a.peak_vram_gib) {
        (Some(tps), Some(vram)) => format!("{tps:.1}t/s {vram:.1}G"),
        (Some(tps), None) => format!("{tps:.1}t/s"),
        (None, Some(vram)) => format!("{vram:.1}G"),
        (None, None) => check_cell(a, &["performance", "perf", "speed"]),
    }
}

fn format_hf_sha(a: &ReleaseAuditRecord) -> String {
    match a.hf_digest_agreement() {
        Some(false) => "DIFF".into(),
        Some(true) => "equal digests".into(),
        None if a.hf_match == Some(true) => "reported".into(),
        None => "unverified".into(),
    }
}

pub fn render_release_index(idx: &ReleaseIndexOut) -> String {
    let mut out = format!(
        "{} ({} artifacts, {} confirmed, {} HF matches reported, visibility={})\n\n",
        "Release Audit Matrix".bold(),
        idx.total,
        idx.summary.confirmed,
        idx.summary.hf_matched,
        idx.visibility
    );
    if idx.data.is_empty() {
        out.push_str("No release artifacts match this query.\n");
        return out;
    }
    let rows: Vec<Vec<String>> = idx
        .data
        .iter()
        .map(|entry| {
            let a = &entry.audit;
            let repo = if !a.hf_repo.is_empty() {
                a.hf_repo.clone()
            } else {
                a.artifact
                    .split_once(':')
                    .map(|(_, r)| r.to_string())
                    .unwrap_or_else(|| a.artifact.clone())
            };
            let fmt = if !a.format.is_empty() {
                a.format.clone()
            } else {
                a.artifact
                    .split_once(':')
                    .map(|(f, _)| f.to_string())
                    .unwrap_or_else(|| "-".to_string())
            };
            let bench = {
                let c = check_cell(a, &["benchmarks", "bench", "benchmark", "eval"]);
                if c != "-" {
                    c
                } else if a.gates_total > 0 {
                    format!("{}/{}", a.gates_passed, a.gates_total)
                } else {
                    "-".to_string()
                }
            };
            let confirmed = if a.confirmed {
                if a.confirmed_by.is_empty() {
                    "YES".to_string()
                } else {
                    format!("YES ({})", truncate(&a.confirmed_by, 12))
                }
            } else {
                "no".to_string()
            };
            vec![
                format!("{}/{}", a.species, a.generation),
                truncate(&repo, 30),
                truncate(&fmt, 14),
                check_cell(a, &["identity", "gate3_identity"]),
                check_cell(a, &["propaganda", "gate2_propaganda"]),
                check_cell(a, &["privacy", "gate4_privacy"]),
                check_cell(a, &["safety", "alignment"]),
                bench,
                format_perf(a),
                format_hf_sha(a),
                confirmed,
            ]
        })
        .collect();
    out.push_str(&render_table(
        &[
            "SPECIES/GEN",
            "REPO",
            "FORMAT",
            "IDENTITY",
            "PROPAGANDA",
            "PRIVACY",
            "SAFETY",
            "BENCH",
            "PERF",
            "HF SHA",
            "CONFIRMED",
        ],
        &rows,
    ));
    out
}

pub fn render_audit(out: &AuditOut) -> String {
    let a = &out.audit;
    let status = if a.confirmed { "CONFIRMED" } else { "recorded" };
    format!(
        "Audit {status} for {}/{} artifact={} sha256={} gates={}/{} perf={} hf={}\n",
        a.species,
        a.generation,
        dash_if_empty(&a.artifact),
        truncate(&a.sha256, 16),
        a.gates_passed,
        a.gates_total,
        format_perf(a),
        format_hf_sha(a)
    )
}
