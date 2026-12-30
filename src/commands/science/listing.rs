//! Consume one complete Research listing. Science wraps it under upstream.
//! The canonical identity is (project, id). A cursor is opaque and belongs to
//! exactly one query. No partial result can reach the report or review code.

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Listing {
    rows: Vec<Value>,
    total: Option<u64>,
    wrapped: Option<bool>,
    census: Option<Value>,
    seen: HashSet<String>,
    keys: HashSet<(String, String)>,
}

pub(super) fn identity<'a>(row: &'a Value, field: &str) -> Result<&'a str> {
    row.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.trim() == *s && !s.contains(char::is_control))
        .with_context(|| format!("missing or invalid Research run {field}"))
}

pub(super) fn continuation(page: &Value) -> Result<&str> {
    let next = match page.get("next") {
        None => "",
        Some(Value::String(v)) if v.trim() == v && !v.contains(char::is_control) => v,
        _ => bail!("invalid continuation in Research listing"),
    };
    ensure!(
        page.get("more")
            .is_none_or(|m| m.as_bool() == Some(!next.is_empty())),
        "inconsistent Research continuation"
    );
    Ok(next)
}

impl Listing {
    pub(super) fn accept(
        &mut self,
        mut envelope: Value,
        study: Option<&str>,
        id: Option<&str>,
    ) -> Result<Option<String>> {
        let wrapped = envelope.get("upstream").is_some();
        ensure!(
            self.wrapped.get_or_insert(wrapped) == &wrapped,
            "Research listing changed source during pagination"
        );
        if wrapped {
            ensure!(envelope.get("data").is_none(), "ambiguous Research listing");
            envelope = envelope["upstream"].take();
        }
        let total = envelope["total"]
            .as_u64()
            .context("missing Research total")?;
        ensure!(
            self.total.get_or_insert(total) == &total,
            "Research total changed"
        );
        ensure!(
            self.census
                .get_or_insert_with(|| envelope["completion"].clone())
                == &envelope["completion"],
            "Research completion counts changed"
        );
        let data = match envelope
            .get_mut("data")
            .context("missing Research data")?
            .take()
        {
            Value::Array(rows) => rows,
            // Legacy Research encodes an empty slice explicitly as null.
            Value::Null if total == 0 => Vec::new(),
            _ => bail!("invalid Research data"),
        };
        ensure!(
            data.len() <= 200 && (total == 0 || !data.is_empty()),
            "invalid Research page length"
        );
        for mut row in data {
            // Science normalizes the old empty project to the default tenant project.
            if wrapped && row["project"].as_str() == Some("") {
                row["project"] = Value::from("default");
            }
            let project = identity(&row, "project")?;
            let run = identity(&row, "id")?;
            if let Some(study) = study {
                ensure!(identity(&row, "study")? == study, "Research study mismatch");
            }
            if let Some(id) = id {
                ensure!(run == id, "Research run ID mismatch");
            }
            ensure!(
                self.keys.insert((project.to_owned(), run.to_owned())),
                "repeated project/run key in Research listing"
            );
            self.rows.push(row);
        }
        let cursor = continuation(&envelope)?;
        let more = !cursor.is_empty();
        if more {
            ensure!(
                (self.rows.len() as u64) < total,
                "unexpected Research continuation"
            );
            ensure!(
                self.seen.insert(cursor.to_owned()),
                "repeated Research cursor"
            );
            return Ok(Some(cursor.to_owned()));
        }
        ensure!(
            self.rows.len() as u64 == total,
            "incomplete Research listing"
        );
        Ok(None)
    }

    /// CLI comparison and review use unqualified run and candidate IDs.
    /// They cannot safely combine measurements across projects.
    pub(super) fn single_project(self) -> Result<Vec<Value>> {
        ensure!(
            self.total == Some(self.rows.len() as u64),
            "incomplete Research listing"
        );
        if let Some(first) = self.rows.first() {
            ensure!(
                self.rows.iter().all(|r| r["project"] == first["project"]),
                "Research results span multiple projects. Select one study in one project."
            );
        }
        Ok(self.rows)
    }
}

#[cfg(test)]
mod tests {
    use super::Listing;
    use serde_json::json;

    #[test]
    fn an_explicit_empty_result_is_distinct_from_missing_data() {
        for data in [json!(null), json!([])] {
            let mut listing = Listing::default();
            assert!(listing
                .accept(json!({"total":0,"data":data}), None, None)
                .unwrap()
                .is_none());
            assert!(listing.single_project().unwrap().is_empty());
        }
        for reply in [
            json!({"total":0}),
            json!({"total":1,"data":null}),
            json!({"total":0,"data":null,"next":"next"}),
            json!({"data":[]}),
            json!({"total":1,"data":[]}),
        ] {
            assert!(Listing::default().accept(reply, None, None).is_err());
        }
    }
}
