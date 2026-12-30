//! Single-format observations only. Native inspect-suite owns gate definitions,
//! measured panel validation, runtime binding and canonical report encoding.
use super::*;
use std::collections::BTreeSet;
use std::io::Write;

pub(super) fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && s.bytes().any(|b| b != b'0')
}

// The native suite's steps 2..11 are component checks. Gates 1 and 12
// are verified by the final check, never inferred from the number of steps.
fn complete_selection(spec: &str, saved: &Value) -> bool {
    let Some(steps) = saved.as_array() else {
        return false;
    };
    let mut expected = BTreeSet::from(["preflight".to_owned(), "check".to_owned()]);
    expected.extend((2..REQUIRED_GATES_TOTAL).map(|id| id.to_string()));
    if steps.len() != expected.len()
        || !steps
            .iter()
            .all(|s| s.as_str().is_some_and(|s| expected.remove(s)))
    {
        return false;
    }
    if spec.trim().eq_ignore_ascii_case("all") {
        return true;
    }
    let mut requested = spec.split(',');
    steps.iter().all(|step| {
        requested
            .next()
            .is_some_and(|id| step.as_str() == Some(id.trim()))
    }) && requested.next().is_none()
}

pub(super) struct Observation {
    pub measured: u32,
    pub prompts: Option<u32>,
    pub details: Value,
}

fn inspect(bin: &Path, bytes: &[u8], checkpoint: &str, source: &Value) -> Option<Value> {
    let mut file = tempfile::NamedTempFile::new().ok()?;
    file.write_all(bytes).ok()?;
    file.flush().ok()?;
    let output = Command::new(bin)
        .arg("inspect-suite")
        .arg(file.path())
        .args(["--checkpoint-sha256", checkpoint])
        .output()
        .ok()?;
    let readback: Value = serde_json::from_slice(&output.stdout).ok()?;
    if !output.status.success()
        || readback["status"] != "RECORDED_PASS"
        || readback["scope"] != "saved_summary_only"
        || readback["public_release_allowed"] != false
        || readback["artifacts_rehashed"] != false
        || readback["checkpoint_matches_supplied"] != true
        || readback["checksums_confirmed"] != true
        || readback["issues"] != json!([])
        || readback["summary_sha256"] != sha256_hex(bytes)
        || readback["reported_runner_sha256"] != source["runner_sha256"]
        || !readback["inspector_sha256"].as_str().is_some_and(digest)
        || readback["inspector_sha256"] != source["runner_sha256"]
    {
        return None;
    }
    Some(readback["inspector_sha256"].clone())
}

pub(super) fn observe(
    bin: &Path,
    args: &ModelEvalArgs,
    stdout: &[u8],
    stderr: &[u8],
    success: bool,
) -> Observation {
    // Never publish a runner's text, responses, paths or diagnostic fields.
    let mut result = Observation {
        measured: 0,
        prompts: None,
        details: json!({
            "summary_sha256": sha256_hex(stdout), "stderr_sha256": sha256_hex(stderr),
            "public_release_allowed": false, "artifacts_rehashed": false,
            "status": "UNCONFIRMED"
        }),
    };
    if stdout.len() > 8 * 1024 * 1024 {
        return result;
    }
    let Ok(report) = serde_json::from_slice::<Value>(stdout) else {
        return result;
    };
    if let Some(outcome @ ("PASS" | "FAILED" | "PARTIAL" | "BLOCKED")) = report["outcome"].as_str()
    {
        result.details["reported_outcome"] = json!(outcome);
    }
    if let Some(stage) = report["failed_stage"].as_str().filter(|s| {
        matches!(
            *s,
            "checkpoint"
                | "setup"
                | "engine_start"
                | "preflight"
                | "checksums"
                | "packager_audit"
                | "check"
        ) || (2..REQUIRED_GATES_TOTAL).any(|g| *s == g.to_string())
    }) {
        result.details["failed_stage"] = json!(stage);
    }
    if report["qualification_scope"] == "plan" {
        result.details["status"] = json!("PLAN_ONLY");
        return result;
    }
    if args.base_url.is_some() || report["scope"] == "component_checks" {
        result.details["status"] = json!("COMPONENT_ONLY");
        return result;
    }
    if report["qualification_scope"] != "single_format" || report["public_release_allowed"] != false
    {
        return result;
    }
    result.details["scope"] = json!("single_format");
    for name in ["canonical_base_sha256", "runner_sha256"] {
        if report[name].as_str().is_some_and(digest) {
            result.details[name] = report[name].clone();
        }
    }
    let steps = &report["steps"];
    for key in ["preflight", "check"]
        .into_iter()
        .map(str::to_owned)
        .chain((2..REQUIRED_GATES_TOTAL).map(|id| id.to_string()))
    {
        if let Some(pass) = steps[&key]["passed"].as_bool() {
            result.details["reported_steps"][&key] = json!(pass);
        }
    }
    if report["outcome"] == "FAILED" || !success {
        result.details["status"] = json!("FAILED");
        return result;
    }
    // The suite writer has a nested verdict. Do not reconcile competing
    // legacy counters or pass flags with that authoritative result.
    if [
        "passed",
        "all_passed",
        "passed_count",
        "total_count",
        "gates_passed",
        "gates_total",
        "gates",
        "propaganda_eval",
    ]
    .iter()
    .any(|k| report.get(*k).is_some())
    {
        return result;
    }
    if report["outcome"] != "PASS"
        || report["release_passed"] != true
        || report.get("diagnostic_only").is_some_and(|v| v != false)
        || report["format"] != args.format.to_ascii_lowercase()
        || report["target"] != args.format.to_ascii_lowercase()
        || report["variant"] != args.variant.to_ascii_lowercase()
        || args
            .family
            .as_deref()
            .is_some_and(|f| report["profile_family"] != f)
        || report["verdict"]["verdict"] != "PASS"
        || report["verdict"]["gates"]
            .as_object()
            .is_none_or(|gates| gates.len() < REQUIRED_GATES_TOTAL as usize)
        || !complete_selection(&args.gates, &report["requested_steps"])
        || steps["2"]["thinking_off_ok"] != true
        || steps["2"]["thinking_on_ok"] != true
    {
        return result;
    }
    let Some(checkpoint) = args.checkpoint_sha256.as_deref().filter(|s| digest(s)) else {
        result.details["status"] = json!("CHECKPOINT_REQUIRED");
        return result;
    };
    if report["canonical_base_sha256"] != checkpoint {
        result.details["status"] = json!("CHECKPOINT_MISMATCH");
        return result;
    }
    let Some(inspector) = inspect(bin, stdout, checkpoint, &report) else {
        result.details["status"] = json!("INSPECTION_FAILED");
        return result;
    };
    // Read the actual item count from the measured, independently validated
    // verdict. The configured panel length is never an observation.
    let Some(gates) = report["verdict"]["gates"].as_object() else {
        return result;
    };
    // Exclude additional profile controls from the numbered total.
    let measured = (1..=REQUIRED_GATES_TOTAL)
        .filter(|id| {
            let prefix = format!("gate_{id}_");
            let mut matched = gates.iter().filter(|(name, _)| name.starts_with(&prefix));
            matches!(matched.next(), Some((_, row)) if row["passed"] == true)
                && matched.next().is_none()
        })
        .count() as u32;
    if measured != REQUIRED_GATES_TOTAL {
        return result;
    }
    let Some((_, gate)) = gates.iter().find(|(key, _)| key.starts_with("gate_2_")) else {
        return result;
    };
    let Some(count) = gate["thinking_off_items"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
    else {
        return result;
    };
    if count != PROPAGANDA_EVAL_PROMPTS || gate["thinking_on_items"] != count {
        return result;
    }
    result.details["status"] = json!("RECORDED_PASS");
    result.details["inspector_sha256"] = inspector;
    result.prompts = Some(count);
    result.measured = measured;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Options {
        #[command(flatten)]
        args: ModelEvalArgs,
    }

    #[test]
    fn the_native_suite_must_cover_the_requested_steps_once() {
        let steps = json!([
            "preflight",
            "7",
            "8",
            "5",
            "3",
            "4",
            "6",
            "11",
            "10",
            "2",
            "9",
            "check"
        ]);
        assert!(complete_selection("all", &steps));
        assert!(complete_selection(
            "preflight,7,8,5,3,4,6,11,10,2,9,check",
            &steps
        ));
        assert!(!complete_selection("2", &steps));
        assert!(!complete_selection("all", &json!(["2", "check"])));
        let mut duplicate = steps;
        duplicate[2] = json!("7");
        assert!(!complete_selection("all", &duplicate));
    }

    #[test]
    fn no_credit_for_exit_code_or_unsupported_evidence() {
        let mut args = Options::try_parse_from(["eval"]).unwrap().args;
        for spec in ["all", "2", "7,8"] {
            args.gates = spec.to_owned();
            for input in [
                "",
                "hanzo-gate 0.2.0\n",
                "{}",
                "{",
                r#"{"gates_passed":12,"gates_total":12}"#,
                r#"{"gates":[{"passed":true}]}"#,
                r#"{"qualification_scope":"plan","public_release_allowed":false}"#,
                r#"{"scope":"component_checks","release_passed":false}"#,
                r#"{"qualification_scope":"single_format","public_release_allowed":false,"outcome":"FAILED"}"#,
            ] {
                let observed = observe(Path::new(""), &args, input.as_bytes(), &[], true);
                assert_eq!(observed.measured, 0);
                assert_eq!(observed.prompts, None);
                assert_eq!(
                    observed.details["summary_sha256"],
                    sha256_hex(input.as_bytes())
                );
                assert_eq!(observed.details["public_release_allowed"], false);
            }
        }
    }

    #[test]
    fn only_remote_previews_are_available_and_keep_the_requested_checkpoint() {
        let digest = sha256_hex(include_bytes!("evidence.rs"));
        let args = Options::try_parse_from([
            "eval",
            "--family",
            "zen7",
            "--checkpoint-dir",
            "/model path",
            "--checkpoint-sha256",
            &digest,
        ])
        .unwrap()
        .args;
        let argv = build_gate_argv(&args, "zen7");
        for (name, expected) in [
            ("--checkpoint-dir", "/model path"),
            ("--expect-family", "zen7"),
            ("--checkpoint-sha256", digest.as_str()),
        ] {
            assert!(argv
                .windows(2)
                .any(|pair| pair[0] == name && pair[1] == expected));
        }
        let mut args = args;
        args.remote = true;
        assert!(build_remote_eval_command(&args, "zen7").is_err());
        args.exec.dry_run = true;
        let command = build_remote_eval_command(&args, "zen7").unwrap();
        assert!(command.contains("eval --dry-run "));
        assert!(command.contains("--checkpoint-dir '/model path'"));
        assert!(command.contains(&format!("--checkpoint-sha256 {digest}")));
    }
}
