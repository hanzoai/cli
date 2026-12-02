//! CLI configuration — the persisted state of the `hanzo` CLI.
//!
//! One file, one source of truth: `~/.config/hanzo/config.toml`. It holds only
//! NON-SECRET data — cloud endpoint, SDK paths, the selected network + any
//! custom networks, and wallet METADATA (address, custody, label). Secrets
//! (IAM tokens, local wallet keys) live in the OS keychain via `keyring`, never
//! here. See `iam::token` and `commands::wallet`.

use hanzo_gen::private;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The lock `update` takes, beside the config: `…/config.toml.lock`.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    path.with_file_name(name)
}

/// A cross-process exclusive lock guarding read-modify-write of the config.
///
/// The lock lives on a SEPARATE `config.toml.lock` file, never on `config.toml`
/// itself: the atomic write replaces the config's inode, so a lock held on the
/// old inode would guard nothing once the rename lands.
///
/// It is `std::fs::File::lock` — an advisory OS lock (`flock` on unix,
/// `LockFileEx` on Windows) that the KERNEL releases when the process exits. So a
/// killed or crashed `hanzo` can never wedge every other invocation behind a
/// stale lock, which is the failure mode a hand-rolled `O_EXCL` lockfile has.
///
/// The credential store (`iam::token::FileVault`) guards its own read-modify-write
/// with this SAME primitive on its own sidecar lock, so there is exactly one way
/// the CLI serializes concurrent writers to a shared file.
pub(crate) struct Lock(std::fs::File);

impl Lock {
    pub(crate) fn acquire(path: &Path) -> Result<Self> {
        let lock = lock_path(path);
        // The lock file lives beside the thing it guards, and on a brand-new
        // machine that directory does not exist yet — the FIRST `hanzo auth login`
        // (via `FileVault::set`) is the very thing that would create it. Opening
        // the lock with `create(true)` makes the FILE, never its parent DIRS, so
        // without this the first write on a fresh install failed with
        // "No such file or directory". Ensure the directory before we lock, so a
        // clean `curl | sh` → `hanzo auth login` just works.
        if let Some(dir) = lock.parent() {
            std::fs::create_dir_all(dir).with_context(|| {
                format!("creating credential store directory {}", dir.display())
            })?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock)
            .with_context(|| format!("opening config lock {}", lock.display()))?;
        // Exclusive, and BLOCKING. Every writer stalls until this releases, so
        // the critical section MUST stay bounded: a parse, a write, an fsync and
        // a rename (the fsync is the real cost). Nothing that can
        // block on a human, a network or the OS keychain may run inside it: a
        // keyring read can open a GUI prompt and wait indefinitely, which would
        // hang every other `hanzo` process on the box with no explanation. See
        // `iam::store::switch_in`, which reads the keychain OUTSIDE this lock.
        f.lock()
            .with_context(|| format!("locking config {}", lock.display()))?;
        Ok(Self(f))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the handle would release it anyway; explicit is clearer.
        let _ = self.0.unlock();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// The org to act in for this invocation only (`--org`), never persisted.
    ///
    /// It rides as `X-Org-Id` on cloud calls. A SELECTION, not an assertion: the
    /// gateway checks it against the IAM-signed `orgs` membership claim and
    /// discards anything outside it, so naming an org one does not belong to is a
    /// no-op. Skipped by serde because it belongs to the command line, not to the
    /// file on disk.
    #[serde(skip)]
    pub org: Option<String>,
    /// The default org to act in when --as is omitted. Persisted in config.
    #[serde(default)]
    pub default_org: Option<String>,
    /// Signed-in identities + the active one per brand. NEVER holds a token.
    #[serde(default)]
    pub auth: AuthState,

    /// Local SDK checkout paths. Defaulted like every other section so a sparse
    /// config (e.g. one that sets only `[code]`) still loads — the whole point of
    /// link-by-default is that a partial or absent config Just Works.
    #[serde(default)]
    pub sdk_paths: SdkPaths,

    /// Selected + custom networks. Mirrors the console network model.
    #[serde(default)]
    pub network: NetworkState,

    /// Wallet metadata + the active wallet. NEVER holds key material.
    #[serde(default)]
    pub wallet: WalletState,

    /// `hanzo dev` defaults (the cloud-link setting; on by default).
    #[serde(default)]
    pub code: CodeState,

    /// The default dedicated cloud cluster. No command selects it — `hanzo
    /// cluster use` was deleted with the other hand-written cloud verbs and
    /// `hanzo clusters` (the generated product) has no `use`, so this is carried
    /// state nothing writes.
    #[serde(default)]
    pub cluster: ClusterState,

    /// Path this config was loaded from; where `save` writes back. Not persisted.
    #[serde(skip)]
    path: PathBuf,
}

/// The default dedicated cloud cluster. Non-secret, mirrors how
/// `NetworkState`/`WalletState` hold a selection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterState {
    /// The selected cluster name; `None` until one is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}

/// The non-secret INDEX of signed-in identities. NEVER holds token material —
/// the tokens themselves are one-per-identity in the OS keychain (`iam::token`),
/// exactly as wallet key material is. This mirrors `WalletState`: the secret is
/// in the keychain, the metadata + the active pointer are here.
///
/// The index exists because the keychain has no portable enumeration API: it is
/// what lets `hanzo auth list` list identities offline, and what makes an
/// active identity a persisted, explicit choice rather than a guess.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthState {
    /// The ACTIVE identity per brand: brand -> "owner/name". Changed ONLY by an
    /// explicit `hanzo auth login` / `hanzo auth use` — never automatically, never as a
    /// fallback. See `iam::store`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub active: BTreeMap<String, String>,
    /// The ACTIVE identity within each org: brand -> org -> name. What
    /// `hanzo --as <org>` speaks as. Set by a sign-in (the identity just filed)
    /// and by `hanzo auth use` (which also sets the default above); moving one
    /// org's choice leaves every other org's alone.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub active_in: BTreeMap<String, BTreeMap<String, String>>,
    /// Every identity signed in on this machine (metadata only — never secrets).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<StoredIdentity>,
    /// The active MODEL provider for `hanzo dev` routing — "hanzo" (the gateway),
    /// "openai", or "anthropic". NON-SECRET: it only NAMES which credential to
    /// use; the credential itself is filed in the Vault (`iam::provider`). Set by
    /// the login picker / `hanzo auth login --provider`. `None` ⇒ the gateway default.
    /// A separate axis from the active IDENTITY: the identity is who cloud bills,
    /// the provider is which model endpoint a coding session's calls go to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Non-secret identity metadata: which principal, on which brand. The token is
/// in the OS keychain under `{brand}/{owner}/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredIdentity {
    /// Brand / tenant this identity was issued by (hanzo | lux | zoo | …).
    pub brand: String,
    /// The IAM org — ALSO the org the gateway bills and the SuperAdmin
    /// predicate (`owner == "admin"`). One value, three uses.
    pub owner: String,
    /// The IAM username.
    pub name: String,
}

/// Persisted defaults for `hanzo dev`. NON-SECRET.
///
/// `link` streams a coding session to the user's OWN Hanzo cloud — the org is
/// derived server-side from the JWT `owner` claim, the CLI never sends one. It
/// is ON by default: a signed-in `hanzo dev` links unless the user opts out.
/// Opt out per-invocation with `--no-link`, or persist the opt-out here with
/// `link = false`. The default only affects SIGNED-IN users: the privacy gate
/// in `hanzo_gen::run` is structural and unchanged — an UNAUTHENTICATED run
/// holds no cloud client and streams nothing regardless of this default.
///
/// `#[serde(default)]` on the container fills a missing `link` from this
/// `Default` (true), so an existing config with no `[code]` table — or a
/// `[code]` table without `link` — still links; only an explicit `link = false`
/// persists the opt-out.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeState {
    pub link: bool,
    /// The Claude theme `hanzo dev --claude` applies by default. "auto" honors the
    /// user's light/dark preference — Alucard (light Dracula) for a light theme,
    /// Dracula (dark) otherwise. Or name one ("dracula"/"alucard"); "none" disables.
    /// Overridden per-invocation with `--theme`. The user's own theme is restored
    /// when the session ends.
    pub theme: String,
    /// The user signed in with a coding agent's own account (Claude, ChatGPT,
    /// Antigravity, Cursor). A session on that agent keeps the agent's login
    /// instead of sending model calls through the Hanzo gateway.
    pub own_account: bool,
}

impl Default for CodeState {
    fn default() -> Self {
        Self {
            link: true,
            theme: "auto".to_string(),
            own_account: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkPaths {
    pub python: PathBuf,
    pub go: PathBuf,
    pub rust: PathBuf,
    pub typescript: PathBuf,
}

/// The selected network + user-added custom/sovereign/local networks. Built-in
/// networks (mainnet/testnet/devnet/local) are defined in `commands::network`
/// and are NOT stored here — only overrides and the active selection are.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkState {
    /// Name of the active network (built-in or custom). None ⇒ the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// Custom networks added via `hanzo network add`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom: Vec<StoredNetwork>,
    /// The network THIS invocation is on, never written: the one active when it
    /// started, or the one `auth token --network` names. A long-running command
    /// keeps it through every reload, so selecting another network in another
    /// shell never changes where this one's credentials go.
    #[serde(skip)]
    pub bound: Option<String>,
}

/// A network descriptor. For a sovereign L1, `network_id == chain_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredNetwork {
    /// Short selector, e.g. "mainnet" or "my-l1".
    pub name: String,
    /// Human label, e.g. "Hanzo Mainnet".
    pub label: String,
    /// Primary network ID (Lux/sovereign). Equals `chain_id` for a sovereign L1.
    pub network_id: u64,
    /// EVM chain ID.
    pub chain_id: u64,
    /// JSON-RPC (EVM) endpoint.
    pub rpc: String,
    /// Hanzo cloud/control API endpoint.
    pub api: String,
    /// The issuer this network's API trusts: where `hanzo auth login` signs in
    /// and whose credentials go to `api`. `None` (a network added before this
    /// field) is the brand's own, hanzo.id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam: Option<String>,
    /// Block explorer, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explorer: Option<String>,
}

/// Wallet metadata + the active wallet address. Key material is in the keychain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalletState {
    /// Address of the active wallet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// Known wallets (metadata only — never secrets).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wallets: Vec<StoredWallet>,
}

/// Non-secret wallet metadata. The private key / mnemonic is NEVER stored here;
/// cloud-custody wallets keep it in KMS/MPC, local wallets in the OS keychain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredWallet {
    /// EVM address (0x…), the wallet identity.
    pub address: String,
    /// Custody: "kms" | "mpc" (cloud) or "local" (OS keychain).
    pub custody: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Cloud wallet id (custody=kms/mpc), for server-side sign/rotate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Network this wallet is scoped to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
}

impl Config {
    /// The default config path: `${XDG_CONFIG_HOME}/hanzo/config.toml`.
    pub fn default_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("hanzo").join("config.toml");
            }
        }
        #[cfg(windows)]
        if let Ok(home) = std::env::var("HOME") {
            let hp = PathBuf::from(&home);
            let same_as_profile = std::env::var("USERPROFILE")
                .map(|u| std::path::Path::new(&u) == hp.as_path())
                .unwrap_or(false);
            if !home.is_empty() && !same_as_profile {
                return hp.join(".config").join("hanzo").join("config.toml");
            }
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("hanzo")
            .join("config.toml")
    }

    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        let config_path = path.unwrap_or_else(Self::default_path);
        let mut cfg = if config_path.exists() {
            let content = std::fs::read_to_string(&config_path)
                .with_context(|| format!("reading config {}", config_path.display()))?;
            toml::from_str(&content)
                .with_context(|| format!("parsing config {}", config_path.display()))?
        } else {
            Self::default()
        };
        cfg.path = config_path;
        Ok(cfg)
    }

    /// The file this config reads/writes.
    pub(crate) fn effective_path(&self) -> PathBuf {
        if self.path.as_os_str().is_empty() {
            Self::default_path()
        } else {
            self.path.clone()
        }
    }

    /// Atomically read-modify-write the persisted config. THE one way to change
    /// it — there is deliberately no bare `save`.
    ///
    /// The config file is a shared mutable PLACE: several `hanzo` processes write
    /// it at once (a `hanzo dev` migrating a legacy credential in one terminal
    /// while you run `hanzo auth login` in another). A load-mutate-save against a
    /// stale in-memory snapshot silently reverts the other process's write, and
    /// for the auth index that means landing on a principal you did not choose —
    /// the hard invariant broken by a write race rather than a cascade.
    ///
    /// So: take the cross-process lock, RE-READ current truth from disk, apply
    /// the mutation to THAT, write atomically (tmp+rename), release. `f` runs
    /// against the CURRENT on-disk state, never the caller's snapshot, so it must
    /// be a function of its inputs rather than of `self`'s prior contents — any
    /// un-persisted in-memory edit is intentionally discarded. `f` may fail, in
    /// which case nothing is written. On success `self` IS the persisted state,
    /// plus `org` and the bound network, which belong to this invocation and are
    /// never written.
    pub fn update<T>(&mut self, f: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        let path = self.effective_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating config dir {}", dir.display()))?;
        }

        let _lock = Lock::acquire(&path)?;
        let mut fresh = Self::load(Some(path.clone()))?;
        fresh.org = self.org.clone();
        fresh.network.bound = self.network.bound.clone();
        let out = f(&mut fresh)?;
        fresh.write_atomic(&path)?;
        *self = fresh;
        Ok(out)
    }

    /// Write the whole config atomically, owner-only. See [`hanzo_gen::private`] —
    /// the ONE way anything in this CLI writes a file it does not want torn or
    /// world-readable.
    fn write_atomic(&self, path: &Path) -> Result<()> {
        let toml = toml::to_string_pretty(self).context("serializing config")?;
        private::write(path, toml.as_bytes())
            .with_context(|| format!("writing config {}", path.display()))
    }

    /// Point this config at a throwaway file so a test that exercises `save`
    /// can never write to the developer's real `~/.config/hanzo/config.toml`
    /// (an empty `path` falls back to [`Config::default_path`]).
    #[cfg(test)]
    pub fn set_path_for_test(&mut self, path: PathBuf) {
        self.path = path;
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            org: None,
            default_org: None,
            auth: AuthState::default(),
            sdk_paths: SdkPaths::default(),
            network: NetworkState::default(),
            wallet: WalletState::default(),
            code: CodeState::default(),
            cluster: ClusterState::default(),
            path: PathBuf::new(),
        }
    }
}

impl Default for SdkPaths {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            python: home.join("work/hanzo/sdk/src/py"),
            go: home.join("work/hanzo/sdk/src/go"),
            rust: home.join("work/hanzo/sdk/src/rs"),
            typescript: home.join("work/hanzo/sdk/src/js"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Link-by-default: a fresh config links a signed-in `hanzo dev`.
    #[test]
    fn code_link_defaults_on() {
        assert!(CodeState::default().link);
        assert!(Config::default().code.link);
    }

    /// The bound network belongs to the invocation: a write keeps it in memory,
    /// whatever the file says, and never puts it in the file.
    #[test]
    fn the_bound_network_survives_a_write_and_is_never_written() {
        let mut cfg = tmp_cfg("bound");
        let path = cfg.effective_path();
        cfg.network.bound = Some("devnet".into());
        cfg.update(|c| {
            c.network.active = Some("mainnet".into());
            Ok(())
        })
        .unwrap();
        assert_eq!(cfg.network.bound.as_deref(), Some("devnet"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("bound"));
        let _ = std::fs::remove_file(&path);
    }

    /// A network added before networks named their issuer still parses — as one
    /// that names none, and so is sent no credential — and writing it back adds
    /// nothing.
    #[test]
    fn a_network_without_an_issuer_still_parses() {
        let cfg: Config = toml::from_str(
            r#"
            [network]
            active = "my-l1"

            [[network.custom]]
            name = "my-l1"
            label = "My L1"
            network_id = 424242
            chain_id = 424242
            rpc = "https://rpc.example"
            api = "https://api.example"
            "#,
        )
        .expect("a config written before `iam` parses");
        assert_eq!(cfg.network.custom[0].iam, None);
        assert!(!toml::to_string(&cfg).unwrap().contains("iam"));
    }

    /// An existing config with no `[code]` table still links by default — the
    /// `code` field's `#[serde(default)]` fills it from `CodeState::default()`.
    #[test]
    fn absent_code_table_links_by_default() {
        let cfg: Config = toml::from_str(
            r#"
            [sdk_paths]
            python = "/p"
            go = "/g"
            rust = "/r"
            typescript = "/t"
            "#,
        )
        .expect("config parses");
        assert!(cfg.code.link);
    }

    /// A `[code]` table with no `link` key links by default — the container-level
    /// `#[serde(default)]` fills the missing field from `Default` (true).
    #[test]
    fn empty_code_table_links_by_default() {
        let code: CodeState = toml::from_str("").expect("empty table parses");
        assert!(code.link);
    }

    /// A sparse config that sets ONLY `[code]` (no `[sdk_paths]`) must still load
    /// — every non-secret section defaults. This is the exact shape a link-by-
    /// default rollout writes.
    #[test]
    fn config_with_only_code_section_loads() {
        let cfg: Config = toml::from_str("[code]\nlink = true\n").expect("sparse config loads");
        assert!(cfg.code.link);
        assert_eq!(cfg.sdk_paths.python, SdkPaths::default().python);
    }

    /// THE fleet-breaking regression guard: an existing config predating `[auth]`
    /// must load clean. A missing-field parse error here breaks EVERY command,
    /// not just auth — every field must stay serde-defaulted.
    #[test]
    fn a_config_with_no_auth_table_loads_signed_out() {
        let cfg: Config =
            toml::from_str("[code]\nlink = true\n").expect("config predating [auth] loads");
        assert!(cfg.auth.identities.is_empty());
        assert!(cfg.auth.active.is_empty());
        assert!(cfg.auth.active_in.is_empty());
    }

    /// A sparse `[auth]` table — present but empty, or carrying only one of its
    /// two fields — must also load. Both fields default independently.
    #[test]
    fn a_sparse_auth_table_loads() {
        let empty: AuthState = toml::from_str("").expect("empty [auth] parses");
        assert!(empty.identities.is_empty() && empty.active.is_empty());

        let cfg: Config = toml::from_str(
            r#"
            [auth]
            [auth.active]
            hanzo = "admin/z"
            "#,
        )
        .expect("[auth] with only `active` parses");
        assert_eq!(
            cfg.auth.active.get("hanzo").map(String::as_str),
            Some("admin/z")
        );
        assert!(cfg.auth.identities.is_empty());
    }

    /// The index round-trips through TOML. A signed-out config writes a bare
    /// empty `[auth]` table, exactly as `[network]`/`[wallet]` already do — and
    /// it must read back as "no identities", not as a parse error.
    #[test]
    fn auth_index_roundtrips() {
        let empty = toml::to_string_pretty(&Config::default()).unwrap();
        let back: Config = toml::from_str(&empty).expect("an empty [auth] table reloads");
        assert!(back.auth.identities.is_empty() && back.auth.active.is_empty());

        let mut cfg = Config::default();
        cfg.auth.identities.push(StoredIdentity {
            brand: "hanzo".to_string(),
            owner: "admin".to_string(),
            name: "z".to_string(),
        });
        cfg.auth
            .active
            .insert("hanzo".to_string(), "admin/z".to_string());
        cfg.auth
            .active_in
            .entry("hanzo".to_string())
            .or_default()
            .insert("hanzo".to_string(), "z".to_string());

        let back: Config =
            toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).expect("roundtrips");
        assert_eq!(back.auth.identities, cfg.auth.identities);
        assert_eq!(back.auth.active, cfg.auth.active);
        assert_eq!(back.auth.active_in, cfg.auth.active_in);
    }

    fn tmp_cfg(tag: &str) -> Config {
        let mut c = Config::default();
        let p = std::env::temp_dir().join(format!(
            "hanzo-cfg-{tag}-{}-{:?}.toml",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(lock_path(&p));
        c.set_path_for_test(p);
        c
    }

    /// A crash mid-write must never leave TRUNCATED TOML: `load` would then
    /// reject it and EVERY command would break, not just the one that crashed.
    /// `update` writes a temp file and renames, so a reader sees the old file or
    /// the new one — never a half-written one.
    #[test]
    fn a_write_is_atomic_and_never_leaves_a_torn_config() {
        let mut cfg = tmp_cfg("atomic");
        let path = cfg.effective_path();

        cfg.update(|c| {
            c.auth
                .active
                .insert("hanzo".to_string(), "hanzo/z".to_string());
            Ok(())
        })
        .unwrap();
        let good = std::fs::read_to_string(&path).unwrap();
        assert!(good.contains("hanzo/z"));

        cfg.update(|c| {
            c.auth.active.insert("lux".to_string(), "lux/z".to_string());
            Ok(())
        })
        .unwrap();

        // Both writes landed whole and the file still parses. (The temp file's
        // own lifecycle — reused, never orphaned — belongs to `private`, which
        // owns it; asserting it here would only re-test someone else's unit.)
        let back = Config::load(Some(path.clone())).expect("config still parses");
        assert_eq!(
            back.auth.active.get("hanzo").map(String::as_str),
            Some("hanzo/z")
        );
        assert_eq!(
            back.auth.active.get("lux").map(String::as_str),
            Some("lux/z")
        );

        let _ = std::fs::remove_file(&path);
    }

    /// `--as` belongs to the invocation: a write keeps it in memory and never
    /// puts it in the file.
    #[test]
    fn an_update_keeps_the_invocations_org_and_never_writes_it() {
        let mut cfg = tmp_cfg("org");
        let path = cfg.effective_path();
        cfg.org = Some("admin".into());
        cfg.update(|c| {
            c.auth
                .active
                .insert("hanzo".to_string(), "hanzo/z".to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(cfg.org.as_deref(), Some("admin"));
        assert!(Config::load(Some(path.clone())).unwrap().org.is_none());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("admin"));
        let _ = std::fs::remove_file(&path);
    }

    /// A failing mutation must write NOTHING — `update` is a transaction.
    #[test]
    fn a_failed_update_leaves_the_config_untouched() {
        let mut cfg = tmp_cfg("failed");
        let path = cfg.effective_path();
        cfg.update(|c| {
            c.auth
                .active
                .insert("hanzo".to_string(), "hanzo/z".to_string());
            Ok(())
        })
        .unwrap();

        let err = cfg.update(|c| -> Result<()> {
            c.auth
                .active
                .insert("hanzo".to_string(), "admin/z".to_string());
            anyhow::bail!("mutation refused")
        });
        assert!(err.is_err());

        let back = Config::load(Some(path.clone())).unwrap();
        assert_eq!(
            back.auth.active.get("hanzo").map(String::as_str),
            Some("hanzo/z"),
            "a refused mutation must not be persisted"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// `update` re-reads under the lock, so a mutation is applied to CURRENT
    /// truth rather than to the caller's snapshot — a stale in-memory copy can
    /// never revert another writer.
    #[test]
    fn update_applies_to_current_disk_state_not_a_stale_snapshot() {
        let mut a = tmp_cfg("stale");
        let path = a.effective_path();
        a.update(|c| {
            c.auth
                .active
                .insert("hanzo".to_string(), "hanzo/z".to_string());
            Ok(())
        })
        .unwrap();

        // `b` is a SECOND handle on the same file, holding a stale snapshot
        // (it never saw the write below).
        let mut b = Config::load(Some(path.clone())).unwrap();
        a.update(|c| {
            c.auth.identities.push(StoredIdentity {
                brand: "hanzo".to_string(),
                owner: "admin".to_string(),
                name: "z".to_string(),
            });
            Ok(())
        })
        .unwrap();

        // b mutates something else entirely. Its stale snapshot must NOT erase
        // a's row — the closure runs against fresh state.
        b.update(|c| {
            c.network.active = Some("local".to_string());
            Ok(())
        })
        .unwrap();

        let back = Config::load(Some(path.clone())).unwrap();
        assert_eq!(back.network.active.as_deref(), Some("local"));
        assert_eq!(
            back.auth.identities.len(),
            1,
            "the other writer's row survived"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// THE race red proved, run for real against one file from many concurrent
    /// writers on separate handles.
    ///
    /// `flock` is held per open-file-description, so independent `File` handles
    /// contend even inside one process — each thread here is a faithful stand-in
    /// for a separate `hanzo` invocation. Every writer appends its own row; if
    /// the lock or the re-read were missing, writers would clobber each other and
    /// rows would be lost.
    #[test]
    fn concurrent_writers_do_not_lose_each_others_updates() {
        let base = tmp_cfg("race");
        let path = base.effective_path();
        drop(base);

        const WRITERS: usize = 8;
        std::thread::scope(|s| {
            for i in 0..WRITERS {
                let path = path.clone();
                s.spawn(move || {
                    let mut cfg = Config::load(Some(path)).unwrap();
                    cfg.update(|c| {
                        c.auth.identities.push(StoredIdentity {
                            brand: "hanzo".to_string(),
                            owner: format!("org{i}"),
                            name: "z".to_string(),
                        });
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });

        let back = Config::load(Some(path.clone())).unwrap();
        assert_eq!(
            back.auth.identities.len(),
            WRITERS,
            "lost update: got {:?}",
            back.auth.identities
        );
        for i in 0..WRITERS {
            assert!(back
                .auth
                .identities
                .iter()
                .any(|x| x.owner == format!("org{i}")));
        }
        let _ = std::fs::remove_file(&path);
    }

    /// `link = false` is the persisted opt-out and stays off.
    #[test]
    fn explicit_link_false_persists_the_opt_out() {
        let off: CodeState = toml::from_str("link = false").expect("parses");
        assert!(!off.link);
        let on: CodeState = toml::from_str("link = true").expect("parses");
        assert!(on.link);
    }
}
