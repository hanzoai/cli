//! High-level ergonomic Science verbs (`compare`, `evolve`, `frontier`, `radar`,
//! `report`, `run`, `reproduce`, `promote`) backed strictly by live `/v1/science`,
//! `/v1/research`, and `/v1/flow` endpoints.
//!
//! Zero hardcoded fake scores, zero Python bridges, strict fail-closed epistemic,
//! provenance, confinement, and non-regression gates.

use anyhow::{anyhow, bail, Result};
use clap::Args;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::commands::product::Seam;
use crate::commands::science::{review, STUDY_MODES};
use crate::config::Config;
use crate::runtime::ExecFlags;

mod observations;
pub use observations::{
    build_frontier_report, build_radar_report, build_scientific_report, compute_local_compare,
};

// ── CLI Arg Structs ──────────────────────────────────────────────────────────

#[derive(Args, Debug, Clone)]
pub struct FrontierArgs {
    /// Model or candidate identifier (e.g. `zen7`)
    pub model: String,
    /// Optional study filter
    #[arg(long)]
    pub study: Option<String>,
    /// Emit structured JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct RadarArgs {
    /// Model or candidate identifier (e.g. `zen7`)
    pub model: String,
    /// Optional study filter
    #[arg(long)]
    pub study: Option<String>,
    /// Emit structured JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ReportArgs {
    /// Model or candidate identifier (e.g. `zen7`)
    pub model: String,
    /// Optional study filter
    #[arg(long)]
    pub study: Option<String>,
    /// Emit structured JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ReproduceArgs {
    /// Inspect the recorded checkpoint and revisions for this Research run with --dry-run.
    pub run_id: String,
    /// Unified execution, resource, and placement flags
    #[command(flatten)]
    pub exec: ExecFlags,
}

#[derive(Args, Debug, Clone)]
pub struct PromoteArgs {
    /// Candidate model or checkpoint ID to evaluate for promotion
    pub candidate: String,
    /// Study ID scoping the qualification review
    #[arg(long)]
    pub study: Option<String>,
    /// Required benchmark IDs (comma-separated)
    #[arg(long = "benchmarks", value_delimiter = ',')]
    pub benchmarks: Vec<String>,
    /// Protected dimensions that must show zero regression (comma-separated)
    #[arg(long = "protect", value_delimiter = ',')]
    pub protect: Vec<String>,
    /// Optional baseline model/candidate for non-regression check
    #[arg(long)]
    pub baseline: Option<String>,
    /// Emit structured JSON
    #[arg(long)]
    pub json: bool,
}

// ── Pure-Rust Epistemic & Statistical Primitives ─────────────────────────────

/// Exact two-sided McNemar test p-value from discordant pair counts `(b, c)`.
/// Uses log-space binomial probabilities `2 * sum_{i=0}^{min(b,c)} C(n, i) * 0.5^n`
/// so large `n` never overflows f64.
pub fn exact_mcnemar_p(b: usize, c: usize) -> f64 {
    let n = b + c;
    if n == 0 {
        return 1.0;
    }
    let k = b.min(c);
    let mut ln_fact = vec![0.0f64; n + 1];
    for i in 1..=n {
        ln_fact[i] = ln_fact[i - 1] + (i as f64).ln();
    }
    let ln_half_n = -(n as f64) * std::f64::consts::LN_2;
    let mut tail = 0.0f64;
    for i in 0..=k {
        let ln_p = ln_fact[n] - ln_fact[i] - ln_fact[n - i] + ln_half_n;
        tail += ln_p.exp();
    }
    (2.0 * tail).clamp(0.0, 1.0)
}

pub fn is_valid_hex_sha256(raw: &str) -> bool {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && hex.bytes().any(|b| b != b'0')
}

fn str_path<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s);
        }
        if let Some(p) = v.get("provenance").and_then(|p| p.get(*k)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(p);
        }
    }
    None
}

pub fn is_retracted_run(run: &Value) -> bool {
    if run.get("retracted").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    for k in ["revision", "status", "state", "visibility", "qualification_tier"] {
        if let Some(s) = run.get(k).and_then(Value::as_str) {
            if s.trim().eq_ignore_ascii_case("retracted") {
                return true;
            }
        }
    }
    false
}

pub async fn fetch_research_runs(seam: &Seam, study: Option<&str>) -> Result<Vec<Value>> {
    crate::commands::science::read_run_listing(seam, study, None).await
}

// ── Evolve Validation ────────────────────────────────────────────────────────

fn validate_dim_name(raw: &str, flag: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
    {
        bail!("invalid {flag} dimension {raw:?}; expected non-empty alphanumeric/slug identifier");
    }
    Ok(s.to_ascii_lowercase())
}

/// Validate `--target` and `--protect` dimensions for `hanzo science evolve`.
/// Strictly fails closed on empty `--target`, malformed dimension names, or overlap.
pub fn validate_evolve_dimensions(
    targets: &[String],
    protects: &[String],
) -> Result<(Vec<String>, Vec<String>)> {
    if targets.is_empty() {
        bail!("--target is required and must list at least one optimization dimension (e.g. --target math,code)");
    }
    let mut clean_targets = Vec::new();
    let mut target_set = BTreeSet::new();
    for raw in targets {
        let dim = validate_dim_name(raw, "--target")?;
        if target_set.insert(dim.clone()) {
            clean_targets.push(dim);
        }
    }
    if clean_targets.is_empty() {
        bail!("--target must not be empty");
    }

    let mut clean_protects = Vec::new();
    let mut protect_set = BTreeSet::new();
    for raw in protects {
        let dim = validate_dim_name(raw, "--protect")?;
        if target_set.contains(&dim) {
            bail!(
                "dimension {dim:?} cannot appear in both --target and --protect (conflicting objective)"
            );
        }
        if protect_set.insert(dim.clone()) {
            clean_protects.push(dim);
        }
    }
    Ok((clean_targets, clean_protects))
}

// ── 1. `hanzo science compare <a_model_or_run> <b_model_or_run>` ─────────────

#[allow(clippy::too_many_arguments)]
pub async fn run_compare(
    seam: &Seam,
    pos_a: Option<String>,
    pos_b: Option<String>,
    study: Option<String>,
    baseline: Option<String>,
    candidate: Option<String>,
    benchmark: Option<String>,
    model_a: Option<String>,
    model_b: Option<String>,
    as_json: bool,
) -> Result<()> {
    fn resolve(values: [Option<String>; 3]) -> Result<String> {
        let mut labels = BTreeSet::new();
        for v in values.into_iter().flatten() {
            if v.trim().is_empty() {
                bail!("a nonempty run or model is required on each side");
            }
            labels.insert(v.trim().to_owned());
        }
        if labels.len() != 1 {
            bail!("specify exactly one run or model per comparison arm");
        }
        Ok(labels.pop_first().unwrap())
    }
    let a = resolve([pos_a, baseline, model_a])?;
    let b = resolve([pos_b, candidate, model_b])?;
    if a == b {
        bail!("comparison requires two distinct arms");
    }
    // The benchmark model-name endpoint cannot enforce the study filter.
    // Resolve both labels in one canonical listing and never emit raw notes.
    let runs = fetch_research_runs(seam, study.as_deref()).await?;
    let out = compute_local_compare(&a, &b, benchmark.as_deref(), &runs);
    if !as_json && out["comparable"] != true {
        eprintln!("Comparison withheld. Inspect arm matches and missing evidence below.");
    }
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

pub async fn run_frontier(seam: &Seam, args: FrontierArgs, default_json: bool) -> Result<()> {
    let runs = fetch_research_runs(seam, args.study.as_deref()).await?;
    let report = build_frontier_report(args.model.trim(), &runs);
    if args.json || default_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let rows = report["benchmarks"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        println!(
            "No comparable groups. Check track, prompt, budget and receipt fields with science report for `{}` in /v1/research/runs.",
            args.model.trim()
        );
        return Ok(());
    }
    println!("Local comparisons by matched protocol. Receipt verification is separate.");
    println!(
        "{:<24} {:>8} {:>10} {:>10} {:>6}  FRONTIER MODEL",
        "BENCHMARK", "MODEL", "FRONTIER", "GAP", "N"
    );
    for r in rows {
        let bm = r["benchmark"].as_str().unwrap_or("-");
        let track = r["track"].as_str().unwrap_or("unspecified");
        let bm = format!("{bm} ({track})");
        let ms = r["model_score"].as_f64().unwrap_or(0.0) * 100.0;
        let fs = r["frontier_score"].as_f64().unwrap_or(0.0) * 100.0;
        let gap = r["gap"].as_f64().unwrap_or(0.0) * 100.0;
        let n = r["n"].as_u64().unwrap_or(0);
        let fm = r["frontier_model"].as_str().unwrap_or("-");
        println!("{bm:<24} {ms:>7.1}% {fs:>9.1}% {gap:>+9.1}% {n:>6}  {fm}");
    }
    Ok(())
}

// ── 3. `hanzo science radar <model>` ─────────────────────────────────────────

fn arm_label(value: &Value) -> String {
    let role = match value["baseline"].as_bool() {
        Some(true) => "baseline",
        Some(false) => "evaluated",
        None => "role unknown",
    };
    let field = |k: &str| {
        value[k]
            .as_str()
            .unwrap_or("unknown")
            .escape_debug()
            .to_string()
    };
    format!(
        "{} ({role}, study {}, split {})",
        field("subject"),
        field("study"),
        field("split")
    )
}

pub async fn run_radar(seam: &Seam, args: RadarArgs, default_json: bool) -> Result<()> {
    let runs = fetch_research_runs(seam, args.study.as_deref()).await?;
    let radar = build_radar_report(args.model.trim(), &runs);
    if args.json || default_json {
        println!("{}", serde_json::to_string_pretty(&radar)?);
        return Ok(());
    }
    let dims = radar["dimensions"].as_array().cloned().unwrap_or_default();
    if dims.is_empty() {
        println!(
            "No benchmark dimensions recorded for `{}` in /v1/research/runs.",
            args.model.trim()
        );
        return Ok(());
    }
    let covered = radar["covered_dimensions"].as_u64().unwrap_or(0);
    let total = radar["total_dimensions"].as_u64().unwrap_or(0);
    println!(
        "Diagnostic radar for {} ({}/{} observed dimensions with one measured run, {:.0}%)",
        args.model.trim(),
        covered,
        total,
        radar["coverage"].as_f64().unwrap_or(0.0) * 100.0
    );
    for d in dims {
        let name = d["dimension"].as_str().unwrap_or("-");
        let track = d["track"].as_str().unwrap_or("unspecified");
        let name = format!("{}  {name} ({track})", arm_label(&d));
        if d["measured"].as_bool() == Some(true) {
            let score = d["score"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
            let filled = (score * 20.0).round() as usize;
            let bar = format!(
                "{}{}",
                "█".repeat(filled.min(20)),
                "░".repeat(20usize.saturating_sub(filled))
            );
            let n = d["n"].as_u64().unwrap_or(0);
            let ci_txt = match (
                d.pointer("/wilson_ci_95/lo").and_then(Value::as_f64),
                d.pointer("/wilson_ci_95/hi").and_then(Value::as_f64),
            ) {
                (Some(lo), Some(hi)) => {
                    format!(", 95% CI [{:.1}%, {:.1}%]", lo * 100.0, hi * 100.0)
                }
                _ => String::new(),
            };
            println!(
                "  {name:<22} [{bar}] {:>5.1}%  (n={n}{ci_txt})",
                score * 100.0
            );
        } else if d["status"] == "multiple_runs" {
            let n = d["matches"].as_u64().unwrap_or(0);
            println!("  {name}  {n} runs. Select a run in the report.");
        } else {
            println!("  {name}  Insufficient evidence for a score.");
        }
    }
    Ok(())
}

// ── 4. `hanzo science report <model>` ────────────────────────────────────────

pub async fn run_report(seam: &Seam, args: ReportArgs, default_json: bool) -> Result<()> {
    let runs = fetch_research_runs(seam, args.study.as_deref()).await?;
    let report = build_scientific_report(args.model.trim(), &runs);
    if args.json || default_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "Diagnostic report: {} — tier={} (runs={}, retracted_excluded={}, provenance_verified={})",
        args.model.trim(),
        report["qualification_tier"].as_str().unwrap_or("unknown"),
        report["run_count"].as_u64().unwrap_or(0),
        report["retracted_excluded"].as_u64().unwrap_or(0),
        report["provenance_verified"].as_bool().unwrap_or(false),
    );
    if let Some(arr) = report["runs"].as_array() {
        for r in arr {
            let bm = r["benchmark"].as_str().unwrap_or("-");
            let track = r["track"].as_str().unwrap_or("unspecified");
            let id = r["run_id"].as_str().unwrap_or("unknown").escape_debug();
            let state = r["completion"].as_str().unwrap_or("unknown").escape_debug();
            let bm = format!("{}  {bm} ({track})  run {id}  {state}", arm_label(r));
            let score = r["score"]
                .as_f64()
                .map(|s| format!("{:.1}%", s * 100.0))
                .unwrap_or_else(|| "n/a".into());
            let n = r["n"]
                .as_u64()
                .map(|x| x.to_string())
                .unwrap_or_else(|| "unknown".into());
            let ci_txt = match (
                r.pointer("/wilson_ci_95/lo").and_then(Value::as_f64),
                r.pointer("/wilson_ci_95/hi").and_then(Value::as_f64),
            ) {
                (Some(lo), Some(hi)) => {
                    format!(" 95% CI [{:.1}%, {:.1}%]", lo * 100.0, hi * 100.0)
                }
                _ => String::new(),
            };
            println!("  - {bm:<22} {score:>6} (n={n}{ci_txt})");
            if let Some(missing) = r["missing_or_invalid"].as_array().filter(|m| !m.is_empty()) {
                let reasons = missing
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("    Missing or invalid evidence — {reasons}");
            }
        }
    }
    Ok(())
}

// ── 5. `hanzo science reproduce <run>` ───────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PinnedProvenance {
    pub project: String,
    pub run_id: String,
    pub commit: String,
    pub commit_role: String,
    pub harness_commit: Option<String>,
    pub harness_sha256: Option<String>,
    /// The registered checkpoint only. The base can legitimately be the same.
    pub model_sha256: String,
    pub base_model_sha256: Option<String>,
    pub dataset_sha256: String,
}

pub fn extract_pinned_provenance(run_id: &str, run: &Value) -> Result<PinnedProvenance> {
    fn text(v: &Value) -> Result<&str> {
        v.as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s && !s.contains(char::is_control))
            .ok_or_else(|| anyhow!("missing or invalid reproduction field"))
    }
    fn revision(v: &Value) -> Result<String> {
        let s = text(v)?;
        if s.len() != 40
            || !s.bytes().all(|c| c.is_ascii_hexdigit())
            || s.bytes().all(|c| c == b'0')
        {
            bail!("a full Git revision is required for reproduction metadata");
        }
        Ok(s.to_ascii_lowercase())
    }
    fn digest(v: &Value) -> Result<String> {
        let s = text(v)?;
        if !is_valid_hex_sha256(s) {
            bail!("invalid reproduction SHA-256");
        }
        Ok(s.strip_prefix("sha256:").unwrap_or(s).to_ascii_lowercase())
    }
    fn agree(slot: &mut Option<String>, value: String) -> Result<()> {
        if slot.as_ref().is_some_and(|s| s != &value) {
            bail!("conflicting reproduction pins");
        }
        *slot = Some(value);
        Ok(())
    }

    if run["canonical"] != true || is_retracted_run(run) {
        bail!("expected a canonical, unretracted Research run");
    }
    let project = text(&run["project"])?;
    if text(&run["id"])? != run_id {
        bail!("Research run ID mismatch");
    }
    // Only Research's explicit checkpoint identifies an engine arm. A candidate,
    // base, inventory label or model name cannot supply a missing checkpoint.
    let checkpoint = digest(&run["checkpoint_sha256"])
        .map_err(|_| anyhow!("expected a pinned checkpoint_sha256"))?;
    let commit = revision(&run["commit"])?;
    let eval = run["kind"] == "eval";
    let (mut base, mut dataset, mut harness, mut harness_sha) = (None, None, None, None);
    for row in [run, &run["provenance"]] {
        if row.is_null() {
            continue;
        }
        if !row.is_object()
            || row.get("canonical").is_some_and(|v| v != true)
            || row.get("retracted").is_some_and(|v| v != false)
            || is_retracted_run(row)
            || ["id", "run_id"]
                .iter()
                .any(|k| row.get(*k).is_some_and(|v| v != run_id))
            || row.get("project").is_some_and(|v| v != project)
            || row.get("kind").is_some_and(|v| v != &run["kind"])
            || row
                .get("commit")
                .map(revision)
                .transpose()?
                .is_some_and(|s| s != commit)
        {
            bail!("conflicting Research run provenance");
        }
        for key in ["checkpoint_sha256", "model_sha256"] {
            if !row[key].is_null() && digest(&row[key])? != checkpoint {
                bail!("conflicting checkpoint digests");
            }
        }
        if eval && !row["version"].is_null() && digest(&row["version"])? != checkpoint {
            bail!("Eval version differs from the registered checkpoint");
        }
        if !row["served_identity"].is_null()
            && (!row["served_identity"]["engine"].is_object()
                || row["served_identity"].get("provider").is_some())
        {
            bail!("expected an engine-served checkpoint");
        }
        for engine in [&row["served_engine"], &row["served_identity"]["engine"]] {
            if !engine.is_null() && digest(&engine["checkpoint_sha256"])? != checkpoint {
                bail!("served checkpoint differs from the registered checkpoint");
            }
        }
        if !row["base_model_sha256"].is_null() {
            agree(&mut base, digest(&row["base_model_sha256"])?)?;
        }
        for key in ["dataset_digest", "dataset_sha256"] {
            if !row[key].is_null() {
                agree(&mut dataset, digest(&row[key])?)?;
            }
        }
        // Research records the grader commit for an Eval arm. Older Engine
        // reports put a suite digest in harness_commit. Neither proves which
        // source revision executed the harness.
        for key in ["harness_sha256", "harness_digest", "harness_commit"] {
            let v = &row[key];
            if !v.is_null() {
                if key == "harness_commit" && text(v)?.len() == 40 {
                    agree(&mut harness, revision(v)?)?;
                } else {
                    agree(&mut harness_sha, digest(v)?)?;
                }
            }
        }
    }
    Ok(PinnedProvenance {
        project: project.to_owned(),
        run_id: run_id.to_owned(),
        commit,
        commit_role: if eval { "grader" } else { "recorded" }.into(),
        harness_commit: harness,
        harness_sha256: harness_sha,
        model_sha256: checkpoint,
        base_model_sha256: base,
        dataset_sha256: dataset.ok_or_else(|| anyhow!("missing pinned dataset digest"))?,
    })
}

async fn fetch_single_run(seam: &Seam, run_id: &str) -> Result<Value> {
    let mut runs = crate::commands::science::read_run_listing(seam, None, Some(run_id)).await?;
    if runs.len() != 1 {
        bail!("expected exactly one canonical Research run for {run_id:?}");
    }
    Ok(runs.remove(0))
}

pub async fn run_reproduce(
    _cfg: &mut Config,
    seam: &Seam,
    args: ReproduceArgs,
    _default_json: bool,
) -> Result<()> {
    let run_id = args.run_id.as_str();
    if run_id.is_empty() || run_id.trim() != run_id || run_id.contains(char::is_control) {
        bail!("an exact run ID is required for `hanzo science reproduce`");
    }
    // No worker enforces all three pins. Never enqueue this CLI verb again,
    // execute a stored command or treat a placement as a replay receipt.
    if !args.exec.dry_run {
        bail!("managed pinned reproduction is unavailable. Use --dry-run to inspect the recorded metadata only");
    }
    if args.exec.model.is_some() {
        bail!("omit --model when inspecting a recorded checkpoint");
    }
    args.exec
        .to_request_with_project("science.reproduce", None, false, None, None)?;
    let raw = fetch_single_run(seam, run_id).await?;
    let pinned = extract_pinned_provenance(run_id, &raw)?;
    if args
        .exec
        .project
        .as_ref()
        .is_some_and(|p| p != &pinned.project)
    {
        bail!("the recorded project differs from --project");
    }
    let out = json!({
        "dry_run": true,
        "operation": "science.reproduce",
        "status": "metadata_only",
        "dispatch_supported": false,
        "pinned": pinned,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

// ── 6. `hanzo science promote <candidate>` (STRICTLY FAIL-CLOSED) ────────────

/// Evaluate qualification review / runs and **FAIL CLOSED** unless:
/// 1. `qualification_status == "qualified_verified"` (and `passed == true`)
/// 2. `provenance_verified == true`
/// 3. Zero regression on all protected dimensions.
pub fn enforce_promotion_gates(
    candidate: &str,
    verdict: &Value,
    protected_dims: &[String],
) -> Result<Value> {
    let passed = verdict
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tier = verdict
        .get("qualification_status")
        .and_then(Value::as_str)
        .unwrap_or("unverified");
    let outcome = &verdict["action_response"];
    let prov = outcome["provenance_clean"] == true
        && outcome["holdout_blind"] == true
        && outcome["holdout_influenced_selection"] != true
        && outcome["was_qualified"] == true
        && outcome["artifact_digest"]
            .as_str()
            .is_some_and(is_valid_hex_sha256)
        && outcome["content_hash"]
            .as_str()
            .is_some_and(is_valid_hex_sha256);
    let mut reasons = Vec::new();
    if verdict["action_applied"] != "promote"
        || verdict["candidate_id"] != candidate
        || outcome["candidate_id"] != candidate
        || outcome["status"] != "promoted"
    {
        reasons.push("Science did not acknowledge this candidate's promotion".to_owned());
    }
    if !passed || tier != "qualified_verified" {
        reasons.push(format!(
            "qualification gate failed: tier={tier:?}, passed={passed} (requires `qualified_verified` and passed=true)"
        ));
    }
    if !prov {
        reasons.push(
            "provenance gate failed: provenance_verified is false or missing cryptographic SHAs"
                .to_string(),
        );
    }

    // Check explicit regressions array from review response
    if let Some(regs) = verdict.get("regressions").and_then(Value::as_array) {
        for r in regs {
            let dim = r
                .get("dimension")
                .or_else(|| r.get("benchmark"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let delta = r.get("delta").and_then(Value::as_f64).unwrap_or(-1.0);
            if delta < 0.0 || r.get("regressed").and_then(Value::as_bool) == Some(true) {
                reasons.push(format!(
                    "protected dimension regression on {dim:?} (delta={delta:+.4})"
                ));
            }
        }
    }

    // Check protected_deltas map if present
    if let Some(deltas) = verdict.get("protected_deltas").and_then(Value::as_object) {
        for (dim, val) in deltas {
            if let Some(d) = val.as_f64() {
                if d < 0.0 {
                    reasons.push(format!(
                        "protected dimension regression on {dim:?} (delta={d:+.4})"
                    ));
                }
            }
        }
    }

    for dim in protected_dims {
        if !verdict["protected_deltas"]
            .get(dim)
            .and_then(Value::as_f64)
            .is_some_and(|d| d >= 0.0)
        {
            reasons.push(format!("missing or regressed protected dimension {dim:?}"));
        }
    }
    if !reasons.is_empty() {
        bail!(
            "promotion REFUSED (fail-closed) for candidate {candidate:?}: {}",
            reasons.join("; ")
        );
    }

    Ok(json!({
        "promoted": true,
        "candidate": candidate,
        "qualification_tier": tier,
        "provenance_verified": true,
        "protected_dimensions": protected_dims,
        "review": verdict,
    }))
}

pub async fn run_promote(seam: &Seam, args: PromoteArgs, default_json: bool) -> Result<()> {
    let candidate = args.candidate.trim();
    if candidate.is_empty() {
        bail!("candidate ID is required for `hanzo science promote`");
    }
    let clean_protect: Vec<String> = args
        .protect
        .iter()
        .map(|d| validate_dim_name(d, "--protect"))
        .collect::<Result<Vec<_>>>()?;

    let study = args.study.as_deref().map(str::trim).unwrap_or_default();
    review::validate_request(study, candidate, "qualification", &args.benchmarks)?;
    // The live ReviewIn has no protected_dimensions or baseline fields.
    // Sending such an action would apply it before we could check regressions.
    if !clean_protect.is_empty() || args.baseline.is_some() {
        bail!("this Science review contract cannot enforce baseline or dimension protection before promotion");
    }
    let body = json!({
        "candidate_id": candidate,
        "study_id": study,
        "expected_benchmarks": args.benchmarks,
        "required_mode": "qualification",
        "action": "promote",
    });
    let verdict = seam
        .send_json(
            Method::POST,
            "/v1/science/review",
            &[],
            Some(body),
            "qualification gate for promotion",
        )
        .await?;
    review::applied(
        &verdict,
        study,
        candidate,
        "qualification",
        &args.benchmarks,
        "promote",
    )?;
    let promoted = enforce_promotion_gates(candidate, &verdict, &clean_protect)?;
    if args.json || default_json {
        println!("{}", serde_json::to_string_pretty(&promoted)?);
    } else {
        println!(
            "PROMOTED {} (tier=qualified_verified, provenance_verified=true, protected_regressions=0)",
            candidate
        );
    }
    Ok(())
}

// ── Helper for `STUDY_MODES` validation in science_run ───────────────────────

pub fn ensure_valid_study_mode(mode: &str) -> Result<()> {
    if !STUDY_MODES.contains(&mode.trim()) {
        bail!(
            "invalid study mode {mode:?}; must be one of: {}",
            STUDY_MODES.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
