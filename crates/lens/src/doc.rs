//! A document: what it is, and its pages.

use crate::error::{Error, Result};
use crate::json::Tree;
use crate::kind::{self, Kind};
use crate::text::{self, Line};
use crate::{code, limit, markdown, office, plain, raster, table};
use image::DynamicImage;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One screenful of a document.
pub enum Page {
    Image(DynamicImage),
    Text(Text),
    Tree(Tree),
}

/// Styled rows. `wrap` rows are broken to the width; the rest are clipped and
/// scroll sideways.
pub struct Text {
    pub lines: Vec<Line>,
    pub wrap: bool,
}

/// Pages rendered on demand, so a long document costs one page at a time.
pub(crate) trait Lazy: Send + Sync {
    fn count(&self) -> usize;
    fn render(&self, index: usize) -> Result<Page>;
}

pub(crate) enum Body {
    Pages(Vec<Page>),
    Lazy(Box<dyn Lazy>),
}

impl From<Vec<Page>> for Body {
    fn from(pages: Vec<Page>) -> Body {
        Body::Pages(pages)
    }
}

pub struct Doc {
    kind: Kind,
    title: String,
    note: String,
    body: Vec<Arc<Page>>,
    lazy: Option<Box<dyn Lazy>>,
}

impl Doc {
    /// A document from pages the caller made.
    pub fn new(kind: Kind, title: &str, pages: Vec<Page>) -> Doc {
        Doc::build(kind, title, 0, pages.into())
    }

    pub(crate) fn build(kind: Kind, title: &str, size: usize, body: Body) -> Doc {
        let (body, lazy) = match body {
            Body::Pages(p) => (
                p.into_iter().take(limit::PAGES).map(Arc::new).collect(),
                None,
            ),
            Body::Lazy(l) => (Vec::new(), Some(l)),
        };
        let mut doc = Doc {
            kind,
            title: text::clean(title).replace('\n', " "),
            note: String::new(),
            body,
            lazy,
        };
        doc.note = doc.describe(size);
        doc
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// One line about the document: kind, size, pages.
    pub fn note(&self) -> &str {
        &self.note
    }

    pub fn count(&self) -> usize {
        match &self.lazy {
            Some(l) => l.count().min(limit::PAGES),
            None => self.body.len(),
        }
    }

    pub fn page(&self, index: usize) -> Result<Arc<Page>> {
        if index >= self.count() {
            return Err(Error::Corrupt(format!("no page {}", index + 1)));
        }
        match &self.lazy {
            Some(l) => l.render(index).map(Arc::new),
            None => Ok(self.body[index].clone()),
        }
    }

    fn describe(&self, size: usize) -> String {
        let mut note = self.kind.label().to_string();
        let count = self.count();
        if count > 1 {
            let unit = match self.kind {
                Kind::Xlsx => "sheets",
                Kind::Pptx => "slides",
                Kind::Video => "frames",
                _ => "pages",
            };
            note.push_str(&format!(" · {count} {unit}"));
        } else if let Some(Page::Image(img)) = self.body.first().map(|p| &**p) {
            note.push_str(&format!(" · {}x{} px", img.width(), img.height()));
        }
        if size > 0 {
            note.push_str(&format!(" · {}", human(size)));
        }
        note
    }
}

fn human(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let (mut n, mut unit) = (bytes as f64, 0);
    while n >= 1024.0 && unit < 3 {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{n:.1} {}", UNITS[unit])
    }
}

/// Where a document comes from. A string is a path; bytes are the document.
pub enum Source {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

impl From<&Path> for Source {
    fn from(p: &Path) -> Source {
        Source::Path(p.to_path_buf())
    }
}
impl From<PathBuf> for Source {
    fn from(p: PathBuf) -> Source {
        Source::Path(p)
    }
}
impl From<&str> for Source {
    fn from(p: &str) -> Source {
        Source::Path(p.into())
    }
}
impl From<Vec<u8>> for Source {
    fn from(b: Vec<u8>) -> Source {
        Source::Bytes(b)
    }
}
impl From<&[u8]> for Source {
    fn from(b: &[u8]) -> Source {
        Source::Bytes(b.to_vec())
    }
}

/// Open a file or bytes. The kind comes from the bytes; see [`kind::sniff`].
pub fn open(source: impl Into<Source>) -> Result<Doc> {
    let (bytes, name) = match source.into() {
        Source::Path(path) => (
            read(&path)?,
            path.file_name().map(|n| n.to_string_lossy().into_owned()),
        ),
        Source::Bytes(bytes) if bytes.len() as u64 > limit::INPUT => {
            return Err(Error::Limit(format!("{} bytes of input", bytes.len())))
        }
        Source::Bytes(bytes) => (bytes, None),
    };
    let ext = name
        .as_deref()
        .and_then(|n| Path::new(n).extension())
        .and_then(|e| e.to_str());
    let kind = kind::sniff(&bytes, ext);
    let title = name.as_deref().unwrap_or(kind.label());
    let body = body(kind, &bytes, ext)?;
    Ok(Doc::build(kind, title, bytes.len(), body))
}

fn body(kind: Kind, bytes: &[u8], ext: Option<&str>) -> Result<Body> {
    let body = match kind {
        Kind::Json | Kind::Csv | Kind::Tsv | Kind::Markdown | Kind::Code | Kind::Text => {
            String::from_utf8_lossy(bytes)
        }
        _ => std::borrow::Cow::Borrowed(""),
    };
    let body = body.trim_start_matches('\u{feff}');
    Ok(match kind {
        Kind::Image => raster::open(bytes)?.into(),
        Kind::Svg => svg(bytes)?,
        Kind::Pdf => pdf(bytes)?,
        Kind::Video => video(bytes)?,
        Kind::Docx | Kind::Xlsx | Kind::Pptx => office::open(kind, bytes)?,
        Kind::Json => crate::json::open(body)?.into(),
        Kind::Csv => table::open(body, b',')?.into(),
        Kind::Tsv => table::open(body, b'\t')?.into(),
        Kind::Markdown => markdown::open(body).into(),
        Kind::Code => code::open(body, ext).into(),
        Kind::Text => plain::text(body).into(),
        Kind::Hex | Kind::Page => plain::hex(bytes).into(),
    })
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(Error::Unsupported("not a regular file".into()));
    }
    if meta.len() > limit::INPUT {
        return Err(Error::Limit(format!("{} bytes of input", meta.len())));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(path)?
        .take(limit::INPUT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit::INPUT {
        return Err(Error::Limit("input grew while reading".into()));
    }
    Ok(bytes)
}

#[cfg(feature = "svg")]
fn svg(bytes: &[u8]) -> Result<Body> {
    Ok(crate::svg::open(bytes)?.into())
}
#[cfg(not(feature = "svg"))]
fn svg(_: &[u8]) -> Result<Body> {
    Err(Error::Unsupported("svg needs the `svg` feature".into()))
}

#[cfg(feature = "pdf")]
fn pdf(bytes: &[u8]) -> Result<Body> {
    crate::pdf::open(bytes)
}
#[cfg(not(feature = "pdf"))]
fn pdf(_: &[u8]) -> Result<Body> {
    Err(Error::Unsupported("pdf needs the `pdf` feature".into()))
}

#[cfg(feature = "video")]
fn video(bytes: &[u8]) -> Result<Body> {
    Ok(crate::video::open(bytes)?.into())
}
#[cfg(not(feature = "video"))]
fn video(_: &[u8]) -> Result<Body> {
    Err(Error::Unsupported("video needs the `video` feature".into()))
}
