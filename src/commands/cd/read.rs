//! Validate the independent deploy health and SQL CD reads before displaying
//! results or using an application list for a write.

use std::collections::HashSet;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{validate_app_name, HEALTH_ROUTE, PLANE_ROUTE};

#[derive(Clone, Copy)]
pub(super) enum Probe {
    Health,
    Plane,
}

impl Probe {
    pub(super) fn route(self) -> &'static str {
        match self {
            Self::Health => HEALTH_ROUTE,
            Self::Plane => PLANE_ROUTE,
        }
    }

    pub(super) fn parse(self, status: u16, body: Value) -> Value {
        let degraded = matches!(self, Self::Health) && status == 503;
        if status != 200 && !degraded {
            return json!({"error": format!("CD request failed (HTTP {status})")});
        }
        let Some(body) = payload(body) else {
            return json!({"error":format!("CD report is unavailable (HTTP {status})")});
        };
        match self {
            Self::Health => health_read(status, &body),
            Self::Plane => inventory(body),
        }
    }
}

fn health_read(status: u16, body: &Value) -> Value {
    // See apps/deploy/deploy.go. An unreachable Kubernetes API leaves the
    // CRD observation absent. A known missing CRD explicitly sends false.
    if body["service"] == "deploy" {
        match (
            status,
            body["status"].as_str(),
            body["k8s"].as_bool(),
            body.get("crd"),
        ) {
            (200, Some("ok"), Some(true), Some(Value::Bool(true))) => {
                return json!({"service":"deploy", "status":"ok", "k8s":true, "crd":true})
            }
            (503, Some("degraded"), Some(false), None) => {
                return json!({"service":"deploy", "status":"degraded", "k8s":false,
                    "error":"Kubernetes is unavailable (HTTP 503)"})
            }
            (503, Some("degraded"), Some(true), Some(Value::Bool(false))) => {
                return json!({"service":"deploy", "status":"degraded", "k8s":true, "crd":false,
                    "error":"App CRD could not be read (HTTP 503)"})
            }
            _ => {}
        }
    }
    json!({"error": format!("Invalid CD health response (HTTP {status})")})
}

// Accept the raw resource or a successful Cloud envelope. A diagnostic can
// contain cluster details, so failures return only client-owned messages.
fn payload(mut body: Value) -> Option<Value> {
    let obj = body.as_object_mut()?;
    if obj.contains_key("data") {
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "status" | "data" | "msg" | "code"))
            || !matches!(obj.get("status")?.as_str(), Some("ok" | "success"))
        {
            return None;
        }
        body = body["data"].take();
    }
    (body.is_object() && !partial(&body)).then_some(body)
}

fn partial(body: &Value) -> bool {
    ["error", "fault", "sourceErr", "unavailable"]
        .iter()
        .any(|key| body.get(*key).is_some())
        || ["stale", "partial"]
            .iter()
            .any(|key| body.get(*key).is_some_and(|v| v != false))
}

// apps/deploy/cd.go and releases.go return arrays, including empty ones.
// Project only application and release fields from those contracts.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Application {
    name: String,
    namespace: String,
    release: i64,
    sync: String,
    health: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    checked_at: String,
    probe: Vec<String>,
    releases: Vec<Release>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    number: i64,
    state: String,
    current: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
    author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    commit: String,
    images: Vec<Image>,
    created_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    started_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    finished_at: String,
}

#[derive(Deserialize, Serialize)]
struct Image {
    workload: String,
    container: String,
    image: String,
}

// Engine failures store raw Kubernetes and probe error strings. Preserve
// state, time and identifiers; never repeat the underlying request.
fn hide_reason(reason: &mut String) {
    if !reason.is_empty() {
        *reason = "diagnostic withheld".into();
    }
}

fn check_history(rows: &mut [Release], expected: Option<i64>) -> bool {
    let mut numbers = HashSet::new();
    let mut current = None;
    for row in rows {
        if row.number < 1
            || !numbers.insert(row.number)
            || row.state.trim().is_empty()
            || row.state.chars().any(char::is_control)
            || expected.is_some_and(|n| (n == row.number) != row.current)
            || (row.current && current.replace(row.number).is_some())
        {
            return false;
        }
        hide_reason(&mut row.reason);
    }
    true
}

fn release_error(rows: &Value) -> bool {
    rows.as_array()
        .is_some_and(|items| items.iter().any(partial))
}

pub(super) fn release_history(data: Value, name: &str) -> Result<Value> {
    let invalid = || anyhow!("Invalid or unavailable CD release history");
    let Some(mut data) = payload(data) else {
        return Err(invalid());
    };
    if data.get("status").is_some() || data["name"] != name || release_error(&data["releases"]) {
        return Err(invalid());
    }
    let mut rows: Vec<Release> =
        serde_json::from_value(data["releases"].take()).map_err(|_| invalid())?;
    if !check_history(&mut rows, None) {
        return Err(invalid());
    }
    Ok(json!({"name":name, "releases":rows}))
}

fn inventory(mut data: Value) -> Value {
    if data.get("installed") == Some(&Value::Bool(false)) {
        return json!({"error":"Hanzo CD is not installed"});
    }
    if data.get("status").is_some()
        || data.get("reason").is_some()
        || data.get("installed").is_some()
        || data["applications"].as_array().is_some_and(|apps| {
            apps.iter()
                .any(|a| partial(a) || release_error(&a["releases"]))
        })
    {
        return json!({"error":"Inconsistent CD inventory"});
    }
    let Ok(mut apps) = serde_json::from_value::<Vec<Application>>(data["applications"].take())
    else {
        return json!({"error":"Invalid CD inventory"});
    };
    let mut names = HashSet::new();
    for app in &mut apps {
        // Sync targets are names, even when the caller can see several namespaces.
        if !names.insert(&app.name)
            || app.release < 1
            || [&app.name, &app.namespace]
                .iter()
                .any(|s| s.trim() != s.as_str() || validate_app_name(s).is_err())
            || [&app.sync, &app.health]
                .iter()
                .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
            || app.checked_at.chars().any(char::is_control)
            || !check_history(&mut app.releases, Some(app.release))
        {
            return json!({"error":"Invalid or duplicate CD application"});
        }
        hide_reason(&mut app.reason);
        for probe in &mut app.probe {
            if probe.contains(['@', '?', '#']) || probe.chars().any(char::is_control) {
                *probe = "address withheld".into();
            }
        }
    }
    json!({"applications": apps})
}

pub(super) fn application_names(plane: &Value) -> Result<Vec<&str>> {
    plane["applications"]
        .as_array()
        .and_then(|apps| {
            apps.iter()
                .map(|a| a["name"].as_str())
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| anyhow!("Missing CD application inventory"))
}

pub(super) fn health_line(health: &Value) -> String {
    if let Some(issue) = health["error"].as_str() {
        format!("cd health: unavailable ({issue})")
    } else {
        format!(
            "cd health: {} (k8s={} crd={})",
            health["status"].as_str().unwrap_or("unknown"),
            health["k8s"],
            health["crd"]
        )
    }
}

/// Rendering and exit status use the same checked responses in both modes.
/// Preserve a successful half for diagnosis when its peer is unavailable.
pub(super) fn require_reads(reads: &[(Probe, &Value)]) -> Result<()> {
    let mut problems = Vec::new();
    for (probe, data) in reads {
        if let Some(issue) = data["error"].as_str() {
            problems.push(format!("GET {}: {issue}", probe.route()));
        }
    }
    if !problems.is_empty() {
        bail!("{}", problems.join(" · "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{render_gitops_lines, short_rev};
    use super::*;

    fn inventory() -> Value {
        json!({"applications":[{"name":"cloud","namespace":"hanzo","release":4,
            "sync":"Synced","health":"Healthy","checkedAt":"2026-12-28T17:00:00Z",
            "probe":["https://api.hanzo.ai/health"],"releases":[]}]})
    }

    fn healthy() -> Value {
        json!({"service":"deploy","status":"ok","k8s":true,"crd":true})
    }

    #[test]
    fn supports_raw_and_enveloped_sql_inventory() {
        let h = Probe::Health.parse(200, json!({"status":"ok","data":healthy()}));
        let g = Probe::Plane.parse(200, inventory());
        assert_eq!(g, inventory());
        assert_eq!(h, healthy());
        assert_eq!(health_line(&h), "cd health: ok (k8s=true crd=true)");
        assert!(require_reads(&[(Probe::Health, &h), (Probe::Plane, &g)]).is_ok());
        assert_eq!(application_names(&g).unwrap(), ["cloud"]);
        let empty = Probe::Plane.parse(200, json!({"status":"success","data":{"applications":[]}}));
        assert_eq!(empty, json!({"applications":[]}));
        assert!(application_names(&empty).unwrap().is_empty());
        assert_eq!(short_rev("12345678é1"), "12345678é");
    }

    #[test]
    fn preserve_both_deploy_probe_failure_shapes_without_inventing_a_crd_observation() {
        let h = Probe::Health.parse(
            503,
            json!({"service":"deploy","status":"degraded","k8s":false}),
        );
        assert_eq!(h["k8s"], false);
        assert!(h.get("crd").is_none());
        assert!(require_reads(&[(Probe::Health, &h)]).is_err());
        let h = Probe::Health.parse(
            503,
            json!({"service":"deploy","status":"degraded","k8s":true,"crd":false}),
        );
        assert_eq!(h["k8s"], true);
        assert_eq!(h["crd"], false);
        assert!(require_reads(&[(Probe::Health, &h)]).is_err());
    }

    #[test]
    fn either_failed_read_fails_status_without_suppressing_the_other_result() {
        for (health_status, gitops_status) in [(503, 200), (200, 403), (401, 503)] {
            let h = Probe::Health.parse(health_status, healthy());
            let g = Probe::Plane.parse(gitops_status, inventory());
            let e = require_reads(&[(Probe::Health, &h), (Probe::Plane, &g)]).unwrap_err();
            assert_eq!(h == healthy(), health_status == 200);
            assert_eq!(g == inventory(), gitops_status == 200);
            assert_eq!(
                health_line(&h).contains("unavailable"),
                health_status != 200
            );
            assert_eq!(
                render_gitops_lines(&g)[0].contains("unavailable"),
                gitops_status != 200
            );
            assert_eq!(e.to_string().contains(HEALTH_ROUTE), health_status != 200);
        }
    }

    #[test]
    fn invalid_or_contradictory_health_never_passes() {
        for body in [
            Value::Null,
            json!({}),
            json!({"status":"error","data":healthy()}),
            json!({"service":"deploy","status":"ok","k8s":true}),
            json!({"service":"deploy","status":"ok","k8s":true,"crd":false}),
            json!({"service":"deploy","status":"ok","k8s":"true","crd":true}),
            json!({"service":"deploy","status":"degraded","k8s":true,"crd":true}),
            json!({"service":"other","status":"ok","k8s":true,"crd":true}),
        ] {
            let h = Probe::Health.parse(200, body);
            assert!(require_reads(&[(Probe::Health, &h)]).is_err());
        }
    }

    #[test]
    fn a_missing_or_partial_resource_is_never_an_empty_inventory() {
        for data in [
            Value::Null,
            json!({}),
            json!({"applications":null}),
            json!({"installed":true}),
            json!({"status":"ok","data":[]}),
            json!({"installed":false,"applications":[],"reason":"private diagnostic"}),
            json!({"status":"failed","data":inventory()}),
        ] {
            let g = Probe::Plane.parse(200, data);
            assert!(require_reads(&[(Probe::Plane, &g)]).is_err());
            assert!(application_names(&g).is_err());
            assert!(!g.to_string().contains("private diagnostic"));
        }
        for key in [
            "name",
            "namespace",
            "release",
            "sync",
            "health",
            "probe",
            "releases",
        ] {
            let mut data = inventory();
            data["applications"][0].as_object_mut().unwrap().remove(key);
            assert!(application_names(&Probe::Plane.parse(200, data)).is_err());
        }
    }

    #[test]
    fn reject_ambiguous_names_before_any_reconcile() {
        let mut doc = inventory();
        let mut app = doc["applications"][0].clone();
        app["namespace"] = json!("other");
        doc["applications"].as_array_mut().unwrap().push(app);
        assert!(application_names(&Probe::Plane.parse(200, doc)).is_err());
    }

    #[test]
    fn checked_release_history_preserves_images_and_current_state() {
        let row = json!({"number":2,"state":"live","current":true,
            "author":"z","commit":"44cefd58b9abcdef","createdAt":"2026-12-28T17:00:00Z",
            "note":"deploy (image)","images":[]});
        let history = json!({"name":"cloud","releases":[row]});
        assert_eq!(release_history(history.clone(), "cloud").unwrap(), history);
        assert!(release_history(history.clone(), "other").is_err());
        assert!(release_history(json!({"name":"cloud"}), "cloud").is_err());
        let mut doc = inventory();
        doc["applications"][0]["releases"] = history["releases"].clone();
        // The store sets current by matching the application's release number.
        assert!(application_names(&Probe::Plane.parse(200, doc.clone())).is_err());
        doc["applications"][0]["release"] = json!(2);
        assert_eq!(Probe::Plane.parse(200, doc.clone()), doc);
        doc["applications"][0]["releases"][0]["current"] = Value::Null;
        assert!(application_names(&Probe::Plane.parse(200, doc)).is_err());
    }

    #[test]
    fn an_observed_degraded_application_is_distinct_from_an_unavailable_reader() {
        let mut doc = inventory();
        let app = &mut doc["applications"][0];
        app["sync"] = json!("OutOfSync");
        app["health"] = json!("Degraded");
        app["reason"] = json!("private diagnostic");
        app["probe"] = json!(["https://example.org/?private diagnostic"]);
        let g = Probe::Plane.parse(200, doc);
        assert!(require_reads(&[(Probe::Plane, &g)]).is_ok());
        assert!(!g.to_string().contains("private diagnostic"));
        let table = render_gitops_lines(&g).join("\n");
        assert!(table.contains("OutOfSync") && table.contains("Degraded"));
    }

    #[test]
    fn a_refusal_cannot_copy_the_upstream_response_into_any_diagnostic() {
        for endpoint in [Probe::Health, Probe::Plane] {
            for status in [200, 401, 403, 502, 503] {
                let value =
                    endpoint.parse(status, json!({"status":"error","msg":"private diagnostic"}));
                let e = require_reads(&[(endpoint, &value)]).unwrap_err();
                assert!(!value.to_string().contains("private diagnostic"));
                assert!(!e.to_string().contains("private diagnostic"));
            }
        }
    }

    #[test]
    fn a_successful_transport_cannot_hide_partial_sources() {
        for (probe, report) in [(Probe::Health, healthy()), (Probe::Plane, inventory())] {
            for key in [
                "error",
                "fault",
                "sourceErr",
                "unavailable",
                "stale",
                "partial",
            ] {
                let mut body = report.clone();
                body[key] = if key == "stale" {
                    json!(true)
                } else {
                    json!("private diagnostic")
                };
                let parsed = probe.parse(200, body);
                assert!(require_reads(&[(probe, &parsed)]).is_err());
                assert!(!parsed.to_string().contains("private diagnostic"));
            }
        }
    }
}
