//! An outcome that ends the process with its own code: 1 for a finding, 2 for
//! something that could not be measured.

use anyhow::Result;
use audit::command::Outcome;

#[derive(Debug)]
pub struct Exit {
    pub code: u8,
    pub message: String,
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Exit {}

/// The audit's exit codes, its bad input being 2 as well.
pub fn audited(outcome: Result<Outcome, String>) -> Result<()> {
    let (code, message) = match outcome {
        Ok(Outcome::Clean) => return Ok(()),
        Ok(outcome) => (outcome as u8, String::new()),
        Err(message) => (2, message),
    };
    Err(Exit { code, message }.into())
}
