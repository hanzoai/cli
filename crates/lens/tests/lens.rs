//! The public surface, end to end. No network; fixtures are generated here.

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use lens::tui::Pane;
use lens::{open, print_with, Error, Graphics, Kind};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::KeyCode;
use ratatui::style::Color;
use ratatui::Terminal;
use std::io::{Cursor, IsTerminal, Write};

// -- fixtures ---------------------------------------------------------------

fn png_of(img: &DynamicImage) -> Vec<u8> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .unwrap();
    out
}

/// Four 2x2 quadrants: red, green / blue, white.
fn quadrants() -> DynamicImage {
    DynamicImage::from(RgbImage::from_fn(4, 4, |x, y| match (x / 2, y / 2) {
        (0, 0) => Rgb([255, 0, 0]),
        (1, 0) => Rgb([0, 255, 0]),
        (0, 1) => Rgb([0, 0, 255]),
        _ => Rgb([255, 255, 255]),
    }))
}

/// A zip of (name, bytes) members, lightly compressed.
fn zip_of(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut out);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(1));
    for (name, bytes) in members {
        zip.start_file(*name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    out.into_inner()
}

/// A valid one-page pdf, 200x100 points, black text on white.
fn pdf_with(text: &str) -> Vec<u8> {
    pdf_sized("0 0 200 100", text)
}

fn pdf_sized(media_box: &str, text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 36 Tf 20 40 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
        ),
        format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let xref = pdf.len();
    pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    for o in offsets {
        pdf.extend(format!("{o:010} 00000 n \n").bytes());
    }
    pdf.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .bytes(),
    );
    pdf
}

// -- helpers ----------------------------------------------------------------

fn draw(pane: &mut Pane, w: u16, h: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|f| f.render_widget(&mut *pane, f.area()))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn rows(buf: &Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn screen(buf: &Buffer) -> String {
    rows(buf).join("\n")
}

fn printed(doc: &lens::Doc, graphics: Graphics, width: u16) -> String {
    let mut out = Vec::new();
    print_with(doc, graphics, &mut out, width).unwrap();
    String::from_utf8(out).unwrap()
}

/// Remove the SGR sequences this crate itself writes.
fn without_sgr(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Nothing in the output may move, retitle, copy to or query the terminal.
fn assert_inert(output: &str) {
    let plain = without_sgr(output);
    for c in plain.chars() {
        assert!(c == '\n' || !c.is_control(), "control {c:?} in {output:?}");
    }
}

/// A half-block grid as text: dark halves are filled, light ones blank, frame
/// and title characters as they are.
fn silhouette(buf: &Buffer) -> String {
    fn dark(c: Color) -> bool {
        match c {
            Color::Rgb(r, g, b) => {
                (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000 < 128
            }
            Color::Black => true,
            _ => false,
        }
    }
    let lines: Vec<String> = (0..buf.area.height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                let (upper, lower) = match cell.symbol() {
                    "▀" => (cell.fg, cell.bg),
                    "▄" => (cell.bg, cell.fg),
                    " " => (cell.bg, cell.bg),
                    other => {
                        line.push_str(other);
                        continue;
                    }
                };
                line.push(match (dark(upper), dark(lower)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
            line.trim_end().to_string()
        })
        .collect();
    lines.join("\n")
}

// -- kinds ------------------------------------------------------------------

#[test]
fn the_kind_comes_from_the_bytes_not_the_name() {
    let dir = tempfile::tempdir().unwrap();
    let cases: [(&str, Vec<u8>, Kind); 5] = [
        ("photo.txt", png_of(&quadrants()), Kind::Image),
        ("report.png", pdf_with("x"), Kind::Pdf),
        ("data.png", br#"{"a": [1, 2, 3]}"#.to_vec(), Kind::Json),
        (
            "notes.pdf",
            b"# Heading\n\nSome **bold** text.\n".to_vec(),
            Kind::Markdown,
        ),
        ("blob.rs", vec![0, 1, 2, 3, 0xff, 0xfe, 0, 0], Kind::Hex),
    ];
    for (name, bytes, want) in cases {
        let path = dir.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        match open(path.as_path()) {
            Ok(doc) => assert_eq!(doc.kind(), want, "{name}"),
            Err(Error::Unsupported(why)) if want == Kind::Pdf => eprintln!("skipping pdf: {why}"),
            Err(e) => panic!("{name}: {e}"),
        }
    }
}

#[test]
fn a_directory_and_a_missing_file_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    assert!(open(dir.path()).is_err());
    assert!(open(dir.path().join("nope.png").as_path()).is_err());
}

// -- hostile text -----------------------------------------------------------

const HOSTILE: &str = "ok \x1b]0;pwned\x07\x1b]52;c;ZXZpbA==\x1b\\ \x1b[2J\x1b[31mred\x1b[0m \u{9b}2J \u{202e}rtl \x07\x08end";

#[test]
fn escape_sequences_in_any_kind_of_text_never_reach_the_output() {
    let md = format!("# {HOSTILE}\n\n{HOSTILE} [x]({HOSTILE})\n\n```\n{HOSTILE}\n```\n\n| a | b |\n|---|---|\n| {HOSTILE} | 2 |\n");
    let json = serde_json::json!({ HOSTILE: HOSTILE, "n": [HOSTILE] }).to_string();
    let csv = format!("a,b\n\"{HOSTILE}\",2\n3,4\n");
    let tsv = format!("a\tb\n{HOSTILE}\t2\n");
    let xml_escaped = "&#27;]0;pwned&#7;&#27;[2Jdone";
    let docx = zip_of(&[(
        "word/document.xml",
        format!("<w:document><w:body><w:p><w:r><w:t>{xml_escaped}</w:t></w:r></w:p></w:body></w:document>").into_bytes(),
    )]);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("x.rs");
    std::fs::write(&source, format!("fn main() {{ let s = \"{HOSTILE}\"; }}\n")).unwrap();

    let mut docs = vec![
        open(HOSTILE.as_bytes()).unwrap(),
        open(md.as_bytes()).unwrap(),
        open(json.as_bytes()).unwrap(),
        open(csv.as_bytes()).unwrap(),
        open(tsv.as_bytes()).unwrap(),
        open(docx.as_slice()).unwrap(),
        open(source.as_path()).unwrap(),
        open(std::fs::read(&source).unwrap().as_slice()).unwrap(),
    ];
    let kinds: Vec<Kind> = docs.iter().map(lens::Doc::kind).collect();
    assert_eq!(
        kinds,
        [
            Kind::Text,
            Kind::Markdown,
            Kind::Json,
            Kind::Csv,
            Kind::Tsv,
            Kind::Docx,
            Kind::Code,
            Kind::Text
        ]
    );
    for doc in &docs {
        for graphics in [Graphics::Text, Graphics::Halfblocks] {
            assert_inert(&printed(doc, graphics, 80));
        }
    }
    // A hostile file name is text too.
    let named = dir.path().join("a\x1b]0;x\x07b.txt");
    std::fs::write(&named, "hi").unwrap();
    docs.push(open(named.as_path()).unwrap());
    assert_eq!(docs.last().unwrap().title(), "ab.txt");
    assert_inert(&printed(docs.last().unwrap(), Graphics::Halfblocks, 80));

    // The same through the widget.
    for doc in docs {
        let mut pane = Pane::new(doc, Graphics::Halfblocks);
        assert_inert(&screen(&draw(&mut pane, 80, 24)).replace('\n', " "));
    }
}

#[test]
fn text_is_cleaned_where_it_enters_a_line() {
    assert_eq!(lens::Line::plain(HOSTILE).text(), "ok  red  rtl end");
    assert_eq!(lens::clean("a\x1b[1mb"), "ab");
}

// -- bombs and damage -------------------------------------------------------

#[test]
fn a_zip_bomb_is_refused() {
    // 40 MiB of one byte deflates to a few kilobytes.
    let bomb = zip_of(&[("word/document.xml", vec![b'a'; 40 << 20])]);
    assert!(
        bomb.len() < 1 << 20,
        "the fixture must be small: {}",
        bomb.len()
    );
    match open(bomb.as_slice()) {
        Err(Error::Limit(_)) => {}
        other => panic!("{:?}", other.map(|d| d.kind())),
    }
}

#[test]
fn many_members_under_the_cap_are_refused_in_total() {
    let slide = format!(
        "<p:sld><a:p><a:r><a:t>{}</a:t></a:r></a:p></p:sld>",
        "a".repeat(14 << 20)
    );
    let ids: String = (1..=6)
        .map(|i| format!("<p:sldId id=\"{i}\" r:id=\"rId{i}\"/>"))
        .collect();
    let rels: String = (1..=6)
        .map(|i| format!("<Relationship Id=\"rId{i}\" Target=\"slides/slide{i}.xml\"/>"))
        .collect();
    let mut members = vec![
        (
            "ppt/presentation.xml",
            format!("<p:presentation><p:sldIdLst>{ids}</p:sldIdLst></p:presentation>").into_bytes(),
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            format!("<Relationships>{rels}</Relationships>").into_bytes(),
        ),
    ];
    let names: Vec<String> = (1..=6)
        .map(|i| format!("ppt/slides/slide{i}.xml"))
        .collect();
    for n in &names {
        members.push((n.as_str(), slide.clone().into_bytes()));
    }
    let deck = zip_of(&members);
    match open(deck.as_slice()) {
        Err(Error::Limit(_)) => {}
        other => panic!("{:?}", other.map(|d| d.kind())),
    }
}

#[test]
fn an_image_that_promises_billions_of_pixels_is_refused_before_it_is_decoded() {
    let mut bytes = png_of(&DynamicImage::new_rgb8(1, 1));
    bytes[16..24].copy_from_slice(&[0, 0, 0xea, 0x60, 0, 0, 0xea, 0x60]); // 60000 x 60000
    let crc = {
        let mut crc = !0u32;
        for &b in &bytes[12..29] {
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
    };
    bytes[29..33].copy_from_slice(&crc.to_be_bytes());
    match open(bytes.as_slice()) {
        Err(Error::Limit(_)) => {}
        other => panic!("{:?}", other.map(|d| d.kind())),
    }
}

#[test]
fn truncated_images_are_errors() {
    let noisy = DynamicImage::from(RgbImage::from_fn(64, 64, |x, y| {
        Rgb([(x * 7 + y * 13) as u8, (x * y) as u8, (x ^ y) as u8])
    }));
    let png = png_of(&noisy);
    for cut in [10, 33, png.len() / 2] {
        assert!(open(&png[..cut]).is_err(), "png cut at {cut}");
    }
}

#[test]
fn truncated_pdfs_are_errors() {
    let pdf = pdf_with("Hello");
    match open(pdf.as_slice()) {
        Err(Error::Unsupported(why)) => return eprintln!("skipping pdf: {why}"),
        Err(e) => panic!("the whole pdf: {e}"),
        Ok(doc) => assert_eq!(doc.count(), 1),
    }
    for cut in [5, 9, 40, 120] {
        assert!(open(&pdf[..cut]).is_err(), "pdf cut at {cut}");
    }
    // Rendering what is left of a damaged body is an error or an image, never a panic.
    for cut in [pdf.len() / 2, pdf.len() - 30] {
        if let Ok(doc) = open(&pdf[..cut]) {
            let _ = doc.page(0);
        }
    }
}

#[test]
fn a_pdf_page_of_absurd_proportions_is_an_error_or_an_image_never_a_panic() {
    for media_box in [
        "0 0 100000000 2",
        "0 0 2 100000000",
        "0 0 0.5 0.5",
        "0 0 1e30 1e30",
    ] {
        let pdf = pdf_sized(media_box, "x");
        let doc = match open(pdf.as_slice()) {
            Ok(doc) => doc,
            Err(Error::Unsupported(why)) => return eprintln!("skipping pdf: {why}"),
            Err(_) => continue,
        };
        match doc.page(0) {
            Ok(page) => {
                if let lens::Page::Image(image) = &*page {
                    assert!(image.width() > 0 && image.height() > 0, "{media_box}");
                }
                printed(&doc, Graphics::Halfblocks, 40);
            }
            Err(e) => assert!(!e.to_string().is_empty(), "{media_box}"),
        }
    }
}

#[test]
fn garbage_inside_a_known_container_is_an_error_not_a_panic() {
    assert!(open(&b"PK\x03\x04garbage"[..]).is_ok()); // not a package: binary
    let broken = zip_of(&[("word/document.xml", b"<w:p><w:t>unclosed".to_vec())]);
    let _ = open(broken.as_slice());
    assert!(open(&b"\x89PNG\r\n\x1a\nnot really"[..]).is_err());
    assert!(open(&b"GIF89a"[..]).is_err());
    assert!(open(&b"RIFF\0\0\0\0WEBP"[..]).is_err());
    assert!(!matches!(
        open(&br#"{"a": "#[..]).map(|d| d.kind()),
        Ok(Kind::Json)
    ));
}

// -- office -----------------------------------------------------------------

#[test]
fn docx_xlsx_and_pptx_give_their_text() {
    let docx = zip_of(&[(
        "word/document.xml",
        b"<w:document><w:body><w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t xml:space=\"preserve\"> &amp; goodbye</w:t></w:r></w:p><w:p/><w:p><w:r><w:t>Second</w:t></w:r></w:p></w:body></w:document>".to_vec(),
    )]);
    let doc = open(docx.as_slice()).unwrap();
    assert_eq!(doc.kind(), Kind::Docx);
    let out = without_sgr(&printed(&doc, Graphics::Text, 60));
    assert!(out.contains("Hello & goodbye\n\nSecond"), "{out}");

    let xlsx = zip_of(&[
        ("xl/workbook.xml", b"<workbook><sheets><sheet name=\"Sales\" sheetId=\"1\" r:id=\"rId1\"/><sheet name=\"Costs\" sheetId=\"2\" r:id=\"rId2\"/></sheets></workbook>".to_vec()),
        ("xl/_rels/workbook.xml.rels", b"<Relationships><Relationship Id=\"rId1\" Target=\"worksheets/sheet1.xml\"/><Relationship Id=\"rId2\" Target=\"/xl/worksheets/sheet2.xml\"/></Relationships>".to_vec()),
        ("xl/sharedStrings.xml", b"<sst><si><t>item</t></si><si><r><t>qty</t></r></si></sst>".to_vec()),
        ("xl/worksheets/sheet1.xml", b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"B1\" t=\"s\"><v>1</v></c></row><row r=\"2\"><c r=\"A2\" t=\"inlineStr\"><is><t>bolt</t></is></c><c r=\"B2\"><v>12.5</v></c></row></sheetData></worksheet>".to_vec()),
        ("xl/worksheets/sheet2.xml", b"<worksheet><sheetData><row r=\"1\"><c r=\"C1\"><v>7</v></c></row></sheetData></worksheet>".to_vec()),
    ]);
    let doc = open(xlsx.as_slice()).unwrap();
    assert_eq!((doc.kind(), doc.count()), (Kind::Xlsx, 2));
    let mut pane = Pane::new(doc, Graphics::Halfblocks);
    let first = screen(&draw(&mut pane, 40, 10));
    assert!(
        first.contains("Sheet: Sales") && first.contains("bolt") && first.contains("12.5"),
        "{first}"
    );
    assert!(pane.key(KeyCode::PageDown));
    let second = screen(&draw(&mut pane, 40, 10));
    assert!(
        second.contains("Sheet: Costs") && second.contains('7') && second.contains("2/2"),
        "{second}"
    );

    let pptx = zip_of(&[
        ("ppt/presentation.xml", b"<p:presentation><p:sldIdLst><p:sldId id=\"256\" r:id=\"rId2\"/></p:sldIdLst></p:presentation>".to_vec()),
        ("ppt/_rels/presentation.xml.rels", b"<Relationships><Relationship Id=\"rId2\" Target=\"slides/slide1.xml\"/></Relationships>".to_vec()),
        ("ppt/slides/slide1.xml", b"<p:sld><a:p><a:r><a:t>Quarterly review</a:t></a:r></a:p></p:sld>".to_vec()),
    ]);
    let doc = open(pptx.as_slice()).unwrap();
    assert_eq!(doc.kind(), Kind::Pptx);
    assert!(without_sgr(&printed(&doc, Graphics::Text, 60)).contains("Slide 1\n\nQuarterly review"));
}

#[test]
fn a_sheet_that_repeats_one_huge_string_stays_small() {
    // 512 KiB of text, named by 2000 cells: a gigabyte if every cell kept a copy.
    let shared = format!("<sst><si><t>{}</t></si></sst>", "a".repeat(512 << 10));
    let cells: String = (1..=2000)
        .map(|r| format!("<row r=\"{r}\"><c r=\"A{r}\" t=\"s\"><v>0</v></c></row>"))
        .collect();
    let book = zip_of(&[
        ("xl/workbook.xml", b"<workbook><sheets><sheet name=\"S\" r:id=\"rId1\"/></sheets></workbook>".to_vec()),
        ("xl/_rels/workbook.xml.rels", b"<Relationships><Relationship Id=\"rId1\" Target=\"worksheets/sheet1.xml\"/></Relationships>".to_vec()),
        ("xl/sharedStrings.xml", shared.into_bytes()),
        ("xl/worksheets/sheet1.xml", format!("<worksheet><sheetData>{cells}</sheetData></worksheet>").into_bytes()),
    ]);
    let doc = open(book.as_slice()).unwrap();
    let out = without_sgr(&printed(&doc, Graphics::Text, 120));
    let widest = out.lines().map(|l| l.chars().count()).max().unwrap();
    assert!(out.contains(&"a".repeat(40)) && widest <= 120, "{widest}");
}

// -- the pane ---------------------------------------------------------------

#[test]
fn the_pane_shows_an_image_and_caches_it_per_area() {
    let mut pane = Pane::new(
        open(png_of(&quadrants()).as_slice()).unwrap(),
        Graphics::Halfblocks,
    );
    let buf = draw(&mut pane, 40, 8);
    let all = screen(&buf);
    assert!(all.contains("image") && all.contains("4x4 px"), "{all}");
    // The four quadrants are on screen, in the middle of the frame.
    let mut seen = Vec::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            seen.push(buf[(x, y)].fg);
            seen.push(buf[(x, y)].bg);
        }
    }
    for rgb in [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)] {
        assert!(seen.contains(&Color::Rgb(rgb.0, rgb.1, rgb.2)), "{rgb:?}");
    }
    // A larger generated picture, as the terminal would show it.
    let disc = DynamicImage::from(RgbImage::from_fn(96, 48, |x, y| {
        let (dx, dy) = (f64::from(x) - 48.0, f64::from(y) - 24.0);
        if dx * dx + dy * dy < 400.0 {
            Rgb([0, 0, 0])
        } else {
            let v = (x * 255 / 95) as u8;
            Rgb([v, v, v])
        }
    }));
    let mut big = Pane::new(
        open(png_of(&disc).as_slice()).unwrap(),
        Graphics::Halfblocks,
    );
    println!(
        "generated 96x48 gradient with a disc, halfblocks:\n{}",
        silhouette(&draw(&mut big, 100, 30))
    );
    // Resizing re-encodes without complaint, and so does a tiny area.
    for (w, h) in [(40, 20), (7, 4), (3, 2), (1, 1)] {
        draw(&mut pane, w, h);
    }
}

#[test]
fn the_pane_shows_markdown_csv_and_json() {
    let mut md = Pane::new(
        open(&b"# Title\n\nSome **bold** words that are long enough to need wrapping across rows.\n\n- one\n- two\n"[..]).unwrap(),
        Graphics::Halfblocks,
    );
    let shown = draw(&mut md, 30, 12);
    let text = rows(&shown);
    assert!(text[1].contains("Title"), "{text:?}");
    assert!(text.iter().any(|r| r.contains("• one")));
    assert!(
        text.iter().any(|r| r.contains("wrapping")),
        "wrapped rows keep every word: {text:?}"
    );

    let mut csv = Pane::new(
        open(&b"name,qty\nwidget,3\nbolt,12\n"[..]).unwrap(),
        Graphics::Halfblocks,
    );
    let text = rows(&draw(&mut csv, 30, 8));
    assert!(text[1].contains("name   │ qty"), "{text:?}");
    assert!(text[3].contains("widget │ 3"), "{text:?}");

    let mut json = Pane::new(
        open(&br#"{"user":{"name":"ada","tags":["a","b"]},"ok":true}"#[..]).unwrap(),
        Graphics::Halfblocks,
    );
    let open_rows = rows(&draw(&mut json, 40, 10));
    assert!(
        open_rows.iter().any(|r| r.contains("name: \"ada\"")),
        "{open_rows:?}"
    );
    // Down to "user", fold it, and its children are gone.
    assert!(json.key(KeyCode::Down));
    assert!(json.key(KeyCode::Enter));
    let folded = rows(&draw(&mut json, 40, 10));
    assert!(
        folded.iter().any(|r| r.contains("user: {…} 2 keys")),
        "{folded:?}"
    );
    assert!(!folded.iter().any(|r| r.contains("ada")), "{folded:?}");
    assert!(folded.iter().any(|r| r.contains("ok: true")), "{folded:?}");
    assert!(json.key(KeyCode::Enter));
    assert!(rows(&draw(&mut json, 40, 10))
        .iter()
        .any(|r| r.contains("ada")));
}

#[test]
fn long_text_scrolls_and_stays_in_bounds() {
    let body: String = (1..=100).map(|n| format!("line {n}\n")).collect();
    let mut pane = Pane::new(open(body.as_bytes()).unwrap(), Graphics::Halfblocks);
    assert!(rows(&draw(&mut pane, 30, 8))[1].contains("line 1"));
    pane.scroll(10);
    assert!(rows(&draw(&mut pane, 30, 8))[1].contains("line 11"));
    assert!(pane.key(KeyCode::PageDown));
    assert!(rows(&draw(&mut pane, 30, 8))[1].contains("line 16"));
    assert!(pane.key(KeyCode::End));
    let end = rows(&draw(&mut pane, 30, 8));
    assert!(end[6].contains("line 100"), "{end:?}");
    pane.scroll(1000);
    draw(&mut pane, 30, 8);
    assert!(pane.key(KeyCode::Home));
    assert!(rows(&draw(&mut pane, 30, 8))[1].contains("line 1"));
    assert!(!pane.key(KeyCode::Char('z')));
}

#[test]
fn the_pane_renders_a_pdf_page_and_flips() {
    let doc = match open(pdf_with("Hello lens").as_slice()) {
        Ok(doc) => doc,
        Err(Error::Unsupported(why)) => return eprintln!("skipping pdf: {why}"),
        Err(e) => panic!("{e}"),
    };
    assert_eq!((doc.kind(), doc.count()), (Kind::Pdf, 1));
    let mut pane = Pane::new(doc, Graphics::Halfblocks);
    let buf = draw(&mut pane, 100, 30);
    let sample = silhouette(&buf);
    assert!(
        sample.contains('█') || sample.contains('▀') || sample.contains('▄'),
        "no ink on the page:\n{sample}"
    );
    println!("one-page pdf, first page, halfblocks:\n{sample}");
    // One page: paging does nothing, and nothing breaks.
    pane.flip(1);
    assert_eq!(pane.index(), 0);
}

// -- print ------------------------------------------------------------------

#[test]
fn halfblocks_of_a_known_four_by_four_image() {
    let doc = open(png_of(&quadrants()).as_slice()).unwrap();
    let out = printed(&doc, Graphics::Halfblocks, 4);
    let red = "\x1b[0;38;2;255;0;0;48;2;255;0;0m";
    let green = "\x1b[0;38;2;0;255;0;48;2;0;255;0m";
    let blue = "\x1b[0;38;2;0;0;255;48;2;0;0;255m";
    let white = "\x1b[0;38;2;255;255;255;48;2;255;255;255m";
    // Equal halves print as a space on that background; the header leads.
    let top = format!("{red}  {green}  \x1b[0m\n");
    let bottom = format!("{blue}  {white}  \x1b[0m\n");
    let body = out.split_once('\n').unwrap().1;
    assert_eq!(body, format!("{top}{bottom}"), "{out:?}");
    println!("4x4 halfblocks:\n{out}");
}

#[test]
fn print_without_graphics_is_plain_text_even_for_an_image() {
    let doc = open(png_of(&quadrants()).as_slice()).unwrap();
    let out = printed(&doc, Graphics::Text, 40);
    assert!(!out.contains('\x1b'), "{out:?}");
    assert!(out.contains("[image 4x4]"), "{out:?}");
}

#[test]
fn print_in_a_pipe_has_no_escape_sequences() {
    // Under the test harness stdout is captured, so detection says plain text.
    if std::io::stdout().is_terminal() {
        return eprintln!("skipping: stdout is a terminal (--nocapture)");
    }
    assert_eq!(Graphics::detect(), Graphics::Text);
    let doc = open(&b"# Hello\n\nSome text.\n"[..]).unwrap();
    let mut out = Vec::new();
    lens::print(&doc, &mut out, 40).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains('\x1b') && out.contains("Hello"), "{out:?}");
}

#[test]
fn the_other_graphics_protocols_print_their_own_sequences() {
    let doc = open(png_of(&quadrants()).as_slice()).unwrap();
    let kitty = printed(&doc, Graphics::Kitty, 20);
    if std::env::var_os("TMUX").is_none() {
        assert!(kitty.contains("\x1b_Ga=T,f=100,t=d,q=2,"), "{kitty:?}");
        assert!(kitty.contains("\x1b\\"));
    }
    let iterm = printed(&doc, Graphics::Iterm2, 20);
    assert!(iterm.contains("\x1b]1337;File=inline=1;"), "{iterm:?}");
    assert!(iterm.contains('\x07'));
    let sixel = printed(&doc, Graphics::Sixel, 20);
    assert!(
        sixel.contains("\x1bP") && sixel.contains("\x1b\\"),
        "{sixel:?}"
    );
}

#[test]
fn a_long_document_prints_a_head_and_says_so() {
    let body: String = (1..=500).map(|n| format!("line {n}\n")).collect();
    let doc = open(body.as_bytes()).unwrap();
    let out = printed(&doc, Graphics::Text, 40);
    assert!(
        out.contains("line 200\n") && !out.contains("line 201\n"),
        "{}",
        out.lines().count()
    );
    assert!(out.contains("… 300 more rows"));
}

#[test]
fn a_pdf_prints_as_halfblocks() {
    let doc = match open(pdf_with("Hello lens").as_slice()) {
        Ok(doc) => doc,
        Err(Error::Unsupported(why)) => return eprintln!("skipping pdf: {why}"),
        Err(e) => panic!("{e}"),
    };
    let out = printed(&doc, Graphics::Halfblocks, 60);
    assert!(
        out.contains("38;2;") && out.contains('▀') || out.contains('▄') || out.contains("48;2;"),
        "{out:?}"
    );
    assert_inert(&out);
}

// -- helper programs --------------------------------------------------------

#[cfg(feature = "video")]
#[test]
fn a_video_gives_frames_when_ffmpeg_is_here() {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mp4");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=5:size=64x48:rate=10",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&clip)
        .current_dir(dir.path())
        .status();
    if !matches!(made, Ok(s) if s.success()) {
        return eprintln!("skipping video: no working ffmpeg on PATH");
    }
    let doc = open(clip.as_path()).unwrap();
    assert_eq!(doc.kind(), Kind::Video);
    assert!(doc.count() >= 2, "{}", doc.count());
    assert!(matches!(&*doc.page(0).unwrap(), lens::Page::Image(i) if i.width() == 64));
}

#[cfg(feature = "page")]
#[test]
fn a_page_shot_is_a_doc_of_two_pages() {
    let shot = lens::page::Shot {
        png: png_of(&quadrants()),
        url: Some("https://example.com/".into()),
        status: Some(404),
        console: vec!["Failed to load resource".into()],
        ..Default::default()
    };
    let doc = shot.doc().unwrap();
    assert_eq!((doc.kind(), doc.count()), (Kind::Page, 2));
    let out = without_sgr(&printed(&doc, Graphics::Text, 60));
    assert!(
        out.contains("URL: https://example.com/")
            && out.contains("Status: 404")
            && out.contains("Failed to load resource"),
        "{out}"
    );
}
