//! A workspace and the built binary, shared by the `hanzo dataset` tests.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

pub fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hanzo"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("HANZO_TELEMETRY", "0")
        .env_remove("HANZO_DATA_MANIFEST")
        .env_remove("HANZO_DATA_REGISTRY")
        .output()
        .expect("execute hanzo binary")
}

pub fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

pub fn parsed(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(out)))
}

pub const ROW: &str = "{\"text\":\"a plain synthetic row about rivers that runs on long enough to be compared at thirteen words\"}\n";

/// A directory holding a licensed corpus and a reference unlike it.
pub fn workspace(licence: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("corpus")).unwrap();
    std::fs::write(dir.path().join("corpus/rows.jsonl"), ROW).unwrap();
    if licence {
        std::fs::write(
            dir.path().join("corpus/LICENSE"),
            "SPDX-License-Identifier: MIT\n",
        )
        .unwrap();
    }
    std::fs::write(
        dir.path().join("reference.txt"),
        "one two three four five six seven eight nine ten eleven twelve thirteen fourteen\n",
    )
    .unwrap();
    dir
}

pub const LONG: &str =
    "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";

pub fn rows(dir: &Path, name: &str, texts: &[&str]) {
    let body: String = texts
        .iter()
        .map(|t| format!("{}\n", json!({"text": t})))
        .collect();
    std::fs::write(dir.join(name), body).unwrap();
}
