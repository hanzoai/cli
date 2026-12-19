//! Cloud's run-scoped credential takes precedence over inherited and stored keys.
//! The runner replaces the file atomically on renewal. A missing/empty file
//! ends this credential path; never fall back to a different identity.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

pub(crate) fn read(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path).context("cannot read run credential file")?;
    let token = raw.trim();
    if token.is_empty() {
        bail!("run credential file is empty");
    }
    Ok(token.to_owned())
}

pub(crate) fn current_with_path() -> Result<Option<(PathBuf, String)>> {
    std::env::var_os("HANZO_API_KEY_FILE")
        .map(|p| {
            let path = PathBuf::from(p);
            let token = read(&path)?;
            Ok((path, token))
        })
        .transpose()
}

pub(crate) fn current() -> Result<Option<String>> {
    Ok(current_with_path()?.map(|(_, token)| token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvGuard {
        fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
            let mut saved = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                saved.push((*k, std::env::var_os(k)));
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, prev) in self.saved.drain(..).rev() {
                match prev {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn reads_rotation_and_refuses_missing_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credential");
        assert!(read(&file).is_err());
        std::fs::write(&file, "first").unwrap();
        assert_eq!(read(&file).unwrap(), "first");
        let next = dir.path().join("next");
        std::fs::write(&next, "second\n").unwrap();
        std::fs::rename(next, &file).unwrap();
        assert_eq!(read(&file).unwrap(), "second");
        std::fs::write(&file, " ").unwrap();
        assert!(read(&file).is_err());
    }

    #[test]
    fn current_rereads_atomic_rotation_across_long_running_loop() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("run-token");
        let file_str = file.to_string_lossy().into_owned();
        let _guard = EnvGuard::set(&[
            ("HANZO_API_KEY_FILE", Some(&file_str)),
            ("HANZO_API_KEY", Some("stale-env-key")),
        ]);

        for generation in 0..8 {
            let tmp = dir.path().join(format!("run-token.tmp.{generation}"));
            let expected = format!("jwt-generation-{generation}");
            std::fs::write(&tmp, format!("  {expected}\n")).unwrap();
            std::fs::rename(&tmp, &file).unwrap();

            assert_eq!(current().unwrap().as_deref(), Some(expected.as_str()));
            let (got_path, got_token) = current_with_path().unwrap().unwrap();
            assert_eq!(got_path, file);
            assert_eq!(got_token, expected);
        }
    }

    #[test]
    fn current_fails_closed_when_file_missing_empty_or_removed_never_falling_back() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("missing-token");
        let file_str = file.to_string_lossy().into_owned();
        let _guard = EnvGuard::set(&[
            ("HANZO_API_KEY_FILE", Some(&file_str)),
            ("HANZO_API_KEY", Some("should-never-be-used")),
        ]);

        // Missing file -> Err (never Ok(None), never HANZO_API_KEY)
        assert!(current().is_err());

        // Present -> Ok(Some(token))
        std::fs::write(&file, "live-token").unwrap();
        assert_eq!(current().unwrap().as_deref(), Some("live-token"));

        // Emptied -> Err (fail closed)
        std::fs::write(&file, "   \n\t  ").unwrap();
        let err = current().unwrap_err().to_string();
        assert!(err.contains("empty"), "unexpected error: {err}");

        // Removed -> Err (fail closed)
        std::fs::remove_file(&file).unwrap();
        assert!(current().is_err());

        // Unset env var -> Ok(None) so non-confined callers proceed normally
        std::env::remove_var("HANZO_API_KEY_FILE");
        assert_eq!(current().unwrap(), None);
    }
}
