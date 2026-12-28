//! `hanzo cd` — production Hanzo CD operations over `/v1/cd/*` (and `/v1/platform/apps/{app}/diff`).
//!
//! Covers the operator CD operations (`status`, `gitops`, `sync`, `rollback`, `reconcile`, `diff`)
//! alongside the generated `/v1/cd/*` read commands absorbed onto `hanzo cd`
//! (`applications`, `clusters`, `health`, `live`, `projects`, `release`).
//!
//! Every request goes through `product::Seam` against `api.hanzo.ai` using the caller's IAM
//! identity (e.g. `--as admin`) — zero direct kubeconfig or `:6443` access.

use anyhow::{anyhow, bail, Result};
use hanzo_client::{Method, Reply};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands::product::{envelope_error, Seam};
use crate::commands::status::reason;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

const HEALTH_ROUTE: &str = "/v1/cd/health";
const GITOPS_ROUTE: &str = "/v1/cd";
const RECONCILE_ROUTE: &str = "/v1/cd/reconcile";

/// Validate a Kubernetes DNS-1123 application label (matches cloud's `appNameRE`).
pub(crate) fn validate_app_name(raw: &str) -> Result<&str> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 63 {
        bail!("application name must be 1..=63 characters (DNS-1123 label)");
    }
    let bytes = name.as_bytes();
    let edge_ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !edge_ok(bytes[0]) || !edge_ok(bytes[bytes.len() - 1]) {
        bail!("invalid application name `{name}`: must start and end with lowercase alphanumeric");
    }
    if !bytes.iter().all(|&b| edge_ok(b) || b == b'-') {
        bail!("invalid application name `{name}`: only lowercase letters, digits, and `-` allowed");
    }
    Ok(name)
}

/// Validate a revision string (commit SHA / release id) before sending.
pub(crate) fn validate_revision(raw: &str) -> Result<&str> {
    let rev = raw.trim();
    if rev.is_empty() || rev.len() > 128 {
        bail!("revision must be 1..=128 characters");
    }
    if rev.contains('/')
        || rev.contains('\\')
        || rev.contains("..")
        || rev.contains('?')
        || rev.contains('#')
        || rev.chars().any(char::is_whitespace)
    {
        bail!("invalid revision `{rev}`");
    }
    Ok(rev)
}

fn sync_path(name: &str) -> Result<String> {
    Ok(format!(
        "/v1/cd/applications/{}/sync",
        validate_app_name(name)?
    ))
}

fn diff_path(app: &str) -> Result<String> {
    Ok(format!(
        "/v1/platform/apps/{}/diff",
        validate_app_name(app)?
    ))
}

async fn open(cfg: &mut Config) -> Result<Seam> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND)
        .await
        .map_err(|_| anyhow!("Could not open the Hanzo IAM session for CD"))?;
    if seam.token.is_empty() {
        bail!("{}", crate::commands::status::SIGNED_OUT);
    }
    Ok(seam)
}

async fn call(
    seam: &Seam,
    method: Method,
    path: &str,
    query: &[String],
    body: Option<Value>,
) -> std::result::Result<Value, String> {
    let Reply { status, body } = seam
        .send(method, path, query, body)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if !(200..300).contains(&status) {
        return Err(reason(status, &body));
    }
    match envelope_error(&body) {
        Some(msg) => Err(msg),
        None => Ok(body),
    }
}

// The health endpoint probes the tenant App CRD. The independently scoped
// GitOps endpoint observes CD Applications (or the embedded reconciler).
// Neither result establishes what the other endpoint would have returned.
#[derive(Clone, Copy)]
enum Probe {
    Health,
    GitOps,
}

impl Probe {
    fn route(self) -> &'static str {
        match self {
            Self::Health => HEALTH_ROUTE,
            Self::GitOps => GITOPS_ROUTE,
        }
    }

    async fn read(self, seam: &Seam) -> Value {
        match seam.send(Method::GET, self.route(), &[], None).await {
            Ok(Reply { status, body }) => self.parse(status, body),
            Err(_) => json!({"error": "CD request failed before a response was received"}),
        }
    }

    fn parse(self, status: u16, mut body: Value) -> Value {
        let degraded = matches!(self, Self::Health) && status == 503;
        if status != 200 && !degraded {
            return json!({"error": format!("CD request failed (HTTP {status})")});
        }
        // A raw response and a successful /v1 envelope are both supported.
        // Never pass through an upstream diagnostic, even with HTTP 200.
        if let Some(obj) = body.as_object_mut() {
            if obj.contains_key("data") {
                if obj
                    .keys()
                    .any(|k| !matches!(k.as_str(), "status" | "data" | "msg" | "code"))
                    || !matches!(
                        obj.get("status").and_then(Value::as_str),
                        Some("ok" | "success")
                    )
                {
                    return json!({"error": "CD response envelope was not successful"});
                }
                body = body["data"].take();
            }
        }
        if ["error", "fault", "sourceErr", "unavailable"]
            .iter()
            .any(|key| body.get(*key).is_some())
            || body.get("stale").is_some_and(|v| v != false)
        {
            return json!({"error": format!("CD report is unavailable (HTTP {status})")});
        }
        match self {
            Self::Health => health_read(status, &body),
            Self::GitOps => gitops_read(body),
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

// Mirror apps/deploy/gitops.go. The application list and each history are
// always arrays, including for newly registered applications. A missing
// automation flag is not evidence of a manual deployment policy.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Application {
    name: String,
    namespace: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    project: String,
    #[serde(default, rename = "repoURL", skip_serializing_if = "String::is_empty")]
    repo_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    target_revision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    revision: String,
    sync: String,
    health: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reconciled_at: String,
    automated: bool,
    self_heal: bool,
    resources: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<Operation>,
    history: Vec<Deployment>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Operation {
    phase: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    started_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    finished_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    revision: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Deployment {
    id: i64,
    revision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    started_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    deployed_at: String,
    automated: bool,
}

#[derive(Deserialize)]
struct Inventory {
    installed: bool,
    #[serde(default)]
    reason: String,
    applications: Vec<Application>,
}

fn gitops_read(body: Value) -> Value {
    if body.get("status").is_some() {
        return json!({"error": "Unexpected CD inventory status"});
    }
    let Ok(mut inventory) = serde_json::from_value::<Inventory>(body) else {
        return json!({"error":"Invalid CD inventory"});
    };
    if !inventory.installed {
        if inventory.applications.is_empty() && !inventory.reason.trim().is_empty() {
            return json!({"installed":false, "applications":[], "error":"Hanzo CD is not installed"});
        }
        return json!({"error":"Inconsistent CD installation report"});
    }
    if !inventory.reason.is_empty() {
        return json!({"error":"Inconsistent CD installation report"});
    }
    let mut identities = std::collections::HashSet::new();
    for app in &mut inventory.applications {
        if app.name.trim().is_empty()
            || !identities.insert((&app.namespace, &app.name))
            || [
                &app.name,
                &app.namespace,
                &app.project,
                &app.sync,
                &app.health,
                &app.revision,
                &app.reconciled_at,
            ]
            .iter()
            .any(|v| v.chars().any(char::is_control))
        {
            return json!({"error":"Invalid or duplicate CD application"});
        }
        // A server message can include a failed remote request. Its phase and
        // revision remain independently useful to an operator.
        if let Some(op) = &mut app.operation {
            if op.phase.trim().is_empty() {
                return json!({"error":"Missing CD operation phase"});
            }
            if op.phase != "Succeeded" {
                op.message.clear();
            }
        }
        let address = app
            .repo_url
            .split_once("://")
            .map_or(app.repo_url.as_str(), |(_, s)| s);
        if app.repo_url.contains(['?', '#'])
            || app.repo_url.chars().any(char::is_control)
            || address
                .rsplit_once('@')
                .is_some_and(|(user, _)| user != "git")
        {
            app.repo_url.clear();
        }
    }
    json!({"installed":true,"applications":inventory.applications})
}

fn short_rev(rev: &str) -> &str {
    if rev.is_empty() {
        "-"
    } else {
        rev.char_indices()
            .nth(9)
            .map_or(rev, |(end, _)| &rev[..end])
    }
}

fn render_gitops_lines(gitops: &Value) -> Vec<String> {
    if let Some(issue) = gitops["error"].as_str() {
        return vec![format!("CD inventory unavailable ({issue})")];
    }
    let Some(apps) = gitops["applications"]
        .as_array()
        .filter(|_| gitops["installed"] == true)
    else {
        return vec!["CD inventory unavailable".to_string()];
    };
    if apps.is_empty() {
        return vec!["No Hanzo CD Applications found.".to_string()];
    }
    let mut lines = Vec::with_capacity(apps.len() + 1);
    lines.push(format!(
        "{:<20} {:<16} {:<10} {:<10} {:<6} {:<10} {:<20} {}",
        "NAME", "PROJECT", "SYNC", "HEALTH", "AUTO", "REVISION", "RECONCILED", "REPO"
    ));
    for app in apps {
        let s = |k: &str| app.get(k).and_then(Value::as_str).unwrap_or("");
        let auto = match (app["automated"].as_bool(), app["selfHeal"].as_bool()) {
            (Some(true), Some(true)) => "auto+h",
            (Some(true), Some(false)) => "auto",
            (Some(false), Some(_)) => "manual",
            _ => "?",
        };
        let sync = match s("sync") {
            "" => "-",
            v => v,
        };
        let health = match s("health") {
            "" => "-",
            v => v,
        };
        let reconciled = match s("reconciledAt") {
            "" => "-",
            v => v,
        };
        lines.push(format!(
            "{:<20} {:<16} {:<10} {:<10} {:<6} {:<10} {:<20} {}",
            s("name"),
            s("project"),
            sync,
            health,
            auto,
            short_rev(s("revision")),
            reconciled,
            s("repoURL"),
        ));
    }
    lines
}

fn health_line(health: &Value) -> String {
    if let Some(issue) = health["error"].as_str() {
        format!("deploy health: unavailable ({issue})")
    } else {
        format!(
            "deploy health: {} (k8s={} crd={})",
            health["status"].as_str().unwrap_or("unknown"),
            health["k8s"],
            health["crd"]
        )
    }
}

/// Rendering and exit status use the same checked responses in both modes.
/// Preserve a successful half for diagnosis when its peer is unavailable.
fn require_reads(reads: &[(Probe, &Value)]) -> Result<()> {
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

/// `hanzo cd status [--json]` — delivery plane health + GitOps Application inventory.
pub async fn status(cfg: &mut Config, json_out: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let (health, gitops) = tokio::join!(Probe::Health.read(&seam), Probe::GitOps.read(&seam),);
    if json_out {
        let doc = json!({"health":health,"gitops":gitops});
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else {
        println!("{}", health_line(&health));
        for line in render_gitops_lines(&gitops) {
            println!("{line}");
        }
    }
    require_reads(&[(Probe::Health, &health), (Probe::GitOps, &gitops)])
}

/// `hanzo cd gitops [--json]` — list Hanzo CD Applications from `GET /v1/cd`.
pub async fn gitops(cfg: &mut Config, json_out: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let data = Probe::GitOps.read(&seam).await;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        for line in render_gitops_lines(&data) {
            println!("{line}");
        }
    }
    require_reads(&[(Probe::GitOps, &data)])
}

/// `hanzo cd sync <name> [--revision <rev>] [--json]` — trigger a sync (or rollback when `--revision` is set).
pub async fn sync(
    cfg: &mut Config,
    name: &str,
    revision: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let path = sync_path(name)?;
    let body = match revision {
        Some(r) => json!({ "revision": validate_revision(r)? }),
        None => json!({}),
    };
    let seam = open(cfg).await?;
    let data = call(&seam, Method::POST, &path, &[], Some(body))
        .await
        .map_err(|e| anyhow!("POST {path}: {e}"))?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        let sync_status = data
            .pointer("/status/sync/status")
            .and_then(Value::as_str)
            .unwrap_or("queued");
        let rev = data
            .pointer("/status/sync/revision")
            .and_then(Value::as_str)
            .unwrap_or("");
        let health = data
            .pointer("/status/health/status")
            .and_then(Value::as_str)
            .unwrap_or("-");
        println!(
            "sync requested: {name} (sync={sync_status} health={health} rev={})",
            short_rev(rev)
        );
    }
    Ok(())
}

/// `hanzo cd rollback <name> <revision> [--json]` — roll back an application or site to a recorded revision.
pub async fn rollback(cfg: &mut Config, name: &str, revision: &str, json_out: bool) -> Result<()> {
    let rev = validate_revision(revision)?;
    sync(cfg, name, Some(rev), json_out).await
}

/// `hanzo cd reconcile [--source <name>] [--json]` — run the embedded GitOps reconciler.
pub async fn reconcile(cfg: &mut Config, source: Option<&str>, json_out: bool) -> Result<()> {
    let mut query = Vec::new();
    let body = match source {
        Some(s) => {
            let valid = validate_app_name(s)?;
            query.push(format!("source={valid}"));
            json!({ "source": valid })
        }
        None => json!({}),
    };
    let seam = open(cfg).await?;
    let data = call(&seam, Method::POST, RECONCILE_ROUTE, &query, Some(body))
        .await
        .map_err(|e| anyhow!("POST {RECONCILE_ROUTE}: {e}"))?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        let instance = data
            .get("instance")
            .and_then(Value::as_str)
            .unwrap_or("hanzo-cd");
        let rev = data.get("revision").and_then(Value::as_str).unwrap_or("");
        let synced = data.get("synced").and_then(Value::as_i64).unwrap_or(0);
        let pruned = data.get("pruned").and_then(Value::as_i64).unwrap_or(0);
        let failed = data.get("failed").and_then(Value::as_i64).unwrap_or(0);
        println!(
            "reconciled {instance} rev={} synced={synced} pruned={pruned} failed={failed}",
            short_rev(rev)
        );
    }
    Ok(())
}

/// `hanzo cd diff <app> [--json]` — inspect live vs desired manifest drift for a CD Application.
pub async fn diff(cfg: &mut Config, app: &str, json_out: bool) -> Result<()> {
    let path = diff_path(app)?;
    let seam = open(cfg).await?;
    let data = call(&seam, Method::GET, &path, &[], None)
        .await
        .map_err(|e| anyhow!("GET {path}: {e}"))?;
    if json_out || !data.is_string() {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else if let Some(text) = data.as_str() {
        println!("{text}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_name_validation_matches_dns_1123() {
        for good in [
            "cloud",
            "universe-cd",
            "backup-lan",
            "site-my-app",
            "a",
            "a0",
        ] {
            assert_eq!(validate_app_name(good).unwrap(), good);
        }
        for bad in ["", "-bad", "bad-", "Bad", "a/b", "../x", "a b", "a_b"] {
            assert!(
                validate_app_name(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn revision_validation_blocks_traversal() {
        assert_eq!(
            validate_revision("e8137ffb902c3df217864d251cb8cf2e8aff43a0").unwrap(),
            "e8137ffb902c3df217864d251cb8cf2e8aff43a0"
        );
        for bad in ["", "a/b", "..", "rev?x=1", "rev#1", "a b"] {
            assert!(
                validate_revision(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn paths_format_cleanly() {
        assert_eq!(
            sync_path("universe-cd").unwrap(),
            "/v1/cd/applications/universe-cd/sync"
        );
        assert_eq!(diff_path("cloud").unwrap(), "/v1/platform/apps/cloud/diff");
    }

    fn inventory() -> Value {
        json!({
            "installed": true,
            "applications": [{
                "name": "example",
                "namespace": "cd",
                "project": "research",
                "sync": "Synced",
                "health": "Healthy",
                "automated": true,
                "selfHeal": true,
                "revision": "d1e0071ba999999999",
                "reconciledAt": "2026-12-24T16:00:00Z",
                "repoURL": "ssh://git@example.org/research/example.git",
                "resources": 1,
                "history": [{"id":1,"revision":"d1e0071ba999999999","automated":true}]
            }]
        })
    }

    fn healthy() -> Value {
        json!({"service":"deploy","status":"ok","k8s":true,"crd":true})
    }

    #[test]
    fn raw_and_enveloped_success_keep_the_application_and_probe() {
        let h = Probe::Health.parse(200, healthy());
        let g = Probe::GitOps.parse(200, json!({"status":"ok","data":inventory()}));
        assert_eq!(h, healthy());
        assert_eq!(g, inventory());
        assert!(require_reads(&[(Probe::Health, &h), (Probe::GitOps, &g)]).is_ok());
        assert!(require_reads(&[(Probe::GitOps, &g)]).is_ok());
        assert_eq!(health_line(&h), "deploy health: ok (k8s=true crd=true)");
        let rows = render_gitops_lines(&g);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("NAME") && rows[0].contains("REVISION"));
        assert!(
            rows[1].contains("example")
                && rows[1].contains("auto+h")
                && rows[1].contains("d1e0071ba")
        );
        let empty = Probe::GitOps.parse(200, json!({"installed":true,"applications":[]}));
        assert!(require_reads(&[(Probe::GitOps, &empty)]).is_ok());
        assert_eq!(empty["applications"], json!([]));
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
            let g = Probe::GitOps.parse(gitops_status, inventory());
            let e = require_reads(&[(Probe::Health, &h), (Probe::GitOps, &g)]).unwrap_err();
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
    fn malformed_or_absent_inventory_fails_the_standalone_read() {
        for body in [
            json!({}),
            json!({"installed":true}),
            json!({"applications":[]}),
            json!({"installed":false,"applications":[],"reason":"private diagnostic"}),
            json!({"installed":false,"applications":[{}]}),
            json!({"installed":true,"applications":null}),
            json!({"installed":true,"reason":"private diagnostic","applications":[]}),
            json!({"status":"failed","data":inventory()}),
            json!({"installed":true,"applications":[null]}),
        ] {
            let g = Probe::GitOps.parse(200, body);
            assert!(require_reads(&[(Probe::GitOps, &g)]).is_err());
            assert!(!g.to_string().contains("private diagnostic"));
        }
        for key in [
            "name",
            "namespace",
            "automated",
            "selfHeal",
            "resources",
            "history",
            "sync",
            "health",
        ] {
            let mut body = inventory();
            body["applications"][0].as_object_mut().unwrap().remove(key);
            let g = Probe::GitOps.parse(200, body);
            assert!(require_reads(&[(Probe::GitOps, &g)]).is_err());
        }
    }

    #[test]
    fn application_observations_do_not_authorize_an_implicit_release() {
        let mut body = inventory();
        body["applications"][0]["operation"] =
            json!({"phase":"Failed","message":"private diagnostic"});
        body["applications"][0]["sync"] = json!("OutOfSync");
        body["applications"][0]["health"] = json!("Degraded");
        body["applications"][0]["repoURL"] = json!("https://example.org/?private diagnostic");
        let g = Probe::GitOps.parse(200, body);
        assert!(!g.to_string().contains("private diagnostic"));
        assert_eq!(g["applications"][0]["operation"]["phase"], "Failed");
        let table = render_gitops_lines(&g).join("\n");
        assert!(table.contains("OutOfSync") && table.contains("Degraded"));
        assert_eq!(short_rev("12345678é1"), "12345678é");
    }

    #[test]
    fn a_refusal_cannot_copy_the_upstream_response_into_any_diagnostic() {
        for endpoint in [Probe::Health, Probe::GitOps] {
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
        for (probe, report) in [(Probe::Health, healthy()), (Probe::GitOps, inventory())] {
            for key in ["error", "fault", "sourceErr", "unavailable", "stale"] {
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

    #[test]
    fn duplicate_application_identity_or_invalid_history_refuses_the_inventory() {
        let mut body = inventory();
        let app = body["applications"][0].clone();
        body["applications"].as_array_mut().unwrap().push(app);
        let duplicate = Probe::GitOps.parse(200, body.clone());
        assert!(require_reads(&[(Probe::GitOps, &duplicate)]).is_err());
        body["applications"][1]["namespace"] = json!("other");
        let distinct = Probe::GitOps.parse(200, body.clone());
        assert!(require_reads(&[(Probe::GitOps, &distinct)]).is_ok());
        body["applications"][0]["history"][0]["automated"] = Value::Null;
        let invalid = Probe::GitOps.parse(200, body);
        assert!(require_reads(&[(Probe::GitOps, &invalid)]).is_err());
    }
}
