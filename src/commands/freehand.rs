//! `hanzo freehand` & `hanzo harness` — delegate directly to the canonical
//! `hanzo-gen` (`gen`) harness binary so Freehand eval execution, matched A/B
//! runs, and distributed Cloud collection have a single implementation.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn resolve_gen_binary() -> Result<PathBuf> {
    if let Ok(explicit) = std::env::var("HANZO_GEN_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["gen", "hanzo-gen", "gen.exe", "hanzo-gen.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        for rel in [
            ".local/bin/gen",
            ".local/bin/hanzo-gen",
            ".hanzo/bin/gen",
            ".hanzo/bin/hanzo-gen",
        ] {
            let candidate = home.join(rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    for name in ["gen", "hanzo-gen"] {
        if let Ok(found) = which::which(name) {
            return Ok(found);
        }
    }
    bail!(
        "could not find `gen` / `hanzo-gen` binary — run `hanzo upgrade gen` or set HANZO_GEN_BIN"
    )
}

pub(crate) fn build_freehand_args(args: Vec<String>) -> Vec<String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.push("harness".to_string());
    full.push("freehand".to_string());
    full.extend(args);
    full
}

pub(crate) fn build_harness_args(args: Vec<String>) -> Vec<String> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("harness".to_string());
    full.extend(args);
    full
}

/// Run `hanzo freehand [run|suites|results|fhe-keygen] [flags...]` via `gen harness freehand`.
pub fn run_freehand(args: Vec<String>) -> Result<()> {
    exec_gen(&build_freehand_args(args))
}

/// Run `hanzo harness <inspect|bench|freehand|eval> [flags...]` via `gen harness`.
pub fn run_harness(args: Vec<String>) -> Result<()> {
    exec_gen(&build_harness_args(args))
}

fn exec_gen(args: &[String]) -> Result<()> {
    let bin = resolve_gen_binary()?;
    let status = Command::new(&bin)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("launching {}", bin.display()))?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn freehand_forwards_share_private_and_cohort_pubkey_flags_losslessly() {
        let cli = crate::Cli::try_parse_from([
            "hanzo",
            "freehand",
            "run",
            "--suite",
            "core",
            "--profile",
            "both",
            "--share-private",
            "--cohort-pubkey",
            "/tmp/cohort.pk",
            "--json",
        ])
        .expect("parse hanzo freehand command");

        match cli.command {
            Some(crate::Commands::Freehand { args }) => {
                assert_eq!(
                    build_freehand_args(args),
                    vec![
                        "harness",
                        "freehand",
                        "run",
                        "--suite",
                        "core",
                        "--profile",
                        "both",
                        "--share-private",
                        "--cohort-pubkey",
                        "/tmp/cohort.pk",
                        "--json",
                    ]
                );
            }
            _ => panic!("expected Commands::Freehand"),
        }
    }

    #[test]
    fn freehand_alias_and_help_pass_through_to_gen() {
        let cli = crate::Cli::try_parse_from(["hanzo", "fh", "fhe-keygen", "--json"])
            .expect("parse fh alias");
        match cli.command {
            Some(crate::Commands::Freehand { args }) => {
                assert_eq!(
                    build_freehand_args(args),
                    vec!["harness", "freehand", "fhe-keygen", "--json"]
                );
            }
            _ => panic!("expected Commands::Freehand"),
        }

        let help = crate::Cli::try_parse_from(["hanzo", "freehand", "--help"])
            .expect("pass --help through to gen");
        match help.command {
            Some(crate::Commands::Freehand { args }) => {
                assert_eq!(
                    build_freehand_args(args),
                    vec!["harness", "freehand", "--help"]
                );
            }
            _ => panic!("expected Commands::Freehand"),
        }
    }

    #[test]
    fn harness_forwards_inspect_and_freehand_args() {
        let cli = crate::Cli::try_parse_from([
            "hanzo",
            "harness",
            "inspect",
            "--profile",
            "minimal",
            "--json",
        ])
        .expect("parse hanzo harness");
        match cli.command {
            Some(crate::Commands::Harness { args }) => {
                assert_eq!(
                    build_harness_args(args),
                    vec!["harness", "inspect", "--profile", "minimal", "--json"]
                );
            }
            _ => panic!("expected Commands::Harness"),
        }
    }
}
