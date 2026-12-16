//! Video as a few frames. ffmpeg runs as a subprocess: never in this process,
//! never through a shell, with the demuxer named from the magic bytes (so a
//! playlist or script cannot pick another one), only local files allowed, an
//! empty environment, a scratch directory and a deadline.

use crate::doc::Page;
use crate::error::{Error, Result};
use crate::run::{run, take};
use crate::{limit, raster};
use std::ffi::OsString;

pub fn open(bytes: &[u8]) -> Result<Vec<Page>> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("in"), bytes)?;
    let args: Vec<OsString> = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file",
        "-f",
        demuxer(bytes),
        "-t",
        "600",
        "-i",
        "in",
        "-vf",
        "fps=1/2,scale='min(1280,iw)':-2",
        "-frames:v",
        &limit::FRAMES.to_string(),
        "-fs",
        "32M",
        "out%02d.png",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    run("ffmpeg", &args, dir.path())?;

    let mut pages = Vec::new();
    for n in 1..=limit::FRAMES {
        let path = dir.path().join(format!("out{n:02}.png"));
        if !path.exists() {
            break;
        }
        pages.push(Page::Image(raster::decode(&take(&path)?)?));
    }
    if pages.is_empty() {
        return Err(Error::Corrupt("no frames in the video".into()));
    }
    Ok(pages)
}

fn demuxer(b: &[u8]) -> &'static str {
    if b.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        "matroska"
    } else if b.starts_with(b"RIFF") {
        "avi"
    } else {
        "mov"
    }
}
