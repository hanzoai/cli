//! The workspace record of local datasets, `.hanzo/data/manifest.json`.
//!
//! What an earlier version wrote is read and shown only as far as it can show
//! it, and is left on disk as it was.

use anyhow::{Context, Result};
use audit::compared::Comparison;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::commands::provenance::{FileHashEntry, UNVERIFIED_LICENSE};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DatasetRecord {
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub file_count: usize,
    pub record_count: usize,
    pub license: String,
    #[serde(default)]
    pub license_detected: bool,
    #[serde(default)]
    pub files: Vec<FileHashEntry>,
    pub decontam_policy: String,
    #[serde(default = "default_true")]
    pub decontam_passed: bool,
    pub decontam_proof_sha256: Option<String>,
    pub registered_at: String,
    /// What the decontamination check had to compare; absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<Comparison>,
    /// `detected`, `declared` or `unknown`; absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_source: Option<String>,
    /// `PASS` or `NOT_MEASURED`, settled on every read.
    #[serde(default)]
    pub decontam_status: String,
}

impl DatasetRecord {
    /// What an older record claims is shown only as far as it can show it: a
    /// pass without counts was not measured, and an apache-2.0 nobody detected
    /// or recorded as declared may have been assumed.
    fn settle(&mut self) {
        let measured = self.decontam_passed && self.comparison.is_some_and(|c| c.measured());
        if !measured {
            self.decontam_passed = false;
            self.decontam_proof_sha256 = None;
            if !self.decontam_policy.starts_with("not measured") {
                self.decontam_policy = "not measured: no comparison on record".to_string();
            }
        }
        self.decontam_status = match self.comparison {
            Some(c) if c.is_exploratory() => "EXPLORATORY".to_string(),
            _ => status(measured, true).to_string(),
        };
        if self.license_source.is_none() {
            let assumed = |license: &str| license == "apache-2.0";
            if !self.license_detected && assumed(&self.license) {
                self.license = UNVERIFIED_LICENSE.to_string();
            }
            if !(self.license_detected && assumed(&self.license)) {
                for file in &mut self.files {
                    if assumed(&file.license) {
                        file.license = UNVERIFIED_LICENSE.to_string();
                    }
                }
            }
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DataManifest {
    pub version: u32,
    pub updated_at: String,
    pub entries: BTreeMap<String, DatasetRecord>,
    /// Entries as they stand on disk. One not replaced in this run is written
    /// back byte for byte.
    #[serde(skip)]
    originals: BTreeMap<String, Box<RawValue>>,
}

impl DataManifest {
    /// Record what this run made.
    pub fn record(&mut self, record: DatasetRecord) {
        self.originals.remove(&record.name);
        self.entries.insert(record.name.clone(), record);
    }
}

pub fn status(measured: bool, passed: bool) -> &'static str {
    match (measured, passed) {
        (false, _) => "NOT_MEASURED",
        (true, true) => "PASS",
        (true, false) => "FAIL",
    }
}

/// Canonical workspace manifest path: `.hanzo/data/manifest.json`
/// (overridable via `HANZO_DATA_MANIFEST` or `HANZO_DATA_REGISTRY`).
pub fn workspace_manifest_path() -> PathBuf {
    for var in ["HANZO_DATA_MANIFEST", "HANZO_DATA_REGISTRY"] {
        if let Ok(p) = std::env::var(var) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hanzo")
        .join("data")
        .join("manifest.json")
}

/// A manifest as read: each entry's own bytes.
#[derive(Deserialize)]
struct Stored {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    updated_at: String,
    entries: BTreeMap<String, Box<RawValue>>,
}

#[derive(Serialize)]
struct Written<'a> {
    version: u32,
    updated_at: &'a str,
    entries: BTreeMap<&'a str, Box<RawValue>>,
}

pub fn load_workspace_manifest(path: &Path) -> Result<DataManifest> {
    let empty = DataManifest {
        version: 1,
        ..DataManifest::default()
    };
    if !path.is_file() {
        return Ok(empty);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading dataset manifest {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(empty);
    }
    let parsing = || format!("parsing dataset manifest {}", path.display());
    let stored = match serde_json::from_str::<Stored>(&raw) {
        Ok(stored) => stored,
        // The older flat map of name to record.
        Err(_) => Stored {
            version: 1,
            updated_at: String::new(),
            entries: serde_json::from_str(&raw).with_context(parsing)?,
        },
    };
    let mut manifest = DataManifest {
        version: stored.version,
        updated_at: stored.updated_at,
        ..DataManifest::default()
    };
    for (name, raw) in stored.entries {
        let mut record: DatasetRecord = serde_json::from_str(raw.get()).with_context(parsing)?;
        record.settle();
        manifest.entries.insert(name.clone(), record);
        manifest.originals.insert(name, raw);
    }
    Ok(manifest)
}

pub fn save_workspace_manifest(path: &Path, manifest: &mut DataManifest) -> Result<()> {
    manifest.version = 1;
    manifest.updated_at = Utc::now().to_rfc3339();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut entries = BTreeMap::new();
    for (name, record) in &manifest.entries {
        let raw = match manifest.originals.get(name) {
            Some(raw) => raw.clone(),
            None => RawValue::from_string(serde_json::to_string_pretty(record)?)?,
        };
        entries.insert(name.as_str(), raw);
    }
    let body = serde_json::to_string_pretty(&Written {
        version: manifest.version,
        updated_at: &manifest.updated_at,
        entries,
    })?;
    std::fs::write(path, body)
        .with_context(|| format!("writing dataset manifest {}", path.display()))
}
