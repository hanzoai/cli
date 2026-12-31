//! `hanzo-audit`, to become `hanzo dataset audit`.
//!
//! Exit code: 0 clean, 1 a finding, 2 not measured or bad input.

use std::process::ExitCode;

use clap::Parser;

use audit::command::{self, Audit};

#[derive(Parser)]
#[command(
    name = "hanzo-audit",
    version,
    about = "Audit datasets, item sets and pass thresholds"
)]
struct Cli {
    #[command(flatten)]
    audit: Audit,
}

fn main() -> ExitCode {
    match command::run(Cli::parse().audit) {
        Ok(outcome) => ExitCode::from(outcome as u8),
        Err(message) => {
            eprintln!("hanzo-audit: {message}");
            ExitCode::from(2)
        }
    }
}
