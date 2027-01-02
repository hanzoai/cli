//! Merged product-tree (`hanzo cloud <product>` + canonical noun absorption),
//! science eval/artifacts, mcp/rsi/bot, machines, and cloud kms tests.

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
fn linked_ai_accounts_live_under_auth_and_git_ci_cd_are_flat_top_level() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());
    let auth = merged.find_subcommand("auth").expect("auth");
    let accounts = auth.find_subcommand("link").expect("auth link");
    for verb in ["list", "get", "rm", "route", "create", "devices", "usage"] {
        assert!(accounts.find_subcommand(verb).is_some(), "auth link {verb}");
    }

    // `factory` is Factory status, with NO nested `factory git` or `factory ci`.
    let factory = merged.find_subcommand("factory").expect("factory");
    assert!(
        factory.find_subcommand("git").is_none(),
        "factory git must be removed"
    );
    assert!(
        factory.find_subcommand("ci").is_none(),
        "factory ci must be removed"
    );
    for verb in ["status"] {
        assert!(factory.find_subcommand(verb).is_some(), "factory {verb}");
    }

    // Flat top-level `git`, `ci`, `cd` resolve cleanly to their backing product & local ops.
    for (argv, expected_path) in [
        (
            ["hanzo", "git", "repos", "list"].as_slice(),
            "/v1/git/repos",
        ),
        (
            ["hanzo", "git", "activity"].as_slice(),
            "/v1/git/activity",
        ),
        (
            ["hanzo", "cloud", "provider", "factory", "webhook"].as_slice(),
            "/v1/provider/factory/webhook",
        ),
        (
            ["hanzo", "cloud", "iam", "groups", "list"].as_slice(),
            "/v1/iam/groups",
        ),
        (
            ["hanzo", "cloud", "iam", "groups", "create", "--slug", "acme"].as_slice(),
            "/v1/iam/groups",
        ),
        (
            ["hanzo", "cloud", "iam", "groups", "get", "acme"].as_slice(),
            "/v1/iam/groups/{group}",
        ),
        (
            ["hanzo", "cloud", "iam", "groups", "billing-policy", "acme"].as_slice(),
            "/v1/iam/groups/{group}/billing-policy",
        ),
        (
            ["hanzo", "cloud", "iam", "groups", "orgs", "create", "acme"].as_slice(),
            "/v1/iam/groups/{group}/orgs",
        ),
        (
            ["hanzo", "cloud", "iam", "groups", "rm", "acme"].as_slice(),
            "/v1/iam/groups/{group}/orgs/{org}",
        ),
        (
            ["hanzo", "cloud", "billing", "groups", "set", "acme"].as_slice(),
            "/v1/billing/groups/{group}",
        ),
        (
            ["hanzo", "cloud", "billing", "groups", "summary", "acme"].as_slice(),
            "/v1/billing/groups/{group}/summary",
        ),
        (
            ["hanzo", "git", "repos", "pulls", "list", "cli"].as_slice(),
            "/v1/git/repos/{name}/pulls",
        ),
        (
            ["hanzo", "git", "repos", "pulls", "close", "cli", "4"].as_slice(),
            "/v1/git/repos/{name}/pulls/{number}/close",
        ),
        (
            ["hanzo", "git", "repos", "issues", "list", "cli"].as_slice(),
            "/v1/git/repos/{name}/issues",
        ),
        (
            ["hanzo", "git", "repos", "refs", "clear", "cli", "--ref", "feat/old"].as_slice(),
            "/v1/git/repos/{name}/refs",
        ),
        (["hanzo", "ci", "events", "get"].as_slice(), "/v1/ci/events"),
        (
            ["hanzo", "cd", "applications", "list"].as_slice(),
            "/v1/cd/applications",
        ),
        (["hanzo", "cd", "live"].as_slice(), "/v1/cd/live"),
        (
            ["hanzo", "cd", "clusters"].as_slice(),
            "/v1/cd/clusters",
        ),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        let Some(commands::product::Resolved::Leaf { op, .. }) =
            commands::product::resolve(&hand, &m)
        else {
            panic!("{argv:?} must resolve to generated op");
        };
        assert_eq!(op.path, expected_path, "{argv:?}");
    }

    // Ergonomic top-level `pr` and `issue` commands resolve locally without shadowing `git`.
    for argv in [
        ["hanzo", "git", "pulls", "list", "--state", "open"].as_slice(),
        ["hanzo", "git", "pulls", "get", "4", "--repo", "cli"].as_slice(),
        ["hanzo", "git", "pulls", "open", "--title", "Test"].as_slice(),
        ["hanzo", "git", "pulls", "update", "4", "--state", "closed"].as_slice(),
        ["hanzo", "git", "pulls", "close", "4"].as_slice(),
        ["hanzo", "git", "pulls", "reopen", "4"].as_slice(),
        ["hanzo", "git", "pulls", "merge", "4"].as_slice(),
        ["hanzo", "git", "pulls", "diff", "4"].as_slice(),
        ["hanzo", "git", "pulls", "comment", "4", "--body", "ok"].as_slice(),
        ["hanzo", "git", "pulls", "comments", "4"].as_slice(),
        ["hanzo", "git", "pulls", "review", "4", "--state", "approved"].as_slice(),
        ["hanzo", "git", "pulls", "reviews", "4"].as_slice(),
        ["hanzo", "git", "pulls", "ref", "delete", "feat/old"].as_slice(),
        ["hanzo", "git", "issues", "list", "--label", "bug"].as_slice(),
        ["hanzo", "git", "issues", "get", "1"].as_slice(),
        ["hanzo", "git", "issues", "open", "--title", "Bug"].as_slice(),
        ["hanzo", "git", "issues", "update", "1", "--state", "closed"].as_slice(),
        ["hanzo", "git", "issues", "close", "1"].as_slice(),
        ["hanzo", "git", "issues", "reopen", "1"].as_slice(),
        ["hanzo", "git", "issues", "comment", "1", "--body", "hi"].as_slice(),
        ["hanzo", "git", "issues", "comments", "1"].as_slice(),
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

    // `hanzo cd` parses the unified `/v1/cd` verbs.
    for argv in [
        ["hanzo", "cd", "status"].as_slice(),
        ["hanzo", "cd", "releases", "cloud"].as_slice(),
        [
            "hanzo",
            "cd",
            "deploy",
            "api",
            "--kind",
            "image",
            "--image",
            "ghcr.io/acme/api:v1",
        ]
        .as_slice(),
        ["hanzo", "cd", "applications", "list"].as_slice(),
    ] {
        merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
    }
}

#[test]
fn generated_cloud_products_resolve_under_cloud_and_absorbed_canonical_nouns() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    // Mounted under `cloud`, like every product no local command owns
    let m = merged
        .clone()
        .try_get_matches_from(["hanzo", "cloud", "agent", "list"])
        .unwrap();
    assert!(commands::product::resolve(&hand, &m).is_some());

    // Mounted under `hanzo cloud <product>`
    for (argv, expected_path) in [
        (
            ["hanzo", "cloud", "code", "search"].as_slice(),
            "/v1/code/search",
        ),
        (
            ["hanzo", "cloud", "code", "index"].as_slice(),
            "/v1/code/index",
        ),
        (
            ["hanzo", "cloud", "billing", "invoices", "list"].as_slice(),
            "/v1/billing/invoices",
        ),
        (
            ["hanzo", "cloud", "models", "list"].as_slice(),
            "/v1/models",
        ),
        (
            ["hanzo", "cloud", "kms", "health"].as_slice(),
            "/v1/kms/health",
        ),
        (
            ["hanzo", "cloud", "kms", "secrets", "list"].as_slice(),
            "/v1/kms/secrets",
        ),
        (
            ["hanzo", "cloud", "eval", "datasets", "list"].as_slice(),
            "/v1/eval/datasets",
        ),
    ] {
        let m = merged
            .clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| panic!("{argv:?} must parse: {e}"));
        let Some(commands::product::Resolved::Leaf { op, .. }) =
            commands::product::resolve(&hand, &m)
        else {
            panic!("{argv:?} must resolve to cloud product op")
        };
        assert_eq!(op.path, expected_path, "{argv:?}");
    }

    // Local hand-written commands resolve locally (None from product::resolve)
    let m = merged
        .clone()
        .try_get_matches_from([
            "hanzo",
            "cloud",
            "kms",
            "sign",
            "a.bin",
            "--ephemeral-dry-run",
        ])
        .expect("local cloud kms sign parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
}

#[test]
fn science_absorbs_eval_and_research_artifacts() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    let m = merged
        .clone()
        .try_get_matches_from(["hanzo", "science", "eval", "zen7"])
        .expect("`hanzo science eval zen7` parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Science(s)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected Science")
    };
    assert!(matches!(
        s.command,
        Some(commands::science::ScienceCommand::Eval(_))
    ));

    let m = merged
        .clone()
        .try_get_matches_from([
            "hanzo", "science", "eval", "run", "--suite", "core", "--json",
        ])
        .expect("`hanzo science eval run` parses");
    assert!(commands::product::resolve(&hand, &m).is_none());

    let m = merged
        .clone()
        .try_get_matches_from([
            "hanzo",
            "science",
            "eval",
            "wedge",
            "omniscience",
            "--suite",
            "s.jsonl",
            "--json",
        ])
        .expect("`hanzo science eval wedge` parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Science(s)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected Science")
    };
    assert!(matches!(s.command, Some(commands::science::ScienceCommand::Eval(_))));

    let m = merged
        .clone()
        .try_get_matches_from([
            "hanzo",
            "science",
            "wedge",
            "terminal-bench",
            "--suite",
            "tb.jsonl",
            "--concurrency",
            "2",
            "--json",
        ])
        .expect("`hanzo science wedge` parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Science(s)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected Science")
    };
    assert!(matches!(
        s.command,
        Some(commands::science::ScienceCommand::Wedge { .. })
    ));

    let m = merged
        .clone()
        .try_get_matches_from([
            "hanzo",
            "science",
            "artifacts",
            "get",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ])
        .expect("`hanzo science artifacts get` parses");
    assert!(commands::product::resolve(&hand, &m).is_none());
    let Some(Commands::Science(s)) = Cli::from_arg_matches(&m).unwrap().command else {
        panic!("expected Science")
    };
    assert!(matches!(
        s.command,
        Some(commands::science::ScienceCommand::Artifacts { .. })
    ));
}

#[test]
fn mcp_rsi_bot_inbox_prompt_are_top_level() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    for argv in [
        ["hanzo", "mcp"].as_slice(),
        ["hanzo", "mcp", "--transport", "stdio"].as_slice(),
        ["hanzo", "mcp", "doctor", "--fix"].as_slice(),
        ["hanzo", "mcp", "install", "all", "--dry-run"].as_slice(),
        ["hanzo", "autopilot", "schema"].as_slice(),
        ["hanzo", "gen", "fix the test"].as_slice(),
        ["hanzo", "harness", "exec", "--json", "hi"].as_slice(),
        ["hanzo", "rsi", "matrix", "--json"].as_slice(),
        ["hanzo", "bot", "status"].as_slice(),
        ["hanzo", "inbox", "list", "--json"].as_slice(),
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

    // The generated `/v1/mcp` operation is absorbed into `hanzo mcp`.
    let cloud = merged
        .try_get_matches_from(["hanzo", "mcp", "create", "--method", "tools/list"])
        .expect("`hanzo mcp create` parses");
    let Some(commands::product::Resolved::Leaf { op, .. }) =
        commands::product::resolve(&hand, &cloud)
    else {
        panic!("`hanzo mcp create` must resolve to /v1/mcp")
    };
    assert_eq!(op.path, "/v1/mcp");
}

#[test]
fn machines_gpus_vm_runner_and_link_are_top_level() {
    let hand = Cli::command();
    let merged = commands::product::augment(hand.clone());

    for argv in [
        [
            "hanzo", "machines", "--class", "cuda", "--state", "online", "--json",
        ]
        .as_slice(),
        ["hanzo", "machines", "accounts", "--json"].as_slice(),
        ["hanzo", "machines", "usage", "--json"].as_slice(),
        ["hanzo", "machines", "use", "mch_dgx01", "--json"].as_slice(),
        ["hanzo", "gpus", "--json"].as_slice(),
        ["hanzo", "link", "status"].as_slice(),
        ["hanzo", "link", "status", "--json"].as_slice(),
        ["hanzo", "link", "ls"].as_slice(),
        ["hanzo", "link", "ssh"].as_slice(),
        ["hanzo", "link", "git"].as_slice(),
        ["hanzo", "link", "3000"].as_slice(),
        ["hanzo", "vm", "status"].as_slice(),
        ["hanzo", "runners", "start"].as_slice(),
        ["hanzo", "cloud", "status", "--local"].as_slice(),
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

    for gone in [
        ["hanzo", "compute", "machines"].as_slice(),
        ["hanzo", "cloud", "machines"].as_slice(),
        ["hanzo", "devices"].as_slice(),
    ] {
        let m = merged.clone().try_get_matches_from(gone);
        assert!(
            !matches!(&m, Ok(m) if m.subcommand().is_some() && commands::product::resolve(&hand, m).is_none()),
            "{gone:?} must not reach a local command"
        );
    }

    // Absorbed generated `/v1/devices/clusters` resolves under `hanzo cloud compute`.
    let m = merged
        .try_get_matches_from(["hanzo", "cloud", "compute", "clusters", "list"])
        .expect("absorbed `hanzo cloud compute clusters list` parses");
    let Some(commands::product::Resolved::Leaf { op, .. }) = commands::product::resolve(&hand, &m)
    else {
        panic!("`hanzo cloud compute clusters list` must resolve to /v1/devices/clusters")
    };
    assert_eq!(op.path, "/v1/devices/clusters");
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
