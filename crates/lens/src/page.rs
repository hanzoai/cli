// The screenshot-with-context card follows just-every/code (Apache-2.0)
// code-rs/tui history_cell/browser.rs; see the NOTICE file of this crate.

//! A page screenshot with what happened to get it: the URL, the status, the
//! actions taken and the console messages.
//!
//! This crate fetches nothing. A caller that drove a browser hands over the
//! PNG and its log as a [`Shot`]; [`capture`] makes one from a local HTML file
//! with a headless Chromium that has scripts and the network switched off.

use crate::doc::{Doc, Page, Text};
use crate::error::{Error, Result};
use crate::kind::Kind;
use crate::plain::cut;
use crate::run::{run, take};
use crate::text::{Line, BOLD, DIM};
use crate::{limit, raster};
use ratatui::style::Style;
use std::ffi::OsString;
use std::path::Path;

/// A screenshot and its log. Every string is treated as hostile text.
#[derive(Default)]
pub struct Shot {
    pub png: Vec<u8>,
    pub url: Option<String>,
    pub title: Option<String>,
    pub status: Option<u16>,
    pub actions: Vec<String>,
    pub console: Vec<String>,
}

impl Shot {
    /// Two pages: the screenshot, then the log.
    pub fn doc(&self) -> Result<Doc> {
        if self.png.len() as u64 > limit::INPUT {
            return Err(Error::Limit(format!(
                "a {} byte screenshot",
                self.png.len()
            )));
        }
        let image = raster::decode(&self.png)?;
        let mut log = Vec::new();
        for (label, value) in [("URL", self.url.clone()), ("Title", self.title.clone())] {
            if let Some(v) = value {
                log.push(field(label, &v));
            }
        }
        if let Some(s) = self.status {
            log.push(field("Status", &s.to_string()));
        }
        for (heading, entries) in [("Actions", &self.actions), ("Console", &self.console)] {
            if entries.is_empty() {
                continue;
            }
            log.push(Line::default());
            log.push(Line::styled(heading, BOLD));
            log.extend(
                entries
                    .iter()
                    .take(limit::ROWS)
                    .map(|e| Line::plain(cut(e, limit::LINE))),
            );
        }
        let title = self
            .title
            .as_deref()
            .or(self.url.as_deref())
            .unwrap_or("page");
        Ok(Doc::new(
            Kind::Page,
            title,
            vec![
                Page::Image(image),
                Page::Text(Text {
                    lines: log,
                    wrap: true,
                }),
            ],
        ))
    }
}

fn field(label: &str, value: &str) -> Line {
    let mut line = Line::default();
    line.push(format!("{label}: "), DIM);
    line.push(cut(value, limit::LINE), Style::default());
    line
}

/// Screenshot a local HTML file at 1280x800 with a headless Chromium: no
/// scripts, no network, a throwaway profile, a deadline.
pub fn capture(html: &Path) -> Result<Shot> {
    let meta = std::fs::metadata(html)?;
    if !meta.is_file() || meta.len() > limit::INPUT {
        return Err(Error::Unsupported(
            "capture takes one regular html file".into(),
        ));
    }
    let path = std::fs::canonicalize(html)?;
    let url = format!("file://{}", escape(&path.to_string_lossy()));
    let dir = tempfile::tempdir()?;
    let mut args: Vec<OsString> = [
        "--headless=new",
        "--disable-gpu",
        "--no-first-run",
        "--disable-extensions",
        "--disable-background-networking",
        "--hide-scrollbars",
        "--mute-audio",
        "--host-resolver-rules=MAP * ~NOTFOUND",
        "--blink-settings=scriptEnabled=false",
        "--window-size=1280,800",
        "--user-data-dir=profile",
        "--screenshot=shot.png",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.push(url.clone().into());
    let mut missing = None;
    for browser in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
    ] {
        match run(browser, &args, dir.path()) {
            Err(e @ Error::Missing(_)) => missing = Some(e),
            Err(e) => return Err(e),
            Ok(()) => {
                return Ok(Shot {
                    png: take(&dir.path().join("shot.png"))?,
                    url: Some(url),
                    ..Shot::default()
                })
            }
        }
    }
    Err(missing.unwrap_or_else(|| Error::Missing("chromium".into())))
}

/// Percent-encode a path for a file URL.
fn escape(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn a_shot_is_a_screenshot_then_its_log() {
        let shot = Shot {
            png: png(),
            url: Some("https://example.com/\u{1b}]0;x\u{7}a".into()),
            status: Some(200),
            actions: vec!["click #go".into()],
            console: vec!["error: boom".into()],
            ..Shot::default()
        };
        let doc = shot.doc().unwrap();
        assert_eq!(doc.kind(), Kind::Page);
        assert_eq!(doc.count(), 2);
        let Page::Text(log) = &*doc.page(1).unwrap() else {
            panic!()
        };
        let rows: Vec<String> = log.lines.iter().map(Line::text).collect();
        assert_eq!(
            rows,
            [
                "URL: https://example.com/a",
                "Status: 200",
                "",
                "Actions",
                "click #go",
                "",
                "Console",
                "error: boom"
            ]
        );
    }

    #[test]
    fn capture_refuses_what_is_not_a_file() {
        assert!(capture(Path::new("/")).is_err());
        assert!(capture(Path::new("/nonexistent/page.html")).is_err());
    }

    #[test]
    fn file_urls_are_escaped() {
        assert_eq!(escape("/tmp/a b/é.html"), "/tmp/a%20b/%C3%A9.html");
    }
}
