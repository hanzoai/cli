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
                if matches!(name, "agent_model" | "agent_harness") {
                    ensure!(
                        v.split(',').any(|s| !s.trim().is_empty()),
                        "empty {name} filter"
                    );
                }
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
                "agent_model" | "agent_harness" => ensure!(
                    matches_agent(row, name, expected),
                    "Research ignored the {name} filter"
                ),
                "id" | "study" | "candidate" | "mcp_client" | "experiment_group" => ensure!(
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

// Research's runFilter.keeps compares each requested agent field independently
// against normalized attribution. Keep the original row and query intact.
fn clean(s: &str) -> &str {
    match s.trim().to_ascii_lowercase().as_str() {
        "" | "unknown" | "unattributed" | "none" | "n/a" | "null" | "default" | "-" => "",
        _ => s.trim(),
    }
}

// Mirrors the closed alias sets in apps/research/scientist.go. Punctuation in
// an unrecognized model name is significant.
fn model(raw: &str) -> String {
    let s = clean(raw);
    if s.len() > 96
        || s.starts_with('-')
        || s.contains(" -")
        || s.contains(|c| "\t\r\n;|&$<>\"'\x60".contains(c))
    {
        return String::new();
    }
    let lower = s.to_lowercase();
    let s = lower
        .strip_prefix("family:")
        .filter(|v| !v.is_empty())
        .map(clean)
        .unwrap_or(&lower);
    let key = s
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let tail = key
        .strip_prefix("gemini-4-")
        .or_else(|| key.strip_prefix("gemini-"))
        .unwrap_or(&key);
    if matches!(
        tail.split_once('-'),
        Some(
            (
                "neon" | "helium" | "hydrogen",
                "high" | "xhigh" | "medium" | "low"
            ) | ("carbon", "high" | "medium" | "low")
        )
    ) {
        return format!("gemini-{tail}");
    }
    if let Some((prefix, minor)) = s.split_once('.') {
        if let Some((family, major)) = prefix.rsplit_once('-') {
            if matches!(family, "claude-opus" | "claude-sonnet" | "claude-haiku")
                && !major.is_empty()
                && major.bytes().all(|b| b.is_ascii_digit())
                && minor.starts_with(|c: char| c.is_ascii_digit())
            {
                return format!("{prefix}-{minor}");
            }
        }
    }
    s.to_owned()
}

fn known_harness(s: &str) -> Option<&str> {
    Some(match s {
        "antigravity" | "google-antigravity" | "google_antigravity" | "antigravity-cli" | "agy" => {
            "antigravity"
        }
        "codex" | "codex-cli" | "codex_cli" | "openai-codex" => "codex",
        "claude-code" | "claude_code" | "claudecode" | "claude-cli" => "claude-code",
        "hanzo-dev" | "hanzo_dev" | "hanzo-code" | "hanzo_code" | "hanzodev" => "hanzo-dev",
        "gemini-cli" | "gemini_cli" => "gemini-cli",
        "cursor" | "aider" | "opencode" | "windsurf" | "gen" | "eval" | "hanzod" | "cli" => s,
        _ => return None,
    })
}

fn harness(raw: &str) -> String {
    let s = clean(raw);
    if s.len() > 48
        || s.starts_with('-')
        || s.contains(|c| " \t\r\n;|&$=/\\<>\"'\x60{}[]()".contains(c))
    {
        return "cli".into();
    }
    let lower = s.to_lowercase();
    let base = lower
        .split_once('@')
        .map(|(v, _)| v)
        .filter(|v| !v.is_empty())
        .unwrap_or(&lower);
    known_harness(base).unwrap_or(base).to_owned()
}

fn first<'a>(values: impl IntoIterator<Item = &'a str>) -> &'a str {
    values
        .into_iter()
        .map(clean)
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

// Older records can carry a scientist envelope or a recognized harness label
// in by. An arbitrary submitter name supplies no model or harness.
fn legacy_agent(by: &str) -> (String, String, String) {
    let raw = by.trim();
    if raw.starts_with('{') {
        let Ok(doc) = serde_json::from_str::<Value>(raw) else {
            return Default::default();
        };
        let field = |key: &str| doc[key].as_str().unwrap_or_default();
        let rev = field("model_revision");
        return (
            first([field("model"), field("agent_model"), rev]).into(),
            first([field("harness"), field("agent_harness"), field("agent_id")]).into(),
            rev.into(),
        );
    }
    if raw.contains(|c| " \t\r\n[]{}\"'".contains(c)) {
        return Default::default();
    }
    let lower = raw.to_lowercase();
    let (m, h) = if let Some((base, _)) = lower.split_once('@') {
        ("", known_harness(base))
    } else if let Some((left, right)) = lower.split_once('/').filter(|(_, r)| !r.contains('/')) {
        if let Some(h) = known_harness(left) {
            (right, Some(h))
        } else {
            (left, known_harness(right))
        }
    } else {
        ("", known_harness(&lower))
    };
    h.map(|h| (m.into(), h.into(), String::new()))
        .unwrap_or_default()
}

fn matches_agent(row: &Value, name: &str, expected: &str) -> bool {
    let want_model = name == "agent_model";
    let explicit = match &row[name] {
        Value::String(value) => value.as_str(),
        Value::Null => "",
        _ => return false,
    };
    let sci = &row["scientist"];
    let field = |key: &str| sci[key].as_str().unwrap_or_default();
    let (old_model, old_harness, old_revision) =
        legacy_agent(row["by"].as_str().unwrap_or_default());
    let mut m = model(first([
        if want_model { explicit } else { "" },
        field("model"),
        &old_model,
    ]));
    if m.is_empty() {
        m = model(first([field("model_revision"), &old_revision]));
    }
    let mut h = harness(first([
        if want_model { "" } else { explicit },
        field("harness"),
        &old_harness,
    ]));
    if h.is_empty() {
        if let Some(alias) = known_harness(&m).filter(|s| !matches!(*s, "gen" | "eval")) {
            h = alias.into();
            m.clear();
        }
    } else if m == h || known_harness(&m) == Some(h.as_str()) {
        m.clear();
    }
    let got = if want_model { m } else { h };
    expected.split(',').map(str::trim).any(|item| {
        if got.is_empty() {
            item.eq_ignore_ascii_case("unattributed")
        } else {
            got == if want_model {
                model(item)
            } else {
                harness(item)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::RunListArgs;
    use super::{matches_agent, validate_page};
    use serde_json::json;

    #[test]
    fn research_runs_match_normalized_filter_sets_and_exact_scope() {
        // Attribution cases from apps/research/scientist_test.go's runs query.
        let page = json!({"total":2,"data":[
            {"id":"c-gpt-1","project":"science","study":"norm-study","agent_model":"family:gpt-6","agent_harness":"codex-cli"},
            {"id":"c-gpt-2","project":"science","study":"norm-study","agent_model":"gpt-6","agent_harness":"codex"}
        ]});
        let mut args = RunListArgs {
            agent_model: Some("family:gpt-6".into()),
            agent_harness: Some("codex-cli".into()),
            project: Some("science".into()),
            study: Some("norm-study".into()),
            ..Default::default()
        };
        validate_page(&page, &args.page_query().unwrap()).unwrap();
        args.agent_model = Some("neon-high, GPT-6".into());
        args.agent_harness = Some("agy, openai-codex".into());
        let wrapped = json!({"upstream":page});
        validate_page(&wrapped, &args.page_query().unwrap()).unwrap();
        for (key, value) in [
            ("agent_model", "neon-high"),
            ("agent_harness", "agy"),
            ("project", "Science"),
            ("study", "Norm-Study"),
            ("id", "c-gpt-1"),
        ] {
            assert!(validate_page(&wrapped, &[(key.into(), value.into())]).is_err());
        }
        args.agent_model = Some(", ,".into());
        assert!(args.page_query().is_err());
    }

    #[test]
    fn nested_attribution_respects_aliases_and_unknowns() {
        let row = json!({"scientist":{"model":"gemini-4-neon-high","harness":"agy"}});
        assert!(matches_agent(&row, "agent_model", "Gemini Neon (High)"));
        assert!(matches_agent(&row, "agent_harness", "Google-Antigravity@1"));
        let claude = json!({"agent_model":"claude-opus-5-5","agent_harness":"claude-code"});
        assert!(matches_agent(&claude, "agent_model", "claude-opus-5.5"));
        assert!(matches_agent(&claude, "agent_harness", "claude_code"));
        let bogus = json!({"agent_model":"antigravity","agent_harness":"antigravity"});
        assert!(matches_agent(&bogus, "agent_model", "unattributed"));
        assert!(!matches_agent(&bogus, "agent_model", "unknown"));
        assert!(!matches_agent(&bogus, "agent_model", "antigravity"));
        assert!(!matches_agent(
            &json!({"agent_model":"zen-7"}),
            "agent_model",
            "zen_7"
        ));
    }

    #[test]
    fn historical_envelope_only_supplies_missing_attribution() {
        // apps/research/correlate_test.go, partial explicit model.
        let row = json!({"agent_model":"zen7","agent_harness":"unknown",
            "by":r#"{"schema":"scientist/v1","agent_id":"hanzo-dev","model":"ignored","harness":"hanzo_dev"}"#});
        assert!(matches_agent(&row, "agent_model", "zen7"));
        assert!(matches_agent(&row, "agent_harness", "hanzo-dev"));
        assert!(!matches_agent(&row, "agent_model", "ignored"));
        assert!(!matches_agent(
            &json!({"by":"zen7", "system":"zen7"}),
            "agent_model",
            "zen7"
        ));
    }
}
