//! Text that is safe to hand to a terminal.
//!
//! Everything a document says is hostile: a file name, a markdown paragraph, a
//! spreadsheet cell. `Span` is the only way text enters a `Line`, and its
//! constructor strips every byte a terminal would act on, so a `Line` cannot
//! carry an escape sequence to the screen.

use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthChar;

/// Strip control sequences and control characters; tabs become four spaces.
///
/// Whole CSI, OSC, DCS, SOS, PM and APC sequences are removed, not just their
/// introducers, so ANSI-colored text reads as plain text. C0, DEL, C1, bidi
/// overrides and line separators are dropped. A sequence never outlives the
/// line it started on.
pub fn clean(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => csi(&mut chars),
                Some(']' | 'P' | 'X' | '^' | '_') => string(&mut chars),
                Some(c) if (' '..='/').contains(&c) => {
                    // nF sequence: intermediates, then one final byte.
                    for c in chars.by_ref() {
                        if !(' '..='/').contains(&c) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\u{9b}' => csi(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => string(&mut chars),
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' => {}
            '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' => {}
            '\u{feff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Consume a CSI body: parameters and intermediates, then one final byte.
fn csi(chars: &mut std::str::Chars) {
    for c in chars.by_ref() {
        if ('@'..='~').contains(&c) {
            break;
        }
    }
}

/// Consume a string sequence up to BEL or ST (ESC `\` or C1 ST).
fn string(chars: &mut std::str::Chars) {
    while let Some(c) = chars.next() {
        match c {
            '\x07' | '\u{9c}' => break,
            '\x1b' => {
                chars.next();
                break;
            }
            _ => {}
        }
    }
}

pub const DIM: Style = Style::new().fg(Color::DarkGray);
pub const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);

/// A run of one style. The text is clean by construction and never holds a
/// newline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl AsRef<str>, style: Style) -> Span {
        let text = clean(text.as_ref()).replace('\n', " ");
        Span { text, style }
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

/// One row of text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub spans: Vec<Span>,
}

impl Line {
    pub fn new(spans: Vec<Span>) -> Line {
        Line { spans }
    }

    pub fn plain(text: impl AsRef<str>) -> Line {
        Line::styled(text, Style::default())
    }

    pub fn styled(text: impl AsRef<str>, style: Style) -> Line {
        Line {
            spans: vec![Span::new(text, style)],
        }
    }

    pub fn push(&mut self, text: impl AsRef<str>, style: Style) {
        self.spans.push(Span::new(text, style));
    }

    /// Display width in terminal columns.
    pub fn width(&self) -> usize {
        self.spans
            .iter()
            .flat_map(|s| s.text.chars())
            .map(width)
            .sum()
    }

    /// The text without styling.
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

pub(crate) fn width(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Break lines at `cols`, at spaces where a row has one, mid-word where it
/// does not. Styles survive the break.
pub fn wrap(lines: &[Line], cols: usize) -> Vec<Line> {
    if cols == 0 {
        return Vec::new();
    }
    lines.iter().flat_map(|l| wrap_line(l, cols)).collect()
}

fn wrap_line(line: &Line, cols: usize) -> Vec<Line> {
    let cells: Vec<(char, Style)> = line
        .spans
        .iter()
        .flat_map(|s| s.text.chars().map(move |c| (c, s.style)))
        .take(crate::limit::WRAP)
        .collect();
    let mut cuts = vec![0usize];
    let (mut col, mut space) = (0usize, None);
    for (i, (c, _)) in cells.iter().enumerate() {
        let w = width(*c);
        if col + w > cols && col > 0 {
            let cut = space.filter(|&s| s > *cuts.last().unwrap()).unwrap_or(i);
            cuts.push(cut);
            col = cells[cut..i].iter().map(|(c, _)| width(*c)).sum();
            space = None;
        }
        col += w;
        if *c == ' ' {
            space = Some(i + 1);
        }
    }
    cuts.push(cells.len());
    cuts.windows(2)
        .map(|w| {
            let mut row = Line::default();
            let mut run = String::new();
            let mut style = Style::default();
            for (c, s) in &cells[w[0]..w[1]] {
                if *s != style && !run.is_empty() {
                    row.push(std::mem::take(&mut run), style);
                }
                style = *s;
                run.push(*c);
            }
            if !run.is_empty() || row.spans.is_empty() {
                row.push(run, style);
            }
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_every_sequence_family() {
        let hostile = "a\x1b[31mred\x1b[0m\x1b]0;title\x07b\x1b]52;c;ZXZpbA==\x1b\\c\x1bPq#0\x1b\\d\x1b_Gi=1;\x1b\\e\u{9b}2Jf\u{9d}x\u{9c}g\x07h\x00i\x7fj\u{85}k\x1b(0l\x1bm";
        let got = clean(hostile);
        assert_eq!(got, "aredbcdefghijkl");
        assert!(!got.chars().any(char::is_control));
    }

    #[test]
    fn strips_bidi_overrides_and_keeps_text() {
        assert_eq!(clean("gnp.\u{202e}txt\u{2066}x"), "gnp.txtx");
        assert_eq!(clean("héllo 世界 👍"), "héllo 世界 👍");
        assert_eq!(clean("a\tb\r\nc"), "a    b\nc");
    }

    #[test]
    fn unterminated_sequences_stop_at_the_line() {
        let l = crate::plain::rows("ok\x1b]0;never ends\nnext", Style::default());
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text(), "ok");
        assert_eq!(l[1].text(), "next");
    }

    #[test]
    fn span_cannot_hold_a_newline() {
        assert_eq!(Span::new("a\nb", Style::default()).text(), "a b");
    }

    #[test]
    fn wraps_at_spaces_then_mid_word() {
        let l = Line::plain("hello wonderful world");
        let rows: Vec<String> = wrap(&[l], 10).iter().map(Line::text).collect();
        assert_eq!(rows, ["hello ", "wonderful ", "world"]);
        let rows: Vec<String> = wrap(&[Line::plain("abcdefghij")], 4)
            .iter()
            .map(Line::text)
            .collect();
        assert_eq!(rows, ["abcd", "efgh", "ij"]);
    }
}
