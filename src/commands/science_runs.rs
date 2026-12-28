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
    let subject = super::target::model(run);
    if let Some(row) = run.as_object_mut() {
        // Cloud's graded runs record the answerer in all three fields.
        // That duplication supplies no evidence about the investigator.
        if row.get("kind").and_then(Value::as_str) == Some("eval")
            && row.get("agent_harness").and_then(Value::as_str) == Some("eval")
            && row.get("reader") == row.get("system")
            && row.get("reader") == row.get("agent_model")
        {
            row.remove("agent_model");
        }
        row.remove("reader");
        if let Some(model) = subject {
            row.insert("reader".into(), Value::String(model));
        }
        row.retain(|key, value| {
            matches!(
                key.as_str(),
                "id" | "project"
                    | "study"
                    | "benchmark"
                    | "system"
                    | "reader"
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

// Older Ledger builds serialize a nil slice on an empty first page.
// Missing data or a null page in a cursor chain is still incomplete.
fn run_rows(page: &mut Value, first: bool) -> Result<&mut Vec<Value>> {
    if first
        && page["total"].as_u64() == Some(0)
        && !partial(page, true)
        && page.get("data") == Some(&Value::Null)
    {
        page["data"] = Value::Array(Vec::new());
    }
    page["data"]
        .as_array_mut()
        .context("Science response missing run data")
}

pub(crate) async fn list(seam: &Seam, opts: &RunListArgs) -> Result<Value> {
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
        ensure!(
            !partial(&page, false),
            "Partial Science data. Unsupported continuation or truncated results."
        );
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
        let data = run_rows(&mut page, cursors.is_empty())?;
        ensure!(
            data.len() <= size && !(data.is_empty() && cursor.is_some()),
            "invalid Science page size"
        );
        for mut run in data.drain(..) {
            let project = run["project"].as_str().unwrap_or_default();
            ensure!(
                opts.project.as_deref().is_none_or(|p| p.trim() == project),
                "Science run returned from a different project"
            );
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
                "Partial Science data. Missing continuation cursor."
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
    anyhow::bail!("Partial Science data. Page cap reached. Narrow the project or time range.")
}

fn partial(page: &Value, include_next: bool) -> bool {
    (include_next && page.get("next").is_some())
        || ["next_cursor", "nextCursor", "next_page_token"]
            .iter()
            .any(|k| page.get(*k).is_some_and(|v| !v.is_null() && v != ""))
        || [
            "has_more",
            "hasMore",
            "truncated",
            "partial",
            "history_truncated",
        ]
        .iter()
        .any(|k| page.get(*k).is_some_and(|v| v != false))
}

// Never compute a comparison, range, or verdict from a bounded prefix.
pub(crate) fn ensure_complete(page: &Value) -> Result<()> {
    ensure!(
        !partial(page, true),
        "Partial Science data. Fetch all pages before comparing."
    );
    if let Some(upstream) = page.get("upstream").filter(|v| v.is_object()) {
        ensure_complete(upstream)?;
    }
    for key in ["data", "runs", "items"] {
        if page.get(key) == Some(&Value::Null) {
            ensure!(
                page["total"].as_u64() == Some(0),
                "Partial Science data. Null rows require an explicit zero count."
            );
        }
        if let (Some(rows), Some(total)) = (page[key].as_array(), page.get("total")) {
            ensure!(
                total.as_u64() == Some(rows.len() as u64),
                "Partial Science data. Row count does not match total."
            );
        }
    }
    Ok(())
}

pub(crate) async fn all_for_study(
    seam: &Seam,
    project: &str,
    study: Option<&str>,
    candidate: Option<&str>,
) -> Result<Vec<Value>> {
    let opts = RunListArgs {
        project: Some(project.trim().to_owned()),
        study: study.map(str::trim).map(str::to_owned),
        candidate: candidate.map(str::trim).map(str::to_owned),
        limit: Some(MAX_ROWS),
        ..Default::default()
    };
    let mut page = list(seam, &opts).await?;
    ensure_complete(&page)?;
    let rows = page["data"].as_array_mut().context("missing run data")?;
    for row in rows.iter() {
        ensure!(
            opts.study.as_deref().is_none_or(|s| row["study"] == s)
                && opts
                    .candidate
                    .as_deref()
                    .is_none_or(|c| row["candidate"] == c),
            "Science run scope mismatch"
        );
    }
    Ok(std::mem::take(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Args, Command, FromArgMatches};

    #[test]
    fn eval_answerer_is_not_an_investigator() {
        let mut run = json!({"kind":"eval","agent_harness":"eval","reader":"subject","system":"subject","agent_model":"subject"});
        attribution(&mut run);
        assert_eq!(run["reader"], "subject");
        assert!(run.get("agent_model").is_none());
    }

    #[test]
    fn nil_run_slice_only_describes_an_empty_first_page() {
        let observed = json!({"data":null,"total":0});
        assert!(run_rows(&mut observed.clone(), true).unwrap().is_empty());
        assert!(run_rows(&mut observed.clone(), false).is_err());
        for mut invalid in [
            json!({"total":0}),
            json!({"data":null}),
            json!({"data":null,"total":1}),
            json!({"data":null,"total":0,"next":"cursor"}),
            json!({"data":null,"total":0,"truncated":true}),
            json!({"data":false,"total":0}),
        ] {
            assert!(run_rows(&mut invalid, true).is_err());
        }
        assert!(ensure_complete(&json!({"data":null,"total":1})).is_err());
        assert!(ensure_complete(&observed).is_ok());
    }

    #[test]
    fn aggregates_reject_partial_pages() {
        for key in ["next", "next_cursor", "nextCursor", "next_page_token"] {
            assert!(ensure_complete(&json!({(key):"cursor"})).is_err());
        }
        for key in ["partial", "truncated", "has_more", "history_truncated"] {
            assert!(ensure_complete(&json!({(key):true})).is_err());
        }
        assert!(ensure_complete(&json!({"upstream":{"data":[],"next":"cursor"}})).is_err());
        assert!(ensure_complete(&json!({"data":[],"total":1})).is_err());
        assert!(ensure_complete(&json!({"data":[],"total":0})).is_ok());
    }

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
