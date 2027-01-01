//! The local package registry under `.hanzo/memory/` and the `.hmem` container.

use super::*;
use serde_json::value::RawValue;

// ── Local HMEM Package Registry (`.hanzo/memory/`) ───────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalMemoryPackage {
    pub name: String,
    pub path: String,
    pub manifest_path: String,
    pub domain: String,
    pub quant: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_model_sha256: Option<String>,
    pub dataset_sha256: String,
    pub license: String,
    pub decontam_policy: String,
    pub decontam_passed: bool,
    /// Empty when nothing was compared: earlier versions of this program read
    /// the field as text and fail on anything else.
    pub decontam_proof_sha256: String,
    #[serde(default)]
    pub mounted_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_engine_url: Option<String>,
    pub built_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<Comparison>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_source: Option<String>,
    /// `PASS` or `NOT_MEASURED`, settled on every read.
    #[serde(default)]
    pub decontam_status: String,
}

impl LocalMemoryPackage {
    /// As for a dataset record: no pass without counts, and an older apache-2.0
    /// may have been assumed.
    fn settle(&mut self) {
        let measured = self.decontam_passed && self.comparison.is_some_and(|c| c.measured());
        if !measured {
            self.decontam_passed = false;
            self.decontam_proof_sha256.clear();
        }
        self.decontam_status = match self.comparison {
            Some(c) if c.is_exploratory() => "EXPLORATORY".to_string(),
            _ => status(measured).to_string(),
        };
        if self.license_source.is_none() && self.license == "apache-2.0" {
            self.license = UNVERIFIED_LICENSE.to_string();
        }
    }
}

pub(super) fn status(measured: bool) -> &'static str {
    if measured {
        "PASS"
    } else {
        "NOT_MEASURED"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalMemoryRegistry {
    pub version: u32,
    pub updated_at: String,
    pub packages: BTreeMap<String, LocalMemoryPackage>,
    /// Packages as they stand on disk.
    #[serde(skip)]
    originals: BTreeMap<String, Box<RawValue>>,
}

pub fn local_memory_store_dir() -> PathBuf {
    if let Ok(d) = std::env::var("HANZO_MEMORY_STORE_DIR") {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hanzo")
        .join("memory")
}

pub fn local_memory_registry_path() -> PathBuf {
    local_memory_store_dir().join("registry.json")
}

pub fn local_memory_mounts_path() -> PathBuf {
    local_memory_store_dir().join("mounts.json")
}

/// A registry as read: each package's own bytes.
#[derive(Deserialize)]
struct Stored {
    version: u32,
    updated_at: String,
    packages: BTreeMap<String, Box<RawValue>>,
}

#[derive(Serialize)]
struct Written<'a> {
    version: u32,
    updated_at: &'a str,
    packages: BTreeMap<&'a str, Box<RawValue>>,
}

pub fn load_local_registry() -> Result<LocalMemoryRegistry> {
    let path = local_memory_registry_path();
    let empty = LocalMemoryRegistry {
        version: 1,
        ..LocalMemoryRegistry::default()
    };
    if !path.is_file() {
        return Ok(empty);
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading local memory registry {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(empty);
    }
    let parsing = || format!("parsing local memory registry {}", path.display());
    let stored: Stored = serde_json::from_str(&raw).with_context(parsing)?;
    let mut registry = LocalMemoryRegistry {
        version: stored.version,
        updated_at: stored.updated_at,
        ..LocalMemoryRegistry::default()
    };
    for (name, raw) in stored.packages {
        let mut package: LocalMemoryPackage =
            serde_json::from_str(raw.get()).with_context(parsing)?;
        package.settle();
        registry.packages.insert(name.clone(), package);
        registry.originals.insert(name, raw);
    }
    Ok(registry)
}

/// A package's bytes for disk. One this run did not make keeps what it says
/// about its certificate and licence; only where it is mounted may change.
fn stored(package: &LocalMemoryPackage, original: Option<&RawValue>) -> Result<Box<RawValue>> {
    if let Some(original) = original {
        let mut before: LocalMemoryPackage = serde_json::from_str(original.get())?;
        before.settle();
        if before == *package {
            return Ok(original.to_owned());
        }
        let mounts_only = LocalMemoryPackage {
            mounted_models: package.mounted_models.clone(),
            mount_engine_url: package.mount_engine_url.clone(),
            ..before
        } == *package;
        if mounts_only {
            let mut value: Value = serde_json::from_str(original.get())?;
            value["mounted_models"] = json!(package.mounted_models);
            match &package.mount_engine_url {
                Some(url) => value["mount_engine_url"] = json!(url),
                None => {
                    if let Some(object) = value.as_object_mut() {
                        object.remove("mount_engine_url");
                    }
                }
            }
            return Ok(RawValue::from_string(serde_json::to_string_pretty(
                &value,
            )?)?);
        }
    }
    Ok(RawValue::from_string(serde_json::to_string_pretty(
        package,
    )?)?)
}

pub(super) fn save_local_registry(reg: &mut LocalMemoryRegistry) -> Result<()> {
    reg.version = 1;
    reg.updated_at = Utc::now().to_rfc3339();
    let path = local_memory_registry_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut packages = BTreeMap::new();
    for (name, package) in &reg.packages {
        let original = reg.originals.get(name).map(|raw| &**raw);
        packages.insert(name.as_str(), stored(package, original)?);
    }
    let body = serde_json::to_string_pretty(&Written {
        version: reg.version,
        updated_at: &reg.updated_at,
        packages,
    })?;
    std::fs::write(&path, body)
        .with_context(|| format!("writing local memory registry {}", path.display()))
}

pub(super) fn sync_local_mounts_config(reg: &LocalMemoryRegistry) -> Result<()> {
    let path = local_memory_mounts_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut mounts = Vec::new();
    for pkg in reg.packages.values() {
        for model in &pkg.mounted_models {
            mounts.push(json!({
                "name": pkg.name,
                "model": model,
                "path": pkg.path,
                "sha256": pkg.sha256,
                "quant": pkg.quant,
                "engine_url": pkg.mount_engine_url,
            }));
        }
    }
    let doc = json!({
        "version": 1,
        "updated_at": Utc::now().to_rfc3339(),
        "mounts": mounts,
    });
    std::fs::write(&path, serde_json::to_string_pretty(&doc)?)
        .with_context(|| format!("writing local HMEM mount config {}", path.display()))
}

#[derive(Debug, Clone)]
pub(crate) struct ValidatedHmem {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub version: u32,
    pub payload_len: u64,
    pub metadata: Value,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(super) fn non_empty_opt(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

pub(super) fn normalize_sha256(raw: &str, field: &str) -> Result<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{field} must be a 64-character hex SHA-256 digest (got {raw:?})");
    }
    Ok(hex.to_ascii_lowercase())
}

pub(super) fn validate_slug(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.starts_with('.')
        || s.ends_with('.')
        || s.contains("..")
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        bail!("invalid {field} {raw:?}");
    }
    Ok(s.to_string())
}

pub(super) fn validate_bank_id(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.contains('/')
        || s.contains('\\')
        || s.contains("..")
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        bail!("invalid bank_id {raw:?}");
    }
    Ok(s.to_string())
}

pub(super) fn validate_tx_hash(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) else {
        bail!("{field} must be a 0x-prefixed 32-byte transaction hash (got {raw:?})");
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{field} must be a 0x-prefixed 64-hex transaction hash (got {raw:?})");
    }
    Ok(format!("0x{}", hex.to_ascii_lowercase()))
}

pub(super) fn validate_wei(raw: &str, field: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        bail!("{field} must be a non-negative base-10 integer in wei (got {raw:?})");
    }
    Ok(s.to_string())
}

pub(super) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Strictly validate `.hmem` binary framing (`HMEM` magic + LE u32 v1 + LE u64 len + JSON object)
/// and compute its lowercase SHA-256 digest.
pub(crate) fn validate_hmem_bytes(bytes: Vec<u8>, label: &str) -> Result<ValidatedHmem> {
    if bytes.len() < 16 {
        bail!(
            "{label} is not a valid .hmem file: truncated header ({} bytes)",
            bytes.len()
        );
    }
    if &bytes[..4] != HMEM_MAGIC {
        bail!(
            "{label} is not a valid .hmem file: bad magic {:?} (expected b\"HMEM\")",
            &bytes[..4]
        );
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().expect("4-byte version"));
    if version != HMEM_VERSION {
        bail!("{label}: unsupported .hmem version {version} (expected {HMEM_VERSION})");
    }
    let payload_len = u64::from_le_bytes(bytes[8..16].try_into().expect("8-byte length"));
    if payload_len == 0 || payload_len > MAX_HMEM_PAYLOAD_BYTES as u64 {
        bail!("{label}: invalid .hmem payload length {payload_len}");
    }
    let end = 16usize
        .checked_add(payload_len as usize)
        .ok_or_else(|| anyhow::anyhow!("{label}: .hmem payload length overflow"))?;
    if end > bytes.len() {
        bail!(
            "{label}: declared payload {payload_len} bytes exceeds file size {} bytes",
            bytes.len()
        );
    }
    let metadata: Value = serde_json::from_slice(&bytes[16..end])
        .with_context(|| format!("{label}: .hmem payload is not valid JSON"))?;
    if !metadata.is_object() {
        bail!("{label}: .hmem payload root must be a JSON object");
    }
    let sha256 = sha256_hex(&bytes);
    Ok(ValidatedHmem {
        bytes,
        sha256,
        version,
        payload_len,
        metadata,
    })
}

pub(crate) fn validate_hmem_file(path: &Path) -> Result<ValidatedHmem> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read .hmem file '{}'", path.display()))?;
    if !meta.is_file() {
        bail!("'{}' is not a regular file", path.display());
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed reading .hmem file '{}'", path.display()))?;
    validate_hmem_bytes(bytes, &path.display().to_string())
}
