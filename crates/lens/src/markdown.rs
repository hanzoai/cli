//! Markdown as styled rows. Html in a document is shown as text, never run.

use crate::doc::{Page, Text};
use crate::text::{Line, BOLD, DIM};
use crate::{code, limit, plain, table};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};

pub fn open(body: &str) -> Vec<Page> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    // Sequences are stripped whole before parsing; the parser would split them.
    let body = crate::text::clean(body);
    let mut md = Md::default();
    for event in Parser::new_ext(&body, options) {
        if md.lines.len() >= limit::ROWS {
            md.lines.push(Line::styled("… more not shown", DIM));
            break;
        }
        md.event(event);
    }
    md.flush();
    while md.lines.last().is_some_and(|l| l.spans.is_empty()) {
        md.lines.pop();
    }
    vec![Page::Text(Text {
        lines: md.lines,
        wrap: true,
    })]
}

#[derive(Default)]
struct Md {
    lines: Vec<Line>,
    row: Line,
    styles: Vec<Style>,
    quote: usize,
    lists: Vec<Option<u64>>,
    bullet: Option<String>,
    links: Vec<String>,
    code: Option<(String, String)>,
    table: Option<Vec<Vec<String>>>,
    cell: Option<String>,
}

impl Md {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn push_style(&mut self, patch: Style) {
        let s = self.style().patch(patch);
        self.styles.push(s);
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => self.span(&t, Style::default().fg(Color::Yellow)),
            Event::Html(t) | Event::InlineHtml(t) => self.span(&t, DIM),
            Event::SoftBreak => self.span(" ", Style::default()),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.flush();
                self.lines.push(Line::styled("─".repeat(40), DIM));
                self.blank();
            }
            Event::TaskListMarker(done) => self.span(if done { "[x] " } else { "[ ] " }, DIM),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush();
                let mut s = BOLD.fg(Color::Cyan);
                if level == HeadingLevel::H1 {
                    s = s.add_modifier(Modifier::UNDERLINED);
                }
                self.push_style(s);
            }
            Tag::Emphasis => self.push_style(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(BOLD),
            Tag::Strikethrough => {
                self.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT))
            }
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.links.push(dest_url.to_string());
                self.push_style(Style::default().add_modifier(Modifier::UNDERLINED));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote = (self.quote + 1).min(limit::DEPTH);
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => {
                        l.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.len() < limit::DEPTH {
                    self.lists.push(start);
                }
            }
            Tag::Item => {
                self.flush();
                let depth = self.lists.len().saturating_sub(1);
                let mark = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_string(),
                };
                self.bullet = Some(format!("{}{mark}", "  ".repeat(depth)));
            }
            Tag::Table(_) => {
                self.flush();
                self.table = Some(Vec::new());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.push(Vec::new());
                }
            }
            Tag::TableCell => self.cell = Some(String::new()),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.flush();
                self.blank();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link | TagEnd::Image => {
                self.styles.pop();
                if let Some(url) = self.links.pop() {
                    self.span(&format!(" ({url})"), DIM);
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.blank();
            }
            TagEnd::CodeBlock => {
                if let Some((lang, body)) = self.code.take() {
                    let rows = match code::by_token(&lang) {
                        Some(syntax) => code::lines(&body, &syntax.name),
                        None => plain::rows(&body, Style::default().fg(Color::Yellow)),
                    };
                    for row in rows {
                        let mut line = Line::default();
                        self.lead(&mut line);
                        line.push("┃ ", DIM);
                        line.spans.extend(row.spans);
                        self.lines.push(line);
                    }
                    self.blank();
                }
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::Table => {
                if let Some(rows) = self.table.take() {
                    self.lines.extend(table::grid(rows, false));
                    self.blank();
                }
            }
            TagEnd::TableCell => {
                if let (Some(cell), Some(rows)) = (self.cell.take(), &mut self.table) {
                    if let Some(row) = rows.last_mut() {
                        row.push(cell);
                    }
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, t: &str) {
        if let Some((_, body)) = &mut self.code {
            body.push_str(t);
        } else if let Some(cell) = &mut self.cell {
            cell.push_str(t);
        } else {
            let style = self.style();
            self.span(t, style);
        }
    }

    /// Quote bars and list indent at the start of a row.
    fn lead(&self, line: &mut Line) {
        line.push("│ ".repeat(self.quote), DIM);
        if self.bullet.is_none() {
            line.push("  ".repeat(self.lists.len()), Style::default());
        }
    }

    fn span(&mut self, t: &str, style: Style) {
        if self.cell.is_some() {
            if let Some(cell) = &mut self.cell {
                cell.push_str(t);
            }
            return;
        }
        if self.row.spans.is_empty() {
            let mut lead = Line::default();
            self.lead(&mut lead);
            if let Some(b) = self.bullet.take() {
                lead.push(b, DIM);
            }
            self.row = lead;
        }
        self.row.push(t, style);
    }

    fn flush(&mut self) {
        if !self.row.spans.is_empty() {
            self.lines.push(std::mem::take(&mut self.row));
        }
    }

    fn blank(&mut self) {
        if self.lines.last().is_some_and(|l| !l.spans.is_empty()) {
            self.lines.push(Line::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(src: &str) -> Vec<String> {
        let Page::Text(t) = &open(src)[0] else {
            panic!()
        };
        t.lines.iter().map(Line::text).collect()
    }

    #[test]
    fn blocks_render_as_rows() {
        let got = rows("# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n\n1. a\n2. b\n\n> quoted\n\n---\n");
        assert_eq!(
            got,
            [
                "Title",
                "",
                "Some bold and code.",
                "",
                "• one",
                "• two",
                "",
                "1. a",
                "2. b",
                "",
                "│ quoted",
                "",
                "────────────────────────────────────────"
            ]
        );
    }

    #[test]
    fn links_show_their_target_and_html_stays_text() {
        let got = rows("[docs](https://example.com) <script>alert(1)</script>\n");
        assert_eq!(
            got,
            ["docs (https://example.com) <script>alert(1)</script>"]
        );
    }

    #[test]
    fn code_fences_and_tables() {
        let got = rows("```rust\nlet x = 1;\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        assert_eq!(got, ["┃ let x = 1;", "", "a │ b", "──┼──", "1 │ 2"]);
    }

    #[test]
    fn escapes_in_text_are_stripped() {
        let got = rows("hello \u{1b}]52;c;ZXZpbA==\u{7}world\n");
        assert_eq!(got, ["hello world"]);
    }
}
