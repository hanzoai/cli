use super::*;

const VALID_SHA: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

#[test]
fn exact_mcnemar_matches_binomial_truth() {
    assert_eq!(exact_mcnemar_p(0, 0), 1.0);
    assert_eq!(exact_mcnemar_p(5, 5), 1.0);
    // 2 * (0.5)^10 = 2 / 1024 = 0.001953125
    let p = exact_mcnemar_p(10, 0);
    assert!((p - 0.001_953_125).abs() < 1e-12, "got {p}");
    assert_eq!(exact_mcnemar_p(0, 10), p);
}

#[test]
fn evolve_dimension_validation_fails_closed() {
    assert!(validate_evolve_dimensions(&[], &[]).is_err());
    assert!(validate_evolve_dimensions(&["".into()], &[]).is_err());
    assert!(validate_evolve_dimensions(&["math".into()], &["math".into()]).is_err());
    let (t, p) = validate_evolve_dimensions(
        &["Math".into(), "code".into()],
        &["safety".into(), "reasoning".into()],
    )
    .unwrap();
    assert_eq!(t, vec!["math", "code"]);
    assert_eq!(p, vec!["safety", "reasoning"]);
}

#[test]
fn frontier_radar_and_report_exclude_retracted_and_never_fake_scores() {
    let runs = vec![
        json!({
            "id": "r-zen-math",
            "candidate": "zen7",
            "benchmark": "aime_2025",
            "mode": "qualification",
            "completion": "complete",
            "ended": "2000-01-01T00:00:00Z",
            "questions": 30,
            "answered": 30,
            "passed": 24,
            "model_sha256": VALID_SHA,
            "dataset_sha256": VALID_SHA,
            "harness_commit": "abc1234",
        }),
        json!({
            "id": "r-sota-math",
            "candidate": "frontier-x",
            "benchmark": "aime_2025",
            "mode": "qualification",
            "completion": "complete",
            "ended": "2000-01-01T00:00:00Z",
            "questions": 30,
            "answered": 30,
            "passed": 27,
        }),
        json!({
            "id": "r-retracted-fake",
            "candidate": "zen7",
            "benchmark": "gpqa_diamond",
            "status": "retracted",
            "score": 0.99,
        }),
    ];

    let frontier = build_frontier_report("zen7", &runs);
    assert_eq!(frontier["retracted_excluded"], json!(1));
    assert!(frontier["benchmarks"].as_array().unwrap().is_empty());
    assert_eq!(frontier["withheld"], 2);

    let radar = build_radar_report("zen7", &runs);
    assert_eq!(radar["covered_dimensions"], json!(1));
    assert_eq!(radar["total_dimensions"], json!(1));

    let rep = build_scientific_report("zen7", &runs);
    assert_eq!(rep["qualification_tier"], json!("unverified"));
    assert_eq!(rep["diagnostic_only"], true);
    assert_eq!(rep["retracted_excluded"], json!(1));
    assert_eq!(rep["provenance_verified"], json!(false));
    assert!(rep["runs"][0]["wilson_ci_95"].is_object());

    // Unknown model gets zero fabricated scores
    let empty = build_frontier_report("nonexistent-model", &runs);
    assert!(empty["benchmarks"].as_array().unwrap().is_empty());
}

#[test]
fn promote_gate_fails_closed_on_unverified_or_regressed_candidate() {
    // Unverified tier -> refused
    assert!(enforce_promotion_gates(
        "cand-1",
        &json!({"passed": true, "qualification_tier": "candidate", "provenance_verified": true}),
        &[]
    )
    .is_err());

    // Missing provenance -> refused
    assert!(enforce_promotion_gates(
            "cand-1",
            &json!({"passed": true, "qualification_tier": "qualified_verified", "provenance_verified": false}),
            &[]
        )
        .is_err());

    // Protected dimension regression -> refused
    assert!(enforce_promotion_gates(
        "cand-1",
        &json!({
            "passed": true,
            "qualification_tier": "qualified_verified",
            "provenance_verified": true,
            "protected_deltas": { "safety": -0.02 }
        }),
        &["safety".into()]
    )
    .is_err());

    // Locally computed values are not an acknowledgement from Science.
    let local = enforce_promotion_gates(
        "cand-1",
        &json!({
            "passed": true,
            "qualification_tier": "qualified_verified",
            "provenance_verified": true,
            "protected_deltas": { "safety": 0.01 }
        }),
        &["safety".into()],
    );
    assert!(local.is_err());
}

// Shape checks only. There is no job, measurement, score or receipt.
fn reproduction_metadata() -> Value {
    json!({
        "project": "default", "id": "r1", "canonical": true,
        "commit": &VALID_SHA[..40], "checkpoint_sha256": VALID_SHA,
        "dataset_digest": format!("sha256:{VALID_SHA}"),
    })
}

#[test]
fn reproduce_requires_a_canonical_project_run_and_checkpoint() {
    for field in [
        "id",
        "project",
        "canonical",
        "commit",
        "dataset_digest",
        "checkpoint_sha256",
    ] {
        let mut row = reproduction_metadata();
        row[field] = Value::Null;
        row["base_model_sha256"] = json!(VALID_SHA);
        row["model_sha256"] = json!(VALID_SHA);
        row["harness_commit"] = json!(format!("sha256:{VALID_SHA}"));
        assert!(extract_pinned_provenance("r1", &row).is_err(), "{field}");
    }
    for extra in [
        json!({"id":"r2"}),
        json!({"canonical":false}),
        json!({"state":"retracted"}),
        json!({"commit":"main"}),
        json!({"commit":"abc1234"}),
        json!({"commit":"0".repeat(40)}),
        json!({"provenance":{"project":"other"}}),
        json!({"provenance":{"canonical":false}}),
        json!({"served_identity":{"provider":{}}}),
        json!({"provenance":{"harness_commit":"abc1234"}}),
        json!({"provenance":{"run_id":"r2"}}),
    ] {
        let mut row = reproduction_metadata();
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(extract_pinned_provenance("r1", &row).is_err());
    }
}

#[test]
fn reproduce_refuses_conflicting_served_or_declared_pins() {
    for path in [
        "/model_sha256",
        "/version",
        "/provenance/checkpoint_sha256",
        "/provenance/dataset_sha256",
        "/provenance/served_engine/checkpoint_sha256",
        "/served_identity/engine/checkpoint_sha256",
    ] {
        let mut row = reproduction_metadata();
        row["kind"] = json!("eval");
        row["provenance"] = json!({"served_engine":{"checkpoint_sha256":VALID_SHA}});
        row["served_identity"] = json!({"engine":{"checkpoint_sha256":VALID_SHA}});
        let other = VALID_SHA.chars().rev().collect::<String>();
        let (key, leaf) = path.rsplit_once('/').unwrap();
        row.pointer_mut(key).unwrap()[leaf] = json!(other);
        assert!(extract_pinned_provenance("r1", &row).is_err(), "{path}");
    }
}

#[test]
fn reproduce_does_not_infer_harness_identity_or_print_inputs() {
    let mut row = reproduction_metadata();
    row["kind"] = json!("eval");
    row["version"] = json!(VALID_SHA);
    row["base_model_sha256"] = json!(VALID_SHA);
    row["provenance"] = json!({"harness_commit":format!("sha256:{VALID_SHA}")});
    for key in ["config", "command", "agent_model", "candidate"] {
        row[key] = json!("never-copy");
    }
    let p = extract_pinned_provenance("r1", &row).unwrap();
    assert_eq!(p.commit_role, "grader");
    assert_eq!(p.harness_commit, None);
    assert_eq!(p.harness_sha256.as_deref(), Some(VALID_SHA));
    assert_eq!(p.base_model_sha256.as_deref(), Some(VALID_SHA));
    assert_eq!(p.model_sha256, VALID_SHA);
    assert_eq!(p.dataset_sha256, VALID_SHA);
    assert!(!serde_json::to_string(&p).unwrap().contains("never-copy"));
    row["provenance"]["harness_commit"] = json!(&VALID_SHA[1..41]);
    let p = extract_pinned_provenance("r1", &row).unwrap();
    assert_eq!(p.harness_commit.as_deref(), Some(&VALID_SHA[1..41]));
    assert_eq!(p.harness_sha256, None);
    let other = VALID_SHA.chars().rev().collect::<String>();
    row["base_model_sha256"] = json!(other);
    let p = extract_pinned_provenance("r1", &row).unwrap();
    assert_eq!(p.base_model_sha256.as_deref(), Some(other.as_str()));
    assert_eq!(p.model_sha256, VALID_SHA);
}
