//! Svg through resvg. Nothing the file names is opened: no image files, no
//! external references; embedded data urls only.

use crate::doc::Page;
use crate::error::{Error, Result};
use crate::{guard, limit};
use image::{DynamicImage, RgbaImage};
use resvg::{tiny_skia, usvg};

pub fn open(bytes: &[u8]) -> Result<Vec<Page>> {
    let data = bytes.to_vec();
    let image = guard::bounded("svg", move || render(&data))?;
    Ok(vec![Page::Image(image)])
}

fn render(data: &[u8]) -> Result<DynamicImage> {
    let options = usvg::Options::default();
    let fonts = usvg::FontdbResolver::system();
    let resolvers = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _, _| None),
        },
        font: &fonts,
    };
    let tree = usvg::Tree::from_data(data, &options, &resolvers)
        .map_err(|e| Error::Corrupt(e.to_string()))?;
    let (w, h) = (tree.size().width(), tree.size().height());
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0) {
        return Err(Error::Corrupt("the svg has no size".into()));
    }
    let scale = (limit::KEEP / 2) as f32 / w.max(h);
    let pw = ((w * scale).ceil() as u32).clamp(1, limit::SIDE);
    let ph = ((h * scale).ceil() as u32).clamp(1, limit::SIDE);
    let mut pixmap =
        tiny_skia::Pixmap::new(pw, ph).ok_or_else(|| Error::Limit(format!("a {pw}x{ph} svg")))?;
    let transform = tiny_skia::Transform::from_scale(pw as f32 / w, ph as f32 / h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let mut raw = Vec::with_capacity(pixmap.pixels().len() * 4);
    for p in pixmap.pixels() {
        let c = p.demultiply();
        raw.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    RgbaImage::from_raw(pw, ph, raw)
        .map(DynamicImage::from)
        .ok_or_else(|| Error::Corrupt("svg pixels".into()))
}
