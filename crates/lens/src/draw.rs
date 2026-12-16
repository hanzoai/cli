// The card layout and per-area protocol cache follow just-every/code
// (Apache-2.0) code-rs/tui history_cell/image.rs and browser.rs; see NOTICE.

//! Rows of text into a ratatui buffer, and a buffer out as ANSI.

use crate::text::{self, Line};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

/// Drop the first `cols` columns of a line.
fn skip(line: &Line, cols: usize) -> Line {
    let mut out = Line::default();
    let mut at = 0;
    for span in &line.spans {
        let kept: String = span
            .text()
            .chars()
            .filter(|c| {
                let start = at;
                at += text::width(*c);
                start >= cols
            })
            .collect();
        out.push(kept, span.style);
    }
    out
}

/// Draw `lines` from the top of `area`, `left` columns scrolled, clipped to
/// the area. `mono` draws without styles.
pub(crate) fn rows<'a>(
    lines: impl IntoIterator<Item = &'a Line>,
    area: Rect,
    buf: &mut Buffer,
    left: usize,
    mono: bool,
) {
    for (i, line) in lines.into_iter().take(area.height as usize).enumerate() {
        let y = area.y + i as u16;
        let mut x = area.x;
        let shown = if left > 0 {
            skip(line, left)
        } else {
            line.clone()
        };
        for span in &shown.spans {
            if x >= area.right() {
                break;
            }
            let style = if mono { Style::default() } else { span.style };
            x = buf
                .set_stringn(x, y, span.text(), usize::from(area.right() - x), style)
                .0;
        }
    }
}

/// Write a buffer as lines of text, with SGR styling when `color` is set.
/// Trailing blank cells are dropped; every row ends in a newline.
pub(crate) fn dump(buf: &Buffer, out: &mut impl Write, color: bool) -> io::Result<()> {
    let area = buf.area;
    for y in area.top()..area.bottom() {
        let mut end = area.left();
        for x in area.left()..area.right() {
            let cell = &buf[(x, y)];
            if cell.symbol() != " " || cell.bg != Color::Reset {
                end = x + 1;
            }
        }
        let mut row = String::new();
        let mut current = Style::default();
        let mut hidden = 0;
        for x in area.left()..end {
            if hidden > 0 {
                hidden -= 1;
                continue;
            }
            let cell = &buf[(x, y)];
            if color {
                let want = style_of(cell);
                if want != current {
                    row.push_str(&sgr(want));
                    current = want;
                }
            }
            row.push_str(cell.symbol());
            hidden = cell.symbol().width().saturating_sub(1);
        }
        if current != Style::default() {
            row.push_str("\x1b[0m");
        }
        row.push('\n');
        out.write_all(row.as_bytes())?;
    }
    Ok(())
}

fn style_of(cell: &ratatui::buffer::Cell) -> Style {
    let mut style = Style::default().add_modifier(cell.modifier);
    if cell.fg != Color::Reset {
        style = style.fg(cell.fg);
    }
    if cell.bg != Color::Reset {
        style = style.bg(cell.bg);
    }
    style
}

fn sgr(style: Style) -> String {
    let mut codes = vec!["0".to_string()];
    let mods = [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ];
    for (m, code) in mods {
        if style.add_modifier.contains(m) {
            codes.push(code.to_string());
        }
    }
    codes.extend(style.fg.and_then(|c| code(c, false)));
    codes.extend(style.bg.and_then(|c| code(c, true)));
    format!("\x1b[{}m", codes.join(";"))
}

fn code(color: Color, bg: bool) -> Option<String> {
    let base: u16 = if bg { 40 } else { 30 };
    let n = match color {
        Color::Reset => return None,
        Color::Black => base,
        Color::Red => base + 1,
        Color::Green => base + 2,
        Color::Yellow => base + 3,
        Color::Blue => base + 4,
        Color::Magenta => base + 5,
        Color::Cyan => base + 6,
        Color::Gray => base + 7,
        Color::DarkGray => base + 60,
        Color::LightRed => base + 61,
        Color::LightGreen => base + 62,
        Color::LightYellow => base + 63,
        Color::LightBlue => base + 64,
        Color::LightMagenta => base + 65,
        Color::LightCyan => base + 66,
        Color::White => base + 67,
        Color::Rgb(r, g, b) => return Some(format!("{};2;{r};{g};{b}", base + 8)),
        Color::Indexed(i) => return Some(format!("{};5;{i}", base + 8)),
    };
    Some(n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_become_sgr_and_reset_at_the_end_of_a_row() {
        let lines = [Line::new(vec![
            text::Span::new(
                "ab",
                Style::default()
                    .fg(Color::Rgb(1, 2, 3))
                    .add_modifier(Modifier::BOLD),
            ),
            text::Span::new("c", Style::default()),
        ])];
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        rows(&lines, buf.area, &mut buf, 0, false);
        let mut out = Vec::new();
        dump(&buf, &mut out, true).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[0;1;38;2;1;2;3mab\x1b[0mc\n"
        );
        let mut plain = Vec::new();
        dump(&buf, &mut plain, false).unwrap();
        assert_eq!(String::from_utf8(plain).unwrap(), "abc\n");
    }

    #[test]
    fn scrolling_sideways_drops_columns_not_halves_of_wide_characters() {
        let line = Line::plain("a世b");
        assert_eq!(skip(&line, 1).text(), "世b");
        assert_eq!(skip(&line, 2).text(), "b");
        assert_eq!(skip(&line, 3).text(), "b");
    }
}
