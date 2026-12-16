//! A document as plain output: text, tables and trees as styled rows, images
//! as inline graphics or half blocks. Works on any `Write`, in a pipe too.

use crate::doc::{Doc, Page};
use crate::draw;
use crate::error::{Error, Result};
use crate::graphics::Graphics;
use crate::text::{self, wrap, Line, BOLD, DIM};
use base64::Engine;
use image::DynamicImage;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;
use ratatui_image::protocol::Protocol;
use ratatui_image::Image;
use std::fmt::Write as _;
use std::io::{Cursor, Write};

/// Pages printed, and rows of one text page, before the rest is left to the
/// viewer.
const PAGES: usize = 4;
const ROWS: usize = 200;
/// Tallest image, in rows.
const TALL: u16 = 40;

/// Print `doc` to `out` at `width` columns, in the best form this terminal
/// takes. A pipe or `NO_COLOR` gets plain text with no escape sequences.
pub fn print(doc: &Doc, out: &mut impl Write, width: u16) -> Result<()> {
    print_with(doc, Graphics::detect(), out, width)
}

/// [`print`] with the graphics chosen by the caller.
pub fn print_with(doc: &Doc, graphics: Graphics, out: &mut impl Write, width: u16) -> Result<()> {
    let width = if width == 0 { 80 } else { width.min(500) };
    let color = graphics != Graphics::Text;
    let head = Line::new(vec![
        text::Span::new(doc.title(), BOLD),
        text::Span::new(format!("  {}", doc.note()), DIM),
    ]);
    emit(&[head], width, color, out)?;
    let shown = doc.count().min(PAGES);
    for index in 0..shown {
        if doc.count() > 1 {
            emit(
                &[Line::styled(
                    format!("── {}/{} ──", index + 1, doc.count()),
                    DIM,
                )],
                width,
                color,
                out,
            )?;
        }
        match doc.page(index) {
            Ok(page) => draw_page(&page, graphics, out, width)?,
            Err(e) if index > 0 => {
                emit(&[Line::plain(format!("error: {e}"))], width, color, out)?;
                break;
            }
            Err(e) => return Err(e),
        }
    }
    if doc.count() > shown {
        let more = format!("… {} more pages", doc.count() - shown);
        emit(&[Line::styled(more, DIM)], width, color, out)?;
    }
    Ok(())
}

fn draw_page(page: &Page, graphics: Graphics, out: &mut impl Write, width: u16) -> Result<()> {
    let color = graphics != Graphics::Text;
    match page {
        Page::Image(image) => picture(image, graphics, out, width),
        Page::Text(t) => {
            let rows = if t.wrap {
                wrap(&t.lines, usize::from(width))
            } else {
                t.lines.clone()
            };
            emit_capped(rows, width, color, out)
        }
        Page::Tree(tree) => {
            let rows = tree
                .rows(&tree.folded_from(3))
                .into_iter()
                .map(|r| r.line)
                .collect();
            emit_capped(rows, width, color, out)
        }
    }
}

fn emit_capped(mut rows: Vec<Line>, width: u16, color: bool, out: &mut impl Write) -> Result<()> {
    if rows.len() > ROWS {
        let more = rows.len() - ROWS;
        rows.truncate(ROWS);
        rows.push(Line::styled(format!("… {more} more rows"), DIM));
    }
    emit(&rows, width, color, out)
}

/// Lines through a buffer, so styling and clipping are the viewer's.
fn emit(lines: &[Line], width: u16, color: bool, out: &mut impl Write) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let area = Rect::new(0, 0, width, lines.len().min(usize::from(u16::MAX)) as u16);
    let mut buf = Buffer::empty(area);
    draw::rows(lines, area, &mut buf, 0, !color);
    draw::dump(&buf, out, color)?;
    Ok(())
}

fn picture(
    image: &DynamicImage,
    graphics: Graphics,
    out: &mut impl Write,
    width: u16,
) -> Result<()> {
    let bounds = Rect::new(0, 0, width, TALL);
    // Kitty graphics placed through tmux drift from tmux's own cursor.
    let tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let graphics = if graphics == Graphics::Kitty && tmux {
        Graphics::Halfblocks
    } else {
        graphics
    };
    match graphics {
        Graphics::Text => emit(
            &[Line::styled(
                format!("[image {}x{}]", image.width(), image.height()),
                DIM,
            )],
            width,
            false,
            out,
        ),
        Graphics::Halfblocks => {
            let protocol = graphics.encode(image, bounds)?;
            let area = protocol.area();
            let mut buf = Buffer::empty(area);
            Image::new(&protocol).render(area, &mut buf);
            draw::dump(&buf, out, true)?;
            Ok(())
        }
        Graphics::Sixel => {
            if let Protocol::Sixel(sixel) = graphics.encode(image, bounds)? {
                out.write_all(sixel.data.as_bytes())?;
                out.write_all(b"\n")?;
            }
            Ok(())
        }
        Graphics::Kitty => {
            let (canvas, cells) = graphics.fit(image, bounds);
            out.write_all(kitty(&canvas, cells)?.as_bytes())?;
            out.write_all(b"\n")?;
            Ok(())
        }
        Graphics::Iterm2 => {
            let (canvas, cells) = graphics.fit(image, bounds);
            out.write_all(iterm2(&canvas, cells)?.as_bytes())?;
            out.write_all(b"\n")?;
            Ok(())
        }
    }
}

fn png(image: &DynamicImage) -> Result<String> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .map_err(|e| Error::Corrupt(e.to_string()))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// The kitty graphics protocol, direct placement, in chunks of 4096.
fn kitty(image: &DynamicImage, cells: Rect) -> Result<String> {
    let data = png(image)?;
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    let mut out = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,t=d,q=2,c={},r={},m={more};",
                cells.width, cells.height
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more};");
        }
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push_str("\x1b\\");
    }
    Ok(out)
}

/// iTerm2's inline image; WezTerm reads it too.
fn iterm2(image: &DynamicImage, cells: Rect) -> Result<String> {
    let data = png(image)?;
    Ok(format!(
        "\x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=1:{data}\x07",
        cells.width, cells.height
    ))
}
