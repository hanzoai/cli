//! Private Science declarations already joined by Zoo to one Tasks attempt.
//! They describe the controller at record time. Only Compute can attest a worker.
use super::{autonomy, field, show, time};
use crate::commands::science::target;
use serde_json::{json, Value};
use std::fmt::Write as _;

fn declaration(row: &Value, project: Option<&str>) -> Result<Value, &'static str> {
    let a = &row["attribution"];
    if a["conflict"] == true {
        return Err("conflict");
    }
    let cites = row["cites"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if cites.len() > 1 {
        return Err("ambiguous");
    }
    if a.is_null() && cites.is_empty() && row["run_id"].is_null() {
        return Err("unlinked");
    }
    let citation = cites
        .first()
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let source = match field(a, "source") {
        Some("run") if citation.is_some() && field(row, "run_id") == citation => "run",
        Some("experiment") if citation.is_some() && row["run_id"].is_null() => "experiment",
        _ => return Err("incomplete"),
    };
    // Compute currently scopes managed assignments to the default project.
    // Science omits its project field on legacy default-project records.
    let j = &row["job"];
    if project != Some("default")
        || a.get("project").is_some_and(|p| p != "default" && p != "")
        || a["provenance"] != "declared"
        || !target::active(a)
        || a.get("historical_import").is_some_and(|v| v != false)
        || a.get("conflict").is_some_and(|v| v != false)
        || a["state"] == "historical_import"
        || !a["attempt"].as_u64().is_some_and(|n| n > 0)
        || a["attempt"] != j["attempt"]
        || [
            ("namespace", "namespace"),
            ("workflow_id", "job_id"),
            ("execution_id", "run_id"),
        ]
        .iter()
        .any(|(k, job_key)| field(a, k).is_none() || a[*k] != j[*job_key])
    {
        return Err("incomplete");
    }
    let name = |key: &str| field(a, key).filter(|s| target::label(s).as_deref() == Some(*s));
    let id = |key: &str| name(key).filter(|s| !s.contains('/'));
    let model = name("agent_model");
    Ok(json!({
        "source":source, "provenance":"declared",
        "recorded_at":time(a, "recorded_at"), "received_at":time(a, "received_at"),
        "agent_id":id("agent_id"), "agent_host":id("agent_host").filter(|s| !s.contains('.')),
        "agent_model":model, "agent_model_revision":model.and_then(|_| name("agent_model_revision")),
        "agent_harness":id("agent_harness"), "autonomous":a["autonomous"].as_bool(),
        "target_model":name("model")
    }))
}

pub(super) fn attach(job: &mut Value, row: &Value, project: Option<&str>, ready: bool) {
    let result = if ready {
        declaration(row, project)
    } else {
        Err("unavailable")
    };
    job["ledger_status"] = json!(result.as_ref().err().copied().unwrap_or("matched"));
    job["ledger_attribution"] = result.unwrap_or(Value::Null);
    let run = job["ledger_attribution"]["source"] == "run";
    job["science_run_id"] = if run {
        row["run_id"].clone()
    } else {
        Value::Null
    };
    job["receipt_sha256"] = if run {
        row["receipt_sha256"].clone()
    } else {
        Value::Null
    };
}

pub(super) fn render(out: &mut String, job: &Value) {
    let a = &job["ledger_attribution"];
    if a.is_null() {
        let _ = writeln!(out, "  Ledger attribution {}", show(job, "ledger_status"));
        return;
    }
    let _ = writeln!(out,
        "  Ledger {} declaration   recorded {}   received {}   agent {}   host {}   harness {}   agent model {}   revision {}   autonomous {}   subject {}",
        show(a, "source"), show(a, "recorded_at"), show(a, "received_at"),
        show(a, "agent_id"), show(a, "agent_host"), show(a, "agent_harness"), show(a, "agent_model"),
        show(a, "agent_model_revision"), autonomy(&a["autonomous"]), show(a, "target_model"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::science_who::{render_report, Pages, WhoArgs};
    use chrono::Utc;

    fn registration() -> Value {
        json!({
            "kind":"job", "source":"compute", "status":"running",
            "job":{"namespace":"gpu","job_id":"task","run_id":"execution","attempt":1},
            "cites":["run"], "run_id":"run",
            "attribution":{
                "source":"run", "provenance":"declared", "state":"unverified_running",
                "project":"default", "namespace":"gpu", "workflow_id":"task",
                "execution_id":"execution", "attempt":1, "recorded_at":"2026-12-20T12:00:00Z",
                "agent_id":"investigator", "agent_host":"controller", "agent_model":"org/planner",
                "agent_model_revision":"r2", "agent_harness":"eval", "model":"candidate",
                "worker":"reported", "autonomous":false
            }
        })
    }

    #[test]
    fn ledger_controller_is_separate_from_signed_execution() {
        let now = Utc::now();
        let pages = Pages {
            workspace: Some(("org".into(), "default".into())),
            observed: now.to_rfc3339(),
            source: Some(json!({"queue":"ready","claims":"ready","research":"ready"})),
            rows: vec![registration()],
            ..Default::default()
        };
        let out = pages.report(&WhoArgs::default(), None, now).unwrap();
        assert_eq!(out["active_jobs"], json!([]));
        assert_eq!(out["scientists"], json!([]));
        let job = &out["pending_jobs"][0];
        assert_eq!(job["status"], "unknown");
        assert!(
            job["worker"].is_null() && job["agent_id"].is_null() && job["agent_model"].is_null()
        );
        assert_eq!(job["ledger_status"], "matched");
        assert_eq!(job["science_run_id"], "run");
        let a = &job["ledger_attribution"];
        assert_eq!(a["source"], "run");
        assert_eq!(a["provenance"], "declared");
        assert_eq!(a["agent_id"], "investigator");
        assert_eq!(a["agent_host"], "controller");
        assert_eq!(a["target_model"], "candidate");
        assert_eq!(a["agent_model"], "org/planner");
        assert_eq!(a["agent_model_revision"], "r2");
        assert_eq!(a["autonomous"], false);
        assert_eq!(a["recorded_at"], "2026-12-20T12:00:00Z");
        assert!(a["received_at"].is_null() && a.get("worker").is_none());
        let text = render_report(&out);
        assert!(text.contains("Ledger run declaration") && text.contains("autonomous no"));
        assert!(!text.contains("signed worker reported"));
    }

    #[test]
    fn ledger_experiment_preserves_unknown_fields() {
        let mut row = registration();
        row["cites"] = json!(["experiment"]);
        row["run_id"] = Value::Null;
        let a = &mut row["attribution"];
        a["source"] = json!("experiment");
        a["received_at"] = json!("2026-12-20T12:00:01Z");
        a["recorded_at"] = json!("unavailable");
        a["autonomous"] = Value::Null;
        a["agent_model"] = json!("file:///checkpoint");
        a["agent_host"] = json!("unavailable.invalid");
        a.as_object_mut().unwrap().remove("project");
        let mut job = json!({});
        attach(&mut job, &row, Some("default"), true);
        let a = &job["ledger_attribution"];
        assert_eq!(a["source"], "experiment");
        assert_eq!(a["received_at"], "2026-12-20T12:00:01Z");
        assert!(a["agent_host"].is_null() && a["autonomous"].is_null());
        assert!(a["recorded_at"].is_null() && a["agent_model"].is_null());
        assert!(a["agent_model_revision"].is_null() && job["science_run_id"].is_null());
    }

    #[test]
    fn ledger_link_requires_one_exact_scoped_attempt() {
        let row = registration();
        assert!(declaration(&row, None).is_err());
        assert!(declaration(&row, Some("other")).is_err());
        for (key, value) in [
            ("project", json!("other")),
            ("namespace", json!("gpu-jobs")),
            ("workflow_id", json!("another-task")),
            ("execution_id", json!("other")),
            ("attempt", json!(2)),
            ("attempt", Value::Null),
            ("state", json!("retracted")),
            ("historical_import", json!(true)),
            ("provenance", json!("unknown")),
        ] {
            let mut changed = row.clone();
            changed["attribution"][key] = value;
            assert!(declaration(&changed, Some("default")).is_err(), "{key}");
        }
        let mut job = json!({});
        attach(&mut job, &row, Some("default"), false);
        assert_eq!(job["ledger_status"], "unavailable");
        assert!(job["ledger_attribution"].is_null() && job["science_run_id"].is_null());
        for (entry, status) in [
            (json!({}), "unlinked"),
            (json!({"attribution":{"conflict":true}}), "conflict"),
            (json!({"cites":["one","two"]}), "ambiguous"),
            (
                json!({"cites":["other"],"run_id":"run","attribution":row["attribution"]}),
                "incomplete",
            ),
        ] {
            attach(&mut job, &entry, Some("default"), true);
            assert_eq!(job["ledger_status"], status);
            assert!(job["ledger_attribution"].is_null() && job["science_run_id"].is_null());
        }
    }
}
