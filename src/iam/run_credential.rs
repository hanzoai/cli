//! Cloud's run-scoped credential takes precedence over inherited and stored keys.
//! The runner replaces the file atomically on renewal. A missing/empty file
//! ends this credential path; never fall back to a different identity.

use anyhow::{bail, Context, Result};
use std::path::Path;

pub(crate) fn read(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path).context("cannot read run credential file")?;
    let token = raw.trim();
    if token.is_empty() {
        bail!("run credential file is empty");
    }
    Ok(token.to_owned())
}

pub(crate) fn current() -> Result<Option<String>> {
    std::env::var_os("HANZO_API_KEY_FILE")
        .map(|p| read(Path::new(&p)))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
