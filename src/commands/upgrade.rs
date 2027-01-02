//! `hanzo upgrade [tool…]`: every Hanzo tool to its current release, and the
//! coding agents `hanzo` runs.
//!
//! Hanzo's own tools (`hanzo`, `dev`, `mcp`, `zt`) are native binaries (`hanzo-gen`
//! is compiled directly into `hanzo`, and `dev` is the terminal interface it opens), and
//! hanzo.sh is the one implementation of fetching one: platform, asset name,
//! checksum, second name. Upgrading is running it again, into the directory this
//! `hanzo` lives in, so the build that answers `hanzo` is the build that was
//! upgraded. Windows has no `sh`, so there `hanzo` reads the same tool table out
//! of hanzo.sh and does what it does for each: the release asset
//! `<binary>-windows-amd64.tar.gz`, checked against its `.sha256`, unpacked,
//! and swapped in beside the running binary.
//!
//! An agent upgrades the way its own file says ([`Upgrade`]): one that ships on
//! npm (`gemini`, `qwen`, `opencode`, …) is installed under `~/.hanzo`, its
//! binary in `~/.hanzo/bin`, where `hanzo --<agent>` runs it first; one with an
//! updater of its own (`claude update`, `goose update`, …) runs that; one
//! installed with `uv tool install` (Aider, OpenHands) is upgraded by uv.
//!
//! With no tool named, everything Hanzo's is upgraded, and so is every agent
//! already installed: an npm agent under `~/.hanzo`, a self-updating one
//! anywhere, a uv one where uv installed it. Naming an agent installs it when
//! it ships on npm.

use anyhow::{anyhow, bail, Context, Result};
use colored::Colorize;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Config;
use hanzo_gen::agents::{self, Agent, Upgrade};
use hanzo_gen::backend::BackendKind;
use hanzo_gen::Root;

/// Hanzo's native tools, as hanzo.sh names them (`hanzo-gen` is embedded in `hanzo`).
pub const NATIVE: &[&str] = &["hanzo", "dev", "mcp", "zt", "node", "cloud"];

/// The installer script served directly from hanzo.sh, avoiding reliance on
/// root-path Accept-header negotiation.
const INSTALLER_SCRIPT: &str = "https://hanzo.sh/install.sh";

/// The installer, served at the root of hanzo.sh.
const INSTALLER: &str = "https://hanzo.sh";

const INSTALLER_RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_millis(1500),
];

fn is_transient_installer_error(err: &reqwest::Error) -> bool {
    if err.is_connect() || err.is_timeout() || err.is_request() || err.is_body() {
        return true;
    }
    matches!(
        err.status().map(|s| s.as_u16()),
        Some(408 | 429 | 500 | 502 | 503 | 504 | 520..=524)
    )
}

/// Fetch the POSIX installer script from the first URL that answers with a `#!`
/// script. Trying `/install.sh` before `/` avoids breaking when the edge serves
/// the HTML landing page at `/` without Accept-header negotiation. Retries
/// transient 5xx/429/network errors with backoff before giving up.
async fn fetch_installer(client: &reqwest::Client, urls: &[&str]) -> Result<String> {
    fetch_installer_with_delays(client, urls, &INSTALLER_RETRY_DELAYS).await
}

async fn fetch_installer_with_delays(
    client: &reqwest::Client,
    urls: &[&str],
    retry_delays: &[std::time::Duration],
) -> Result<String> {
    let mut last_err: Option<anyhow::Error> = None;
    let mut saw_non_installer = false;
    for url in urls {
        for attempt in 0..=retry_delays.len() {
            match client
                .get(*url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
            {
                Ok(resp) => {
                    let body = resp
                        .text()
                        .await
                        .with_context(|| format!("reading the installer from {url}"))?;
                    if body.starts_with("#!") {
                        return Ok(body);
                    }
                    saw_non_installer = true;
                    break;
                }
                Err(err) => {
                    let retryable = is_transient_installer_error(&err);
                    last_err = Some(
                        anyhow::Error::from(err)
                            .context(format!("fetching the installer from {url}")),
                    );
                    if retryable && attempt < retry_delays.len() {
                        if !retry_delays[attempt].is_zero() {
                            tokio::time::sleep(retry_delays[attempt]).await;
                        }
                        continue;
                    }
                    break;
                }
            }
        }
    }
    if saw_non_installer {
        bail!("hanzo.sh did not answer with an installer");
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("hanzo.sh did not answer with an installer")))
}

/// An agent `hanzo upgrade` can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub programs: &'static [&'static str],
    pub upgrade: Upgrade,
}

impl From<&'static Agent> for Tool {
    fn from(a: &'static Agent) -> Tool {
        Tool {
            name: a.name,
            title: a.title,
            programs: a.programs,
            upgrade: a.upgrade,
        }
    }
}

/// Claude Code, Codex and Open Interpreter have backends of their own rather than
/// agent files; each updates itself.
const BACKENDS: &[Tool] = &[
    Tool {
        name: "claude",
        title: "Claude Code",
        programs: &["claude"],
        upgrade: Upgrade::Own(&["update"]),
    },
    Tool {
        name: "codex",
        title: "Codex",
        programs: &["codex"],
        upgrade: Upgrade::Own(&["update"]),
    },
    Tool {
        name: "interpreter",
        title: "Open Interpreter",
        programs: &["interpreter"],
        upgrade: Upgrade::Own(&["update"]),
    },
];

/// Every agent `hanzo upgrade` knows, in the order help lists them.
fn tools() -> impl Iterator<Item = Tool> {
    BACKENDS
        .iter()
        .copied()
        .chain(agents::AGENTS.iter().map(Tool::from))
}

/// The agent a spelling names, by the same resolver `hanzo --<agent>` uses.
fn named(n: &str) -> Option<Tool> {
    let backend = |name: &str| BACKENDS.iter().copied().find(|t| t.name == name);
    match BackendKind::parse(n).ok()? {
        BackendKind::Dev => None,
        BackendKind::Claude => backend("claude"),
        BackendKind::Codex => backend("codex"),
        BackendKind::Interpreter => backend("interpreter"),
        BackendKind::Tool(a) => Some(Tool::from(a)),
    }
}

/// What one invocation asks for: native tools for hanzo.sh, agents by their own way.
#[derive(Debug, PartialEq)]
pub struct Plan {
    pub native: Vec<String>,
    pub tools: Vec<Tool>,
}

/// Sort the named tools; with none named, every native tool and every agent
/// already installed.
pub fn plan(names: &[String], installed: impl Fn(&Tool) -> bool) -> Result<Plan> {
    if names.is_empty() {
        return Ok(Plan {
            native: NATIVE.iter().map(|s| s.to_string()).collect(),
            tools: tools().filter(|t| installed(t)).collect(),
        });
    }
    let mut p = Plan {
        native: Vec::new(),
        tools: Vec::new(),
    };
    for n in names {
        let n = n.trim().to_ascii_lowercase();
        let native = match n.as_str() {
            "hanzo-dev" => Some("dev"),
            "hanzo-mcp" => Some("mcp"),
            "hanzo-zt" | "hanzozt" | "hanzo-zet" => Some("zt"),
            "hanzod" | "hanzo-node" | "host" => Some("node"),
            "vm" | "hanzo-vm" => Some("vm"),
            "hanzo-cloud" => Some("cloud"),
            "hanzo-cli" | "cli" => Some("hanzo"),
            other => NATIVE.iter().copied().find(|t| *t == other),
        };
        if let Some(t) = native {
            p.native.push(t.to_string());
        } else if let Some(t) = named(&n) {
            p.tools.push(t);
        } else if matches!(n.as_str(), "gen" | "hanzo-gen") {
            bail!(
                "`{n}` is built into hanzo — run `hanzo upgrade hanzo` (or `hanzo upgrade` for all tools)"
            );
        } else if matches!(n.as_str(), "engine" | "hanzo-engine") {
            bail!(
                "`{n}` is built into hanzod — run `hanzo upgrade node` (or `hanzo upgrade` for all tools)"
            );
        } else {
            let mut known: Vec<&str> = NATIVE.to_vec();
            known.extend(tools().map(|t| t.name));
            bail!("no tool named `{n}` (upgradable: {})", known.join(", "));
        }
    }
    Ok(p)
}

/// Whether `t` is installed the way it upgrades: an npm agent under `~/.hanzo/bin`,
/// a self-updating one anywhere, a uv one in uv's tool directory.
fn installed(root: &Root, t: &Tool) -> bool {
    match t.upgrade {
        Upgrade::Npm(_) => t
            .programs
            .iter()
            .any(|b| agents::prefix(root).join("bin").join(b).is_file()),
        Upgrade::Own(_) => agents::find_program(root, t.programs).is_some(),
        Upgrade::Uv(_) => agents::find_program(root, t.programs).is_some_and(|p| by_uv(&p)),
    }
}

/// Whether a binary is one `uv tool install` placed: a link into uv's tool directory.
fn by_uv(bin: &Path) -> bool {
    bin.canonicalize().is_ok_and(|p| {
        p.components()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|w| w[0].as_os_str() == "uv" && w[1].as_os_str() == "tools")
    })
}

/// The directory this binary lives in, which is where its siblings are upgraded.
fn here() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding this binary")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    Ok(exe
        .parent()
        .context("this binary has no directory")?
        .to_path_buf())
}

/// Factory-native git/releases fallback when the primary static mirror (`https://hanzo.sh/releases`)
/// does not yet publish a tool's release tag.
const RELEASES: &str = "https://factory.hanzo.ai";

/// One of Hanzo's native tools, as hanzo.sh's table names it.
#[derive(Debug, PartialEq)]
struct Native {
    name: String,
    repo: String,
    binary: String,
    alias: String,
}

/// The tool table out of hanzo.sh itself — supports both legacy 4-column
/// (`name:repo:binary:alias`) and current 5/6-column (`name:display:repo:binary:alias[:signer]`) rows.
fn table(script: &str) -> Vec<Native> {
    let Some(start) = script.find("TOOLS='") else {
        return Vec::new();
    };
    let body = &script[start + 7..];
    let body = &body[..body.find('\'').unwrap_or(body.len())];
    body.lines()
        .filter_map(|row| {
            let cols: Vec<&str> = row.trim().split(':').collect();
            if cols.len() < 3 {
                return None;
            }
            let (name, repo, binary, alias) = if cols[1].contains('/') {
                (
                    cols[0],
                    cols[1],
                    cols[2],
                    cols.get(3).copied().unwrap_or(""),
                )
            } else if cols.len() >= 4 && cols[2].contains('/') {
                (
                    cols[0],
                    cols[2],
                    cols[3],
                    cols.get(4).copied().unwrap_or(""),
                )
            } else {
                return None;
            };
            let repo = if name == "dev" && repo == "hanzoai/codex" {
                "hanzoai/dev"
            } else {
                repo
            };
            (!name.is_empty() && repo.contains('/') && !binary.is_empty()).then(|| Native {
                name: name.into(),
                repo: repo.into(),
                binary: binary.into(),
                alias: alias.into(),
            })
        })
        .collect()
}

/// Split `native` by hanzo.sh's table: the names it ships, then the ones it
/// does not. The installer dies on a name it lacks, so one stale name must not
/// take the rest down with it. A table that cannot be read is its own error:
/// reporting every name as missing would blame the tools for a changed installer.
fn shipped(native: &[String], tools: &[Native]) -> Result<(Vec<String>, Vec<String>)> {
    if tools.is_empty() {
        bail!("could not read the tool table out of hanzo.sh");
    }
    Ok(native
        .iter()
        .cloned()
        .partition(|n| tools.iter().any(|t| &t.name == n)))
}

/// Unavailable / built-in tools listed in hanzo.sh's `unavailable_rows()` block
/// as `name|reason` lines (e.g. `engine|the engine is built into hanzod; install hanzod`).
fn unavailable(script: &str) -> Vec<(String, String)> {
    let Some(start) = script.find("unavailable_rows()") else {
        return Vec::new();
    };
    let rest = &script[start..];
    let Some(heredoc) = rest.find("<<'ROWS'").or_else(|| rest.find("<<ROWS")) else {
        return Vec::new();
    };
    let after_marker = &rest[heredoc..];
    let Some(nl) = after_marker.find('\n') else {
        return Vec::new();
    };
    let body = &after_marker[nl + 1..];
    let mut rows = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed == "ROWS" {
            break;
        }
        if let Some((name, reason)) = trimmed.split_once('|') {
            let name = name.trim();
            let reason = reason.trim();
            if !name.is_empty() && !reason.is_empty() {
                rows.push((name.to_string(), reason.to_string()));
            }
        }
    }
    rows
}

/// Partition requested native tool names into `(installable, skipped)` using the
/// tool table and unavailable list parsed from `hanzo.sh`. Built-in / unavailable
/// tools (such as `engine`, which is built into `hanzod`) are skipped with their
/// reason instead of aborting the rest of `hanzo upgrade`.
fn partition_native(
    requested: &[String],
    available: &[Native],
    unavail: &[(String, String)],
) -> (Vec<String>, Vec<(String, String)>) {
    if available.is_empty() && unavail.is_empty() {
        return (requested.to_vec(), Vec::new());
    }
    let mut installable = Vec::new();
    let mut skipped = Vec::new();
    for name in requested {
        let in_table = available.iter().any(|t| {
            t.name == *name || t.binary == *name || (!t.alias.is_empty() && t.alias == *name)
        });
        if in_table {
            installable.push(name.clone());
        } else if let Some((_, reason)) = unavail.iter().find(|(n, _)| n == name) {
            skipped.push((name.clone(), reason.clone()));
        } else if name == "engine" {
            skipped.push((
                name.clone(),
                "the engine is built into hanzod; install hanzod".into(),
            ));
        } else if !available.is_empty() {
            skipped.push((
                name.clone(),
                "not published as a standalone binary in hanzo.sh".into(),
            ));
        } else {
            installable.push(name.clone());
        }
    }
    (installable, skipped)
}

/// Default Factory-native release channel mirror.
pub const DEFAULT_RELEASE_BASE_URL: &str = "https://hanzo.sh/releases";

/// Canonical native binaries inspected by `hanzo upgrade --check`.
/// Mirrors live `hanzo.sh`'s `TOOLS=` table (`hanzo`, `hanzod`, `zt`, `gen`, `hanzo-mcp`, `hanzo-cloud`).
/// Note: `hanzo-gen` is also compiled into `hanzo` for `plan()`, and explicit `--check dev` is
/// accepted below to match `NATIVE`'s `dev` entry (`hanzoai/dev`).
const AUDIT_TOOLS: &[(&str, &str, &str)] = &[
    // (plan name, repo, binary)
    ("hanzo", "hanzoai/cli", "hanzo"),
    ("node", "hanzoai/node", "hanzod"),
    ("zt", "hanzozt/zt", "zt"),
    ("gen", "hanzoai/gen", "gen"),
    ("mcp", "hanzoai/mcp", "hanzo-mcp"),
    ("cloud", "hanzoai/cloud", "hanzo-cloud"),
];

const METADATA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
#[cfg_attr(not(windows), allow(dead_code))]
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_TARBALL_BYTES: u64 = 512 * 1024 * 1024;
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const VERSION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_CANDIDATE_TAG_PROBES: usize = 15;
const MAX_RUST_V_TAG_PROBES: usize = 5;

/// Options controlling `hanzo upgrade`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub check: bool,
    pub status: bool,
    pub cancel: bool,
    pub dry_run: bool,
    pub version: Option<String>,
    pub release_url: Option<String>,
    pub force: bool,
    pub allow_downgrade: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseSource {
    Factory,
    FactoryGit,
}

impl ReleaseSource {
    fn as_str(self) -> &'static str {
        match self {
            ReleaseSource::Factory => "factory",
            ReleaseSource::FactoryGit => "factory-git",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuditStatus {
    UpToDate,
    UpgradeAvailable,
    LocalNewer,
    NotInstalled,
    Unknown,
    Unavailable,
}

impl AuditStatus {
    fn as_str(self) -> &'static str {
        match self {
            AuditStatus::UpToDate => "up-to-date",
            AuditStatus::UpgradeAvailable => "upgrade-available",
            AuditStatus::LocalNewer => "local-newer",
            AuditStatus::NotInstalled => "not-installed",
            AuditStatus::Unknown => "unknown",
            AuditStatus::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuditRow {
    tool: String,
    installed: Option<String>,
    latest: Option<String>,
    source: Option<ReleaseSource>,
    status: AuditStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: bool,
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch, !self.prerelease).cmp(&(
            other.major,
            other.minor,
            other.patch,
            !other.prerelease,
        ))
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LatestRelease {
    tag: String,
    source: ReleaseSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuditTarget {
    repo: String,
    binary: String,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum FetchOutcome {
    Installed {
        path: PathBuf,
        tag: String,
        source: ReleaseSource,
    },
    UpToDate {
        path: PathBuf,
        tag: String,
        source: ReleaseSource,
    },
    KeptNewer {
        path: PathBuf,
        installed: String,
        published: String,
        source: ReleaseSource,
    },
}

/// Validate and resolve `--release-url` / `HANZO_RELEASE_BASE_URL`.
/// Returns `Ok(None)` when set to `"none"` (skip static `hanzo.sh/releases` mirror, query Factory git directly).
pub fn resolve_release_url(raw: Option<&str>) -> Result<Option<String>> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Some(DEFAULT_RELEASE_BASE_URL.to_string()));
    };
    if value == "none" {
        return Ok(None);
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) || !value.starts_with("https://")
    {
        bail!("HANZO_RELEASE_BASE_URL / --release-url must start with https:// or be 'none', got '{value}'");
    }
    let parsed =
        reqwest::Url::parse(value).with_context(|| format!("invalid --release-url '{value}'"))?;
    if parsed.scheme() != "https"
        || !parsed.has_host()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!("HANZO_RELEASE_BASE_URL / --release-url must be a plain https:// base URL without credentials, query, or fragment, got '{value}'");
    }
    Ok(Some(value.trim_end_matches('/').to_string()))
}

fn release_http_client() -> Result<reqwest::Client> {
    hanzo_client::tls_builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if attempt.url().scheme() != "https" {
                return attempt.error("refusing redirect to non-https URL");
            }
            attempt.follow()
        }))
        .build()
        .context("building HTTPS-only release HTTP client")
}

fn is_safe_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && !repo.starts_with('/')
        && !repo.ends_with('/')
        && !repo.contains("..")
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
}

fn is_safe_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_strict_num_part(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
}

/// Strictly validate release tags of the form `vX.Y.Z` or `rust-vX.Y.Z` (no prerelease, no traversal).
fn is_strict_stable_tag(tag: &str) -> bool {
    let rest = tag
        .strip_prefix("rust-v")
        .or_else(|| tag.strip_prefix('v'))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let mut parts = rest.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(maj), Some(min), Some(pat), None) => {
            is_strict_num_part(maj) && is_strict_num_part(min) && is_strict_num_part(pat)
        }
        _ => false,
    }
}

fn parse_semver_version(raw: &str) -> Option<(String, Semver)> {
    let trimmed = raw
        .trim()
        .trim_start_matches('(')
        .trim_end_matches([',', ';', ':', ')']);
    let normalized = trimmed
        .strip_prefix("rust-v")
        .or_else(|| trimmed.strip_prefix('v'))
        .unwrap_or(trimmed);
    let no_build = normalized.split('+').next()?;
    let (core, prerelease) = match no_build.split_once('-') {
        Some((c, pre)) => {
            if pre.is_empty()
                || !pre
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            {
                return None;
            }
            (c, true)
        }
        None => (no_build, false),
    };
    let mut parts = core.split('.');
    let maj_s = parts.next()?;
    let min_s = parts.next()?;
    let pat_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !is_digits(maj_s) || !is_digits(min_s) || !is_digits(pat_s) {
        return None;
    }
    let semver = Semver {
        major: maj_s.parse().ok()?,
        minor: min_s.parse().ok()?,
        patch: pat_s.parse().ok()?,
        prerelease,
    };
    Some((normalized.to_string(), semver))
}

fn parse_binary_version_output(output: &str) -> Option<(String, Semver)> {
    let line = output.lines().find(|l| !l.trim().is_empty())?;
    line.split_whitespace().find_map(parse_semver_version)
}

fn parse_sha256sums(body: &str, asset: &str) -> Option<String> {
    for line in body.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sum), Some(file)) = (parts.next(), parts.next()) else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        let file = file.strip_prefix('*').unwrap_or(file);
        if file == asset && sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(sum.to_ascii_lowercase());
        }
    }
    None
}

fn parse_git_refs_tags(body: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(body);
    let mut tags = Vec::new();
    for segment in text.split(['\0', '\n']) {
        let Some(refname) = segment.split_whitespace().nth(1) else {
            continue;
        };
        let Some(tag) = refname.strip_prefix("refs/tags/") else {
            continue;
        };
        if is_strict_stable_tag(tag) {
            tags.push(tag.to_string());
        }
    }
    tags.sort_by(|a, b| {
        let sa = parse_semver_version(a).map(|(_, v)| v);
        let sb = parse_semver_version(b).map(|(_, v)| v);
        sb.cmp(&sa)
            .then_with(|| b.starts_with("rust-v").cmp(&a.starts_with("rust-v")))
            .then_with(|| a.cmp(b))
    });
    tags.dedup();
    tags
}

fn git_candidate_tags(sorted_tags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for tag in sorted_tags.iter().take(MAX_CANDIDATE_TAG_PROBES) {
        out.push(tag.clone());
    }
    for tag in sorted_tags
        .iter()
        .filter(|t| t.starts_with("rust-v"))
        .take(MAX_RUST_V_TAG_PROBES)
    {
        if !out.contains(tag) {
            out.push(tag.clone());
        }
    }
    out
}

fn factory_install_token() -> Option<String> {
    ["HANZO_INSTALL_TOKEN", "HANZO_API_TOKEN"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

fn current_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-amd64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "x86_64") => Some("darwin-amd64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("windows", "x86_64") => Some("windows-amd64"),
        _ => None,
    }
}

fn exe_filename(binary: &str) -> String {
    if cfg!(windows) {
        format!("{binary}.exe")
    } else {
        binary.to_string()
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

async fn probe_binary_version(path: &Path) -> Option<(String, Semver)> {
    if !is_executable_file(path) {
        return None;
    }
    let mut output = None;
    for attempt in 0..4 {
        let fut = tokio::process::Command::new(path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output();
        match tokio::time::timeout(VERSION_PROBE_TIMEOUT, fut).await {
            Ok(Ok(o)) => {
                output = Some(o);
                break;
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 3 => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            _ => return None,
        }
    }
    let out = output?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Some(parsed) = parse_binary_version_output(&stdout) {
        return Some(parsed);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_binary_version_output(&stderr)
}

async fn factory_latest_tag(
    client: &reqwest::Client,
    release_base: &str,
    repo: &str,
) -> Option<String> {
    if !is_safe_repo(repo) {
        return None;
    }
    let url = format!("{}/{repo}/latest.txt", release_base.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let body = resp.text().await.ok()?;
    let tag = body.lines().find(|l| !l.trim().is_empty())?.trim();
    is_strict_stable_tag(tag).then(|| tag.to_string())
}

#[cfg_attr(not(windows), allow(dead_code))]
async fn fetch_factory_asset_sum(
    client: &reqwest::Client,
    release_base: &str,
    repo: &str,
    tag: &str,
    asset: &str,
) -> Option<String> {
    if !is_safe_repo(repo) || !is_strict_stable_tag(tag) || !is_safe_ident(asset) {
        return None;
    }
    let url = format!(
        "{}/{repo}/{tag}/SHA256SUMS",
        release_base.trim_end_matches('/')
    );
    let resp = client
        .get(&url)
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let body = resp.text().await.ok()?;
    parse_sha256sums(&body, asset)
}

async fn factory_git_tag_has_asset(
    client: &reqwest::Client,
    factory_git_base: &str,
    repo: &str,
    tag: &str,
    asset: &str,
    token: Option<&str>,
) -> bool {
    let base = factory_git_base.trim_end_matches('/');
    let sum_url = format!("{base}/{repo}/releases/download/{tag}/{asset}.sha256");
    let asset_url = format!("{base}/{repo}/releases/download/{tag}/{asset}");
    let head_ok = |u: String| async move {
        let mut req = client.head(&u).timeout(METADATA_TIMEOUT);
        if let Some(tok) = token.filter(|t| !t.is_empty() && base == RELEASES) {
            req = req.bearer_auth(tok);
        }
        req.send().await.is_ok_and(|r| r.status().is_success())
    };
    head_ok(sum_url).await && head_ok(asset_url).await
}

async fn factory_git_latest_tag(
    client: &reqwest::Client,
    factory_git_base: &str,
    repo: &str,
    asset: Option<&str>,
    token: Option<&str>,
) -> Option<String> {
    if !is_safe_repo(repo) {
        return None;
    }
    let base = factory_git_base.trim_end_matches('/');
    let url = format!("{base}/{repo}.git/info/refs?service=git-upload-pack");
    let send_refs = |tok: Option<&str>| {
        let mut req = client.get(&url).timeout(METADATA_TIMEOUT);
        if let Some(t) = tok.filter(|t| !t.is_empty() && base == RELEASES) {
            req = req.basic_auth("x-access-token", Some(t));
        }
        req.send()
    };
    let mut active_token = token;
    let resp = match send_refs(active_token)
        .await
        .and_then(|r| r.error_for_status())
    {
        Ok(r) => r,
        Err(_) if active_token.is_some() && base == RELEASES => {
            active_token = None;
            send_refs(None).await.ok()?.error_for_status().ok()?
        }
        Err(_) => return None,
    };
    let bytes = resp.bytes().await.ok()?;
    let sorted = parse_git_refs_tags(&bytes);
    if sorted.is_empty() {
        return None;
    }
    let Some(asset) = asset else {
        return sorted.into_iter().next();
    };
    for candidate in git_candidate_tags(&sorted) {
        if factory_git_tag_has_asset(client, base, repo, &candidate, asset, active_token).await {
            return Some(candidate);
        }
    }
    None
}

async fn resolve_latest_release(
    client: &reqwest::Client,
    factory_base: Option<&str>,
    factory_git_base: &str,
    repo: &str,
    asset: Option<&str>,
    token: Option<&str>,
) -> Option<LatestRelease> {
    if let Some(base) = factory_base {
        if let Some(tag) = factory_latest_tag(client, base, repo).await {
            return Some(LatestRelease {
                tag,
                source: ReleaseSource::Factory,
            });
        }
    }
    factory_git_latest_tag(client, factory_git_base, repo, asset, token)
        .await
        .map(|tag| LatestRelease {
            tag,
            source: ReleaseSource::FactoryGit,
        })
}

fn audit_targets(names: &[String]) -> Result<Vec<AuditTarget>> {
    if names.is_empty() {
        return Ok(AUDIT_TOOLS
            .iter()
            .map(|(_, repo, bin)| AuditTarget {
                repo: (*repo).to_string(),
                binary: (*bin).to_string(),
            })
            .collect());
    }
    let mut selected = Vec::new();
    for raw in names {
        let key = raw.trim().to_ascii_lowercase();
        let (repo, bin) = match key.as_str() {
            "hanzo" | "hanzo-cli" | "cli" => ("hanzoai/cli", "hanzo"),
            "node" | "hanzod" | "hanzo-node" => ("hanzoai/node", "hanzod"),
            "zt" | "hanzo-zt" | "hanzozt" | "hanzo-zet" => ("hanzozt/zt", "zt"),
            "gen" | "hanzo-gen" => ("hanzoai/gen", "gen"),
            "mcp" | "hanzo-mcp" => ("hanzoai/mcp", "hanzo-mcp"),
            "cloud" | "hanzo-cloud" => ("hanzoai/cloud", "hanzo-cloud"),
            "dev" | "hanzo-dev" => ("hanzoai/dev", "dev"),
            _ => {
                let mut list: Vec<&str> = AUDIT_TOOLS.iter().map(|(_, _, b)| *b).collect();
                list.push("dev");
                bail!(
                    "no native tool named `{key}` (checkable: {})",
                    list.join(", ")
                );
            }
        };
        if !selected.iter().any(|t: &AuditTarget| t.binary == bin) {
            selected.push(AuditTarget {
                repo: repo.to_string(),
                binary: bin.to_string(),
            });
        }
    }
    Ok(selected)
}

fn classify_audit(
    installed_exists: bool,
    installed: Option<&(String, Semver)>,
    latest: Option<&LatestRelease>,
) -> AuditStatus {
    if !installed_exists {
        return AuditStatus::NotInstalled;
    }
    let Some((_, cur)) = installed else {
        return AuditStatus::Unknown;
    };
    let Some(rel) = latest else {
        return AuditStatus::Unavailable;
    };
    let Some((_, pub_v)) = parse_semver_version(&rel.tag) else {
        return AuditStatus::Unavailable;
    };
    match cur.cmp(&pub_v) {
        std::cmp::Ordering::Equal => AuditStatus::UpToDate,
        std::cmp::Ordering::Less => AuditStatus::UpgradeAvailable,
        std::cmp::Ordering::Greater => AuditStatus::LocalNewer,
    }
}

async fn audit_dir(
    client: &reqwest::Client,
    dir: &Path,
    targets: &[AuditTarget],
    factory_base: Option<&str>,
    factory_git_base: &str,
    platform: Option<&str>,
    token: Option<&str>,
) -> Vec<AuditRow> {
    let mut set = tokio::task::JoinSet::new();
    for (idx, target) in targets.iter().cloned().enumerate() {
        let client = client.clone();
        let dir = dir.to_path_buf();
        let factory_base = factory_base.map(str::to_string);
        let factory_git_base = factory_git_base.to_string();
        let platform = platform.map(str::to_string);
        let token = token.map(str::to_string);
        set.spawn(async move {
            let bin_path = dir.join(exe_filename(&target.binary));
            let exists = is_executable_file(&bin_path);
            let installed = if exists {
                probe_binary_version(&bin_path).await
            } else {
                None
            };
            let asset = platform
                .as_deref()
                .map(|p| format!("{}-{p}.tar.gz", target.binary));
            let latest = resolve_latest_release(
                &client,
                factory_base.as_deref(),
                &factory_git_base,
                &target.repo,
                asset.as_deref(),
                token.as_deref(),
            )
            .await;
            let status = classify_audit(exists, installed.as_ref(), latest.as_ref());
            (
                idx,
                AuditRow {
                    tool: target.binary,
                    installed: installed.map(|(v, _)| v),
                    latest: latest.as_ref().map(|r| r.tag.clone()),
                    source: latest.as_ref().map(|r| r.source),
                    status,
                },
            )
        });
    }
    let mut slots: Vec<Option<AuditRow>> = vec![None; targets.len()];
    while let Some(res) = set.join_next().await {
        match res {
            Ok((idx, row)) => {
                if let Some(slot) = slots.get_mut(idx) {
                    *slot = Some(row);
                }
            }
            Err(err) => {
                crate::warn(&format!("upgrade check task failed: {err}"));
            }
        }
    }
    targets
        .iter()
        .zip(slots)
        .map(|(target, slot)| {
            slot.unwrap_or_else(|| AuditRow {
                tool: target.binary.clone(),
                installed: None,
                latest: None,
                source: None,
                status: AuditStatus::Unavailable,
            })
        })
        .collect()
}

fn format_audit_table(rows: &[AuditRow]) -> String {
    let w_tool = rows
        .iter()
        .map(|r| r.tool.len())
        .max()
        .unwrap_or(0)
        .max("TOOL".len());
    let w_inst = rows
        .iter()
        .map(|r| r.installed.as_deref().unwrap_or("-").len())
        .max()
        .unwrap_or(0)
        .max("INSTALLED".len());
    let w_lat = rows
        .iter()
        .map(|r| r.latest.as_deref().unwrap_or("-").len())
        .max()
        .unwrap_or(0)
        .max("LATEST".len());
    let w_src = rows
        .iter()
        .map(|r| r.source.map_or("-", ReleaseSource::as_str).len())
        .max()
        .unwrap_or(0)
        .max("SOURCE".len());

    let mut out = String::new();
    out.push_str(&format!(
        "{:<w_tool$}  {:<w_inst$}  {:<w_lat$}  {:<w_src$}  STATUS\n",
        "TOOL", "INSTALLED", "LATEST", "SOURCE"
    ));
    for row in rows {
        let inst = row.installed.as_deref().unwrap_or("-");
        let lat = row.latest.as_deref().unwrap_or("-");
        let src = row.source.map_or("-", ReleaseSource::as_str);
        let status_raw = row.status.as_str();
        let status_colored = match row.status {
            AuditStatus::UpToDate => status_raw.green().to_string(),
            AuditStatus::UpgradeAvailable => status_raw.yellow().to_string(),
            AuditStatus::LocalNewer => status_raw.cyan().to_string(),
            AuditStatus::NotInstalled | AuditStatus::Unknown => status_raw.dimmed().to_string(),
            AuditStatus::Unavailable => status_raw.red().to_string(),
        };
        out.push_str(&format!(
            "{:<w_tool$}  {:<w_inst$}  {:<w_lat$}  {:<w_src$}  {}\n",
            row.tool, inst, lat, src, status_colored
        ));
    }
    out
}

fn installer_args(
    script: &str,
    dir: &Path,
    native: &[String],
    release_url: &str,
    force: bool,
    allow_downgrade: bool,
) -> Vec<std::ffi::OsString> {
    let mut args = Vec::with_capacity(native.len() + 6);
    args.push("--dir".into());
    args.push(dir.as_os_str().to_os_string());
    if script.contains("--release-url") {
        args.push("--release-url".into());
        args.push(release_url.into());
    }
    if force && script.contains("--force") {
        args.push("--force".into());
    }
    if allow_downgrade && script.contains("--allow-downgrade") {
        args.push("--allow-downgrade".into());
    }
    args.extend(native.iter().map(Into::into));
    args
}

fn installer_env(
    release_url: &str,
    force: bool,
    allow_downgrade: bool,
) -> Vec<(&'static str, String)> {
    let mut envs = vec![("HANZO_RELEASE_BASE_URL", release_url.to_string())];
    if force {
        envs.push(("HANZO_FORCE_REINSTALL", "1".to_string()));
    }
    if allow_downgrade {
        envs.push(("HANZO_ALLOW_DOWNGRADE", "1".to_string()));
    }
    envs
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_root_tar_entry(path: &Path, exe: &str) -> bool {
    path == Path::new(exe) || path == Path::new(&format!("./{exe}"))
}

/// The version a binary says it is.
#[cfg_attr(not(windows), allow(dead_code))]
async fn version_of(bin: &Path) -> Option<String> {
    let mut tries = 0;
    let out = loop {
        match tokio::process::Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .await
        {
            // Just written, and a child forked meanwhile still holds it open.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            out => break out.ok()?,
        }
    };
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(|w| w.trim_start_matches('v'))
        .find(|w| triple(w).is_some())
        .map(str::to_string)
}

/// Whether `release` may replace an installed `hanzo`: `None` when there is none,
/// `Some(None)` when it will not say its version. Refuses unless both versions
/// are read and the release is no older, or `allow` overrides.
#[cfg_attr(not(windows), allow(dead_code))]
fn may_replace(
    installed: Option<Option<String>>,
    release: Option<String>,
    allow: bool,
) -> Result<()> {
    const OVERRIDE: &str =
        "pass --allow-downgrade or set HANZO_ALLOW_DOWNGRADE=1 to install it anyway";
    let Some(have) = installed.filter(|_| !allow) else {
        return Ok(());
    };
    let Some(have) = have else {
        bail!("kept the installed hanzo: its version cannot be read; {OVERRIDE}");
    };
    let Some(release) = release else {
        bail!("kept {have}: the version of the release cannot be read; {OVERRIDE}");
    };
    if older(&release, &have) {
        bail!("kept {have}, the newest release (v{release}) is older; {OVERRIDE}");
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn triple(v: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = v
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    parts.try_into().ok()
}

/// Whether release `a` is older than `b`. Unreadable versions are not.
#[cfg_attr(not(windows), allow(dead_code))]
fn older(a: &str, b: &str) -> bool {
    matches!((triple(a), triple(b)), (Some(a), Some(b)) if a < b)
}

/// Download `<tarball_url>` with bounded timeout and size, verify its SHA-256 against `want`,
/// unpack only a root regular file named `exe` (bounded), enforce fail-closed `hanzo` version
/// guard via [`may_replace`], and atomically swap it into `dir/exe` (plus atomic staged alias copy).
#[cfg_attr(not(windows), allow(dead_code))]
async fn download_verify_and_install(
    client: &reqwest::Client,
    tool: &Native,
    platform: &str,
    dir: &Path,
    tarball_url: &str,
    want: &str,
    allow_downgrade: bool,
) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let asset = format!("{}-{platform}.tar.gz", tool.binary);
    let mut resp = client
        .get(tarball_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {tarball_url}"))?;
    if let Some(len) = resp.content_length() {
        if len > MAX_TARBALL_BYTES {
            bail!("{asset} exceeds maximum allowed download size ({MAX_TARBALL_BYTES} bytes)");
        }
    }
    let mut tarball = Vec::new();
    let mut hasher = Sha256::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("reading {tarball_url}"))?
    {
        if (tarball.len() as u64).saturating_add(chunk.len() as u64) > MAX_TARBALL_BYTES {
            bail!("{asset} exceeds maximum allowed download size ({MAX_TARBALL_BYTES} bytes)");
        }
        hasher.update(&chunk);
        tarball.extend_from_slice(&chunk);
    }
    let got: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != want {
        bail!("{asset} does not match its checksum (want {want}, got {got})");
    }
    let exe = if platform.starts_with("windows") {
        format!("{}.exe", tool.binary)
    } else {
        tool.binary.clone()
    };
    let pid = std::process::id();
    let staged = dir.join(format!(".{exe}.new.{pid}"));
    let _ = std::fs::remove_file(&staged);
    let mut found = false;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&tarball[..]));
    let entries = archive.entries().context("reading the tarball")?;
    for entry in entries {
        let mut entry = entry.context("reading the tarball")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let is_root = entry
            .path()
            .ok()
            .is_some_and(|p| is_root_tar_entry(&p, &exe));
        if is_root {
            if entry.size() > MAX_EXTRACTED_BYTES {
                bail!(
                    "{exe} in {asset} exceeds maximum allowed size ({MAX_EXTRACTED_BYTES} bytes)"
                );
            }
            let write_res = (|| -> Result<()> {
                let mut out = std::fs::File::create(&staged)
                    .with_context(|| format!("creating {}", staged.display()))?;
                let mut limited = (&mut entry).take(MAX_EXTRACTED_BYTES + 1);
                let written = std::io::copy(&mut limited, &mut out)
                    .with_context(|| format!("unpacking {exe}"))?;
                if written > MAX_EXTRACTED_BYTES {
                    bail!("{exe} in {asset} exceeds maximum allowed size ({MAX_EXTRACTED_BYTES} bytes)");
                }
                out.sync_all()
                    .with_context(|| format!("flushing {}", staged.display()))?;
                Ok(())
            })();
            if let Err(e) = write_res {
                let _ = std::fs::remove_file(&staged);
                return Err(e);
            }
            found = true;
            break;
        }
    }
    if !found {
        let _ = std::fs::remove_file(&staged);
        bail!("{asset} holds no root regular file named {exe}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)) {
            let _ = std::fs::remove_file(&staged);
            return Err(e.into());
        }
    }
    let target = dir.join(&exe);
    let had_target = target.symlink_metadata().is_ok();
    if tool.name == "hanzo" {
        let installed = if had_target {
            Some(version_of(&target).await)
        } else {
            None
        };
        if let Err(e) = may_replace(installed, version_of(&staged).await, allow_downgrade) {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    }
    let aside = dir.join(format!("{exe}.old.{pid}"));
    let _ = std::fs::remove_file(&aside);
    if had_target {
        if let Err(e) = std::fs::rename(&target, &aside)
            .with_context(|| format!("moving {} aside", target.display()))
        {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    }
    if let Err(e) = std::fs::rename(&staged, &target)
        .with_context(|| format!("installing {}", target.display()))
    {
        if had_target {
            let _ = std::fs::rename(&aside, &target);
        }
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    // A running binary's old copy cannot be removed on Windows until it exits;
    // the next upgrade removes it.
    let _ = std::fs::remove_file(&aside);
    if !tool.alias.is_empty() && tool.alias != tool.binary {
        let alias_exe = if platform.starts_with("windows") {
            format!("{}.exe", tool.alias)
        } else {
            tool.alias.clone()
        };
        let alias_path = dir.join(&alias_exe);
        let alias_staged = dir.join(format!(".{alias_exe}.new.{pid}"));
        let alias_aside = dir.join(format!("{alias_exe}.old.{pid}"));
        let _ = std::fs::remove_file(&alias_staged);
        let _ = std::fs::remove_file(&alias_aside);
        if let Err(e) = std::fs::copy(&target, &alias_staged)
            .with_context(|| format!("staging alias {}", alias_path.display()))
        {
            let _ = std::fs::remove_file(&alias_staged);
            return Err(e);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) =
                std::fs::set_permissions(&alias_staged, std::fs::Permissions::from_mode(0o755))
            {
                let _ = std::fs::remove_file(&alias_staged);
                return Err(e.into());
            }
        }
        let had_alias = alias_path.symlink_metadata().is_ok();
        if had_alias {
            if let Err(e) = std::fs::rename(&alias_path, &alias_aside)
                .with_context(|| format!("moving alias {} aside", alias_path.display()))
            {
                let _ = std::fs::remove_file(&alias_staged);
                return Err(e);
            }
        }
        if let Err(e) = std::fs::rename(&alias_staged, &alias_path)
            .with_context(|| format!("installing alias {}", alias_path.display()))
        {
            if had_alias {
                let _ = std::fs::rename(&alias_aside, &alias_path);
            }
            let _ = std::fs::remove_file(&alias_staged);
            return Err(e);
        }
        let _ = std::fs::remove_file(&alias_aside);
    }
    Ok(target)
}

#[cfg_attr(not(windows), allow(dead_code))]
struct FetchOptions<'a> {
    force: bool,
    allow_downgrade: bool,
    token: Option<&'a str>,
}

/// Resolve `tool`'s latest release (Factory-native static mirror first, Factory git fallback),
/// enforce fail-closed anti-downgrade & up-to-date guards, verify SHA-256, unpack, and install.
#[cfg_attr(not(windows), allow(dead_code))]
async fn fetch_release(
    client: &reqwest::Client,
    factory_base: Option<&str>,
    factory_git_base: &str,
    tool: &Native,
    platform: &str,
    dir: &Path,
    opts: FetchOptions<'_>,
) -> Result<FetchOutcome> {
    let FetchOptions {
        force,
        allow_downgrade,
        token,
    } = opts;
    if !is_safe_repo(&tool.repo) {
        bail!("invalid repository '{}'", tool.repo);
    }
    if !is_safe_ident(&tool.binary) {
        bail!("invalid binary name '{}'", tool.binary);
    }
    if !tool.alias.is_empty() && !is_safe_ident(&tool.alias) {
        bail!("invalid alias name '{}'", tool.alias);
    }
    let asset = format!("{}-{platform}.tar.gz", tool.binary);
    let mut resolved = None;
    if let Some(base) = factory_base {
        if let Some(tag) = factory_latest_tag(client, base, &tool.repo).await {
            if let Some(sum) = fetch_factory_asset_sum(client, base, &tool.repo, &tag, &asset).await
            {
                let url = format!("{}/{}/{tag}/{asset}", base.trim_end_matches('/'), tool.repo);
                resolved = Some((tag, ReleaseSource::Factory, url, sum));
            }
        }
    }
    let (tag, source, tarball_url, want) = match resolved {
        Some(item) => item,
        None => {
            let tag =
                factory_git_latest_tag(client, factory_git_base, &tool.repo, Some(&asset), token)
                    .await
                    .with_context(|| {
                        format!(
                            "no stable release of {} has a build for {platform}",
                            tool.repo
                        )
                    })?;
            let url = format!(
                "{}/{}/releases/download/{tag}/{asset}",
                factory_git_base.trim_end_matches('/'),
                tool.repo
            );
            let sum_bytes = client
                .get(format!("{url}.sha256"))
                .timeout(METADATA_TIMEOUT)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .with_context(|| format!("downloading {url}.sha256"))?
                .bytes()
                .await
                .with_context(|| format!("reading {url}.sha256"))?;
            let want = String::from_utf8_lossy(&sum_bytes)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("{asset}.sha256 is not a SHA-256 digest");
            }
            (tag, ReleaseSource::FactoryGit, url, want)
        }
    };

    let exe = if platform.starts_with("windows") {
        format!("{}.exe", tool.binary)
    } else {
        tool.binary.clone()
    };
    let target = dir.join(&exe);
    if target.symlink_metadata().is_ok() {
        let installed = probe_binary_version(&target).await;
        let published = parse_semver_version(&tag);
        if tool.name == "hanzo" && !allow_downgrade {
            if let (Some((cur_display, cur_ver)), Some((_, pub_ver))) = (&installed, &published) {
                match cur_ver.cmp(pub_ver) {
                    std::cmp::Ordering::Greater => {
                        return Ok(FetchOutcome::KeptNewer {
                            path: target,
                            installed: cur_display.clone(),
                            published: tag,
                            source,
                        });
                    }
                    std::cmp::Ordering::Equal if !force => {
                        return Ok(FetchOutcome::UpToDate {
                            path: target,
                            tag,
                            source,
                        });
                    }
                    _ => {}
                }
            } else {
                // Fail closed when installed `hanzo` or release tag version cannot be read.
                may_replace(
                    Some(installed.map(|(v, _)| v)),
                    published.map(|(v, _)| v),
                    false,
                )?;
            }
        } else if let (Some((cur_display, cur_ver)), Some((_, pub_ver))) = (installed, published) {
            match cur_ver.cmp(&pub_ver) {
                std::cmp::Ordering::Greater if !allow_downgrade => {
                    return Ok(FetchOutcome::KeptNewer {
                        path: target,
                        installed: cur_display,
                        published: tag,
                        source,
                    });
                }
                std::cmp::Ordering::Equal if !force => {
                    return Ok(FetchOutcome::UpToDate {
                        path: target,
                        tag,
                        source,
                    });
                }
                _ => {}
            }
        }
    }

    let path = download_verify_and_install(
        client,
        tool,
        platform,
        dir,
        &tarball_url,
        &want,
        allow_downgrade,
    )
    .await?;
    Ok(FetchOutcome::Installed { path, tag, source })
}

/// `<binary>-<platform>.tar.gz` from `tool`'s latest release at `base`, checked
/// against its `.sha256` before anything is unpacked, then put into `dir` beside
/// the binary it replaces: a running binary is renamed aside (Windows will not
/// overwrite one, and lets it be renamed), and the new one moved into its name.
#[cfg(test)]
async fn fetch(
    client: &reqwest::Client,
    base: &str,
    tool: &Native,
    platform: &str,
    dir: &Path,
) -> Result<PathBuf> {
    let asset = format!("{}-{platform}.tar.gz", tool.binary);
    let base_trimmed = base.trim_end_matches('/');
    let latest_url = format!(
        "{base_trimmed}/{}/releases/latest/download/{asset}",
        tool.repo
    );
    let sum = client
        .get(format!("{latest_url}.sha256"))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {latest_url}.sha256"))?
        .bytes()
        .await
        .with_context(|| format!("reading {latest_url}.sha256"))?;
    let want = String::from_utf8_lossy(&sum)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{asset}.sha256 is not a SHA-256 digest");
    }
    let allow = std::env::var("HANZO_ALLOW_DOWNGRADE").is_ok_and(|v| v == "1");
    download_verify_and_install(client, tool, platform, dir, &latest_url, &want, allow).await
}

// ── Quasar-coordinated rolling upgrade (`/v1/ha/upgrade`) ────────────────────

const HA_UPGRADE_PATH: &str = "/v1/ha/upgrade";
const HANZOD_HEALTH_PATH: &str = "/health";
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const HA_API_TIMEOUT: Duration = Duration::from_secs(15);
const ROLLOUT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const ROLLOUT_MAX_WAIT: Duration = Duration::from_secs(900);
const ROLLOUT_RELOAD_GRACE: Duration = Duration::from_secs(90);

#[cfg(any(unix, test))]
const UDS_SOCKET_NAMES: &[&str] = &["hanzod.zap.sock", "hanzod.sock"];

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn now_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Validates a canonical `<os>-<arch>` platform key (e.g. `linux-amd64`, `linux-arm64`).
pub(crate) fn is_valid_target_key(target: &str) -> bool {
    let Some((os, arch)) = target.split_once('-') else {
        return false;
    };
    !os.is_empty()
        && !arch.is_empty()
        && !arch.contains('-')
        && os
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && arch
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Validates a 64-character hexadecimal SHA-256 digest.
pub(crate) fn is_valid_sha256(raw: &str) -> bool {
    let s = raw.trim();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse the leading 64-hex SHA-256 digest from a `.sha256` sidecar file.
pub(crate) fn parse_sha256_digest(raw: &str) -> Option<String> {
    let token = raw.split_whitespace().next()?;
    is_valid_sha256(token).then(|| token.to_ascii_lowercase())
}

/// Normalize and strictly validate an explicit `--version` argument (`0.6.25` -> `v0.6.25`).
pub(crate) fn normalize_version_tag(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--version must not be empty");
    }
    let tag = if trimmed.starts_with("rust-v") || trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    };
    if !is_strict_stable_tag(&tag) {
        bail!("invalid --version `{raw}` (expected semver like `0.6.25` or `v0.6.25`)");
    }
    Ok(tag)
}

fn version_display(tag: &str) -> String {
    tag.strip_prefix("rust-v")
        .or_else(|| tag.strip_prefix('v'))
        .unwrap_or(tag)
        .to_string()
}

/// Per-target downloadable artifact in a [`ClusterUpgradePlan`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UpgradeArtifact {
    pub url: String,
    pub sha256: String,
}

impl UpgradeArtifact {
    fn validate(&self, label: &str, target: &str) -> Result<()> {
        let url = self.url.trim();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            bail!("{label} artifact for `{target}` must have an https:// or http:// URL");
        }
        if !is_valid_sha256(&self.sha256) {
            bail!("{label} artifact for `{target}` is missing a valid 64-hex SHA-256 checksum");
        }
        Ok(())
    }

    fn normalized(&self) -> Self {
        Self {
            url: self.url.trim().to_string(),
            sha256: self.sha256.trim().to_ascii_lowercase(),
        }
    }
}

/// Cluster-wide rolling upgrade plan matching `hanzod`'s `/v1/ha/upgrade` schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ClusterUpgradePlan {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub artifacts: BTreeMap<String, UpgradeArtifact>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vm_artifacts: BTreeMap<String, UpgradeArtifact>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_by: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub cancelled: bool,
}

/// Distributed single-flight rolling lock reported by `GET /v1/ha/upgrade`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UpgradeLock {
    pub node_id: String,
    pub plan_id: String,
    #[serde(default)]
    pub acquired_at_ms: u64,
    #[serde(default)]
    pub lease_id: i64,
}

/// Per-node rolling upgrade state reported by `GET /v1/ha/upgrade`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NodeUpgradeStatus {
    pub node_id: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub binary_sha256: String,
    #[serde(default)]
    pub is_leader: bool,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
}

/// Cluster snapshot returned by `GET /v1/ha/upgrade`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UpgradeStatusSnapshot {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub local_version: String,
    #[serde(default)]
    pub local_binary_sha256: String,
    #[serde(default)]
    pub has_quorum: bool,
    #[serde(default)]
    pub writer_id: String,
    #[serde(default)]
    pub alive_peers: Vec<String>,
    #[serde(default)]
    pub required_quorum: usize,
    #[serde(default)]
    pub roll_order: Vec<String>,
    #[serde(default)]
    pub plan: Option<ClusterUpgradePlan>,
    #[serde(default)]
    pub lock: Option<UpgradeLock>,
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeUpgradeStatus>,
    #[serde(default)]
    pub local_decision: Value,
}

/// Terminal / in-progress classification of a rolling upgrade snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RolloutState {
    InProgress { completed: usize, total: usize },
    Completed { total: usize },
    Failed { reason: String },
}

/// Result of splitting native tools when `hanzod` or `hanzo-vm` is live on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostUpgradeSplit {
    pub local_native: Vec<String>,
    pub roll_hanzod: bool,
    pub roll_vm: bool,
}

/// Partition native tools so `node` (`hanzod` / `host`) and `vm` (`hanzo-vm`)
/// are never passed to raw `hanzo.sh/install.sh` when `hanzod` or `hanzo-vm` is active.
pub(crate) fn split_host_managed_tools(
    native: &[String],
    hanzod_active: bool,
    vm_active: bool,
) -> HostUpgradeSplit {
    let mut local_native = Vec::with_capacity(native.len());
    let mut roll_hanzod = false;
    let mut roll_vm = false;
    for name in native {
        match name.as_str() {
            "node" | "hanzod" | "hanzo-node" | "host" if hanzod_active => {
                roll_hanzod = true;
            }
            "vm" | "hanzo-vm" if hanzod_active || vm_active => {
                roll_vm = true;
                if hanzod_active {
                    roll_hanzod = true;
                }
            }
            _ => local_native.push(name.clone()),
        }
    }
    HostUpgradeSplit {
        local_native,
        roll_hanzod,
        roll_vm,
    }
}

/// Construct and strictly validate a [`ClusterUpgradePlan`] (fail-closed on
/// empty artifacts, invalid `<os>-<arch>` keys, bad URLs, or missing/malformed SHA-256).
pub(crate) fn build_cluster_upgrade_plan(
    version: &str,
    artifacts: BTreeMap<String, UpgradeArtifact>,
    vm_artifacts: BTreeMap<String, UpgradeArtifact>,
) -> Result<ClusterUpgradePlan> {
    let version = version.trim().to_string();
    if version.is_empty() {
        bail!("rolling upgrade plan version must not be empty");
    }
    if artifacts.is_empty() {
        bail!("rolling upgrade plan must contain at least one verified <os>-<arch> artifact");
    }
    let normalize_map = |label: &str,
                         raw: BTreeMap<String, UpgradeArtifact>|
     -> Result<BTreeMap<String, UpgradeArtifact>> {
        let mut out = BTreeMap::new();
        for (raw_target, art) in raw {
            let target = raw_target.trim().to_ascii_lowercase();
            if !is_valid_target_key(&target) {
                bail!(
                        "invalid {label} target key `{raw_target}`; expected <os>-<arch> (e.g. linux-amd64)"
                    );
            }
            art.validate(label, &target)?;
            out.insert(target, art.normalized());
        }
        Ok(out)
    };
    let artifacts = normalize_map("hanzod", artifacts)?;
    let vm_artifacts = normalize_map("hanzo-vm", vm_artifacts)?;
    let now_ms = now_timestamp_ms();
    let ver_slug: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let id = format!("cli-{ver_slug}-{now_ms}");
    Ok(ClusterUpgradePlan {
        id,
        version,
        artifacts,
        vm_artifacts,
        created_at_ms: now_ms,
        created_by: "hanzo-cli".to_string(),
        paused: false,
        cancelled: false,
    })
}

/// Determine the `<os>-<arch>` targets required by a cluster snapshot.
/// Heterogeneous HA clusters always include both `linux-amd64` and `linux-arm64`
/// in addition to every reported node target.
pub(crate) fn plan_targets_for_snapshot(snap: &UpgradeStatusSnapshot) -> Vec<String> {
    let mut targets = BTreeSet::new();
    let local = snap.target.trim().to_ascii_lowercase();
    if is_valid_target_key(&local) {
        targets.insert(local);
    }
    for st in snap.nodes.values() {
        if let Some(t) = st.target.as_deref() {
            let t = t.trim().to_ascii_lowercase();
            if is_valid_target_key(&t) {
                targets.insert(t);
            }
        }
    }
    let ha_cluster =
        snap.required_quorum > 1 || snap.roll_order.len() > 1 || snap.alive_peers.len() > 1;
    if ha_cluster {
        targets.insert("linux-amd64".to_string());
        targets.insert("linux-arm64".to_string());
    }
    if targets.is_empty() {
        if let Some(p) = current_platform() {
            targets.insert(p.to_string());
        } else {
            targets.insert("linux-amd64".to_string());
            targets.insert("linux-arm64".to_string());
        }
    }
    targets.into_iter().collect()
}

/// Refuse to start a rolling upgrade when HA quorum is degraded or another
/// node currently holds the cluster rolling-upgrade lock.
pub(crate) fn check_cluster_preflight(snap: &UpgradeStatusSnapshot) -> Result<()> {
    let mut alive_unique = BTreeSet::new();
    for p in &snap.alive_peers {
        let t = p.trim();
        if !t.is_empty() {
            alive_unique.insert(t);
        }
    }
    let mut member_unique = alive_unique.clone();
    for m in &snap.roll_order {
        let t = m.trim();
        if !t.is_empty() {
            member_unique.insert(t);
        }
    }
    if !snap.node_id.trim().is_empty() {
        member_unique.insert(snap.node_id.trim());
    }
    let total_members = member_unique.len();
    let alive_count = alive_unique.len();
    let ha_mode = snap.required_quorum > 1 || total_members > 1;

    if ha_mode {
        if !snap.has_quorum {
            bail!(
                "refusing rolling upgrade: cluster quorum is degraded (has_quorum=false, alive={alive_count}/{total_members}, required={})",
                snap.required_quorum
            );
        }
        if alive_count < snap.required_quorum {
            bail!(
                "refusing rolling upgrade: alive peers ({alive_count}) below required quorum ({})",
                snap.required_quorum
            );
        }
        if total_members >= 3 && alive_count.saturating_sub(1) < snap.required_quorum {
            bail!(
                "refusing rolling upgrade: cluster is degraded ({alive_count}/{total_members} alive); taking one node offline would risk quorum ({})",
                snap.required_quorum
            );
        }
        if total_members > 1 && snap.writer_id.trim().is_empty() {
            bail!("refusing rolling upgrade: no active Quasar leader elected");
        }
    }

    if let Some(lock) = &snap.lock {
        bail!(
            "refusing rolling upgrade: upgrade lock is held by node '{}' for plan '{}' (run `hanzo upgrade --status` or `hanzo upgrade --cancel`)",
            lock.node_id,
            lock.plan_id
        );
    }

    if let Some(action) = snap.local_decision.get("action").and_then(Value::as_str) {
        match action {
            "quorum_degraded" => {
                let reason = snap
                    .local_decision
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("cluster quorum is degraded");
                bail!("refusing rolling upgrade: {reason}");
            }
            "lock_held_by_other" => {
                let holder = snap
                    .local_decision
                    .get("holder")
                    .and_then(Value::as_str)
                    .unwrap_or("another node");
                bail!("refusing rolling upgrade: upgrade lock is held by '{holder}'");
            }
            _ => {}
        }
    }

    Ok(())
}

fn short_sha(sha: &str) -> &str {
    let trimmed = sha.trim();
    if trimmed.is_empty() {
        "-"
    } else if trimmed.len() >= 12 {
        &trimmed[..12]
    } else {
        trimmed
    }
}

fn ordered_snapshot_nodes(snap: &UpgradeStatusSnapshot) -> Vec<String> {
    let mut order = Vec::new();
    for id in &snap.roll_order {
        let id = id.trim();
        if !id.is_empty() && !order.iter().any(|x| x == id) {
            order.push(id.to_string());
        }
    }
    for id in snap.nodes.keys() {
        if !order.iter().any(|x| x == id) {
            order.push(id.clone());
        }
    }
    if order.is_empty() && !snap.node_id.trim().is_empty() {
        order.push(snap.node_id.trim().to_string());
    }
    order
}

fn target_sha_for_node<'a>(
    snap: &'a UpgradeStatusSnapshot,
    plan: &'a ClusterUpgradePlan,
    node_id: &str,
) -> Option<&'a str> {
    let node_target = snap
        .nodes
        .get(node_id)
        .and_then(|st| st.target.as_deref())
        .filter(|t| !t.trim().is_empty())
        .or_else(|| (node_id == snap.node_id).then_some(snap.target.as_str()))
        .map(|t| t.trim().to_ascii_lowercase());
    if let Some(art) = node_target.as_deref().and_then(|t| plan.artifacts.get(t)) {
        return Some(art.sha256.as_str());
    }
    if plan.artifacts.len() == 1 {
        return plan.artifacts.values().next().map(|a| a.sha256.as_str());
    }
    None
}

fn node_row_details(
    snap: &UpgradeStatusSnapshot,
    node_id: &str,
) -> (String, String, String, String) {
    let st = snap.nodes.get(node_id);
    let is_leader = (!snap.writer_id.is_empty() && snap.writer_id == node_id)
        || st.is_some_and(|s| s.is_leader);
    let role = if is_leader { "leader" } else { "follower" }.to_string();
    let current = st
        .map(|s| s.binary_sha256.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (node_id == snap.node_id).then_some(snap.local_binary_sha256.as_str()))
        .unwrap_or("");
    let target = snap
        .plan
        .as_ref()
        .and_then(|p| target_sha_for_node(snap, p, node_id))
        .unwrap_or("");
    let phase = match st {
        Some(s) => match s.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
            Some(err) => format!("{}: {err}", s.phase),
            None if !s.phase.trim().is_empty() => s.phase.clone(),
            None => "unknown".to_string(),
        },
        None if node_id == snap.node_id => snap
            .local_decision
            .get("action")
            .and_then(Value::as_str)
            .map(|a| match a {
                "no_plan" => "idle",
                "already_up_to_date" => "complete",
                other => other,
            })
            .unwrap_or("idle")
            .to_string(),
        None => "pending".to_string(),
    };
    (
        role,
        short_sha(current).to_string(),
        short_sha(target).to_string(),
        phase,
    )
}

/// Format a concise cluster rolling-upgrade status table for `hanzo upgrade --status`.
pub(crate) fn format_upgrade_status_snapshot(snap: &UpgradeStatusSnapshot) -> String {
    let mut out = String::new();
    let members = ordered_snapshot_nodes(snap);
    let total = members.len().max(snap.alive_peers.len()).max(1);
    let alive = snap.alive_peers.len();
    let quorum_label = if snap.has_quorum { "ok" } else { "DEGRADED" };
    let leader = if snap.writer_id.trim().is_empty() {
        "none"
    } else {
        snap.writer_id.trim()
    };
    out.push_str(&format!(
        "quorum: {quorum_label} ({alive}/{total} alive, required {}, leader: {leader})\n",
        snap.required_quorum
    ));
    match &snap.plan {
        Some(p) => {
            let targets: Vec<&str> = p.artifacts.keys().map(String::as_str).collect();
            let mut flags = Vec::new();
            if p.paused {
                flags.push("paused");
            }
            if p.cancelled {
                flags.push("cancelled");
            }
            let suffix = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(","))
            };
            let vm_suffix = if p.vm_artifacts.is_empty() {
                String::new()
            } else {
                format!(" +vm({})", p.vm_artifacts.len())
            };
            out.push_str(&format!(
                "plan:   {}  version {}  targets: {}{vm_suffix}{suffix}\n",
                p.id,
                p.version,
                targets.join(", ")
            ));
        }
        None => out.push_str("plan:   none\n"),
    }
    match &snap.lock {
        Some(l) => out.push_str(&format!("lock:   {} (plan {})\n", l.node_id, l.plan_id)),
        None => out.push_str("lock:   free\n"),
    }
    if !snap.roll_order.is_empty() {
        out.push_str(&format!("order:  {}\n", snap.roll_order.join(" -> ")));
    }

    let rows: Vec<(String, String, String, String, String)> = members
        .into_iter()
        .map(|id| {
            let (role, cur, tgt, phase) = node_row_details(snap, &id);
            (id, role, cur, tgt, phase)
        })
        .collect();
    let w_node = rows
        .iter()
        .map(|r| r.0.len())
        .max()
        .unwrap_or(0)
        .max("NODE".len());
    let w_role = rows
        .iter()
        .map(|r| r.1.len())
        .max()
        .unwrap_or(0)
        .max("ROLE".len());
    let w_cur = rows
        .iter()
        .map(|r| r.2.len())
        .max()
        .unwrap_or(0)
        .max("CURRENT".len());
    let w_tgt = rows
        .iter()
        .map(|r| r.3.len())
        .max()
        .unwrap_or(0)
        .max("TARGET".len());

    out.push_str(&format!(
        "{:<w_node$}  {:<w_role$}  {:<w_cur$}  {:<w_tgt$}  PHASE\n",
        "NODE", "ROLE", "CURRENT", "TARGET"
    ));
    for (node, role, cur, tgt, phase) in rows {
        out.push_str(&format!(
            "{node:<w_node$}  {role:<w_role$}  {cur:<w_cur$}  {tgt:<w_tgt$}  {phase}\n"
        ));
    }
    out
}

/// Evaluate whether an active rolling upgrade has completed, failed/blocked, or
/// is still in progress across all cluster nodes.
pub(crate) fn evaluate_rollout_state(
    snap: &UpgradeStatusSnapshot,
    expected_plan_id: &str,
) -> RolloutState {
    let Some(plan) = &snap.plan else {
        return RolloutState::Failed {
            reason: "rolling upgrade plan is no longer active".to_string(),
        };
    };
    if plan.cancelled {
        return RolloutState::Failed {
            reason: format!("rolling upgrade plan '{}' was cancelled", plan.id),
        };
    }
    if !expected_plan_id.is_empty() && plan.id != expected_plan_id {
        return RolloutState::Failed {
            reason: format!(
                "rolling upgrade plan '{expected_plan_id}' was superseded by '{}'",
                plan.id
            ),
        };
    }
    if plan.paused {
        return RolloutState::Failed {
            reason: format!("rolling upgrade plan '{}' is paused/blocked", plan.id),
        };
    }

    if let Some(action) = snap.local_decision.get("action").and_then(Value::as_str) {
        match action {
            "cancelled" => {
                return RolloutState::Failed {
                    reason: format!("rolling upgrade plan '{}' was cancelled", plan.id),
                };
            }
            "no_artifact_for_target" => {
                let target = snap
                    .local_decision
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or(&snap.target);
                return RolloutState::Failed {
                    reason: format!(
                        "node '{}' blocked: no artifact for target '{target}' in plan '{}'",
                        snap.node_id, plan.id
                    ),
                };
            }
            "quorum_degraded" => {
                let reason = snap
                    .local_decision
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("cluster quorum degraded");
                return RolloutState::Failed {
                    reason: format!("rolling upgrade blocked: {reason}"),
                };
            }
            _ => {}
        }
    }

    let members = ordered_snapshot_nodes(snap);
    if members.is_empty() {
        return RolloutState::InProgress {
            completed: 0,
            total: 0,
        };
    }
    let alive_set: BTreeSet<&str> = snap
        .alive_peers
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let mut completed = 0usize;
    for node_id in &members {
        let target_sha = target_sha_for_node(snap, plan, node_id);
        if let Some(st) = snap.nodes.get(node_id) {
            let belongs_to_plan = expected_plan_id.is_empty()
                || st
                    .plan_id
                    .as_deref()
                    .is_none_or(|pid| pid.trim().is_empty() || pid == expected_plan_id);
            let phase_lc = st.phase.trim().to_ascii_lowercase();
            let err_text = st.last_error.as_deref().filter(|e| !e.trim().is_empty());
            if belongs_to_plan
                && (err_text.is_some()
                    || matches!(
                        phase_lc.as_str(),
                        "error" | "failed" | "blocked" | "cancelled"
                    ))
            {
                let detail = err_text.unwrap_or("node entered terminal failure phase");
                return RolloutState::Failed {
                    reason: format!("node '{node_id}' {}: {detail}", st.phase),
                };
            }
            let alive_ok = alive_set.is_empty() || alive_set.contains(node_id.as_str());
            let sha_ok = match target_sha {
                Some(want) => st.binary_sha256.trim().eq_ignore_ascii_case(want),
                None => is_valid_sha256(&st.binary_sha256),
            };
            if alive_ok && phase_lc == "complete" && sha_ok && err_text.is_none() {
                completed += 1;
            }
        } else if node_id == &snap.node_id {
            let local_up_to_date = snap
                .local_decision
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|a| a == "already_up_to_date");
            let sha_ok = target_sha
                .is_some_and(|want| snap.local_binary_sha256.trim().eq_ignore_ascii_case(want));
            if local_up_to_date && sha_ok {
                completed += 1;
            }
        }
    }

    if completed == members.len() {
        RolloutState::Completed {
            total: members.len(),
        }
    } else {
        RolloutState::InProgress {
            completed,
            total: members.len(),
        }
    }
}

fn format_dry_run_plan(
    plan: &ClusterUpgradePlan,
    roll_order: &[String],
    local_native: &[String],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "dry-run: would submit Quasar rolling upgrade plan `{}` (hanzod {})\n",
        plan.id, plan.version
    ));
    if !roll_order.is_empty() {
        out.push_str(&format!("  roll order: {}\n", roll_order.join(" -> ")));
    }
    for (target, art) in &plan.artifacts {
        out.push_str(&format!(
            "  hanzod [{target}]: {}  sha256:{}\n",
            art.url,
            short_sha(&art.sha256)
        ));
    }
    for (target, art) in &plan.vm_artifacts {
        out.push_str(&format!(
            "  hanzo-vm [{target}]: {}  sha256:{}\n",
            art.url,
            short_sha(&art.sha256)
        ));
    }
    if !local_native.is_empty() {
        out.push_str(&format!(
            "  other local tools (not modified in --dry-run): {}\n",
            local_native.join(", ")
        ));
    }
    out
}

// ── Local `hanzod` UDS-first client (ZAP over UDS, loopback fallback) ────────

#[cfg(any(unix, test))]
fn candidate_uds_sockets_in(
    node_dir: &Path,
    hanzo_home: &Path,
    legacy_dirs: &[PathBuf],
    system_dirs: &[&Path],
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for name in UDS_SOCKET_NAMES {
        push(node_dir.join(name));
    }
    for name in UDS_SOCKET_NAMES {
        push(hanzo_home.join(name));
    }
    for dir in legacy_dirs {
        for name in UDS_SOCKET_NAMES {
            push(dir.join(name));
        }
    }
    for dir in system_dirs {
        for name in UDS_SOCKET_NAMES {
            push(dir.join(name));
        }
    }
    out
}

#[cfg(unix)]
fn active_local_uds_sockets() -> Vec<PathBuf> {
    let node_dir = crate::paths::node_dir_path();
    let home = crate::paths::hanzo_home();
    let custom = crate::paths::is_custom_home() || crate::paths::is_custom_data_dir();
    let legacy = if custom {
        Vec::new()
    } else {
        crate::paths::legacy_data_dirs()
    };
    let system_dirs: &[&Path] = if custom {
        &[]
    } else {
        &[Path::new("/run/hanzo"), Path::new("/var/lib/hanzo")]
    };
    candidate_uds_sockets_in(&node_dir, &home, &legacy, system_dirs)
        .into_iter()
        .filter(|cand| {
            std::fs::symlink_metadata(cand).is_ok()
                && std::os::unix::net::UnixStream::connect(cand).is_ok()
        })
        .collect()
}

fn parse_loopback_host_port(addr: &str) -> Option<(String, u16)> {
    let trimmed = addr.trim();
    let (raw_host, raw_port) = trimmed.rsplit_once(':')?;
    let port: u16 = raw_port.parse().ok()?;
    let host = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host);
    (!host.is_empty() && port > 0).then(|| (host.to_string(), port))
}

#[derive(Debug, Clone)]
enum LocalHanzodTransport {
    #[cfg(unix)]
    Uds(PathBuf),
    LoopbackZap {
        host: String,
        port: u16,
    },
    LoopbackHttp(String),
}

#[derive(Debug, Clone)]
struct LocalHanzod {
    transport: LocalHanzodTransport,
    token: String,
}

impl LocalHanzod {
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        limit: Duration,
    ) -> Result<(u16, Value)> {
        match &self.transport {
            #[cfg(unix)]
            LocalHanzodTransport::Uds(sock) => {
                let sent = crate::zap::send(sock, &method, path, &self.token, body);
                let reply = tokio::time::timeout(limit, sent)
                    .await
                    .map_err(|_| anyhow!("hanzod UDS timed out on {path}"))??;
                Ok((reply.status, reply.body))
            }
            LocalHanzodTransport::LoopbackZap { host, port } => {
                let ep = crate::zap::ZapEndpoint::TcpLoopback {
                    host: host.clone(),
                    port: *port,
                };
                let sent =
                    crate::zap::send_endpoint_with_org(&ep, &method, path, &self.token, None, body);
                let reply = tokio::time::timeout(limit, sent)
                    .await
                    .map_err(|_| anyhow!("hanzod loopback ZAP timed out on {path}"))??;
                Ok((reply.status, reply.body))
            }
            LocalHanzodTransport::LoopbackHttp(base_url) => {
                crate::commands::engine::hanzod_http_call(
                    base_url,
                    &method,
                    path,
                    &self.token,
                    body,
                    limit,
                )
                .await
            }
        }
    }

    async fn get_upgrade_snapshot(&self, limit: Duration) -> Result<(u16, Value)> {
        self.call(Method::GET, HA_UPGRADE_PATH, None, limit).await
    }
}

fn daemon_refusal(path: &str, status: u16, body: &Value) -> anyhow::Error {
    let why = body
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| body.to_string());
    anyhow!("hanzod {path} refused ({status}): {why}")
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) sends no signal and only checks process existence.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_comm_state(stat: &str) -> Option<(&str, char)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = &stat[open + 1..close];
    let state = stat[close + 1..].trim_start().chars().next()?;
    Some((comm, state))
}

#[cfg(target_os = "linux")]
fn proc_has_live_comm(predicate: impl Fn(&str) -> bool) -> bool {
    let self_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if parse_proc_stat_comm_state(&stat)
            .is_some_and(|(comm, state)| !matches!(state, 'Z' | 'X') && predicate(comm))
        {
            return true;
        }
    }
    false
}

fn detect_live_hanzod_process() -> bool {
    if crate::commands::host::hermetic_isolated() {
        return false;
    }
    #[cfg(unix)]
    if crate::commands::host::pid_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| raw.trim().parse::<i32>().ok())
        .is_some_and(pid_alive)
    {
        return true;
    }
    #[cfg(target_os = "linux")]
    if proc_has_live_comm(|comm| comm == "hanzod") {
        return true;
    }
    false
}

fn detect_live_vm_process() -> bool {
    if crate::commands::host::hermetic_isolated() {
        return false;
    }
    #[cfg(target_os = "linux")]
    if proc_has_live_comm(|comm| comm == "hanzo-vm" || comm.starts_with("hanzo-vm.")) {
        return true;
    }
    #[cfg(unix)]
    if std::os::unix::net::UnixStream::connect("/run/hanzo/vm.sock").is_ok() {
        return true;
    }
    false
}

enum LiveHostState {
    HaActive {
        client: LocalHanzod,
        snapshot: UpgradeStatusSnapshot,
    },
    DaemonAliveNoHa {
        reason: String,
    },
    Inactive,
}

async fn probe_transport(client: LocalHanzod) -> Option<LiveHostState> {
    let health_ok = matches!(
        client
            .call(Method::GET, HANZOD_HEALTH_PATH, None, LOCAL_PROBE_TIMEOUT)
            .await,
        Ok((200..=299, _))
    );
    match client.get_upgrade_snapshot(LOCAL_PROBE_TIMEOUT).await {
        Ok((200, body)) => match serde_json::from_value::<UpgradeStatusSnapshot>(body) {
            Ok(snapshot) => Some(LiveHostState::HaActive { client, snapshot }),
            Err(err) if health_ok => Some(LiveHostState::DaemonAliveNoHa {
                reason: format!("hanzod returned unexpected /v1/ha/upgrade JSON: {err}"),
            }),
            Err(_) => None,
        },
        Ok((status, body)) if health_ok || matches!(status, 401 | 403 | 404 | 501 | 503) => {
            let msg = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("rolling upgrade endpoint unavailable");
            Some(LiveHostState::DaemonAliveNoHa {
                reason: format!(
                    "hanzod is active, but /v1/ha/upgrade answered HTTP {status}: {msg}"
                ),
            })
        }
        Err(_) if health_ok => Some(LiveHostState::DaemonAliveNoHa {
            reason: "hanzod answered /health, but /v1/ha/upgrade timed out or failed".to_string(),
        }),
        _ => None,
    }
}

/// Probe local `hanzod`: ZAP over UDS FIRST (`hanzod.zap.sock` / `hanzod.sock`),
/// falling back to loopback (`127.0.0.1:3690`) only when no UDS socket is present.
async fn detect_live_host(cfg: &mut Config) -> LiveHostState {
    if crate::commands::host::hermetic_isolated() {
        return LiveHostState::Inactive;
    }
    let token = crate::commands::daemon::bearer(cfg)
        .await
        .unwrap_or_default();

    // 1. Local ZAP over UDS FIRST (grants Standing::Socket natively on Unix).
    #[cfg(unix)]
    for sock in active_local_uds_sockets() {
        let client = LocalHanzod {
            transport: LocalHanzodTransport::Uds(sock),
            token: token.clone(),
        };
        if let Some(state) = probe_transport(client).await {
            return state;
        }
    }

    // 2. Fallback to loopback (`127.0.0.1:3690`) when no UDS socket is present
    //    (e.g. Windows, or a system daemon whose UDS is owned by another user).
    let addr = crate::commands::host::http_addr();
    if let Some((host, port)) = parse_loopback_host_port(&addr) {
        let zap_client = LocalHanzod {
            transport: LocalHanzodTransport::LoopbackZap { host, port },
            token: token.clone(),
        };
        if let Some(state) = probe_transport(zap_client).await {
            return state;
        }
    }
    let http_client = LocalHanzod {
        transport: LocalHanzodTransport::LoopbackHttp(format!("http://{addr}")),
        token,
    };
    if let Some(state) = probe_transport(http_client).await {
        return state;
    }

    // 3. Process-level guard: never clobber a running `hanzod` even if its API is unreachable.
    if detect_live_hanzod_process() {
        return LiveHostState::DaemonAliveNoHa {
            reason: "a local hanzod process is running, but /v1/ha/upgrade is unreachable"
                .to_string(),
        };
    }

    LiveHostState::Inactive
}

// ── Multi-arch release resolution for ClusterUpgradePlan ─────────────────────

struct ReleaseResolveParams<'a> {
    factory_base: Option<&'a str>,
    factory_git_base: &'a str,
    repo: &'a str,
    binary: &'a str,
    requested_version: Option<&'a str>,
    token: Option<&'a str>,
}

fn candidate_release_assets(binary: &str, tag: &str, target: &str) -> Vec<String> {
    if binary == "hanzo-vm" {
        vec![
            format!("hanzo-vm-{tag}-{target}.tar.gz"),
            format!("hanzo-vm-{target}.tar.gz"),
            format!("hanzo-vm-{target}"),
        ]
    } else {
        vec![
            format!("{binary}-{target}"),
            format!("{binary}-{target}.tar.gz"),
        ]
    }
}

async fn fetch_sha256_sidecar(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    send_bearer: bool,
) -> Result<Option<String>> {
    let mut req = client.get(url).timeout(METADATA_TIMEOUT);
    if let Some(tok) = token.filter(|t| send_bearer && !t.is_empty()) {
        req = req.bearer_auth(tok);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    if !resp.status().is_success() {
        return Ok(None);
    }
    let body = resp
        .text()
        .await
        .with_context(|| format!("reading checksum from {url}"))?;
    match parse_sha256_digest(&body) {
        Some(sum) => Ok(Some(sum)),
        None => bail!("malformed SHA-256 checksum at {url}"),
    }
}

async fn fetch_factory_sha256sums_body(
    client: &reqwest::Client,
    factory_base: &str,
    repo: &str,
    tag: &str,
) -> Option<String> {
    if !is_safe_repo(repo) || !is_strict_stable_tag(tag) {
        return None;
    }
    let url = format!(
        "{}/{repo}/{tag}/SHA256SUMS",
        factory_base.trim_end_matches('/')
    );
    client
        .get(&url)
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()
}

/// Resolve release tag + per-platform `<os>-<arch>` artifact URLs + mandatory
/// 64-hex SHA-256 checksums. Fails closed if any requested target lacks a valid SHA-256.
async fn resolve_component_artifacts(
    client: &reqwest::Client,
    params: &ReleaseResolveParams<'_>,
    targets: &[String],
) -> Result<(String, BTreeMap<String, UpgradeArtifact>)> {
    if !is_safe_repo(params.repo) {
        bail!("invalid release repository `{}`", params.repo);
    }
    if !is_safe_ident(params.binary) {
        bail!("invalid binary name `{}`", params.binary);
    }
    if targets.is_empty() {
        bail!("at least one <os>-<arch> target is required");
    }

    let tag = match params.requested_version {
        Some(raw) => normalize_version_tag(raw)?,
        None => {
            let probe_target = targets.first().map(String::as_str).unwrap_or("linux-amd64");
            let probe_asset = format!("{}-{probe_target}.tar.gz", params.binary);
            let rel = resolve_latest_release(
                client,
                params.factory_base,
                params.factory_git_base,
                params.repo,
                Some(&probe_asset),
                params.token,
            )
            .await;
            match rel {
                Some(r) => r.tag,
                None => {
                    // Also probe raw binary name on Factory git if tarball probe returned None.
                    let raw_asset = format!("{}-{probe_target}", params.binary);
                    resolve_latest_release(
                        client,
                        params.factory_base,
                        params.factory_git_base,
                        params.repo,
                        Some(&raw_asset),
                        params.token,
                    )
                    .await
                    .map(|r| r.tag)
                    .with_context(|| {
                        format!(
                            "could not resolve latest release for {} ({probe_target})",
                            params.repo
                        )
                    })?
                }
            }
        }
    };

    let factory_sums = match params.factory_base {
        Some(base) => fetch_factory_sha256sums_body(client, base, params.repo, &tag).await,
        None => None,
    };
    let git_base = params.factory_git_base.trim_end_matches('/');
    let send_git_bearer = git_base == RELEASES;

    let mut artifacts = BTreeMap::new();
    for target in targets {
        let target_key = target.trim().to_ascii_lowercase();
        if !is_valid_target_key(&target_key) {
            bail!("invalid target `{target}` (expected <os>-<arch>)");
        }
        let candidates = candidate_release_assets(params.binary, &tag, &target_key);
        let mut resolved: Option<UpgradeArtifact> = None;

        if let Some(base) = params.factory_base.map(|b| b.trim_end_matches('/')) {
            for asset in &candidates {
                let url = format!("{base}/{}/{tag}/{asset}", params.repo);
                if let Some(sum) = factory_sums
                    .as_deref()
                    .and_then(|body| parse_sha256sums(body, asset))
                {
                    resolved = Some(UpgradeArtifact { url, sha256: sum });
                    break;
                }
                if let Some(sum) =
                    fetch_sha256_sidecar(client, &format!("{url}.sha256"), None, false).await?
                {
                    resolved = Some(UpgradeArtifact { url, sha256: sum });
                    break;
                }
            }
        }

        if resolved.is_none() {
            for asset in &candidates {
                let url = format!("{git_base}/{}/releases/download/{tag}/{asset}", params.repo);
                if let Some(sum) = fetch_sha256_sidecar(
                    client,
                    &format!("{url}.sha256"),
                    params.token,
                    send_git_bearer,
                )
                .await?
                {
                    resolved = Some(UpgradeArtifact { url, sha256: sum });
                    break;
                }
            }
        }

        let art = resolved.with_context(|| {
            format!(
                "refusing rolling upgrade: missing verified SHA-256 checksum for {} {tag} ({target_key})",
                params.binary
            )
        })?;
        art.validate(params.binary, &target_key)?;
        artifacts.insert(target_key, art.normalized());
    }

    Ok((tag, artifacts))
}

async fn watch_rolling_upgrade(
    client: &LocalHanzod,
    plan_id: &str,
    plan: &ClusterUpgradePlan,
) -> Result<()> {
    let deadline = Instant::now() + ROLLOUT_MAX_WAIT;
    let mut last_seen: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut unreachable_since: Option<Instant> = None;
    let mut noted_reload = false;

    loop {
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for rolling upgrade plan `{plan_id}` (hanzod {}) to complete",
                plan.version
            );
        }

        match client.get_upgrade_snapshot(HA_API_TIMEOUT).await {
            Ok((200, body)) => {
                unreachable_since = None;
                noted_reload = false;
                let snap: UpgradeStatusSnapshot = serde_json::from_value(body)
                    .context("decoding GET /v1/ha/upgrade status snapshot")?;

                for node_id in ordered_snapshot_nodes(&snap) {
                    let (role, cur, tgt, phase) = node_row_details(&snap, &node_id);
                    let sig = (role.clone(), cur.clone(), phase.clone());
                    if last_seen.get(&node_id) != Some(&sig) {
                        println!("  {node_id:<12} {role:<8} {cur} -> {tgt}  {phase}");
                        last_seen.insert(node_id, sig);
                    }
                }

                match evaluate_rollout_state(&snap, plan_id) {
                    RolloutState::Completed { total } => {
                        println!(
                            "{} rolling upgrade `{plan_id}` (hanzod {}) completed across {total} node(s)",
                            "✓".green(),
                            plan.version
                        );
                        print!("{}", format_upgrade_status_snapshot(&snap));
                        return Ok(());
                    }
                    RolloutState::Failed { reason } => {
                        print!("{}", format_upgrade_status_snapshot(&snap));
                        bail!("rolling upgrade `{plan_id}` failed: {reason}");
                    }
                    RolloutState::InProgress { .. } => {}
                }
            }
            Ok((status, body)) if status == 503 => {
                let since = *unreachable_since.get_or_insert_with(Instant::now);
                if !noted_reload {
                    println!("  waiting for local hanzod to finish reload…");
                    noted_reload = true;
                }
                if since.elapsed() > ROLLOUT_RELOAD_GRACE {
                    return Err(daemon_refusal(HA_UPGRADE_PATH, status, &body));
                }
            }
            Ok((status, body)) => {
                return Err(daemon_refusal(HA_UPGRADE_PATH, status, &body));
            }
            Err(err) => {
                let since = *unreachable_since.get_or_insert_with(Instant::now);
                if !noted_reload {
                    println!("  waiting for local hanzod to reconnect after reload…");
                    noted_reload = true;
                }
                if since.elapsed() > ROLLOUT_RELOAD_GRACE {
                    return Err(err).context(
                        "local hanzod did not reconnect after reload during rolling upgrade",
                    );
                }
            }
        }

        tokio::time::sleep(ROLLOUT_POLL_INTERVAL).await;
    }
}

pub async fn run(cfg: &mut Config, names: Vec<String>, options: Options) -> Result<()> {
    let factory_base = resolve_release_url(options.release_url.as_deref())?;
    let release_flag = factory_base.as_deref().unwrap_or("none");
    let force = options.force || std::env::var("HANZO_FORCE_REINSTALL").is_ok_and(|v| v == "1");
    let allow_downgrade =
        options.allow_downgrade || std::env::var("HANZO_ALLOW_DOWNGRADE").is_ok_and(|v| v == "1");

    if options.status {
        match detect_live_host(cfg).await {
            LiveHostState::HaActive { snapshot, .. } => {
                print!("{}", format_upgrade_status_snapshot(&snapshot));
                return Ok(());
            }
            LiveHostState::DaemonAliveNoHa { reason } => bail!("{reason}"),
            LiveHostState::Inactive => {
                bail!("local hanzod is not running (no active /v1/ha/upgrade endpoint)")
            }
        }
    }

    if options.cancel {
        match detect_live_host(cfg).await {
            LiveHostState::HaActive { client, .. } => {
                let (status, body) = client
                    .call(Method::DELETE, HA_UPGRADE_PATH, None, HA_API_TIMEOUT)
                    .await?;
                if status != 200 {
                    return Err(daemon_refusal(HA_UPGRADE_PATH, status, &body));
                }
                let id = body
                    .pointer("/plan/id")
                    .and_then(Value::as_str)
                    .unwrap_or("active");
                let ver = body
                    .pointer("/plan/version")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                println!(
                    "{} cancelled rolling upgrade plan `{id}` (version {ver})",
                    "✓".green()
                );
                return Ok(());
            }
            LiveHostState::DaemonAliveNoHa { reason } => bail!("{reason}"),
            LiveHostState::Inactive => {
                bail!("local hanzod is not running (cannot cancel rolling upgrade)")
            }
        }
    }

    if options.check {
        let targets = audit_targets(&names)?;
        let dir = here()?;
        let client = release_http_client()?;
        let token = factory_install_token();
        let rows = audit_dir(
            &client,
            &dir,
            &targets,
            factory_base.as_deref(),
            RELEASES,
            current_platform(),
            token.as_deref(),
        )
        .await;
        print!("{}", format_audit_table(&rows));
        let unavailable_count = rows
            .iter()
            .filter(|r| r.status == AuditStatus::Unavailable)
            .count();
        if unavailable_count > 0 {
            crate::warn(&format!(
                "could not resolve latest release for {unavailable_count} tool(s)"
            ));
        }
        return Ok(());
    }

    let requested_version_tag = options
        .version
        .as_deref()
        .map(normalize_version_tag)
        .transpose()?;

    let root = Root::need()?;
    let plan = plan(&names, |t| installed(&root, t))?;
    let host_state = detect_live_host(cfg).await;
    let vm_running = detect_live_vm_process();
    let hanzod_active = !matches!(host_state, LiveHostState::Inactive);
    let split = split_host_managed_tools(&plan.native, hanzod_active, vm_running);
    let mut failed = Vec::new();

    if split.roll_hanzod || split.roll_vm {
        match &host_state {
            LiveHostState::HaActive { client, snapshot } => {
                check_cluster_preflight(snapshot)?;
                let targets = plan_targets_for_snapshot(snapshot);
                let http_client = release_http_client()?;
                let token = factory_install_token();
                let node_params = ReleaseResolveParams {
                    factory_base: factory_base.as_deref(),
                    factory_git_base: RELEASES,
                    repo: "hanzoai/node",
                    binary: "hanzod",
                    requested_version: requested_version_tag.as_deref(),
                    token: token.as_deref(),
                };
                let (node_tag, node_artifacts) =
                    resolve_component_artifacts(&http_client, &node_params, &targets).await?;

                let vm_artifacts = if split.roll_vm {
                    let vm_params = ReleaseResolveParams {
                        factory_base: factory_base.as_deref(),
                        factory_git_base: RELEASES,
                        repo: "hanzoai/vm",
                        binary: "hanzo-vm",
                        requested_version: None,
                        token: token.as_deref(),
                    };
                    let (_, arts) =
                        resolve_component_artifacts(&http_client, &vm_params, &targets).await?;
                    arts
                } else if names.is_empty() && vm_running {
                    let vm_params = ReleaseResolveParams {
                        factory_base: factory_base.as_deref(),
                        factory_git_base: RELEASES,
                        repo: "hanzoai/vm",
                        binary: "hanzo-vm",
                        requested_version: None,
                        token: token.as_deref(),
                    };
                    match resolve_component_artifacts(&http_client, &vm_params, &targets).await {
                        Ok((_, arts)) => arts,
                        Err(err) => {
                            crate::warn(&format!(
                                "skipping hanzo-vm in rolling plan (live VM kept untouched): {err:#}"
                            ));
                            BTreeMap::new()
                        }
                    }
                } else {
                    BTreeMap::new()
                };

                let cluster_plan = build_cluster_upgrade_plan(
                    &version_display(&node_tag),
                    node_artifacts,
                    vm_artifacts,
                )?;

                if options.dry_run {
                    print!("{}", format_upgrade_status_snapshot(snapshot));
                    print!(
                        "{}",
                        format_dry_run_plan(
                            &cluster_plan,
                            &snapshot.roll_order,
                            &split.local_native
                        )
                    );
                    return Ok(());
                }

                println!(
                    "{} hanzod {} via Quasar rolling upgrade ({})",
                    "upgrading".bold(),
                    cluster_plan.version,
                    if snapshot.roll_order.is_empty() {
                        snapshot.node_id.clone()
                    } else {
                        snapshot.roll_order.join(" -> ")
                    }
                );
                let payload = serde_json::to_value(&cluster_plan)
                    .context("serializing ClusterUpgradePlan")?;
                let (status, body) = client
                    .call(
                        Method::POST,
                        HA_UPGRADE_PATH,
                        Some(&payload),
                        HA_API_TIMEOUT,
                    )
                    .await?;
                if status != 200 {
                    return Err(daemon_refusal(HA_UPGRADE_PATH, status, &body));
                }
                let plan_id = body
                    .pointer("/plan/id")
                    .and_then(Value::as_str)
                    .unwrap_or(&cluster_plan.id)
                    .to_string();
                watch_rolling_upgrade(client, &plan_id, &cluster_plan).await?;
            }
            LiveHostState::DaemonAliveNoHa { reason } => {
                bail!(
                    "refusing to overwrite running hanzod via install.sh ({reason}); enable /v1/ha/upgrade or stop hanzod first"
                );
            }
            LiveHostState::Inactive => {
                bail!(
                    "refusing to overwrite running hanzo-vm via install.sh; stop active microVMs first or upgrade through hanzod"
                );
            }
        }
    } else if options.dry_run {
        if let LiveHostState::HaActive { snapshot, .. } = &host_state {
            print!("{}", format_upgrade_status_snapshot(snapshot));
        }
        if !split.local_native.is_empty() {
            println!(
                "dry-run: would upgrade local native tools: {}",
                split.local_native.join(", ")
            );
        }
        if !plan.tools.is_empty() {
            let tool_names: Vec<&str> = plan.tools.iter().map(|t| t.name).collect();
            println!(
                "dry-run: would upgrade local agents: {}",
                tool_names.join(", ")
            );
        }
        return Ok(());
    }

    if !split.local_native.is_empty() {
        let dir = here()?;
        let client = release_http_client()?;
        let script = fetch_installer(&client, &[INSTALLER_SCRIPT, INSTALLER]).await?;
        let tools = table(&script);
        // Built-in / unavailable names are warned about and skipped rather than
        // handed to the installer, so one stale name cannot abort the rest of a
        // bare `hanzo upgrade`. `shipped` below still guards an unreadable table.
        let unavail = unavailable(&script);
        let (installable, skipped) = partition_native(&split.local_native, &tools, &unavail);
        for (name, reason) in &skipped {
            crate::warn(&format!("skipping {name}: {reason}"));
        }
        if installable.is_empty() && !names.is_empty() && !skipped.is_empty() {
            for (name, reason) in &skipped {
                failed.push(format!("{name} ({reason})"));
            }
        }
        let (native, missing) = shipped(&installable, &tools)?;
        failed.extend(
            missing
                .iter()
                .map(|n| format!("{n} (not in hanzo.sh's table)")),
        );
        if !native.is_empty() {
            println!(
                "{} {} → {}",
                "upgrading".bold(),
                native.join(", "),
                dir.display()
            );
        }
        if cfg!(windows) {
            let token = factory_install_token();
            for tool in native
                .iter()
                .filter_map(|n| tools.iter().find(|t| &t.name == n))
            {
                match fetch_release(
                    &client,
                    factory_base.as_deref(),
                    RELEASES,
                    tool,
                    "windows-amd64",
                    &dir,
                    FetchOptions {
                        force,
                        allow_downgrade,
                        token: token.as_deref(),
                    },
                )
                .await
                {
                    Ok(FetchOutcome::Installed { path, tag, source }) => println!(
                        "  {} {} {tag} ({}) → {}",
                        "✓".green(),
                        tool.name,
                        source.as_str(),
                        path.display()
                    ),
                    Ok(FetchOutcome::UpToDate { tag, source, .. }) => println!(
                        "  {} {} already up to date ({tag} via {})",
                        "✓".green(),
                        tool.name,
                        source.as_str()
                    ),
                    Ok(FetchOutcome::KeptNewer {
                        installed,
                        published,
                        source,
                        ..
                    }) => crate::warn(&format!(
                        "{}: already newer (installed {installed} > published {published} on {}) — keeping installed build (pass --allow-downgrade to downgrade)",
                        tool.name,
                        source.as_str()
                    )),
                    Err(e) => failed.push(format!("{} ({e:#})", tool.name)),
                }
            }
        } else if !native.is_empty() {
            let args = installer_args(&script, &dir, &native, release_flag, force, allow_downgrade);
            let mut envs = installer_env(release_flag, force, allow_downgrade);
            if let Some(ref ver) = requested_version_tag {
                envs.push(("HANZO_VERSION", ver.clone()));
            }
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(&script).arg("hanzo.sh").args(&args);
            for (k, v) in envs {
                cmd.env(k, v);
            }
            let status = cmd
                .status()
                .await
                .context("running the installer with sh")?;
            if !status.success() {
                failed.push(format!("{} ({status})", native.join(", ")));
            }
        }
    }

    let prefix = agents::prefix(&root);
    let mut npm_used = false;
    for t in &plan.tools {
        let ok = match t.upgrade {
            Upgrade::Npm(package) => {
                let npm = hanzo_gen::exe::find("npm")
                    .context("installing an agent needs npm (Node.js 20 or newer)")?;
                npm_used = true;
                println!(
                    "{} {} ({package}) → {}",
                    "upgrading".bold(),
                    t.title,
                    prefix.join("bin").display()
                );
                tokio::process::Command::from(hanzo_gen::exe::command(&npm))
                    .args([
                        "install",
                        "--global",
                        "--no-audit",
                        "--no-fund",
                        "--no-update-notifier",
                        "--loglevel=error",
                        "--prefix",
                    ])
                    .arg(&prefix)
                    .arg(format!("{package}@latest"))
                    .status()
                    .await
                    .with_context(|| format!("running npm for {package}"))?
                    .success()
            }
            Upgrade::Own(args) => match agents::find_program(&root, t.programs) {
                Some(bin) => {
                    println!(
                        "{} {} ({} {})",
                        "upgrading".bold(),
                        t.title,
                        bin.display(),
                        args.join(" ")
                    );
                    tokio::process::Command::from(hanzo_gen::exe::command(&bin))
                        .args(args)
                        .status()
                        .await
                        .with_context(|| format!("running {}", bin.display()))?
                        .success()
                }
                None => {
                    println!("  {} {} is not installed: see https://docs.hanzo.ai/docs/guides/coding for its installer", "✗".red(), t.title);
                    false
                }
            },
            Upgrade::Uv(package) => match hanzo_gen::exe::find("uv") {
                Some(uv) => {
                    println!(
                        "{} {} (uv tool upgrade {package})",
                        "upgrading".bold(),
                        t.title
                    );
                    tokio::process::Command::from(hanzo_gen::exe::command(uv))
                        .args(["tool", "upgrade", package])
                        .status()
                        .await
                        .context("running uv")?
                        .success()
                }
                None => {
                    println!(
                        "  {} {} upgrades with uv, which is not installed",
                        "✗".red(),
                        t.title
                    );
                    false
                }
            },
        };
        match (ok, agents::find_program(&root, t.programs)) {
            (true, Some(bin)) => {
                let v = hanzo_gen::exe::version(
                    &bin.display().to_string(),
                    hanzo_gen::backend::VERSION_WAIT,
                )
                .unwrap_or_else(|| "?".into());
                println!("  {} {} {v}", "✓".green(), t.name);
            }
            _ => failed.push(t.name.to_string()),
        }
    }
    if npm_used
        && std::env::var_os("PATH")
            .is_some_and(|p| !std::env::split_paths(&p).any(|d| d == prefix.join("bin")))
    {
        println!(
            "  {}",
            format!(
                "hanzo runs them from {} without it on PATH; add it to run them directly",
                prefix.join("bin").display()
            )
            .dimmed()
        );
    }

    if !failed.is_empty() {
        bail!("not upgraded: {}", failed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn nothing_named_is_everything_hanzo_ships_and_the_agents_installed() {
        let p = plan(&[], |t| t.name == "gemini" || t.name == "claude").unwrap();
        assert_eq!(p.native, names(NATIVE));
        assert!(p.native.iter().any(|n| n == "dev"));
        assert_eq!(
            p.tools.iter().map(|t| t.name).collect::<Vec<_>>(),
            ["claude", "gemini"]
        );
    }

    #[test]
    fn a_named_tool_is_sorted_to_the_way_it_upgrades() {
        let p = plan(
            &names(&[
                "hanzo-mcp",
                "qwen-code",
                "kilocode",
                "claude-code",
                "aider",
                "goose",
                "oi",
            ]),
            |_| false,
        )
        .unwrap();
        assert_eq!(p.native, names(&["mcp"]));
        let got: Vec<(&str, Upgrade)> = p.tools.iter().map(|t| (t.name, t.upgrade)).collect();
        assert_eq!(
            got,
            [
                ("qwen", Upgrade::Npm("@qwen-code/qwen-code")),
                ("kilo", Upgrade::Npm("@kilocode/cli")),
                ("claude", Upgrade::Own(&["update"])),
                ("aider", Upgrade::Uv("aider-chat")),
                ("goose", Upgrade::Own(&["update"])),
                ("interpreter", Upgrade::Own(&["update"])),
            ]
        );
    }

    #[test]
    fn an_unknown_name_is_refused_with_the_list() {
        let e = plan(&names(&["nope"]), |_| false).unwrap_err().to_string();
        assert!(
            e.contains(
                "upgradable: hanzo, dev, mcp, zt, node, cloud, claude, codex, interpreter, cursor"
            ),
            "{e}"
        );
        // `hanzo-gen` is embedded into `hanzo`, and `hanzo-engine` into `hanzod`.
        for n in ["gen", "hanzo-gen"] {
            let err = plan(&names(&[n]), |_| false).unwrap_err().to_string();
            assert!(err.contains("hanzo upgrade hanzo"), "{n}: {err}");
        }
        for n in ["engine", "hanzo-engine"] {
            let err = plan(&names(&[n]), |_| false).unwrap_err().to_string();
            assert!(err.contains("hanzo upgrade node"), "{n}: {err}");
        }
    }

    #[test]
    fn dev_is_upgraded_beside_hanzo_by_either_name() {
        assert_eq!(
            plan(&names(&["hanzo", "hanzo-dev"]), |_| false)
                .unwrap()
                .native,
            names(&["hanzo", "dev"])
        );
    }

    #[test]
    fn prefixed_product_names_upgrade_their_native_binaries() {
        let p = plan(&names(&["hanzo-mcp", "hanzo-zet"]), |_| false).unwrap();
        assert_eq!(p.native, names(&["mcp", "zt"]));
        assert!(p.tools.is_empty());
    }

    #[test]
    fn every_agent_can_be_named() {
        for t in tools() {
            assert_eq!(plan(&names(&[t.name]), |_| false).unwrap().tools, [t]);
        }
    }

    #[test]
    fn the_tool_table_is_read_out_of_hanzo_sh() {
        let script = "#!/bin/sh\nTOOLS='hanzo:Hanzo CLI:hanzoai/cli:hanzo:hanzo-cli\nmcp:hanzoai/mcp:hanzo-mcp:mcp\ngen:hanzo-gen:hanzoai/gen:gen:hanzo-gen\nzt:hanzozt/zt:zt:'\nrest\n";
        let t = table(script);
        assert_eq!(
            t.iter()
                .map(|n| (
                    n.name.as_str(),
                    n.repo.as_str(),
                    n.binary.as_str(),
                    n.alias.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("hanzo", "hanzoai/cli", "hanzo", "hanzo-cli"),
                ("mcp", "hanzoai/mcp", "hanzo-mcp", "mcp"),
                ("gen", "hanzoai/gen", "gen", "hanzo-gen"),
                ("zt", "hanzozt/zt", "zt", ""),
            ]
        );
        assert!(table("#!/bin/sh\necho no table\n").is_empty());
    }

    /// The rows of hanzo.sh's `TOOLS` table, as the live installer serves them.
    const LIVE_TABLE: &str = "#!/bin/sh\nTOOLS='hanzo:hanzo:hanzoai/cli:hanzo:hanzo-cli\nnode:hanzod:hanzoai/node:hanzod:hanzo-node\nzt:hanzozt:hanzozt/zt:zt:hanzozt\ngen:hanzo-gen:hanzoai/gen:gen:hanzo-gen\nmcp:hanzo-mcp:hanzoai/mcp:hanzo-mcp:mcp\ncloud:hanzo-cloud:hanzoai/cloud:hanzo-cloud:cloud'\nrest\n";

    /// hanzo.sh has no `dev` row yet: a bare upgrade says so and brings the rest.
    #[test]
    fn a_bare_upgrade_skips_only_what_the_installers_table_lacks() {
        let asked = plan(&[], |_| false).unwrap().native;
        let (installable, skipped) = partition_native(&asked, &table(LIVE_TABLE), &[]);
        assert_eq!(installable, names(&["hanzo", "mcp", "zt", "node", "cloud"]));
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, "dev");
    }

    #[test]
    fn names_are_split_by_what_the_installer_ships_in_order() {
        let (shipped, missing) =
            shipped(&names(&["hanzo", "gen", "ghost"]), &table(LIVE_TABLE)).unwrap();
        assert_eq!(shipped, names(&["hanzo", "gen"]));
        assert_eq!(missing, names(&["ghost"]));
    }

    #[test]
    fn a_table_that_cannot_be_read_is_an_error_not_every_name_missing() {
        let e = shipped(&names(&["hanzo"]), &table("#!/bin/sh\n"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("could not read the tool table"), "{e}");
    }

    /// A release server of one asset: the tarball and its `.sha256`, as Factory serves them.
    async fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = l.accept().await else {
                    return;
                };
                let files = files.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = c.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    let (status, body) = files
                        .iter()
                        .find(|(p, _)| *p == path)
                        .map(|(_, b)| ("200 OK", b.clone()))
                        .unwrap_or(("404 Not Found", Vec::new()));
                    let head = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = c.write_all(head.as_bytes()).await;
                    if !req.starts_with("HEAD ") {
                        let _ = c.write_all(&body).await;
                    }
                });
            }
        });
        base
    }

    fn tarball(name: &str, body: &[u8]) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        b.append_data(&mut h, name, body).unwrap();
        b.into_inner().unwrap().finish().unwrap()
    }

    #[tokio::test]
    async fn a_release_asset_is_checked_unpacked_and_swapped_in_beside_the_old_one() {
        use sha2::{Digest, Sha256};
        let tool = Native {
            name: "gen".into(),
            repo: "hanzoai/gen".into(),
            binary: "gen".into(),
            alias: String::new(),
        };
        let tgz = tarball("gen.exe", b"new build");
        let sum: String = Sha256::digest(&tgz)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let path = "/hanzoai/gen/releases/latest/download/gen-windows-amd64.tar.gz";
        let base = serve(vec![
            (path.into(), tgz.clone()),
            (
                format!("{path}.sha256"),
                format!("{sum}  gen-windows-amd64.tar.gz\n").into_bytes(),
            ),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gen.exe"), b"old build").unwrap();
        let client = reqwest::Client::new();
        let bin = fetch(&client, &base, &tool, "windows-amd64", dir.path())
            .await
            .unwrap();
        assert_eq!(bin, dir.path().join("gen.exe"));
        assert_eq!(std::fs::read(&bin).unwrap(), b"new build");
        assert!(!dir.path().join(".gen.exe.new").exists());

        // An asset that does not match its checksum is refused, and nothing is replaced.
        let bad = serve(vec![
            (path.into(), tarball("gen.exe", b"tampered")),
            (format!("{path}.sha256"), format!("{sum}  x\n").into_bytes()),
        ])
        .await;
        let e = fetch(&client, &bad, &tool, "windows-amd64", dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("does not match its checksum"), "{e}");
        assert_eq!(std::fs::read(&bin).unwrap(), b"new build");
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(older("8.6.1", "8.6.6"));
        assert!(older("8.9.0", "8.10.0"));
        assert!(!older("8.6.6", "8.6.6"));
        assert!(!older("8.6.7", "8.6.6"));
        assert!(!older("unknown", "8.6.6"));
    }

    #[test]
    fn an_installed_hanzo_is_replaced_only_when_the_release_is_no_older() {
        let v = |s: &str| Some(s.to_string());
        assert!(may_replace(None, None, false).is_ok());
        assert!(may_replace(Some(v("8.6.6")), v("8.6.7"), false).is_ok());
        assert!(may_replace(Some(v("8.6.6")), v("8.6.1"), false).is_err());
        assert!(may_replace(Some(None), v("8.6.7"), false).is_err());
        assert!(may_replace(Some(v("8.6.6")), None, false).is_err());
        assert!(may_replace(Some(None), None, true).is_ok());
    }

    /// The Windows path, whole: an installed hanzo that says no version stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_installed_hanzo_is_not_replaced() {
        use sha2::{Digest, Sha256};
        let tool = Native {
            name: "hanzo".into(),
            repo: "hanzoai/cli".into(),
            binary: "hanzo".into(),
            alias: String::new(),
        };
        let tgz = tarball("hanzo.exe", b"#!/bin/sh\necho hanzo 9.9.9\n");
        let sum: String = Sha256::digest(&tgz)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let path = "/hanzoai/cli/releases/latest/download/hanzo-windows-amd64.tar.gz";
        let base = serve(vec![
            (path.into(), tgz),
            (format!("{path}.sha256"), sum.into_bytes()),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hanzo.exe"), b"not a program").unwrap();
        let e = fetch(
            &reqwest::Client::new(),
            &base,
            &tool,
            "windows-amd64",
            dir.path(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("cannot be read"), "{e}");
        assert_eq!(
            std::fs::read(dir.path().join("hanzo.exe")).unwrap(),
            b"not a program"
        );
    }

    #[test]
    fn a_binary_uv_placed_is_a_link_into_its_tool_directory() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("share/uv/tools/aider-chat/bin");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("aider"), "").unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(real.join("aider"), bin.join("aider")).unwrap();
        #[cfg(unix)]
        assert!(by_uv(&bin.join("aider")));
        std::fs::write(bin.join("plain"), "").unwrap();
        assert!(!by_uv(&bin.join("plain")));
    }

    #[test]
    fn bare_upgrade_skips_builtin_engine_and_continues_with_installable_tools() {
        let script = "\
#!/bin/sh
TOOLS='hanzo:hanzo:hanzoai/cli:hanzo:hanzo-cli
dev:dev:hanzoai/dev:dev:hanzo-dev
node:hanzod:hanzoai/node:hanzod:hanzo-node
zt:hanzozt:hanzozt/zt:zt:hanzozt
gen:hanzo-gen:hanzoai/gen:gen:hanzo-gen
mcp:hanzo-mcp:hanzoai/mcp:hanzo-mcp:mcp
cloud:hanzo-cloud:hanzoai/cloud:hanzo-cloud:cloud'

unavailable_rows() {
    cat <<'ROWS'
desktop|no standalone desktop release is published yet
engine|the engine is built into hanzod; install hanzod
bot|source is at git@git.hanzo.zt:hanzoai/bot.git; its current release has no prebuilt binaries
ROWS
}
";
        let avail = table(script);
        let unavail = unavailable(script);
        assert_eq!(unavail.len(), 3);
        assert_eq!(
            unavail[1],
            (
                "engine".into(),
                "the engine is built into hanzod; install hanzod".into()
            )
        );

        // `hanzo-gen` is embedded inside `hanzo`; `dev` is the interface it opens
        // in a terminal, so a bare upgrade brings both.
        let p = plan(&[], |_| false).unwrap();
        assert!(p.native.iter().any(|n| n == "hanzo"), "{:?}", p.native);
        assert!(p.native.iter().any(|n| n == "dev"), "{:?}", p.native);
        let (installable, skipped) = partition_native(&p.native, &avail, &unavail);
        assert_eq!(installable, p.native);
        assert!(skipped.is_empty(), "{skipped:?}");
        let (native, missing) = shipped(&installable, &avail).unwrap();
        assert_eq!(native, p.native);
        assert!(missing.is_empty(), "{missing:?}");

        // An unavailable name requested alongside a real one is warned about and
        // skipped, leaving the installable tool to be upgraded.
        let (installable, skipped) =
            partition_native(&names(&["engine", "hanzo"]), &avail, &unavail);
        assert_eq!(installable, names(&["hanzo"]));
        assert_eq!(
            skipped,
            vec![(
                "engine".into(),
                "the engine is built into hanzod; install hanzod".into()
            )]
        );
    }

    #[tokio::test]
    async fn fetch_installer_skips_html_and_uses_shell_script_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /install.sh ") {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-shellscript\r\nContent-Length: 18\r\nConnection: close\r\n\r\n#!/bin/sh\necho ok\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 21\r\nConnection: close\r\n\r\n<!DOCTYPE html><html>"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = reqwest::Client::new();
        let root = format!("http://{addr}/");
        let script_url = format!("http://{addr}/install.sh");

        // HTML at root is skipped and /install.sh succeeds.
        let got = fetch_installer(&client, &[&root, &script_url])
            .await
            .unwrap();
        assert!(got.starts_with("#!/bin/sh"), "{got}");

        // HTML-only returns the canonical error.
        let err = fetch_installer(&client, &[&root]).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("hanzo.sh did not answer with an installer"),
            "{err}"
        );

        let _ = server.await;
    }

    #[tokio::test]
    async fn fetch_installer_retries_transient_503_before_succeeding() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for attempt in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = if attempt < 2 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-shellscript\r\nContent-Length: 18\r\nConnection: close\r\n\r\n#!/bin/sh\necho ok\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/install.sh");
        let got = fetch_installer_with_delays(
            &client,
            &[&url],
            &[std::time::Duration::ZERO, std::time::Duration::ZERO],
        )
        .await
        .unwrap();
        assert!(got.starts_with("#!/bin/sh"), "{got}");
        let _ = server.await;
    }

    #[test]
    fn release_url_validation_accepts_https_or_none_and_rejects_insecure_or_injected() {
        assert_eq!(
            resolve_release_url(None).unwrap(),
            Some(DEFAULT_RELEASE_BASE_URL.to_string())
        );
        assert_eq!(
            resolve_release_url(Some("   ")).unwrap(),
            Some(DEFAULT_RELEASE_BASE_URL.to_string())
        );
        assert_eq!(resolve_release_url(Some("none")).unwrap(), None);
        assert_eq!(
            resolve_release_url(Some("https://mirror.hanzo.zt/releases/")).unwrap(),
            Some("https://mirror.hanzo.zt/releases".to_string())
        );
        for bad in [
            "http://insecure.example/releases",
            "https://",
            "https://user:pass@hanzo.sh/releases",
            "https://hanzo.sh/releases?x=1",
            "https://hanzo.sh/releases#frag",
            "https://hanzo.sh/releases\nfoo",
            "file:///etc/passwd",
            "NONE",
        ] {
            assert!(
                resolve_release_url(Some(bad)).is_err(),
                "expected err for {bad:?}"
            );
        }
    }

    #[test]
    fn semver_and_sha256sums_and_refs_parsing_are_strict() {
        assert_eq!(
            parse_binary_version_output("hanzo 8.6.6\n").map(|(s, v)| (
                s,
                v.major,
                v.minor,
                v.patch,
                v.prerelease
            )),
            Some(("8.6.6".into(), 8, 6, 6, false))
        );
        assert_eq!(
            parse_binary_version_output("hanzo-mcp rust-v1.1.24-rc.1 (abc)\n").map(|(s, v)| (
                s,
                v.major,
                v.minor,
                v.patch,
                v.prerelease
            )),
            Some(("1.1.24-rc.1".into(), 1, 1, 24, true))
        );
        let rc = parse_semver_version("1.2.3-rc.1").unwrap().1;
        let stable = parse_semver_version("1.2.3").unwrap().1;
        assert!(rc < stable);
        assert!(parse_binary_version_output("usage: foo --version\n").is_none());

        assert!(is_strict_stable_tag("v1.2.3"));
        assert!(is_strict_stable_tag("rust-v1.1.24"));
        assert!(!is_strict_stable_tag("v01.2.3"));
        assert!(!is_strict_stable_tag("v1.2.3-rc.1"));
        assert!(!is_strict_stable_tag("../../evil"));

        let sha = "a".repeat(64);
        let sums = format!("{sha} *hanzo-windows-amd64.tar.gz\n");
        assert_eq!(
            parse_sha256sums(&sums, "hanzo-windows-amd64.tar.gz"),
            Some(sha.clone())
        );
        assert_eq!(parse_sha256sums(&sums, "hanzoXwindows-amd64.tar.gz"), None);

        let refs = b"001e# service=git-upload-pack\n0000003faaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/tags/v1.0.0\0multi_ack\n003fbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/tags/v1.2.0\n003fcccccccccccccccccccccccccccccccccccccccc refs/tags/v1.2.0^{}\n003fdddddddddddddddddddddddddddddddddddddddd refs/tags/rust-v0.9.0\n003feeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee refs/tags/v1.2.0-rc.1\n";
        assert_eq!(
            parse_git_refs_tags(refs),
            vec!["v1.2.0", "v1.0.0", "rust-v0.9.0"]
        );
    }

    #[test]
    fn installer_args_and_env_forward_flags_cleanly() {
        let dir = Path::new("/tmp/bin");
        let native = names(&["hanzo", "zt"]);
        let modern_script = "#!/bin/sh\n# supports --release-url --force --allow-downgrade\n";
        let legacy_script = "#!/bin/sh\n# supports --dir only\n";

        let args = installer_args(
            modern_script,
            dir,
            &native,
            "https://mirror.example/releases",
            true,
            true,
        );
        let args_s: Vec<String> = args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args_s,
            vec![
                "--dir",
                "/tmp/bin",
                "--release-url",
                "https://mirror.example/releases",
                "--force",
                "--allow-downgrade",
                "hanzo",
                "zt",
            ]
        );
        assert_eq!(
            installer_env("https://mirror.example/releases", true, true),
            vec![
                (
                    "HANZO_RELEASE_BASE_URL",
                    "https://mirror.example/releases".into()
                ),
                ("HANZO_FORCE_REINSTALL", "1".into()),
                ("HANZO_ALLOW_DOWNGRADE", "1".into()),
            ]
        );
        assert_eq!(
            installer_args(modern_script, dir, &names(&["hanzo"]), "none", false, false)
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec!["--dir", "/tmp/bin", "--release-url", "none", "hanzo"]
        );
        // Legacy/cached scripts only receive --dir + tool names; flags still pass via env.
        assert_eq!(
            installer_args(
                legacy_script,
                dir,
                &names(&["hanzo"]),
                "https://mirror.example/releases",
                true,
                true
            )
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
            vec!["--dir", "/tmp/bin", "hanzo"]
        );
        assert_eq!(
            installer_env("none", false, false),
            vec![("HANZO_RELEASE_BASE_URL", "none".into())]
        );
    }

    #[test]
    fn tar_root_entry_checks_are_strict() {
        assert!(is_root_tar_entry(Path::new("hanzo.exe"), "hanzo.exe"));
        assert!(is_root_tar_entry(Path::new("./hanzo.exe"), "hanzo.exe"));
        assert!(!is_root_tar_entry(
            Path::new("examples/hanzo.exe"),
            "hanzo.exe"
        ));
        assert!(!is_root_tar_entry(Path::new("../hanzo.exe"), "hanzo.exe"));
        let dev_target = audit_targets(&names(&["dev"])).unwrap();
        assert_eq!(
            dev_target,
            vec![AuditTarget {
                repo: "hanzoai/dev".into(),
                binary: "dev".into(),
            }]
        );
        let hanzo_dev_target = audit_targets(&names(&["hanzo-dev"])).unwrap();
        assert_eq!(hanzo_dev_target, dev_target);
    }

    #[test]
    fn dev_tool_table_resolves_canonical_hanzoai_dev_repo() {
        let canonical = "\
#!/bin/sh
TOOLS='hanzo:hanzo:hanzoai/cli:hanzo:hanzo-cli
dev:dev:hanzoai/dev:dev:hanzo-dev'
";
        let rows = table(canonical);
        let dev = rows.iter().find(|t| t.name == "dev").unwrap();
        assert_eq!(dev.repo, "hanzoai/dev");
        assert_eq!(dev.binary, "dev");
        assert_eq!(dev.alias, "hanzo-dev");

        let legacy = "\
#!/bin/sh
TOOLS='dev:dev:hanzoai/codex:dev:hanzo-dev'
";
        let legacy_rows = table(legacy);
        let legacy_dev = legacy_rows.iter().find(|t| t.name == "dev").unwrap();
        assert_eq!(legacy_dev.repo, "hanzoai/dev");
        assert_eq!(legacy_dev.binary, "dev");
        assert_eq!(legacy_dev.alias, "hanzo-dev");
    }

    #[tokio::test]
    async fn audit_check_reports_factory_git_fallback_and_zero_mutations() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let write_stub = |name: &str, ver: &str| {
            let p = dir.path().join(exe_filename(name));
            std::fs::write(&p, format!("#!/bin/sh\necho '{name} {ver}'\n")).unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        };
        write_stub("hanzo", "1.2.3");
        write_stub("hanzod", "0.5.0");
        write_stub("zt", "2.0.0");
        // gen intentionally absent -> not-installed

        let factory = serve(vec![
            ("/hanzoai/cli/latest.txt".into(), b"v1.2.3\n".to_vec()),
            ("/hanzoai/node/latest.txt".into(), b"v0.6.0\n".to_vec()),
            ("/hanzozt/zt/latest.txt".into(), b"v1.5.0\n".to_vec()),
            ("/hanzoai/gen/latest.txt".into(), b"v0.4.0\n".to_vec()),
        ])
        .await;
        let git_refs = b"003fbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/tags/rust-v1.1.24\n";
        let factory_git = serve(vec![
            (
                "/hanzoai/mcp.git/info/refs?service=git-upload-pack".into(),
                git_refs.to_vec(),
            ),
            (
                "/hanzoai/mcp/releases/download/rust-v1.1.24/hanzo-mcp-linux-amd64.tar.gz.sha256"
                    .into(),
                Vec::new(),
            ),
            (
                "/hanzoai/mcp/releases/download/rust-v1.1.24/hanzo-mcp-linux-amd64.tar.gz".into(),
                Vec::new(),
            ),
        ])
        .await;
        write_stub("hanzo-mcp", "1.1.23");

        let before: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let targets =
            audit_targets(&names(&["hanzo", "hanzod", "zt", "gen", "hanzo-mcp"])).unwrap();
        let client = reqwest::Client::new();
        let rows = audit_dir(
            &client,
            dir.path(),
            &targets,
            Some(&factory),
            &factory_git,
            Some("linux-amd64"),
            None,
        )
        .await;
        let after: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(before, after, "audit must perform zero mutations");

        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows[0],
            AuditRow {
                tool: "hanzo".into(),
                installed: Some("1.2.3".into()),
                latest: Some("v1.2.3".into()),
                source: Some(ReleaseSource::Factory),
                status: AuditStatus::UpToDate,
            }
        );
        assert_eq!(
            rows[1],
            AuditRow {
                tool: "hanzod".into(),
                installed: Some("0.5.0".into()),
                latest: Some("v0.6.0".into()),
                source: Some(ReleaseSource::Factory),
                status: AuditStatus::UpgradeAvailable,
            }
        );
        assert_eq!(
            rows[2],
            AuditRow {
                tool: "zt".into(),
                installed: Some("2.0.0".into()),
                latest: Some("v1.5.0".into()),
                source: Some(ReleaseSource::Factory),
                status: AuditStatus::LocalNewer,
            }
        );
        assert_eq!(
            rows[3],
            AuditRow {
                tool: "gen".into(),
                installed: None,
                latest: Some("v0.4.0".into()),
                source: Some(ReleaseSource::Factory),
                status: AuditStatus::NotInstalled,
            }
        );
        assert_eq!(
            rows[4],
            AuditRow {
                tool: "hanzo-mcp".into(),
                installed: Some("1.1.23".into()),
                latest: Some("rust-v1.1.24".into()),
                source: Some(ReleaseSource::FactoryGit),
                status: AuditStatus::UpgradeAvailable,
            }
        );

        let rendered = format_audit_table(&rows);
        assert!(rendered.contains("TOOL"), "{rendered}");
        assert!(rendered.contains("up-to-date"), "{rendered}");
        assert!(rendered.contains("upgrade-available"), "{rendered}");
        assert!(rendered.contains("local-newer"), "{rendered}");
        assert!(rendered.contains("not-installed"), "{rendered}");
        assert!(rendered.contains("factory"), "{rendered}");
        assert!(rendered.contains("factory-git"), "{rendered}");
    }

    #[tokio::test]
    async fn fetch_release_prefers_factory_respects_antidowngrade_and_falls_back_to_factory_git() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let tool = Native {
            name: "hanzo".into(),
            repo: "hanzoai/cli".into(),
            binary: "hanzo".into(),
            alias: String::new(),
        };
        let body = b"#!/bin/sh\necho 'hanzo 1.2.3'\n";
        let tgz = tarball("hanzo.exe", body);
        let sum: String = Sha256::digest(&tgz)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let asset = "hanzo-windows-amd64.tar.gz";
        let factory = serve(vec![
            ("/hanzoai/cli/latest.txt".into(), b"v1.2.3\n".to_vec()),
            (
                "/hanzoai/cli/v1.2.3/SHA256SUMS".into(),
                format!("{sum} *{asset}\n").into_bytes(),
            ),
            (format!("/hanzoai/cli/v1.2.3/{asset}"), tgz.clone()),
        ])
        .await;
        let git_refs = b"003faaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/tags/v1.2.4\n";
        let body_git = b"#!/bin/sh\necho 'hanzo 1.2.4'\n";
        let tgz_git = tarball("hanzo.exe", body_git);
        let sum_git: String = Sha256::digest(&tgz_git)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let factory_git = serve(vec![
            (
                "/hanzoai/cli.git/info/refs?service=git-upload-pack".into(),
                git_refs.to_vec(),
            ),
            (
                format!("/hanzoai/cli/releases/download/v1.2.4/{asset}.sha256"),
                format!("{sum_git}  {asset}\n").into_bytes(),
            ),
            (
                format!("/hanzoai/cli/releases/download/v1.2.4/{asset}"),
                tgz_git,
            ),
        ])
        .await;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("hanzo.exe");
        std::fs::write(&target, b"#!/bin/sh\necho 'hanzo 9.9.9'\n").unwrap();
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&target, perms).unwrap();

        let client = reqwest::Client::new();
        // 1. Newer local build is kept unless allow_downgrade = true.
        let kept = fetch_release(
            &client,
            Some(&factory),
            &factory_git,
            &tool,
            "windows-amd64",
            dir.path(),
            FetchOptions {
                force: false,
                allow_downgrade: false,
                token: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            kept,
            FetchOutcome::KeptNewer {
                path: target.clone(),
                installed: "9.9.9".into(),
                published: "v1.2.3".into(),
                source: ReleaseSource::Factory,
            }
        );
        assert!(String::from_utf8_lossy(&std::fs::read(&target).unwrap()).contains("9.9.9"));

        // 2. allow_downgrade = true installs from Factory channel.
        let installed = fetch_release(
            &client,
            Some(&factory),
            &factory_git,
            &tool,
            "windows-amd64",
            dir.path(),
            FetchOptions {
                force: false,
                allow_downgrade: true,
                token: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            installed,
            FetchOutcome::Installed {
                path: target.clone(),
                tag: "v1.2.3".into(),
                source: ReleaseSource::Factory,
            }
        );

        // 3. Same version skips unless force = true.
        let up_to_date = fetch_release(
            &client,
            Some(&factory),
            &factory_git,
            &tool,
            "windows-amd64",
            dir.path(),
            FetchOptions {
                force: false,
                allow_downgrade: false,
                token: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            up_to_date,
            FetchOutcome::UpToDate {
                path: target.clone(),
                tag: "v1.2.3".into(),
                source: ReleaseSource::Factory,
            }
        );

        // 4. force = true re-downloads even at the same version.
        let forced = fetch_release(
            &client,
            Some(&factory),
            &factory_git,
            &tool,
            "windows-amd64",
            dir.path(),
            FetchOptions {
                force: true,
                allow_downgrade: false,
                token: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            forced,
            FetchOutcome::Installed {
                path: target.clone(),
                tag: "v1.2.3".into(),
                source: ReleaseSource::Factory,
            }
        );

        // 5. factory_base = None falls back directly to Factory git tags/releases.
        let git_installed = fetch_release(
            &client,
            None,
            &factory_git,
            &tool,
            "windows-amd64",
            dir.path(),
            FetchOptions {
                force: false,
                allow_downgrade: false,
                token: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            git_installed,
            FetchOutcome::Installed {
                path: target,
                tag: "v1.2.4".into(),
                source: ReleaseSource::FactoryGit,
            }
        );
    }

    #[test]
    fn cli_upgrade_flags_and_tool_selection_parse_cleanly() {
        use clap::Parser;

        match crate::Cli::try_parse_from(["hanzo", "upgrade", "--status"])
            .unwrap()
            .command
        {
            Some(crate::Commands::Upgrade {
                status,
                cancel,
                dry_run,
                version,
                tools,
                ..
            }) => {
                assert!(status);
                assert!(!cancel);
                assert!(!dry_run);
                assert_eq!(version, None);
                assert!(tools.is_empty());
            }
            _ => panic!("expected Commands::Upgrade --status"),
        }

        match crate::Cli::try_parse_from(["hanzo", "upgrade", "--cancel"])
            .unwrap()
            .command
        {
            Some(crate::Commands::Upgrade { status, cancel, .. }) => {
                assert!(!status);
                assert!(cancel);
            }
            _ => panic!("expected Commands::Upgrade --cancel"),
        }

        match crate::Cli::try_parse_from([
            "hanzo",
            "upgrade",
            "--dry-run",
            "--version",
            "0.6.25",
            "hanzod",
            "vm",
        ])
        .unwrap()
        .command
        {
            Some(crate::Commands::Upgrade {
                tools,
                dry_run,
                version,
                status,
                cancel,
                ..
            }) => {
                assert_eq!(tools, vec!["hanzod", "vm"]);
                assert!(dry_run);
                assert_eq!(version.as_deref(), Some("0.6.25"));
                assert!(!status);
                assert!(!cancel);
            }
            _ => panic!("expected Commands::Upgrade --dry-run --version"),
        }

        assert!(crate::Cli::try_parse_from(["hanzo", "upgrade", "--status", "--cancel"]).is_err());
        assert!(crate::Cli::try_parse_from(["hanzo", "upgrade", "--cancel", "--dry-run"]).is_err());

        let selected = plan(
            &names(&["hanzod", "host", "vm", "hanzo-vm", "hanzo"]),
            |_| false,
        )
        .unwrap();
        assert_eq!(
            selected.native,
            names(&["node", "node", "vm", "vm", "hanzo"])
        );

        assert_eq!(normalize_version_tag("0.6.25").unwrap(), "v0.6.25");
        assert_eq!(normalize_version_tag("v0.6.25").unwrap(), "v0.6.25");
        assert_eq!(
            normalize_version_tag("rust-v1.1.24").unwrap(),
            "rust-v1.1.24"
        );
        for bad in ["", "  ", "01.2.3", "v1.2.3-rc.1", "../../evil"] {
            assert!(
                normalize_version_tag(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn cluster_plan_construction_and_fail_closed_sha256_validation() {
        let amd64_sha = "A".repeat(64);
        let arm64_sha = "b".repeat(64);
        let vm_amd64_sha = "c".repeat(64);
        let vm_arm64_sha = "d".repeat(64);

        let mut artifacts = BTreeMap::new();
        artifacts.insert(
            "LINUX-AMD64".to_string(),
            UpgradeArtifact {
                url: "https://hanzo.sh/releases/hanzoai/node/v0.6.25/hanzod-linux-amd64"
                    .to_string(),
                sha256: amd64_sha.clone(),
            },
        );
        artifacts.insert(
            "linux-arm64".to_string(),
            UpgradeArtifact {
                url: "https://hanzo.sh/releases/hanzoai/node/v0.6.25/hanzod-linux-arm64"
                    .to_string(),
                sha256: arm64_sha.clone(),
            },
        );

        let plan_no_vm =
            build_cluster_upgrade_plan("0.6.25", artifacts.clone(), BTreeMap::new()).unwrap();
        assert_eq!(plan_no_vm.version, "0.6.25");
        assert!(!plan_no_vm.paused);
        assert!(!plan_no_vm.cancelled);
        assert_eq!(
            plan_no_vm.artifacts["linux-amd64"].sha256,
            amd64_sha.to_ascii_lowercase()
        );
        assert_eq!(plan_no_vm.artifacts["linux-arm64"].sha256, arm64_sha);
        let raw_json = serde_json::to_value(&plan_no_vm).unwrap();
        assert!(
            raw_json.get("vm_artifacts").is_none(),
            "empty vm_artifacts should be omitted from JSON"
        );

        let mut vm_artifacts = BTreeMap::new();
        vm_artifacts.insert(
            "linux-amd64".to_string(),
            UpgradeArtifact {
                url:
                    "https://hanzo.sh/releases/hanzoai/vm/v2.2.0/hanzo-vm-v2.2.0-linux-amd64.tar.gz"
                        .to_string(),
                sha256: vm_amd64_sha,
            },
        );
        vm_artifacts.insert(
            "linux-arm64".to_string(),
            UpgradeArtifact {
                url:
                    "https://hanzo.sh/releases/hanzoai/vm/v2.2.0/hanzo-vm-v2.2.0-linux-arm64.tar.gz"
                        .to_string(),
                sha256: vm_arm64_sha,
            },
        );
        let plan_with_vm =
            build_cluster_upgrade_plan("0.6.25", artifacts.clone(), vm_artifacts).unwrap();
        assert_eq!(plan_with_vm.vm_artifacts.len(), 2);

        // Fail-closed: empty artifacts map.
        assert!(build_cluster_upgrade_plan("0.6.25", BTreeMap::new(), BTreeMap::new()).is_err());

        // Fail-closed: malformed SHA-256 (too short / non-hex).
        let mut bad_sha = BTreeMap::new();
        bad_sha.insert(
            "linux-amd64".to_string(),
            UpgradeArtifact {
                url: "https://hanzo.sh/releases/hanzoai/node/v0.6.25/hanzod-linux-amd64"
                    .to_string(),
                sha256: "deadbeef".to_string(),
            },
        );
        assert!(build_cluster_upgrade_plan("0.6.25", bad_sha, BTreeMap::new()).is_err());

        // Fail-closed: malformed SHA-256 in vm_artifacts.
        let mut bad_vm_sha = BTreeMap::new();
        bad_vm_sha.insert(
            "linux-arm64".to_string(),
            UpgradeArtifact {
                url:
                    "https://hanzo.sh/releases/hanzoai/vm/v2.2.0/hanzo-vm-v2.2.0-linux-arm64.tar.gz"
                        .to_string(),
                sha256: "g".repeat(64),
            },
        );
        assert!(build_cluster_upgrade_plan("0.6.25", artifacts.clone(), bad_vm_sha).is_err());

        // Fail-closed: invalid target key.
        let mut bad_target = BTreeMap::new();
        bad_target.insert(
            "linux".to_string(),
            UpgradeArtifact {
                url: "https://hanzo.sh/releases/hanzoai/node/v0.6.25/hanzod-linux".to_string(),
                sha256: arm64_sha.clone(),
            },
        );
        assert!(build_cluster_upgrade_plan("0.6.25", bad_target, BTreeMap::new()).is_err());

        // Fail-closed: non-http(s) URL.
        let mut bad_url = BTreeMap::new();
        bad_url.insert(
            "linux-arm64".to_string(),
            UpgradeArtifact {
                url: "file:///tmp/hanzod".to_string(),
                sha256: arm64_sha,
            },
        );
        assert!(build_cluster_upgrade_plan("0.6.25", bad_url, BTreeMap::new()).is_err());
    }

    #[tokio::test]
    async fn resolve_component_artifacts_multi_arch_and_fail_closed() {
        let amd64_sha = "1".repeat(64);
        let arm64_sha = "2".repeat(64);
        let sums =
            format!("{amd64_sha}  hanzod-linux-amd64\n{arm64_sha} *hanzod-linux-arm64.tar.gz\n");
        let factory = serve(vec![
            ("/hanzoai/node/latest.txt".into(), b"v0.6.25\n".to_vec()),
            ("/hanzoai/node/v0.6.25/SHA256SUMS".into(), sums.into_bytes()),
        ])
        .await;
        let dead_git = serve(Vec::new()).await;
        let client = reqwest::Client::new();
        let params = ReleaseResolveParams {
            factory_base: Some(&factory),
            factory_git_base: &dead_git,
            repo: "hanzoai/node",
            binary: "hanzod",
            requested_version: None,
            token: None,
        };
        let (tag, resolved) =
            resolve_component_artifacts(&client, &params, &names(&["linux-amd64", "linux-arm64"]))
                .await
                .unwrap();
        assert_eq!(tag, "v0.6.25");
        assert_eq!(resolved["linux-amd64"].sha256, amd64_sha);
        assert!(resolved["linux-amd64"].url.ends_with("/hanzod-linux-amd64"));
        assert_eq!(resolved["linux-arm64"].sha256, arm64_sha);
        assert!(resolved["linux-arm64"]
            .url
            .ends_with("/hanzod-linux-arm64.tar.gz"));

        // Fail-closed when a target checksum is missing.
        let err =
            resolve_component_artifacts(&client, &params, &names(&["linux-amd64", "darwin-arm64"]))
                .await
                .unwrap_err()
                .to_string();
        assert!(err.contains("missing verified SHA-256"), "{err}");

        // Fail-closed when a .sha256 sidecar is malformed.
        let bad_factory = serve(vec![(
            "/hanzoai/node/v0.6.25/hanzod-linux-amd64.sha256".into(),
            b"not-a-sha256  hanzod-linux-amd64\n".to_vec(),
        )])
        .await;
        let bad_params = ReleaseResolveParams {
            factory_base: Some(&bad_factory),
            factory_git_base: &dead_git,
            repo: "hanzoai/node",
            binary: "hanzod",
            requested_version: Some("0.6.25"),
            token: None,
        };
        let bad_err = resolve_component_artifacts(&client, &bad_params, &names(&["linux-amd64"]))
            .await
            .unwrap_err()
            .to_string();
        assert!(bad_err.contains("malformed SHA-256"), "{bad_err}");
    }

    #[test]
    fn live_host_guard_never_passes_node_or_vm_to_install_sh() {
        let all = plan(&[], |_| false).unwrap().native;

        // Live hanzod host: default `hanzo upgrade` strips `node` from local_native.
        let split_default = split_host_managed_tools(&all, true, false);
        assert!(split_default.roll_hanzod);
        assert!(!split_default.roll_vm);
        assert!(!split_default.local_native.iter().any(|n| n == "node"));
        assert!(!split_default.local_native.iter().any(|n| n == "vm"));
        assert!(split_default.local_native.iter().any(|n| n == "hanzo"));
        assert!(split_default.local_native.iter().any(|n| n == "mcp"));

        // Explicit `node` / `hanzod` / `host` / `vm` on active host: zero tools go to install.sh.
        let explicit = plan(
            &names(&["node", "hanzod", "host", "vm", "hanzo-vm"]),
            |_| false,
        )
        .unwrap()
        .native;
        let split_explicit = split_host_managed_tools(&explicit, true, false);
        assert!(split_explicit.local_native.is_empty());
        assert!(split_explicit.roll_hanzod);
        assert!(split_explicit.roll_vm);

        // Non-daemon tools only on active host: untouched by rolling upgrade.
        let cli_only = plan(&names(&["hanzo", "mcp"]), |_| false).unwrap().native;
        let split_cli = split_host_managed_tools(&cli_only, true, false);
        assert_eq!(split_cli.local_native, names(&["hanzo", "mcp"]));
        assert!(!split_cli.roll_hanzod);
        assert!(!split_cli.roll_vm);

        // Active hanzo-vm without hanzod: `vm` is never sent to install.sh.
        let vm_only = plan(&names(&["vm", "hanzo"]), |_| false).unwrap().native;
        let split_vm = split_host_managed_tools(&vm_only, false, true);
        assert_eq!(split_vm.local_native, names(&["hanzo"]));
        assert!(!split_vm.roll_hanzod);
        assert!(split_vm.roll_vm);

        // Dev laptop (neither hanzod nor hanzo-vm running): preserves existing local flow.
        let split_laptop = split_host_managed_tools(&all, false, false);
        assert_eq!(split_laptop.local_native, all);
        assert!(!split_laptop.roll_hanzod);
        assert!(!split_laptop.roll_vm);

        // UDS socket discovery checks local ZAP sockets before system/fallback paths.
        let uds = candidate_uds_sockets_in(
            Path::new("/home/u/.hanzo/node"),
            Path::new("/home/u/.hanzo"),
            &[PathBuf::from("/home/u/.local/share/hanzo")],
            &[Path::new("/run/hanzo")],
        );
        assert_eq!(
            uds[0],
            Path::new("/home/u/.hanzo/node").join("hanzod.zap.sock")
        );
        assert_eq!(uds[1], Path::new("/home/u/.hanzo/node").join("hanzod.sock"));
        assert_eq!(uds[2], Path::new("/home/u/.hanzo").join("hanzod.zap.sock"));

        // `/proc/<pid>/stat` parser distinguishes live hanzod / hanzo-vm from defunct zombies.
        assert_eq!(
            parse_proc_stat_comm_state("686029 (hanzod) S 1 686029 686029"),
            Some(("hanzod", 'S'))
        );
        assert_eq!(
            parse_proc_stat_comm_state("9688 (hanzod) Z 1 9688 9688"),
            Some(("hanzod", 'Z'))
        );
        assert_eq!(
            parse_proc_stat_comm_state("686418 (hanzo-vm.dgx-no) S 686029"),
            Some(("hanzo-vm.dgx-no", 'S'))
        );
    }

    fn make_cluster_snapshot(
        plan: Option<ClusterUpgradePlan>,
        lock: Option<UpgradeLock>,
        nodes: BTreeMap<String, NodeUpgradeStatus>,
    ) -> UpgradeStatusSnapshot {
        UpgradeStatusSnapshot {
            ok: true,
            node_id: "dgx".to_string(),
            target: "linux-arm64".to_string(),
            local_version: "0.6.24".to_string(),
            local_binary_sha256: "0".repeat(64),
            has_quorum: true,
            writer_id: "dgx".to_string(),
            alive_peers: names(&["dgx", "evo", "van"]),
            required_quorum: 2,
            roll_order: names(&["evo", "van", "dgx"]),
            plan,
            lock,
            nodes,
            local_decision: serde_json::json!({"action": "no_plan"}),
        }
    }

    #[test]
    fn preflight_quorum_and_lock_gate_enforces_ha_safety() {
        let healthy = make_cluster_snapshot(None, None, BTreeMap::new());
        assert!(check_cluster_preflight(&healthy).is_ok());
        assert_eq!(
            plan_targets_for_snapshot(&healthy),
            names(&["linux-amd64", "linux-arm64"])
        );

        // Degraded 3-node cluster (2/3 alive, quorum=2): taking 1 node offline risks quorum.
        let mut degraded_two = healthy.clone();
        degraded_two.alive_peers = names(&["dgx", "evo"]);
        let err = check_cluster_preflight(&degraded_two)
            .unwrap_err()
            .to_string();
        assert!(err.contains("risk quorum"), "{err}");

        // Lost quorum (has_quorum=false).
        let mut no_quorum = healthy.clone();
        no_quorum.has_quorum = false;
        assert!(check_cluster_preflight(&no_quorum).is_err());

        // Active upgrade lock held by another node.
        let locked = make_cluster_snapshot(
            None,
            Some(UpgradeLock {
                node_id: "evo".to_string(),
                plan_id: "upg-1".to_string(),
                acquired_at_ms: 1_700_000_000_000,
                lease_id: 42,
            }),
            BTreeMap::new(),
        );
        let lock_err = check_cluster_preflight(&locked).unwrap_err().to_string();
        assert!(lock_err.contains("held by node 'evo'"), "{lock_err}");

        // Single-node hanzod (required_quorum=1, 1 member) passes preflight.
        let single = UpgradeStatusSnapshot {
            ok: true,
            node_id: "laptop".to_string(),
            target: "darwin-arm64".to_string(),
            local_version: "0.6.24".to_string(),
            local_binary_sha256: "0".repeat(64),
            has_quorum: true,
            writer_id: "laptop".to_string(),
            alive_peers: names(&["laptop"]),
            required_quorum: 1,
            roll_order: names(&["laptop"]),
            plan: None,
            lock: None,
            nodes: BTreeMap::new(),
            local_decision: serde_json::json!({"action": "no_plan"}),
        };
        assert!(check_cluster_preflight(&single).is_ok());
        assert_eq!(plan_targets_for_snapshot(&single), names(&["darwin-arm64"]));
    }

    #[test]
    fn status_snapshot_formatting_and_terminal_rollout_states() {
        let old_sha = "0".repeat(64);
        let amd64_sha = "a".repeat(64);
        let arm64_sha = "b".repeat(64);

        let mut artifacts = BTreeMap::new();
        artifacts.insert(
            "linux-amd64".to_string(),
            UpgradeArtifact {
                url: "https://hanzo.sh/releases/hanzoai/node/v0.6.25/hanzod-linux-amd64"
                    .to_string(),
                sha256: amd64_sha.clone(),
            },
        );
        artifacts.insert(
            "linux-arm64".to_string(),
            UpgradeArtifact {
                url: "https://hanzo.sh/releases/hanzoai/node/v0.6.25/hanzod-linux-arm64"
                    .to_string(),
                sha256: arm64_sha.clone(),
            },
        );
        let mut plan = build_cluster_upgrade_plan("0.6.25", artifacts, BTreeMap::new()).unwrap();
        plan.id = "cli-0.6.25-1".to_string();

        let mk_node =
            |id: &str, target: &str, sha: &str, is_leader: bool, phase: &str, err: Option<&str>| {
                (
                    id.to_string(),
                    NodeUpgradeStatus {
                        node_id: id.to_string(),
                        version: "0.6.25".to_string(),
                        binary_sha256: sha.to_string(),
                        is_leader,
                        phase: phase.to_string(),
                        updated_at_ms: 1_700_000_000_000,
                        last_error: err.map(str::to_string),
                        target: Some(target.to_string()),
                        plan_id: Some("cli-0.6.25-1".to_string()),
                    },
                )
            };

        // 1. In-progress: evo done, van downloading (holds lock), dgx leader waiting.
        let nodes_progress = BTreeMap::from([
            mk_node("evo", "linux-amd64", &amd64_sha, false, "complete", None),
            mk_node("van", "linux-amd64", &old_sha, false, "downloading", None),
            mk_node("dgx", "linux-arm64", &old_sha, true, "waiting", None),
        ]);
        let snap_progress = make_cluster_snapshot(
            Some(plan.clone()),
            Some(UpgradeLock {
                node_id: "van".to_string(),
                plan_id: "cli-0.6.25-1".to_string(),
                acquired_at_ms: 1_700_000_000_000,
                lease_id: 7,
            }),
            nodes_progress,
        );
        assert_eq!(
            evaluate_rollout_state(&snap_progress, "cli-0.6.25-1"),
            RolloutState::InProgress {
                completed: 1,
                total: 3,
            }
        );
        let rendered = format_upgrade_status_snapshot(&snap_progress);
        assert!(
            rendered.contains("quorum: ok (3/3 alive, required 2, leader: dgx)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("lock:   van (plan cli-0.6.25-1)"),
            "{rendered}"
        );
        assert!(rendered.contains("order:  evo -> van -> dgx"), "{rendered}");
        assert!(rendered.contains("NODE"), "{rendered}");
        assert!(rendered.contains("downloading"), "{rendered}");
        assert!(rendered.contains("leader"), "{rendered}");
        assert!(rendered.contains(&amd64_sha[..12]), "{rendered}");
        assert!(rendered.contains(&arm64_sha[..12]), "{rendered}");

        // 2. Completed: all 3 nodes healthy at their per-arch target SHA.
        let nodes_done = BTreeMap::from([
            mk_node("evo", "linux-amd64", &amd64_sha, false, "complete", None),
            mk_node("van", "linux-amd64", &amd64_sha, false, "complete", None),
            mk_node("dgx", "linux-arm64", &arm64_sha, true, "complete", None),
        ]);
        let snap_done = make_cluster_snapshot(Some(plan.clone()), None, nodes_done);
        assert_eq!(
            evaluate_rollout_state(&snap_done, "cli-0.6.25-1"),
            RolloutState::Completed { total: 3 }
        );

        // 3. Failed: a node enters `error` with last_error -> immediate terminal failure.
        let nodes_failed = BTreeMap::from([
            mk_node("evo", "linux-amd64", &amd64_sha, false, "complete", None),
            mk_node(
                "van",
                "linux-amd64",
                &old_sha,
                false,
                "error",
                Some("sha256 mismatch"),
            ),
            mk_node("dgx", "linux-arm64", &old_sha, true, "waiting", None),
        ]);
        let snap_failed = make_cluster_snapshot(Some(plan.clone()), None, nodes_failed);
        match evaluate_rollout_state(&snap_failed, "cli-0.6.25-1") {
            RolloutState::Failed { reason } => {
                assert!(reason.contains("van"), "{reason}");
                assert!(reason.contains("sha256 mismatch"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // 4. Cancelled plan -> immediate terminal failure.
        let mut cancelled_plan = plan;
        cancelled_plan.cancelled = true;
        let snap_cancelled = make_cluster_snapshot(Some(cancelled_plan), None, BTreeMap::new());
        match evaluate_rollout_state(&snap_cancelled, "cli-0.6.25-1") {
            RolloutState::Failed { reason } => assert!(reason.contains("cancelled"), "{reason}"),
            other => panic!("expected Failed on cancelled plan, got {other:?}"),
        }
    }
}
