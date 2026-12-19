//! `hanzo research` — the research ledger is the generated `/v1/research` tree;
//! this local command owns `queue`, the fleet job queue, and the collision law
//! mounts every generated research operation beside it.

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::commands::product::Seam;
use crate::commands::queue::{self, QueueCommand};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

#[derive(Args, Debug, Clone)]
pub struct ResearchArgs {
    #[command(subcommand)]
    pub command: ResearchCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ResearchCommand {
    /// Submit, list, inspect and cancel fleet jobs, and see which workers are online
    Queue {
        #[command(subcommand)]
        command: QueueCommand,
    },
}

pub async fn run(cfg: &mut Config, args: ResearchArgs) -> Result<()> {
    match args.command {
        ResearchCommand::Queue { command } => {
            let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
            queue::run(&seam, command).await
        }
    }
}
