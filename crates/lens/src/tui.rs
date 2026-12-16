//! A ratatui widget over a [`Doc`], and a viewer built on it.

use crate::doc::{Doc, Page};
use crate::draw;
use crate::error::{Error, Result};
use crate::graphics::Graphics;
use crate::text::{self, wrap, Line};
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line as Title;
use ratatui::widgets::{Block, Widget};
use ratatui_image::protocol::Protocol;
use ratatui_image::Image;
use std::collections::HashSet;
use std::io::IsTerminal;
use std::sync::Arc;

/// Shows one page of a document and remembers where the reader is in it.
///
/// Render it with `frame.render_widget(&mut pane, area)`. It caches the
/// encoded image per page and area, so a redraw costs nothing and a resize
/// re-encodes once. Pages of a long document are rendered when first shown.
pub struct Pane {
    doc: Doc,
    graphics: Graphics,
    index: usize,
    page: Option<std::result::Result<Arc<Page>, String>>,
    top: usize,
    left: usize,
    cursor: usize,
    folded: HashSet<usize>,
    height: usize,
    wrapped: Option<(usize, u16, Vec<Line>)>,
    image: Option<(usize, Rect, Protocol)>,
}

impl Pane {
    pub fn new(doc: Doc, graphics: Graphics) -> Pane {
        Pane {
            doc,
            graphics,
            index: 0,
            page: None,
            top: 0,
            left: 0,
            cursor: 0,
            folded: HashSet::new(),
            height: 20,
            wrapped: None,
            image: None,
        }
    }

    pub fn doc(&self) -> &Doc {
        &self.doc
    }

    /// The page being shown, from zero.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Move through the rows of a text page, or the cursor of a tree.
    pub fn scroll(&mut self, rows: isize) {
        let at = if self.is_tree() {
            &mut self.cursor
        } else {
            &mut self.top
        };
        *at = at.saturating_add_signed(rows);
    }

    /// Move between the pages of a multi-page document.
    pub fn flip(&mut self, pages: isize) {
        let last = self.doc.count().saturating_sub(1);
        let next = self.index.saturating_add_signed(pages).min(last);
        if next != self.index {
            self.index = next;
            self.page = None;
            self.top = 0;
            self.left = 0;
            self.cursor = 0;
            self.folded.clear();
        }
    }

    /// Act on a key; false when it means nothing to the pane.
    pub fn key(&mut self, key: KeyCode) -> bool {
        let screen = self.height.saturating_sub(1).max(1) as isize;
        let multi = self.doc.count() > 1;
        match key {
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::PageDown | KeyCode::Char(' ') if multi => self.flip(1),
            KeyCode::PageUp | KeyCode::Char('b') if multi => self.flip(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(screen),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll(-screen),
            KeyCode::Char('d') => self.scroll(screen / 2),
            KeyCode::Char('u') => self.scroll(-screen / 2),
            KeyCode::Char('n') | KeyCode::Char(']') => self.flip(1),
            KeyCode::Char('p') | KeyCode::Char('[') => self.flip(-1),
            KeyCode::Home | KeyCode::Char('g') => {
                self.top = 0;
                self.cursor = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.top = usize::MAX / 2;
                self.cursor = usize::MAX / 2;
            }
            KeyCode::Left | KeyCode::Char('h') => self.left = self.left.saturating_sub(4),
            KeyCode::Right | KeyCode::Char('l') => self.left += 4,
            KeyCode::Enter => self.fold(),
            _ => return false,
        }
        true
    }

    fn is_tree(&self) -> bool {
        matches!(&self.page, Some(Ok(p)) if matches!(**p, Page::Tree(_)))
    }

    fn fold(&mut self) {
        let Some(Ok(page)) = &self.page else { return };
        let Page::Tree(tree) = &**page else { return };
        let rows = tree.rows(&self.folded);
        if let Some(row) = rows.get(self.cursor) {
            if tree.foldable(row.node) && !self.folded.remove(&row.node) {
                self.folded.insert(row.node);
            }
        }
    }

    fn load(&mut self) {
        if self.page.is_none() {
            self.page = Some(
                self.doc
                    .page(self.index)
                    .map_err(|e| text::clean(&e.to_string())),
            );
        }
    }

    fn status(&self, shown: usize, total: usize) -> String {
        let mut out = String::new();
        if self.doc.count() > 1 {
            out.push_str(&format!(" {}/{} ", self.index + 1, self.doc.count()));
        }
        if total > shown {
            out.push_str(&format!(
                " {}% ",
                (self.top + shown).min(total) * 100 / total
            ));
        }
        out
    }
}

impl Widget for &mut Pane {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.load();
        let framed = area.width >= 4 && area.height >= 3;
        let inner = if framed {
            Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
        } else {
            area
        };
        let mut status = String::new();
        if inner.width > 0 && inner.height > 0 {
            status = self.body(inner, buf);
        }
        if framed {
            Block::bordered()
                .title_top(Title::styled(
                    format!(" {} ", self.doc.title()),
                    Style::default().add_modifier(Modifier::BOLD),
                ))
                .title_top(Title::from(status).right_aligned())
                .title_bottom(Title::styled(format!(" {} ", self.doc.note()), text::DIM))
                .render(area, buf);
        }
    }
}

impl Pane {
    /// Draw the page into `inner`; returns the scroll and page status.
    fn body(&mut self, inner: Rect, buf: &mut Buffer) -> String {
        self.height = usize::from(inner.height);
        let page = match self.page.clone() {
            Some(Ok(page)) => page,
            Some(Err(message)) => {
                draw::rows(
                    &[Line::styled(message, Style::default().fg(Color::Red))],
                    inner,
                    buf,
                    0,
                    false,
                );
                return self.status(0, 0);
            }
            None => return String::new(),
        };
        match &*page {
            Page::Image(image) => {
                if self.graphics == Graphics::Text {
                    let note = format!("[image {}x{}]", image.width(), image.height());
                    draw::rows(&[Line::styled(note, text::DIM)], inner, buf, 0, true);
                    return self.status(0, 0);
                }
                let stale =
                    !matches!(&self.image, Some((i, r, _)) if *i == self.index && *r == inner);
                if stale {
                    self.image = match self.graphics.encode(image, inner) {
                        Ok(p) => Some((self.index, inner, p)),
                        Err(e) => {
                            let line = Line::styled(e.to_string(), Style::default().fg(Color::Red));
                            draw::rows(&[line], inner, buf, 0, false);
                            None
                        }
                    };
                }
                if let Some((_, _, protocol)) = &self.image {
                    let a = protocol.area();
                    let at = Rect::new(
                        inner.x + (inner.width - a.width) / 2,
                        inner.y + (inner.height - a.height) / 2,
                        a.width,
                        a.height,
                    );
                    Image::new(protocol).render(at, buf);
                }
                self.status(0, 0)
            }
            Page::Text(t) => {
                let rows: &[Line] = if t.wrap {
                    let stale = !matches!(&self.wrapped, Some((i, w, _)) if *i == self.index && *w == inner.width);
                    if stale {
                        self.wrapped = Some((
                            self.index,
                            inner.width,
                            wrap(&t.lines, usize::from(inner.width)),
                        ));
                    }
                    self.wrapped.as_ref().map_or(&[][..], |w| &w.2[..])
                } else {
                    &t.lines
                };
                let total = rows.len();
                self.top = self.top.min(total.saturating_sub(self.height));
                let left = if t.wrap { 0 } else { self.left };
                draw::rows(rows.iter().skip(self.top), inner, buf, left, false);
                let shown = self.height;
                self.status(shown, total)
            }
            Page::Tree(tree) => {
                let rows = tree.rows(&self.folded);
                let total = rows.len();
                self.cursor = self.cursor.min(total.saturating_sub(1));
                if self.cursor < self.top {
                    self.top = self.cursor;
                } else if self.cursor >= self.top + self.height {
                    self.top = self.cursor + 1 - self.height;
                }
                self.top = self.top.min(total.saturating_sub(self.height));
                draw::rows(
                    rows.iter().skip(self.top).map(|r| &r.line),
                    inner,
                    buf,
                    self.left,
                    false,
                );
                let row = Rect::new(
                    inner.x,
                    inner.y + (self.cursor - self.top) as u16,
                    inner.width,
                    1,
                );
                buf.set_style(row, Style::default().add_modifier(Modifier::REVERSED));
                let shown = self.height;
                self.status(shown, total)
            }
        }
    }
}

/// Show a document full screen until `q` or Esc.
///
/// The terminal is asked about its graphics before the screen is taken over.
pub fn view(doc: Doc) -> Result<()> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return Err(Error::Unsupported("the viewer needs a terminal".into()));
    }
    let mut pane = Pane::new(doc, Graphics::detect());
    let mut terminal = ratatui::try_init()?;
    let result = (|| -> std::io::Result<()> {
        loop {
            terminal.draw(|frame| frame.render_widget(&mut pane, frame.area()))?;
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('c') if ctrl => return Ok(()),
                    code => {
                        pane.key(code);
                    }
                }
            }
        }
    })();
    ratatui::restore();
    result.map_err(Error::from)
}
