//! Plain text and hex: the kinds with nothing to parse.

use crate::doc::{Page, Text};
use crate::limit;
use crate::text::{Line, DIM};
use ratatui::style::Style;

/// Lines of `body`, long lines cut and the count capped.
pub fn rows(body: &str, style: Style) -> Vec<Line> {
    let mut out: Vec<Line> = body
        .lines()
        .take(limit::ROWS)
        .map(|l| Line::styled(cut(l, limit::LINE), style))
        .collect();
    if body.lines().nth(limit::ROWS).is_some() {
        out.push(Line::styled("… more lines not shown", DIM));
    }
    out
}

/// The first `n` characters of `s`.
pub fn cut(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

pub fn text(body: &str) -> Vec<Page> {
    vec![Page::Text(Text {
        lines: rows(body, Style::default()),
        wrap: true,
    })]
}

/// `offset  hex bytes  |ascii|`, sixteen bytes a row.
pub fn hex(bytes: &[u8]) -> Vec<Page> {
    let shown = &bytes[..bytes.len().min(limit::HEX)];
    let mut lines = Vec::with_capacity(shown.len() / 16 + 2);
    for (n, chunk) in shown.chunks(16).enumerate() {
        let mut row = Line::default();
        row.push(format!("{:08x}  ", n * 16), DIM);
        let mut cells = String::new();
        for i in 0..16 {
            match chunk.get(i) {
                Some(b) => cells.push_str(&format!("{b:02x} ")),
                None => cells.push_str("   "),
            }
            if i == 7 {
                cells.push(' ');
            }
        }
        row.push(cells, Style::default());
        let ascii: String = chunk
            .iter()
            .map(|&b| {
                if (0x20..0x7f).contains(&b) {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        row.push(format!(" |{ascii}|"), DIM);
        lines.push(row);
    }
    if bytes.len() > shown.len() {
        lines.push(Line::styled(
            format!("… {} more bytes not shown", bytes.len() - shown.len()),
            DIM,
        ));
    }
    vec![Page::Text(Text { lines, wrap: false })]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_rows_line_up() {
        let Page::Text(t) = &hex(b"\x89PNG\r\n\x1a\nabcdefgh")[0] else {
            panic!()
        };
        assert_eq!(
            t.lines[0].text(),
            "00000000  89 50 4e 47 0d 0a 1a 0a  61 62 63 64 65 66 67 68  |.PNG....abcdefgh|"
        );
    }

    #[test]
    fn long_lines_are_cut() {
        assert_eq!(cut("héllo", 2), "hé");
        assert_eq!(cut("hi", 9), "hi");
    }
}
