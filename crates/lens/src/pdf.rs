//! Pdf through hayro, a pure-Rust rasterizer: no subprocess, no unsafe. A page
//! is parsed and drawn on its own thread under a deadline, when it is shown.

use crate::doc::{Body, Lazy, Page};
use crate::error::{Error, Result};
use crate::{guard, limit};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};
use image::{DynamicImage, RgbaImage};
use std::sync::Arc;

/// Pixels on the long side of a rendered page.
const LONG_SIDE: f32 = 1400.0;

struct Document {
    data: Arc<Vec<u8>>,
    count: usize,
}

pub fn open(bytes: &[u8]) -> Result<Body> {
    let data = Arc::new(bytes.to_vec());
    let held = data.clone();
    let count = guard::bounded("pdf", move || Ok(parse(&held)?.pages().len()))?;
    if count == 0 {
        return Err(Error::Corrupt("the pdf has no pages".into()));
    }
    Ok(Body::Lazy(Box::new(Document { data, count })))
}

fn parse(data: &Arc<Vec<u8>>) -> Result<Pdf> {
    Pdf::new(data.clone()).map_err(|e| match e {
        LoadPdfError::Decryption(_) => Error::Unsupported("encrypted pdf".into()),
        _ => Error::Corrupt("not a readable pdf".into()),
    })
}

impl Lazy for Document {
    fn count(&self) -> usize {
        self.count.min(limit::PAGES)
    }

    fn render(&self, index: usize) -> Result<Page> {
        let data = self.data.clone();
        guard::bounded("pdf", move || page(&data, index)).map(Page::Image)
    }
}

fn page(data: &Arc<Vec<u8>>, index: usize) -> Result<DynamicImage> {
    let pdf = parse(data)?;
    let pages = pdf.pages();
    let page = pages
        .get(index)
        .ok_or_else(|| Error::Corrupt(format!("no page {}", index + 1)))?;
    let (w, h) = page.render_dimensions();
    if !(w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0) {
        return Err(Error::Corrupt("the page has no size".into()));
    }
    let scale = LONG_SIDE / w.max(h);
    let pixmap = render(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let (w, h) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    if w == 0 || h == 0 {
        return Err(Error::Corrupt("the page is too thin to draw".into()));
    }
    RgbaImage::from_raw(w, h, pixmap.data_as_u8_slice().to_vec())
        .map(DynamicImage::from)
        .ok_or_else(|| Error::Corrupt("pdf pixels".into()))
}
