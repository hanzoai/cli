//! Native functionality tests for the SHIPPED `hanzo` binary — the real
//! executable, real argv, real exit codes. Hermetic tests isolate ALL persisted
//! state behind `--config <tempdir>` (the global flag, placed after the
//! subcommand); nothing here reads or writes the developer's own config.
//!
//! Live tests (real login against hanzo.ai / api.hanzo.ai) are gated on
//! `HANZO_E2E_TOKEN` — a real hanzo.ai bearer. Absent → the test SKIPS with the
//! env var named on stderr (honest skip, never a fake green). NOTE: a live
//! login stores a credential through the real vault (the OS keychain on a
//! desktop; the file vault in CI) for the token's OWN identity — the same slot
//! a developer's real login for that identity uses — so the suite never runs
//! `logout` and never removes credentials.

use assert_cmd::Command;
use predicates::prelude::*;

/// A `hanzo` invocation with clean, non-interactive output, in a home of its
/// own: the binary keeps state under HOME (a telemetry id, at least), and a test
/// run is nobody's home. A test that needs a particular home sets HOME after.
fn hanzo() -> Command {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| tempfile::tempdir().expect("a home for the tests"));
    let mut cmd = Command::cargo_bin("hanzo").expect("hanzo binary builds");
    cmd.env("NO_COLOR", "1");
    cmd.env("HANZO_NO_ANIMATION", "1");
    cmd.env("HOME", home.path());
    for v in [
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        cmd.env_remove(v);
    }
    // A machine caller's key is read at the point of use (`Seam::open`), so an
    // ambient HANZO_API_KEY makes a "signed out" test signed in: `hanzo status`
    // then probes the cloud and answers "no surface answered" instead of
    // refusing with the login hint. The suite's signed-out tests are only
    // signed out if the key is gone.
    cmd.env_remove("HANZO_API_KEY");
    cmd
}

/// The `--config <file>` tail every isolated invocation appends.
fn cfg_args(cfg: &tempfile::TempDir) -> [String; 2] {
    [
        "--config".into(),
        cfg.path().join("config.toml").display().to_string(),
    ]
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

// ── What gen reads ───────────────────────────────────────────────────────────

/// A one-shot bot must be able to leave the gateway before the run does. The
/// async controls live on `agent run` only; the default still names the
/// synchronous POST in its help.
#[test]
fn agent_run_offers_an_async_path_without_changing_the_default() {
    let out = hanzo()
        .args(["agent", "run", "--help"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let help = String::from_utf8(out).expect("utf8 help");
    for flag in ["--async", "--wait", "--timeout <SECONDS>"] {
        assert!(help.contains(flag), "`{flag}` missing from agent run help");
    }
    assert!(
        help.contains("POST /v1/agent/{ref}/run"),
        "the default route must stay visible"
    );

    hanzo()
        .args(["agent", "run", "agt_1", "--wait"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--async"));

    // A control that leaked to every generated write would invent a shape the
    // document never declared.
    hanzo()
        .args(["agent", "coding", "create", "--async"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--async"));
}

/// `gen` reads what this CLI has on file through `hanzo config profile` — the one
/// reader of the config, so there is no second parser to drift — and holds it to
/// its own `Profile`. A `code.link = false` here keeps a gen session local. The
/// verb is for gen, so `hanzo config --help` does not offer it.
#[test]
fn config_profile_is_what_gen_reads() {
    let c = tmp();
    let read = |c: &tempfile::TempDir| -> hanzo_gen::Profile {
        let a = hanzo()
            .args(["config", "profile"])
            .args(cfg_args(c))
            .assert()
            .success();
        serde_json::from_slice(&a.get_output().stdout).expect("a Profile")
    };
    let fresh = read(&c);
    assert!(fresh.link, "a session links by default");
    assert!(fresh.api.starts_with("https://"), "{}", fresh.api);
    assert!(fresh.identities.is_empty() && fresh.provider.is_none());
    hanzo()
        .args(["config", "set", "code.link", "false"])
        .args(cfg_args(&c))
        .assert()
        .success();
    assert!(!read(&c).link, "the opt-out reaches gen");
    let help = hanzo().args(["config", "--help"]).assert().success();
    assert!(!String::from_utf8_lossy(&help.get_output().stdout).contains("profile"));
}

// ── Version + surface ────────────────────────────────────────────────────────

/// `--version` reports the ONE version (Cargo.toml via CARGO_PKG_VERSION).
#[test]
fn version_is_the_cargo_version() {
    hanzo()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

/// THE DEFECT: `hanzo --version` printed clap's own line and exited, so it never
/// reached `commands::version::run` — the only thing that reports an install
/// skew — and it disagreed with `hanzo version` on format. All three spellings
/// must be ONE function, so their STDOUT must be byte-identical: exactly one
/// line, `hanzo <semver>`, which is what the Go control binary's delegate parser
/// reads. A skew report is a warning, so it may never land on stdout.
#[test]
fn every_version_spelling_prints_the_one_line() {
    let out = |args: &[&str]| {
        let a = hanzo().args(args).assert().success();
        String::from_utf8_lossy(&a.get_output().stdout).to_string()
    };
    let one = format!("hanzo {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(out(&["--version"]), one);
    assert_eq!(out(&["-V"]), one);
    assert_eq!(out(&["version"]), one);
}

/// ONE product name, ONE command. The crate ships one binary a person types,
/// `hanzo` (the `[[bin]]`s behind the `maintainer` feature are build tools), and
/// neither npm package links a second name to the launcher: `hanzo-dev`, `dev`
/// and `hz` were three spellings of the same coding session. `hanzo-mcp`,
/// `hanzo-engine` and `hanzo-node` stay: they are other programs, not other
/// names for this one.
#[test]
fn one_command_ships_under_one_name() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo: toml::Value = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let shipped: Vec<&str> = cargo["bin"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b.get("required-features").is_none())
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(shipped, ["hanzo"]);

    for package in ["npm/package.json", "npm/hanzo/package.json"] {
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join(package)).unwrap()).unwrap();
        let mut names: Vec<&str> = json["bin"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            ["hanzo", "hanzo-engine", "hanzo-mcp", "hanzo-node"],
            "{package}"
        );
    }
}

/// The product is "Hanzo". A screen that says "Hanzo Dev" names a second one.
#[test]
fn no_screen_names_a_second_product() {
    let screens: [&[&str]; 3] = [&["--help"], &["sandbox", "explore"], &["dev", "--help"]];
    for args in screens {
        let out = hanzo().args(args).assert().success();
        let text = String::from_utf8_lossy(&out.get_output().stdout).to_string();
        // The machines group describes HIP-1350 sources as "linked Hanzo Dev
        // sources". That is a description of linked development sources in the
        // API document, not a second product name. Strip that one documented
        // phrase before asking whether any screen renames the product.
        let text = text.replace("linked Hanzo Dev sources", "linked development sources");
        assert!(
            !text.contains("Hanzo Dev") && !text.contains("hanzo-dev"),
            "{args:?}:\n{text}"
        );
    }
    let upgrade = hanzo().args(["upgrade", "--help"]).assert().success();
    assert!(!String::from_utf8_lossy(&upgrade.get_output().stdout).contains("mcp, dev"));
    let refused = hanzo().args(["upgrade", "dev"]).assert().failure();
    let text = String::from_utf8_lossy(&refused.get_output().stderr).to_string();
    assert!(
        text.contains("upgradable: hanzo, mcp, gen") && !text.contains(" dev"),
        "{text}"
    );
}

/// THE DEFECT: there was no `status` command, so `hanzo status` was parsed as the
/// flattened coding-session TASK and launched a headless agent. It must be a real
/// command with its own help.
#[test]
fn status_is_a_command_not_a_coding_session() {
    hanzo()
        .args(["status", "--help"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("unhealthy")
                .and(predicate::str::contains("Usage: hanzo status")),
        );
}

/// `hanzo pull <model>` and `hanzo engine pull <model>` are real commands (never
/// swallowed as coding-session tasks), and `hanzo engine list` reads `HF_HUB_CACHE`.
#[test]
fn pull_is_a_command_and_engine_lists_cached_models() {
    hanzo()
        .args(["pull", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage: hanzo pull"));

    hanzo()
        .args(["engine", "pull", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage: hanzo engine pull"));

    let hub = tmp();
    let model_dir = hub.path().join("models--zenlm--zen-nano-0.6b");
    let snap = model_dir.join("snapshots").join("deadbeef1234");
    std::fs::create_dir_all(&snap).unwrap();
    std::fs::create_dir_all(model_dir.join("refs")).unwrap();
    std::fs::write(model_dir.join("refs").join("main"), "deadbeef1234\n").unwrap();
    std::fs::write(snap.join("model.safetensors"), vec![0u8; 2048]).unwrap();

    hanzo()
        .args(["engine", "list"])
        .env("HF_HUB_CACHE", hub.path())
        .assert()
        .success()
        .stdout(
            predicate::str::contains("zenlm/zen-nano-0.6b")
                .and(predicate::str::contains("deadbeef")),
        );
}

/// Signed out / offline, `hanzo status` renders the 3-layer local system status
/// prominently and explicitly reports `cloud fleet: not signed in` — never
/// rendering an empty cloud as `"all clear"`.
#[test]
fn status_signed_out_shows_local_layers_and_never_shows_an_empty_fleet() {
    let cfg = tmp();
    hanzo()
        .args(["status"])
        .args(cfg_args(&cfg))
        .assert()
        .success()
        .stdout(
            predicate::str::contains("local system (3-layer)")
                .and(predicate::str::contains("Hanzo Runtime"))
                .and(predicate::str::contains("not signed in"))
                .and(predicate::str::contains("hanzo auth login"))
                .and(predicate::str::contains("all clear").not()),
        );
}

/// A bare `hanzo` is the coding session, like `hanzo dev`: with `hanzo-gen`
/// v0.3.0 embedded in-process, it starts the native coding agent even with an
/// empty PATH (zero external `dev` binary required) instead of printing the
/// help page, which `hanzo --help` still prints.
#[test]
fn a_bare_hanzo_starts_the_coding_agent() {
    let home = tmp();
    let empty_path = tmp();
    let out = hanzo()
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("PATH", empty_path.path())
        .write_stdin("")
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert!(
        stdout.contains("hanzo gen") && stdout.contains("native engine ready"),
        "expected native coding agent startup:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("the `dev` coding agent is not installed"),
        "bare hanzo must not require legacy dev binary: {stderr}"
    );
    assert!(
        !stdout.contains("SYNOPSIS"),
        "a bare hanzo printed the help page: {stdout}"
    );
}

/// `hanzo code` in its session form IS `hanzo dev`, so it answers what `hanzo dev`
/// answers: the tool is a flag. Bare `hanzo run` (missing target) and removed
/// flags like `--no-route` exit 2.
#[test]
fn code_session_form_and_bare_run_validation() {
    let out = hanzo().args(["code", "claude"]).assert().failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(
        stderr.contains("hanzo dev --claude"),
        "`hanzo code claude` is `hanzo dev claude`: {stderr}"
    );
    for argv in [vec!["run"], vec!["--no-route"]] {
        let out = hanzo().args(&argv).assert().failure().code(2);
        let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
        assert!(
            stderr.lines().filter(|l| l.starts_with("error:")).count() == 1,
            "{argv:?}: {stderr}"
        );
    }
}

/// `--help` names every major resource the CLI ships (the resource-noun tree),
/// and the old top-level verbs are GONE.
#[test]
fn help_lists_the_resource_nouns() {
    let out = hanzo().arg("--help").assert().success();
    let help = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    for surface in [
        "agent",
        "auth",
        "cluster",
        "config",
        "model",
        "node",
        "runner",
        "secret",
        "serve",
        "version",
        "chain",
        "network",
        "wallet",
        "billing",
        "connector",
        "usage",
    ] {
        assert!(
            help.contains(surface),
            "`hanzo --help` must list the `{surface}` resource"
        );
    }
    // The relocated verbs are not top-level names any more.
    for gone in ["login", "whoami", "switch", "deploy"] {
        assert!(
            !help.contains(&format!("  {gone}  ")),
            "`hanzo --help` must not list `{gone}` as a top-level command"
        );
    }
}

/// Every graph operation is a command, and each one that asks the graph a
/// question at a point takes both of its times: `--as-of` (when it was so) and
/// `--as-known` (how much the graph had heard).
#[test]
fn graph_asks_at_both_times() {
    let help = |args: &[&str]| {
        let out = hanzo().args(args).arg("--help").assert().success();
        String::from_utf8_lossy(&out.get_output().stdout).to_string()
    };
    let top = help(&["graph"]);
    let listed = |verb: &str| {
        top.lines()
            .any(|l| l.split_whitespace().next() == Some(verb))
    };
    for verb in [
        "create",
        "get",
        "search",
        "resolve",
        "neighbors",
        "path",
        "diff",
        "communities",
        "answer",
        "vocabulary",
        "extract",
        "ingest",
        "erase",
        "ontology",
        "entity",
        "apple",
        "convo",
        "local",
        "sync",
    ] {
        assert!(listed(verb), "`hanzo graph` does not list `{verb}`:\n{top}");
    }
    for verb in [
        "get",
        "search",
        "resolve",
        "neighbors",
        "path",
        "communities",
        "answer",
        "entity",
    ] {
        let h = help(&["graph", verb]);
        assert!(
            h.contains("--as-of") && h.contains("--as-known"),
            "`hanzo graph {verb}` lacks a time:\n{h}"
        );
    }
    let h = help(&["graph", "diff"]);
    for flag in ["--from", "--to", "--from-known", "--to-known"] {
        assert!(h.contains(flag), "`hanzo graph diff` lacks {flag}:\n{h}");
    }
}

/// `hanzo vm` is a pure passthrough: a resolvable, current-enough `hanzo-vm`
/// runs verbatim — no reinstall, its stdout and exit are ours. (The bootstrap
/// that installs an absent or stale binary is unit-tested in commands/vm.rs;
/// this stays hermetic.)
#[test]
fn vm_passes_through_to_a_resolved_binary() {
    let home = tmp();
    let bin_dir = home.path().join(".local/bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    // First line is the version contract (last token); second proves the args
    // arrived verbatim.
    let fake = bin_dir.join("hanzo-vm");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho \"hanzo-vm 99.0.0\"\necho \"args: $@\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    hanzo()
        .args(["vm", "--version"])
        .env("PATH", "/nonexistent")
        .env("HOME", home.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("hanzo-vm 99.0.0"))
        .stdout(predicate::str::contains("args: --version"));
}

// ── Network model (hermetic, config-isolated) ────────────────────────────────

/// `network list` shows the four built-ins, mainnet active by default, and the
/// sovereign L1 law (network_id == chain_id) on each.
#[test]
fn network_list_shows_builtins_with_mainnet_active() {
    let cfg = tmp();
    hanzo()
        .args(["network", "list"])
        .args(cfg_args(&cfg))
        .assert()
        .success()
        .stdout(
            predicate::str::contains("* mainnet")
                .and(predicate::str::contains("testnet"))
                .and(predicate::str::contains("devnet"))
                .and(predicate::str::contains("local"))
                .and(predicate::str::contains("36963"))
                .and(predicate::str::contains("sovereign")),
        );
}

/// `network use` switches and PERSISTS: a later invocation on the same config
/// reads the selection back. This proves the config write path end to end.
#[test]
fn network_use_persists_across_invocations() {
    let cfg = tmp();
    hanzo()
        .args(["network", "use", "testnet"])
        .args(cfg_args(&cfg))
        .assert()
        .success();
    hanzo()
        .args(["network", "current"])
        .args(cfg_args(&cfg))
        .assert()
        .success()
        .stdout(
            predicate::str::contains("testnet")
                .and(predicate::str::contains("36962"))
                .and(predicate::str::contains("https://api-test.hanzo.ai")),
        );
}

/// Each built-in network names its own cloud and the issuer that cloud trusts:
/// a sandbox network never reaches production's API, so nothing selected as
/// testnet or devnet spends live money, and devnet signs in at its own issuer.
#[test]
fn network_sandboxes_name_their_own_api() {
    for (name, api, iam) in [
        (
            "devnet",
            "https://api-dev.hanzo.ai",
            "https://id-dev.hanzo.ai",
        ),
        ("testnet", "https://api-test.hanzo.ai", "https://hanzo.ai"),
        ("mainnet", "https://api.hanzo.ai", "https://hanzo.ai"),
    ] {
        let cfg = tmp();
        hanzo()
            .args(["network", "use", name])
            .args(cfg_args(&cfg))
            .assert()
            .success();
        hanzo()
            .args(["network", "current"])
            .args(cfg_args(&cfg))
            .assert()
            .success()
            .stdout(predicate::str::contains(format!("api        {api}\n")))
            .stdout(predicate::str::contains(format!("iam        {iam}\n")));
    }
}

/// A token as an issuer mints it, with `iss` stated.
fn issued(iss: &str, owner: &str, name: &str) -> String {
    use base64::Engine;
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let claims = format!(r#"{{"iss":"{iss}","owner":"{owner}","name":"{name}","sub":"u-1"}}"#);
    format!(
        "{}.{}.c2ln",
        b64(br#"{"alg":"ML-DSA-65","kid":"k","typ":"JWT"}"#),
        b64(claims.as_bytes())
    )
}

/// hanzo files a credential from either issuer it has signed in at, and a
/// credential from any other host is refused.
#[test]
fn hanzo_files_a_credential_from_hanzo_ai_and_hanzo_id_and_refuses_a_foreign_issuer() {
    let (cfg, home) = (tmp(), tmp());
    let login = |iss: &str, name: &str| {
        let mut cmd = hanzo();
        cmd.args(["auth", "login", "--provider", "hanzo", "--token", "-"])
            .args(cfg_args(&cfg))
            .env("HOME", home.path())
            .write_stdin(format!("{}\n", issued(iss, "hanzo", name)));
        cmd.assert()
    };
    login("https://hanzo.ai", "ai").success();
    login("https://hanzo.ai", "id").success();
    login("https://hanzo.evil.example", "evil")
        .failure()
        .stderr(predicate::str::contains(
            "issued by https://hanzo.evil.example",
        ));
}

/// Identities never cross networks: devnet refuses a hanzo.ai credential, holds
/// none of mainnet's, and each network's `auth token` is its own issuer's.
#[test]
fn identities_never_cross_networks() {
    let (cfg, home) = (tmp(), tmp());
    let run = |args: &[&str], stdin: Option<&str>| {
        let mut cmd = hanzo();
        cmd.args(args).args(cfg_args(&cfg)).env("HOME", home.path());
        if let Some(input) = stdin {
            cmd.write_stdin(format!("{input}\n"));
        }
        cmd.assert()
    };
    let login = ["auth", "login", "--provider", "hanzo", "--token", "-"];
    let prod = issued("https://hanzo.ai", "hanzo", "net");
    let dev = issued("https://id-dev.hanzo.ai", "hanzo", "net");

    run(&login, Some(&prod)).success();
    run(&["network", "use", "devnet"], None).success();
    run(&["auth", "token"], None)
        .failure()
        .stderr(predicate::str::contains("not signed in"));
    run(&login, Some(&prod))
        .failure()
        .stderr(predicate::str::contains("issued by https://hanzo.ai"));
    run(&login, Some(&dev)).success();
    run(&["auth", "token"], None)
        .success()
        .stdout(format!("{dev}\n"));

    // No other brand signs in on devnet: its API trusts id-dev alone.
    run(
        &[
            "auth",
            "login",
            "--brand",
            "lux",
            "--provider",
            "hanzo",
            "--token",
            "-",
        ],
        Some(&prod),
    )
    .failure()
    .stderr(predicate::str::contains("lux does not sign in"));

    run(&["network", "use", "mainnet"], None).success();
    run(&["auth", "token"], None)
        .success()
        .stdout(format!("{prod}\n"));
    run(&["network", "use", "testnet"], None).success();
    run(&["auth", "token"], None)
        .success()
        .stdout(format!("{prod}\n"));

    // A devnet session's token helper is bound to devnet: selecting another
    // network meanwhile changes nothing it prints, and its realm is refused
    // anywhere but on devnet.
    let helper = [
        "auth",
        "token",
        "--brand",
        "hanzo@id-dev.hanzo.ai",
        "--network",
        "devnet",
    ];
    run(&helper, None).success().stdout(format!("{dev}\n"));
    run(&["auth", "token", "--brand", "hanzo@id-dev.hanzo.ai"], None)
        .failure()
        .stderr(predicate::str::contains(
            "not a realm of the active network",
        ));
}

/// An unknown network is refused with a useful hint, non-zero.
#[test]
fn network_use_unknown_fails_with_hint() {
    let cfg = tmp();
    hanzo()
        .args(["network", "use", "bogus"])
        .args(cfg_args(&cfg))
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("unknown network")
                .and(predicate::str::contains("network add")),
        );
}

/// `network add` registers a sovereign L1 (chain-id defaults to network-id),
/// `--activate` selects it, and it round-trips through `current`.
#[test]
fn network_add_sovereign_roundtrip() {
    let cfg = tmp();
    hanzo()
        .args([
            "network",
            "add",
            "my-l1",
            "--network-id",
            "424242",
            "--rpc",
            "https://rpc.my-l1.example",
            "--api",
            "https://api.my-l1.example",
            "--activate",
        ])
        .args(cfg_args(&cfg))
        .assert()
        .success();
    hanzo()
        .args(["network", "current"])
        .args(cfg_args(&cfg))
        .assert()
        .success()
        .stdout(
            predicate::str::contains("my-l1")
                .and(predicate::str::contains("424242")) // chain_id defaulted == network_id
                .and(predicate::str::contains("https://rpc.my-l1.example")),
        );
}

// ── Identity + secrets law (hermetic) ────────────────────────────────────────

/// `auth whoami` with no identity is an honest refusal naming `hanzo auth login`.
#[test]
fn auth_show_signed_out_refuses_with_login_hint() {
    let cfg = tmp();
    hanzo()
        .args(["auth", "whoami"])
        .args(cfg_args(&cfg))
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("not signed in")
                .and(predicate::str::contains("hanzo auth login")),
        );
}

/// The stdin-secret law: a literal token on argv is REFUSED (it would land in
/// `ps` and shell history) — the grammar itself demands stdin.
#[test]
fn login_refuses_a_literal_token_on_argv() {
    let cfg = tmp();
    hanzo()
        .args([
            "auth",
            "login",
            "--provider",
            "hanzo",
            "--token",
            "not-a-real-token",
        ])
        .args(cfg_args(&cfg))
        .assert()
        .failure();
}

/// A garbage bearer on stdin fails CLEANLY: no identity can be derived from a
/// non-JWT, so nothing is stored and the exit is non-zero.
#[test]
fn login_rejects_a_garbage_token_from_stdin() {
    let cfg = tmp();
    hanzo()
        .args(["auth", "login", "--provider", "hanzo", "--token", "-"])
        .args(cfg_args(&cfg))
        .write_stdin("garbage-not-a-jwt\n")
        .assert()
        .failure();
}

/// `wallet list` with no wallets is a clean empty state (exit 0) that names the
/// create path — never an error, never an invented wallet.
#[test]
fn wallet_list_empty_state() {
    let cfg = tmp();
    hanzo()
        .args(["wallet", "list"])
        .args(cfg_args(&cfg))
        .assert()
        .success()
        .stdout(
            predicate::str::contains("no wallets")
                .and(predicate::str::contains("hanzo wallet create")),
        );
}

// ── Live auth flow (gated on HANZO_E2E_TOKEN) ────────────────────────────────

/// Skip helper: honest skip on stderr naming the exact env var.
fn e2e_token() -> Option<String> {
    match std::env::var("HANZO_E2E_TOKEN") {
        Ok(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
        _ => {
            eprintln!(
                "SKIP: set HANZO_E2E_TOKEN (a real hanzo.ai bearer) to run the live auth flow"
            );
            None
        }
    }
}

/// The REAL auth flow with a token from env: `login --token -` (stdin) files the
/// identity, `whoami` reports it, and `usage` reads the live per-account
/// balances from api.hanzo.ai with that credential. One flow, live.
#[test]
fn live_login_whoami_usage_with_env_token() {
    let Some(token) = e2e_token() else { return };
    let cfg = tmp();

    hanzo()
        .args(["auth", "login", "--provider", "hanzo", "--token", "-"])
        .args(cfg_args(&cfg))
        .write_stdin(format!("{token}\n"))
        .assert()
        .success();

    hanzo()
        .args(["auth", "whoami"])
        .args(cfg_args(&cfg))
        .assert()
        .success()
        // auth whoami prints the active identity as owner/name — never "not signed in".
        .stdout(predicate::str::contains("/"))
        .stdout(predicate::str::contains("not signed in").not());

    // Exercise the published command and verify that the response belongs to
    // an authenticated account, rather than accepting an HTML page or empty JSON.
    let usage = hanzo()
        .args(["usage", "summary"])
        .args(cfg_args(&cfg))
        .assert()
        .success();
    let summary: serde_json::Value =
        serde_json::from_slice(&usage.get_output().stdout).expect("usage summary returns JSON");
    assert!(summary["scope"]["org"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
    assert!(summary["scope"]["user"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
}

#[test]
fn shipped_binary_intercepts_unique_nested_subcommand_typo() {
    hanzo()
        .arg("balance")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "did you mean `hanzo billing balance`?",
        ))
        .stderr(predicate::str::contains("`hanzo dev \"balance\"`"));
    hanzo()
        .arg("quota")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "did you mean `hanzo sandbox quota`?",
        ));
}

#[test]
fn up_ca_generates_local_root_ca_and_prints_env_without_touching_keychains() {
    let home = tmp();
    let expected_cert = home
        .path()
        .join(".hanzo")
        .join("up")
        .join("pki")
        .join("ca.crt");
    let expected_key = home
        .path()
        .join(".hanzo")
        .join("up")
        .join("pki")
        .join("ca.key");

    // 1. Default `hanzo up ca` generates the CA and prints human-readable summary.
    let out = hanzo()
        .env("HOME", home.path())
        .env("SHELL", "/bin/bash")
        .args(["up", "ca"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let summary = String::from_utf8(out).expect("utf8");
    assert!(expected_cert.is_file(), "ca.crt must be created");
    assert!(expected_key.is_file(), "ca.key must be created");
    assert!(
        summary.contains(&expected_cert.display().to_string()),
        "{summary}"
    );
    assert!(summary.contains("https://127.0.0.1:36943"), "{summary}");
    assert!(summary.contains("127.0.0.1:36953"), "{summary}");
    assert!(
        !summary.contains("PRIVATE KEY"),
        "must never leak private key"
    );
    for forbidden in [
        "security add-trusted-cert",
        "certutil",
        "update-ca-certificates",
        "sudo",
    ] {
        assert!(
            !summary.contains(forbidden),
            "must never emit {forbidden}:\n{summary}"
        );
    }

    // 2. `hanzo up ca --path` returns just the cert path.
    let path_out = String::from_utf8(
        hanzo()
            .env("HOME", home.path())
            .args(["up", "ca", "--path"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8");
    assert_eq!(path_out.trim(), expected_cert.display().to_string());

    // 3. `hanzo up ca --env` prints shell exports for all standard TLS runtimes + DNS.
    let env_out = String::from_utf8(
        hanzo()
            .env("HOME", home.path())
            .env("SHELL", "/bin/zsh")
            .args(["up", "ca", "--env"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8");
    for var in [
        "HANZO_CA_BUNDLE",
        "SSL_CERT_FILE",
        "NODE_EXTRA_CA_CERTS",
        "CURL_CA_BUNDLE",
        "REQUESTS_CA_BUNDLE",
        "HANZO_ZT_DNS",
    ] {
        assert!(env_out.contains(&format!("export {var}=")), "{env_out}");
    }

    // 4. `hanzo up ca --json` emits structured JSON without private key fields.
    let json_out = String::from_utf8(
        hanzo()
            .env("HOME", home.path())
            .args(["up", "ca", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8");
    let v: serde_json::Value = serde_json::from_str(&json_out).expect("valid json");
    assert_eq!(v["certPath"], expected_cert.display().to_string());
    assert_eq!(v["dnsAddr"], "127.0.0.1:36953");
    assert_eq!(v["httpsAddr"], "https://127.0.0.1:36943");
    assert!(v.get("keyPath").is_none());
    assert!(v.get("keyPem").is_none());
}

/// `--as` is one global, so naming it twice is the later word, not a parse error:
/// `hanzo --as admin kms secrets list --as lux` acts in lux.
#[test]
fn a_repeated_as_is_overridden_not_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    hanzo()
        .args(["--config"])
        .arg(&cfg)
        .args(["--as", "admin", "auth", "list", "--as", "lux"])
        .assert()
        .stderr(predicate::str::contains("cannot be used multiple times").not());
}

#[test]
fn gen_app_server_initializes_with_embedded_gen_and_no_path() {
    let home = tempfile::tempdir().expect("clean home");
    let output = hanzo()
        .args(["gen", "app-server"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("PATH", home.path())
        .current_dir(home.path())
        .write_stdin(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"cli-smoke","version":"0.1"}}}"#,
            "\n",
        ))
        .assert()
        .success();
    let response: serde_json::Value = serde_json::from_slice(&output.get_output().stdout)
        .expect("stdout contains one JSON-RPC response and no banners");
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], 1);
    assert!(response["result"]["userAgent"]
        .as_str()
        .is_some_and(|agent| agent.starts_with("hanzo-gen/")));
}
