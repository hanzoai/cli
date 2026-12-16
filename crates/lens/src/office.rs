//! docx, xlsx and pptx: zip packages of xml, read for their text. Nothing in
//! a package is run; macros, links and embedded objects are never opened.

use crate::doc::{Body, Page, Text};
use crate::error::{Error, Result};
use crate::kind::Kind;
use crate::limit;
use crate::plain::cut;
use crate::table;
use crate::text::{Line, BOLD, DIM};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::HashMap;
use std::io::{Cursor, Read};
use zip::result::ZipError;
use zip::ZipArchive;

pub fn open(kind: Kind, bytes: &[u8]) -> Result<Body> {
    let mut pkg = Package::new(bytes)?;
    let pages = match kind {
        Kind::Docx => docx(&mut pkg)?,
        Kind::Xlsx => xlsx(&mut pkg)?,
        _ => pptx(&mut pkg)?,
    };
    Ok(pages.into())
}

/// A zip read under budgets: members are measured while they are decompressed,
/// whatever their headers claim.
struct Package<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    spent: u64,
}

impl<'a> Package<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self> {
        let zip = ZipArchive::new(Cursor::new(bytes)).map_err(|e| Error::Corrupt(e.to_string()))?;
        if zip.len() > limit::ENTRIES {
            return Err(Error::Limit(format!("{} zip entries", zip.len())));
        }
        Ok(Package { zip, spent: 0 })
    }

    fn read(&mut self, name: &str) -> Result<Option<String>> {
        let mut file = match self.zip.by_name(name) {
            Ok(f) => f,
            Err(ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(Error::Corrupt(e.to_string())),
        };
        if file.size() > limit::MEMBER {
            return Err(Error::Limit(format!(
                "a zip member of {} bytes",
                file.size()
            )));
        }
        let mut out = Vec::new();
        (&mut file)
            .take(limit::MEMBER + 1)
            .read_to_end(&mut out)
            .map_err(|e| Error::Corrupt(e.to_string()))?;
        self.spent += out.len() as u64;
        if out.len() as u64 > limit::MEMBER || self.spent > limit::UNZIPPED {
            return Err(Error::Limit("zip contents expand past the cap".into()));
        }
        Ok(Some(String::from_utf8_lossy(&out).into_owned()))
    }

    fn need(&mut self, name: &str) -> Result<String> {
        self.read(name)?
            .ok_or_else(|| Error::Corrupt(format!("{name} is missing")))
    }
}

fn docx(pkg: &mut Package) -> Result<Vec<Page>> {
    let xml = pkg.need("word/document.xml")?;
    Ok(vec![Page::Text(Text {
        lines: paragraph_lines(&paragraphs(&xml)?),
        wrap: true,
    })])
}

fn pptx(pkg: &mut Package) -> Result<Vec<Page>> {
    let deck = pkg.need("ppt/presentation.xml")?;
    let rels = relationships(&pkg.need("ppt/_rels/presentation.xml.rels")?)?;
    let mut pages = Vec::new();
    for (n, id) in listed(&deck, "sldId", "r:id")?
        .iter()
        .take(limit::PAGES)
        .enumerate()
    {
        let Some(target) = rels.get(id) else { continue };
        let xml = pkg.need(&part("ppt", target))?;
        let mut lines = vec![
            Line::styled(format!("Slide {}", n + 1), BOLD),
            Line::default(),
        ];
        lines.extend(paragraph_lines(&paragraphs(&xml)?));
        pages.push(Page::Text(Text { lines, wrap: true }));
    }
    Ok(pages)
}

fn xlsx(pkg: &mut Package) -> Result<Vec<Page>> {
    let book = pkg.need("xl/workbook.xml")?;
    let rels = relationships(&pkg.need("xl/_rels/workbook.xml.rels")?)?;
    let shared = match pkg.read("xl/sharedStrings.xml")? {
        Some(xml) => shared_strings(&xml)?,
        None => Vec::new(),
    };
    let mut pages = Vec::new();
    let names = listed(&book, "sheet", "name")?;
    let ids = listed(&book, "sheet", "r:id")?;
    for (name, id) in names.iter().zip(&ids).take(limit::PAGES) {
        let Some(target) = rels.get(id) else { continue };
        let xml = pkg.need(&part("xl", target))?;
        let (rows, more) = cells(&xml, &shared)?;
        let mut lines = vec![
            Line::styled(format!("Sheet: {name}"), BOLD),
            Line::default(),
        ];
        lines.extend(table::grid(rows, more));
        pages.push(Page::Text(Text { lines, wrap: false }));
    }
    Ok(pages)
}

/// A relationship target as a path inside the package.
fn part(base: &str, target: &str) -> String {
    match target.strip_prefix('/') {
        Some(abs) => abs.to_string(),
        None => format!("{base}/{target}"),
    }
}

fn paragraph_lines(paragraphs: &[String]) -> Vec<Line> {
    let mut out = Vec::new();
    for p in paragraphs.iter().take(limit::ROWS) {
        if p.is_empty() {
            out.push(Line::default());
            continue;
        }
        out.extend(p.split('\n').map(|l| Line::plain(cut(l, limit::LINE))));
    }
    if paragraphs.len() > limit::ROWS {
        out.push(Line::styled("… more not shown", DIM));
    }
    out
}

fn corrupt(e: impl std::fmt::Display) -> Error {
    Error::Corrupt(e.to_string())
}

fn local<'a>(e: &'a BytesStart) -> &'a str {
    e.local_name().into_inner()
}

fn attr(e: &BytesStart, name: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.into_inner() == name)
        .map(|a| a.value.into_owned())
}

/// Tracks nesting so a document cannot recurse a reader without bound.
struct Depth(usize);

impl Depth {
    fn open(&mut self) -> Result<()> {
        self.0 += 1;
        if self.0 > limit::DEPTH * 4 {
            return Err(Error::Limit("xml nesting".into()));
        }
        Ok(())
    }
    fn close(&mut self) {
        self.0 = self.0.saturating_sub(1);
    }
}

fn entity(r: &quick_xml::events::BytesRef, into: &mut String) {
    if let Ok(Some(c)) = r.resolve_char_ref() {
        into.push(c);
        return;
    }
    match &**r {
        "amp" => into.push('&'),
        "lt" => into.push('<'),
        "gt" => into.push('>'),
        "quot" => into.push('"'),
        "apos" => into.push('\''),
        _ => {}
    }
}

/// Text of every `p` (paragraph), gathered from its `t` runs, with tabs and
/// breaks. Serves wordprocessing and presentation markup alike.
fn paragraphs(xml: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let (mut out, mut para, mut in_run) = (Vec::new(), String::new(), false);
    let mut depth = Depth(0);
    loop {
        match reader.read_event().map_err(corrupt)? {
            Event::Start(e) => {
                depth.open()?;
                in_run = in_run || local(&e) == "t";
            }
            Event::Empty(e) => match local(&e) {
                "p" => out.push(String::new()),
                "tab" => para.push('\t'),
                "br" | "cr" => para.push('\n'),
                _ => {}
            },
            Event::End(e) => {
                depth.close();
                match e.local_name().into_inner() {
                    "t" => in_run = false,
                    "p" => out.push(std::mem::take(&mut para)),
                    _ => {}
                }
            }
            Event::Text(t) if in_run => para.push_str(&t),
            Event::GeneralRef(r) if in_run => entity(&r, &mut para),
            Event::Eof => break,
            _ => {}
        }
        if out.len() > limit::ROWS {
            break;
        }
    }
    Ok(out)
}

/// `attribute` of every `element`, in document order.
fn listed(xml: &str, element: &str, attribute: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    loop {
        match reader.read_event().map_err(corrupt)? {
            Event::Start(e) | Event::Empty(e) if local(&e) == element => {
                out.push(attr(&e, attribute).unwrap_or_default());
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

/// Relationship id to target.
fn relationships(xml: &str) -> Result<HashMap<String, String>> {
    let mut reader = Reader::from_str(xml);
    let mut out = HashMap::new();
    loop {
        match reader.read_event().map_err(corrupt)? {
            Event::Start(e) | Event::Empty(e) if local(&e) == "Relationship" => {
                if let (Some(id), Some(target)) = (attr(&e, "Id"), attr(&e, "Target")) {
                    out.insert(id, target);
                }
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

/// Text of every `t` inside each `si`.
fn shared_strings(xml: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let (mut out, mut item, mut in_run) = (Vec::new(), String::new(), false);
    loop {
        match reader.read_event().map_err(corrupt)? {
            Event::Start(e) => in_run = in_run || local(&e) == "t",
            Event::End(e) => match e.local_name().into_inner() {
                "t" => in_run = false,
                // A string is kept at the length a cell can show, so a sheet
                // that names one long string a million times costs a million
                // short ones.
                "si" => out.push(cut(&std::mem::take(&mut item), limit::CELL).to_string()),
                _ => {}
            },
            Event::Text(t) if in_run => item.push_str(&t),
            Event::GeneralRef(r) if in_run => entity(&r, &mut item),
            Event::Eof => return Ok(out),
            _ => {}
        }
        if out.len() > limit::ROWS * limit::COLS {
            return Err(Error::Limit("shared strings".into()));
        }
    }
}

/// Column index of a cell reference such as `AB12`.
fn column(reference: &str) -> usize {
    reference
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .fold(0, |n, b| {
            n * 26 + usize::from(b.to_ascii_uppercase() - b'A' + 1)
        })
        .saturating_sub(1)
}

/// The rows of one worksheet, capped, and whether more were left out.
fn cells(xml: &str, shared: &[String]) -> Result<(Vec<Vec<String>>, bool)> {
    let mut reader = Reader::from_str(xml);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let (mut col, mut kind, mut in_value, mut more) = (0usize, String::new(), false, false);
    let mut value = String::new();
    loop {
        match reader.read_event().map_err(corrupt)? {
            Event::Start(e) => match local(&e) {
                "row" => {
                    if rows.len() >= limit::ROWS {
                        more = true;
                        break;
                    }
                    rows.push(Vec::new());
                }
                "c" => {
                    col = attr(&e, "r").map(|r| column(&r)).unwrap_or(col);
                    kind = attr(&e, "t").unwrap_or_default();
                    value.clear();
                }
                "v" | "t" => in_value = true,
                _ => {}
            },
            Event::Text(t) if in_value => value.push_str(&t),
            Event::GeneralRef(r) if in_value => entity(&r, &mut value),
            Event::End(e) => match e.local_name().into_inner() {
                "v" | "t" => in_value = false,
                "c" => {
                    let text = match kind.as_str() {
                        "s" => value
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared.get(i).cloned())
                            .unwrap_or_default(),
                        "b" => if value.trim() == "1" { "TRUE" } else { "FALSE" }.to_string(),
                        _ => cut(&value, limit::CELL).to_string(),
                    };
                    if col < limit::COLS {
                        if let Some(row) = rows.last_mut() {
                            if row.len() <= col {
                                row.resize(col + 1, String::new());
                            }
                            row[col] = text;
                        }
                    }
                    col += 1;
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((rows, more))
}
