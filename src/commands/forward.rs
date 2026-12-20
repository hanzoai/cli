//! `hanzo rsi`, `hanzo wsp`, `hanzo autopilot`: the argument list goes unchanged to the
//! `hanzo-gen` entry point of the same name. Parsing, help text and every refusal are Gen's.

use anyhow::{Context, Result};
use clap::Args;

#[derive(Debug, Clone, Args)]
pub struct Forward {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

fn here() -> Result<std::path::PathBuf> {
    std::env::current_dir().context("resolving current working directory")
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
