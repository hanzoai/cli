//! Canonical Science Ledger reads. The composed Science dashboard is a
//! snapshot and cannot honor run filters or issue continuation cursors.
use super::{encode_query, Method, RunListArgs, Seam};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

const PAGE_SIZE: usize = 200;
const MAX_ROWS: usize = 10_000;

pub(super) fn parse_limit(raw: &str) -> Result<usize, String> {
    raw.parse()
        .ok()
        .filter(|n| (1..=MAX_ROWS).contains(n))
        .ok_or_else(|| format!("run limit must be 1–{MAX_ROWS}"))
}

fn filters(opts: &RunListArgs) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (field, value) in [
        ("project", &opts.project),
        ("id", &opts.id),
        ("key", &opts.key),
        ("benchmark", &opts.benchmark),
        ("system", &opts.system),
        ("study", &opts.study),
        ("candidate", &opts.candidate),
        ("agent_model", &opts.agent_model),
        ("agent_harness", &opts.agent_harness),
        ("mcp_client", &opts.mcp_client),
        ("experiment_group", &opts.experiment_group),
        ("completion", &opts.completion),
        ("since", &opts.since),
        ("until", &opts.until),
        ("category", &opts.category),
        ("metric", &opts.metric),
    ] {
        if let Some(v) = value {
            ensure!(!v.trim().is_empty(), "{field} must not be empty");
            out.push((field.to_owned(), v.trim().to_owned()));
        }
    }
    if opts.view.as_deref() == Some("summary") {
        out.push(("view".to_owned(), "summary".to_owned()));
    }
    Ok(out)
}

// A recorded system is a target. No claim about a live worker or controller
// can be derived from it. Omit free text, actor identity and nested metadata.
fn attribution(run: &mut Value) {
    if let Some(row) = run.as_object_mut() {
        row.retain(|key, value| {
            matches!(
                key.as_str(),
                "id" | "project"
                    | "study"
                    | "benchmark"
                    | "system"
                    | "version"
                    | "kind"
                    | "agent_model"
                    | "agent_harness"
                    | "mcp_client"
                    | "experiment_group"
                    | "when"
                    | "ended"
                    | "completion"
                    | "checkpoint_sha256"
                    | "receipt_sha256"
            ) && value.as_str().is_some_and(|s| !s.is_empty())
        });
    }
}

pub(super) async fn list(seam: &Seam, opts: &RunListArgs) -> Result<Value> {
    let limit = opts.limit.unwrap_or(100);
    ensure!((1..=MAX_ROWS).contains(&limit), "invalid run limit");
    let filter = filters(opts)?;
    let mut cursor = opts.cursor.clone();
    let mut cursors = HashSet::new();
    let mut ids = HashSet::new();
    let mut total = None;
    let mut rows = Vec::new();
    // Bind memory and requests even if the server repeatedly returns short pages.
    for _ in 0..MAX_ROWS.div_ceil(PAGE_SIZE) {
        let size = PAGE_SIZE.min(limit - rows.len());
        let mut query = filter.clone();
        query.push(("limit".to_owned(), size.to_string()));
        if let Some(c) = &cursor {
            ensure!(
                !c.trim().is_empty() && cursors.insert(c.clone()),
                "invalid or repeated Science cursor"
            );
            query.push(("cursor".to_owned(), c.clone()));
        }
        let mut page = seam
            .send_json(
                Method::GET,
                "/v1/research/runs",
                &encode_query(&query),
                None,
                "list Science runs",
            )
            .await?;
        let matched = page["total"]
            .as_u64()
            .context("Science response missing run total")?;
        ensure!(
            *total.get_or_insert(matched) == matched,
            "Science listing changed while paging. Retry the query."
        );
        cursor = page
            .get("next")
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.trim().is_empty() && !cursors.contains(*s))
                    .map(str::to_owned)
                    .context("invalid or repeated Science cursor")
            })
            .transpose()?;
        let data = page["data"]
            .as_array_mut()
            .context("Science response missing run data")?;
        ensure!(
            data.len() <= size && !(data.is_empty() && cursor.is_some()),
            "invalid Science page size"
        );
        for mut run in data.drain(..) {
            let project = run["project"].as_str().unwrap_or_default();
            let id = run["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Science response missing run ID")?;
            ensure!(
                ids.insert((project.to_owned(), id.to_owned())),
                "duplicate run while paging Science"
            );
            if opts.view.as_deref() == Some("attribution") {
                attribution(&mut run);
            }
            rows.push(run);
        }
        ensure!(
            rows.len() as u64 <= matched,
            "Science run total is inconsistent"
        );
        if cursor.is_none() || rows.len() == limit {
            ensure!(
                cursor.is_some() || opts.cursor.is_some() || rows.len() as u64 == matched,
                "incomplete Science listing. Missing continuation cursor."
            );
            if opts.view.as_deref() == Some("attribution") {
                let mut result = json!({"data":rows,"total":matched});
                if let Some(next) = cursor {
                    result["next"] = Value::String(next);
                }
                return Ok(result);
            }
            page["data"] = Value::Array(rows);
            return Ok(page);
        }
    }
    anyhow::bail!("Science page cap reached. Narrow the project or time range.")
}

pub(crate) async fn all_for_study(seam: &Seam, study: Option<&str>) -> Result<Vec<Value>> {
    let opts = RunListArgs {
        study: study
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        limit: Some(MAX_ROWS),
        ..Default::default()
    };
    let mut page = list(seam, &opts).await?;
    ensure!(
        page.get("next").is_none(),
        "More than {MAX_ROWS} runs. Narrow the study before computing aggregates."
    );
    Ok(std::mem::take(
        page["data"].as_array_mut().context("missing run data")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Args, Command, FromArgMatches};

    #[test]
    fn attribution_keeps_controller_filters_distinct_from_target() {
        let command = RunListArgs::augment_args(Command::new("runs"));
        let matches = command
            .try_get_matches_from([
                "runs",
                "--system",
                "dgx",
                "--agent-model",
                "zen7",
                "--agent-harness",
                "hanzo-agent",
                "--mcp-client",
                "codex",
                "--since",
                "2026-12-27T00:00:00Z",
                "--limit",
                "1",
                "--view",
                "attribution",
            ])
            .unwrap();
        let args = RunListArgs::from_arg_matches(&matches).unwrap();
        let query = filters(&args).unwrap();
        assert_eq!(args.limit, Some(1));
        for (name, value) in [
            ("system", "dgx"),
            ("agent_model", "zen7"),
            ("agent_harness", "hanzo-agent"),
            ("mcp_client", "codex"),
            ("since", "2026-12-27T00:00:00Z"),
        ] {
            assert!(query.contains(&(name.into(), value.into())));
        }
        assert!(!query.iter().any(|(name, _)| name == "view"));
    }

    #[test]
    fn bounded_run_count_allows_multiple_server_pages() {
        assert!(parse_limit("0").is_err());
        assert!(parse_limit("10001").is_err());
        assert_eq!(parse_limit("201").unwrap(), 201);
        assert_eq!(parse_limit("10000").unwrap(), 10000);
    }
}
