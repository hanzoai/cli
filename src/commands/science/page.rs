//! Check the exact filters, scope and continuation of a single Research page.
use super::listing::{continuation, identity};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

impl super::RunListArgs {
    pub(super) fn page_query(&self) -> Result<Vec<(String, String)>> {
        let mut query = Vec::new();
        if let Some(limit) = self.limit {
            ensure!(
                (1..=200).contains(&limit),
                "Research page size must be 1 through 200"
            );
        }
        if let Some(id) = &self.id {
            ensure!(!id.contains(','), "use a single exact run ID");
        }
        for (name, value) in [
            ("project", &self.project),
            ("study", &self.study),
            ("benchmark", &self.benchmark),
            ("candidate", &self.candidate),
            ("agent_model", &self.agent_model),
            ("agent_harness", &self.agent_harness),
            ("mcp_client", &self.mcp_client),
            ("experiment_group", &self.experiment_group),
            ("cursor", &self.cursor),
            ("id", &self.id),
            ("kind", &self.kind),
        ] {
            if let Some(v) = value {
                ensure!(
                    !v.is_empty() && v.trim() == v && !v.contains(char::is_control),
                    "invalid {name}"
                );
                query.push((name.to_owned(), v.clone()));
            }
        }
        if let Some(limit) = self.limit {
            query.push(("limit".into(), limit.to_string()));
        }
        Ok(query)
    }
}

// Mirror Science evidenceKind when a confined account reads Research directly.
pub(super) fn ledger_query(query: &[(String, String)]) -> Vec<(String, String)> {
    let mut ledger = query.to_vec();
    for (key, value) in &mut ledger {
        if key == "kind" {
            match value.as_str() {
                "train" => *value = "training".into(),
                "bench" => *value = "eval".into(),
                _ => {}
            }
        }
    }
    ledger
}

// Validate the displayed page independently of the whole-list reader. A caller
// resuming with an opaque cursor cannot infer the offset from total.
pub(super) fn validate_page(response: &Value, filters: &[(String, String)]) -> Result<()> {
    let page = if let Some(upstream) = response.get("upstream") {
        ensure!(response.get("data").is_none(), "ambiguous Research page");
        upstream
    } else {
        response
    };
    let total = page["total"].as_u64().context("missing Research total")?;
    let next = continuation(page)?;
    let rows: &[Value] = match page.get("data") {
        Some(Value::Null) if total == 0 && next.is_empty() => &[],
        Some(Value::Array(data)) => data,
        _ => bail!("missing or invalid Research data"),
    };
    let query = |name: &str| {
        filters
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let requested = query("limit")
        .map(str::parse::<usize>)
        .transpose()?
        .unwrap_or(200);
    ensure!(
        rows.len() <= requested && rows.len() as u64 <= total,
        "invalid Research page size"
    );
    if !next.is_empty() {
        ensure!(
            !rows.is_empty() && (rows.len() as u64) < total && query("cursor") != Some(next),
            "invalid Research cursor progress"
        );
    } else if query("cursor").is_none() {
        ensure!(
            rows.len() as u64 == total,
            "incomplete Research listing without continuation"
        );
    }
    let mut project = None;
    let mut seen = HashSet::new();
    for row in rows {
        let scope = if response.get("upstream").is_some() && row["project"].as_str() == Some("") {
            "default"
        } else {
            identity(row, "project")?
        };
        ensure!(
            query("project").is_none_or(|p| p == scope)
                && *project.get_or_insert(scope) == scope
                && seen.insert(identity(row, "id")?),
            "unexpected project or duplicated run ID"
        );
        for (name, expected) in filters {
            match name.as_str() {
                "benchmark" => ensure!(
                    expected
                        .split(',')
                        .map(str::trim)
                        .any(|b| !b.is_empty() && row["benchmark"].as_str() == Some(b)),
                    "Research ignored the benchmark filter"
                ),
                "id" | "study" | "candidate" | "agent_model" | "agent_harness" | "mcp_client"
                | "experiment_group" => ensure!(
                    row.get(name).and_then(Value::as_str) == Some(expected.as_str()),
                    "Research ignored the {name} filter"
                ),
                "kind" => ensure!(
                    identity(row, "kind")?.eq_ignore_ascii_case(expected),
                    "Research ignored the kind filter"
                ),
                _ => {}
            }
        }
    }
    Ok(())
}
