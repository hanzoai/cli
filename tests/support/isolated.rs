//! A subprocess test's HOME must win over the parent shell's overrides.
use std::path::Path;

pub fn cli(home: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_hanzo"));
    cmd.env_remove("HANZO_API_KEY")
        .env_remove("HANZO_API_KEY_FILE")
        .env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("NO_COLOR", "1")
        .env("HANZO_NO_ANIMATION", "1");
    cmd
}

/// This uses only the CLI's local network selector.
#[test]
fn network_selection_stays_under_the_child_home() {
    let root = std::env::temp_dir().join(format!("hanzo-scope-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let child = root.join("child home");
    std::fs::create_dir(&child).unwrap();
    let status = cli(&child)
        .current_dir(&child)
        .env("HANZO_TELEMETRY", "0")
        .args(["cloud", "network", "use", "mainnet"])
        .status()
        .unwrap();
    let body = std::fs::read_to_string(child.join(".hanzo/config.toml"));
    std::fs::remove_dir_all(root).unwrap();
    assert!(status.success());
    assert!(body
        .expect("config inside child HOME")
        .contains("active = \"mainnet\""));
}
