//! What a document is, decided from its bytes.
//!
//! Binary formats are recognised by magic bytes only; a name never changes
//! which decoder runs. Text has no magic, so it is told apart by its content
//! (json parses, a table has a steady column count, markdown has markup). The
//! one place a name is used is to pick a highlighter grammar for text that is
//! already known to be text.

use crate::code;
use std::io::Cursor;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Image,
    Svg,
    Pdf,
    Markdown,
    Code,
    Json,
    Csv,
    Tsv,
    Docx,
    Xlsx,
    Pptx,
    Video,
    /// A page screenshot with its URL, actions and console messages.
    Page,
    Text,
    Hex,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Svg => "svg",
            Kind::Pdf => "pdf",
            Kind::Markdown => "markdown",
            Kind::Code => "source",
            Kind::Json => "json",
            Kind::Csv => "csv",
            Kind::Tsv => "tsv",
            Kind::Docx => "docx",
            Kind::Xlsx => "xlsx",
            Kind::Pptx => "pptx",
            Kind::Video => "video",
            Kind::Page => "page",
            Kind::Text => "text",
            Kind::Hex => "binary",
        }
    }
}

/// Classify `bytes`. `ext` (a file extension without the dot) is only a hint
/// for the grammar of text.
pub fn sniff(bytes: &[u8], ext: Option<&str>) -> Kind {
    if let Some(kind) = magic(bytes) {
        return kind;
    }
    if is_svg(bytes) {
        return Kind::Svg;
    }
    if !is_text(bytes) {
        return Kind::Hex;
    }
    text(bytes, ext)
}

fn magic(b: &[u8]) -> Option<Kind> {
    let at = |n: usize, m: &[u8]| b.len() >= n + m.len() && &b[n..n + m.len()] == m;
    if at(0, b"\x89PNG\r\n\x1a\n")
        || at(0, &[0xff, 0xd8, 0xff])
        || at(0, b"GIF87a")
        || at(0, b"GIF89a")
        || (at(0, b"RIFF") && at(8, b"WEBP"))
    {
        return Some(Kind::Image);
    }
    if at(0, b"%PDF-") {
        return Some(Kind::Pdf);
    }
    if at(4, b"ftyp") {
        let still = [
            &b"heic"[..],
            b"heix",
            b"heim",
            b"heis",
            b"hevc",
            b"hevx",
            b"mif1",
            b"msf1",
            b"avif",
            b"avis",
        ];
        return Some(if still.iter().any(|s| at(8, s)) {
            Kind::Hex
        } else {
            Kind::Video
        });
    }
    if at(0, &[0x1a, 0x45, 0xdf, 0xa3]) || (at(0, b"RIFF") && at(8, b"AVI ")) {
        return Some(Kind::Video);
    }
    if at(0, b"PK\x03\x04") {
        return Some(office(b));
    }
    None
}

/// An OOXML package is a zip with a known main part; any other zip is binary.
fn office(bytes: &[u8]) -> Kind {
    let Ok(zip) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return Kind::Hex;
    };
    let mut kind = Kind::Hex;
    for name in zip.file_names().flatten() {
        match &*name {
            "word/document.xml" => return Kind::Docx,
            "xl/workbook.xml" => kind = Kind::Xlsx,
            "ppt/presentation.xml" => return Kind::Pptx,
            _ => {}
        }
    }
    kind
}

fn is_svg(b: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&b[..b.len().min(2048)]);
    let head = head.trim_start_matches('\u{feff}').trim_start();
    let lower = head.to_ascii_lowercase();
    head.starts_with('<') && head.contains("<svg") && !lower.contains("<html")
}

/// Valid UTF-8, no NUL, almost no control characters, judged on a prefix.
fn is_text(b: &[u8]) -> bool {
    let head = &b[..b.len().min(8192)];
    let head = match std::str::from_utf8(head) {
        Ok(s) => s,
        // A cut in the middle of a character at the end of the sample is fine.
        Err(e) if e.error_len().is_none() && head.len() == 8192 => {
            std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or("")
        }
        Err(_) => return false,
    };
    let controls = head
        .chars()
        .filter(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\x1b' | '\x0c'))
        .count();
    !head.contains('\0') && controls * 10 <= head.len().max(1)
}

fn text(bytes: &[u8], ext: Option<&str>) -> Kind {
    let body = String::from_utf8_lossy(bytes);
    let body = body.trim_start_matches('\u{feff}');
    let ext = ext.map(str::to_ascii_lowercase);
    let ext = ext.as_deref();

    let first = body.trim_start().as_bytes().first();
    if matches!(first, Some(b'{' | b'[')) && json(body.as_bytes()) {
        return Kind::Json;
    }
    if matches!(ext, Some("md" | "markdown")) {
        return Kind::Markdown;
    }
    if ext.is_some_and(|e| code::by_ext(e).is_some()) {
        return Kind::Code;
    }
    if let Some(kind) = table(body) {
        return kind;
    }
    if code::by_first_line(body).is_some() {
        return Kind::Code;
    }
    if markdown(body) {
        return Kind::Markdown;
    }
    Kind::Text
}

fn json(b: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(b).is_ok()
}

/// Delimited text: at least two rows of at least two fields, all the same count.
fn table(body: &str) -> Option<Kind> {
    let head: String = body.lines().take(50).collect::<Vec<_>>().join("\n");
    for (delim, kind) in [(b'\t', Kind::Tsv), (b',', Kind::Csv)] {
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delim)
            .has_headers(false)
            .from_reader(head.as_bytes());
        let mut rows = 0;
        let mut width = 0;
        let mut steady = true;
        for record in reader.records() {
            let Ok(record) = record else {
                steady = false;
                break;
            };
            if rows == 0 {
                width = record.len();
            } else if record.len() != width {
                steady = false;
                break;
            }
            rows += 1;
        }
        if steady && rows >= 2 && width >= 2 {
            return Some(kind);
        }
    }
    None
}

fn markdown(body: &str) -> bool {
    let mut marks = 0;
    let heading = body.lines().any(|l| {
        let hashes = l.chars().take_while(|&c| c == '#').count();
        (1..=6).contains(&hashes) && l[hashes..].starts_with(' ')
    });
    marks += heading as u8;
    marks += body.contains("\n```") as u8 + body.starts_with("```") as u8;
    marks += (body
        .lines()
        .filter(|l| l.trim_start().starts_with("- "))
        .count()
        >= 2) as u8;
    marks += (body.contains("](") && body.contains('[')) as u8;
    marks += body.contains("**") as u8;
    marks >= 2 || (heading && body.trim_start().starts_with("# "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn a_renamed_extension_does_not_change_the_kind() {
        assert_eq!(sniff(&png(), Some("txt")), Kind::Image);
        assert_eq!(sniff(&png(), Some("rs")), Kind::Image);
        assert_eq!(sniff(b"%PDF-1.4\n", Some("png")), Kind::Pdf);
        assert_eq!(sniff(br#"{"a":[1,2]}"#, Some("png")), Kind::Json);
        assert_eq!(sniff(b"\x7fELF\x02\x01\x01\0\0\0", Some("rs")), Kind::Hex);
    }

    #[test]
    fn containers_are_told_apart_by_magic() {
        assert_eq!(sniff(b"\0\0\0\x18ftypmp42rest", None), Kind::Video);
        assert_eq!(sniff(b"\0\0\0\x18ftypheicrest", None), Kind::Hex);
        assert_eq!(sniff(b"\x1a\x45\xdf\xa3....", None), Kind::Video);
        assert_eq!(sniff(b"RIFF\0\0\0\0AVI LIST", None), Kind::Video);
        assert_eq!(sniff(b"GIF89a\x01\0\x01\0", None), Kind::Image);
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 ", None), Kind::Image);
    }

    #[test]
    fn text_is_told_apart_by_content() {
        assert_eq!(sniff(b"a,b,c\n1,2,3\n4,5,6\n", None), Kind::Csv);
        assert_eq!(sniff(b"a\tb\n1\t2\n", None), Kind::Tsv);
        assert_eq!(
            sniff(b"# Title\n\nSome **bold** words.\n", None),
            Kind::Markdown
        );
        assert_eq!(sniff(b"#!/bin/sh\necho hi\n", None), Kind::Code);
        assert_eq!(sniff(b"just some words, nothing more\n", None), Kind::Text);
        assert_eq!(sniff(b"fn main() {}\n", Some("rs")), Kind::Code);
        assert_eq!(
            sniff(b"<svg xmlns='http://www.w3.org/2000/svg'/>", None),
            Kind::Svg
        );
        assert_eq!(sniff(b"<html><svg></svg></html>", None), Kind::Code);
        assert_eq!(sniff(&[0u8, 1, 2, 3, 255, 254], None), Kind::Hex);
    }

    #[test]
    fn a_zip_is_binary_unless_it_is_a_known_package() {
        let mut out = Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut out);
        let opt = zip::write::SimpleFileOptions::default();
        zip.start_file("hello.txt", opt).unwrap();
        std::io::Write::write_all(&mut zip, b"hi").unwrap();
        zip.finish().unwrap();
        assert_eq!(sniff(&out.into_inner(), Some("docx")), Kind::Hex);
    }
}
