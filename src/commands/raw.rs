//! The terminal while a full-screen page has it: raw mode, the alternate screen,
//! the mouse captured. `hanzo console` and the `hanzo up` dashboard both take it
//! the same way, so both give it back the same way.

use anyhow::Result;
use crossterm::cursor::Show;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

/// Holds the terminal. Dropping it gives raw mode, the main screen, the cursor and
/// the mouse back on every way out, a `?` included; a panic gives them back
/// before its message prints, so the message is readable.
pub struct Raw;

static HELD: AtomicBool = AtomicBool::new(false);
static HOOK: Once = Once::new();

/// Alternate screen and mouse capture, written before the first frame is drawn.
pub fn enter(out: &mut impl Write) -> io::Result<()> {
    execute!(out, EnterAlternateScreen, EnableMouseCapture)
}

/// Everything `enter` and raw mode took, given back.
pub fn leave(out: &mut impl Write) -> io::Result<()> {
    execute!(out, DisableMouseCapture, LeaveAlternateScreen, Show)?;
    disable_raw_mode()
}

impl Raw {
    pub fn take() -> Result<Raw> {
        enable_raw_mode()?;
        let raw = Raw;
        enter(&mut io::stdout())?;
        HOOK.call_once(|| {
            let prior = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if HELD.load(Ordering::SeqCst) {
                    let _ = leave(&mut io::stdout());
                }
                prior(info);
            }));
        });
        HELD.store(true, Ordering::SeqCst);
        Ok(raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        HELD.store(false, Ordering::SeqCst);
        let _ = leave(&mut io::stdout());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_is_taken_before_the_first_frame_and_given_back() {
        let mut out = Vec::new();
        enter(&mut out).unwrap();
        let entered = String::from_utf8_lossy(&out).to_string();
        assert!(
            entered.contains("\x1b[?1049h"),
            "alternate screen: {entered:?}"
        );
        assert!(entered.contains("\x1b[?1000h"), "mouse capture: {entered:?}");

        let mut out = Vec::new();
        leave(&mut out).unwrap();
        let left = String::from_utf8_lossy(&out).to_string();
        assert!(left.contains("\x1b[?1000l"), "mouse released: {left:?}");
        assert!(left.contains("\x1b[?1049l"), "main screen back: {left:?}");
        assert!(left.contains("\x1b[?25h"), "cursor shown: {left:?}");
    }
}
