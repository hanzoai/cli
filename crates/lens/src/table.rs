//! Delimited text as an aligned table.

use crate::doc::{Page, Text};
use crate::error::{Error, Result};
use crate::limit;
use crate::plain::cut;
use crate::text::{self, Line, BOLD, DIM};
use ratatui::style::Style;

pub fn open(body: &str, delimiter: u8) -> Result<Vec<Page>> {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(body.as_bytes());
    let mut rows = Vec::new();
    let mut more = false;
    for record in reader.records() {
        let record = record.map_err(|e| Error::Corrupt(e.to_string()))?;
        if rows.len() >= limit::ROWS {
            more = true;
            break;
        }
        rows.push(
            record
                .iter()
                .take(limit::COLS)
                .map(str::to_string)
                .collect(),
        );
    }
    Ok(vec![Page::Text(Text {
        lines: grid(rows, more),
        wrap: false,
    })])
}

/// Rows of cells as lines: the first row bold above a rule, columns padded to
/// the widest cell, long cells cut.
pub fn grid(rows: Vec<Vec<String>>, more: bool) -> Vec<Line> {
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|r| {
            r.iter()
                .map(|c| cut(&text::clean(c).replace('\n', " "), limit::CELL).to_string())
                .collect()
        })
        .collect();
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; columns];
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().map(text::width).sum());
        }
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    for (n, row) in rows.iter().enumerate() {
        let mut line = Line::default();
        for (i, w) in widths.iter().enumerate() {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            let pad = w - cell.chars().map(text::width).sum::<usize>();
            if i > 0 {
                line.push(" │ ", DIM);
            }
            line.push(
                format!("{cell}{}", " ".repeat(pad)),
                if n == 0 { BOLD } else { Style::default() },
            );
        }
        lines.push(line);
        if n == 0 && rows.len() > 1 {
            let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
            lines.push(Line::styled(rule.join("─┼─"), DIM));
        }
    }
    if more {
        lines.push(Line::styled("… more rows not shown", DIM));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_columns_and_marks_the_header() {
        let Page::Text(t) = &open("name,qty\nwidget,3\nbolt,12\n", b',').unwrap()[0] else {
            panic!()
        };
        let rows: Vec<String> = t.lines.iter().map(Line::text).collect();
        assert_eq!(
            rows,
            [
                "name   │ qty",
                "───────┼────",
                "widget │ 3  ",
                "bolt   │ 12 "
            ]
        );
        assert_eq!(t.lines[0].spans[0].style, BOLD);
    }

    #[test]
    fn quoted_newlines_and_escapes_stay_in_the_cell() {
        let Page::Text(t) = &open("a,b\n\"x\ny\",\"\x1b[31mred\"\n", b',').unwrap()[0] else {
            panic!()
        };
        assert_eq!(t.lines[2].text(), "x y │ red");
    }
}
