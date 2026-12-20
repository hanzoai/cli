//! Merged product-tree, code-index, channels, and build command tests.

use crate::*;
use clap::{CommandFactory, FromArgMatches, Parser};

#[test]
fn the_merged_command_tree_is_valid() {
    Cli::command().debug_assert();
    commands::product::augment(Cli::command()).debug_assert();
}

#[test]
fn help_flag_is_preserved() {
    let err = Cli::try_parse_from(["hanzo", "--help"])
        .err()
        .expect("`--help` exits via a clap error");
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
}

#[test]
fn build_is_a_command_not_a_task() {
    let hand = Cli::command();
    let m = commands::product::augment(hand.clone())
        .try_get_matches_from([
            "hanzo",
            "build",
            "app",
            "-t",
            "ghcr.io/hanzoai/app:1.0.0",
            "--push",
        ])
        .expect("build parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Build(args)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected build")
    };
    assert_eq!(args.context, PathBuf::from("app"));
    assert_eq!(args.tags, ["ghcr.io/hanzoai/app:1.0.0"]);
    assert!(args.push);
}

#[test]
fn linked_ai_accounts_live_under_auth() {
    let merged = commands::product::augment(Cli::command());
    let auth = merged.find_subcommand("auth").expect("auth");
    let accounts = auth.find_subcommand("link").expect("auth link");
    for verb in ["list", "get", "rm", "route", "create", "devices", "usage"] {
        assert!(accounts.find_subcommand(verb).is_some(), "auth link {verb}");
    }
    let link = merged.find_subcommand("link").expect("link");
    assert!(link.find_subcommand("list").is_none());
    assert!(link.find_subcommand("route").is_none());
}

#[test]
fn a_generated_product_resolves_and_a_local_command_does_not() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());
    let m = merged
        .clone()
        .try_get_matches_from(["hanzo", "agent", "list"])
        .unwrap();
    assert!(commands::product::resolve(&hand, &m).is_some());

    let m = merged.try_get_matches_from(["hanzo", "version"]).unwrap();
    assert!(commands::product::resolve(&hand, &m).is_none());
}

#[test]
fn code_is_the_index_and_dev_is_the_session() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());
    for (argv, path) in [
        (["hanzo", "code", "search"].as_slice(), "/v1/code/search"),
        (["hanzo", "code", "index"].as_slice(), "/v1/code/index"),
        (["hanzo", "code", "context"].as_slice(), "/v1/code/context"),
        (["hanzo", "code", "file"].as_slice(), "/v1/code/file"),
        (["hanzo", "code", "tree"].as_slice(), "/v1/code/tree"),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        let Some(commands::product::Resolved::Leaf { op, .. }) =
            commands::product::resolve(&hand, &m)
        else {
            panic!("{argv:?} must resolve to a cloud operation")
        };
        assert_eq!(op.path, path, "{argv:?}");
    }
}

#[test]
fn channels_and_connect_and_global_flags_parse_cleanly() {
    assert!(Cli::try_parse_from(["hanzo", "channels"]).is_ok());
    assert!(Cli::try_parse_from(["hanzo", "channels", "--group", "Hanzo AI", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["hanzo", "connect", "x", "--open"]).is_ok());
    assert!(Cli::try_parse_from(["hanzo", "post", "list", "--status", "scheduled"]).is_ok());

    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());
    let m = merged
        .try_get_matches_from(["hanzo", "billing", "--config", "/tmp/x", "invoices", "list"])
        .expect("a global flag is valid before an absorbed subcommand");
    assert!(commands::product::resolve(&hand, &m).is_some());
}

#[test]
fn dev_serve_local_bot_and_sandbox_computer_parse_while_bot_absorbs_cloud_ops() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    let m = merged
        .clone()
        .try_get_matches_from(["hanzo", "dev", "--serve", "--port", "5173"])
        .expect("dev --serve parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Dev(args)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected dev")
    };
    assert!(args.remote.serve);
    assert_eq!(args.remote.port, 5173);

    let bot_sub = merged.find_subcommand("bot").expect("bot exists");
    for cloud_sub in ["members", "runs"] {
        assert!(bot_sub.find_subcommand(cloud_sub).is_some());
    }
    assert!(Cli::try_parse_from(["hanzo", "sandbox", "exec", "--", "uname", "-a"]).is_ok());
    assert!(Cli::try_parse_from(["hanzo", "sandbox", "computer", "http://127.0.0.1:5173"]).is_ok());
}

#[test]
fn local_mcp_commands_parse_while_absorbing_cloud_mcp_create() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    for argv in [
        ["hanzo", "mcp"].as_slice(),
        ["hanzo", "mcp", "--transport", "stdio"].as_slice(),
        ["hanzo", "mcp", "doctor", "--fix"].as_slice(),
        ["hanzo", "mcp", "install", "all", "--dry-run"].as_slice(),
        ["hanzo", "mcp", "pair"].as_slice(),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        assert!(
            commands::product::resolve(&hand, &m).is_none(),
            "{argv:?} should be local"
        );
        assert!(matches!(
            Cli::from_arg_matches(&m).unwrap().command,
            Some(Commands::Mcp { .. })
        ));
    }

    let cloud = merged
        .try_get_matches_from(["hanzo", "mcp", "create", "--method", "tools/list"])
        .expect("absorbed cloud `hanzo mcp create` must parse");
    let Some(commands::product::Resolved::Leaf { op, .. }) =
        commands::product::resolve(&hand, &cloud)
    else {
        panic!("`hanzo mcp create` must resolve to /v1/mcp")
    };
    assert_eq!(op.path, "/v1/mcp");
}

#[test]
fn local_eval_parses_offline_and_submit_flags_while_absorbing_cloud_eval_ops() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    let m = merged
        .clone()
        .try_get_matches_from(["hanzo", "eval", "zen7"])
        .expect("`hanzo eval zen7` parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Eval(args)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected local Eval")
    };
    assert_eq!(args.model.as_deref(), Some("zen7"));
    assert!(args.subcommand.is_none());
    assert!(!args.submit);
    assert!(!args.public);
    assert!(!args.share_raw);

    let m = merged
        .clone()
        .try_get_matches_from([
            "hanzo",
            "eval",
            "zen7",
            "--study",
            "zen7-sovereign-qualification",
            "--submit",
            "--public",
            "--share-raw",
        ])
        .expect("`hanzo eval` with study/submit/public/share-raw parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Eval(args)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected local Eval")
    };
    assert_eq!(args.study.as_deref(), Some("zen7-sovereign-qualification"));
    assert!(args.submit);
    assert!(args.public);
    assert!(args.share_raw);

    // --public and --share-raw require --submit
    assert!(merged
        .clone()
        .try_get_matches_from(["hanzo", "eval", "zen7", "--public"])
        .is_err());
    assert!(merged
        .clone()
        .try_get_matches_from(["hanzo", "eval", "zen7", "--share-raw"])
        .is_err());

    // In-process Hanzo Gen eval subcommands (`run`, `results`, `suites`, `inspect`, `bench`, `fhe-keygen`)
    // parse cleanly under `hanzo eval` without colliding with cloud `/v1/eval/*` ops or model IDs.
    let gen_run = merged
        .clone()
        .try_get_matches_from([
            "hanzo",
            "eval",
            "run",
            "--suite",
            "core",
            "--profile",
            "both",
            "--model",
            "zen7",
            "--share",
            "--json",
        ])
        .expect("`hanzo eval run` parses");
    assert!(commands::product::resolve(&hand, &gen_run).is_none());
    let Some(Commands::Eval(run_args)) = Cli::from_arg_matches(&gen_run).unwrap().command else {
        panic!("expected local Eval")
    };
    assert!(matches!(
        run_args.subcommand,
        Some(commands::eval::EvalSubcommand::Run { .. })
    ));

    let gen_results = merged
        .clone()
        .try_get_matches_from(["hanzo", "eval", "results", "--json"])
        .expect("`hanzo eval results` parses");
    assert!(commands::product::resolve(&hand, &gen_results).is_none());
    let Some(Commands::Eval(res_args)) = Cli::from_arg_matches(&gen_results).unwrap().command
    else {
        panic!("expected local Eval")
    };
    assert!(matches!(
        res_args.subcommand,
        Some(commands::eval::EvalSubcommand::Results { .. })
    ));

    // Legacy `freehand` and `harness` subcommands are removed (two bare words fall
    // through to flattened coding-session positionals with no subcommand match).
    assert!(merged.find_subcommand("freehand").is_none());
    assert!(merged.find_subcommand("harness").is_none());
    for argv in [
        ["hanzo", "freehand", "run"],
        ["hanzo", "harness", "inspect"],
    ] {
        if let Ok(m) = merged.clone().try_get_matches_from(argv) {
            assert!(
                commands::product::resolve(&hand, &m).is_none(),
                "{argv:?} must not resolve to a product op"
            );
            assert!(
                Cli::from_arg_matches(&m).unwrap().command.is_none(),
                "{argv:?} must not match any subcommand"
            );
        }
    }

    // Absorbed cloud `/v1/eval/*` subcommands remain reachable
    for (argv, expected) in [
        (
            ["hanzo", "eval", "datasets", "list"].as_slice(),
            "/v1/eval/datasets",
        ),
        (["hanzo", "eval", "traces"].as_slice(), "/v1/eval/traces"),
        (["hanzo", "eval", "metrics"].as_slice(), "/v1/eval/metrics"),
    ] {
        let cloud = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        let Some(commands::product::Resolved::Leaf { op, .. }) =
            commands::product::resolve(&hand, &cloud)
        else {
            panic!("{argv:?} must resolve to cloud eval op")
        };
        assert_eq!(op.path, expected, "{argv:?}");
    }
}

#[test]
fn rsi_wsp_autopilot_and_eval_run_hand_their_arguments_to_gen_untouched() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());
    let sha = "ab".repeat(32);
    let rsi = vec![
        "run",
        "--engine-url",
        "http://127.0.0.1:9",
        "--checkpoint-sha256",
        sha.as_str(),
        "--tasks",
        "t.json",
        "--run-max-cost-usd",
        "5",
        "--run-max-tokens",
        "9",
        "--run-max-wall-secs",
        "60",
        "--json",
    ];
    let eval = vec![
        "--suite",
        "core",
        "--engine-url",
        "http://127.0.0.1:9",
        "--checkpoint-sha256",
        sha.as_str(),
        "--max-steps",
        "5",
        "--run-max-cost-usd",
        "5",
        "--run-max-tokens",
        "9",
        "--run-max-wall-secs",
        "60",
    ];
    // What a person types after the command, and what Gen is handed: `hanzo eval run` takes `run`.
    let cases = [
        ("rsi", rsi.clone(), rsi),
        ("rsi", vec!["--help"], vec!["--help"]),
        (
            "wsp",
            vec!["inspect", "--patch", "p.json", "-h"],
            vec!["inspect", "--patch", "p.json", "-h"],
        ),
        (
            "autopilot",
            vec!["cache-key", "--help"],
            vec!["cache-key", "--help"],
        ),
        ("eval", [vec!["run"], eval.clone()].concat(), eval),
    ];
    for (verb, typed, handed) in cases {
        let mut argv = vec!["hanzo", verb];
        argv.extend(&typed);
        let m = merged
            .clone()
            .try_get_matches_from(&argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        assert!(commands::product::resolve(&hand, &m).is_none(), "{argv:?}");
        let got = match Cli::from_arg_matches(&m).unwrap().command {
            Some(Commands::Rsi(f) | Commands::Wsp(f) | Commands::Autopilot(f)) => f.args,
            Some(Commands::Eval(args)) => match args.subcommand {
                Some(commands::eval::EvalSubcommand::Run { args }) => args,
                other => panic!("{argv:?}: {other:?}"),
            },
            _ => panic!("{argv:?}: not a forwarded command"),
        };
        assert_eq!(got, handed, "{argv:?}");
    }
}

#[test]
fn eval_verify_and_register_reach_gen_unparsed() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());
    for (verb, typed) in [
        ("verify", vec!["receipt.json", "--offline", "--chain", "c.json", "--json"]),
        ("register", vec!["design.json", "--out", "design.lock.json"]),
    ] {
        let mut argv = vec!["hanzo", "eval", verb];
        argv.extend(&typed);
        let m = merged
            .clone()
            .try_get_matches_from(&argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        assert!(commands::product::resolve(&hand, &m).is_none(), "{argv:?}");
        let Some(Commands::Eval(args)) = Cli::from_arg_matches(&m).unwrap().command else {
            panic!("{argv:?}: expected local Eval")
        };
        match (verb, args.subcommand) {
            ("verify", Some(commands::eval::EvalSubcommand::Verify { args }))
            | ("register", Some(commands::eval::EvalSubcommand::Register { args })) => {
                assert_eq!(args, typed, "{argv:?}")
            }
            (_, other) => panic!("{argv:?}: {other:?}"),
        }
    }
}

#[test]
fn the_turn_limits_reach_a_coding_session() {
    let m = commands::product::augment(Cli::command())
        .try_get_matches_from([
            "hanzo",
            "dev",
            "--max-steps",
            "7",
            "--max-wall-secs",
            "60",
            "--max-cost-usd",
            "1.5",
            "--max-tokens",
            "9000",
        ])
        .expect("the turn limits parse under `hanzo dev`");
    let Some(Commands::Dev(args)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected Dev")
    };
    let l = args.limits;
    assert_eq!(
        (l.max_steps, l.max_wall_secs, l.max_cost_usd, l.max_tokens),
        (Some(7), Some(60), Some(1.5), Some(9000))
    );
}

#[test]
fn hanzo_inbox_and_devices_parse_cleanly_without_conflicts() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    for argv in [
        ["hanzo", "inbox"].as_slice(),
        ["hanzo", "inbox", "--json"].as_slice(),
        ["hanzo", "inbox", "list", "--json"].as_slice(),
        [
            "hanzo", "inbox", "approve", "apr_1", "--note", "ok", "--json",
        ]
        .as_slice(),
        [
            "hanzo", "inbox", "continue", "apr_1", "--note", "resume", "--json",
        ]
        .as_slice(),
        [
            "hanzo", "inbox", "deny", "apr_1", "--reason", "no", "--json",
        ]
        .as_slice(),
        [
            "hanzo",
            "inbox",
            "request",
            "--title",
            "Train Zen7",
            "--class",
            "cuda",
            "--device",
            "dev_dgx01",
            "--arch",
            "arm64",
            "--schedule",
            "2026-12-16T12:00:00Z",
            "--command",
            "python train.py",
            "--summary",
            "LoRA",
            "--priority",
            "high",
            "--json",
        ]
        .as_slice(),
        ["hanzo", "devices"].as_slice(),
        [
            "hanzo", "devices", "--class", "cuda", "--state", "online", "--json",
        ]
        .as_slice(),
        [
            "hanzo", "devices", "list", "--class", "metal", "--state", "offline", "--json",
        ]
        .as_slice(),
        ["hanzo", "devices", "accounts", "--json"].as_slice(),
        ["hanzo", "devices", "usage", "--json"].as_slice(),
        ["hanzo", "devices", "use", "dev_dgx01", "--json"].as_slice(),
        ["hanzo", "devices", "link", "--once"].as_slice(),
        ["hanzo", "devices", "revoke", "dev_dgx01"].as_slice(),
        [
            "hanzo",
            "devices",
            "accounts",
            "add",
            "--provider",
            "openai",
            "--label",
            "work",
        ]
        .as_slice(),
        ["hanzo", "devices", "accounts", "rm", "acct_1"].as_slice(),
        ["hanzo", "link", "status"].as_slice(),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        assert!(
            commands::product::resolve(&hand, &m).is_none(),
            "{argv:?} must resolve locally"
        );
    }

    // Absorbed generated `/v1/devices/{id}` op stays reachable under `hanzo devices get`.
    let absorbed = merged
        .try_get_matches_from(["hanzo", "devices", "get", "dev_dgx01"])
        .expect("absorbed `hanzo devices get` must parse");
    let Some(commands::product::Resolved::Leaf { op, .. }) =
        commands::product::resolve(&hand, &absorbed)
    else {
        panic!("`hanzo devices get` must resolve to /v1/devices/{{id}}");
    };
    assert_eq!(op.path, "/v1/devices/{id}");

    // Invalid enum values are rejected at parse time.
    assert!(Cli::try_parse_from(["hanzo", "devices", "--state", "unknown"]).is_err());
    assert!(
        Cli::try_parse_from(["hanzo", "inbox", "request", "--title", "Bad", "--class", "tpu"])
            .is_err()
    );
    assert!(Cli::try_parse_from([
        "hanzo",
        "inbox",
        "request",
        "--title",
        "Bad",
        "--class",
        "cuda",
        "--priority",
        "critical"
    ])
    .is_err());
}

#[test]
fn native_kms_and_release_parse_while_absorbing_cloud_kms_secrets() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    for argv in [
        [
            "hanzo",
            "kms",
            "sign",
            "artifact.AppImage",
            "--key",
            "desktop-updater",
            "--algorithm",
            "ed25519-minisign",
        ]
        .as_slice(),
        [
            "hanzo",
            "kms",
            "sign",
            "artifact.AppImage",
            "--ephemeral-dry-run",
        ]
        .as_slice(),
        [
            "hanzo",
            "kms",
            "verify",
            "artifact.AppImage",
            "--sig",
            "artifact.AppImage.sig",
            "--key",
            "desktop-updater",
            "--online",
        ]
        .as_slice(),
        ["hanzo", "kms", "keys", "public", "desktop-updater"].as_slice(),
        [
            "hanzo",
            "kms",
            "keys",
            "import",
            "--key",
            "desktop-updater",
            "--algorithm",
            "ed25519-minisign",
            "--from-stdin",
            "--allowed-caller",
            "repo:hanzoai/desktop:ref:refs/heads/main",
        ]
        .as_slice(),
        [
            "hanzo",
            "release",
            "pin-check",
            "--sha",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ]
        .as_slice(),
        [
            "hanzo",
            "release",
            "checksums",
            "dist",
            "--out",
            "SHA256SUMS",
        ]
        .as_slice(),
        [
            "hanzo",
            "release",
            "sign-updater",
            "a.AppImage",
            "--key",
            "desktop-updater",
            "--manifest",
            "latest.json",
        ]
        .as_slice(),
        ["hanzo", "release", "dry-run-sign", "a.AppImage"].as_slice(),
        [
            "hanzo",
            "release",
            "extract-pubkey",
            "src-tauri",
            "--out",
            "updater.pubkey",
        ]
        .as_slice(),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        assert!(
            commands::product::resolve(&hand, &m).is_none(),
            "{argv:?} must resolve locally"
        );
    }

    // Absorbed generated `/v1/kms/*` cloud operations remain reachable under `hanzo kms`.
    for (argv, expected_path) in [
        (["hanzo", "kms", "health"].as_slice(), "/v1/kms/health"),
        (["hanzo", "kms", "config"].as_slice(), "/v1/kms/config"),
        (
            ["hanzo", "kms", "secrets", "list"].as_slice(),
            "/v1/kms/secrets",
        ),
        (
            ["hanzo", "kms", "secrets", "get", "DB_URL"].as_slice(),
            "/v1/kms/secrets/{wildcard1}",
        ),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        let Some(commands::product::Resolved::Leaf { op, .. }) =
            commands::product::resolve(&hand, &m)
        else {
            panic!("{argv:?} must resolve to cloud KMS op");
        };
        assert_eq!(op.path, expected_path, "{argv:?}");
    }
}
