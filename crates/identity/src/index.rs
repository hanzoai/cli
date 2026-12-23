//! The non-secret index: which identity is active. It lives in the CLI's
//! `config.toml` under `[auth] active`, as `brand -> "owner/name"`. Read-only
//! here: only `hanzo auth login` and `hanzo auth switch` change it.

use crate::identity::{Identity, Selector};
use std::path::{Path, PathBuf};

/// Primary CLI config path: `$HANZO_HOME/config.toml` when set, else `~/.hanzo/config.toml`.
pub fn primary_config_path() -> PathBuf {
    if let Ok(home) = std::env::var("HANZO_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("config.toml");
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".hanzo")
        .join("config.toml")
}

/// Legacy XDG CLI config path (`$XDG_CONFIG_HOME/hanzo/config.toml` or `~/.config/hanzo/config.toml`).
pub fn legacy_config_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(xdg).join("hanzo").join("config.toml");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = dirs::config_dir().map(|d| d.join("hanzo").join("config.toml")) {
        if p.is_file() {
            return Some(p);
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".config").join("hanzo").join("config.toml"))
        .filter(|p| p.is_file())
}

fn has_custom_hanzo_home() -> bool {
    std::env::var("HANZO_HOME")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
}

/// Where the CLI keeps `config.toml` (`~/.hanzo/config.toml`, falling back to legacy XDG).
pub fn config_path() -> PathBuf {
    let primary = primary_config_path();
    if primary.exists() || has_custom_hanzo_home() {
        return primary;
    }
    legacy_config_path().unwrap_or(primary)
}

/// The active identity of `brand` named by the config at `path`, if any.
pub fn active_at(path: &Path, brand: &str) -> Option<Identity> {
    let text = std::fs::read_to_string(path).ok()?;
    let doc: toml::Table = text.parse().ok()?;
    let held = doc.get("auth")?.get("active")?.get(brand)?.as_str()?;
    match held.parse::<Selector>().ok()? {
        Selector::Exact(id) => Some(id),
        _ => None,
    }
}

fn active_with_fallback(primary: &Path, fallback: Option<&Path>, brand: &str) -> Option<Identity> {
    active_at(primary, brand).or_else(|| {
        fallback
            .filter(|p| *p != primary)
            .and_then(|p| active_at(p, brand))
    })
}

/// The active identity of `brand` on this machine.
pub fn active(brand: &str) -> Option<Identity> {
    let primary = primary_config_path();
    let fallback = (!has_custom_hanzo_home())
        .then(legacy_config_path)
        .flatten();
    active_with_fallback(&primary, fallback.as_deref(), brand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_active_identity_of_a_brand() {
        let dir = std::env::temp_dir().join(format!("hanzo-index-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        std::fs::write(&p, "[auth.active]\nhanzo = \"hanzo/z\"\n").unwrap();
        let id = active_at(&p, "hanzo").unwrap();
        assert_eq!((id.owner.as_str(), id.name.as_str()), ("hanzo", "z"));
        assert!(active_at(&p, "lux").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn falls_back_to_legacy_when_primary_is_missing_or_lacks_auth() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("hanzo").join("config.toml");
        let legacy = dir.path().join("xdg").join("config.toml");
        std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "[auth.active]\nhanzo = \"hanzo/legacy\"\n").unwrap();

        let id = active_with_fallback(&primary, Some(&legacy), "hanzo").unwrap();
        assert_eq!(id.name, "legacy");

        std::fs::write(&primary, "[features]\nfoo = true\n").unwrap();
        let id = active_with_fallback(&primary, Some(&legacy), "hanzo").unwrap();
        assert_eq!(id.name, "legacy");

        std::fs::write(&primary, "[auth.active]\nhanzo = \"hanzo/primary\"\n").unwrap();
        let id = active_with_fallback(&primary, Some(&legacy), "hanzo").unwrap();
        assert_eq!(id.name, "primary");
    }
}
