//! `hanzo weights` — continuous project-local Zen 7 learning and atomic `.hanzo/weights/`
//! lifecycle management, powered directly by `hanzo_gen::learning`.
//!
//! Exposes `--compiler-bin`, `--engine-url`, `--activate`, and explicit revision lifecycle
//! statuses (`Pending | Compiling | Compiled | Evaluated | Qualified | Failed | Invalid`).

use anyhow::{Context, Result};
use hanzo_gen::learning::cli::{execute, WeightsSubcommand};

/// Execute a `hanzo weights <subcommand>` invocation against the current project directory.
pub async fn run(command: WeightsSubcommand) -> Result<()> {
    let cwd = std::env::current_dir().context("resolving current working directory")?;
    let output = execute(&cwd, command).await?;
    println!("{output}");
    Ok(())
}
