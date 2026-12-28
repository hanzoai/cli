use super::*;
use clap::Parser;

#[derive(Parser)]
struct Publish {
    #[command(flatten)]
    args: PublishArgs,
}

const COMMAND: &[&str] = &[
    "publish",
    "primary model",
    "--paired-dir",
    "paired model",
    "--repo",
    "zenlm/zen7-35b-a3b",
    "--variant",
    "flagship",
    "--format",
    "bf16",
    "--profile",
    "model profile.json",
];

fn parse(extra: &[&str]) -> Result<PublishArgs, clap::Error> {
    Publish::try_parse_from(COMMAND.iter().chain(extra).copied()).map(|c| c.args)
}

#[test]
fn no_unpaired_or_legacy_upload_modes() {
    assert!(Publish::try_parse_from([
        "publish",
        "primary",
        "--repo",
        "zenlm/zen7-35b-a3b",
        "--dry-run"
    ])
    .is_err());
    assert!(parse(&[]).is_err());
    let confirmation = ["--confirm-publish", "--zoo-model", "zen7-35b-a3b"];
    assert!(parse(&[&confirmation[..], &["--dry-run"]].concat()).is_err());
    assert!(parse(&[&confirmation[..], &["--direct-hf"]].concat()).is_err());
    assert!(parse(&[&confirmation[..], &["--eval-report", "eval_report.json"]].concat()).is_err());
    assert!(parse(&["--dry-run", "--master-dir", "bf16"]).is_err());
}

#[test]
fn publication_requires_exact_zoo_model_before_any_packager_call() {
    assert!(parse(&["--confirm-publish"]).is_err());
    for id in [
        "zen7",
        "ZEN7",
        "zen8-35b-a3b",
        "satori",
        "zenlm/zen7-35b-a3b",
        "zen7?include_private",
        "..",
        " ",
    ] {
        assert!(parse(&["--confirm-publish", "--zoo-model", id]).is_err());
    }
    let mut unbound = parse(&["--dry-run"]).unwrap();
    unbound.dry_run = false;
    unbound.confirm_publish = true;
    assert!(prepare(&mut unbound)
        .unwrap_err()
        .to_string()
        .contains("--zoo-model"));
}

#[test]
fn zen7_requires_master_and_every_serving_format() {
    for variant in ["flagship", "coder", "cyber", "mini"] {
        let other = if variant == "mini" { "gguf" } else { "nvfp4" };
        for set in [["bf16", other], ["bf16", "mlx"], [other, "mlx"]] {
            assert!(check_zen7_formats(variant, &set).is_err());
        }
        for set in [
            ["bf16", "mlx", other],
            ["mlx", other, "bf16"],
            [other, "bf16", "mlx"],
        ] {
            check_zen7_formats(variant, &set).unwrap();
        }
        assert!(check_zen7_formats(variant, &["mlx", other, other]).is_err());
    }
    assert!(check_zen7_formats("mini", &["bf16", "mlx", "nvfp4"]).is_err());
    assert!(check_zen7_formats("flagship", &["bf16", "mlx", "gguf"]).is_err());
}

#[test]
fn keep_designated_mlx_separate_from_retired_gguf_formats() {
    assert!(!incompatible_format("mlx-2bit", "mlx"));
    assert!(!incompatible_format("mlx_2bit", "mlx-2bit"));
    assert!(incompatible_format("mlx-2bit", "bf16"));
    assert!(incompatible_format("PQ2_0", "gguf"));
    assert!(incompatible_format("Q2_0", "gguf"));
    assert!(!incompatible_format("PTQ1_0", "gguf"));
}

#[test]
fn confirmation_never_reaches_local_verification() {
    let args = parse(&[
        "--confirm-publish",
        "--third-dir",
        "other format",
        "--zoo-model",
        "zen7-35b-a3b",
    ])
    .unwrap();
    let packager = Path::new("hanzo-packager");
    let cmd = stage_command(packager, &args, None);
    let preflight = cmd
        .get_args()
        .map(|v| v.to_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        preflight,
        [
            "hf-release",
            "stage-hf",
            "--repo",
            "zenlm/zen7-35b-a3b",
            "--dir",
            "primary model",
            "--paired-dir",
            "paired model",
            "--variant",
            "flagship",
            "--format",
            "bf16",
            "--profile",
            "model profile.json",
            "--third-dir",
            "other format",
            "--dry-run",
            "--skip-hf"
        ]
    );
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("review scope.toml");
    fs::File::create(&config).unwrap();
    let scope = ZooReview::resolve(&config, Some("hanzo")).unwrap();
    let release = stage_command(packager, &args, Some(&scope));
    let argv = release
        .get_args()
        .map(|v| v.to_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(&argv[..argv.len() - 9], &preflight[..preflight.len() - 2]);
    assert_eq!(
        &argv[argv.len() - 9..],
        &[
            "--zoo-model",
            "zen7-35b-a3b",
            "--zoo-cli",
            std::env::current_exe().unwrap().to_str().unwrap(),
            "--zoo-config",
            config.canonicalize().unwrap().to_str().unwrap(),
            "--zoo-org",
            "hanzo",
            "--confirm-publish"
        ]
    );
    for dry in [
        parse(&["--dry-run"]).unwrap(),
        parse(&["--dry-run", "--zoo-model", "zen7-35b-a3b"]).unwrap(),
    ] {
        assert!(!stage_command(packager, &dry, Some(&scope))
            .get_args()
            .any(|arg| arg == "--confirm-publish"
                || arg == "--third-dir"
                || arg.to_string_lossy().starts_with("--zoo-")));
    }
}

#[test]
fn release_scope_never_invents_an_identity_or_an_organization() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("chosen.toml");
    assert!(ZooReview::resolve(temp.path(), None).is_err());
    assert!(ZooReview::resolve(&config, None).is_err());
    fs::File::create(&config).unwrap();
    for invalid in ["", " ", "unselected org", "--as", "wrong\norg"] {
        assert!(ZooReview::resolve(&config, Some(invalid)).is_err());
    }
    let scope = ZooReview::resolve(&config, None).unwrap();
    let mut cmd = Command::new("hanzo-packager");
    scope.bind(&mut cmd);
    assert_eq!(cmd.get_args().count(), 4);
    assert!(cmd.get_args().all(|arg| arg != "--zoo-org"));
    assert_eq!(cmd.get_envs().count(), 0);
}

#[test]
fn rejects_reused_or_nested_release_directories() {
    let root = tempfile::tempdir().unwrap();
    let mut args = parse(&["--dry-run"]).unwrap();
    args.dir = root.path().to_owned();
    args.paired_dir = args.dir.join(".");
    assert!(prepare(&mut args)
        .unwrap_err()
        .to_string()
        .contains("disjoint"));
    args.paired_dir = args.dir.join("nested");
    fs::create_dir(&args.paired_dir).unwrap();
    assert!(prepare(&mut args)
        .unwrap_err()
        .to_string()
        .contains("disjoint"));
    let sibling = tempfile::tempdir().unwrap();
    args.paired_dir = sibling.path().to_owned();
    args.third_dir = Some(sibling.path().join("."));
    assert!(prepare(&mut args)
        .unwrap_err()
        .to_string()
        .contains("disjoint"));
}

#[test]
fn rejects_detached_checksums() {
    let primary = tempfile::tempdir().unwrap();
    let paired = tempfile::tempdir().unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut args = parse(&["--dry-run"]).unwrap();
    args.dir = primary.path().to_owned();
    args.paired_dir = paired.path().to_owned();
    args.profile = file.path().to_owned();
    args.checksums = Some(file.path().to_owned());
    assert!(prepare(&mut args)
        .unwrap_err()
        .to_string()
        .contains("--checksums"));
}

#[test]
fn explicit_public_profile_must_match_exact_sku() {
    // The public identity fields from the shared Zen 7 base destination.
    let policy = serde_json::json!({
        "schema_version":"hanzo-model-profile/v1", "family":"zen7", "publish_policy":"public_hf",
        "gate":{"core_gates":{"privacy_mode":"public"}},
        "packager":{"hf_repos":[{"repo_id":"zenlm/zen7-35b-a3b","variant":"base","format":"bf16"}]}
    });
    let args = parse(&["--dry-run"]).unwrap();
    assert_eq!(check_destination(&args, &policy).unwrap(), "zen7");
    let mut held = policy.clone();
    held["family"] = "zen8".into();
    held["packager"]["hf_repos"][0]["variant"] = "flagship".into();
    assert!(check_destination(&args, &held)
        .unwrap_err()
        .to_string()
        .contains("held"));
    for invalid in ["private_never_hf", "private_hold", "internal_staging", ""] {
        let mut private = policy.clone();
        private["publish_policy"] = invalid.into();
        assert!(check_destination(&args, &private).is_err());
    }
    for section in ["gate", "packager"] {
        for key in ["family", "name", "publish_policy", "receipt_visibility"] {
            let mut conflict = policy.clone();
            conflict[section][key] = "private_hold".into();
            assert!(check_destination(&args, &conflict).is_err());
        }
    }
    let mut private = policy.clone();
    private["gate"]["core_gates"]["privacy_mode"] = "private".into();
    assert!(check_destination(&args, &private).is_err());
    let mut wrong = args.clone();
    wrong.format = "mlx".into();
    assert!(check_destination(&wrong, &policy).is_err());
    let mut wrong = args.clone();
    wrong.variant = "coder".into();
    assert!(check_destination(&wrong, &policy).is_err());
    for repo in [
        "hanzoai/zen7-35b-a3b",
        "third-party/zen7-35b-a3b",
        "zenlm/qwen",
        "zenlm/zen7-mlx-2bit",
        "zenlm/zen7-PQ2_0",
        "zenlm/zen7-Q2_0",
        "zenlm/zen8",
        "zenlm/Zen-8-Mini",
        "zenlm/../other",
    ] {
        let mut other = args.clone();
        other.repo = repo.into();
        other.allow_non_zenlm_org = true;
        let mut profile = policy.clone();
        profile["packager"]["hf_repos"][0]["repo_id"] = repo.into();
        assert!(check_destination(&other, &profile).is_err());
    }
}

#[test]
fn refuses_non_packager_executable() {
    // Invoke this test runner's real help, without release arguments.
    let error = check_packager(&std::env::current_exe().unwrap(), true, true).unwrap_err();
    assert!(error.to_string().contains("Upgrade hanzo-packager"));
}

#[test]
fn dry_runs_cannot_report_a_zoo_decision_or_a_science_readback() {
    assert!(review_matches(false, None, None));
    for checked in [Some(false), Some(true)] {
        assert!(!review_matches(false, None, checked));
    }
    assert!(!review_matches(false, Some(""), None));
    let mut null = serde_json::Deserializer::from_str("null");
    assert!(present::<bool, _>(&mut null).is_err());
    let mut null = serde_json::Deserializer::from_str("null");
    assert!(present::<String, _>(&mut null).is_err());
}

#[test]
fn publication_rejects_incomplete_or_malformed_review_evidence() {
    let file_digest = digest(include_bytes!("publish.rs"));
    for unchecked in [None, Some(false)] {
        assert!(!review_matches(true, Some(&file_digest), unchecked));
    }
    assert!(!review_matches(true, None, Some(true)));
    for malformed in [
        String::new(),
        "0".repeat(64),
        file_digest[..63].to_owned(),
        file_digest.to_uppercase(),
        format!("sha256:{file_digest}"),
        "x".repeat(64),
    ] {
        assert!(!review_matches(true, Some(&malformed), Some(true)));
    }
}

#[test]
fn refusals_and_incomplete_commit_responses_cannot_be_receipts() {
    for raw in [
        r#"{"action":"stage-hf","status":"REFUSED_PRIVATE_NEVER_HF","uploaded":false}"#,
        r#"{"action":"stage-hf","status":"COMMIT_RETURNED_UNVERIFIED","uploaded":null}"#,
        r#"{"status":"PUBLISHED"}"#,
        r#"{}"#,
        "",
    ] {
        assert!(serde_json::from_str::<Receipt>(raw).is_err());
    }
}
