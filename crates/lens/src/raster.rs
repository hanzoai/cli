//! Bitmap images: png, jpeg, gif (first frame) and webp.

use crate::doc::Page;
use crate::error::{Error, Result};
use crate::limit;
use image::{DynamicImage, ImageError, ImageReader, Limits};
use std::io::Cursor;

pub fn open(bytes: &[u8]) -> Result<Vec<Page>> {
    Ok(vec![Page::Image(decode(bytes)?)])
}

fn reader(bytes: &[u8]) -> Result<ImageReader<Cursor<&[u8]>>> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(limit::SIDE);
    limits.max_image_height = Some(limit::SIDE);
    limits.max_alloc = Some(limit::ALLOC);
    reader.limits(limits);
    Ok(reader)
}

/// Decode, refusing anything whose header promises more than the pixel caps
/// before a pixel is allocated. Large images are shrunk to what a terminal
/// can show.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    let (w, h) = reader(bytes)?.into_dimensions().map_err(fail)?;
    if w > limit::SIDE || h > limit::SIDE || u64::from(w) * u64::from(h) > limit::PIXELS {
        return Err(Error::Limit(format!("a {w}x{h} image")));
    }
    let image = reader(bytes)?.decode().map_err(fail)?;
    Ok(shrink(image))
}

pub fn shrink(image: DynamicImage) -> DynamicImage {
    if image.width().max(image.height()) > limit::KEEP {
        image.thumbnail(limit::KEEP, limit::KEEP)
    } else {
        image
    }
}

fn fail(e: ImageError) -> Error {
    match e {
        ImageError::Limits(l) => Error::Limit(l.to_string()),
        e => Error::Corrupt(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::new_rgb8(w, h)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn decodes_and_shrinks() {
        assert_eq!(decode(&png(3, 2)).unwrap().width(), 3);
        let big = decode(&png(4000, 10)).unwrap();
        assert_eq!(big.width(), limit::KEEP);
    }

    #[test]
    fn a_header_that_promises_a_huge_image_is_refused_unread() {
        let mut bytes = png(1, 1);
        // IHDR width and height, then fix the chunk checksum.
        bytes[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&60_000u32.to_be_bytes());
        let crc = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        match decode(&bytes) {
            Err(Error::Limit(_)) => {}
            other => panic!("{:?}", other.map(|i| i.width())),
        }
    }

    #[test]
    fn a_truncated_image_is_an_error() {
        let noisy = image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 7 + y * 13) as u8, (x * y) as u8, (x ^ y) as u8])
        });
        let mut bytes = Vec::new();
        DynamicImage::from(noisy)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        for cut in [8, 20, bytes.len() / 2] {
            assert!(decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
}
