//! `hanzo preview PATH` — look at a file without leaving the terminal. What the
//! file is, and how it is drawn, is `lens`: images, svg, PDFs, markdown, source,
//! json, csv, office documents and video. The file is only ever read.

use anyhow::{Context, Result};
use std::io::ErrorKind;
use std::path::PathBuf;

pub fn preview(path: PathBuf, tui: bool) -> Result<()> {
    let doc =
        lens::open(path.as_path()).with_context(|| format!("cannot preview {}", path.display()))?;
    if tui {
        return Ok(lens::tui::view(doc)?);
    }
    let width = crossterm::terminal::size().map(|(w, _)| w).unwrap_or(80);
    match lens::print(&doc, &mut std::io::stdout().lock(), width) {
        Err(lens::Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        done => Ok(done?),
    }
}
