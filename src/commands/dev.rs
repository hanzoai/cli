//! `hanzo dev` — a coding session, run by Hanzo Gen (`hanzo_gen`) with this CLI
//! as its host: the account, the stored keys and the cloud meter come from the
//! CLI's own store, in process.

use std::sync::Arc;

use super::cloud_sessions::SessionArgs;
use anyhow::Result;
use hanzo_gen::host::Pending;
use hanzo_gen::{Account, Host, Profile, Provider, Root};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::commands::{network, savings};
use crate::config::{Config, StoredNetwork};
use crate::iam::{onboarding, paths, provider, store};

/// The CLI as Gen's host: this invocation's config, ONE copy for the life of the
/// host, behind one lock held for the whole of each ask. `store::active_token`
/// refreshes in place and re-files an identity IAM moved; holding the lock from
/// the read to the write is what keeps a move made by one ask (a heartbeat) from
/// being overwritten by another that read the config before it (the session).
pub struct Store {
    cfg: Mutex<Config>,
    /// The network the session started on, fixed for its life: its API is the
    /// one the session calls, so its realm is the only one the session is
    /// handed a credential from, however the config changes meanwhile.
    network: StoredNetwork,
    /// Whether the stored Hanzo key may be offered: only on a network whose API
    /// trusts the issuer it was minted under (`hanzo_keys`).
    hanzo_keys: bool,
}

impl Store {
    pub fn host(mut cfg: Config) -> Arc<dyn Host> {
        let network = network::active(&cfg);
        cfg.network.bound = Some(network.name.clone());
        let hanzo_keys = hanzo_keys(&cfg);
        Arc::new(Store {
            cfg: Mutex::new(cfg),
            network,
            hanzo_keys,
        })
    }

    /// The realm `brand` has on the session's network, as it started.
    fn realm(&self, brand: &str) -> Result<String> {
        let Some(issuer) = self.network.iam.as_deref() else {
            anyhow::bail!(
                "the network {} names no issuer, so no credential is sent to it",
                self.network.name
            );
        };
        paths::realm(brand, issuer)
    }

    /// The command that prints a fresh token for this session's network: this
    /// build, bound to the session's network so the helper refuses rather than
    /// print another network's.
    fn helper(&self, exe: String, _brand: &str) -> Vec<String> {
        vec![
            exe,
            "auth".to_string(),
            "token".to_string(),
            "--network".to_string(),
            self.network.name.clone(),
        ]
    }
}

/// Whether the active network's API trusts hanzo.ai, the issuer whose realm the
/// stored Hanzo key (`hk-`, `sk-`) belongs to. A network with an issuer of its
/// own (devnet) is never sent it: the key is a production credential, and
/// devnet runs code no review has passed. There the session routes by the
/// network's own identity or not through the gateway at all.
fn hanzo_keys(cfg: &Config) -> bool {
    store::realm(cfg, paths::DEFAULT_BRAND).is_ok_and(|r| r == paths::DEFAULT_BRAND)
}

/// What a session reads off `cfg`.
fn profile_of(cfg: &Config) -> Profile {
    let net = network::active(cfg);
    Profile {
        local: net.name == "local",
        api: net.api,
        org: cfg.org.clone(),
        provider: cfg.auth.provider.clone(),
        identities: store::live(cfg, paths::DEFAULT_BRAND)
            .into_iter()
            .map(|i| (i.owner, i.name))
            .collect(),
        link: cfg.code.link,
        theme: cfg.code.theme.clone(),
    }
}

impl Host for Store {
    fn profile(&self) -> Pending<'_, Profile> {
        Box::pin(async move { profile_of(&*self.cfg.lock().await) })
    }

    fn account<'a>(&'a self, brand: &'a str) -> Pending<'a, Result<Option<Account>>> {
        Box::pin(async move {
            let mut cfg = self.cfg.lock().await;
            // The realm as the session started, or nothing: a network redefined
            // meanwhile must not hand this session another issuer's credential.
            let realm = self.realm(brand)?;
            if store::realm(&cfg, brand)? != realm {
                anyhow::bail!(
                    "the network {} changed since this session started; start it again",
                    self.network.name
                );
            }
            Ok(store::active_token(&mut cfg, &realm)
                .await?
                .map(|(id, t)| Account {
                    owner: id.owner,
                    name: id.name,
                    token: t.access_token,
                }))
        })
    }

    fn refresh(&self, brand: &str) -> Vec<String> {
        // This build, not whichever `hanzo` PATH finds first.
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "hanzo".into());
        self.helper(exe, brand)
    }

    fn key(&self, p: Provider) -> Result<Option<String>> {
        if p == Provider::Hanzo && !self.hanzo_keys {
            return Ok(None);
        }
        provider::key(match p {
            Provider::Hanzo => provider::Provider::Hanzo,
            Provider::Anthropic => provider::Provider::Anthropic,
            Provider::OpenAI => provider::Provider::OpenAI,
        })
    }

    fn meter<'a>(
        &'a self,
        brand: &'a str,
        query: &'a [String],
    ) -> Pending<'a, std::result::Result<Value, String>> {
        Box::pin(async move {
            let mut cfg = self.cfg.lock().await;
            savings::summary(&mut cfg, brand, query).await
        })
    }
}

/// `hanzo config profile`: what a session reads off this CLI's config, as JSON —
/// the one reader `gen` asks rather than parsing the file a second time. No
/// secret is in it.
pub fn profile(cfg: &Config) -> Result<()> {
    println!("{}", serde_json::to_string(&profile_of(cfg))?);
    Ok(())
}

/// Extract the non-empty prompt text from a coding-session invocation, ignoring
/// a bare leading `dev` backend operand when no explicit backend flag was given.
fn session_prompt(args: &SessionArgs) -> String {
    let first_is_dev_backend = args.local.named_backend().is_none()
        && args
            .local
            .positional
            .as_deref()
            .is_some_and(|w| w.eq_ignore_ascii_case("dev"));
    let parts = if first_is_dev_backend {
        [None, args.local.tail.as_deref()]
    } else {
        [args.local.positional.as_deref(), args.local.tail.as_deref()]
    };
    parts
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Decide whether a coding invocation (`hanzo`, `hanzo --model ...`, `hanzo dev ...`)
/// should route through the machine's local `hanzod` daemon rather than launching
/// `hanzo-gen` directly.
///
/// Interactive sessions (no prompt given) always launch the full `hanzo-dev` TUI
/// through `hanzo-gen` unless `--daemon` is explicitly passed; one-shot prompt
/// turns auto-route to `hanzod` when available, while preserving explicit
/// non-daemon backends, profiles, and cloud/server modes.
pub(crate) fn should_route_to_hanzod(
    args: &SessionArgs,
    hanzod_available: bool,
) -> bool {
    if args.remote.daemon {
        return true;
    }
    if session_prompt(args).is_empty() {
        return false;
    }
    if args.remote.no_daemon
        || !hanzod_available
        || args.remote.cloud_execution
        || args.remote.teleport.is_some()
        || args.remote.serve
        || args.remote.vite
        || args.local.no_sandbox
        || args.local.runtime.is_some()
        || args.local.gpus.is_some()
        || args.local.ask
        || args.local.no_mcp
        || args.local.project_mcp
        || args.local.learn
        || args.local.no_learn
        || args.local.theme.is_some()
        || args.local.profile.is_some()
        || !args.local.passthrough.is_empty()
    {
        return false;
    }
    if let Some(name) = args.local.named_backend() {
        if !name.eq_ignore_ascii_case("dev") {
            return false;
        }
    }
    if let Some(first) = args.local.positional.as_deref() {
        if hanzo_gen::backend::BackendKind::names(first) && !first.eq_ignore_ascii_case("dev") {
            return false;
        }
    }
    true
}

/// Decide whether continuous project-local learning should be auto-enabled because a local
/// private Zen 7 AI is currently running on this machine.
///
/// Auto-learning is skipped when:
/// - the user passed `--no-learn` or set `HANZO_NO_LEARN=1|true`
/// - the session targets cloud/metered execution (`--cloud`, `--teleport`, `--metered`)
/// - the project explicitly opted out via `[learning] enabled = false` in `.hanzo/project.toml`
/// - no local private AI endpoint responded
pub(crate) fn resolve_auto_learn_url(
    args: &SessionArgs,
    cwd: &std::path::Path,
    local_ai_url: Option<&str>,
) -> Option<String> {
    if args.local.no_learn
        || args.remote.cloud_execution
        || args.remote.teleport.is_some()
        || args.local.cloud
    {
        return None;
    }
    if std::env::var("HANZO_NO_LEARN")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return None;
    }
    if hanzo_gen::learning::project_explicitly_disabled_learning(cwd) {
        return None;
    }
    local_ai_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Whether `session` should synchronously probe localhost for a private AI
/// endpoint before launching the coding harness.
///
/// Interactive sessions (empty prompt) skip the pre-launch HTTP probe so the
/// terminal draws immediately (`< 100ms`); `hanzo-gen` restores and probes
/// project learning asynchronously in the background after boot.
pub(crate) fn should_probe_local_ai_sync(args: &SessionArgs, prompt: &str) -> bool {
    !prompt.is_empty()
        && !args.local.learn
        && !args.local.no_learn
        && !args.remote.cloud_execution
        && args.remote.teleport.is_none()
        && !args.local.cloud
}

/// THE coding-session launcher. Every spelling the CLI offers — a bare
/// `hanzo [flags] [task]`, `hanzo dev …` and `hanzo dev --<tool> …` — arrives
/// here, and they differ in NOTHING but how the backend was named (resolved
/// once, in `hanzo_gen::backend::select`) and whether the bare invocation
/// forced linking on.
///
/// Do not add a second launcher for a new spelling: add the spelling to
/// `select` and let it land here like the rest.
pub async fn session(config: &mut Config, mut args: SessionArgs) -> Result<()> {
    if args.remote.debug {
        std::env::set_var("HANZO_DEBUG", "1");
        if std::env::var_os("RUST_LOG").is_none() {
            std::env::set_var("RUST_LOG", "debug");
        }
        eprintln!(
            "debug: coding session inspector enabled (network={}, dir={})",
            network::active(config).name,
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| ".".into())
        );
    }
    if args.remote.serve || args.remote.vite {
        return super::dev_server::run(
            config,
            args.remote.dir,
            args.remote.port,
            args.remote.engine_url,
            args.remote.build_on_change,
            args.remote.vite,
        )
        .await;
    }
    let configured_effort = config
        .code
        .effort
        .as_deref()
        .and_then(hanzo_gen::ReasoningEffort::parse);

    let prompt = session_prompt(&args);

    // Automatically enable continuous project-local learning on non-interactive
    // runs whenever a local private Zen 7 AI is running on this machine (unless
    // opted out via `--no-learn`, `HANZO_NO_LEARN=1`, or `[learning] enabled = false`).
    // Interactive TUI boots skip this synchronous HTTP probe so startup stays <100ms;
    // `hanzo-gen` runs learning activation and restoration asynchronously.
    if should_probe_local_ai_sync(&args, &prompt) {
        if let Ok(cwd) = std::env::current_dir() {
            let detected = hanzo_gen::learning::detect_local_private_ai(None).await;
            if let Some(url) = resolve_auto_learn_url(&args, &cwd, detected.as_deref()) {
                args.local.learn = true;
                if std::env::var(hanzo_gen::learning::ENGINE_URL_ENV)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .is_none()
                {
                    std::env::set_var(hanzo_gen::learning::ENGINE_URL_ENV, &url);
                }
                tracing::debug!("project learning: auto-enabled for local private AI ({url})");
            }
        }
    }

    let hanzod_available = if args.remote.daemon {
        true
    } else if prompt.is_empty()
        || args.remote.no_daemon
        || args.remote.cloud_execution
        || args.remote.teleport.is_some()
    {
        false
    } else {
        super::daemon::is_available().await
    };
    if should_route_to_hanzod(&args, hanzod_available) {
        let session_id = args.remote.daemon_session.or(args.local.resume);
        let effort = args.local.effort.or(configured_effort);
        if prompt.is_empty() {
            return super::daemon::run_interactive(
                config,
                session_id,
                None,
                args.local.model,
                effort,
            )
            .await;
        }
        return super::daemon::run_turn(
            config,
            &prompt,
            session_id,
            None,
            args.local.model,
            effort,
            None,
            false,
        )
        .await;
    }
    if args.remote.cloud_execution || args.remote.teleport.is_some() {
        return super::cloud_sessions::run(config, args).await;
    }
    let _ = super::prompt::ensure_installed_prompt();
    onboarding::first_run(config, paths::DEFAULT_BRAND).await;
    let mut opts = args.into_options(Root::need()?)?;
    if opts.effort.is_none()
        && std::env::var("HANZO_REASONING_EFFORT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_none()
    {
        opts.effort = configured_effort;
    }
    if opts.learn {
        if let Ok(cwd) = std::env::current_dir() {
            if let Err(e) = hanzo_gen::learning::ProjectLearning::init(&cwd, true) {
                hanzo_gen::warn(&format!("project learning initialization skipped: {e}"));
            }
        }
    }
    hanzo_gen::run(Store::host(config.clone()), opts).await
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// The stored Hanzo key is hanzo.ai's: offered on mainnet and testnet, whose
    /// APIs trust that issuer, and never to devnet's.
    #[test]
    fn the_hanzo_key_stays_with_the_issuer_that_minted_it() {
        for (network, offered) in [("mainnet", true), ("testnet", true), ("devnet", false)] {
            let mut cfg = Config::default();
            cfg.network.active = Some(network.into());
            assert_eq!(hanzo_keys(&cfg), offered, "{network}");
        }
    }

    /// The token helper names the session's network and its realm, so selecting
    /// another network meanwhile cannot make it print that network's token.
    #[test]
    fn the_token_helper_is_bound_to_the_sessions_network() {
        let mut cfg = Config::default();
        cfg.network.active = Some("devnet".into());
        let store = Store {
            network: network::active(&cfg),
            hanzo_keys: hanzo_keys(&cfg),
            cfg: Mutex::new(cfg),
        };
        assert_eq!(
            store.helper("hanzo".into(), "hanzo"),
            ["hanzo", "auth", "token", "--network", "devnet"]
        );
    }

    #[test]
    fn hanzod_routing_keeps_interactive_tui_on_gen_and_routes_explicit_daemon_or_oneshot() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SessionArgs,
        }

        let parse = |argv: &[&str]| TestCli::try_parse_from(argv).unwrap().args;

        // Interactive sessions (no prompt) must launch the full TUI via `hanzo-gen`,
        // never dropping into `daemon::run_interactive`, even when `hanzod` is running.
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo"]),
            false
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--model", "zen6"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--dev", "--model", "zen6"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "dev"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "   "]),
            true
        ));

        // Explicit `--daemon` always routes to `hanzod` (interactive REPL or turn).
        assert!(should_route_to_hanzod(
            &parse(&["hanzo", "--daemon"]),
            false
        ));
        assert!(should_route_to_hanzod(
            &parse(&["hanzo", "--daemon"]),
            true
        ));
        assert!(should_route_to_hanzod(
            &parse(&["hanzo", "--daemon", "Create smoke.py"]),
            false
        ));

        // Headless one-shot prompts route to `hanzod` when available, unless opted out
        // or targeting an explicit non-dev backend / profile / cloud mode.
        assert!(should_route_to_hanzod(
            &parse(&["hanzo", "--model", "zen6", "Create smoke.py"]),
            true
        ));
        assert!(should_route_to_hanzod(
            &parse(&["hanzo", "--dev", "--model", "zen6", "Create smoke.py"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--model", "zen6", "Create smoke.py"]),
            false
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--profile", "minimal", "Create smoke.py"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--claude", "fix it"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--backend", "codex", "fix it"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "claude", "fix it"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--cloud", "fix it"]),
            true
        ));
        assert!(!should_route_to_hanzod(
            &parse(&["hanzo", "--no-daemon", "Create smoke.py"]),
            true
        ));
    }

    #[test]
    fn auto_learn_enables_for_local_private_ai_and_respects_opt_outs() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SessionArgs,
        }

        let parse = |argv: &[&str]| TestCli::try_parse_from(argv).unwrap().args;
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(
            resolve_auto_learn_url(
                &parse(&["hanzo", "dev"]),
                dir.path(),
                Some("http://127.0.0.1:36900")
            ),
            Some("http://127.0.0.1:36900".to_string())
        );
        assert_eq!(
            resolve_auto_learn_url(&parse(&["hanzo", "dev"]), dir.path(), None),
            None
        );
        assert_eq!(
            resolve_auto_learn_url(
                &parse(&["hanzo", "dev", "--no-learn"]),
                dir.path(),
                Some("http://127.0.0.1:36900")
            ),
            None
        );
        assert_eq!(
            resolve_auto_learn_url(
                &parse(&["hanzo", "dev", "--metered"]),
                dir.path(),
                Some("http://127.0.0.1:36900")
            ),
            None
        );
        std::fs::create_dir_all(dir.path().join(".hanzo")).unwrap();
        std::fs::write(
            dir.path().join(".hanzo/project.toml"),
            "[learning]\nenabled = false\n",
        )
        .unwrap();
        assert_eq!(
            resolve_auto_learn_url(
                &parse(&["hanzo", "dev"]),
                dir.path(),
                Some("http://127.0.0.1:36900")
            ),
            None
        );
    }

    #[test]
    fn interactive_boot_skips_synchronous_local_ai_probe() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: SessionArgs,
        }

        let parse = |argv: &[&str]| TestCli::try_parse_from(argv).unwrap().args;

        for argv in [
            &["hanzo"][..],
            &["hanzo", "dev"][..],
            &["hanzo", "--model", "zen6"][..],
            &["hanzo", "dev", "--model", "zen6"][..],
            &["hanzo", "   "][..],
        ] {
            let args = parse(argv);
            let prompt = session_prompt(&args);
            assert!(
                !should_probe_local_ai_sync(&args, &prompt),
                "expected interactive boot to skip sync probe for {argv:?}"
            );
        }

        for argv in [
            &["hanzo", "fix the build"][..],
            &["hanzo", "dev", "fix the build"][..],
        ] {
            let args = parse(argv);
            let prompt = session_prompt(&args);
            assert!(
                should_probe_local_ai_sync(&args, &prompt),
                "expected one-shot run to allow sync probe for {argv:?}"
            );
        }

        for argv in [
            &["hanzo", "--learn", "fix the build"][..],
            &["hanzo", "--no-learn", "fix the build"][..],
            &["hanzo", "--cloud", "fix the build"][..],
            &["hanzo", "--metered", "fix the build"][..],
        ] {
            let args = parse(argv);
            let prompt = session_prompt(&args);
            assert!(
                !should_probe_local_ai_sync(&args, &prompt),
                "expected opt-out/remote flags to skip sync probe for {argv:?}"
            );
        }
    }
}
