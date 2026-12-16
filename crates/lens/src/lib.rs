//! Terminal previews of images, PDFs, documents and more.
//!
//! [`open`] reads a file or bytes into a [`Doc`], deciding what it is from its
//! bytes. Two front ends show a `Doc`: [`print`] writes it to any `Write`, and
//! [`tui::Pane`] is a ratatui widget. [`Graphics::detect`] says how the
//! terminal can show images: kitty, iTerm2, sixel, half blocks, or none.
//!
//! Documents are hostile input. Text is stripped of terminal control
//! sequences when it enters a [`Line`]; sizes, pages, nesting and
//! decompressed bytes are capped; helper programs run without a shell, with a
//! deadline and no network; nothing in a document is ever executed; this
//! crate fetches nothing. Failures are [`Error`]s.

mod code;
mod doc;
mod draw;
mod error;
mod graphics;
mod guard;
mod json;
mod kind;
mod limit;
mod markdown;
mod office;
mod plain;
mod print;
mod raster;
#[cfg(any(feature = "video", feature = "page"))]
mod run;
mod table;
mod text;

#[cfg(feature = "page")]
pub mod page;
#[cfg(feature = "pdf")]
mod pdf;
#[cfg(feature = "svg")]
mod svg;
#[cfg(feature = "video")]
mod video;

pub mod tui;

pub use doc::{open, Doc, Page, Source, Text};
pub use error::{Error, Result};
pub use graphics::Graphics;
pub use json::{Row, Tree};
pub use kind::{sniff, Kind};
pub use print::{print, print_with};
pub use text::{clean, Line, Span};
