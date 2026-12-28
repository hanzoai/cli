//! Identity for evidence read from the Research ledger. The model that
//! investigated a task and the system that was evaluated can be different.
use super::investigator;
use serde_json::Value;

pub(crate) fn active(run: &Value) -> bool {
    !matches!(run.get("canonical"), Some(v) if v != true)
        && run.get("retracted").is_none_or(|v| v == false)
        && ![
            "revision",
            "status",
            "state",
            "visibility",
            "qualification_tier",
        ]
        .iter()
        .any(|k| {
            run[*k]
                .as_str()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("retracted"))
        })
}

fn field<'a>(r: &'a Value, key: &str) -> Option<&'a str> {
    r.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

// The same bounded identifiers are used on both sides of a research report.
// The caller chooses the role, never a value recovered from another field.
pub(crate) fn label(value: &str) -> Option<String> {
    investigator::subject(Some(value))
}

// Fleet accepts colon-delimited agent IDs up to 128 bytes. Keep the
// disclosure checks on both sides of each separator.
pub(crate) fn zoo_agent_id(value: &str) -> bool {
    investigator::label(value, "zoo_agent").as_deref() == Some(value)
}

// Reader is the answering model in apps/research.Run. A system alone could
// name a harness, engine or router. An evolution candidate is a separate ID.
pub(crate) fn model(run: &Value) -> Option<String> {
    let mut name: Option<String> = None;
    for record in [run, &run["provenance"]] {
        for key in ["reader", "target_model", "model", "model_id"] {
            let Some(raw) = field(record, key) else {
                continue;
            };
            let value = label(raw)?;
            if name.as_ref().is_some_and(|n| n != &value) {
                return None;
            }
            name = Some(value);
        }
    }
    name
}

pub(crate) fn checkpoint(run: &Value) -> Option<&str> {
    digest(run, ["checkpoint_sha256", "model_sha256"])
}

pub(crate) fn dataset(run: &Value) -> Option<&str> {
    digest(run, ["dataset_digest", "dataset_sha256"])
}

fn digest<'a>(run: &'a Value, keys: [&str; 2]) -> Option<&'a str> {
    let mut sha = None;
    for record in [run, &run["provenance"]] {
        for key in keys {
            let Some(value) = field(record, key) else {
                continue;
            };
            let hex = value.strip_prefix("sha256:").unwrap_or(value);
            if hex.len() != 64
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || hex.bytes().all(|b| b == b'0')
                || sha.is_some_and(|s| s != hex)
            {
                return None;
            }
            sha = Some(hex);
        }
    }
    sha
}

pub(crate) fn same_cohort(a: &Value, b: &Value) -> bool {
    dataset(a).is_some()
        && dataset(a) == dataset(b)
        && [
            "project",
            "study",
            "split",
            "kind",
            "experiment_group",
            "prompt_digest",
            "max_tokens",
            "temperature",
        ]
        .iter()
        .all(|k| a[*k] == b[*k])
}

// A digest can select the evaluated candidate, but never names the model.
pub(crate) fn matches(run: &Value, selector: &str) -> bool {
    let query = selector.trim();
    let Some(name) = model(run) else { return false };
    if query == name {
        return true;
    }
    let Some(hex) = query.strip_prefix("sha256:") else {
        return false;
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let mut candidates = ["candidate", "candidate_id"]
        .into_iter()
        .filter_map(|k| field(run, k))
        .peekable();
    candidates.peek().is_some() && candidates.all(|id| id == query)
}

pub(crate) struct Selector {
    pub id: String,
    pub model_only: bool,
}

impl Selector {
    pub fn accepts(&self, row: &Value) -> bool {
        matches(row, &self.id)
            || (!self.model_only && (row["id"] == self.id || row["run_id"] == self.id))
    }
}

pub(crate) fn selector(
    positional: Option<String>,
    named: Option<String>,
    model: Option<String>,
) -> anyhow::Result<Selector> {
    let model_only = model.is_some();
    let mut ids = [positional, named, model].into_iter().flatten();
    let id = ids
        .next()
        .ok_or_else(|| anyhow::anyhow!("Both comparison arms are required"))?;
    let id = id.trim().to_owned();
    anyhow::ensure!(
        !id.is_empty() && ids.all(|v| v.trim() == id),
        "Empty or conflicting comparison identifiers"
    );
    Ok(Selector { id, model_only })
}

pub(crate) fn complete(run: &Value) -> bool {
    if !active(run) || !matches!(run["completion"].as_str(), Some("complete" | "completed")) {
        return false;
    }
    match (run.get("questions"), run.get("answered")) {
        (None, None) => true,
        (Some(n), Some(a)) => n.as_u64().is_some_and(|n| n > 0 && a.as_u64() == Some(n)),
        _ => false,
    }
}

// Eval's official, overall accuracy uses the full denominator. Never
// substitute one category, a latency, or a controller score for accuracy.
pub(crate) fn accuracy(r: &Value) -> Option<f64> {
    if !complete(r) || r["kind"] != "eval" || r["infra_errors"].as_u64() != Some(0) {
        return None;
    }
    let n = r["questions"].as_u64()?;
    let mut all = r["measures"]
        .as_array()?
        .iter()
        .filter(|m| m["category"] == "all" && m["metric"] == "accuracy");
    let m = all.next()?;
    if all.next().is_some() || n == 0 || m["n"].as_u64() != Some(n) || m["of"].as_u64() != Some(n) {
        return None;
    }
    m["value"].as_f64().filter(|v| (0.0..=1.0).contains(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn controller_run_id_and_generic_system_never_assign_a_model() {
        let mut r = json!({"id":"reader","run_id":"reader","candidate":"reader","system":"reader","agent_model":"reader"});
        assert!(!matches(&r, "reader"));
        r["reader"] = json!("org/answer");
        assert!(matches(&r, "org/answer"));
        assert!(!matches(&r, "reader"));
        r["provenance"] = json!({"target_model":"other"});
        assert!(model(&r).is_none());
        r["provenance"] = Value::Null;
        r["reader"] = json!("none");
        assert!(model(&r).is_none());
    }
    #[test]
    fn science_revision_and_completion_are_authoritative() {
        let mut r = json!({"canonical":true,"reader":"target","completion":"complete","questions":1,"answered":1});
        assert!(complete(&r));
        r["answered"] = json!(2);
        assert!(!complete(&r));
        r["revision"] = json!("retracted");
        assert!(!active(&r));
    }
    #[test]
    fn exact_accuracy_refuses_other_slices_and_incompatible_counts() {
        let mut r = json!({"canonical":true,"kind":"eval","completion":"complete","questions":1,"answered":1,
            "infra_errors":0,"measures":[{"category":"all","metric":"accuracy","value":1.0,"n":1,"of":1}]});
        assert_eq!(accuracy(&r), Some(1.0));
        r["measures"][0]["category"] = json!("train");
        assert!(accuracy(&r).is_none());
        r["measures"][0]["category"] = json!("all");
        r["measures"][0]["of"] = json!(2);
        assert!(accuracy(&r).is_none());
    }
}
