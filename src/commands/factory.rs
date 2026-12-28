//! `hanzo factory` — the Hanzo Factory (git.hanzo.ai) as one noun: its runners,
//! its queue, its runs, and the images it builds.
//!
//! Every verb is a route cloud already serves, sent as the person signed in
//! (`product::Seam`): no token to paste, no org to name, no host to configure.
//!
//! | verb     | routes                                                  |
//! |----------|---------------------------------------------------------|
//! | `status` | `GET /v1/git/runners`, `GET /v1/ci/runs`                |
//! | `runs`   | `GET /v1/ci/runs`                                       |
//! | `cancel` | `POST /v1/git/runs/{id}/cancel`                         |
//! | `rerun`  | `POST /v1/git/runs/{id}/rerun`                          |
//! | `build`  | `POST /v1/build`, then `GET /v1/build/{id}` to its end  |
//!
//! `status` counts visible queue rows by requested labels. Unlabelled rows
//! can include parent workflows. A runner can match several label sets,
//! and on-demand runners may register only after a lease is granted.
//! Unreadable sources are reported independently of these observations.

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use colored::*;
use hanzo_client::{Method, Reply};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::commands::product::{envelope_error, Seam};
use crate::commands::status::{opened, reason};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

mod history;

const RUNNERS_ROUTE: &str = "/v1/git/runners";
const RUNS_ROUTE: &str = "/v1/ci/runs";
const BUILD_ROUTE: &str = "/v1/build";

/// How often a build is asked how it is doing.
const POLL: Duration = Duration::from_secs(3);

#[derive(Subcommand)]
pub enum FactoryCommands {
    /// Visible runner pools, labelled and unlabelled queue rows, and latest runs
    Status {
        /// Print the composed document as JSON
        #[arg(long)]
        json: bool,
    },
    /// Recent runs, newest first
    Runs {
        /// Only this repository, owner/name
        #[arg(long)]
        repo: Option<String>,
        /// How many runs to show (positive, server maximum 200)
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print the runs as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop a run that has not finished
    Cancel {
        /// The repository, owner/name
        repo: String,
        /// The run's id
        run: u64,
        /// Print the run as JSON
        #[arg(long)]
        json: bool,
    },
    /// Start a finished run again
    Rerun {
        /// The repository, owner/name
        repo: String,
        /// The run's id
        run: u64,
        /// Print the run as JSON
        #[arg(long)]
        json: bool,
    },
    /// Build the checked-out commit on the Factory's runners and print the image digest
    Build {
        /// A checkout of the repository to build; its commit must be pushed
        #[arg(default_value = ".")]
        context: PathBuf,
        /// The Dockerfile [default: Dockerfile]
        #[arg(short, long, value_name = "FILE")]
        file: Option<PathBuf>,
        /// The image to push, registry/repository:tag
        #[arg(short = 't', long = "tag", value_name = "REF")]
        tag: String,
        /// Target platforms, e.g. linux/amd64,linux/arm64 [default: every architecture the fleet has]
        #[arg(long, value_delimiter = ',')]
        platform: Vec<String>,
        /// Print the finished build as JSON
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(cmd: FactoryCommands, cfg: &mut Config) -> Result<()> {
    match cmd {
        FactoryCommands::Status { json } => status(cfg, json).await,
        FactoryCommands::Runs { repo, limit, json } => {
            runs(cfg, repo.as_deref(), limit, json).await
        }
        FactoryCommands::Cancel { repo, run, json } => act(cfg, "cancel", &repo, run, json).await,
        FactoryCommands::Rerun { repo, run, json } => act(cfg, "rerun", &repo, run, json).await,
        FactoryCommands::Build {
            context,
            file,
            tag,
            platform,
            json,
        } => build(cfg, &context, file.as_deref(), &tag, &platform, json).await,
    }
}

/// The seam as the person signed in, or as the run's own identity inside one.
async fn open(cfg: &mut Config) -> Result<Seam> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND)
        .await
        .map_err(|e| anyhow!(opened(&e)))?;
    if seam.token.is_empty() {
        bail!("{}", crate::commands::status::SIGNED_OUT);
    }
    Ok(seam)
}

/// Keep upstream diagnostics out of shared CI snapshots and stderr.
async fn get(seam: &Seam, path: &str, query: &[String]) -> std::result::Result<Value, String> {
    let protected = path == RUNS_ROUTE || path.starts_with("/v1/git/");
    let Reply { status, mut body } =
        seam.send(Method::GET, path, query, None)
            .await
            .map_err(|e| {
                if protected {
                    "Factory read failed".to_owned()
                } else {
                    format!("{e:#}")
                }
            })?;
    if !(200..300).contains(&status) {
        return Err(if protected {
            format!("Factory read failed (HTTP {status})")
        } else {
            reason(status, &body)
        });
    }
    if let Some(msg) = envelope_error(&body) {
        return Err(if protected {
            "Factory did not confirm this read".to_owned()
        } else {
            msg
        });
    }
    if path.starts_with("/v1/git/") {
        redact_faults(&mut body);
    }
    Ok(body)
}

fn redact_faults(body: &mut Value) {
    match body {
        Value::Object(fields) => {
            for (key, value) in fields {
                if matches!(key.as_str(), "fault" | "sourceErr") && history::fault(value) {
                    *value = json!("Factory source unavailable");
                } else {
                    redact_faults(value);
                }
            }
        }
        Value::Array(rows) => rows.iter_mut().for_each(redact_faults),
        _ => {}
    }
}

// ---- status -----------------------------------------------------------------

pub(crate) async fn status(cfg: &mut Config, json: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let (runners, runs) = tokio::join!(get(&seam, RUNNERS_ROUTE, &[]), get(&seam, RUNS_ROUTE, &[]));
    let doc = compose(
        runners.and_then(|b| pools(&b)),
        runs.and_then(|b| history::report(&b, None, usize::MAX)),
    );
    if json {
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else {
        for line in render(&doc) {
            println!("{line}");
        }
    }
    if !status_complete(&doc) {
        bail!("Factory status is incomplete. Check runner data and CI history freshness.");
    }
    Ok(())
}

fn status_complete(doc: &Value) -> bool {
    history::current(doc) && doc["repos"].is_array() && doc["runners"]["queued"].is_u64()
}

/// The payload of an answer: the `/v1` envelope's `data` when it is an object,
/// else the answer itself. `/v1/git/runners` carries its own `data` list.
fn payload(body: &Value) -> &Value {
    match body.get("data") {
        Some(d) if d.is_object() => d,
        _ => body,
    }
}

/// Cloud assigns each queue row to one label set. Its runner counts overlap
/// across sets. In particular, every runner matches the empty set.
fn pools(body: &Value) -> std::result::Result<Value, String> {
    let p = payload(body);
    if [body, p].iter().any(|v| {
        v.get("fault").is_some_and(history::fault) || v.get("sourceErr").is_some_and(history::fault)
    }) {
        return Ok(json!({ "pools": [], "queued": null, "labelled": null,
            "unlabelled": null, "fault": "Factory source unavailable" }));
    }
    let list = p
        .get("pools")
        .and_then(Value::as_array)
        .ok_or("unreadable — the answer carried no `pools` list")?;
    let mut result = Vec::with_capacity(list.len());
    let mut seen = std::collections::HashSet::new();
    let mut labelled = 0i64;
    let mut unlabelled = 0i64;
    for row in list {
        let name = row["pool"]
            .as_str()
            .ok_or("missing runner pool name")?
            .trim();
        if !seen.insert(name) || name.chars().any(char::is_control) {
            return Err("invalid or duplicate runner pool".to_owned());
        }
        // Older responses can omit labels. When supplied, use Cloud's
        // sorted, distinct set to catch contradictory names and aliases.
        if let Some(labels) = row.get("labels") {
            let mut labels = labels
                .as_array()
                .ok_or("invalid runner labels")?
                .iter()
                .map(|v| v.as_str().map(str::trim))
                .collect::<Option<Vec<_>>>()
                .ok_or("invalid runner label")?;
            labels.sort_unstable();
            labels.dedup();
            if labels.join("+") != name || (!name.is_empty() && labels.contains(&"")) {
                return Err("inconsistent runner labels".to_owned());
            }
        }
        let count = |key: &str| {
            row[key]
                .as_i64()
                .filter(|n| *n >= 0)
                .ok_or("invalid runner counts")
        };
        let queued = count("queued")?;
        if name.is_empty() {
            unlabelled = queued;
            continue;
        }
        let (runners, online, busy) = (count("runners")?, count("online")?, count("busy")?);
        if online > runners || busy > runners {
            return Err("inconsistent runner counts".to_owned());
        }
        labelled = labelled.checked_add(queued).ok_or("invalid queue total")?;
        result.push(json!({
            "pool": name, "runners": runners, "online": online, "busy": busy,
            "queued": queued,
        }));
    }
    let total = labelled
        .checked_add(unlabelled)
        .ok_or("invalid queue total")?;
    // Cloud reports only pools serving this viewer's visible jobs unless
    // IAM grants fleet-wide access. No role is inferred by the CLI.
    Ok(
        json!({ "pools": result, "queued": total, "labelled": labelled,
        "unlabelled": unlabelled, "fault": null, "scope": "visible_pools" }),
    )
}

/// `org/repo` of a run row.
fn repo_of(run: &Value) -> String {
    let s = |k: &str| run.get(k).and_then(Value::as_str).unwrap_or("");
    format!("{}/{}", s("org"), s("repo"))
}

/// How a run ended, or where it is: its conclusion once finished, its status before.
fn verdict_of(run: &Value) -> &str {
    let s = |k: &str| run.get(k).and_then(Value::as_str).unwrap_or("");
    match (s("status"), s("conclusion")) {
        ("completed", c) if !c.is_empty() => c,
        (st @ ("queued" | "waiting" | "blocked" | "running" | "in_progress"), _) => st,
        _ => "unknown",
    }
}

/// The newest run of each repository, broken ones first.
fn latest(runs: &[Value]) -> Vec<Value> {
    let newer = |candidate: &Value, previous: &Value| {
        // A queued run can have no start time. Never rank that as year one
        // behind a finished older run for the same repository.
        if let (Some(a), Some(b)) = (
            history::timestamp(&candidate["startedAt"]),
            history::timestamp(&previous["startedAt"]),
        ) {
            if a != b {
                return a > b;
            }
        }
        candidate["id"].as_i64() > previous["id"].as_i64()
    };
    let mut index: std::collections::HashMap<(&str, &str), usize> =
        std::collections::HashMap::with_capacity(runs.len().min(64));
    let mut newest: Vec<&Value> = Vec::new();
    for r in runs {
        let key = (
            r.get("org").and_then(Value::as_str).unwrap_or(""),
            r.get("repo").and_then(Value::as_str).unwrap_or(""),
        );
        match index.get(&key).copied() {
            Some(pos) => {
                if newer(r, newest[pos]) {
                    newest[pos] = r;
                }
            }
            None => {
                index.insert(key, newest.len());
                newest.push(r);
            }
        }
    }
    let rank = |r: &Value| match verdict_of(r) {
        "failure" | "cancelled" | "timed_out" | "error" | "unknown" => 0,
        "queued" | "waiting" | "in_progress" | "running" | "blocked" => 1,
        _ => 2,
    };
    newest.sort_by_key(|r| rank(r));
    newest.into_iter().cloned().collect()
}

/// The page: each surface's answer or why it has none. Never a zero for a
/// surface that did not answer.
fn compose(
    runners: std::result::Result<Value, String>,
    runs: std::result::Result<Value, String>,
) -> Value {
    let mut doc = match runs {
        Ok(mut history) => {
            let values = history.as_object_mut().and_then(|obj| obj.remove("runs"));
            history["repos"] = match values.as_ref().and_then(Value::as_array) {
                Some(rows) => json!(latest(rows)),
                None => json!({ "unavailable": "unreadable CI history" }),
            };
            history
        }
        Err(why) => json!({
            "repos": { "unavailable": why }, "fetchedAt": null, "stale": null,
            "sourceErr": null, "freshness": "unavailable",
        }),
    };
    doc["runners"] = runners.unwrap_or_else(|why| json!({ "unavailable": why }));
    doc
}

fn render(doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let r = &doc["runners"];
    out.push("visible runner pools".bold().to_string());
    if let Some(why) = r["unavailable"].as_str() {
        out.push(format!("  {} ({why})", "unavailable".yellow()));
    } else {
        let pools = r["pools"].as_array().map_or(&[][..], Vec::as_slice);
        if let Some(fault) = r["fault"].as_str() {
            out.push(format!(
                "  {} ({fault})",
                "forge runners unreadable".yellow()
            ));
        } else if pools.is_empty() {
            out.push("  no pools visible for this request".to_string());
        }
        for p in pools {
            let n = |k: &str| {
                p[k].as_u64()
                    .map_or_else(|| "?".to_owned(), |n| n.to_string())
            };
            out.push(format!(
                "  {:<36} {}/{} matching runners online, {} busy, {} queued",
                p["pool"].as_str().unwrap_or(""),
                n("online"),
                n("runners"),
                n("busy"),
                n("queued")
            ));
        }
        if pools.len() > 1 {
            out.push("  A runner can match several pools.".to_owned());
        }
        if pools
            .iter()
            .any(|p| p["online"] == 0 && p["queued"].as_u64().is_some_and(|n| n > 0))
        {
            out.push("  On-demand runners may be waiting for a lease or starting up.".to_owned());
        }
        if let (Some(queue), Some(labelled), Some(unlabelled)) = (
            r["queued"].as_u64(),
            r["labelled"].as_u64(),
            r["unlabelled"].as_u64(),
        ) {
            out.push(format!(
                "  queue: {queue} visible job rows · {labelled} labelled · {unlabelled} unlabelled"
            ));
            if unlabelled > 0 {
                out.push("  Unlabelled rows can include waiting parent workflows. Runner demand is unknown.".to_owned());
            }
        }
    }
    out.push(String::new());
    out.push("latest visible run per repository".bold().to_string());
    out.push(format!("  {}", history::heading(doc)));
    match doc["repos"].as_array() {
        None => out.push(format!(
            "  {} ({})",
            "unavailable".yellow(),
            doc["repos"]["unavailable"].as_str().unwrap_or("unreadable")
        )),
        Some(rows) if rows.is_empty() && history::current(doc) => {
            out.push("  no runs in this snapshot".to_string())
        }
        Some(rows) => {
            for run in rows {
                out.push(format!("  {}", run_line(run, history::current(doc))));
            }
        }
    }
    out
}

/// One run on one line: how it ended, whose, which commit, when.
fn run_line(run: &Value, current: bool) -> String {
    let s = |k: &str| run.get(k).and_then(Value::as_str).unwrap_or("");
    let verdict = verdict_of(run);
    let shown = match verdict {
        "success" if current => verdict.green().to_string(),
        "failure" | "cancelled" | "timed_out" | "error" => verdict.red().to_string(),
        _ => verdict.yellow().to_string(),
    };
    let sha: String = s("sha").chars().take(7).collect();
    let when = history::timestamp(&run["endedAt"])
        .or_else(|| history::timestamp(&run["startedAt"]))
        .map(|t| {
            t.with_timezone(&chrono::Utc)
                .format("%Y-%m-%d %H:%M UTC")
                .to_string()
        })
        .unwrap_or_else(|| "time unknown".to_string());
    format!(
        "{:<32} {:<11} #{:<7} {:<10} {:<8} {}  {}",
        repo_of(run),
        shown,
        run["id"]
            .as_u64()
            .map_or_else(|| "?".to_owned(), |n| n.to_string()),
        s("branch"),
        sha,
        when,
        s("title")
    )
}

// ---- runs -------------------------------------------------------------------

async fn runs(cfg: &mut Config, repo: Option<&str>, limit: usize, json: bool) -> Result<()> {
    if limit == 0 {
        bail!("--limit must be positive");
    }
    let repo = repo.map(owner_name).transpose()?;
    let seam = open(cfg).await?;
    let mut query = vec![format!("limit={limit}")];
    if let Some((owner, name)) = &repo {
        query.push(format!("repo={owner}/{name}"));
    }
    let body = get(&seam, RUNS_ROUTE, &query)
        .await
        .map_err(|e| anyhow!("{RUNS_ROUTE}: {e}"))?;
    let doc =
        history::report(&body, repo.as_ref(), limit).map_err(|e| anyhow!("{RUNS_ROUTE}: {e}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else if let Some(list) = doc["runs"].as_array() {
        println!("{}", history::heading(&doc));
        if list.is_empty() && history::current(&doc) {
            println!("no runs in this snapshot");
        }
        for run in list {
            println!("{}", run_line(run, history::current(&doc)));
        }
    }
    if !history::current(&doc) {
        bail!("CI history could not be verified");
    }
    Ok(())
}

// ---- cancel, rerun ----------------------------------------------------------

/// `owner/name` split into its two segments, or why it is not one.
fn owner_name(repo: &str) -> Result<(String, String)> {
    let valid = |s: &str| {
        !matches!(s, "" | ".")
            && !s.contains("..")
            && !s.contains(['/', '\\', '?', '#', '%', '&', '='])
            && !s.chars().any(|c| c.is_whitespace() || c.is_control())
    };
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if let Some((owner, name)) = repo.split_once('/') {
        if valid(owner) && valid(name) && !name.ends_with(".git") {
            return Ok((owner.to_owned(), name.to_owned()));
        }
    }
    bail!("a repository must be an exact owner/name")
}

pub(crate) async fn act(
    cfg: &mut Config,
    verb: &str,
    repo: &str,
    run: u64,
    json: bool,
) -> Result<()> {
    let (owner, name) = owner_name(repo)?;
    let seam = open(cfg).await?;
    let path = format!("/v1/git/runs/{run}/{verb}");
    let Reply { status, body } = seam
        .send(
            Method::POST,
            &path,
            &[],
            Some(json!({ "repo": format!("{owner}/{name}") })),
        )
        .await?;
    if !(200..300).contains(&status) {
        bail!("{path}: {}", reason(status, &body));
    }
    if let Some(msg) = envelope_error(&body) {
        bail!("{path}: {msg}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&body)?);
    } else {
        let now = payload(&body)
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        println!("{verb} {owner}/{name} #{run}: {now}");
    }
    Ok(())
}

// ---- build ------------------------------------------------------------------

/// Where a build stands, read from `GET /v1/build/{id}`.
#[derive(Debug, PartialEq)]
enum Standing {
    /// Queued or building: ask again.
    Going(String),
    /// Pushed, with the digest the registry holds.
    Done(String),
    /// Failed, and the reason the cluster gave.
    Failed(String),
}

fn standing(body: &Value) -> Result<Standing> {
    let p = payload(body);
    let status = p.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "succeeded" => match p
            .get("digest")
            .and_then(Value::as_str)
            .filter(|d| d.starts_with("sha256:"))
        {
            Some(d) => Ok(Standing::Done(d.to_string())),
            None => bail!("the build succeeded but the door reported no digest"),
        },
        "failed" => Ok(Standing::Failed(
            p.get("reason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .unwrap_or("no reason given")
                .to_string(),
        )),
        "queued" | "building" => Ok(Standing::Going(status.to_string())),
        other => bail!("the build door answered an unknown status `{other}`"),
    }
}

/// The https clone URL of a git remote: scp-style `git@host:owner/name`,
/// `ssh://git@host/owner/name`, or `https://host/owner/name`. Credentials in the
/// URL never go further than this function.
fn clone_url(remote: &str) -> Result<String> {
    let remote = remote.trim();
    let (authority, path) = if let Some(rest) = remote.strip_prefix("https://") {
        rest.split_once('/')
    } else if let Some(rest) = remote.strip_prefix("ssh://") {
        rest.split_once('/')
    } else if !remote.contains("://") {
        remote.split_once(':')
    } else {
        None
    }
    .ok_or_else(|| anyhow!("unsupported git remote `{}`", redact(remote)))?;
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = if remote.starts_with("https://") {
        host
    } else {
        host.split(':').next().unwrap_or(host)
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    if host.is_empty() || path.is_empty() || path.split('/').any(|s| s.is_empty() || s == "..") {
        bail!("unsupported git remote `{}`", redact(remote));
    }
    Ok(format!("https://{host}/{path}"))
}

/// A remote with any userinfo cut out, for an error message.
fn redact(remote: &str) -> String {
    match (remote.find("://"), remote.rfind('@')) {
        (Some(i), Some(at)) if at > i => format!("{}{}", &remote[..i + 3], &remote[at + 1..]),
        _ => remote.to_string(),
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

pub(crate) async fn build(
    cfg: &mut Config,
    context: &Path,
    file: Option<&Path>,
    tag: &str,
    platforms: &[String],
    json: bool,
) -> Result<()> {
    let origin = git(context, &["remote", "get-url", "origin"])
        .context("`hanzo factory build` needs a git `origin` remote")?;
    let repo = clone_url(&origin)?;
    let branch = git(context, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default();
    let sha = git(context, &["rev-parse", "HEAD"])?;
    let mut body = json!({
        "repo": repo,
        "sha": sha,
        "image": tag,
        "dockerfile": file.and_then(Path::to_str).unwrap_or("Dockerfile"),
    });
    if !branch.is_empty() {
        body["branch"] = json!(branch);
    }
    if !platforms.is_empty() {
        body["platforms"] = json!(platforms);
    }

    let seam = open(cfg).await?;
    let Reply {
        status,
        body: accepted,
    } = seam
        .send(Method::POST, BUILD_ROUTE, &[], Some(body))
        .await?;
    if !(200..300).contains(&status) {
        bail!("{BUILD_ROUTE}: {}", reason(status, &accepted));
    }
    let id = payload(&accepted)
        .get("buildJobId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("{BUILD_ROUTE} accepted the build and named no id"))?
        .to_string();
    eprintln!("build {id} queued for {tag}");

    let mut last = String::new();
    let digest = loop {
        tokio::time::sleep(POLL).await;
        let path = format!("{BUILD_ROUTE}/{id}");
        let answer = get(&seam, &path, &[])
            .await
            .map_err(|e| anyhow!("{path}: {e}"))?;
        match standing(&answer).with_context(|| format!("build {id}"))? {
            Standing::Going(s) => {
                if s != last {
                    eprintln!("build {id} {s}");
                    last = s;
                }
            }
            Standing::Done(d) => break d,
            Standing::Failed(why) => bail!("build {id} failed: {why}"),
        }
    };
    let pushed = format!("{}@{digest}", tag.rsplit_once(':').map_or(tag, |(r, _)| r));
    if json {
        let mut done = payload(&accepted).clone();
        done["status"] = json!("succeeded");
        done["digest"] = json!(digest);
        done["pushed"] = json!(pushed);
        println!("{}", serde_json::to_string_pretty(&done)?);
    } else {
        println!("{pushed}");
    }
    Ok(())
}

/// Read a Factory Git/CI JSON surface (`GET /v1/git/runners`, `/v1/git/pools`, `/v1/git/workflows`).
pub(crate) async fn fetch_surface(cfg: &mut Config, path: &str, as_json: bool) -> Result<()> {
    let seam = open(cfg).await?;
    let body = get(&seam, path, &[])
        .await
        .map_err(|e| anyhow!("{path}: {e}"))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&body)?);
    } else {
        println!("{}", serde_json::to_string_pretty(payload(&body))?);
    }
    if path == RUNNERS_ROUTE && !pools(&body).is_ok_and(|p| p["queued"].is_u64()) {
        bail!("Factory runner and queue data could not be verified");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(org: &str, repo: &str, id: i64, started: &str, status: &str, conclusion: &str) -> Value {
        json!({"org": org, "repo": repo, "id": id, "startedAt": started, "status": status,
               "conclusion": conclusion, "branch": "main", "sha": "90389d7aaaa", "title": "t"})
    }

    fn pool(name: &str, runners: i64, online: i64, busy: i64, queued: i64) -> Value {
        json!({"pool": name, "runners": runners, "online": online, "busy": busy, "queued": queued})
    }

    #[test]
    fn zero_online_is_an_observation_for_on_demand_pools() {
        let body = json!({"data": [], "pools": [pool("linux-amd64", 2, 0, 0, 3), pool("linux-arm64", 1, 1, 0, 0)]});
        let p = pools(&body).unwrap();
        assert_eq!(p["pools"][0]["online"], 0);
        assert_eq!(p["pools"][1]["online"], 1);
        assert!(p["pools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("dead").is_none()));
        assert!(p["fault"].is_null());
        let text = render(&compose(Ok(p), Err("unavailable".into()))).join("\n");
        assert!(text.contains("On-demand runners"));
        assert!(!text.contains("✗"));
    }

    /// The forge that could not be read is not a fleet of none: the fault is carried.
    #[test]
    fn a_forge_that_could_not_be_read_carries_its_fault_and_never_reads_as_zero_runners() {
        let body =
            json!({"data": [], "pools": [], "fault": "the forge's runners could not be read"});
        let doc = compose(pools(&body), Err("unavailable".into()));
        assert_eq!(doc["runners"]["fault"], json!("Factory source unavailable"));
        assert!(doc["runners"]["queued"].is_null());
        assert!(!doc
            .to_string()
            .contains("the forge's runners could not be read"));
        let text = render(&doc).join("\n");
        assert!(text.contains("forge runners unreadable"), "{text}");
        assert!(!text.contains("none registered"), "{text}");
        assert!(!text.contains("queue: 0"), "{text}");
    }

    /// An answer with no pools list is unreadable, not empty.
    #[test]
    fn an_answer_with_no_pools_is_unreadable_not_empty() {
        assert!(pools(&json!({"data": []}))
            .unwrap_err()
            .contains("no `pools` list"));
        assert!(history::report(&json!({"orgs": []}), None, 20)
            .unwrap_err()
            .contains("no `runs` list"));
    }

    #[test]
    fn the_envelope_data_object_is_read_through() {
        let body = json!({"status": "ok", "data": {"pools": [pool("p", 1, 1, 1, 0)], "fault": ""}});
        assert_eq!(pools(&body).unwrap()["pools"][0]["busy"], json!(1));
    }

    #[test]
    fn each_repository_shows_its_newest_run_and_broken_ones_lead() {
        let runs = vec![
            run(
                "hanzoai",
                "cli",
                3,
                "2026-12-20T06:08:00Z",
                "completed",
                "success",
            ),
            run(
                "hanzoai",
                "cli",
                2,
                "2026-12-20T05:00:00Z",
                "completed",
                "failure",
            ),
            run(
                "hanzoai",
                "dns",
                9,
                "2026-12-20T06:03:00Z",
                "completed",
                "failure",
            ),
            run(
                "hanzoai",
                "static",
                7,
                "2026-12-20T06:06:00Z",
                "in_progress",
                "",
            ),
        ];
        let l = latest(&runs);
        let names: Vec<String> = l.iter().map(repo_of).collect();
        assert_eq!(names, ["hanzoai/dns", "hanzoai/static", "hanzoai/cli"]);
        assert_eq!(
            l[2]["id"],
            json!(3),
            "an older failure does not outrank the newest run"
        );
    }

    #[test]
    fn a_run_reads_as_its_conclusion_once_finished_and_its_status_before() {
        assert_eq!(
            verdict_of(&run("o", "r", 1, "", "completed", "failure")),
            "failure"
        );
        assert_eq!(verdict_of(&run("o", "r", 1, "", "queued", "")), "queued");
        assert_eq!(verdict_of(&json!({})), "unknown");
    }

    #[test]
    fn a_surface_that_did_not_answer_is_unavailable_with_its_reason() {
        let doc = compose(
            Err("403 the forge refused this read for you".into()),
            Err("401 x".into()),
        );
        let text = render(&doc).join("\n");
        assert!(
            text.contains("the forge refused this read for you"),
            "{text}"
        );
        assert!(
            !text.contains("no runs in this snapshot") && !text.contains("queue: 0"),
            "{text}"
        );
        assert!(doc["repos"]["unavailable"].is_string());
    }

    #[test]
    fn the_visible_queue_counts_each_labelled_job_once() {
        let body = json!({"pools": [pool("a", 1, 1, 0, 2), pool("b", 0, 0, 0, 1)]});
        let doc = compose(pools(&body), Err("unavailable".into()));
        assert_eq!(doc["runners"]["queued"], json!(3));
        assert!(render(&doc)
            .join("\n")
            .contains("queue: 3 visible job rows · 3 labelled · 0 unlabelled"));
    }

    #[test]
    fn a_repository_is_owner_slash_name() {
        assert_eq!(
            owner_name("hanzoai/cli").unwrap(),
            ("hanzoai".into(), "cli".into())
        );
        assert_eq!(owner_name("hanzoai/cli.git").unwrap().1, "cli");
        for bad in [
            "cli",
            "/cli",
            "hanzoai/",
            "a/b/c",
            "a b/c",
            "../cli",
            "hanzoai/..",
            "hanzoai/.git",
            "hanzoai/cli.git.git",
            "hanzoai/a..b",
            "hanzoai/cli&repo=other",
            "hanzoai/cli%2Fother",
        ] {
            assert!(owner_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_build_is_done_only_with_a_digest() {
        let digest = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(
            standing(&json!({"status": "succeeded", "digest": digest})).unwrap(),
            Standing::Done(digest.clone())
        );
        assert!(standing(&json!({"status": "succeeded"}))
            .unwrap_err()
            .to_string()
            .contains("no digest"));
        assert!(standing(&json!({"status": "succeeded", "digest": "latest"})).is_err());
        assert_eq!(
            standing(&json!({"status": "failed", "reason": "error: failed to solve"})).unwrap(),
            Standing::Failed("error: failed to solve".into())
        );
        assert_eq!(
            standing(&json!({"status": "queued"})).unwrap(),
            Standing::Going("queued".into())
        );
        assert_eq!(
            standing(&json!({"status": "building"})).unwrap(),
            Standing::Going("building".into())
        );
        assert!(
            standing(&json!({"status": "done"})).is_err(),
            "an unknown status is not a pass"
        );
    }

    #[test]
    fn a_remote_becomes_its_https_clone_url_without_credentials() {
        for (remote, want) in [
            (
                "git@github.com:hanzoai/cli.git",
                "https://github.com/hanzoai/cli",
            ),
            (
                "ssh://git@git.hanzo.ai/hanzoai/cloud.git",
                "https://git.hanzo.ai/hanzoai/cloud",
            ),
            (
                "ssh://git@git.hanzo.ai:2222/hanzoai/cloud.git",
                "https://git.hanzo.ai/hanzoai/cloud",
            ),
            (
                "https://git.hanzo.ai/hanzoai/cloud.git",
                "https://git.hanzo.ai/hanzoai/cloud",
            ),
            (
                "https://u:tok@git.hanzo.ai/hanzoai/cloud",
                "https://git.hanzo.ai/hanzoai/cloud",
            ),
        ] {
            assert_eq!(clone_url(remote).unwrap(), want, "{remote}");
        }
        for bad in [
            "/tmp/repo",
            "file:///x/y",
            "https://host",
            "https://host/a/../b",
        ] {
            assert!(clone_url(bad).is_err(), "{bad}");
        }
        let err = clone_url("https://u:tok@host").unwrap_err().to_string();
        assert!(!err.contains("tok"), "{err}");
    }
}
