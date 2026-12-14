//! Stored consent for what `hanzo eval --submit` may transmit. Private by default.
//!
//! Every question is answered by re-reading the stored record at the moment of
//! asking, so a revocation takes effect before the next byte is sent. An absent
//! record grants nothing; an unreadable one is an error, never a grant.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    /// Publish verified results (`POST /v1/research/grants`)
    Publish,
    /// Share raw sample outputs
    ShareRaw,
    /// Participate in training
    Training,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Record {
    publish_results: bool,
    share_raw_samples: bool,
    participate_in_training: bool,
}

impl Record {
    fn slot(&mut self, s: Scope) -> &mut bool {
        match s {
            Scope::Publish => &mut self.publish_results,
            Scope::ShareRaw => &mut self.share_raw_samples,
            Scope::Training => &mut self.participate_in_training,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf) -> Store {
        Store { path }
    }

    pub fn default_path() -> Result<Store> {
        Ok(Store::new(
            crate::commands::participation::data_dir()?.join("eval-consent.json"),
        ))
    }

    fn read(&self) -> Result<Record> {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("consent record {} is unreadable", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
            Err(e) => bail!("reading consent record {}: {e}", self.path.display()),
        }
    }

    /// Whether `scope` is granted right now.
    pub fn allows(&self, scope: Scope) -> Result<bool> {
        Ok(*self.read()?.slot(scope))
    }

    pub fn set(&self, scope: Scope, granted: bool) -> Result<()> {
        let mut r = self.read()?;
        *r.slot(scope) = granted;
        std::fs::write(&self.path, serde_json::to_vec_pretty(&r)?)
            .with_context(|| format!("writing consent record {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_by_default_and_scopes_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path().join("c.json"));
        for sc in [Scope::Publish, Scope::ShareRaw, Scope::Training] {
            assert!(!s.allows(sc).unwrap());
        }
        s.set(Scope::Publish, true).unwrap();
        assert!(s.allows(Scope::Publish).unwrap());
        assert!(!s.allows(Scope::ShareRaw).unwrap());
        assert!(!s.allows(Scope::Training).unwrap());
        s.set(Scope::Publish, false).unwrap();
        assert!(!s.allows(Scope::Publish).unwrap());
    }

    #[test]
    fn unreadable_record_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(Store::new(p).allows(Scope::Publish).is_err());
    }
}
