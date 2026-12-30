//! Verify file inventories or an explicitly paired local release. Upload is disabled.

use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::commands::model::eval::{
    compute_report_sha256, ModelEvalReport, EVAL_REPORT_SCHEMA, REQUIRED_GATES_TOTAL,
};

mod paired;

const PACKAGER_ENV: &str = "HANZO_PACKAGER_BIN";
const PACKAGER_BINS: &[&str] = &["hanzo-packager"];

#[derive(Args, Debug, Clone)]
pub struct PublishArgs {
    /// Local checkpoint directory to inspect
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Target Hugging Face repository (`zenlm/<model-name>`)
    #[arg(long, value_name = "ORG/REPO")]
    pub repo: String,

    /// Diagnostic report only. Publication requires separate paired verification.
    #[arg(long = "eval-report", value_name = "FILE")]
    pub eval_report: Option<PathBuf>,

    /// Path to `SHA256SUMS` manifest (defaults to `<DIR>/SHA256SUMS`)
    #[arg(long = "checksums", value_name = "FILE")]
    pub checksums: Option<PathBuf>,

    /// Shared model release profile file. Required for paired checks
    #[arg(long = "profile", value_name = "FILE")]
    pub packager_config: Option<PathBuf>,

    /// Verify another format with this candidate using the native packager (local only)
    #[arg(
        long,
        value_name = "DIR",
        requires_all = ["packager_config", "dry_run"],
        conflicts_with_all = ["confirm_publish", "direct_hf", "checksums", "eval_report", "allow_non_zenlm_org"]
    )]
    pub paired_dir: Option<PathBuf>,

    /// Additional format for releases that require three independent checkpoints
    #[arg(long, value_name = "DIR", requires = "paired_dir")]
    pub third_dir: Option<PathBuf>,

    /// Explicit opt-in for non-`zenlm/*` orgs (still blocks duplicate `hanzoai/zen*` mirrors)
    #[arg(long = "allow-non-zenlm-org")]
    pub allow_non_zenlm_org: bool,

    /// Legacy confirmation flag. Live uploads are disabled
    #[arg(long = "confirm-publish")]
    pub confirm_publish: bool,

    /// Legacy direct upload flag. Cannot bypass mandatory paired verification
    #[arg(long = "direct-hf")]
    pub direct_hf: bool,

    /// Check a file inventory, or verify a local release set with --paired-dir and --profile
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Emit structured JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GateCheckResult {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

const STALE_TERNARY_PRETENDERS: &[&str] = &["pq2_0", "q2_0", "mlx-2bit", "mlx_2bit"];

fn check_canonical_org(repo: &str, allow_non_zenlm: bool) -> Result<GateCheckResult> {
    let trimmed = repo.trim();
    let Some((org, name)) = trimmed.split_once('/') else {
        bail!("invalid target repo `{trimmed}`; expected `<org>/<model>` (e.g. `zenlm/zen7-35b-a3b`)");
    };
    if org.is_empty() || name.is_empty() || name.contains('/') {
        bail!("invalid target repo `{trimmed}`; expected `<org>/<model>`");
    }
    let org_l = org.to_ascii_lowercase();
    let name_l = name.to_ascii_lowercase();

    if name_l.contains("qwen") || org_l.contains("qwen") {
        bail!("canonical branding guard failed: target repo `{trimmed}` contains forbidden `qwen` identifier");
    }
    for pretender in STALE_TERNARY_PRETENDERS {
        if name_l.contains(pretender) {
            bail!(
                "ternary regime guard failed: target repo `{trimmed}` references retired `{pretender}` (true ternary is PTQ1_0 GGUF only)"
            );
        }
    }
    if org_l == "hanzoai" && name_l.starts_with("zen") {
        bail!(
            "canonical org guard failed: duplicate `hanzoai/zen*` mirrors are forbidden (`{trimmed}`); all public Zen weights must publish under `zenlm/*`"
        );
    }
    if !allow_non_zenlm && org_l != "zenlm" {
        bail!(
            "canonical org guard failed: target repo `{trimmed}` is outside `zenlm/*` (pass `--allow-non-zenlm-org` only for non-Zen weights)"
        );
    }
    Ok(GateCheckResult {
        name: "canonical_org".to_string(),
        passed: true,
        detail: format!("target repo `{trimmed}` satisfies canonical `zenlm/*` org policy"),
    })
}

fn check_eval_report(path: &Path) -> Result<()> {
    let raw = std::fs::read(path).context("eval gate check failed: missing evaluation report")?;
    let report: ModelEvalReport = serde_json::from_slice(&raw)
        .context("eval gate check failed: untyped or count-only reports cannot authorize release")?;
    if report.schema != EVAL_REPORT_SCHEMA || compute_report_sha256(&report)? != report.report_sha256
    {
        bail!("eval gate check failed: unsupported report or digest mismatch");
    }
    if report.exit_code != 0
        || !report.all_passed
        || report.gates_passed != REQUIRED_GATES_TOTAL
        || report.gates_total != REQUIRED_GATES_TOTAL
    {
        bail!("eval gate check failed: no complete successful suite");
    }

    // A single-format summary cannot replace independent verification.
    bail!("single-format evidence cannot authorize publication")
}

fn stream_sha256(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let mut hex = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

fn walk_files(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(cur).with_context(|| format!("reading {}", cur.display()))? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" {
            continue;
        }
        if path.is_dir() {
            walk_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_path_buf();
            out.push(rel);
        }
    }
    Ok(())
}

fn check_sha256sums(dir: &Path, sums_path: &Path, all_files: &[PathBuf]) -> Result<(usize, GateCheckResult)> {
    if !sums_path.is_file() {
        bail!(
            "SHA256SUMS check failed: missing `{}` (generate with `hanzo model pack sha256sums {} --write`)",
            sums_path.display(),
            dir.display()
        );
    }
    let raw = std::fs::read_to_string(sums_path)
        .with_context(|| format!("reading {}", sums_path.display()))?;
    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let digest = parts
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let rel = parts
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches('*')
            .trim_start_matches("./");
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) || rel.is_empty() {
            bail!(
                "SHA256SUMS check failed: malformed line {} in `{}`",
                idx + 1,
                sums_path.display()
            );
        }
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            bail!("SHA256SUMS check failed: unsafe path `{rel}` in SHA256SUMS");
        }
        declared.insert(rel.replace('\\', "/"), digest);
    }
    if declared.is_empty() {
        bail!("SHA256SUMS check failed: `{}` contains zero entries", sums_path.display());
    }

    for (rel, expected_hex) in &declared {
        let full = dir.join(rel);
        if !full.is_file() {
            bail!("SHA256SUMS check failed: listed file `{rel}` is missing on disk");
        }
        let actual_hex = stream_sha256(&full)?;
        if &actual_hex != expected_hex {
            bail!(
                "SHA256SUMS check failed: digest mismatch for `{rel}` (expected {expected_hex}, got {actual_hex})"
            );
        }
    }

    // Ensure every weight / config artifact on disk is covered by SHA256SUMS.
    let covered: BTreeSet<&str> = declared.keys().map(String::as_str).collect();
    for rel in all_files {
        let norm = rel.to_string_lossy().replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        let must_cover = lower.ends_with(".safetensors")
            || lower.ends_with(".gguf")
            || lower.ends_with(".uqff")
            || lower == "config.json";
        if must_cover && !covered.contains(norm.as_str()) {
            bail!(
                "SHA256SUMS check failed: weight/config artifact `{norm}` is NOT covered by SHA256SUMS"
            );
        }
    }

    Ok((
        declared.len(),
        GateCheckResult {
            name: "sha256sums".to_string(),
            passed: true,
            detail: format!("verified {} file SHA-256 digest(s)", declared.len()),
        },
    ))
}

fn check_zero_qwen_filenames(all_files: &[PathBuf]) -> Result<GateCheckResult> {
    let mut offenders = Vec::new();
    for rel in all_files {
        let s = rel.to_string_lossy();
        if s.to_ascii_lowercase().contains("qwen") {
            offenders.push(s.to_string());
        }
    }
    if !offenders.is_empty() {
        bail!(
            "zero-qwen filename guard failed: forbidden `qwen` file(s) present: {}",
            offenders.join(", ")
        );
    }
    Ok(GateCheckResult {
        name: "zero_qwen_filenames".to_string(),
        passed: true,
        detail: format!("scanned {} file(s); zero `qwen` filenames found", all_files.len()),
    })
}

fn check_zero_stale_ternary_pretenders(dir: &Path, all_files: &[PathBuf]) -> Result<GateCheckResult> {
    let mut offenders = Vec::new();
    for rel in all_files {
        let s = rel.to_string_lossy();
        let lower = s.to_ascii_lowercase();
        for pretender in STALE_TERNARY_PRETENDERS {
            if lower.contains(pretender) {
                offenders.push(format!("{s} (matches `{pretender}`)"));
            }
        }
    }
    let cfg_path = dir.join("config.json");
    if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
        let lower = raw.to_ascii_lowercase();
        for pretender in STALE_TERNARY_PRETENDERS {
            if lower.contains(pretender) {
                offenders.push(format!("config.json (references `{pretender}`)"));
            }
        }
    }
    if !offenders.is_empty() {
        bail!(
            "ternary regime guard failed: stale ternary pretender(s) detected: {} (true ternary is PTQ1_0 GGUF only)",
            offenders.join(", ")
        );
    }
    Ok(GateCheckResult {
        name: "zero_stale_ternary_pretenders".to_string(),
        passed: true,
        detail: "zero PQ2_0 / Q2_0 / mlx-2bit artifacts or metadata detected".to_string(),
    })
}

pub(super) fn check_candidate_files(
    args: &PublishArgs,
) -> Result<(usize, GateCheckResult, GateCheckResult, GateCheckResult)> {
    let mut all_files = Vec::new();
    walk_files(&args.dir, &args.dir, &mut all_files)?;
    all_files.sort();
    let sums_path = args
        .checksums
        .clone()
        .unwrap_or_else(|| args.dir.join("SHA256SUMS"));
    let (verified_files, sums_check) = check_sha256sums(&args.dir, &sums_path, &all_files)?;
    let qwen_check = check_zero_qwen_filenames(&all_files)?;
    let ternary_check = check_zero_stale_ternary_pretenders(&args.dir, &all_files)?;
    Ok((verified_files, sums_check, qwen_check, ternary_check))
}

/// Keep file inspection usable when paired publication evidence is unavailable.
pub(super) fn dry_run_inventory(args: &PublishArgs) -> Result<Option<Value>> {
    if !args.dry_run {
        return Ok(None);
    }
    if !args.dir.is_dir() {
        bail!("release directory `{}` does not exist", args.dir.display());
    }
    let org = check_canonical_org(&args.repo, args.allow_non_zenlm_org)?;
    let (verified_files, sums, names, formats) = check_candidate_files(args)?;
    Ok(Some(json!({
        "scope": "file_inventory",
        "dir": args.dir.display().to_string(),
        "repo": args.repo.trim(),
        "verified_files": verified_files,
        "checks": [org, sums, names, formats],
        "gate_evidence": "not_checked",
        "all_passed": false,
        "publication_allowed": false,
    })))
}

/// Diagnose a legacy single-format request without granting publication.
pub(super) fn run_preflight_checks(args: &PublishArgs) -> Result<()> {
    if !args.dir.is_dir() {
        bail!("release directory `{}` does not exist", args.dir.display());
    }
    check_canonical_org(&args.repo, args.allow_non_zenlm_org)?;
    let eval_path = args
        .eval_report
        .clone()
        .unwrap_or_else(|| args.dir.join("eval_report.json"));
    check_eval_report(&eval_path).context(
        "paired verification required. Use --dry-run --profile FILE --paired-dir DIR and \
         --third-dir DIR when required. This check cannot publish",
    )
}

pub async fn run(args: PublishArgs) -> Result<()> {
    if args.paired_dir.is_some() || args.third_dir.is_some() {
        let review = paired::verify(&args)?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&review)?);
        } else {
            println!(
                "Verified {} formats locally. Zoo approval and signed Science reports unchecked. Upload disabled.",
                review["verified_formats"]
            );
        }
        return Ok(());
    }
    if let Some(inventory) = dry_run_inventory(&args)? {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&inventory)?);
        } else {
            println!(
                "Local inventory only. {} file digest(s) verified. Gates and paired approval unchecked. Upload disabled.",
                inventory["verified_files"]
            );
        }
        return Ok(());
    }
    run_preflight_checks(&args)
}
