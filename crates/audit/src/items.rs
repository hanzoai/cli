//! Reads an item set: a JSON Lines file, or a directory of text files. The
//! digest is taken over the bytes exactly as they are on disk.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Longest line, and largest text file, that is read.
pub const MAX_LINE: usize = 16 << 20;

/// Names of the JSON fields that hold each part of an item.
#[derive(Clone, Debug)]
pub struct Fields {
    pub id: String,
    pub text: String,
    pub label: String,
    pub answer: String,
}

impl Default for Fields {
    fn default() -> Fields {
        Fields {
            id: "id".into(),
            text: "text".into(),
            label: "label".into(),
            answer: "answer".into(),
        }
    }
}

#[derive(Debug)]
pub struct Item {
    /// The row's line, or its place in an array.
    pub line: u64,
    pub id: String,
    pub text: String,
    pub label: Option<String>,
    pub answer: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Columns {
    pub id: bool,
    pub text: bool,
    pub label: bool,
    pub answer: bool,
}

/// What was read.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Source {
    pub sha256: String,
    pub bytes: u64,
    /// Non-blank lines, or files of a directory that are not JSON Lines.
    pub rows: u64,
    /// Rows that are not a JSON object with a text field, or not UTF-8.
    pub invalid: u64,
    /// Entries of a directory that could not be read: broken links, unreadable
    /// and special files.
    pub skipped: u64,
    /// Names starting with a dot; they are not data.
    pub skipped_hidden: u64,
    /// Symbolic links resolved and read.
    pub links_followed: u64,
    /// Files identical to the audited set, byte for byte.
    pub same_as_dataset: u64,
    /// Which of the named columns any row has, over `objects` rows.
    #[serde(skip)]
    pub columns: Columns,
    #[serde(skip)]
    pub objects: u64,
    pub directory: bool,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// `value` if it is short, else a digest of it: a field pointed at the wrong
/// column must not copy item text into a report. Control characters are
/// replaced, so that a name cannot drive a terminal.
pub fn short(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        value
            .chars()
            .map(|c| if c.is_control() { '\u{fffd}' } else { c })
            .collect()
    } else {
        format!("sha256:{}", &sha256(value.as_bytes())[..16])
    }
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(_) | Value::Object(_) => Some(v.to_string()),
        Value::Null => None,
    }
}

/// What rows were found in one input, and where they go.
struct Rows<'a, F> {
    fields: &'a Fields,
    each: F,
    rows: u64,
    invalid: u64,
    objects: u64,
    columns: Columns,
}

impl<F: FnMut(Item) -> Result<(), String>> Rows<'_, F> {
    /// One row: an object with a text field, or an invalid one.
    fn value(
        &mut self,
        value: Option<Value>,
        line: u64,
        fallback: impl FnOnce() -> String,
    ) -> Result<(), String> {
        self.rows += 1;
        let Some(Value::Object(object)) = value else {
            self.invalid += 1;
            return Ok(());
        };
        let fields = self.fields;
        self.objects += 1;
        self.columns.id |= object.contains_key(&fields.id);
        self.columns.text |= object.contains_key(&fields.text);
        self.columns.label |= object.contains_key(&fields.label);
        self.columns.answer |= object.contains_key(&fields.answer);
        let Some(text) = object.get(&fields.text).and_then(Value::as_str) else {
            self.invalid += 1;
            return Ok(());
        };
        (self.each)(Item {
            line,
            id: object
                .get(&fields.id)
                .and_then(scalar)
                .unwrap_or_else(fallback),
            text: text.to_string(),
            label: object.get(&fields.label).and_then(scalar),
            answer: object.get(&fields.answer).and_then(scalar),
        })
    }

    /// One line of a JSON Lines file.
    fn line(&mut self, line: &[u8], number: u64, prefix: &str) -> Result<(), String> {
        self.value(object(line), number, || format!("{prefix}{number}"))
    }

    /// A whole file read at once: an array of objects, rows on lines, or plain
    /// text. Anything else is one invalid row.
    fn whole(&mut self, bytes: &[u8], prefix: &str, json: bool, alone: bool) -> Result<(), String> {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return self.value(None, 1, String::new);
        };
        let text = text.trim_start_matches('\u{feff}');
        let bracketed = text.trim_start().starts_with(['{', '[']);
        if bracketed {
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Array(rows)) if rows.iter().all(Value::is_object) => {
                    for (number, row) in (1..).zip(rows) {
                        self.value(Some(row), number, || format!("{prefix}{number}"))?;
                    }
                    return Ok(());
                }
                Ok(_) => return self.value(None, 1, String::new),
                Err(_) => {}
            }
        }
        let rows = || {
            (1u64..)
                .zip(text.lines())
                .filter(|(_, line)| !line.trim().is_empty())
        };
        if alone || rows().any(|(_, line)| object(line.as_bytes()).is_some()) {
            for (number, line) in rows() {
                self.line(line.as_bytes(), number, prefix)?;
            }
            return Ok(());
        }
        // Escapes would glue words in JSON read as prose, broken or not, and
        // NULs mean it is no text this can read.
        if json || bracketed || text.contains('\0') {
            return self.value(None, 1, String::new);
        }
        self.rows += 1;
        (self.each)(Item {
            line: 1,
            id: prefix.trim_end_matches(':').to_string(),
            text: text.to_string(),
            label: None,
            answer: None,
        })
    }
}

fn object(line: &[u8]) -> Option<Value> {
    let line = std::str::from_utf8(line).ok()?;
    serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}'))
        .ok()
        .filter(Value::is_object)
}

/// Whether the first non-blank line is a row, and whether it opens an array.
fn first_line(path: &Path) -> Result<(bool, bool), String> {
    let fail = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    let mut reader = BufReader::new(File::open(path).map_err(fail)?).take(MAX_LINE as u64 + 1);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(fail)? == 0 {
            return Ok((false, false));
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_start_matches('\u{feff}').trim();
        if !text.is_empty() {
            return Ok((object(&line).is_some(), text.starts_with('[')));
        }
    }
}

/// The digest of one file's bytes.
fn file_digest(path: &Path) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    let mut file = File::open(path).map_err(fail)?;
    let (mut hasher, mut buf) = (Sha256::new(), vec![0u8; 1 << 16]);
    loop {
        let n = file.read(&mut buf).map_err(fail)?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

fn over(path: &Path, what: std::fmt::Arguments) -> String {
    format!(
        "{}: {what} is longer than {} MiB",
        path.display(),
        MAX_LINE >> 20
    )
}

/// Visit every non-blank line of a file, feeding the raw bytes to `hasher`.
/// A line is never held beyond [`MAX_LINE`].
pub fn lines(
    path: &Path,
    hasher: &mut Sha256,
    mut each: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<u64, String> {
    let fail = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    let mut reader = BufReader::with_capacity(1 << 16, File::open(path).map_err(fail)?);
    let (mut line, mut bytes, mut number) = (Vec::new(), 0u64, 0u64);
    loop {
        let chunk = reader.fill_buf().map_err(fail)?;
        let end = chunk.is_empty();
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.map_or(chunk.len(), |i| i + 1);
        if line.len() + take - usize::from(newline.is_some()) > MAX_LINE {
            return Err(over(path, format_args!("line {}", number + 1)));
        }
        line.extend_from_slice(&chunk[..take]);
        hasher.update(&chunk[..take]);
        bytes += take as u64;
        reader.consume(take);
        if newline.is_some() || end {
            if !line.is_empty() {
                number += 1;
                if !line.iter().all(u8::is_ascii_whitespace) {
                    each(number, &line)?;
                }
                line.clear();
            }
            if end {
                return Ok(bytes);
            }
        }
    }
}

/// The files under a directory, and what was passed over.
#[derive(Default)]
struct Walked {
    files: Vec<PathBuf>,
    skipped: u64,
    hidden: u64,
    links: u64,
}

impl Walked {
    /// Real directories first, then linked ones, each real path once: links
    /// cannot loop, and the result does not depend on the order of the disk.
    fn walk(root: &Path) -> Result<Walked, String> {
        let fail = |e: std::io::Error| format!("cannot read {}: {e}", root.display());
        let mut out = Walked::default();
        // The root and everything above it: a link upwards would read what
        // surrounds the directory, the audited set perhaps among it.
        let canonical = root.canonicalize().map_err(fail)?;
        let mut seen: HashSet<PathBuf> = canonical.ancestors().map(Path::to_path_buf).collect();
        let mut real = vec![root.to_path_buf()];
        let mut linked: VecDeque<PathBuf> = VecDeque::new();
        loop {
            let (dir, link) = if let Some(dir) = real.pop() {
                (dir, false)
            } else if let Some(dir) = linked.pop_front() {
                (dir, true)
            } else {
                break;
            };
            if link {
                match dir.canonicalize() {
                    Ok(target) if seen.insert(target.clone()) => out.links += 1,
                    _ => continue,
                }
            }
            let listed = std::fs::read_dir(&dir).and_then(|d| {
                d.map(|e| e.map(|e| e.path()))
                    .collect::<std::io::Result<Vec<_>>>()
            });
            let mut entries = match listed {
                Ok(entries) => entries,
                Err(e) if dir == root => return Err(fail(e)),
                Err(_) => {
                    out.skipped += 1;
                    continue;
                }
            };
            entries.sort();
            for entry in entries {
                out.entry(entry, &mut seen, &mut real, &mut linked);
            }
        }
        out.files.sort();
        Ok(out)
    }

    fn entry(
        &mut self,
        path: PathBuf,
        seen: &mut HashSet<PathBuf>,
        real: &mut Vec<PathBuf>,
        linked: &mut VecDeque<PathBuf>,
    ) {
        if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            self.hidden += 1;
            return;
        }
        let Ok(own) = std::fs::symlink_metadata(&path) else {
            self.skipped += 1;
            return;
        };
        let link = own.file_type().is_symlink();
        // Follows the link; a broken one has no target to describe.
        match std::fs::metadata(&path) {
            Ok(at) if at.is_dir() && link => linked.push_back(path),
            Ok(at) if at.is_dir() => {
                if path.canonicalize().is_ok_and(|p| seen.insert(p)) {
                    real.push(path);
                }
            }
            // Only regular files are opened: a pipe would block.
            Ok(at) if at.is_file() && File::open(&path).is_ok() => {
                self.links += u64::from(link);
                self.files.push(path);
            }
            _ => self.skipped += 1,
        }
    }
}

/// Stream the items of `path` to `each`.
pub fn read(
    path: &Path,
    fields: &Fields,
    each: impl FnMut(Item) -> Result<(), String>,
) -> Result<Source, String> {
    read_counting(path, fields, None, each)
}

/// As [`read`], also counting the files whose size and digest are `own`: the
/// audited set, found among what it is compared against.
pub fn read_counting(
    path: &Path,
    fields: &Fields,
    own: Option<(u64, &str)>,
    each: impl FnMut(Item) -> Result<(), String>,
) -> Result<Source, String> {
    let fail = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    let directory = std::fs::metadata(path).map_err(fail)?.is_dir();
    let walked = if directory {
        Walked::walk(path)?
    } else {
        Walked {
            files: vec![path.to_path_buf()],
            ..Walked::default()
        }
    };
    let mut hasher = Sha256::new();
    let (mut bytes, mut same) = (0u64, 0u64);
    let mut rows = Rows {
        fields,
        each,
        rows: 0,
        invalid: 0,
        objects: 0,
        columns: Columns::default(),
    };
    let many = walked.files.len() > 1;
    for file in &walked.files {
        let relative = file.strip_prefix(path).unwrap_or(file).to_string_lossy();
        // The same directory digest as `hanzo data`: name, NUL, bytes.
        if many {
            hasher.update(relative.as_bytes());
            hasher.update(b"\0");
        }
        if let Some((length, digest)) = own {
            let size = std::fs::metadata(file).map_err(fail)?.len();
            if size == length && file_digest(file)? == digest {
                same += 1;
            }
        }
        let extension = file
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let prefix = if directory {
            format!("{relative}:")
        } else {
            "line:".into()
        };
        let mut lines_of = matches!(extension.as_str(), "jsonl" | "ndjson");
        if !lines_of {
            let (row, array) = first_line(file)?;
            // A file given alone is JSON Lines unless it is an array.
            lines_of = row || (!directory && extension != "json" && !array);
        }
        if lines_of {
            bytes += lines(file, &mut hasher, |number, line| {
                rows.line(line, number, &prefix)
            })?;
        } else {
            let mut buf = Vec::new();
            File::open(file)
                .and_then(|f| f.take(MAX_LINE as u64 + 1).read_to_end(&mut buf))
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            if buf.len() > MAX_LINE {
                return Err(over(file, format_args!("the file")));
            }
            hasher.update(&buf);
            bytes += buf.len() as u64;
            rows.whole(&buf, &prefix, extension == "json", !directory)?;
        }
    }
    Ok(Source {
        sha256: hex(&hasher.finalize()),
        bytes,
        rows: rows.rows,
        invalid: rows.invalid,
        skipped: walked.skipped,
        skipped_hidden: walked.hidden,
        links_followed: walked.links,
        same_as_dataset: same,
        columns: rows.columns,
        objects: rows.objects,
        directory,
    })
}

/// Short strings stored end to end, addressed by ordinal.
#[derive(Default)]
pub struct Names {
    text: String,
    ends: Vec<usize>,
}

impl Names {
    pub fn push(&mut self, name: &str) {
        self.text.push_str(&short(name, 128));
        self.ends.push(self.text.len());
    }

    pub fn get(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.text[start..self.ends[i]]
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
}
