//! Source code, highlighted with syntect's pure-Rust regex engine.

use crate::doc::{Page, Text};
use crate::guard;
use crate::limit;
use crate::plain;
use crate::text::{Line, Span, DIM};
use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        let mut set = ThemeSet::load_defaults();
        set.themes
            .remove("base16-ocean.dark")
            .expect("bundled theme")
    })
}

fn real(s: Option<&'static SyntaxReference>) -> Option<&'static SyntaxReference> {
    s.filter(|s| s.name != "Plain Text")
}

/// The grammar for a file extension.
pub fn by_ext(ext: &str) -> Option<&'static SyntaxReference> {
    real(syntaxes().find_syntax_by_extension(ext))
}

/// The grammar a shebang or `<?xml`-style first line names.
pub fn by_first_line(body: &str) -> Option<&'static SyntaxReference> {
    real(syntaxes().find_syntax_by_first_line(body.lines().next().unwrap_or("")))
}

/// A grammar by the name or extension a markdown fence gives.
pub fn by_token(token: &str) -> Option<&'static SyntaxReference> {
    real(syntaxes().find_syntax_by_token(token))
}

pub fn open(body: &str, ext: Option<&str>) -> Vec<Page> {
    let syntax = ext
        .and_then(by_ext)
        .or_else(|| by_first_line(body))
        .map(|s| s.name.clone());
    let lines = match syntax {
        Some(name) => lines(body, &name),
        None => plain::rows(body, Style::default()),
    };
    vec![Page::Text(Text { lines, wrap: false })]
}

/// Highlighted lines; plain lines when the grammar fails or overruns.
pub fn lines(body: &str, syntax: &str) -> Vec<Line> {
    let (owned, name) = (body.to_string(), syntax.to_string());
    guard::bounded("highlight", move || Ok(highlight(&owned, &name)))
        .unwrap_or_else(|_| plain::rows(body, Style::default()))
}

fn highlight(body: &str, syntax: &str) -> Vec<Line> {
    let set = syntaxes();
    let Some(syntax) = set.find_syntax_by_name(syntax) else {
        return plain::rows(body, Style::default());
    };
    let mut state = HighlightLines::new(syntax, theme());
    let mut out = Vec::new();
    for (n, raw) in LinesWithEndings::from(body).enumerate() {
        if n >= limit::ROWS {
            out.push(Line::styled("… more lines not shown", DIM));
            break;
        }
        let mut text = plain::cut(raw.trim_end_matches(['\r', '\n']), limit::LINE).to_string();
        text.push('\n');
        let spans = match state.highlight_line(&text, set) {
            Ok(parts) => parts
                .into_iter()
                .map(|(s, t)| Span::new(t.trim_end_matches('\n'), style(s)))
                .collect(),
            Err(_) => vec![Span::new(text.trim_end(), Style::default())],
        };
        out.push(Line::new(spans));
    }
    out
}

fn style(s: syntect::highlighting::Style) -> Style {
    let c = s.foreground;
    let mut out = Style::default().fg(Color::Rgb(c.r, c.g, c.b));
    if s.font_style.contains(FontStyle::BOLD) {
        out = out.add_modifier(Modifier::BOLD);
    }
    if s.font_style.contains(FontStyle::ITALIC) {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if s.font_style.contains(FontStyle::UNDERLINE) {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_gets_colors() {
        let Page::Text(t) = &open("fn main() { let x = 1; }\n", Some("rs"))[0] else {
            panic!()
        };
        assert_eq!(t.lines[0].text(), "fn main() { let x = 1; }");
        assert!(t.lines[0].spans.len() > 3);
        assert!(t.lines[0].spans.iter().any(|s| s.style.fg.is_some()));
    }

    #[test]
    fn plain_text_has_no_grammar() {
        assert!(by_ext("txt").is_none());
        assert!(by_first_line("hello").is_none());
        assert!(by_first_line("#!/usr/bin/env python3").is_some());
    }
}
