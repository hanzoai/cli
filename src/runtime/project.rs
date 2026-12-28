//! `hanzo.toml` project discovery, strict schema validation, default inheritance,
//! scaffolding, and automatic reproducible Science Ledger pinning.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::runtime::target::{parse_exec_target, parse_vram_gib, ExecTarget};

pub const PROJECT_FILE: &str = "hanzo.toml";

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub project: ProjectSection,
    pub model: ModelSection,
    pub compute: ComputeSection,
    pub science: ScienceSection,
    pub learning: LearningSection,
    pub budget: BudgetSection,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectSection {
    pub name: Option<String>,
    pub org: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ModelSection {
    pub name: Option<String>,
    pub source: Option<String>,
    pub revision: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ComputeSection {
    pub target: Option<String>,
    pub prefer: Vec<String>,
    pub vram: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ScienceSection {
    #[serde(default = "default_true")]
    pub ledger: bool,
    pub benchmarks: Vec<String>,
    pub protect: Vec<String>,
}

impl Default for ScienceSection {
    fn default() -> Self {
        Self {
            ledger: true,
            benchmarks: Vec::new(),
            protect: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct LearningSection {
    #[serde(default = "default_true")]
    pub memory: bool,
    #[serde(default = "default_true")]
    pub decontamination: bool,
    pub licenses: Vec<String>,
}

impl Default for LearningSection {
    fn default() -> Self {
        Self {
            memory: true,
            decontamination: true,
            licenses: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetSection {
    pub max_usd: Option<f64>,
}

/// Discovered and validated `hanzo.toml` project along with its canonical SHA-256 digest.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedProject {
    pub path: PathBuf,
    pub root: PathBuf,
    pub config: ProjectConfig,
    pub config_sha256: String,
}

/// Automatic reproducibility provenance pinned into `PlacementPlan`, `RunReceipt`,
/// and Science Ledger payloads whenever `[science].ledger = true`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReproducibilityPin {
    pub config_sha256: String,
    pub model: Option<String>,
    pub model_revision: Option<String>,
    pub weight_sha256: Option<String>,
    pub dataset_sha256: Option<String>,
    pub harness_version: String,
    pub cli_version: String,
    pub git_commit: Option<String>,
}

impl ProjectConfig {
    /// Validate every configured field fail-closed.
    pub fn validate(&self) -> Result<()> {
        if let Some(name) = &self.project.name {
            if name.trim().is_empty() {
                bail!("[project].name in hanzo.toml must not be empty");
            }
        }
        if let Some(org) = &self.project.org {
            if org.trim().is_empty() {
                bail!("[project].org in hanzo.toml must not be empty");
            }
        }
        if let Some(model) = &self.model.name {
            if model.trim().is_empty() {
                bail!("[model].name in hanzo.toml must not be empty");
            }
        }
        if let Some(target) = &self.compute.target {
            parse_exec_target(target)
                .with_context(|| format!("invalid [compute].target {target:?} in hanzo.toml"))?;
        }
        for pref in &self.compute.prefer {
            parse_exec_target(pref).with_context(|| {
                format!("invalid [compute].prefer entry {pref:?} in hanzo.toml")
            })?;
        }
        if let Some(vram) = &self.compute.vram {
            parse_vram_gib(vram)
                .with_context(|| format!("invalid [compute].vram {vram:?} in hanzo.toml"))?;
        }
        if let Some(max_usd) = self.budget.max_usd {
            if !max_usd.is_finite() || max_usd <= 0.0 {
                bail!("[budget].max_usd in hanzo.toml must be > 0 (got {max_usd})");
            }
        }
        for b in &self.science.benchmarks {
            if b.trim().is_empty() {
                bail!("[science].benchmarks in hanzo.toml must not contain empty entries");
            }
        }
        for p in &self.science.protect {
            if p.trim().is_empty() {
                bail!("[science].protect in hanzo.toml must not contain empty entries");
            }
        }
        Ok(())
    }

    pub fn compute_target(&self) -> Result<Option<ExecTarget>> {
        self.compute
            .target
            .as_deref()
            .map(parse_exec_target)
            .transpose()
    }

    pub fn compute_vram_gib(&self) -> Result<Option<u64>> {
        self.compute.vram.as_deref().map(parse_vram_gib).transpose()
    }

    /// Canonical SHA-256 hex digest over the normalized deterministic JSON
    /// representation of `ProjectConfig`.
    pub fn canonical_sha256(&self) -> Result<String> {
        let canonical = serde_json::to_vec(self)
            .map_err(|e| anyhow!("serializing canonical hanzo.toml representation: {e}"))?;
        Ok(hex_sha256(&canonical))
    }
}

impl LoadedProject {
    /// Capture an automatic `ReproducibilityPin` when `science.ledger = true`.
    /// Returns `None` when `science.ledger = false`.
    pub fn reproducibility_pin(
        &self,
        effective_model: Option<&str>,
        dataset_path: Option<&Path>,
    ) -> Option<ReproducibilityPin> {
        if !self.config.science.ledger {
            return None;
        }
        let model = effective_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.config
                    .model
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        let model_revision = self
            .config
            .model
            .revision
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let weight_sha256 = std::env::var("HANZO_WEIGHT_SHA256")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let dataset_sha256 = dataset_path
            .filter(|p| p.is_file())
            .and_then(|p| sha256_file(p).ok());
        let git_commit = read_git_head_commit(&self.root);
        let cli_version = env!("CARGO_PKG_VERSION").to_string();

        Some(ReproducibilityPin {
            config_sha256: self.config_sha256.clone(),
            model,
            model_revision,
            weight_sha256,
            dataset_sha256,
            harness_version: format!("hanzo-cli/{cli_version}"),
            cli_version,
            git_commit,
        })
    }
}

/// Parse and strictly validate a `hanzo.toml` string.
pub fn parse_project_str(raw: &str) -> Result<(ProjectConfig, String)> {
    let config: ProjectConfig =
        toml::from_str(raw).context("parsing hanzo.toml (check schema and field names)")?;
    config.validate()?;
    let sha = config.canonical_sha256()?;
    Ok((config, sha))
}

/// Walk up parent directories from `start_dir` to find `hanzo.toml`, stopping at
/// the filesystem root. Parses strictly, validates `[compute].vram` and
/// `[budget].max_usd > 0`, and computes canonical `config_sha256`.
pub fn discover_project(start_dir: &Path) -> Result<Option<LoadedProject>> {
    let base = if start_dir.is_file() {
        start_dir.parent().unwrap_or(start_dir)
    } else {
        start_dir
    };
    let resolved = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    for dir in resolved.ancestors() {
        let candidate = dir.join(PROJECT_FILE);
        if candidate.is_file() {
            let raw = std::fs::read_to_string(&candidate)
                .with_context(|| format!("reading {}", candidate.display()))?;
            let (config, config_sha256) = parse_project_str(&raw)
                .with_context(|| format!("validating {}", candidate.display()))?;
            return Ok(Some(LoadedProject {
                path: candidate,
                root: dir.to_path_buf(),
                config,
                config_sha256,
            }));
        }
    }
    Ok(None)
}

/// The benchmark this project's `hanzo.toml` declares, when it declares exactly
/// one. A measured run names it; with several there is no telling which.
pub fn declared_benchmark() -> Option<String> {
    let project = discover_cwd_project().ok().flatten()?;
    match project.config.science.benchmarks.as_slice() {
        [one] => Some(one.trim().to_string()),
        _ => None,
    }
}

/// Discover `hanzo.toml` starting from the current working directory.
pub fn discover_cwd_project() -> Result<Option<LoadedProject>> {
    let cwd = std::env::current_dir().context("reading current working directory")?;
    discover_project(&cwd)
}

/// Render a clean starter `hanzo.toml` for a project directory.
pub fn render_default_hanzo_toml(project_name: &str, org: Option<&str>) -> String {
    let clean_name = project_name.trim();
    let name = if clean_name.is_empty() {
        "hanzo-project"
    } else {
        clean_name
    };
    let org_val = org
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("hanzo");
    let escaped_name = name.replace('\\', "\\\\").replace('"', "\\\"");
    let escaped_org = org_val.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        r#"[project]
name = "{escaped_name}"
org = "{escaped_org}"

[model]
name = "zen7"
source = "huggingface"

[compute]
target = "auto"
prefer = ["dgx", "evo", "local"]
vram = "64GB"

[science]
ledger = true
benchmarks = ["gpqa", "aime", "swe-bench"]
protect = ["reasoning", "coding", "language"]

[learning]
memory = true
decontamination = true
licenses = ["Apache-2.0", "MIT"]

[budget]
max_usd = 100
"#
    )
}

/// Scaffold `hanzo.toml` inside `dir`. Refuses overwriting an existing
/// `hanzo.toml` unless `force` is true.
pub fn scaffold_hanzo_toml(dir: &Path, project_name: Option<&str>, force: bool) -> Result<PathBuf> {
    let path = dir.join(PROJECT_FILE);
    if path.exists() && !force {
        bail!(
            "{} already exists — pass --force to overwrite",
            path.display()
        );
    }
    let derived_name = project_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::fs::canonicalize(dir)
                .ok()
                .as_deref()
                .unwrap_or(dir)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "hanzo-project".to_string());
    let content = render_default_hanzo_toml(&derived_name, None);
    // Self-verify the rendered TOML against our strict parser before writing.
    parse_project_str(&content).context("validating generated hanzo.toml")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating directory {}", dir.display()))?;
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

/// Pure-Rust, zero-subprocess Git HEAD commit reader supporting normal repos,
/// detached HEADs, worktree `.git` pointer files, and `packed-refs`.
fn read_git_head_commit(start: &Path) -> Option<String> {
    let git_dir = find_git_dir(start)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(ref_name) = head.strip_prefix("ref:").map(str::trim) {
        if let Ok(raw) = std::fs::read_to_string(git_dir.join(ref_name)) {
            let sha = raw.trim();
            if is_hex_commit(sha) {
                return Some(sha.to_string());
            }
        }
        // Check commondir for worktrees, then packed-refs.
        let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map(|c| git_dir.join(c.trim()))
            .unwrap_or_else(|| git_dir.clone());
        if let Ok(raw) = std::fs::read_to_string(common_dir.join(ref_name)) {
            let sha = raw.trim();
            if is_hex_commit(sha) {
                return Some(sha.to_string());
            }
        }
        if let Ok(packed) = std::fs::read_to_string(common_dir.join("packed-refs")) {
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((sha, name)) = line.split_once(' ') {
                    if name.trim() == ref_name && is_hex_commit(sha.trim()) {
                        return Some(sha.trim().to_string());
                    }
                }
            }
        }
        None
    } else if is_hex_commit(head) {
        Some(head.to_string())
    } else {
        None
    }
}

fn find_git_dir(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&dot_git) {
                if let Some(rel) = raw.trim().strip_prefix("gitdir:").map(str::trim) {
                    let p = PathBuf::from(rel);
                    return Some(if p.is_absolute() { p } else { dir.join(p) });
                }
            }
        }
    }
    None
}

fn is_hex_commit(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TOML: &str = r#"
[project]
name = "zen7"
org = "hanzo"

[model]
name = "zen7"
source = "huggingface"
revision = "rev-2026-main"

[compute]
target = "auto"
prefer = ["dgx", "evo", "local"]
vram = "64GB"

[science]
ledger = true
benchmarks = ["gpqa", "aime", "swe-bench"]
protect = ["reasoning", "coding", "language"]

[learning]
memory = true
decontamination = true
licenses = ["Apache-2.0", "MIT"]

[budget]
max_usd = 100
"#;

    #[test]
    fn parses_exact_hanzo_toml_schema_and_computes_deterministic_sha256() {
        let (cfg, sha1) = parse_project_str(SAMPLE_TOML).unwrap();
        assert_eq!(cfg.project.name.as_deref(), Some("zen7"));
        assert_eq!(cfg.project.org.as_deref(), Some("hanzo"));
        assert_eq!(cfg.model.name.as_deref(), Some("zen7"));
        assert_eq!(cfg.model.source.as_deref(), Some("huggingface"));
        assert_eq!(cfg.model.revision.as_deref(), Some("rev-2026-main"));
        assert_eq!(cfg.compute.target.as_deref(), Some("auto"));
        assert_eq!(cfg.compute.prefer, vec!["dgx", "evo", "local"]);
        assert_eq!(cfg.compute_vram_gib().unwrap(), Some(64));
        assert!(cfg.science.ledger);
        assert_eq!(cfg.science.benchmarks, vec!["gpqa", "aime", "swe-bench"]);
        assert_eq!(cfg.science.protect, vec!["reasoning", "coding", "language"]);
        assert!(cfg.learning.memory);
        assert!(cfg.learning.decontamination);
        assert_eq!(cfg.learning.licenses, vec!["Apache-2.0", "MIT"]);
        assert_eq!(cfg.budget.max_usd, Some(100.0));
        assert_eq!(sha1.len(), 64);

        // Whitespace and comments do not perturb canonical config_sha256.
        let with_comment = format!("# comment\n\n{SAMPLE_TOML}\n");
        let (_, sha2) = parse_project_str(&with_comment).unwrap();
        assert_eq!(sha1, sha2);

        // Changing a value changes config_sha256.
        let modified = SAMPLE_TOML.replace("max_usd = 100", "max_usd = 200");
        let (_, sha3) = parse_project_str(&modified).unwrap();
        assert_ne!(sha1, sha3);
    }

    #[test]
    fn rejects_invalid_vram_budget_target_and_unknown_fields() {
        assert!(parse_project_str("[compute]\nvram = \"0GB\"\n").is_err());
        assert!(parse_project_str("[compute]\nvram = \"-16GB\"\n").is_err());
        assert!(parse_project_str("[compute]\ntarget = \"dev_dgx01\"\n").is_err());
        assert!(parse_project_str("[budget]\nmax_usd = 0\n").is_err());
        assert!(parse_project_str("[budget]\nmax_usd = -10\n").is_err());
        assert!(parse_project_str("[unknown_section]\nfoo = 1\n").is_err());
    }

    #[test]
    fn discovers_project_walking_up_parent_directories_and_pins_reproducibility() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("c");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.path().join("hanzo.toml"), SAMPLE_TOML).unwrap();

        let loaded = discover_project(&nested)
            .unwrap()
            .expect("should discover hanzo.toml in ancestor");
        assert_eq!(loaded.root, std::fs::canonicalize(dir.path()).unwrap());
        assert_eq!(loaded.config.model.name.as_deref(), Some("zen7"));

        let data_file = dir.path().join("train.jsonl");
        std::fs::write(&data_file, "{\"text\":\"hello\"}\n").unwrap();
        let pin = loaded
            .reproducibility_pin(None, Some(&data_file))
            .expect("ledger = true produces pin");
        assert_eq!(pin.config_sha256, loaded.config_sha256);
        assert_eq!(pin.model.as_deref(), Some("zen7"));
        assert_eq!(pin.model_revision.as_deref(), Some("rev-2026-main"));
        assert!(pin.dataset_sha256.as_ref().is_some_and(|s| s.len() == 64));
        assert_eq!(pin.cli_version, env!("CARGO_PKG_VERSION"));

        // ledger = false suppresses ReproducibilityPin.
        let mut no_ledger = loaded.clone();
        no_ledger.config.science.ledger = false;
        assert!(no_ledger.reproducibility_pin(None, None).is_none());
    }

    #[test]
    fn scaffold_refuses_overwrite_unless_forced() {
        let dir = tempfile::tempdir().unwrap();
        let path = scaffold_hanzo_toml(dir.path(), Some("my-proj"), false).unwrap();
        assert!(path.is_file());
        assert!(scaffold_hanzo_toml(dir.path(), Some("my-proj"), false).is_err());
        scaffold_hanzo_toml(dir.path(), Some("my-proj-2"), true).unwrap();
        let loaded = discover_project(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.config.project.name.as_deref(), Some("my-proj-2"));
    }
}
