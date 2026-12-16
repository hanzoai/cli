//! In-process renderers run on their own thread with a deadline, so a hostile
//! document that loops or panics becomes an error. A thread cannot be killed:
//! one that overruns is abandoned and ends with the process.

use crate::error::{Error, Result};
use crate::limit;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

pub fn bounded<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("lens-{what}"))
        .stack_size(32 << 20)
        .spawn(move || {
            let out = catch_unwind(AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err(Error::Corrupt(format!("{what} renderer failed"))));
            let _ = tx.send(out);
        })?;
    match rx.recv_timeout(limit::RENDER) {
        Ok(out) => out,
        Err(RecvTimeoutError::Timeout) => Err(Error::Timeout(what.to_string())),
        Err(RecvTimeoutError::Disconnected) => {
            Err(Error::Corrupt(format!("{what} renderer failed")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_an_error() {
        let out: Result<()> = bounded("test", || panic!("boom"));
        assert!(matches!(out, Err(Error::Corrupt(_))));
    }

    #[test]
    fn a_value_passes_through() {
        assert_eq!(bounded("test", || Ok(7)).unwrap(), 7);
    }
}
