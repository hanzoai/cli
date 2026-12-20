//! Secure persistence of IAM token sets — the PORTABLE credential store.
//!
//! A credential must be reachable EVERYWHERE `hanzo` runs: a desktop, but also a
//! container, a headless server, an SSH session and CI. ONE store serves all of
//! them — [`FileVault`], an owner-only (`0600`) file — reached through the
//! [`Vault`] seam by [`vault`].
//!
//! There is no OS-keychain backend, and its absence is the design. macOS prompts
//! for the login password on every read from a binary it does not recognise, and
//! a CLI re-signs on each release, so the prompt returns forever; one command can
//! read the store twice (a refresh re-reads under its lock), so it returned twice
//! per invocation. On Linux the equivalent is secret-service over D-Bus, which
//! does not exist in a container / over SSH / in CI and whose C binding does not
//! cross-compile. A native store that has to be fallen back from on every
//! platform is not a store, it is a second path to maintain.
//!
//! What is held is a one-hour bearer token, not a signing key. `0600` under the
//! user's own home is the proportionate place for it — the same protection
//! `~/.ssh/id_*` relies on — and it behaves identically headless, over ssh, and
//! in CI.
//!
//! One entry per IDENTITY: the key is `{brand}/{owner}/{name}`, so holding both
//! `admin/z` and `hanzo/z` is the normal case and nothing clobbers. WHICH of
//! them is active is non-secret index data and lives in `config.toml` (`[auth]`)
//! — the store has no portable enumeration API, so the index is what makes
//! listing work offline. Same law as `commands::wallet`, which files its wallet
//! keys through the SAME [`vault`]: secret in the store, metadata in the config.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::identity::Identity;

/// An OAuth2/OIDC token response (RFC 6749 §5.1). Stored verbatim as the
/// stored value so the refresh and id tokens survive for the session.
#[derive(Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

/// Debug names which tokens are held, never their values.
impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .finish()
    }
}

/// The credential store, as a seam. Get/set/remove a secret by key — nothing
/// more, so the same seam serves IAM tokens ([`store`]/[`load`]/[`delete`]) and
/// wallet keys (`commands::wallet`). [`FileVault`] is the one production
/// implementation; the seam survives because the multi-identity LOGIC is written
/// against the trait and unit-tested against an in-memory vault, which is what
/// makes filing, clobber-freedom and eviction testable without touching a disk.
pub trait Vault {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    /// Returns whether an entry existed.
    fn remove(&self, key: &str) -> Result<bool>;
}

/// An owner-only file holding the credentials, `key -> value`. The portable
/// ONLY backend: no native dependency, so it works in a container / headless / CI
/// and cross-compiles to every target.
///
/// Protection is filesystem permissions — mode `0600`, written atomically through
/// [`hanzo_gen::private::write`], the SAME primitive (and the same guarantee) behind
/// `config.toml`, `machine-id` and the run-target records, and the same
/// protection `~/.ssh/id_*` relies on. Encrypting the bytes would need a key, and
/// there is no OS keychain to hold that key — so it would sit beside the
/// ciphertext, which is obfuscation, not security.
/// `0600` is the honest floor.
///
/// Concurrency is the config's law: several `hanzo` processes may write at once,
/// so a `set`/`remove` takes the cross-process [`crate::config::Lock`] on a
/// sidecar `credentials.lock`, RE-READS current truth, applies the one-key change
/// and writes atomically — a concurrent writer of a DIFFERENT key is never lost.
pub struct FileVault {
    path: std::path::PathBuf,
}

impl FileVault {
    /// The store's location: `<data dir>/hanzo/credentials`, beside `machine-id`.
    /// The data dir is the platform's: `${XDG_DATA_HOME}` or
    /// `~/.local/share` on Linux, `~/Library/Application Support` on macOS.
    pub fn resolve() -> Result<Self> {
        let dir = dirs::data_local_dir()
            .ok_or_else(|| anyhow::anyhow!("no data directory for the credential store"))?
            .join("hanzo");
        Ok(Self {
            path: dir.join("credentials"),
        })
    }

    /// The file this store reads and writes. A test that seeds the store under a
    /// throwaway HOME asks here rather than restating one platform's layout.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Point a `FileVault` at an explicit file — used by tests and explicit-path seams.
    pub fn at(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    fn read_map(&self) -> Result<std::collections::BTreeMap<String, String>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("parsing the credential store (corrupt?)")
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(std::collections::BTreeMap::new())
            }
            Err(e) => Err(e).context("reading the credential store"),
        }
    }

    fn write_map(&self, map: &std::collections::BTreeMap<String, String>) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).context("creating the credential store directory")?;
        }
        let bytes = serde_json::to_vec(map).context("serializing the credential store")?;
        hanzo_gen::private::write(&self.path, &bytes).context("writing the credential store")
    }
}

impl Vault for FileVault {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.read_map()?.get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let _lock = crate::lock::Lock::acquire(&self.path)?;
        let mut map = self.read_map()?;
        map.insert(key.to_string(), value.to_string());
        self.write_map(&map)
    }

    fn remove(&self, key: &str) -> Result<bool> {
        let _lock = crate::lock::Lock::acquire(&self.path)?;
        let mut map = self.read_map()?;
        let existed = map.remove(key).is_some();
        if existed {
            self.write_map(&map)?;
        }
        Ok(existed)
    }
}

/// Resolve the credential store for THIS run — THE one place the backend is
/// chosen, so identity tokens and wallet keys reach secrets identically.
///
/// The file, on every platform — see the module doc for why there is no second
/// one to choose between.
pub fn vault() -> Result<Box<dyn Vault>> {
    Ok(Box::new(FileVault::resolve()?))
}

/// The store key for one identity of one brand. `Identity` forbids `/` in
/// both components, so this composition is unambiguous and non-spoofable.
/// The subject the REFRESH CYCLE serializes on. What must be serialized is the
/// single-use refresh token, not the medium that holds it.
///
/// A SIBLING of the credential file, deliberately never the file itself.
/// `iam::store::active_token` holds this across read → refresh → store, and the
/// store goes through `FileVault::set`, which locks the credential file for its
/// own read-modify-write. `flock` is per OPEN FILE DESCRIPTION, so taking the
/// same lock file twice — same process, same thread, one call inside the other —
/// blocks forever against itself. That is measured, not theoretical: with both
/// on `credentials.lock`, `hanzo auth token` refreshed, SPENT its single-use
/// refresh token, and then hung in `set` before it could save the successor
/// (`lsof` showed two fds on one lock file; the stack was
/// active_token → store → set → Lock::acquire → flock). Killing it and running
/// again replayed the spent token, IAM revoked the whole rotation family, and
/// the user was back at a browser login — the exact hourly re-login this lock
/// was added to prevent.
///
/// Two subjects because there are two invariants: this one keeps two PROCESSES
/// from spending the same refresh token; the vault's keeps two WRITERS from
/// interleaving a read-modify-write of the credential map. They compose rather
/// than collide — a refresh ends IN a vault write, so it is still serialized
/// against every other writer.
pub fn lock_subject() -> std::path::PathBuf {
    refresh_subject(
        &FileVault::resolve()
            .map(|v| v.path)
            .unwrap_or_else(|_| std::path::PathBuf::from("credentials")),
    )
}

/// The refresh-cycle lock subject beside a credential file. PURE, so the
/// no-self-deadlock property is testable without touching the real data dir.
pub fn refresh_subject(credentials: &std::path::Path) -> std::path::PathBuf {
    credentials.with_file_name("refresh")
}

/// Per-identity-slot refresh lock subject beside `credentials`:
/// `…/refresh-<slot_tag>` (lock file `…/refresh-<slot_tag>.lock`).
///
/// Distinct from `credentials.lock` (so vault writes nest cleanly without
/// self-deadlock) and distinct across identities (so a slow refresh for one
/// account never stalls another).
pub fn refresh_subject_for(credentials: &std::path::Path, slot_tag: &str) -> std::path::PathBuf {
    credentials.with_file_name(format!("refresh-{slot_tag}"))
}

pub fn key(brand: &str, id: &Identity) -> String {
    format!("{brand}/{}/{}", id.owner, id.name)
}

/// Persist `tokens` for `id` under `brand`.
pub fn store(v: &dyn Vault, brand: &str, id: &Identity, tokens: &TokenSet) -> Result<()> {
    v.set(&key(brand, id), &serde_json::to_string(tokens)?)
}

/// Load the stored token set for one identity, if any.
pub fn load(v: &dyn Vault, brand: &str, id: &Identity) -> Result<Option<TokenSet>> {
    match v.get(&key(brand, id))? {
        Some(json) => Ok(Some(serde_json::from_str(&json)?)),
        None => Ok(None),
    }
}

/// Drop one identity's credential and hand back what was dropped.
///
/// THE one way a credential leaves the vault, and it RETURNS the token set
/// because a caller that destroys the local copy is the last thing that can tell
/// IAM to stop honouring it — deleting silently is how `logout` came to leave a
/// live 30-day refresh token on the server.
pub fn take(v: &dyn Vault, brand: &str, id: &Identity) -> Result<Option<TokenSet>> {
    let held = load(v, brand, id)?;
    v.remove(&key(brand, id))?;
    Ok(held)
}

/// The pre-multi-identity store key: the bare brand, one token per brand.
/// Read exactly once, by the forwards-only migration in `store`, which re-files
/// it and deletes it. Nothing else may read this — there is no dual-read path.
pub fn legacy_key(brand: &str) -> &str {
    brand
}

/// An in-memory vault for tests in this crate and its dependents.
pub mod memvault {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// An in-memory [`Vault`] standing in for the file in tests.
    #[derive(Default)]
    pub struct MemVault {
        entries: Mutex<BTreeMap<String, String>>,
    }

    impl MemVault {
        pub fn new() -> Self {
            Self::default()
        }

        /// Every key currently held — lets a test assert exactly which slots exist.
        pub fn keys(&self) -> Vec<String> {
            self.entries.lock().unwrap().keys().cloned().collect()
        }

        pub fn has(&self, key: &str) -> bool {
            self.entries.lock().unwrap().contains_key(key)
        }
    }

    impl Vault for MemVault {
        fn get(&self, key: &str) -> Result<Option<String>> {
            Ok(self.entries.lock().unwrap().get(key).cloned())
        }

        fn set(&self, key: &str, value: &str) -> Result<()> {
            self.entries
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn remove(&self, key: &str) -> Result<bool> {
            Ok(self.entries.lock().unwrap().remove(key).is_some())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::memvault::MemVault;
    use super::*;
    use crate::identity::testjwt::{jwt, sized_jwt};

    fn tokens(access: &str) -> TokenSet {
        TokenSet {
            access_token: access.to_string(),
            token_type: "Bearer".to_string(),
            refresh_token: None,
            id_token: None,
            expires_in: None,
            scope: None,
        }
    }

    // Keychain I/O itself is not exercised in unit tests (it would prompt /
    // require a session keyring); the value type's serde contract and the key
    // composition are what we must pin.
    #[test]
    fn debug_never_prints_a_token() {
        let held = TokenSet {
            access_token: "at-secret".into(),
            token_type: "Bearer".into(),
            refresh_token: Some("rt-secret".into()),
            id_token: Some("id-secret".into()),
            expires_in: Some(3600),
            scope: None,
        };
        let shown = format!("{held:?} {:?}", Some(&held));
        assert!(!shown.contains("secret"), "{shown}");
        assert!(
            shown.contains("<redacted>") && shown.contains("3600"),
            "{shown}"
        );
    }

    #[test]
    fn token_set_roundtrips_and_defaults_token_type() {
        let json = r#"{"access_token":"AT","refresh_token":"RT","expires_in":3600,"scope":"openid profile email"}"#;
        let t: TokenSet = serde_json::from_str(json).unwrap();
        assert_eq!(t.access_token, "AT");
        assert_eq!(t.token_type, "Bearer"); // defaulted when absent
        assert_eq!(t.refresh_token.as_deref(), Some("RT"));
        assert_eq!(t.expires_in, Some(3600));

        let back = serde_json::to_string(&t).unwrap();
        assert!(back.contains(r#""access_token":"AT""#));
        // None fields are omitted from the stored blob.
        assert!(!back.contains("id_token"));
    }

    #[test]
    fn the_key_is_brand_scoped_per_identity() {
        let admin = Identity::from_access_token(&jwt("admin", "z")).unwrap();
        let org = Identity::from_access_token(&jwt("hanzo", "z")).unwrap();
        assert_eq!(key("hanzo", &admin), "hanzo/admin/z");
        assert_eq!(key("hanzo", &org), "hanzo/hanzo/z");
        // The same identity on another brand is a different slot.
        assert_ne!(key("lux", &admin), key("hanzo", &admin));
    }

    /// The incident in one test: two identities of the SAME human coexist.
    #[test]
    fn two_identities_coexist_and_neither_clobbers_the_other() {
        let v = MemVault::new();
        let admin = Identity::from_access_token(&jwt("admin", "z")).unwrap();
        let org = Identity::from_access_token(&jwt("hanzo", "z")).unwrap();

        store(&v, "hanzo", &admin, &tokens("ADMIN_AT")).unwrap();
        store(&v, "hanzo", &org, &tokens("ORG_AT")).unwrap();

        assert_eq!(
            load(&v, "hanzo", &admin).unwrap().unwrap().access_token,
            "ADMIN_AT"
        );
        assert_eq!(
            load(&v, "hanzo", &org).unwrap().unwrap().access_token,
            "ORG_AT"
        );
        assert_eq!(v.keys(), vec!["hanzo/admin/z", "hanzo/hanzo/z"]);
    }

    #[test]
    fn deleting_one_identity_leaves_the_other_intact() {
        let v = MemVault::new();
        let admin = Identity::from_access_token(&jwt("admin", "z")).unwrap();
        let org = Identity::from_access_token(&jwt("hanzo", "z")).unwrap();
        store(&v, "hanzo", &admin, &tokens("ADMIN_AT")).unwrap();
        store(&v, "hanzo", &org, &tokens("ORG_AT")).unwrap();

        assert!(take(&v, "hanzo", &admin).unwrap().is_some());
        assert!(load(&v, "hanzo", &admin).unwrap().is_none());
        assert_eq!(
            load(&v, "hanzo", &org).unwrap().unwrap().access_token,
            "ORG_AT"
        );
        // Deleting what is already gone is not an error.
        assert!(take(&v, "hanzo", &admin).unwrap().is_none());
    }

    // ---- FileVault: the portable backend that makes "runs everywhere" true ----

    fn scratch_vault(tag: &str) -> (FileVault, std::path::PathBuf) {
        let p = std::env::temp_dir().join(format!(
            "hanzo-cred-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(crate::lock::lock_path(&p));
        (FileVault::at(p.clone()), p)
    }

    /// The fresh-install regression: on a brand-new machine the credential
    /// store's parent directory does not exist yet, and the FIRST `hanzo auth login`
    /// is the write that must create it. `FileVault::set` acquires the lock
    /// before writing, so the lock's own `create_dir_all` is what makes a clean
    /// `curl | sh` → `hanzo auth login` work. This shipped broken in v1.4.0.
    #[test]
    fn file_vault_set_creates_a_missing_parent_dir() {
        let dir = std::env::temp_dir().join(format!(
            "hanzo-fresh-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !dir.exists(),
            "the store's parent dir must be absent to start"
        );

        let path = dir.join("credentials");
        let v = FileVault::at(path.clone());
        // The very first write on a fresh machine — must not fail on a missing dir.
        v.set("hanzo/hanzo/z", "TOKEN").unwrap();
        assert_eq!(v.get("hanzo/hanzo/z").unwrap().as_deref(), Some("TOKEN"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_vault_roundtrips_get_set_remove() {
        let (v, p) = scratch_vault("roundtrip");
        assert!(v.get("k").unwrap().is_none(), "absent key reads None");
        v.set("k", "secret-value").unwrap();
        assert_eq!(v.get("k").unwrap().as_deref(), Some("secret-value"));
        assert!(v.remove("k").unwrap(), "remove reports it existed");
        assert!(v.get("k").unwrap().is_none());
        assert!(
            !v.remove("k").unwrap(),
            "removing what is gone is not an error"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// The clobber test: a second key must not erase the first. This is the whole
    /// reason `set` re-reads under the lock instead of writing a one-key file.
    #[test]
    fn file_vault_two_keys_coexist() {
        let (v, p) = scratch_vault("coexist");
        v.set("hanzo/admin/z", "ADMIN").unwrap();
        v.set("hanzo/hanzo/z", "ORG").unwrap();
        v.set("wallet:0xabc", "MNEMONIC").unwrap();
        assert_eq!(v.get("hanzo/admin/z").unwrap().as_deref(), Some("ADMIN"));
        assert_eq!(v.get("hanzo/hanzo/z").unwrap().as_deref(), Some("ORG"));
        assert_eq!(v.get("wallet:0xabc").unwrap().as_deref(), Some("MNEMONIC"));
        let _ = std::fs::remove_file(&p);
    }

    /// A secret file is owner-only or it is not a secret file. `private::write`
    /// pins `0600`; this proves the credential store inherits it.
    #[cfg(unix)]
    #[test]
    fn file_vault_is_owner_only() {
        let (v, p) = scratch_vault("mode");
        v.set("k", "s").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credential store must be 0600, got {mode:o}");
        let _ = std::fs::remove_file(&p);
    }

    /// The identity multi-slot invariant, proven on the FILE backend (not just
    /// `MemVault`): two identities of one human coexist and delete independently.
    /// This is the "headless fallback still works" property at unit level.
    #[test]
    fn file_vault_backs_the_full_identity_flow() {
        let (v, p) = scratch_vault("identity");
        let admin = Identity::from_access_token(&jwt("admin", "z")).unwrap();
        let org = Identity::from_access_token(&jwt("hanzo", "z")).unwrap();
        store(&v, "hanzo", &admin, &tokens("ADMIN_AT")).unwrap();
        store(&v, "hanzo", &org, &tokens("ORG_AT")).unwrap();
        assert_eq!(
            load(&v, "hanzo", &admin).unwrap().unwrap().access_token,
            "ADMIN_AT"
        );
        assert_eq!(
            load(&v, "hanzo", &org).unwrap().unwrap().access_token,
            "ORG_AT"
        );
        assert!(take(&v, "hanzo", &admin).unwrap().is_some());
        assert!(load(&v, "hanzo", &admin).unwrap().is_none());
        assert_eq!(
            load(&v, "hanzo", &org).unwrap().unwrap().access_token,
            "ORG_AT"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// An ML-DSA-65 access token is over 4.4 KB. The file store has no size limit
    /// to trip over; this holds it to that.
    #[test]
    fn file_vault_holds_an_ml_dsa_65_sized_token() {
        let (v, p) = scratch_vault("sized");
        let token = sized_jwt("hanzo", "z");
        let id = Identity::from_access_token(&token).unwrap();
        store(&v, "hanzo", &id, &tokens(&token)).unwrap();
        assert_eq!(load(&v, "hanzo", &id).unwrap().unwrap().access_token, token);
        let _ = std::fs::remove_file(&p);
    }

    /// Many `hanzo` processes, ONE credential file, each writing a DISTINCT key:
    /// every key must survive. Without the lock + re-read, a `set` would publish a
    /// map missing the keys written between its read and its write. `flock` is
    /// per-open-file-description, so independent threads faithfully stand in for
    /// separate invocations.
    #[test]
    fn file_vault_concurrent_writers_keep_each_others_keys() {
        let (_seed, p) = scratch_vault("race");
        const WRITERS: usize = 8;
        std::thread::scope(|s| {
            for i in 0..WRITERS {
                let p = p.clone();
                s.spawn(move || {
                    FileVault::at(p)
                        .set(&format!("hanzo/org{i}/z"), &format!("AT{i}"))
                        .unwrap();
                });
            }
        });
        let v = FileVault::at(p.clone());
        for i in 0..WRITERS {
            assert_eq!(
                v.get(&format!("hanzo/org{i}/z")).unwrap().as_deref(),
                Some(format!("AT{i}").as_str()),
                "lost a concurrent writer's key"
            );
        }
        let _ = std::fs::remove_file(&p);
    }

    /// THE hourly-re-login bug, as a deadlock rather than a 401.
    ///
    /// `iam::store::active_token` holds the refresh-cycle lock across
    /// read → refresh → store, and the store goes through `FileVault::set`,
    /// which takes its own lock. When both named `credentials.lock`, the inner
    /// acquire blocked on the outer one FOREVER — same process, same thread —
    /// after the single-use refresh token had already been spent. This asserts
    /// the two nest, with a watchdog, because a regression here does not fail a
    /// test, it hangs one.
    #[test]
    fn refresh_lock_nests_with_a_vault_write() {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join("credentials");
        assert_ne!(
            crate::lock::lock_path(&refresh_subject(&creds)),
            crate::lock::lock_path(&creds),
            "the refresh cycle and the vault write must not share one flock file"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        let c = creds.clone();
        std::thread::spawn(move || {
            // Exactly the nesting active_token performs.
            let _guard = crate::lock::Lock::acquire(&refresh_subject(&c)).unwrap();
            FileVault::at(c.clone()).set("hanzo/hanzo/z", "AT").unwrap();
            let _ = tx.send(FileVault::at(c).get("hanzo/hanzo/z").unwrap());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(v) => assert_eq!(
                v.as_deref(),
                Some("AT"),
                "the refreshed credential was not saved"
            ),
            Err(_) => panic!(
                "DEADLOCK: a vault write blocked on the refresh lock \
                              — a refresh would spend its token and never save the successor"
            ),
        }
    }

    /// The store lives beside `machine-id`, at `…/hanzo/credentials`.
    #[test]
    fn file_vault_default_location_is_the_data_dir() {
        let v = FileVault::resolve().unwrap();
        assert!(
            v.path.ends_with("hanzo/credentials"),
            "unexpected store path: {}",
            v.path.display()
        );
    }
}
