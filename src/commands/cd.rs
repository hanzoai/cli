//! `hanzo cd` (alias `hanzo deploy`) — production Hanzo CD operations over `/v1/cd/*`.
//!
//! Covers the SQL-backed `/v1/cd` release engine (`status`, `gitops`, `deploy`, `releases`,
//! `adopt`, `sync`, `rollback`, `reconcile`, `diff`) alongside the generated `/v1/cd/*`
//! read commands absorbed onto `hanzo cd` (`applications`, `clusters`, `health`, `live`,
//! `projects`, `release`).
//!
//! Every request goes through `product::Seam` against `api.hanzo.ai` using the caller's IAM
//! identity (e.g. `--as admin`) — zero direct kubeconfig or `:6443` access.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use clap::Args;
use hanzo_client::{Method, Reply};
use serde_json::{json, Value};

use crate::commands::product::{envelope_error, Seam};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

mod read;
use read::{health_line, require_reads, Probe};

const HEALTH_ROUTE: &str = "/v1/cd/health";
const PLANE_ROUTE: &str = "/v1/cd";
const DEPLOY_ROUTE: &str = "/v1/cd/deploy";

/// Arguments for `hanzo cd deploy` (`POST /v1/cd/deploy`).
#[derive(Args, Debug, Clone)]
pub(crate) struct DeployArgs {
    /// Application slug (DNS-1123 label, e.g. `api`, `web`)
    pub name: String,
    /// Front-door workload kind: `image`, `fn`, `compose`, `chart`, or `k8s`
    #[arg(long, default_value = "image")]
    pub kind: String,
    /// OCI container image reference (required for `image` and `fn`)
    #[arg(long)]
    pub image: Option<String>,
    /// Container HTTP port
    #[arg(long)]
    pub port: Option<u16>,
    /// Desired replica count
    #[arg(long)]
    pub replicas: Option<u32>,
    /// Minimum replica floor for autoscaling
    #[arg(long)]
    pub min_scale: Option<u32>,
    /// Maximum replica ceiling for autoscaling (>0 enables HPA)
    #[arg(long)]
    pub max_scale: Option<u32>,
    /// Active ingress hostname (repeatable)
    #[arg(long = "host")]
    pub hosts: Vec<String>,
    /// Plain environment variable `KEY=VALUE` (repeatable)
    #[arg(long = "env")]
    pub env: Vec<String>,
    /// File path: compose YAML (`compose`), Helm values YAML or `.tgz` archive (`chart`), or K8s YAML (`k8s`)
    #[arg(long, short = 'f')]
    pub file: Option<String>,
    /// Optional Helm override values YAML file when `--file` is a `.tgz` chart archive
    #[arg(long)]
    pub values: Option<String>,
    /// Function runtime label (for `--kind fn`)
    #[arg(long)]
    pub runtime: Option<String>,
    /// Function handler name (for `--kind fn`)
    #[arg(long)]
    pub handler: Option<String>,
    /// Function HTTP route path (for `--kind fn`)
    #[arg(long)]
    pub route: Option<String>,
    /// Target namespace (platform SuperAdmin only; tenants always target `tenant-<org>`)
    #[arg(long)]
    pub namespace: Option<String>,
    /// IAM project slug (defaults to `default`)
    #[arg(long)]
    pub project: Option<String>,
    /// HTTP/HTTPS health probe URL watched during rollout (repeatable)
    #[arg(long = "probe")]
    pub probes: Vec<String>,
    /// Human-readable release note
    #[arg(long)]
    pub note: Option<String>,
    /// Source Git commit SHA
    #[arg(long)]
    pub commit: Option<String>,
    /// Print as JSON
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `hanzo cd adopt` (`POST /v1/cd/applications/{name}/adopt`).
#[derive(Args, Debug, Clone)]
pub(crate) struct AdoptArgs {
    /// Application name (DNS-1123 label, e.g. `cloud`)
    pub name: String,
    /// Kubernetes namespace where the live objects run
    #[arg(long)]
    pub namespace: String,
    /// Live object ref as `apiVersion:Kind:Name` (repeatable, e.g. `apps/v1:Deployment:cloud`)
    #[arg(long = "object", required = true)]
    pub objects: Vec<String>,
    /// HTTP/HTTPS health probe URL watched during future rollouts (repeatable)
    #[arg(long = "probe")]
    pub probes: Vec<String>,
    /// Print as JSON
    #[arg(long)]
    pub json: bool,
}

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

/// Validate a revision string (release number / commit SHA) before sending.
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

fn application_path(name: &str) -> Result<String> {
    Ok(format!("/v1/cd/applications/{}", validate_app_name(name)?))
}

fn sync_path(name: &str) -> Result<String> {
    Ok(format!("{}/sync", application_path(name)?))
}

fn releases_path(name: &str) -> Result<String> {
    Ok(format!(
        "/v1/cd/applications/{}/releases",
        validate_app_name(name)?
    ))
}

fn adopt_path(name: &str) -> Result<String> {
    Ok(format!(
        "/v1/cd/applications/{}/adopt",
        validate_app_name(name)?
    ))
}

fn diff_path(app: &str) -> Result<String> {
    Ok(format!(
        "/v1/platform/apps/{}/diff",
        validate_app_name(app)?
    ))
}

fn parse_object_ref(raw: &str) -> Result<Value> {
    let parts: Vec<&str> = raw.split(':').map(str::trim).collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        bail!("invalid --object `{raw}`: expected `apiVersion:Kind:Name` (e.g. `apps/v1:Deployment:cloud`)");
    }
    Ok(json!({
        "apiVersion": parts[0],
        "kind": parts[1],
        "name": validate_app_name(parts[2])?,
    }))
}

fn parse_env_pairs(pairs: &[String]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(pairs.len());
    for raw in pairs {
        let Some((k, v)) = raw.split_once('=') else {
            bail!("invalid --env `{raw}`: expected `KEY=VALUE`");
        };
        let key = k.trim();
        if key.is_empty() {
            bail!("invalid --env `{raw}`: empty key");
        }
        out.push(json!({ "name": key, "value": v }));
    }
    Ok(out)
}

fn build_deploy_payload(args: &DeployArgs) -> Result<Value> {
    let name = validate_app_name(&args.name)?;
    let kind = args.kind.trim().to_ascii_lowercase();
    let mut body = json!({
        "app": name,
        "kind": kind,
    });
    let obj = body.as_object_mut().expect("json object");
    if let Some(ns) = args
        .namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("namespace".into(), json!(validate_app_name(ns)?));
    }
    if let Some(proj) = args
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("project".into(), json!(proj));
    }
    if !args.probes.is_empty() {
        obj.insert("probe".into(), json!(args.probes));
    }
    if let Some(note) = args
        .note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("note".into(), json!(note));
    }
    if let Some(commit) = args
        .commit
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("commit".into(), json!(commit));
    }

    match kind.as_str() {
        "image" => {
            let image = args
                .image
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("--image is required for --kind image"))?;
            let mut spec = json!({ "image": image });
            let sm = spec.as_object_mut().expect("object");
            if let Some(p) = args.port {
                sm.insert("port".into(), json!(p));
            }
            if let Some(r) = args.replicas {
                sm.insert("replicas".into(), json!(r));
            }
            if let Some(min_s) = args.min_scale {
                sm.insert("minScale".into(), json!(min_s));
            }
            if let Some(max_s) = args.max_scale {
                sm.insert("maxScale".into(), json!(max_s));
            }
            if !args.hosts.is_empty() {
                sm.insert("hosts".into(), json!(args.hosts));
            }
            if !args.env.is_empty() {
                sm.insert("env".into(), json!(parse_env_pairs(&args.env)?));
            }
            obj.insert("image".into(), spec);
        }
        "fn" => {
            let image = args
                .image
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("--image is required for --kind fn"))?;
            let mut spec = json!({ "image": image });
            let sm = spec.as_object_mut().expect("object");
            if let Some(p) = args.port {
                sm.insert("port".into(), json!(p));
            }
            if let Some(min_s) = args.min_scale {
                sm.insert("minScale".into(), json!(min_s));
            }
            if let Some(max_s) = args.max_scale {
                sm.insert("maxScale".into(), json!(max_s));
            }
            if let Some(rt) = &args.runtime {
                sm.insert("runtime".into(), json!(rt));
            }
            if let Some(h) = &args.handler {
                sm.insert("handler".into(), json!(h));
            }
            if let Some(r) = &args.route {
                sm.insert("route".into(), json!(r));
            }
            if !args.hosts.is_empty() {
                sm.insert("hosts".into(), json!(args.hosts));
            }
            if !args.env.is_empty() {
                sm.insert("env".into(), json!(parse_env_pairs(&args.env)?));
            }
            obj.insert("fn".into(), spec);
        }
        "compose" => {
            let path = args
                .file
                .as_deref()
                .ok_or_else(|| anyhow!("--file <compose.yml> is required for --kind compose"))?;
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("read compose file `{path}`"))?;
            obj.insert("compose".into(), json!(raw));
        }
        "chart" => {
            let mut chart = serde_json::Map::new();
            if let Some(path) = args.file.as_deref() {
                if path.ends_with(".tgz") || path.ends_with(".tar.gz") {
                    let bytes = std::fs::read(path)
                        .with_context(|| format!("read chart archive `{path}`"))?;
                    chart.insert(
                        "archive".into(),
                        json!(base64::engine::general_purpose::STANDARD.encode(bytes)),
                    );
                } else {
                    let raw = std::fs::read_to_string(path)
                        .with_context(|| format!("read chart values `{path}`"))?;
                    chart.insert("values".into(), json!(raw));
                }
            }
            if let Some(vpath) = args.values.as_deref() {
                let raw = std::fs::read_to_string(vpath)
                    .with_context(|| format!("read override values `{vpath}`"))?;
                chart.insert("values".into(), json!(raw));
            }
            if chart.is_empty() {
                bail!("--file <values.yaml|chart.tgz> or --values <values.yaml> is required for --kind chart");
            }
            obj.insert("chart".into(), Value::Object(chart));
        }
        "k8s" => {
            let path = args
                .file
                .as_deref()
                .ok_or_else(|| anyhow!("--file <manifest.yaml> is required for --kind k8s"))?;
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("read Kubernetes manifest `{path}`"))?;
            obj.insert("manifests".into(), json!(raw));
        }
        other => {
            bail!("unsupported --kind `{other}`: expected one of image, fn, compose, chart, k8s")
        }
    }

    Ok(body)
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
        .map_err(|_| "CD request failed before a response was received".to_owned())?;
    if !(200..300).contains(&status) {
        return Err(format!("CD request failed (HTTP {status})"));
    }
    match envelope_error(&body) {
        Some(_) => Err("CD request was refused".to_owned()),
        None => Ok(body),
    }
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

fn render_gitops_lines(plane: &Value) -> Vec<String> {
    if let Some(issue) = plane["error"].as_str() {
        return vec![format!("CD inventory unavailable ({issue})")];
    }
    let Some(apps) = plane["applications"].as_array() else {
        return vec!["CD inventory unavailable".to_owned()];
    };
    if apps.is_empty() {
        return vec!["No Hanzo CD applications registered.".to_string()];
    }
    let mut lines = Vec::with_capacity(apps.len() + 1);
    lines.push(format!(
        "{:<24} {:<18} {:<8} {:<10} {:<12} {:<20} {}",
        "NAME", "NAMESPACE", "RELEASE", "SYNC", "HEALTH", "CHECKED", "REASON"
    ));
    for app in apps {
        let s = |k: &str| app.get(k).and_then(Value::as_str).unwrap_or("");
        let ns = match s("namespace") {
            "" => match s("project") {
                "" => "-",
                v => v,
            },
            v => v,
        };
        let release = app
            .get("release")
            .and_then(Value::as_i64)
            .map(|n| {
                if n == 0 {
                    "none".to_owned()
                } else {
                    format!("r{n}")
                }
            })
            .unwrap_or_else(|| short_rev(s("revision")).to_string());
        let sync = match s("sync") {
            "" => "-",
            v => v,
        };
        let health = match s("health") {
            "" => "-",
            v => v,
        };
        let checked = match s("checkedAt") {
            "" => match s("reconciledAt") {
                "" => "-",
                v => v,
            },
            v => v,
        };
        let reason_str = s("reason");
        lines.push(format!(
            "{:<24} {:<18} {:<8} {:<10} {:<12} {:<20} {}",
            s("name"),
            ns,
            release,
            sync,
            health,
            checked,
            reason_str,
        ));
    }
    lines
}

fn render_releases_lines(doc: &Value) -> Vec<String> {
    let releases = doc
        .get("releases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if releases.is_empty() {
        return vec!["No releases recorded.".to_string()];
    }
    let mut lines = Vec::with_capacity(releases.len() + 1);
    lines.push(format!(
        "{:<8} {:<11} {:<8} {:<14} {:<10} {:<20} {}",
        "RELEASE", "STATE", "CURRENT", "AUTHOR", "COMMIT", "CREATED", "NOTE"
    ));
    for rel in &releases {
        let s = |k: &str| rel.get(k).and_then(Value::as_str).unwrap_or("");
        let num = rel.get("number").and_then(Value::as_i64).unwrap_or(0);
        let cur = if rel.get("current").and_then(Value::as_bool).unwrap_or(false) {
            "*"
        } else {
            ""
        };
        let note = match (s("note"), s("reason")) {
            (n, "") => n.to_string(),
            ("", r) => r.to_string(),
            (n, r) => format!("{n} ({r})"),
        };
        lines.push(format!(
            "{:<8} {:<11} {:<8} {:<14} {:<10} {:<20} {}",
            format!("r{num}"),
            s("state"),
            cur,
            s("author"),
            short_rev(s("commit")),
            s("createdAt"),
            note,
        ));
    }
    lines
}

impl Probe {
    async fn read(self, seam: &Seam) -> Value {
        match seam.send(Method::GET, self.route(), &[], None).await {
            Ok(Reply { status, body }) => self.parse(status, body),
            Err(_) => json!({"error": "CD request failed before a response was received"}),
        }
    }
}

/// `hanzo cd status [--json]` — delivery plane health + SQL-backed application inventory.
pub async fn status(cfg: &mut Config, json_out: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let (health, plane) = tokio::join!(Probe::Health.read(&seam), Probe::Plane.read(&seam),);
    if json_out {
        let doc = json!({"health":health,"cd":plane});
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else {
        println!("{}", health_line(&health));
        for line in render_gitops_lines(&plane) {
            println!("{line}");
        }
    }
    require_reads(&[(Probe::Health, &health), (Probe::Plane, &plane)])
}

/// `hanzo cd gitops [--json]` — list Hanzo CD Applications from `GET /v1/cd`.
pub async fn gitops(cfg: &mut Config, json_out: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let data = Probe::Plane.read(&seam).await;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        for line in render_gitops_lines(&data) {
            println!("{line}");
        }
    }
    require_reads(&[(Probe::Plane, &data)])
}

/// `hanzo cd deploy <name> ...` — compile and queue a release via `POST /v1/cd/deploy`.
pub async fn deploy(cfg: &mut Config, args: DeployArgs) -> Result<()> {
    let body = build_deploy_payload(&args)?;
    let seam = open(cfg).await?;
    let data = call(&seam, Method::POST, DEPLOY_ROUTE, &[], Some(body))
        .await
        .map_err(|e| anyhow!("POST {DEPLOY_ROUTE}: {e}"))?;
    let read::Deployment {
        app,
        namespace: ns,
        kind,
        release: rel,
        state,
        objects: objs,
    } = read::deployment(&data, &args.name, args.namespace.as_deref(), &args.kind)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        println!(
            "queued release r{rel} for {app} in {ns} (kind={kind} state={state} objects={objs})"
        );
    }
    Ok(())
}

/// `hanzo cd releases <name> [--json]` — list release history from `GET /v1/cd/applications/{name}/releases`.
pub async fn releases(cfg: &mut Config, name: &str, json_out: bool) -> Result<()> {
    let path = releases_path(name)?;
    let seam = open(cfg).await?;
    let data = call(&seam, Method::GET, &path, &[], None)
        .await
        .map_err(|e| anyhow!("GET {path}: {e}"))?;
    let data = read::release_history(data, name.trim())?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        for line in render_releases_lines(&data) {
            println!("{line}");
        }
    }
    Ok(())
}

/// `hanzo cd adopt <name> --namespace <ns> --object <apiVersion:Kind:Name>...` — adopt live objects into `/v1/cd`.
pub async fn adopt(cfg: &mut Config, args: AdoptArgs) -> Result<()> {
    let path = adopt_path(&args.name)?;
    let ns = validate_app_name(&args.namespace)?;
    let objects: Vec<Value> = args
        .objects
        .iter()
        .map(|s| parse_object_ref(s))
        .collect::<Result<_>>()?;
    let mut body = json!({
        "namespace": ns,
        "objects": objects,
    });
    if !args.probes.is_empty() {
        body.as_object_mut()
            .expect("object")
            .insert("probe".into(), json!(args.probes));
    }
    let seam = open(cfg).await?;
    let data = call(&seam, Method::POST, &path, &[], Some(body))
        .await
        .map_err(|e| anyhow!("POST {path}: {e}"))?;
    let num = read::adopted(&data)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
        println!("adopted {} in {ns} as release r{num} (live)", args.name);
    }
    Ok(())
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
    let (sync_status, rev, health) = read::sync_report(&data, name, None)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&data)?);
    } else {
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

/// `hanzo cd reconcile [--source <name>] [--json]` — nudge `/v1/cd` reconciliation via `POST /v1/cd/applications/{name}/sync`.
pub async fn reconcile(cfg: &mut Config, source: Option<&str>, json_out: bool) -> Result<()> {
    if let Some(name) = source {
        return sync(cfg, name, None, json_out).await;
    }
    let seam = open(cfg).await?;
    let plane = Probe::Plane.read(&seam).await;
    require_reads(&[(Probe::Plane, &plane)])?;
    let apps = read::application_targets(&plane)?;
    if apps.is_empty() {
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "reconciled": [] }))?
            );
        } else {
            println!("No Hanzo CD applications to reconcile.");
        }
        return Ok(());
    }
    // Name resolution prefers an App CR over a CD record. Check the whole
    // inventory before the first write, then bind each write to its CD target.
    for &(app, ns) in &apps {
        let path = application_path(app)?;
        let detail = call(&seam, Method::GET, &path, &[], None)
            .await
            .map_err(|e| anyhow!("GET {path}: {e}. No sync requested."))?;
        read::sync_report(&detail, app, Some(ns))
            .map_err(|_| anyhow!("Cannot confirm CD application {ns}/{app}. No sync requested."))?;
    }
    let mut results = Vec::with_capacity(apps.len());
    for &(app, ns) in &apps {
        let path = sync_path(app)?;
        let body = json!({ "expectedCDNamespace": ns });
        let result = call(&seam, Method::POST, &path, &[], Some(body))
            .await
            .and_then(|v| {
                read::sync_report(&v, app, Some(ns))
                    .map(|(status, _, _)| json!({ "app": app, "ok": true, "status": status }))
                    .map_err(|err| err.to_string())
            });
        results.push(result.unwrap_or_else(|e| json!({ "app": app, "ok": false, "error": e })));
    }
    let failed = results.iter().any(|r| r["ok"] != true);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "reconciled": results }))?
        );
    } else {
        let ok = results
            .iter()
            .filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true))
            .count();
        println!(
            "nudged /v1/cd leader for {ok}/{} application(s)",
            apps.len()
        );
    }
    if failed {
        bail!("one or more CD applications could not be reconciled");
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
        assert_eq!(validate_revision("3").unwrap(), "3");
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
            application_path("cloud").unwrap(),
            "/v1/cd/applications/cloud"
        );
        assert!(application_path("cloud/sync").is_err());
        assert_eq!(
            sync_path("universe-cd").unwrap(),
            "/v1/cd/applications/universe-cd/sync"
        );
        assert_eq!(
            releases_path("cloud").unwrap(),
            "/v1/cd/applications/cloud/releases"
        );
        assert_eq!(
            adopt_path("cloud").unwrap(),
            "/v1/cd/applications/cloud/adopt"
        );
        assert_eq!(diff_path("cloud").unwrap(), "/v1/platform/apps/cloud/diff");
    }

    #[test]
    fn render_gitops_formats_sql_cd_plane_and_empty() {
        // Real SQL-backed GET /v1/cd empty plane must NOT claim "CD not installed".
        let empty = render_gitops_lines(&json!({ "applications": [] }));
        assert_eq!(empty, vec!["No Hanzo CD applications registered."]);

        // Legacy explicit uninstalled shape still handled cleanly.
        let uninstalled = render_gitops_lines(&Probe::Plane.parse(
            200,
            json!({ "installed": false, "reason": "no CRD", "applications": [] }),
        ));
        assert_eq!(
            uninstalled,
            vec!["CD inventory unavailable (Hanzo CD is not installed)"]
        );

        // Real SQL-backed GET /v1/cd CDPlane rows.
        let rows = render_gitops_lines(&json!({
            "applications": [{
                "name": "cloud",
                "namespace": "hanzo",
                "release": 4,
                "sync": "Synced",
                "health": "Healthy",
                "checkedAt": "2026-12-28T17:00:00Z",
                "probe": ["https://api.hanzo.ai/health"],
                "releases": []
            }]
        }));
        assert_eq!(rows.len(), 2);
        assert!(
            rows[0].contains("NAME")
                && rows[0].contains("NAMESPACE")
                && rows[0].contains("RELEASE")
        );
        assert!(
            rows[1].contains("cloud")
                && rows[1].contains("hanzo")
                && rows[1].contains("r4")
                && rows[1].contains("Synced")
        );
    }

    #[test]
    fn render_releases_formats_history() {
        let rows = render_releases_lines(&json!({
            "name": "cloud",
            "releases": [{
                "number": 2,
                "state": "live",
                "current": true,
                "author": "z",
                "commit": "44cefd58b9abcdef",
                "createdAt": "2026-12-28T17:00:00Z",
                "note": "deploy (image)"
            }]
        }));
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("RELEASE") && rows[0].contains("STATE"));
        assert!(
            rows[1].contains("r2")
                && rows[1].contains("live")
                && rows[1].contains('*')
                && rows[1].contains("44cefd58b")
        );
    }

    #[test]
    fn build_deploy_payload_handles_image_and_fn_and_rejects_bad_kind() {
        let img = build_deploy_payload(&DeployArgs {
            name: "api".into(),
            kind: "image".into(),
            image: Some("ghcr.io/acme/api:v1".into()),
            port: Some(8080),
            replicas: Some(2),
            min_scale: None,
            max_scale: None,
            hosts: vec!["api.acme.dev".into()],
            env: vec!["LOG_LEVEL=info".into()],
            file: None,
            values: None,
            runtime: None,
            handler: None,
            route: None,
            namespace: None,
            project: Some("web".into()),
            probes: vec!["https://api.acme.dev/health".into()],
            note: Some("release v1".into()),
            commit: Some("deadbeef".into()),
            json: false,
        })
        .unwrap();
        assert_eq!(img["app"], "api");
        assert_eq!(img["kind"], "image");
        assert_eq!(img["image"]["image"], "ghcr.io/acme/api:v1");
        assert_eq!(img["image"]["port"], 8080);
        assert_eq!(img["image"]["env"][0]["name"], "LOG_LEVEL");

        let fn_doc = build_deploy_payload(&DeployArgs {
            name: "hello".into(),
            kind: "fn".into(),
            image: Some("ghcr.io/acme/hello:v1".into()),
            port: Some(8080),
            replicas: None,
            min_scale: Some(1),
            max_scale: Some(5),
            hosts: vec![],
            env: vec![],
            file: None,
            values: None,
            runtime: Some("go".into()),
            handler: Some("Handle".into()),
            route: Some("/v1/functions/hello/invoke".into()),
            namespace: None,
            project: None,
            probes: vec![],
            note: None,
            commit: None,
            json: false,
        })
        .unwrap();
        assert_eq!(fn_doc["kind"], "fn");
        assert_eq!(fn_doc["fn"]["handler"], "Handle");

        assert!(build_deploy_payload(&DeployArgs {
            name: "bad".into(),
            kind: "nomad".into(),
            image: None,
            port: None,
            replicas: None,
            min_scale: None,
            max_scale: None,
            hosts: vec![],
            env: vec![],
            file: None,
            values: None,
            runtime: None,
            handler: None,
            route: None,
            namespace: None,
            project: None,
            probes: vec![],
            note: None,
            commit: None,
            json: false,
        })
        .is_err());
    }

    #[test]
    fn parse_object_ref_validates_triple() {
        let obj = parse_object_ref("apps/v1:Deployment:cloud").unwrap();
        assert_eq!(obj["apiVersion"], "apps/v1");
        assert_eq!(obj["kind"], "Deployment");
        assert_eq!(obj["name"], "cloud");
        assert!(parse_object_ref("bad").is_err());
        assert!(parse_object_ref("apps/v1:Deployment:Bad_Name").is_err());
    }
}
