//! What a local file or directory is: its SHA-256, its rows and the licence it
//! carries. A licence that cannot be detected is `unknown`, which no gate
//! accepts.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The licence of a file that declares none.
pub const UNKNOWN_LICENSE: &str = "unknown";
/// An `apache-2.0` recorded by an earlier version, which wrote the same for a
/// file that declared none. No gate accepts it either.
pub const UNVERIFIED_LICENSE: &str = "unverified (declared or assumed)";

/// Allowed permissive SPDX licenses for trainable/publishable corpora (case-insensitive).
pub const ALLOWED_LICENSES: &[&str] = &[
    "apache-2.0",
    "mit",
    "bsd-2-clause",
    "bsd-3-clause",
    "cc-by-4.0",
    "cc-by-sa-4.0",
    "cc0-1.0",
    "isc",
    "mpl-2.0",
    "unlicense",
    "proprietary-internal",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileHashEntry {
    pub rel_path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub record_count: usize,
    pub license: String,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn validate_license(license: &str) -> Result<String> {
    let norm = license.trim().to_ascii_lowercase();
    if norm.starts_with("unverified") {
        bail!(
            "licence unverified: an earlier version recorded apache-2.0 without saying whether \
             it was detected; register it again with --license <SPDX>"
        );
    }
    if norm.is_empty() || !ALLOWED_LICENSES.contains(&norm.as_str()) {
        bail!(
            "unsupported or non-permissive SPDX license {license:?}; allowed: {}",
            ALLOWED_LICENSES.join(", ")
        );
    }
    Ok(norm)
}

fn detect_license_in_text(text: &str) -> Option<String> {
    for line in text.lines().take(64) {
        if let Some(idx) = line.find("SPDX-License-Identifier:") {
            let rest = line[idx + "SPDX-License-Identifier:".len()..].trim();
            let token = rest
                .split(|c: char| c.is_whitespace() || matches!(c, '*' | '/' | ';' | ','))
                .find(|s| !s.is_empty());
            if let Some(t) = token {
                return Some(t.to_ascii_lowercase());
            }
        }
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.contains("\"license\"") {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(lic) = v
                    .get("license")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(lic.to_ascii_lowercase());
                }
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("apache license") && lower.contains("version 2.0") {
        return Some("apache-2.0".to_string());
    }
    if lower.contains("mit license")
        || lower.contains("permission is hereby granted, free of charge")
    {
        return Some("mit".to_string());
    }
    if lower.contains("creative commons attribution 4.0") || lower.contains("cc-by-4.0") {
        return Some("cc-by-4.0".to_string());
    }
    if lower.contains("cc0 1.0 universal") || lower.contains("cc0-1.0") {
        return Some("cc0-1.0".to_string());
    }
    if lower.contains("gnu general public license") {
        return Some("gpl-3.0".to_string());
    }
    if lower.contains("gnu affero general public license") {
        return Some("agpl-3.0".to_string());
    }
    if lower.contains("bsd 3-clause") {
        return Some("bsd-3-clause".to_string());
    }
    if lower.contains("bsd 2-clause") {
        return Some("bsd-2-clause".to_string());
    }
    None
}

/// Detect SPDX license from a file, its enclosing directory's LICENSE file, or JSON records.
pub fn detect_spdx_license(path: &Path) -> Option<String> {
    if path.is_dir() {
        for cand in ["LICENSE", "LICENSE.txt", "LICENSE.md", "COPYING"] {
            let p = path.join(cand);
            if p.is_file() {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    if let Some(lic) = detect_license_in_text(&txt) {
                        return Some(lic);
                    }
                }
            }
        }
        let mut files = Vec::new();
        if collect_files(path, &mut files).is_ok() {
            for f in files {
                if let Ok(bytes) = std::fs::read(&f) {
                    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]);
                    if let Some(lic) = detect_license_in_text(&head) {
                        return Some(lic);
                    }
                }
            }
        }
        return None;
    }
    if path.is_file() {
        if let Ok(bytes) = std::fs::read(path) {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]);
            if let Some(lic) = detect_license_in_text(&head) {
                return Some(lic);
            }
        }
        if let Some(parent) = path.parent() {
            for cand in ["LICENSE", "LICENSE.txt", "LICENSE.md"] {
                let p = parent.join(cand);
                if p.is_file() {
                    if let Ok(txt) = std::fs::read_to_string(&p) {
                        if let Some(lic) = detect_license_in_text(&txt) {
                            return Some(lic);
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot stat dataset path {}", path.display()))?;
    if meta.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .with_context(|| format!("reading directory {}", path.display()))?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .collect();
        entries.sort();
        for entry in entries {
            let name = entry
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.starts_with('.') {
                continue;
            }
            collect_files(&entry, out)?;
        }
        return Ok(());
    }
    bail!("{} is neither a file nor a directory", path.display());
}

pub struct PathStats {
    pub sha256: String,
    pub size_bytes: u64,
    pub file_count: usize,
    pub record_count: usize,
    pub files: Vec<FileHashEntry>,
    pub license_buckets: BTreeMap<String, usize>,
}

/// Deterministic content SHA-256, per-file hashes, record count, and license buckets across a file or directory.
pub fn hash_dataset_path(path: &Path) -> Result<PathStats> {
    let mut files = Vec::new();
    collect_files(path, &mut files)?;
    if files.is_empty() {
        bail!("dataset path {} contains no files", path.display());
    }
    files.sort();
    let dir_license = if path.is_dir() {
        detect_spdx_license(path)
    } else {
        None
    };
    let mut hasher = Sha256::new();
    let mut size_bytes = 0u64;
    let mut record_count = 0usize;
    let mut file_entries = Vec::with_capacity(files.len());
    let mut license_buckets: BTreeMap<String, usize> = BTreeMap::new();

    for file in &files {
        let bytes = std::fs::read(file)
            .with_context(|| format!("reading dataset file {}", file.display()))?;
        let file_sha = sha256_hex(&bytes);
        size_bytes += bytes.len() as u64;
        let rel = if files.len() > 1 {
            file.strip_prefix(path)
                .unwrap_or(file)
                .display()
                .to_string()
        } else {
            file.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("data")
                .to_string()
        };
        if files.len() > 1 {
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(&bytes);
        let text = String::from_utf8_lossy(&bytes);
        let rows = text.lines().filter(|l| !l.trim().is_empty()).count();
        record_count += rows;
        let file_lic = detect_license_in_text(&text[..text.len().min(8192)])
            .or_else(|| dir_license.clone())
            .unwrap_or_else(|| UNKNOWN_LICENSE.to_string());
        *license_buckets.entry(file_lic.clone()).or_insert(0) += 1;
        file_entries.push(FileHashEntry {
            rel_path: rel,
            sha256: file_sha,
            size_bytes: bytes.len() as u64,
            record_count: rows,
            license: file_lic,
        });
    }
    let mut sha = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(sha, "{b:02x}");
    }
    Ok(PathStats {
        sha256: sha,
        size_bytes,
        file_count: files.len(),
        record_count,
        files: file_entries,
        license_buckets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn license_allowlist_and_spdx_detection() {
        assert_eq!(validate_license("Apache-2.0").unwrap(), "apache-2.0");
        assert!(validate_license("unknown-license").is_err());
        assert!(validate_license("gpl-3.0").is_err());

        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("doc.txt");
        std::fs::write(&f, "// SPDX-License-Identifier: MIT\nhello world\n").unwrap();
        assert_eq!(detect_spdx_license(&f).as_deref(), Some("mit"));
    }
}
