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
        let Some(body) = payload(&body) else {
            return json!({"error":format!("CD report is unavailable (HTTP {status})")});
        };
        match self {
            Self::Health => health_read(status, body),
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
fn payload(mut body: &Value) -> Option<&Value> {
    let obj = body.as_object()?;
    if obj.contains_key("data") {
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "status" | "data" | "msg" | "code"))
            || !matches!(obj.get("status")?.as_str(), Some("ok" | "success"))
        {
            return None;
        }
        body = &body["data"];
    }
    (body.is_object() && !partial(body)).then_some(body)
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
    let Some(data) = payload(&data) else {
        return Err(invalid());
    };
    if data.get("status").is_some() || data["name"] != name || release_error(&data["releases"]) {
        return Err(invalid());
    }
    let mut rows: Vec<Release> =
        Vec::<Release>::deserialize(&data["releases"]).map_err(|_| invalid())?;
    if !check_history(&mut rows, None) {
        return Err(invalid());
    }
    Ok(json!({"name":name, "releases":rows}))
}

fn inventory(data: &Value) -> Value {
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
    let Ok(mut apps) = Vec::<Application>::deserialize(&data["applications"]) else {
        return json!({"error":"Invalid CD inventory"});
    };
    let mut names = HashSet::new();
    for app in &mut apps {
        // Sync targets are names, even when the caller can see several namespaces.
        if !names.insert(&app.name)
            // store.upsert records 0 before the first release goes live.
            || app.release < 0
            || (app.release == 0 && app.releases.is_empty())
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

// A successful HTTP exchange alone cannot confirm a state change. Do not retry
// a write whose response is incomplete. The SQL transaction may have committed.
#[derive(Deserialize)]
pub(super) struct Deployment {
    pub app: String,
    pub namespace: String,
    pub kind: String,
    pub release: i64,
    pub state: String,
    pub objects: i64,
}

// The SQL name is assigned by resolveDeployTarget, not necessarily the slug.
// Mirror sdk/kube.Owner and apps/deploy/adapt.go:tenantCDAppName, including
// long names. The IAM scope and namespace are still chosen by Cloud.
fn target_app(ns: &str, slug: &str) -> String {
    use sha2::{Digest, Sha256};

    let owner = ns.strip_prefix("tenant-").or_else(|| {
        let rest = ns.strip_prefix("ml-")?;
        match rest.split_once("--") {
            Some((_, "")) => None,
            Some((org, _)) => Some(org),
            None => Some(rest),
        }
    });
    let Some(org) = owner.filter(|s| !s.is_empty()) else {
        return slug.to_owned();
    };
    let candidate = format!("{org}-{slug}");
    if validate_app_name(&candidate).is_ok() {
        return candidate;
    }
    let digest = Sha256::digest(format!("{org}/{slug}"));
    let prefix = candidate[..candidate.len().min(63 - 9)].trim_end_matches('-');
    let prefix = if prefix.is_empty() { "app" } else { prefix };
    format!(
        "{prefix}-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

pub(super) fn deployment(
    body: &Value,
    slug: &str,
    namespace: Option<&str>,
    kind: &str,
) -> Result<Deployment> {
    let invalid = || anyhow!("Deployment unconfirmed. Check CD releases before retrying.");
    let value = payload(body).ok_or_else(invalid)?;
    let receipt = Deployment::deserialize(value).map_err(|_| invalid())?;
    let ns = receipt.namespace.as_str();
    if value.get("status").is_some()
        || value.get("reason").is_some()
        || receipt.state != "pending"
        || receipt.release <= 0
        || receipt.objects <= 0
        || receipt.kind != kind.trim().to_ascii_lowercase()
        || validate_app_name(slug).is_err()
        || ns.trim() != ns
        || validate_app_name(ns).is_err()
        || namespace
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|s| s != ns)
        || receipt.app != target_app(ns, slug.trim())
    {
        return Err(invalid());
    }
    Ok(receipt)
}

// Adoption records an already live release. Re-adoption can advance its number.
pub(super) fn adopted(body: &Value) -> Result<i64> {
    let invalid = || anyhow!("Adoption unconfirmed. Check CD releases before retrying.");
    let value = payload(body).ok_or_else(invalid)?;
    let row = Release::deserialize(value).map_err(|_| invalid())?;
    if value.get("status").is_some()
        || row.number < 1
        || !row.current
        || row.state != "live"
        || !row.reason.is_empty()
        || row.created_at.trim().is_empty()
    {
        return Err(invalid());
    }
    Ok(row.number)
}

// A sync/rollback returns the current application projection. The reported
// revision can still be the previous release while the new one is pending.
pub(super) fn sync_report<'a>(
    body: &'a Value,
    name: &str,
    namespace: Option<&str>,
) -> Result<(&'a str, &'a str, &'a str)> {
    let invalid = || anyhow!("Sync unconfirmed. Check CD status before retrying.");
    let app = payload(body).ok_or_else(invalid)?;
    let metadata = &app["metadata"];
    let status = &app["status"];
    let sync = &status["sync"];
    let health = &status["health"];
    if app["apiVersion"] != "argoproj.io/v1alpha1"
        || app["kind"] != "Application"
        || metadata["name"] != name.trim()
        || metadata["namespace"]
            .as_str()
            .is_none_or(|ns| ns.trim().is_empty() || ns.chars().any(char::is_control))
        || namespace.is_some_and(|ns| metadata["namespace"] != ns)
        || [metadata, status, sync, health].into_iter().any(partial)
    {
        return Err(invalid());
    }
    let sync_status = sync["status"].as_str().ok_or_else(invalid)?;
    let health_status = health["status"].as_str().ok_or_else(invalid)?;
    let revision = match sync.get("revision") {
        None => "",
        Some(Value::String(s)) if !s.chars().any(char::is_control) => s,
        _ => return Err(invalid()),
    };
    // Batch reconciliation starts from SQL inventory only. An App CR of
    // the same name also answers sync, but carries its own labels and UID.
    if namespace.is_some()
        && (metadata.get("uid").is_some()
            || metadata.get("labels").is_some()
            || !revision.parse::<i64>().is_ok_and(|n| n >= 0))
    {
        return Err(invalid());
    }
    if !matches!(sync_status, "Synced" | "OutOfSync" | "Unknown")
        || !matches!(
            health_status,
            "Healthy" | "Progressing" | "Degraded" | "Missing" | "Suspended" | "Unknown"
        )
    {
        return Err(invalid());
    }
    Ok((sync_status, revision, health_status))
}

pub(super) fn application_targets(plane: &Value) -> Result<Vec<(&str, &str)>> {
    plane["applications"]
        .as_array()
        .and_then(|apps| {
            apps.iter()
                .map(|a| Some((a["name"].as_str()?, a["namespace"].as_str()?)))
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
    fn first_release_has_no_current_number_until_it_goes_live() {
        // apps/deploy/store.go upsert creates current=0. It stays zero on failure.
        let mut plane = inventory();
        let app = &mut plane["applications"][0];
        app["release"] = json!(0);
        app["sync"] = json!("Unknown");
        app["health"] = json!("Unknown");
        app["releases"] = json!([{
            "number":1,"current":false,"state":"pending","author":"operator",
            "images":[],"createdAt":"2026-12-28T17:00:00Z"
        }]);
        for state in ["pending", "rolling", "failed"] {
            plane["applications"][0]["releases"][0]["state"] = json!(state);
            let report = Probe::Plane.parse(200, plane.clone());
            assert_eq!(report["applications"][0]["release"], 0);
            assert_eq!(application_targets(&report).unwrap(), [("cloud", "hanzo")]);
            assert!(render_gitops_lines(&report)[1].contains("none"));
        }
        plane["applications"][0]["releases"][0]["current"] = json!(true);
        assert!(Probe::Plane
            .parse(200, plane.clone())
            .get("error")
            .is_some());
        plane["applications"][0]["releases"] = json!([]);
        assert!(Probe::Plane.parse(200, plane).get("error").is_some());
    }

    #[test]
    fn deploy_reply_binds_the_compiled_target_kind_and_sql_release() {
        // Contract from apps/deploy/adapt_test.go, client.DeployApplyOut.
        let image = json!({
            "app":"acme-api", "namespace":"tenant-acme", "kind":"image",
            "state":"pending", "release":1, "objects":4
        });
        let check = |body: &Value| deployment(body, "api", Some("tenant-acme"), "image");
        assert_eq!(check(&image).unwrap().objects, 4);
        assert!(check(&json!({"status":"ok","data":image})).is_ok());
        assert!(check(&json!({})).is_err());
        assert!(check(&json!({"status":"failed","data":image})).is_err());
        for (field, bad) in [
            ("release", json!(0)),
            ("objects", json!(0)),
            ("kind", json!("fn")),
            ("app", json!("acme-other")),
            ("namespace", json!("tenant-other")),
            ("state", json!("failed")),
            ("partial", json!(true)),
        ] {
            let mut row = image.clone();
            row[field] = bad;
            assert!(check(&row).is_err());
        }
        assert_eq!(target_app("ml-acme--research", "api"), "acme-api");
        assert_eq!(target_app("hanzo", "api"), "api");
        let long = "a".repeat(63);
        assert_eq!(
            target_app("tenant-acme", &long),
            "acme-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-eb6e6d31"
        );
        let mut mismatch = image.clone();
        mismatch["app"] = json!("other-api");
        mismatch["namespace"] = json!("tenant-other");
        assert!(check(&mismatch).is_err());
    }

    #[test]
    fn adoption_needs_a_current_live_release_and_can_advance_its_number() {
        let release = json!({"number":2, "state":"live", "current":true,
            "author":"operator","createdAt":"2026-12-28T17:00:00Z","images":[]});
        assert_eq!(adopted(&release).unwrap(), 2);
        assert!(adopted(&json!({})).is_err());
        for (key, bad) in [
            ("current", json!(false)),
            ("number", json!(0)),
            ("state", json!("pending")),
        ] {
            let mut invalid = release.clone();
            invalid[key] = bad;
            assert!(adopted(&invalid).is_err());
        }
    }

    #[test]
    fn batch_targets_only_sql_applications_in_the_inventory_namespace() {
        let mut app = json!({
            "apiVersion":"argoproj.io/v1alpha1","kind":"Application",
            "metadata":{"name":"cloud","namespace":"hanzo"},
            "status":{"sync":{"status":"Unknown","revision":"0"},
                      "health":{"status":"Unknown"}}
        });
        let matches = |v: &Value| sync_report(v, "cloud", Some("hanzo")).is_ok();
        assert!(matches(&app));
        let meta = app["metadata"].clone();
        for (key, value) in [
            ("uid", json!("u1")),
            ("labels", json!({"hanzo.ai/site":"cloud"})),
            ("namespace", json!("other")),
            ("name", json!("other")),
        ] {
            app["metadata"] = meta.clone();
            app["metadata"][key] = value;
            assert!(!matches(&app));
        }
        app["metadata"] = meta;
        for revision in [json!("v1"), json!("-1"), json!(null)] {
            app["status"]["sync"]["revision"] = revision;
            assert!(!matches(&app));
        }
    }

    #[test]
    fn sync_identifies_the_returned_application_without_asserting_completion() {
        let mut app = json!({
            "apiVersion":"argoproj.io/v1alpha1","kind":"Application",
            "metadata":{"name":"cloud","namespace":"hanzo"},
            "status":{"sync":{"status":"OutOfSync","revision":"1"},
                      "health":{"status":"Degraded"},"resources":[]}
        });
        let check =
            |v: &Value| sync_report(v, "cloud", Some("hanzo")).map(|(s, _, _)| s.to_owned());
        assert_eq!(check(&app).unwrap(), "OutOfSync");
        assert!(check(&json!({})).is_err());
        assert!(sync_report(&app, "other", None).is_err());
        assert!(sync_report(&app, "cloud", Some("other")).is_err());
        app["metadata"]["labels"] = json!({"hanzo.ai/instance":"cloud"});
        assert!(check(&app).is_err());
        app["status"]["sync"] = json!({"status":"Unknown"});
        // A direct App CR sync can have no observed revision.
        assert_eq!(
            sync_report(&app, "cloud", None).unwrap(),
            ("Unknown", "", "Degraded")
        );
        app["status"]["sync"] = Value::Null;
        assert!(sync_report(&app, "cloud", None).is_err());
    }

    #[test]
    fn supports_raw_and_enveloped_sql_inventory() {
        let h = Probe::Health.parse(200, json!({"status":"ok","data":healthy()}));
        let g = Probe::Plane.parse(200, inventory());
        assert_eq!(g, inventory());
        assert_eq!(h, healthy());
        assert_eq!(health_line(&h), "cd health: ok (k8s=true crd=true)");
        assert!(require_reads(&[(Probe::Health, &h), (Probe::Plane, &g)]).is_ok());
        assert_eq!(application_targets(&g).unwrap(), [("cloud", "hanzo")]);
        let empty = Probe::Plane.parse(200, json!({"status":"success","data":{"applications":[]}}));
        assert_eq!(empty, json!({"applications":[]}));
        assert!(application_targets(&empty).unwrap().is_empty());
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
            assert!(application_targets(&g).is_err());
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
            assert!(application_targets(&Probe::Plane.parse(200, data)).is_err());
        }
    }

    #[test]
    fn reject_ambiguous_names_before_any_reconcile() {
        let mut doc = inventory();
        let mut app = doc["applications"][0].clone();
        app["namespace"] = json!("other");
        doc["applications"].as_array_mut().unwrap().push(app);
        assert!(application_targets(&Probe::Plane.parse(200, doc)).is_err());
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
        assert!(application_targets(&Probe::Plane.parse(200, doc.clone())).is_err());
        doc["applications"][0]["release"] = json!(2);
        assert_eq!(Probe::Plane.parse(200, doc.clone()), doc);
        doc["applications"][0]["releases"][0]["current"] = Value::Null;
        assert!(application_targets(&Probe::Plane.parse(200, doc)).is_err());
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
