//! How many colours the terminal gets. The console draws in truecolor; on a terminal
//! that does not say it has it, the colours fall to the sixteen every terminal has;
//! with `NO_COLOR` set there are none, and what colour said (the cursor row, a search
//! match, a dim line) is said with reverse, underline and dim instead.

use crate::commands::up::compute::{BORDER_FOCUS, CANVAS, RAISED, RAISED_BORDER, SOFT, TEXT_DIM};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    True,
    Ansi16,
    Mono,
}

impl Depth {
    pub fn detect() -> Depth {
        Depth::from_env(|k| std::env::var(k).ok())
    }

    /// `NO_COLOR` set and not empty means none; `COLORTERM` truecolor or 24bit, or a
    /// `TERM` that names direct colour, means all; anything else, sixteen.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Depth {
        if get("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return Depth::Mono;
        }
        let says = |key: &str, words: &[&str]| {
            get(key).is_some_and(|v| {
                let v = v.to_ascii_lowercase();
                words.iter().any(|w| v.contains(w))
            })
        };
        if says("COLORTERM", &["truecolor", "24bit"]) || says("TERM", &["direct", "truecolor"]) {
            Depth::True
        } else {
            Depth::Ansi16
        }
    }
}

const BASIC: [(Color, (i32, i32, i32)); 16] = [
    (Color::Black, (0, 0, 0)),
    (Color::Red, (205, 0, 0)),
    (Color::Green, (0, 205, 0)),
    (Color::Yellow, (205, 205, 0)),
    (Color::Blue, (0, 0, 238)),
    (Color::Magenta, (205, 0, 205)),
    (Color::Cyan, (0, 205, 205)),
    (Color::Gray, (229, 229, 229)),
    (Color::DarkGray, (127, 127, 127)),
    (Color::LightRed, (255, 0, 0)),
    (Color::LightGreen, (0, 255, 0)),
    (Color::LightYellow, (255, 255, 0)),
    (Color::LightBlue, (92, 92, 255)),
    (Color::LightMagenta, (255, 0, 255)),
    (Color::LightCyan, (0, 255, 255)),
    (Color::White, (255, 255, 255)),
];

fn nearest(r: u8, g: u8, b: u8) -> Color {
    let d = |(cr, cg, cb): (i32, i32, i32)| {
        (cr - r as i32).pow(2) + (cg - g as i32).pow(2) + (cb - b as i32).pow(2)
    };
    BASIC
        .iter()
        .min_by_key(|(_, rgb)| d(*rgb))
        .map_or(Color::Reset, |(c, _)| *c)
}

/// The sixteen-colour stand-in for one colour. The few the console's layout leans
/// on keep their meaning: the focused border is lighter than the rest, the cursor
/// row is a grey fill, a popup has no fill of its own.
fn sixteen(c: Color) -> Color {
    match c {
        c if c == BORDER_FOCUS => Color::Gray,
        c if c == RAISED_BORDER => Color::DarkGray,
        c if c == SOFT => Color::DarkGray,
        c if c == RAISED => Color::Reset,
        c if c == CANVAS => Color::Reset,
        Color::Rgb(r, g, b) => nearest(r, g, b),
        c => c,
    }
}

/// Puts a drawn frame into the terminal's colour depth.
pub fn finish(buf: &mut Buffer, depth: Depth) {
    if depth == Depth::True {
        return;
    }
    for cell in buf.content.iter_mut() {
        match depth {
            Depth::True => {}
            Depth::Ansi16 => {
                cell.fg = sixteen(cell.fg);
                cell.bg = sixteen(cell.bg);
                // Dim text on the cursor row's grey must not vanish into it.
                if cell.fg == cell.bg && cell.bg != Color::Reset {
                    cell.fg = Color::Gray;
                }
            }
            Depth::Mono => {
                let (fg, bg) = (cell.fg, cell.bg);
                if bg == SOFT {
                    cell.modifier.insert(Modifier::REVERSED);
                }
                if fg == Color::DarkGray || fg == TEXT_DIM {
                    cell.modifier.insert(Modifier::DIM);
                }
                if fg == Color::Yellow && cell.modifier.contains(Modifier::BOLD) {
                    cell.modifier.insert(Modifier::UNDERLINED);
                }
                cell.fg = Color::Reset;
                cell.bg = Color::Reset;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn no_color_wins_then_the_terminal_says_what_it_has() {
        assert_eq!(
            Depth::from_env(env(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")])),
            Depth::Mono
        );
        assert_eq!(
            Depth::from_env(env(&[("NO_COLOR", ""), ("COLORTERM", "truecolor")])),
            Depth::True
        );
        assert_eq!(Depth::from_env(env(&[("COLORTERM", "24bit")])), Depth::True);
        assert_eq!(
            Depth::from_env(env(&[("TERM", "xterm-direct")])),
            Depth::True
        );
        assert_eq!(
            Depth::from_env(env(&[("TERM", "xterm-256color")])),
            Depth::Ansi16
        );
        assert_eq!(Depth::from_env(env(&[])), Depth::Ansi16);
    }

    fn cell(fg: Color, bg: Color, m: Modifier) -> Buffer {
        let mut b = Buffer::empty(Rect::new(0, 0, 1, 1));
        b[(0, 0)].set_symbol("x");
        b[(0, 0)].set_style(Style::default().fg(fg).bg(bg).add_modifier(m));
        b
    }

    #[test]
    fn truecolor_is_left_alone() {
        let mut b = cell(BORDER_FOCUS, SOFT, Modifier::BOLD);
        let before = b.clone();
        finish(&mut b, Depth::True);
        assert_eq!(b, before);
    }

    #[test]
    fn sixteen_colours_keep_the_focus_the_cursor_row_and_the_text_on_it() {
        let mut b = cell(Color::Rgb(70, 74, 84), Color::Reset, Modifier::empty());
        finish(&mut b, Depth::Ansi16);
        assert_eq!(b[(0, 0)].fg, Color::DarkGray);
        let mut b = cell(BORDER_FOCUS, Color::Reset, Modifier::empty());
        finish(&mut b, Depth::Ansi16);
        assert_eq!(b[(0, 0)].fg, Color::Gray, "the focused border is lighter");
        let mut b = cell(Color::White, SOFT, Modifier::BOLD);
        finish(&mut b, Depth::Ansi16);
        assert_eq!(
            (b[(0, 0)].fg, b[(0, 0)].bg),
            (Color::White, Color::DarkGray)
        );
        let mut b = cell(Color::DarkGray, SOFT, Modifier::empty());
        finish(&mut b, Depth::Ansi16);
        assert_eq!(
            b[(0, 0)].fg,
            Color::Gray,
            "dim text stays readable on the fill"
        );
        let mut b = cell(Color::Gray, RAISED, Modifier::empty());
        finish(&mut b, Depth::Ansi16);
        for c in b.content() {
            assert!(!matches!(c.fg, Color::Rgb(..)) && !matches!(c.bg, Color::Rgb(..)));
        }
    }

    #[test]
    fn without_colour_the_cursor_is_reversed_a_match_underlined_and_dim_is_dim() {
        let mut b = cell(Color::White, SOFT, Modifier::BOLD);
        finish(&mut b, Depth::Mono);
        let c = &b[(0, 0)];
        assert!(c.modifier.contains(Modifier::REVERSED) && c.modifier.contains(Modifier::BOLD));
        assert_eq!((c.fg, c.bg), (Color::Reset, Color::Reset));
        let mut b = cell(Color::Yellow, Color::Reset, Modifier::BOLD);
        finish(&mut b, Depth::Mono);
        assert!(b[(0, 0)].modifier.contains(Modifier::UNDERLINED));
        let mut b = cell(Color::DarkGray, Color::Reset, Modifier::empty());
        finish(&mut b, Depth::Mono);
        assert!(b[(0, 0)].modifier.contains(Modifier::DIM));
        let mut b = cell(Color::Green, Color::Reset, Modifier::empty());
        finish(&mut b, Depth::Mono);
        assert_eq!(b[(0, 0)].fg, Color::Reset);
    }

    #[test]
    fn monochrome_canvas_and_dim_grayscale_degrade_cleanly() {
        let mut b = cell(TEXT_DIM, CANVAS, Modifier::empty());
        finish(&mut b, Depth::Ansi16);
        assert_eq!(
            (b[(0, 0)].fg, b[(0, 0)].bg),
            (Color::DarkGray, Color::Reset)
        );

        let mut b = cell(TEXT_DIM, CANVAS, Modifier::empty());
        finish(&mut b, Depth::Mono);
        assert!(b[(0, 0)].modifier.contains(Modifier::DIM));
        assert_eq!((b[(0, 0)].fg, b[(0, 0)].bg), (Color::Reset, Color::Reset));
    }
}
