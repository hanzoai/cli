//! Read only a bounded report and the native inspector's allowlisted conclusions.
use super::*;
use std::io::{Read, Write};

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let stat = path.symlink_metadata()?;
    if !stat.is_file() || stat.len() > LIMIT {
        bail!("expected a native summary file up to 8 MiB");
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        bail!("summary too large");
    }
    Ok(bytes)
}

pub(super) fn inspect(
    args: &ModelEvalArgs,
    path: &Path,
    target_label: String,
    bin: &Path,
) -> Result<()> {
    let digest = args
        .checkpoint_sha256
        .as_deref()
        .filter(|s| valid_digest(s))
        .context("independently measured checkpoint SHA-256 required")?;
    let started_at = Utc::now().to_rfc3339();
    let t0 = Instant::now();
    let bytes = read_regular(path)?;
    let summary_hash = sha256_hex(&bytes);
    let record: Value = serde_json::from_slice(&bytes).context("invalid suite report JSON")?;
    let family = record["profile_family"]
        .as_str()
        .filter(|v| {
            v.len() <= 128
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                && !v.is_empty()
        })
        .context("missing suite profile family")?;
    if record["canonical_base_sha256"] != digest
        || record["variant"] != args.variant
        || record["format"] != args.format
        || args.family.as_deref().is_some_and(|s| s != family)
    {
        bail!("suite report does not match the selected checkpoint, family, format or variant");
    }
    let output = Command::new(bin)
        .arg("inspect-suite")
        .arg(path)
        .args(["--checkpoint-sha256", digest])
        .output()
        .context("running the native gate inspector")?;
    let checked: Value = serde_json::from_slice(&output.stdout)
        .context("no native inspection result. Check the hanzo-gate version")?;
    if checked["summary_sha256"] != summary_hash
        || checked["scope"] != "saved_summary_only"
        || checked["checkpoint_matches_supplied"] != true
        || checked["public_release_allowed"] != false
        || checked["artifacts_rehashed"] != false
        || read_regular(path)? != bytes
    {
        bail!("could not bind native inspection to these exact report bytes");
    }
    let runner = checked["reported_runner_sha256"]
        .as_str()
        .filter(|s| valid_digest(s));
    let inspector = checked["inspector_sha256"]
        .as_str()
        .filter(|s| valid_digest(s));
    let inspected = output.status.success()
        && checked["status"] == "RECORDED_PASS"
        && checked["checksums_confirmed"] == true
        && checked["issues"] == json!([])
        && runner.is_some()
        && inspector.is_some()
        && runner == record["runner_sha256"].as_str();
    let scores = evidence::parse_gate_summary(&bytes, inspected);
    let report = seal_report(ModelEvalReport {
        schema: EVAL_REPORT_SCHEMA.into(),
        target: target_label,
        checkpoint_dir: None,
        format: args.format.clone(),
        variant: args.variant.clone(),
        gates_requested: args.gates.clone(),
        gates_passed: scores.passed,
        gates_total: REQUIRED_GATES_TOTAL,
        all_passed: scores.all_passed,
        propaganda_eval: PropagandaEvalSummary {
            enabled: true,
            prompt_count: scores.prompts_per_mode,
            thinking_off_items: scores.off,
            thinking_on_items: scores.on,
            passed: scores.neutrality,
        },
        gate_runner: "hanzo-gate".into(),
        exit_code: output.status.code().unwrap_or(-1),
        started_at,
        finished_at: Utc::now().to_rfc3339(),
        duration_ms: t0.elapsed().as_millis() as u64,
        // Never forward raw answers, private file names, stderr, or unrecognized JSON.
        raw_gate_output: Some(json!({
            "summary_sha256":summary_hash,"checkpoint_sha256":digest,
            "scope":"saved_summary_only","public_release_allowed":false,
            "gates_measured":scores.total,
            "artifacts_rehashed":false,"inspector_sha256":inspector,"reported_runner_sha256":runner,
        })),
        report_sha256: String::new(),
    })?;
    // Use a unique temporary file, and never replace the original evidence.
    let parent = args
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, &report)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&args.out)
        .context("choose an unused --out path for the inspection")?;
    if args.exec.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Saved suite for {family} · {} of {} required gates passed · publication not authorized · {}", report.gates_passed, REQUIRED_GATES_TOTAL, args.out.display());
    }
    if !report.all_passed {
        bail!("the saved report does not establish a complete single-format pass");
    }
    Ok(())
}
