// Adapted from just-every/code (Apache-2.0): the terminal identification of
// codex-rs/terminal-detection and the Picker/protocol handling of
// code-rs/tui history_cell/image.rs. See the NOTICE file of this crate.

//! How this terminal can show an image, and how to encode one for it.

use crate::error::{Error, Result};
use image::{imageops, DynamicImage, RgbaImage};
use ratatui::layout::Rect;
use ratatui_image::protocol::halfblocks::Halfblocks;
use ratatui_image::protocol::iterm2::Iterm2;
use ratatui_image::protocol::kitty::Kitty;
use ratatui_image::protocol::sixel::Sixel;
use ratatui_image::protocol::Protocol;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

/// The richest way this terminal can show pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Graphics {
    Kitty,
    Iterm2,
    Sixel,
    /// Unicode half blocks in true color; any terminal.
    Halfblocks,
    /// No images and no color: output is plain text.
    Text,
}

/// What the terminal said to our queries.
#[derive(Default)]
struct Probe {
    kitty: bool,
    sixel: bool,
    cell: Option<(u16, u16)>,
}

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

impl Graphics {
    /// Ask the terminal, once per process, and fall back on the environment.
    ///
    /// Not a terminal, `NO_COLOR` or `TERM=dumb` give `Text`. Otherwise a
    /// query to the controlling terminal answers for kitty graphics, sixel and
    /// cell size. Environment hints (`KITTY_WINDOW_ID`, `TERM_PROGRAM`, ...)
    /// are used only when nothing answered and the terminal is local and not
    /// behind tmux, screen, zellij, ssh or mosh, where they describe some
    /// other terminal. Through those, only a confirmed kitty answer is used.
    pub fn detect() -> Graphics {
        detected().0
    }

    /// Pixels in one terminal cell.
    pub(crate) fn cell(self) -> (u16, u16) {
        match self {
            // One column is one pixel and a cell holds two stacked pixels.
            Graphics::Halfblocks | Graphics::Text => (1, 2),
            _ => detected_cell(),
        }
    }

    /// Fit `image` into `bounds` (in cells), never enlarging it, padded with
    /// transparency to whole cells. Returns the pixels and their size in cells.
    pub(crate) fn fit(self, image: &DynamicImage, bounds: Rect) -> (DynamicImage, Rect) {
        let (fw, fh) = self.cell();
        let (fw, fh) = (u32::from(fw), u32::from(fh));
        let (bw, bh) = (u32::from(bounds.width) * fw, u32::from(bounds.height) * fh);
        let fitted = if image.width() <= bw && image.height() <= bh {
            image.to_rgba8()
        } else {
            image
                .resize(bw, bh, imageops::FilterType::Lanczos3)
                .to_rgba8()
        };
        let cells = Rect::new(
            0,
            0,
            fitted.width().div_ceil(fw).min(u32::from(bounds.width)) as u16,
            fitted.height().div_ceil(fh).min(u32::from(bounds.height)) as u16,
        );
        let mut canvas = RgbaImage::new(u32::from(cells.width) * fw, u32::from(cells.height) * fh);
        imageops::overlay(&mut canvas, &fitted, 0, 0);
        (DynamicImage::from(canvas), cells)
    }

    /// Encode `image` for this terminal, fitted to `bounds`. The protocol's
    /// area is the size it was fitted to.
    pub(crate) fn encode(self, image: &DynamicImage, bounds: Rect) -> Result<Protocol> {
        let (canvas, cells) = self.fit(image, bounds);
        let tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
        let made = match self {
            Graphics::Kitty => Kitty::new(canvas, cells, next_id(), tmux).map(Protocol::Kitty),
            Graphics::Iterm2 => Iterm2::new(canvas, cells, tmux).map(Protocol::ITerm2),
            Graphics::Sixel => Sixel::new(canvas, cells, tmux).map(Protocol::Sixel),
            _ => Halfblocks::new(canvas, cells).map(Protocol::Halfblocks),
        };
        made.map_err(|e| Error::Corrupt(e.to_string()))
    }
}

fn next_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.subsec_nanos());
    (seed ^ NEXT.fetch_add(0x9e37, Ordering::Relaxed)) % 0x00ff_ffff + 1
}

fn detected() -> &'static (Graphics, (u16, u16)) {
    static DETECTED: OnceLock<(Graphics, (u16, u16))> = OnceLock::new();
    DETECTED.get_or_init(|| {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let tty = std::io::stdout().is_terminal();
        let asks = tty && env("NO_COLOR").is_none() && env("TERM").as_deref() != Some("dumb");
        let probe = if asks {
            query(env("TMUX").is_some())
        } else {
            None
        };
        let cell = probe
            .as_ref()
            .and_then(|p| p.cell)
            .or_else(window)
            .unwrap_or((8, 16));
        (choose(&env, tty, probe.as_ref()), cell)
    })
}

fn detected_cell() -> (u16, u16) {
    detected().1
}

/// The decision, from the environment and what the terminal answered.
fn choose(env: Env, tty: bool, probe: Option<&Probe>) -> Graphics {
    if !tty || env("NO_COLOR").is_some() || env("TERM").as_deref() == Some("dumb") {
        return Graphics::Text;
    }
    let term = env("TERM").unwrap_or_default();
    let multiplexed = env("TMUX").is_some()
        || env("STY").is_some()
        || env("ZELLIJ").is_some()
        || term.starts_with("screen")
        || term.starts_with("tmux");
    // mosh-server is started over ssh, so a mosh session carries these too; its
    // own terminal answers neither the kitty nor the sixel query.
    let remote =
        env("SSH_CONNECTION").is_some() || env("SSH_CLIENT").is_some() || env("SSH_TTY").is_some();
    if let Some(p) = probe {
        if p.kitty {
            return Graphics::Kitty;
        }
        // tmux answers for itself; its sixel is not ours to wrap.
        if p.sixel && !multiplexed {
            return Graphics::Sixel;
        }
    }
    if multiplexed || remote {
        return Graphics::Halfblocks;
    }
    let program = env("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    if env("KITTY_WINDOW_ID").is_some() || term.contains("kitty") || program == "ghostty" {
        Graphics::Kitty
    } else if program == "iterm.app"
        || program == "wezterm"
        || env("LC_TERMINAL").is_some_and(|t| t.contains("iTerm"))
    {
        Graphics::Iterm2
    } else if term.starts_with("foot") || term.starts_with("mlterm") || term.starts_with("yaft") {
        Graphics::Sixel
    } else {
        Graphics::Halfblocks
    }
}

#[cfg(unix)]
fn window() -> Option<(u16, u16)> {
    let size = rustix::termios::tcgetwinsize(std::io::stdout()).ok()?;
    let (cols, rows) = (size.ws_col, size.ws_row);
    if cols == 0 || rows == 0 || size.ws_xpixel == 0 || size.ws_ypixel == 0 {
        return None;
    }
    Some((size.ws_xpixel / cols, size.ws_ypixel / rows))
}

#[cfg(not(unix))]
fn window() -> Option<(u16, u16)> {
    None
}

#[cfg(not(unix))]
fn query(_: bool) -> Option<Probe> {
    None
}

/// Write the query to the controlling terminal and read its answers, for at
/// most a second, with the terminal in non-canonical mode until we are done.
/// Through tmux the query is wrapped for passthrough, so an answer means the
/// passthrough works.
#[cfg(unix)]
fn query(tmux: bool) -> Option<Probe> {
    use ratatui_image::picker::cap_parser::{Parser, QueryStdioOptions, Response};
    use rustix::event::{poll, PollFd, PollFlags};
    use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let saved = tcgetattr(&tty).ok()?;
    let mut raw = saved.clone();
    raw.local_modes &= !(LocalModes::ICANON | LocalModes::ECHO);
    tcsetattr(&tty, OptionalActions::Drain, &raw).ok()?;

    let mut probe = Probe::default();
    let asked = Parser::query(
        tmux,
        QueryStdioOptions {
            text_sizing_protocol: false,
        },
    );
    if tty.write_all(asked.as_bytes()).is_ok() && tty.flush().is_ok() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let (mut parser, mut seen) = (Parser::new(), 0usize);
        'read: while seen < 4096 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut fds = [PollFd::new(&tty, PollFlags::IN)];
            match poll(&mut fds, left.as_millis().min(1000) as i32) {
                Ok(0) => break,
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
            let mut buf = [0u8; 64];
            let n = match tty.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            seen += n;
            for byte in &buf[..n] {
                for response in parser.push(char::from(*byte)) {
                    match response {
                        Response::Kitty => probe.kitty = true,
                        Response::Sixel => probe.sixel = true,
                        Response::CellSize(Some((w, h)))
                            if (1..=256).contains(&w) && (1..=256).contains(&h) =>
                        {
                            probe.cell = Some((w, h))
                        }
                        Response::Status => break 'read,
                        _ => {}
                    }
                }
            }
        }
    }
    let _ = tcsetattr(&tty, OptionalActions::Now, &saved);
    Some(probe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn pick(vars: &[(&str, &str)], tty: bool, probe: Option<Probe>) -> Graphics {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        choose(&|k| map.get(k).cloned(), tty, probe.as_ref())
    }

    fn said(kitty: bool, sixel: bool) -> Option<Probe> {
        Some(Probe {
            kitty,
            sixel,
            cell: None,
        })
    }

    #[test]
    fn no_terminal_means_text() {
        assert_eq!(
            pick(&[("KITTY_WINDOW_ID", "1")], false, None),
            Graphics::Text
        );
        assert_eq!(
            pick(&[("NO_COLOR", "1"), ("KITTY_WINDOW_ID", "1")], true, None),
            Graphics::Text
        );
        assert_eq!(pick(&[("TERM", "dumb")], true, None), Graphics::Text);
    }

    #[test]
    fn a_local_terminal_is_known_by_its_environment() {
        assert_eq!(
            pick(&[("KITTY_WINDOW_ID", "7")], true, None),
            Graphics::Kitty
        );
        assert_eq!(
            pick(&[("TERM", "xterm-kitty")], true, None),
            Graphics::Kitty
        );
        assert_eq!(
            pick(&[("TERM_PROGRAM", "ghostty")], true, None),
            Graphics::Kitty
        );
        assert_eq!(
            pick(&[("TERM_PROGRAM", "iTerm.app")], true, None),
            Graphics::Iterm2
        );
        assert_eq!(
            pick(&[("TERM_PROGRAM", "WezTerm")], true, None),
            Graphics::Iterm2
        );
        assert_eq!(pick(&[("TERM", "foot")], true, None), Graphics::Sixel);
        assert_eq!(
            pick(&[("TERM", "xterm-256color")], true, None),
            Graphics::Halfblocks
        );
    }

    #[test]
    fn an_answer_beats_the_environment() {
        assert_eq!(
            pick(&[("TERM", "xterm")], true, said(true, false)),
            Graphics::Kitty
        );
        assert_eq!(
            pick(&[("TERM", "xterm")], true, said(false, true)),
            Graphics::Sixel
        );
        assert_eq!(
            pick(&[("TERM", "xterm")], true, said(false, false)),
            Graphics::Halfblocks
        );
    }

    #[test]
    fn behind_a_multiplexer_or_a_network_only_kitty_is_trusted() {
        let kitty_env = ("KITTY_WINDOW_ID", "7");
        for hop in [
            ("TMUX", "/tmp/tmux-1/default,1,0"),
            ("STY", "1.pts"),
            ("ZELLIJ", "0"),
            ("SSH_CONNECTION", "a b c d"),
            ("SSH_TTY", "/dev/pts/1"),
        ] {
            assert_eq!(
                pick(&[kitty_env, hop], true, None),
                Graphics::Halfblocks,
                "{hop:?}"
            );
        }
        assert_eq!(
            pick(&[("TERM", "screen-256color")], true, None),
            Graphics::Halfblocks
        );
        let tmux = ("TMUX", "x");
        assert_eq!(pick(&[tmux], true, said(true, true)), Graphics::Kitty);
        assert_eq!(pick(&[tmux], true, said(false, true)), Graphics::Halfblocks);
        assert_eq!(
            pick(&[("SSH_TTY", "/dev/pts/1")], true, said(false, true)),
            Graphics::Sixel
        );
    }

    #[test]
    fn a_small_image_is_not_enlarged() {
        let img = DynamicImage::new_rgb8(4, 4);
        let proto = Graphics::Halfblocks
            .encode(&img, Rect::new(0, 0, 80, 40))
            .unwrap();
        assert_eq!((proto.area().width, proto.area().height), (4, 2));
        let big = DynamicImage::new_rgb8(400, 100);
        let proto = Graphics::Halfblocks
            .encode(&big, Rect::new(0, 0, 40, 40))
            .unwrap();
        assert_eq!((proto.area().width, proto.area().height), (40, 5));
    }
}
