//! `hanzo research queue` — the fleet job queue, with the same flags and
//! semantics as `hanzod queue` (hanzoai/node `daemon/src/queue.rs`).
//!
//! A job is an activity on the `gpu-jobs` namespace of the cloud workflow
//! engine, on `queue:<host>.<pN>`, `queue:<org>.<host>.<pN>` or the shared
//! `queue:any.<pN>`. Workers claim by priority and release a job they cannot fit
//! with a reason and a retry time. Every call rides the CLI's one authenticated
//! seam; the namespace routes are the engine's own passthrough under
//! `/v1/workflow`, which the generated tree carries only as a door.
//!
//! The raw activity repeats the command twice and lists oldest first, so the
//! default views are projections: `get` a summary, `ls` newest first, `fleet`
//! only active workers with a heartbeat in the last 90 seconds.

use std::collections::HashSet;

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Duration, Utc};
use clap::{Args, Subcommand};
use hanzo_client::Method;
use serde_json::{json, Map, Value};

use crate::commands::product::{enc, HttpStatusError, Seam};

const JOBS: &str = "/v1/workflow/namespaces/gpu-jobs/activities";
const FLEET: &str = "/v1/workflow/namespaces/fleet/activities";
const PAGE_SIZE: &str = "pageSize=200";
const MAX_PAGES: usize = 50;
/// Match Cloud and the single-worker MCP view, including subsecond boundaries.
const ONLINE_SECS: i64 = 90;
const STATE_PREFIX: &str = "ACTIVITY_TASK_STATE_";

#[derive(Subcommand, Debug, Clone)]
pub enum QueueCommand {
    /// Put a command on the fleet queue (`POST /v1/workflow/namespaces/gpu-jobs/activities`)
    Submit(SubmitArgs),
    /// List jobs, newest first
    #[command(visible_alias = "list")]
    Ls(LsArgs),
    /// Show one job: a summary; --full adds the command
    Get {
        /// Job id (activity id or run id)
        id: String,
        /// Include the command and the whole failure cause
        #[arg(long)]
        full: bool,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running job
    Cancel {
        /// Job id (activity id or run id)
        id: String,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the workers that are online: backend, memory, heartbeat age
    Fleet {
        /// Also list workers that stopped answering, marked offline
        #[arg(long)]
        all: bool,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Debug, Clone)]
pub struct SubmitArgs {
    /// Job name; the id is `<name>-<time>-<nonce>`
    #[arg(long, default_value = "job")]
    pub name: String,
    /// Host label or host.local to run on. Omit for the shared pool (any).
    #[arg(long)]
    pub target: Option<String>,
    /// Org of the target host (`queue:<org>.<host>`)
    #[arg(long)]
    pub org: Option<String>,
    /// Priority class
    #[arg(long, default_value = "p3", value_parser = ["p1", "p2", "p3", "p4"])]
    pub class: String,
    /// Attempts before the job fails for good
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
    pub attempts: u64,
    /// Required backend: NVFP4, CUDA, ROCM, METAL, VULKAN or CPU
    #[arg(long)]
    pub backend: Option<String>,
    /// CPU cores the job needs
    #[arg(long)]
    pub cpus: Option<u64>,
    /// Memory the job needs, in whole GiB
    #[arg(long = "memory-gb", value_parser = clap::value_parser!(u64).range(1..))]
    pub memory_gb: u64,
    /// Free disk the job needs, in GiB
    #[arg(long = "disk-gb")]
    pub disk_gb: Option<u64>,
    /// Longest the job may compute, in seconds
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Model path the job reads
    #[arg(long)]
    pub model: Option<String>,
    /// Directory the job writes outputs to (exported as OUTPUTS_DIR)
    #[arg(long)]
    pub out: Option<String>,
    /// Research candidate this job evaluates
    #[arg(long)]
    pub candidate: Option<String>,
    /// Research study this job belongs to
    #[arg(long)]
    pub study: Option<String>,
    /// Benchmark this job runs
    #[arg(long)]
    pub benchmark: Option<String>,
    /// Hypothesis this job tests
    #[arg(long)]
    pub hypothesis: Option<String>,
    /// Sync the result to the research ledger when it finishes
    #[arg(long = "sync-cloud")]
    pub sync_cloud: bool,
    /// A file the job leaves in its workspace, uploaded as an artifact of the run (repeatable, at most 16)
    #[arg(long = "artifact-path", value_name = "PATH")]
    pub artifact_paths: Vec<String>,
    /// Emit JSON
    #[arg(long)]
    pub json: bool,
    /// The command: one argument is a shell line, several are argv
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct LsArgs {
    /// Only this state: scheduled, started, completed, failed, canceled
    #[arg(long)]
    pub status: Option<String>,
    /// Only jobs of this research study
    #[arg(long)]
    pub study: Option<String>,
    /// Only this queue, e.g. `queue:gpu-1.p3`
    #[arg(long)]
    pub queue: Option<String>,
    /// Only jobs queued for this host
    #[arg(long)]
    pub target: Option<String>,
    /// Only jobs started within this long (`30m`, `2h`, `7d`) or after this date
    #[arg(long)]
    pub since: Option<String>,
    /// Most rows to show
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(usize))]
    pub limit: usize,
    /// Emit JSON
    #[arg(long)]
    pub json: bool,
}

// ---------------------------------------------------------------------------
// submit
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub struct Submission {
    pub id: String,
    pub queue: String,
    pub input: Value,
}

/// A host or org name as the workers spell it: lowercase alphanumerics and single
/// dashes, cut at the first dot (`gpu-1.local` is `gpu-1`).
fn slug(raw: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in raw.trim().chars() {
        if ch == '.' {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if (ch == '-' || ch == '_') && !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "machine".into()
    } else {
        out
    }
}

/// Normalize the same single host label as the worker. Reject ambiguous
/// suffixes before slugging so a user-supplied host cannot become a shared pool.
fn target_label(raw: &str) -> Result<String> {
    let name = raw.trim().to_ascii_lowercase();
    let host = name
        .strip_suffix(".local.")
        .or_else(|| name.strip_suffix(".local"))
        .unwrap_or(&name);
    if host.len() > 63
        || !host.bytes().any(|c| c.is_ascii_alphanumeric())
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        bail!("expected one host label with an optional .local suffix, use --org separately");
    }
    let label = slug(host);
    if label == "any" && name != "any" {
        bail!("a named host cannot target the shared pool");
    }
    Ok(label)
}

fn shq(a: &str) -> String {
    format!("'{}'", a.replace('\'', "'\\''"))
}

fn trimmed(flag: &str, v: &Option<String>) -> Result<Option<String>> {
    match v.as_deref().map(str::trim) {
        None => Ok(None),
        Some("") => bail!("--{flag} cannot be empty"),
        Some(s) => Ok(Some(s.to_string())),
    }
}

const MAX_ARTIFACT_PATHS: usize = 16;

/// Workspace-relative file paths the worker uploads as artifacts: at most 16,
/// none absolute, none with a `..` segment.
pub fn artifact_paths(paths: &[String]) -> Result<Vec<String>> {
    if paths.len() > MAX_ARTIFACT_PATHS {
        bail!(
            "artifact_paths takes at most {MAX_ARTIFACT_PATHS} entries (got {})",
            paths.len()
        );
    }
    paths
        .iter()
        .map(|p| {
            let p = p.trim();
            let drive = p.as_bytes().get(1) == Some(&b':') && p.as_bytes()[0].is_ascii_alphabetic();
            if p.is_empty() || p.contains('\0') {
                bail!("artifact path cannot be empty");
            }
            if p.starts_with('/') || p.starts_with('\\') || drive {
                bail!("artifact path {p:?} must be relative to the job workspace, not absolute");
            }
            if p.split(['/', '\\']).any(|seg| seg == "..") {
                bail!("artifact path {p:?} must not contain `..`");
            }
            Ok(p.to_string())
        })
        .collect()
}

/// The queue name and job input for `hanzo research queue submit`.
pub fn build(a: &SubmitArgs, stamp: u64) -> Result<Submission> {
    let mut input = json!({});
    if let Some(b) = trimmed("backend", &a.backend)? {
        input["required_backend"] = json!(b.to_ascii_uppercase());
    }
    for (key, v) in [
        ("cpus", a.cpus),
        ("memory_gb", Some(a.memory_gb)),
        ("disk_gb", a.disk_gb),
        ("max_compute_seconds", a.timeout),
    ] {
        if let Some(n) = v {
            input[key] = json!(n);
        }
    }
    for (key, flag, v) in [
        ("model_path", "model", &a.model),
        ("outputs_dir", "out", &a.out),
        ("candidate_id", "candidate", &a.candidate),
        ("study_id", "study", &a.study),
        ("benchmark", "benchmark", &a.benchmark),
        ("hypothesis_id", "hypothesis", &a.hypothesis),
    ] {
        if let Some(s) = trimmed(flag, v)? {
            input[key] = json!(s);
        }
    }
    if a.sync_cloud {
        input["sync_cloud"] = json!(true);
    }
    if !a.artifact_paths.is_empty() {
        input["artifact_paths"] = json!(artifact_paths(&a.artifact_paths)?);
    }
    let base = match (trimmed("target", &a.target)?, trimmed("org", &a.org)?) {
        (None, _) => "queue:any".to_string(),
        (Some(t), None) => {
            let t = target_label(&t)?;
            input["target_machine"] = json!(t);
            format!("queue:{t}")
        }
        (Some(t), Some(o)) => {
            if !o.chars().any(|c| c.is_ascii_alphanumeric()) {
                bail!("--org cannot be empty");
            }
            let (t, o) = (target_label(&t)?, slug(&o));
            input["org"] = json!(o);
            input["target_machine"] = json!(t);
            format!("queue:{o}.{t}")
        }
    };
    let name = slug(&a.name);
    input["name"] = json!(name);
    input["attempts"] = json!(a.attempts);
    // One argument is a shell line, verbatim (pipes, `&&`); several are argv and
    // are quoted so spaces and quotes survive.
    let mut command = match a.command.as_slice() {
        [] => bail!("a command is required after `--`"),
        [line] => line.clone(),
        argv => argv.iter().map(|x| shq(x)).collect::<Vec<_>>().join(" "),
    };
    if let Some(dir) = input.get("outputs_dir").and_then(Value::as_str) {
        command = format!(
            "mkdir -p {d} && OUTPUTS_DIR={d} && export OUTPUTS_DIR && {command}",
            d = shq(dir)
        );
    }
    input["command"] = json!(command);
    Ok(Submission {
        id: format!("{name}-{stamp}-{:04x}", nonce()),
        queue: format!("{base}.{}", a.class),
        input,
    })
}

fn nonce() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() & 0xffff)
        .unwrap_or(0)
}

fn submit_body(s: &Submission) -> Value {
    json!({
        "activityId": s.id,
        "activityType": { "name": "hanzod.run" },
        "taskQueue": s.queue,
        "heartbeatTimeout": "45s",
        "retryPolicy": { "maximumAttempts": s.input["attempts"] },
        "input": s.input,
        "requestId": s.id,
    })
}

// ---------------------------------------------------------------------------
// reading an activity
// ---------------------------------------------------------------------------

/// The engine answers with the record itself or wrapped in the `/v1` envelope.
fn unwrap(body: Value) -> Value {
    match body.get("data") {
        Some(d) if body.get("execution").is_none() && body.get("activities").is_none() => d.clone(),
        _ => body,
    }
}

fn entries(page: &Value) -> Vec<Value> {
    page.get("activities")
        .and_then(Value::as_array)
        .or_else(|| page.as_array())
        .cloned()
        .unwrap_or_default()
}

fn next_cursor(page: &Value) -> Option<String> {
    page.get("nextCursor")
        .or_else(|| page.get("next_cursor"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn status_of(a: &Value) -> &str {
    let s = a.get("status").and_then(Value::as_str).unwrap_or("");
    s.strip_prefix(STATE_PREFIX).unwrap_or(s)
}

fn is_terminal(status: &str) -> bool {
    [
        "COMPLETED",
        "FAILED",
        "CANCELED",
        "CANCELLED",
        "TERMINATED",
        "TIMED_OUT",
    ]
    .iter()
    .any(|t| status.to_ascii_uppercase().contains(t))
}

fn time_of(a: &Value, key: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(a.get(key)?.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn id_of(a: &Value) -> &str {
    a["execution"]["workflowId"].as_str().unwrap_or("")
}

// Positive timeout from the Tasks API. Consume the entire Go duration so
// a partial or malformed contract cannot turn into a liveness verdict.
fn heartbeat_window(raw: &str) -> Option<Duration> {
    if raw.len() > 128 {
        return None;
    }
    let mut rest = raw.strip_prefix('+').unwrap_or(raw);
    let mut nanos = 0i64;
    while !rest.is_empty() {
        let idx = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let amount: f64 = rest[..idx].parse().ok()?;
        let suffix = &rest[idx..];
        let (unit, scale) = [
            ("h", 3.6e12),
            ("ms", 1e6),
            ("m", 6e10),
            ("s", 1e9),
            ("us", 1e3),
            ("µs", 1e3),
            ("μs", 1e3),
            ("ns", 1.0),
        ]
        .into_iter()
        .find(|(unit, _)| suffix.starts_with(unit))?;
        let part = amount * scale;
        if part >= i64::MAX as f64 {
            return None;
        }
        nanos = nanos.checked_add(part as i64)?;
        rest = &suffix[unit.len()..];
    }
    (nanos > 0).then(|| Duration::nanoseconds(nanos))
}

// Advisory only. The raw workflow state still controls filters and waits.
fn stall_reason(a: &Value, now: DateTime<Utc>) -> Option<&'static str> {
    if !matches!(status_of(a), "STARTED" | "RUNNING") {
        return None;
    }
    if a["leaseExpiry"].as_str().is_some_and(|s| !s.is_empty()) {
        return (now > time_of(a, "leaseExpiry")?).then_some("lease_expired");
    }
    let last = time_of(a, "lastHeartbeatTime")?;
    let ttl = heartbeat_window(a["heartbeatTimeout"].as_str()?)?;
    (now > last.checked_add_signed(ttl)?).then_some("heartbeat_overdue")
}

/// A span as the person reads it: `45s`, `12m`, `5h`, `3d`.
fn span(d: Duration) -> String {
    let s = d.num_seconds().max(0);
    match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{}m", s / 60),
        7200..=172_799 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

fn clip(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

/// What matters about one job. The command is left out unless `full`, and then it
/// appears once.
pub fn summary(a: &Value, now: DateTime<Utc>, full: bool) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v.filter(|v| !v.is_null() && v != "") {
            m.insert(k.into(), v);
        }
    };
    let status = status_of(a).to_string();
    let result = &a["result"];
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| result.get(*k).filter(|v| !v.is_null()))
    };
    put("id", Some(json!(id_of(a))));
    put("status", Some(json!(status)));
    put("stallReason", stall_reason(a, now).map(|s| json!(s)));
    put("lastHeartbeatTime", a.get("lastHeartbeatTime").cloned());
    put("heartbeatTimeout", a.get("heartbeatTimeout").cloned());
    put("leaseExpiry", a.get("leaseExpiry").cloned());
    put("type", a["type"]["name"].as_str().map(|s| json!(s)));
    put("queue", a["taskQueue"].as_str().map(|s| json!(s)));
    put("worker", a["identity"].as_str().map(|s| json!(s)));
    put(
        "attempt",
        a["attempt"]
            .as_u64()
            .map(|n| match a["maximumAttempts"].as_u64() {
                Some(max) => json!(format!("{n}/{max}")),
                None => json!(n.to_string()),
            }),
    );
    put("deferCount", a.get("deferCount").cloned());
    put("lastBusyReason", a.get("lastBusyReason").cloned());
    put("notBefore", a.get("notBefore").cloned());
    put(
        "failureCause",
        a["failureCause"]
            .as_str()
            .map(|s| json!(if full { s.to_string() } else { clip(s, 400) })),
    );
    put("startTime", a.get("startTime").cloned());
    put("closeTime", a.get("closeTime").cloned());
    let dur = first(&["duration_ms", "durationMs"])
        .and_then(Value::as_f64)
        .map(|ms| Duration::milliseconds(ms as i64))
        .or_else(|| Some(time_of(a, "closeTime")? - time_of(a, "startTime")?));
    put("duration", dur.map(|d| json!(span(d))));
    put("exitCode", first(&["exit_code", "exitCode"]).cloned());
    let refs: Vec<Value> = result["artifacts"]
        .as_array()
        .map(|v| {
            v.iter()
                .filter_map(|x| x.get("ref").or_else(|| x.get("sha256")).cloned())
                .collect()
        })
        .unwrap_or_default();
    if !refs.is_empty() {
        put("artifacts", Some(Value::Array(refs)));
    }
    // A job nobody has touched says nothing else: say how long it has waited. A
    // retry (attempt 2 on, or a recorded failure) has been offered already.
    let untouched = a["attempt"].as_u64().unwrap_or(1) <= 1 && a.get("failureCause").is_none();
    if status == "SCHEDULED" && a.get("lastBusyReason").is_none() && untouched {
        let age = time_of(a, "startTime").map(|t| span(now - t));
        put(
            "waiting",
            Some(json!(match age {
                Some(age) => format!("not yet offered to a worker (age {age})"),
                None => "not yet offered to a worker".to_string(),
            })),
        );
    }
    if full {
        put("command", a["input"]["command"].as_str().map(|s| json!(s)));
    }
    Value::Object(m)
}

/// The order a person reads a job in.
const ORDER: &[&str] = &[
    "id",
    "status",
    "stallReason",
    "lastHeartbeatTime",
    "heartbeatTimeout",
    "leaseExpiry",
    "type",
    "queue",
    "worker",
    "attempt",
    "deferCount",
    "lastBusyReason",
    "notBefore",
    "waiting",
    "failureCause",
    "startTime",
    "closeTime",
    "duration",
    "exitCode",
    "artifacts",
    "command",
];

fn render_summary(s: &Value) -> String {
    let mut out = String::new();
    let Some(obj) = s.as_object() else {
        return out;
    };
    let known = ORDER.iter().filter_map(|k| obj.get_key_value(*k));
    let rest = obj.iter().filter(|(k, _)| !ORDER.contains(&k.as_str()));
    for (k, v) in known.chain(rest) {
        let v = match v {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| x.to_string())
                })
                .collect::<Vec<_>>()
                .join(", "),
            other => other.to_string(),
        };
        out.push_str(&format!("{k:<16}{v}\n"));
    }
    out
}

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Filter {
    pub status: Option<String>,
    pub study: Option<String>,
    pub queue: Option<String>,
    pub target: Option<String>,
    pub since: Option<DateTime<Utc>>,
}

/// `30m`, `2h`, `7d`, `90s` before `now`, or an absolute RFC 3339 time or date.
pub fn parse_since(raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let raw = raw.trim();
    if let Some((n, unit)) = raw.split_at_checked(raw.len().saturating_sub(1)) {
        if let Ok(n) = n.parse::<i64>() {
            let secs = match unit {
                "s" => Some(1),
                "m" => Some(60),
                "h" => Some(3600),
                "d" => Some(86_400),
                _ => None,
            };
            if let Some(secs) = secs {
                return Ok(now - Duration::seconds(n * secs));
            }
        }
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(raw) {
        return Ok(t.with_timezone(&Utc));
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).expect("midnight").and_utc());
    }
    bail!("--since takes a span like 30m, 2h, 7d or a date like 2026-12-01 (got {raw:?})")
}

fn norm_status(s: &str) -> String {
    let u = s.trim().to_ascii_uppercase();
    let u = u.strip_prefix(STATE_PREFIX).unwrap_or(&u);
    match u {
        "CANCELLED" => "CANCELED".into(),
        other => other.into(),
    }
}

/// Only the host segment identifies a worker. In particular the first
/// segment of an org-qualified queue does not identify a second host.
fn queue_host(queue: &str) -> Option<&str> {
    if let Some(path) = queue
        .strip_prefix("gpu:")
        .or_else(|| queue.strip_prefix("hanzod:"))
    {
        return Some(
            path.strip_suffix(".high")
                .or_else(|| path.strip_suffix(".low"))
                .unwrap_or(path),
        );
    }
    let q = queue.strip_prefix("queue:").unwrap_or(queue);
    let (path, class) = q.rsplit_once('.')?;
    if !matches!(class, "p1" | "p2" | "p3" | "p4") {
        return None;
    }
    path.rsplit('.').next()
}

fn matches(a: &Value, f: &Filter) -> bool {
    let queue = a["taskQueue"].as_str().unwrap_or("");
    f.status
        .as_ref()
        .is_none_or(|s| norm_status(s) == status_of(a))
        && f.study
            .as_ref()
            .is_none_or(|s| a["input"]["study_id"].as_str() == Some(s))
        && f.queue.as_ref().is_none_or(|q| {
            let want = q.strip_prefix("queue:").unwrap_or(q);
            queue.strip_prefix("queue:").unwrap_or(queue) == want
        })
        && f.target.as_ref().is_none_or(|t| {
            target_label(t).is_ok_and(|t| {
                queue_host(queue).or_else(|| a["input"]["target_machine"].as_str())
                    == Some(t.as_str())
            })
        })
        && f.since
            .is_none_or(|s| time_of(a, "startTime").is_some_and(|t| t >= s))
}

/// The matching jobs, newest first, at most `limit`.
pub fn select<'a>(acts: &'a [Value], f: &Filter, limit: usize) -> Vec<&'a Value> {
    let mut rows: Vec<&Value> = acts.iter().filter(|a| matches(a, f)).collect();
    rows.sort_by(|a, b| {
        let key = |x: &Value| {
            (
                x["startTime"].as_str().unwrap_or("").to_string(),
                id_of(x).to_string(),
            )
        };
        key(b).cmp(&key(a))
    });
    rows.truncate(limit);
    rows
}

fn age(a: &Value, key: &str, now: DateTime<Utc>) -> String {
    time_of(a, key).map_or("-".into(), |t| span(now - t))
}

fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = (0..head.len())
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain([head[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: Vec<&str>| {
        let mut s = cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
            .collect::<Vec<_>>()
            .join("  ");
        s.truncate(s.trim_end().len());
        s + "\n"
    };
    let mut out = line(head.to_vec());
    for r in rows {
        out += &line(r.iter().map(String::as_str).collect());
    }
    out
}

fn render_ls(rows: &[&Value], now: DateTime<Utc>) -> String {
    if rows.is_empty() {
        return "no jobs match\n".into();
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|a| {
            vec![
                id_of(a).to_string(),
                if stall_reason(a, now).is_some() {
                    "STALLED".to_string()
                } else {
                    status_of(a).to_string()
                },
                a["taskQueue"].as_str().unwrap_or("-").to_string(),
                a["identity"].as_str().unwrap_or("-").to_string(),
                age(a, "startTime", now),
            ]
        })
        .collect();
    table(&["ID", "STATUS", "QUEUE", "WORKER", "AGE"], &cells)
}

// ---------------------------------------------------------------------------
// fleet
// ---------------------------------------------------------------------------

// A build describes compiled support. It says nothing about the active
// device or model. Only project these fields from the newest live heartbeat.
fn embedded_build(raw: &Value) -> Option<Value> {
    let version = raw["version"].as_str()?;
    let mut parts = version.split('.');
    if version.len() > 48
        || !(0..3).all(|_| {
            parts
                .next()
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        })
        || parts.next().is_some()
    {
        return None;
    }
    let revision = raw["revision"]
        .as_str()
        .filter(|v| (7..=64).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit()));
    let backends = raw["backends"].as_array()?;
    if backends.is_empty() || backends.len() > 5 {
        return None;
    }
    for (i, name) in backends.iter().enumerate() {
        if !matches!(name.as_str()?, "cpu" | "cuda" | "metal" | "rocm" | "vulkan")
            || backends[..i].contains(name)
        {
            return None;
        }
    }
    Some(json!({"version":version, "revision":revision, "backends":backends}))
}

/// One worker: host, backends, memory, heartbeat age, and whether it is online.
pub fn worker(a: &Value, now: DateTime<Utc>) -> Value {
    let input = &a["input"];
    let mut backends: Vec<String> = Vec::new();
    for g in input["gpus"].as_array().into_iter().flatten() {
        if let Some(arch) = g["arch"].as_str() {
            if !backends.iter().any(|b| b == arch) {
                backends.push(arch.to_string());
            }
        }
    }
    if backends.is_empty() {
        backends.push("cpu".into());
    }
    let beat = time_of(a, "lastHeartbeatTime");
    let id = id_of(a);
    let online = !id.is_empty()
        && a["execution"]["runId"] == id
        && a["type"]["name"] == "fleet.worker"
        && a["taskQueue"] == "fleet"
        && matches!(
            a["status"].as_str(),
            Some("ACTIVITY_TASK_STATE_SCHEDULED" | "ACTIVITY_TASK_STATE_STARTED")
        )
        && beat.is_some_and(|t| {
            let age = now.signed_duration_since(t);
            age >= Duration::zero() && age <= Duration::seconds(ONLINE_SECS)
        });
    let mut m = Map::new();
    m.insert("host".into(), json!(id));
    m.insert("online".into(), json!(online));
    m.insert("backends".into(), json!(backends));
    if let Some(b) = input["memory"].as_u64() {
        m.insert(
            "memoryGiB".into(),
            json!((b as f64 / (1u64 << 30) as f64).round() as u64),
        );
    }
    if let Some(t) = beat.filter(|t| *t <= now) {
        m.insert(
            "heartbeatAgeSecs".into(),
            json!((now - t).num_seconds().max(0)),
        );
    }
    // Only the newest fresh details can establish occupancy. A missing
    // field means unknown even if an earlier sample or registration says idle.
    let details = ["lastHeartbeatDetails", "heartbeatDetails", "details"]
        .iter()
        .find_map(|&k| a.get(k).filter(|v| !v.is_null()))
        .filter(|_| online)
        .unwrap_or(&Value::Null);
    m.insert(
        "embeddedEngine".into(),
        json!(embedded_build(&details["embedded_engine"])),
    );
    let busy = details["busy"].as_bool();
    m.insert("busy".into(), json!(busy));
    m.insert(
        "sseConnected".into(),
        json!(details["sse_connected"].as_bool()),
    );
    if let Some(reason) = busy
        .filter(|&v| v)
        .and_then(|_| {
            details["busy_reason"]
                .as_str()
                .or_else(|| details["busyReason"].as_str())
        })
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 80
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
        })
    {
        m.insert("busyReason".into(), json!(reason));
    }
    Value::Object(m)
}

/// Workers worth showing, online first then by name; offline ones only with `all`.
pub fn fleet_rows(acts: &[Value], now: DateTime<Utc>, all: bool) -> Vec<Value> {
    let mut rows: Vec<Value> = acts
        .iter()
        .map(|a| worker(a, now))
        .filter(|w| all || w["online"] == true)
        .collect();
    rows.sort_by_key(|w| {
        (
            w["online"] != true,
            w["host"].as_str().unwrap_or("").to_string(),
        )
    });
    rows
}

fn render_fleet(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no workers online (use --all to list the ones that stopped answering)\n".into();
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|w| {
            let secs = w["heartbeatAgeSecs"]
                .as_i64()
                .map(|s| span(Duration::seconds(s)));
            vec![
                w["host"].as_str().unwrap_or("-").to_string(),
                if w["online"] == true {
                    "online"
                } else {
                    "offline"
                }
                .to_string(),
                w["backends"]
                    .as_array()
                    .map(|b| {
                        b.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default(),
                w["memoryGiB"]
                    .as_u64()
                    .map_or("-".into(), |g| format!("{g}G")),
                secs.map_or("-".into(), |s| format!("{s} ago")),
                w["embeddedEngine"]["version"]
                    .as_str()
                    .map_or("-".into(), |v| {
                        let e = &w["embeddedEngine"];
                        let backends = e["backends"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",");
                        let rev = e["revision"].as_str().unwrap_or("?");
                        format!("{v}@{rev} {backends}")
                    }),
                match w["busy"].as_bool() {
                    Some(true) => w["busyReason"].as_str().unwrap_or("yes"),
                    Some(false) => "no",
                    None => "unknown",
                }
                .to_string(),
            ]
        })
        .collect();
    table(
        &[
            "HOST",
            "STATE",
            "BACKEND",
            "MEMORY",
            "HEARTBEAT",
            "EMBEDDED BUILD",
            "BUSY",
        ],
        &cells,
    )
}

// ---------------------------------------------------------------------------
// the wire
// ---------------------------------------------------------------------------

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HttpStatusError>()
        .is_some_and(|err| err.status == 404)
}

/// What a namespace listing returned, and whether the cap cut it short.
struct Listing {
    rows: Vec<Value>,
    /// A cursor was still pending when the page cap was reached: older or newer
    /// records exist that this listing does not hold.
    truncated: bool,
}

impl Listing {
    /// Say so on stderr; a truncated list is never presented as complete.
    fn notice(&self) {
        if self.truncated {
            eprintln!(
                "truncated: more than {} records; the server lists oldest first, so the newest are missing",
                self.rows.len()
            );
        }
    }
}

/// Every record of a namespace, following `nextCursor` as `hanzod queue ls` does,
/// for at most `max_pages` pages.
async fn list_pages(seam: &Seam, path: &str, max_pages: usize) -> Result<Listing> {
    let mut rows = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    let mut pending = false;
    for _ in 0..max_pages {
        let mut query = vec![PAGE_SIZE.to_string()];
        if let Some(c) = &cursor {
            query.push(format!("cursor={c}"));
        }
        let page = unwrap(
            seam.send_json(Method::GET, path, &query, None, "queue list")
                .await?,
        );
        rows.extend(entries(&page));
        match next_cursor(&page) {
            Some(next) if seen.insert(next.clone()) => {
                cursor = Some(next);
                pending = true;
            }
            _ => {
                pending = false;
                break;
            }
        }
    }
    Ok(Listing {
        rows,
        truncated: pending,
    })
}

async fn list_all(seam: &Seam, path: &str) -> Result<Listing> {
    list_pages(seam, path, MAX_PAGES).await
}

/// A job id as the engine mints them: short, no path syntax, and not made only of
/// dots (`.` would address `/activities/cancel`).
fn safe_id(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && !v.contains("..")
        && !v.chars().all(|c| c == '.')
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The `(workflowId, runId)` of a job named by either, preferring a live run.
fn resolve(acts: &[Value], id: &str) -> Option<(String, String)> {
    let pair = |a: &Value| {
        Some((
            a["execution"]["workflowId"].as_str()?.to_string(),
            a["execution"]["runId"].as_str()?.to_string(),
        ))
    };
    let by_wf = acts.iter().filter(|a| id_of(a) == id);
    by_wf
        .clone()
        .find(|a| !is_terminal(status_of(a)))
        .or_else(|| by_wf.clone().next())
        .or_else(|| {
            acts.iter()
                .find(|a| a["execution"]["runId"].as_str() == Some(id))
        })
        .and_then(pair)
}

/// Call `{path}/{id}/{id}{tail}`; on a 404 look the job up by run id and retry.
async fn on_job(
    seam: &Seam,
    method: Method,
    id: &str,
    tail: &str,
    body: Option<Value>,
) -> Result<Value> {
    if !safe_id(id) {
        bail!("invalid job id: {id}");
    }
    let action = format!("queue {id}");
    let direct = format!("{JOBS}/{}/{}{tail}", enc(id), enc(id));
    match seam
        .send_json(method.clone(), &direct, &[], body.clone(), &action)
        .await
    {
        Ok(v) => Ok(unwrap(v)),
        Err(e) if is_not_found(&e) => {
            let listing = list_all(seam, JOBS).await?;
            let (wf, run) = resolve(&listing.rows, id).ok_or_else(|| {
                if listing.truncated {
                    anyhow!(
                        "job {id} not found in the first {} records; the listing is truncated, so it may exist",
                        listing.rows.len()
                    )
                } else {
                    anyhow!("job {id} not found")
                }
            })?;
            if wf == id && run == id {
                return Err(e);
            }
            let path = format!("{JOBS}/{}/{}{tail}", enc(&wf), enc(&run));
            Ok(unwrap(
                seam.send_json(method, &path, &[], body, &action).await?,
            ))
        }
        Err(e) => Err(e),
    }
}

pub async fn run(seam: &Seam, cmd: QueueCommand) -> Result<()> {
    let now = Utc::now();
    match cmd {
        QueueCommand::Submit(a) => {
            let s = build(&a, now.timestamp() as u64)?;
            seam.send_json(
                Method::POST,
                JOBS,
                &[],
                Some(submit_body(&s)),
                "queue submit",
            )
            .await?;
            if a.json {
                println!("{}", json!({ "id": s.id, "queue": s.queue }));
            } else {
                println!("submitted {} on {}", s.id, s.queue);
            }
        }
        QueueCommand::Ls(a) => {
            let filter = Filter {
                status: a.status,
                study: a.study,
                queue: a.queue,
                target: a.target.as_deref().map(target_label).transpose()?,
                since: a
                    .since
                    .as_deref()
                    .map(|s| parse_since(s, now))
                    .transpose()?,
            };
            if a.limit == 0 {
                bail!("--limit must be a positive whole number");
            }
            let listing = list_all(seam, JOBS).await?;
            listing.notice();
            let rows = select(&listing.rows, &filter, a.limit);
            if a.json {
                let jobs: Vec<Value> = rows.iter().map(|r| summary(r, now, false)).collect();
                let out = json!({
                    "truncated": listing.truncated,
                    "fetched": listing.rows.len(),
                    "jobs": jobs,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", render_ls(&rows, now));
            }
        }
        QueueCommand::Get { id, full, json } => {
            let act = on_job(seam, Method::GET, &id, "", None).await?;
            let out = summary(&act, now, full);
            if json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", render_summary(&out));
            }
        }
        QueueCommand::Cancel { id, json } => {
            let reply = on_job(seam, Method::POST, &id, "/cancel", Some(json!({}))).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("cancel requested for {id}");
            }
        }
        QueueCommand::Fleet { all, json } => {
            let listing = list_all(seam, FLEET).await?;
            listing.notice();
            let rows = fleet_rows(&listing.rows, Utc::now(), all);
            if json {
                let out = json!({ "truncated": listing.truncated, "workers": rows });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", render_fleet(&rows));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_stalled_job_remains_started_until_the_engine_resolves_it() {
        let mut row = act("j", "STARTED", "gpu:node-a", "2026-12-15T02:00:00Z");
        row["lastHeartbeatTime"] = json!("2026-12-15T02:02:03Z");
        row["heartbeatTimeout"] = json!("60s");
        let view = summary(&row, now(), false);
        assert_eq!(view["stallReason"], "heartbeat_overdue");
        assert_eq!(view["status"], "STARTED");
        assert_eq!(view["lastHeartbeatTime"], row["lastHeartbeatTime"]);
        row["leaseExpiry"] = json!("2026-12-19T09:00:01Z");
        assert_eq!(stall_reason(&row, now()), None);
        row["leaseExpiry"] = json!("2026-12-19T08:59:59Z");
        assert_eq!(stall_reason(&row, now()), Some("lease_expired"));
        row["status"] = json!("ACTIVITY_TASK_STATE_COMPLETED");
        assert_eq!(stall_reason(&row, now()), None);
        assert_eq!(
            heartbeat_window("2m0.5s"),
            Some(Duration::milliseconds(120500))
        );
        for bad in ["", "0s", "1", "1s!", "-2s", "1.2.3s", "123456789000000h"] {
            assert_eq!(heartbeat_window(bad), None, "{bad}");
        }
    }

    fn now() -> DateTime<Utc> {
        t("2026-12-19T09:00:00Z")
    }

    fn act(id: &str, state: &str, queue: &str, start: &str) -> Value {
        json!({
            "attempt": 1,
            "execution": {"workflowId": id, "runId": id},
            "status": format!("{STATE_PREFIX}{state}"),
            "taskQueue": queue,
            "startTime": start,
            "type": {"name": "hanzod.run"},
            "input": {"command": "echo hi", "study_id": "st-1"},
        })
    }

    fn submit(command: &[&str]) -> SubmitArgs {
        SubmitArgs {
            name: "job".into(),
            target: None,
            org: None,
            class: "p3".into(),
            attempts: 2,
            backend: None,
            cpus: None,
            memory_gb: 1,
            disk_gb: None,
            timeout: None,
            model: None,
            out: None,
            candidate: None,
            study: None,
            benchmark: None,
            hypothesis: None,
            sync_cloud: false,
            artifact_paths: Vec::new(),
            json: false,
            command: command.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn submit_builds_the_hanzod_queue_names() {
        let mut a = submit(&["./check.sh"]);
        a.name = "rel".into();
        a.target = Some("gpu-1.local".into());
        a.class = "p1".into();
        a.backend = Some("nvfp4".into());
        a.memory_gb = 30;
        a.timeout = Some(900);
        let s = build(&a, 7).unwrap();
        assert_eq!(s.queue, "queue:gpu-1.p1");
        assert!(s.id.starts_with("rel-7-"));
        assert_eq!(s.input["required_backend"], "NVFP4");
        assert_eq!(s.input["memory_gb"], 30);
        assert_eq!(s.input["max_compute_seconds"], 900);
        assert_eq!(s.input["target_machine"], "gpu-1");
        assert_eq!(s.input["command"], "./check.sh");

        a.org = Some("Acme".into());
        let s = build(&a, 7).unwrap();
        assert_eq!(s.queue, "queue:acme.gpu-1.p1");
        assert_eq!(s.input["org"], "acme");

        let shared = build(&submit(&["echo", "a b", "it's"]), 1).unwrap();
        assert_eq!(shared.queue, "queue:any.p3");
        assert!(shared.input.get("target_machine").is_none());
        assert_eq!(shared.input["command"], "'echo' 'a b' 'it'\\''s'");
    }

    #[test]
    fn submit_carries_research_identity_and_outputs_dir() {
        let mut a = submit(&["run.sh"]);
        a.study = Some(" st-9 ".into());
        a.candidate = Some("c-1".into());
        a.benchmark = Some("bench".into());
        a.hypothesis = Some("h-1".into());
        a.sync_cloud = true;
        a.out = Some("/tmp/out dir".into());
        let s = build(&a, 1).unwrap();
        assert_eq!(s.input["study_id"], "st-9");
        assert_eq!(s.input["candidate_id"], "c-1");
        assert_eq!(s.input["benchmark"], "bench");
        assert_eq!(s.input["hypothesis_id"], "h-1");
        assert_eq!(s.input["sync_cloud"], true);
        assert_eq!(
            s.input["command"],
            "mkdir -p '/tmp/out dir' && OUTPUTS_DIR='/tmp/out dir' && export OUTPUTS_DIR && run.sh"
        );
        let body = submit_body(&s);
        assert_eq!(body["activityType"]["name"], "hanzod.run");
        assert_eq!(body["taskQueue"], "queue:any.p3");
        assert_eq!(body["retryPolicy"]["maximumAttempts"], 2);
    }

    #[test]
    fn artifact_paths_pass_through_and_are_checked() {
        let mut a = submit(&["run.sh"]);
        a.artifact_paths = vec!["out/result.json".into(), " logs/run.txt ".into()];
        let s = build(&a, 1).unwrap();
        assert_eq!(
            s.input["artifact_paths"],
            json!(["out/result.json", "logs/run.txt"])
        );
        assert!(build(&submit(&["x"]), 1)
            .unwrap()
            .input
            .get("artifact_paths")
            .is_none());

        for bad in [
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a\\..\\b",
            "C:\\x",
            "\\\\host\\s",
            "",
            "  ",
        ] {
            let mut a = submit(&["x"]);
            a.artifact_paths = vec![bad.into()];
            assert!(build(&a, 1).is_err(), "{bad:?}");
        }
        let mut a = submit(&["x"]);
        a.artifact_paths = (0..17).map(|i| format!("f{i}")).collect();
        assert!(build(&a, 1).unwrap_err().to_string().contains("at most 16"));
        a.artifact_paths.truncate(16);
        assert!(build(&a, 1).is_ok());
    }

    #[test]
    fn submit_refuses_empty_values() {
        let mut a = submit(&["x"]);
        a.study = Some(" ".into());
        assert!(build(&a, 1).is_err());
        let mut a = submit(&["x"]);
        a.target = Some("gpu-1".into());
        a.org = Some("--".into());
        assert!(build(&a, 1).is_err());
        assert!(build(&submit(&[]), 1).is_err());
    }

    #[test]
    fn summary_drops_the_command_unless_full() {
        let mut a = act("j1", "COMPLETED", "queue:gpu-1.p3", "2026-12-19T08:00:00Z");
        a["closeTime"] = json!("2026-12-19T08:01:34Z");
        a["identity"] = json!("gpu-1");
        a["maximumAttempts"] = json!(2);
        a["result"] = json!({
            "command": "echo hi", "exit_code": 0, "duration_ms": 94797,
            "artifacts": [{"ref": "sha256:aa", "path": "execution.log"}],
        });
        let s = summary(&a, now(), false);
        assert_eq!(s["status"], "COMPLETED");
        assert_eq!(s["worker"], "gpu-1");
        assert_eq!(s["attempt"], "1/2");
        assert_eq!(s["exitCode"], 0);
        assert_eq!(s["duration"], "94s");
        assert_eq!(s["artifacts"], json!(["sha256:aa"]));
        assert!(!s.to_string().contains("echo hi"));
        assert!(s.get("waiting").is_none());

        let full = summary(&a, now(), true);
        assert_eq!(full.to_string().matches("echo hi").count(), 1);
    }

    #[test]
    fn an_unoffered_job_says_how_long_it_has_waited() {
        let a = act("j1", "SCHEDULED", "queue:gpu-1.p4", "2026-12-19T08:48:00Z");
        let s = summary(&a, now(), false);
        assert_eq!(s["waiting"], "not yet offered to a worker (age 12m)");

        let mut b = a.clone();
        b["lastBusyReason"] = json!("local_gpu_lock_held");
        b["deferCount"] = json!(3);
        b["notBefore"] = json!("2026-12-19T09:05:00Z");
        let s = summary(&b, now(), false);
        assert!(s.get("waiting").is_none());
        assert_eq!(s["lastBusyReason"], "local_gpu_lock_held");
        assert_eq!(s["deferCount"], 3);
        assert_eq!(s["notBefore"], "2026-12-19T09:05:00Z");

        // A retry was offered already: it waits on notBefore, not on a first offer.
        let mut r = a.clone();
        r["attempt"] = json!(2);
        r["failureCause"] = json!("worker lost");
        r["notBefore"] = json!("2026-12-19T09:05:00Z");
        let s = summary(&r, now(), false);
        assert!(s.get("waiting").is_none());
        assert_eq!(s["failureCause"], "worker lost");
        assert_eq!(s["notBefore"], "2026-12-19T09:05:00Z");
    }

    #[test]
    fn ls_is_newest_first_and_filters() {
        let acts = vec![
            act("a-old", "FAILED", "queue:gpu-1.p3", "2026-12-01T00:00:00Z"),
            act(
                "b-new",
                "SCHEDULED",
                "queue:gpu-1.p4",
                "2026-12-19T08:50:00Z",
            ),
            act(
                "c-mid",
                "COMPLETED",
                "queue:acme.host-a.p3",
                "2026-12-18T00:00:00Z",
            ),
            act("d-any", "COMPLETED", "queue:any.p3", "2026-12-17T00:00:00Z"),
        ];
        let ids = |rows: Vec<&Value>| {
            rows.iter()
                .map(|r| id_of(r).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(select(&acts, &Filter::default(), 20)),
            ["b-new", "c-mid", "d-any", "a-old"]
        );
        assert_eq!(
            ids(select(&acts, &Filter::default(), 2)),
            ["b-new", "c-mid"]
        );
        let f = Filter {
            status: Some("cancelled".into()),
            ..Default::default()
        };
        assert!(select(&acts, &f, 20).is_empty());
        let f = Filter {
            status: Some("completed".into()),
            ..Default::default()
        };
        assert_eq!(ids(select(&acts, &f, 20)), ["c-mid", "d-any"]);
        let f = Filter {
            target: Some("host-a".into()),
            ..Default::default()
        };
        assert_eq!(ids(select(&acts, &f, 20)), ["c-mid"]);
        let f = Filter {
            target: Some("gpu-1".into()),
            ..Default::default()
        };
        assert_eq!(ids(select(&acts, &f, 20)), ["b-new", "a-old"]);
        let f = Filter {
            queue: Some("any.p3".into()),
            ..Default::default()
        };
        assert_eq!(ids(select(&acts, &f, 20)), ["d-any"]);
        let f = Filter {
            since: Some(parse_since("2d", now()).unwrap()),
            ..Default::default()
        };
        assert_eq!(ids(select(&acts, &f, 20)), ["b-new", "c-mid"]);
        let f = Filter {
            study: Some("nope".into()),
            ..Default::default()
        };
        assert!(select(&acts, &f, 20).is_empty());
    }

    #[test]
    fn since_takes_spans_and_dates() {
        assert_eq!(
            parse_since("90s", now()).unwrap(),
            t("2026-12-19T08:58:30Z")
        );
        assert_eq!(parse_since("7d", now()).unwrap(), t("2026-12-12T09:00:00Z"));
        assert_eq!(
            parse_since("2026-12-01", now()).unwrap(),
            t("2026-12-01T00:00:00Z")
        );
        assert_eq!(
            parse_since("2026-12-01T10:00:00Z", now()).unwrap(),
            t("2026-12-01T10:00:00Z")
        );
        assert!(parse_since("soon", now()).is_err());
        assert!(parse_since("", now()).is_err());
    }

    fn presence(beat: &str) -> Value {
        let mut row = act("node-a", "STARTED", "fleet", "2026-12-19T08:00:00Z");
        row["type"]["name"] = json!("fleet.worker");
        row["input"] = json!({"hostname":"node-a"});
        row["lastHeartbeatTime"] = json!(beat);
        row
    }

    #[test]
    fn fleet_requires_active_identity_and_precise_heartbeat() {
        let mut row = presence("2026-12-19T08:58:30Z");
        assert_eq!(worker(&row, now())["online"], true);
        for beat in [
            "2026-12-19T08:58:29.999999999Z",
            "2026-12-19T09:00:00.000000001Z",
            "bad",
        ] {
            row["lastHeartbeatTime"] = json!(beat);
            assert_eq!(worker(&row, now())["online"], false, "{beat}");
        }
        let mut row = presence("2026-12-19T09:00:00Z");
        for status in [
            "CANCELED",
            "FAILED",
            "TIMED_OUT",
            "COMPLETED",
            "NEW_STATE",
            "",
        ] {
            row["status"] = json!(format!("{STATE_PREFIX}{status}"));
            assert_eq!(worker(&row, now())["online"], false, "{status}");
        }
        row["status"] = json!("ACTIVITY_TASK_STATE_SCHEDULED");
        assert_eq!(worker(&row, now())["online"], true);
        row["execution"]["runId"] = json!("other");
        assert_eq!(worker(&row, now())["online"], false);
        row["execution"]["runId"] = json!("node-a");
        row["type"]["name"] = json!("other");
        assert_eq!(worker(&row, now())["online"], false);
    }

    #[test]
    fn fleet_distinguishes_compiled_backends_from_hardware() {
        let build = json!({"version":"1.7.118","revision":"06eb52c54a61","backends":["cpu","vulkan"],"args":"private"});
        for bad in [json!([]), json!(["cpu", "cpu"]), json!(["private"])] {
            let mut malformed = build.clone();
            malformed["backends"] = bad;
            assert!(embedded_build(&malformed).is_none());
        }
        let mut malformed = build.clone();
        malformed["version"] = json!("1.7.private");
        assert!(embedded_build(&malformed).is_none());
        malformed = build.clone();
        malformed["revision"] = json!("invalid/path");
        assert!(embedded_build(&malformed).unwrap()["revision"].is_null());
        let mut row = presence("2026-12-19T08:59:30Z");
        row["input"]["embedded_engine"] = build.clone();
        assert!(worker(&row, now())["embeddedEngine"].is_null());
        row["details"] = json!({"embedded_engine":build});
        let live = worker(&row, now());
        assert_eq!(live["embeddedEngine"]["backends"], json!(["cpu", "vulkan"]));
        let table = render_fleet(&[live]);
        assert!(table.contains("1.7.118@06eb52c54a61 cpu,vulkan"));
        assert!(!table.contains("private"));
        row["lastHeartbeatDetails"] = json!({"busy":false});
        assert!(worker(&row, now())["embeddedEngine"].is_null());
        row["lastHeartbeatDetails"] = json!({"embedded_engine":build});
        row["status"] = json!("ACTIVITY_TASK_STATE_COMPLETED");
        assert!(worker(&row, now())["embeddedEngine"].is_null());
    }

    #[test]
    fn fleet_distinguishes_unknown_load_and_expires_telemetry() {
        let mut row = presence("2026-12-19T08:59:30Z");
        row["lastBusyReason"] = json!("old");
        row["input"]["busy"] = json!(false);
        let w = worker(&row, now());
        assert!(w["busy"].is_null() && w["busyReason"].is_null());
        row["lastHeartbeatDetails"] =
            json!({"busy":true,"busy_reason":"gpu_lock","sse_connected":false});
        let w = worker(&row, now());
        assert_eq!(w["busy"], true);
        assert_eq!(w["busyReason"], "gpu_lock");
        assert_eq!(w["sseConnected"], false);
        row["lastHeartbeatDetails"] = json!({"busy":false});
        assert_eq!(worker(&row, now())["busy"], false);
        row["details"] = json!({"busy":false});
        row["lastHeartbeatDetails"] = json!({"busy":"false"});
        assert!(worker(&row, now())["busy"].is_null());
        row["lastHeartbeatDetails"] = json!({"busy":true,"busy_reason":"old","sse_connected":true});
        row["lastHeartbeatTime"] = json!("2026-12-19T08:58:29Z");
        let w = worker(&row, now());
        assert!(w["busy"].is_null() && w["sseConnected"].is_null() && w["busyReason"].is_null());
    }

    #[test]
    fn target_means_the_queue_host_not_its_organization() {
        let f = Filter {
            target: Some("Node_A.local.".into()),
            ..Default::default()
        };
        let on = |q| matches(&act("sample", "SCHEDULED", q, "2026-12-19T08:00:00Z"), &f);
        assert!(on("queue:lab.node-a.p3") && on("queue:node-a.p4"));
        assert!(on("gpu:node-a") && on("hanzod:node-a.high") && on("gpu:node-a.low"));
        assert!(!on("gpu:node-b.low") && !on("gpu:node-a.bad"));
        assert!(!on("queue:node-a.other.p3") && !on("queue:node-b.p3"));
        let mut a = submit(&["true"]);
        for bad in [
            "any.local",
            "node-a.local.bad",
            "node-a.local.local",
            "node/a",
            "...",
        ] {
            a.target = Some(bad.into());
            assert!(build(&a, 1000).is_err(), "{bad}");
        }
    }

    #[test]
    fn fleet_shows_only_active_workers_inside_the_presence_window() {
        let w = |host: &str, beat: &str, gpus: Value| {
            json!({
                "execution": {"workflowId": host, "runId": host},
                "status": "ACTIVITY_TASK_STATE_STARTED",
                "type": {"name":"fleet.worker"},
                "taskQueue": "fleet",
                "lastHeartbeatTime": beat,
                "input": {"hostname": host, "memory": 137_438_953_472u64, "gpus": gpus},
            })
        };
        let acts = vec![
            w(
                "host-b",
                "2026-12-19T08:59:30Z",
                json!([{"arch": "metal"}, {"arch": "metal"}]),
            ),
            w("host-a", "2026-12-19T08:58:30Z", json!([])),
            w("gone", "2026-12-18T00:00:00Z", json!([])),
        ];
        let rows = fleet_rows(&acts, now(), false);
        let hosts: Vec<_> = rows.iter().map(|r| r["host"].as_str().unwrap()).collect();
        assert_eq!(hosts, ["host-a", "host-b"]);
        assert_eq!(rows[1]["backends"], json!(["metal"]));
        assert_eq!(rows[0]["backends"], json!(["cpu"]));
        assert_eq!(rows[1]["memoryGiB"], 128);
        assert_eq!(rows[1]["heartbeatAgeSecs"], 30);

        let all = fleet_rows(&acts, now(), true);
        assert_eq!(all.len(), 3);
        assert_eq!(all[2]["host"], "gone");
        assert_eq!(all[2]["online"], false);
        assert!(render_fleet(&all).contains("offline"));
    }

    #[test]
    fn resolve_prefers_a_live_run_then_a_run_id() {
        let mut done = act("j1", "COMPLETED", "q", "2026-12-01T00:00:00Z");
        done["execution"]["runId"] = json!("r-old");
        let mut live = act("j1", "STARTED", "q", "2026-12-02T00:00:00Z");
        live["execution"]["runId"] = json!("r-live");
        let acts = vec![done, live];
        assert_eq!(resolve(&acts, "j1"), Some(("j1".into(), "r-live".into())));
        assert_eq!(resolve(&acts, "r-old"), Some(("j1".into(), "r-old".into())));
        assert_eq!(resolve(&acts, "nope"), None);
        assert!(!safe_id("a/b") && !safe_id("..") && safe_id("job-1_a.b"));
    }

    /// A one-route-table server: `(path-with-query) -> (status, body)`; records every request line.
    async fn serve(routes: Vec<(&'static str, u16, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = head.lines().next().unwrap_or("").to_string();
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(format!(
                    "{} {}",
                    line.split_whitespace().next().unwrap_or(""),
                    target
                ));
                let (code, body) = routes
                    .iter()
                    .find(|(p, _, _)| target.split('?').next() == Some(*p))
                    .map(|(_, c, b)| (*c, b.to_string()))
                    .unwrap_or((404, "{}".into()));
                let resp = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (base, seen)
    }

    #[tokio::test]
    async fn list_all_follows_next_cursor_and_stops_on_a_repeat() {
        let a1 = act("p1", "COMPLETED", "q", "2026-12-01T00:00:00Z");
        let (base, seen) = serve(vec![(
            "/v1/workflow/namespaces/gpu-jobs/activities",
            200,
            json!({"activities": [a1], "nextCursor": "again"}),
        )])
        .await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let all = list_all(&seam, JOBS).await.unwrap();
        // The server repeats its cursor: one fetch with none, one with it, then stop.
        assert_eq!(all.rows.len(), 2);
        assert!(!all.truncated, "a repeated cursor is the end, not a cut");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].contains("pageSize=200") && !seen[0].contains("cursor"));
        assert!(seen[1].contains("cursor=again"));
    }

    /// A server whose every page names a new cursor, so a listing only ends at the cap.
    async fn serve_endless() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut n = 0u32;
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                n += 1;
                let a = act(
                    &format!("old-{n}"),
                    "COMPLETED",
                    "q",
                    "2026-12-01T00:00:00Z",
                );
                let body = json!({"activities": [a], "nextCursor": format!("c{n}")}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        base
    }

    #[tokio::test]
    async fn a_listing_cut_by_the_page_cap_says_so() {
        let base = serve_endless().await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let cut = list_pages(&seam, JOBS, 3).await.unwrap();
        assert_eq!(cut.rows.len(), 3);
        assert!(cut.truncated);
    }

    #[tokio::test]
    async fn get_that_misses_in_a_truncated_listing_does_not_claim_absence() {
        // Every direct call 404s and the listing never ends: the miss must say the list was cut.
        let base = serve_endless().await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let cut = list_pages(&seam, JOBS, 2).await.unwrap();
        assert!(cut.truncated && resolve(&cut.rows, "recent-job").is_none());
    }

    #[test]
    fn ids_made_only_of_dots_are_refused() {
        for bad in [".", "..", "...", "", "a/b", "a b"] {
            assert!(!safe_id(bad), "{bad:?}");
        }
        assert!(safe_id("job-1_a.b") && safe_id(".hidden"));
    }

    #[test]
    fn zero_attempts_is_refused_by_the_parser() {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            s: SubmitArgs,
        }
        assert!(
            W::try_parse_from(["w", "--memory-gb", "1", "--attempts", "0", "--", "x"]).is_err()
        );
        let ok =
            W::try_parse_from(["w", "--memory-gb", "1", "--attempts", "1", "--", "x"]).unwrap();
        assert_eq!(ok.s.attempts, 1);
    }

    #[tokio::test]
    async fn text_in_a_gateway_error_cannot_redirect_a_cancel() {
        let (base, seen) = serve(vec![(
            "/v1/workflow/namespaces/gpu-jobs/activities/job-1/job-1/cancel",
            503,
            json!({"message": "backend (404) unavailable"}),
        )])
        .await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let err = on_job(&seam, Method::POST, "job-1", "/cancel", Some(json!({})))
            .await
            .unwrap_err();
        assert_eq!(err.downcast_ref::<HttpStatusError>().unwrap().status, 503);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_falls_back_to_the_run_id_on_404() {
        let mut rec = act("job-1", "STARTED", "queue:gpu-1.p3", "2026-12-19T08:00:00Z");
        rec["execution"]["runId"] = json!("run-9");
        let (base, seen) = serve(vec![
            (
                "/v1/workflow/namespaces/gpu-jobs/activities/job-1/run-9",
                200,
                rec.clone(),
            ),
            (
                "/v1/workflow/namespaces/gpu-jobs/activities",
                200,
                json!({"activities": [rec]}),
            ),
        ])
        .await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let got = on_job(&seam, Method::GET, "job-1", "", None).await.unwrap();
        assert_eq!(id_of(&got), "job-1");
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0],
            "GET /v1/workflow/namespaces/gpu-jobs/activities/job-1/job-1"
        );
        assert_eq!(
            seen.last().unwrap(),
            "GET /v1/workflow/namespaces/gpu-jobs/activities/job-1/run-9"
        );
    }

    #[tokio::test]
    async fn submit_and_cancel_hit_the_engine_routes() {
        let (base, seen) = serve(vec![
            (
                "/v1/workflow/namespaces/gpu-jobs/activities",
                200,
                json!({}),
            ),
            (
                "/v1/workflow/namespaces/gpu-jobs/activities/job-1/job-1/cancel",
                200,
                json!({}),
            ),
        ])
        .await;
        let seam = Seam::for_http_test(&base, "tok", None);
        run(&seam, QueueCommand::Submit(submit(&["hostname"])))
            .await
            .unwrap();
        run(
            &seam,
            QueueCommand::Cancel {
                id: "job-1".into(),
                json: true,
            },
        )
        .await
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], "POST /v1/workflow/namespaces/gpu-jobs/activities");
        assert_eq!(
            seen[1],
            "POST /v1/workflow/namespaces/gpu-jobs/activities/job-1/job-1/cancel"
        );
    }
}
