//! A CI snapshot can contain useful previous runs even when the source failed.
//! Preserve the rows and the server's freshness evidence together.

use super::payload;
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use serde_json::{json, Value};

const FAULT: &str = "CI source unavailable";

pub(super) fn timestamp(value: &Value) -> Option<DateTime<FixedOffset>> {
    let stamp = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    // A zero Go time means the poller has not obtained a snapshot.
    (stamp != Utc.with_ymd_and_hms(1, 1, 1, 0, 0, 0).single()?).then_some(stamp)
}

// Factory assigns IDs when jobs are submitted. A delayed start does not
// reorder the queue, and a pending job can still have a zero timestamp.
pub(super) fn stamp(run: &Value) -> (i64, Option<DateTime<FixedOffset>>) {
    (
        run["id"].as_i64().unwrap_or_default(),
        timestamp(&run["startedAt"]),
    )
}

// Retain the CLI's existing JSON summary using the same validated evidence
// as the text view. Missing or contradictory evidence cannot imply freshness.
pub(super) fn attach_snapshot(doc: &mut Value) {
    let refresh_error = match doc["freshness"].as_str() {
        Some("unavailable") => Some("Factory refresh failed"),
        Some("current" | "stale") => None,
        _ => Some("Factory refresh unverified"),
    };
    doc["runSnapshot"] = json!({
        "stale": !current(doc),
        "fetchedAt": doc["fetchedAt"],
        "refreshError": refresh_error,
    });
    if !current(doc) {
        eprintln!("{}", heading(doc));
    }
}

/// Only pass a bounded diagnostic to the caller. Forge error strings can
/// contain internal URLs, response bodies and authentication details.
pub(super) fn fault(value: &Value) -> bool {
    !matches!(value.as_str(), Some(""))
}

/// `/v1/ci/runs` emits all three fields even on a direct Forge repository
/// read. Omissions in older replies cannot attest freshness. No age cut-off
/// is imposed by this client.
pub(super) fn report(
    body: &Value,
    repo: Option<&(String, String)>,
    limit: usize,
) -> Result<Value, String> {
    let p = payload(body);
    let rows = p["runs"]
        .as_array()
        .ok_or("unreadable — the answer carried no `runs` list")?;
    if body.get("data").is_some_and(Value::is_object)
        && ["stale", "fetchedAt", "sourceErr"]
            .iter()
            .any(|key| body.get(*key).is_some_and(|v| *v != p[*key]))
    {
        return Err("conflicting CI freshness evidence".to_owned());
    }
    let fetched = timestamp(&p["fetchedAt"])
        .filter(|t| *t <= Utc::now())
        .map(|_| &p["fetchedAt"]);
    let stale = p["stale"].as_bool();
    let source = p
        .get("sourceErr")
        .map(|v| if fault(v) { FAULT } else { "" });
    let mut selected = Vec::new();
    for row in rows {
        let (Some(org), Some(name), Some(1..)) = (
            row["org"].as_str().filter(|s| !s.is_empty()),
            row["repo"].as_str().filter(|s| !s.is_empty()),
            row["id"].as_i64(),
        ) else {
            return Err("unreadable CI run identity".to_string());
        };
        if let Some((owner, project)) = repo {
            if org != owner || name != project {
                return Err("CI returned a different repository".to_string());
            }
        }
        {
            // Only the documented scalar fields of ci.Execution belong in a
            // shared run report. Never copy embedded diagnostics or headers.
            let mut run = json!({"id":row["id"],"org":org,"repo":name});
            for key in [
                "actor",
                "branch",
                "conclusion",
                "endedAt",
                "event",
                "sha",
                "startedAt",
                "status",
                "title",
                "url",
                "workflow",
            ] {
                if let Some(s) = row[key].as_str() {
                    run[key] = json!(s);
                }
            }
            if let Some(number) = row["number"].as_i64() {
                run["number"] = json!(number);
            }
            selected.push(run);
        }
    }

    selected.sort_by_key(|v| std::cmp::Reverse(stamp(v)));
    selected.truncate(limit);

    // A qualified request can fall back to the org's cached window. Its
    // absence of rows cannot establish that the repository had no runs.
    let scoped = repo.is_none_or(|(owner, _)| {
        p["repos"].as_u64() == Some(1)
            && p["orgs"].as_array().is_some_and(
                |orgs| matches!(orgs.as_slice(), [org] if org.as_str() == Some(owner.as_str())),
            )
    });
    let freshness = match (source, stale) {
        (Some(FAULT), _) => "unavailable",
        (_, Some(true)) => "stale",
        (Some(""), Some(false)) if fetched.is_some() && scoped => "current",
        _ => "unknown",
    };
    Ok(json!({
        "runs": selected,
        "fetchedAt": fetched,
        "stale": stale,
        "sourceErr": source,
        "freshness": freshness,
    }))
}

pub(super) fn current(doc: &Value) -> bool {
    doc["freshness"] == "current"
}

pub(super) fn heading(doc: &Value) -> String {
    let when = doc["fetchedAt"].as_str().unwrap_or("unknown");
    let label = match doc["freshness"].as_str() {
        Some("current") => "CI history",
        Some("stale") => "Stale CI history",
        Some("unavailable") if doc["stale"] == true => "Stale CI history, source unavailable",
        Some("unavailable") => "CI source unavailable, history unverified",
        _ => "CI history freshness or repository coverage unknown",
    };
    format!("{label} · fetched {when}")
}

#[cfg(test)]
mod tests {
    use super::super::{
        compose, latest, owner_name, pools, redact_faults, render, run_line, status_complete,
        verdict_of,
    };
    use super::*;

    // Match the response shape emitted by apps/ci/ci.go for a direct
    // repository query, including the explicit zero values.
    fn empty() -> Value {
        json!({
            "repos": 1, "orgs": ["hanzoai"], "runs": [],
            "fetchedAt": "2020-01-01T00:00:00Z", "stale": false, "sourceErr": ""
        })
    }

    #[test]
    fn stale_snapshot_retains_age_without_leaking_upstream_body() {
        let mut input = empty();
        input["sourceErr"] = json!("internal endpoint: 401 Unauthorized");
        let mut doc = report(&input, None, 20).unwrap();
        attach_snapshot(&mut doc);
        let meta = &doc["runSnapshot"];
        assert_eq!(meta["stale"], true);
        assert_eq!(meta["fetchedAt"], input["fetchedAt"]);
        assert!(!doc.to_string().contains("internal endpoint"));
        input["sourceErr"] = json!("");
        input["stale"] = json!(true);
        let mut stale = report(&input, None, 20).unwrap();
        attach_snapshot(&mut stale);
        assert_eq!(stale["runSnapshot"]["stale"], true);
    }

    #[test]
    fn late_start_cannot_displace_newer_submission_at_the_limit() {
        let mut input = empty();
        input["runs"] = json!([
            {"org":"hanzoai","repo":"ci","id":1,"startedAt":"2020-01-01T00:04:00Z"},
            {"org":"hanzoai","repo":"ci","id":2,"startedAt":"2020-01-01T00:02:00Z"}
        ]);
        let rows = input["runs"].as_array().unwrap();
        assert_eq!(latest(rows)[0]["id"], 2);
        let mut doc = report(&input, None, 1).unwrap();
        attach_snapshot(&mut doc);
        assert_eq!(doc["runs"].as_array().unwrap().len(), 1);
        assert_eq!(doc["runs"][0]["id"], 2);
        assert_eq!(doc["runSnapshot"]["stale"], false);
    }

    #[test]
    fn explicit_snapshot_and_empty_pool_are_independent() {
        let repo = owner_name("hanzoai/cli").unwrap();
        let direct = report(&json!({"data":empty()}), Some(&repo), 20).unwrap();
        assert!(current(&direct));
        assert_eq!(direct["runs"], json!([]));
        assert_eq!(direct["fetchedAt"], empty()["fetchedAt"]);
        let doc = compose(pools(&json!({"pools":[]})), Ok(direct.clone()));
        assert!(status_complete(&doc));
        assert_eq!(doc["runners"]["queued"], 0);
        assert_eq!(doc["runners"]["scope"], "visible_pools");
        let text = render(&doc).join("\n");
        assert!(text.contains("no pools visible"));
        assert!(!text.contains("none registered"));
        assert_eq!(doc["repos"], json!([]));
        assert_eq!(doc["stale"], false);
        assert_eq!(doc["sourceErr"], "");
        let partial = compose(Err("unavailable".into()), Ok(direct));
        assert!(current(&partial));
        assert!(!status_complete(&partial));
        assert!(partial["runners"]["queued"].is_null());
    }

    #[test]
    fn cached_and_direct_reads_keep_the_execution_contract() {
        // The CI cache shortens SHAs to seven characters. Cloud's direct
        // repository reader carries the full SHA and a single owner.
        let owner = owner_name("hanzoai/ci").unwrap();
        let sha = "f12035abe97aa6d86a6feb8f2e58aff20e45b1f6";
        let mut input = empty();
        let execution = json!({
            "id":1,"org":"hanzoai","repo":"ci","workflow":"ci.yml","title":"",
            "status":"waiting","conclusion":"","event":"pull_request",
            "branch":"review/ci","sha":sha,"actor":"","number":1,"url":"",
            "startedAt":"0001-01-01T00:00:00Z","endedAt":"0001-01-01T00:00:00Z"
        });
        input["runs"] = json!([execution]);
        let direct = report(&input, Some(&owner), 20).unwrap();
        assert!(current(&direct));
        assert_eq!(direct["runs"], input["runs"]);
        input["orgs"] = json!(["hanzo", "hanzoai", "hanzo-inc"]);
        input["repos"] = json!(3);
        input["runs"][0]["sha"] = json!(&sha[..7]);
        let cached = report(&input, None, 20).unwrap();
        assert!(current(&cached));
        assert_eq!(cached["runs"], input["runs"]);
        assert!(!current(&report(&input, Some(&owner), 20).unwrap()));
    }

    #[test]
    fn contradictory_envelope_evidence_cannot_approve_an_empty_read() {
        for body in [
            json!({"data":empty(), "stale":true}),
            json!({"data":empty(), "sourceErr":"upstream detail"}),
            json!({"data":empty(), "fetchedAt":null}),
        ] {
            let error = report(&body, None, 20).unwrap_err();
            assert!(!error.contains("upstream detail"));
        }
    }

    #[test]
    fn queued_run_without_timestamps_is_not_hidden_by_an_old_success() {
        let completed = json!({"org":"hanzoai", "repo":"cli", "id":1,
            "startedAt":"2020-01-01T00:00:00Z", "status":"completed", "conclusion":"success"});
        let queued = json!({"org":"hanzoai","repo":"cli","id":2,"status":"queued",
            "startedAt":"0001-01-01T00:00:00Z", "endedAt":"0001-01-01T00:00:00Z"});
        for runs in [
            [completed.clone(), queued.clone()],
            [queued.clone(), completed],
        ] {
            assert_eq!(latest(&runs), vec![queued.clone()]);
        }
        assert!(run_line(&queued, true).contains("awaiting runner"));
    }

    #[test]
    fn freshness_requires_explicit_fields_and_a_real_snapshot() {
        for key in ["stale", "fetchedAt", "sourceErr"] {
            let mut upstream = empty();
            upstream.as_object_mut().unwrap().remove(key);
            let doc = report(&upstream, None, 20).unwrap();
            assert!(!current(&doc));
            assert!(doc[key].is_null());
        }
        for date in ["not-a-time", "0001-01-01T00:00:00Z", "9999-01-01T00:00:00Z"] {
            let mut upstream = empty();
            upstream["fetchedAt"] = json!(date);
            let doc = report(&upstream, None, 20).unwrap();
            assert!(!current(&doc));
            assert!(doc["fetchedAt"].is_null());
        }
        for flag in [json!(null), json!("false"), json!(0), json!(true)] {
            let mut upstream = empty();
            upstream["stale"] = flag;
            let doc = compose(pools(&json!({"pools":[]})), report(&upstream, None, 20));
            assert!(!status_complete(&doc));
            assert!(!render(&doc).join("\n").contains("no runs in this snapshot"));
            assert_eq!(doc["runners"]["queued"], 0);
        }
    }

    #[test]
    fn previous_history_is_labeled_and_fault_details_are_removed() {
        let mut upstream = empty();
        upstream["stale"] = json!(true);
        upstream["sourceErr"] = json!("upstream detail");
        upstream["runs"] =
            json!([{"org":"hanzoai","repo":"cli","id":1,"sourceErr":"upstream detail"}]);
        let rows = report(&upstream, None, 20).unwrap();
        assert_eq!(rows["runs"][0]["id"], 1);
        assert!(!current(&rows));
        assert_eq!(rows["sourceErr"], FAULT);
        assert_eq!(rows["stale"], true);
        assert!(!rows.to_string().contains("upstream detail"));
        let doc = compose(Err("unavailable".into()), Ok(rows));
        assert_eq!(doc["repos"][0]["id"], 1);
        assert!(render(&doc).join("\n").contains("Stale CI history"));
        upstream["stale"] = json!(false);
        assert!(!current(&report(&upstream, None, 20).unwrap()));
        let mut runners = json!({"data":{"fault":"upstream detail","pools":[]}});
        redact_faults(&mut runners);
        assert!(!runners.to_string().contains("upstream detail"));
    }

    #[test]
    fn exact_repository_and_run_identity_are_required_before_truncation() {
        let repo = owner_name("hanzoai/cli").unwrap();
        let mut upstream = empty();
        upstream["orgs"] = json!(["hanzoai", "hanzo-inc"]);
        assert!(!current(&report(&upstream, Some(&repo), 20).unwrap()));
        upstream = empty();
        upstream["runs"] = json!([
            {"org":"hanzoai","repo":"cli","id":1},
            {"org":"hanzo-inc","repo":"cli","id":2}
        ]);
        assert!(report(&upstream, Some(&repo), 1).is_err());
        upstream["runs"][1]["org"] = json!("hanzoai");
        assert_eq!(
            report(&upstream, Some(&repo), 1).unwrap()["runs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        for key in ["org", "repo", "id"] {
            let mut broken = upstream.clone();
            broken["runs"][0].as_object_mut().unwrap().remove(key);
            assert!(report(&broken, None, 20).is_err());
        }
        assert_eq!(verdict_of(&json!({"conclusion":"success"})), "unknown");
        assert_eq!(verdict_of(&json!({"status":"completed"})), "unknown");
    }

    #[test]
    fn label_sets_share_runners_but_their_queue_rows_are_disjoint() {
        // Mirror apps/git/actions.go: one two-label runner matches both named
        // pools and the empty set, even if the caller sees no named runners.
        let body = json!({"data":[],"pools":[
            {"pool":"", "labels":[], "runners":1, "online":1, "busy":1, "queued":4},
            {"pool":"linux", "labels":["linux"], "runners":1, "online":1, "busy":1, "queued":3},
            {"pool":"amd64+linux", "labels":["amd64","linux"], "runners":1, "online":1, "busy":1, "queued":2},
            {"pool":"arm64", "labels":["arm64"], "runners":0, "online":0, "busy":0, "queued":1}
        ]});
        let doc = compose(pools(&body), report(&empty(), None, 20));
        assert!(status_complete(&doc));
        let r = &doc["runners"];
        assert_eq!(r["queued"], 10);
        assert_eq!(r["labelled"], 6);
        assert_eq!(r["unlabelled"], 4);
        assert_eq!(r["pools"].as_array().unwrap().len(), 3);
        assert!(r.get("online").is_none() && r.get("busy").is_none());
        let text = render(&doc).join("\n");
        assert!(text.contains("0/0 matching runners online"));
        assert!(text.contains("can match several pools"));
        assert!(text.contains("waiting parent workflows"));
        assert!(text.contains("On-demand runners"));
        assert!(!text.contains("dead") && !text.contains("runnable"));
    }

    #[test]
    fn older_empty_name_never_counts_as_a_machine_pool_or_implies_demand() {
        let row = json!({"pool":"", "runners":42, "online":21, "busy":5, "queued":3});
        let body = json!({"status":"ok","data":{"pools":[row]}});
        let doc = compose(pools(&body), report(&empty(), None, 20));
        assert!(status_complete(&doc));
        let r = &doc["runners"];
        assert_eq!(r["pools"], json!([]));
        assert_eq!(r["queued"], 3);
        assert_eq!(r["labelled"], 0);
        assert_eq!(r["unlabelled"], 3);
        let text = render(&doc).join("\n");
        assert!(text.contains("0 labelled · 3 unlabelled"));
        assert!(!text.contains("21/42") && !text.contains("On-demand"));
        let fault = json!({"fault":"sensitive", "data":{"pools":[row]}});
        let broken = compose(pools(&fault), report(&empty(), None, 20));
        assert!(!status_complete(&broken));
        assert!(current(&broken));
        for key in ["queued", "labelled", "unlabelled"] {
            assert!(broken["runners"][key].is_null());
        }
        assert!(!broken.to_string().contains("sensitive"));
    }

    #[test]
    fn repeated_or_ambiguous_pool_rows_cannot_inflate_totals() {
        let row = json!({"pool":"linux", "runners":1, "online":1, "busy":0, "queued":1});
        let blank = json!({"pool":"", "runners":0, "online":0, "busy":0, "queued":1});
        for duplicate in [&row, &blank] {
            assert!(pools(&json!({"pools":[duplicate, duplicate]})).is_err());
        }
        let mut alias = row.clone();
        alias["pool"] = json!("linux-alias");
        alias["labels"] = json!(["linux"]);
        assert!(pools(&json!({"pools":[row,alias]})).is_err());
        for mut broken in [row.clone(), blank.clone()] {
            broken["labels"] = if broken["pool"] == "" {
                json!(["linux"])
            } else {
                json!([])
            };
            assert!(pools(&json!({"pools":[broken]})).is_err());
        }
        assert!(pools(&json!({"pools":[{"pool":""}]})).is_err());
        assert!(pools(&json!({"pools":[{"queued":2}]})).is_err());
    }

    #[test]
    fn partial_invalid_or_overflowed_pool_counts_never_imply_zero() {
        let row = json!({"pool":"linux","runners":1,"online":1,"busy":0,"queued":0});
        for key in ["runners", "online", "busy", "queued"] {
            let mut broken = row.clone();
            broken.as_object_mut().unwrap().remove(key);
            assert!(pools(&json!({"pools":[broken]})).is_err());
            broken[key] = json!(-1);
            assert!(pools(&json!({"pools":[broken]})).is_err());
        }
        let mut max = row;
        max["queued"] = json!(i64::MAX);
        for name in ["arm64", ""] {
            let mut another = max.clone();
            another["pool"] = json!(name);
            assert!(pools(&json!({"pools":[max,another]})).is_err());
        }
    }
}
