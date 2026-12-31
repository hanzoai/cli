//! `hanzo gen`, `hanzo rsi`, `hanzo model edit` and `hanzo autopilot`: the argument list
//! goes unchanged to `hanzo-gen`. Parsing, help text and every refusal are Gen's.

use anyhow::{Context, Result};
use clap::Args;

use crate::commands::dev::Store;
use crate::config::Config;

#[derive(Debug, Clone, Args)]
pub struct Forward {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

fn here() -> Result<std::path::PathBuf> {
    std::env::current_dir().context("resolving current working directory")
}

/// The `gen` program, signed in as this CLI is.
pub async fn harness(f: Forward, config: Config) -> Result<()> {
    let argv = std::iter::once("gen".to_string()).chain(f.args).collect();
    let host = async move { Store::host(config) };
    hanzo_gen::cli::run(argv, hanzo_gen::Root::user(), host).await
}

pub async fn rsi(f: Forward) -> Result<()> {
    hanzo_gen::rsi::cli::run_argv(&f.args, &here()?).await
}

pub async fn wsp(f: Forward) -> Result<()> {
    hanzo_gen::wsp::cli::run_argv(&f.args, &here()?).await
}

pub async fn autopilot(f: Forward) -> Result<()> {
    hanzo_gen::autopilot::cli::run_argv(&f.args, &here()?).await
}
