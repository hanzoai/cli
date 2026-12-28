//! The one Science door: every build, test, benchmark, eval, training and model
//! run is started, read and cancelled through `/v1/science/runs`, and computers
//! are read from `/v1/science/machines`. Cloud picks the queue and resolves
//! machine names; the CLI sends what was typed and shows what cloud answers.
//!
//! A route cloud does not answer is reported as that. There is no other road.

use anyhow::{anyhow, bail, Result};
use hanzo_client::Method;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

use crate::commands::product::{enc, HttpStatusError, Seam};
use crate::runtime::jobs::SseEventParser;
use crate::runtime::ReproducibilityPin;

pub const RUNS_PATH: &str = "/v1/science/runs";
pub const MACHINES_PATH: &str = "/v1/science/machines";
/// Cloud's event stream. It says that something ended; the run is then re-read.
const EVENTS_PATH: &str = "/v1/flow/events";
const DEFAULT_WAIT_SECS: u64 = 600;

pub const KINDS: &[&str] = &["build", "test", "bench", "eval", "train", "serve"];

/// The body of `POST /v1/science/runs`.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RunSpec {
    pub dispatch: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifact_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub study_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hypothesis_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_questions: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experiment_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reproducibility: Option<ReproducibilityPin>,
    /// The same `run_id` again, under a fresh idempotency key.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retry: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// One argument is a shell line and is kept as written; several are quoted so
/// their boundaries survive the worker's `/bin/sh -lc`.
pub fn shell_command(words: &[String]) -> Result<String> {
    let line = match words {
        [one] => one.trim().to_string(),
        [first, ..] if !first.trim().is_empty() => {
            words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")
        }
        _ => String::new(),
    };
    if line.is_empty() {
        bail!("a command is required after `--`");
    }
    Ok(line)
}

fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:=,@%".contains(&b));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn valid_id(id: &str) -> Result<&str> {
    let id = id.trim();
    if id.is_empty() || id.contains('/') || id.contains("..") {
        bail!("invalid run id {id:?}");
    }
    Ok(id)
}

pub fn run_path(id: &str) -> Result<String> {
    Ok(format!("{RUNS_PATH}/{}", enc(valid_id(id)?)))
}

pub fn cancel_path(id: &str) -> Result<String> {
    Ok(format!("{}/cancel", run_path(id)?))
}

fn unanswered(method: &str, path: &str, status: u16) -> anyhow::Error {
    anyhow!("cloud does not answer {method} {path} (HTTP {status})")
}

async fn call(
    seam: &Seam,
    method: Method,
    path: &str,
    query: &[String],
    body: Option<Value>,
    action: &str,
) -> Result<Value> {
    let verb = method.to_string();
    seam.send_json(method, path, query, body, action)
        .await
        .map_err(|err| match err.downcast_ref::<HttpStatusError>() {
            // 404 on one run is also "no such run": cloud's own words are kept.
            Some(e) if matches!(e.status, 404 | 405 | 501) => {
                unanswered(&verb, path, e.status).context(err.to_string())
            }
            _ => err,
        })
}

pub async fn submit(seam: &Seam, spec: &RunSpec) -> Result<Value> {
    if !KINDS.contains(&spec.kind.as_str()) {
        bail!(
            "invalid run kind {:?}; must be one of: {}",
            spec.kind,
            KINDS.join(", ")
        );
    }
    if spec.command.trim().is_empty() {
        bail!("a run needs a command");
    }
    let mut spec = spec.clone();
    spec.dispatch = true;
    let body = serde_json::to_value(&spec)?;
    let reply = call(seam, Method::POST, RUNS_PATH, &[], Some(body), "start run").await?;
    if reply.get("dispatched").and_then(Value::as_bool) == Some(false) {
        bail!("cloud recorded the run but did not start it: {reply}");
    }
    if id_of(&reply).is_empty() {
        bail!("cloud answered POST {RUNS_PATH} without a run id: {reply}");
    }
    Ok(reply)
}

/// Record a run measured elsewhere: the same route with `dispatch` false.
pub async fn record(seam: &Seam, spec: &RunSpec) -> Result<Value> {
    let mut spec = spec.clone();
    spec.dispatch = false;
    let body = serde_json::to_value(&spec)?;
    call(seam, Method::POST, RUNS_PATH, &[], Some(body), "record run").await
}

/// Send run `id` to its machine again, as a new run, from what cloud reports of it.
pub async fn again(seam: &Seam, id: &str) -> Result<Value> {
    let was = get(seam, id).await?;
    let field = |key: &str| Some(text(&was, &[key]).to_string()).filter(|s| !s.is_empty());
    let spec = RunSpec {
        kind: field("kind").unwrap_or_default(),
        command: field("command")
            .ok_or_else(|| anyhow!("run {id} reports no command, so it cannot be sent again"))?,
        target: field("target").or_else(|| field("machine")),
        required_backend: field("required_backend"),
        memory_gb: was["memory_gb"].as_u64(),
        timeout_seconds: was["timeout_seconds"].as_u64(),
        artifact_paths: was["artifact_paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        repo: field("repo"),
        git_ref: field("ref"),
        study_id: field("study_id"),
        benchmark_id: field("benchmark_id"),
        candidate_id: field("candidate_id"),
        mode: field("mode"),
        ..Default::default()
    };
    submit(seam, &spec).await
}

/// The id cloud's events carry for a run: its job when it has one.
pub fn event_id(run: &Value, id: &str) -> String {
    match text(run, &["job_id"]) {
        "" => id.to_string(),
        job => job.to_string(),
    }
}

/// Start a run and, when `wait` is set, hold until it ends.
pub async fn start(seam: &Seam, spec: &RunSpec, wait: bool) -> Result<Value> {
    let reply = submit(seam, spec).await?;
    if !wait {
        return Ok(reply);
    }
    let timeout = Duration::from_secs(spec.timeout_seconds.unwrap_or(DEFAULT_WAIT_SECS));
    self::wait(seam, id_of(&reply), timeout).await
}

/// The whole reply: the queue's `runs` and the research ledger beside them.
pub async fn read_runs(seam: &Seam, query: &[String]) -> Result<Value> {
    call(seam, Method::GET, RUNS_PATH, query, None, "list runs").await
}

pub async fn list(seam: &Seam, query: &[String]) -> Result<Vec<Value>> {
    let reply = read_runs(seam, query).await?;
    rows(&reply, "runs").ok_or_else(|| {
        anyhow!(
            "cloud does not answer the run list on GET {RUNS_PATH} yet: the reply has no `runs`"
        )
    })
}

pub async fn get(seam: &Seam, id: &str) -> Result<Value> {
    let path = run_path(id)?;
    call(seam, Method::GET, &path, &[], None, "read run").await
}

pub async fn cancel(seam: &Seam, id: &str, reason: Option<&str>) -> Result<Value> {
    let path = cancel_path(id)?;
    let body = reason.map(|reason| json!({ "reason": reason }));
    call(seam, Method::POST, &path, &[], body, "cancel run").await
}

pub async fn machines(seam: &Seam) -> Result<Vec<Value>> {
    let reply = call(seam, Method::GET, MACHINES_PATH, &[], None, "list machines").await?;
    rows(&reply, "machines")
        .ok_or_else(|| anyhow!("GET {MACHINES_PATH} answered without `machines`: {reply}"))
}

/// Hold until the run ends. No polling: the run is read once, then again only
/// when the event stream says something ended or the stream itself closes.
pub async fn wait(seam: &Seam, id: &str, timeout: Duration) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    let mut attempt = 0u32;
    loop {
        let run = get(seam, id).await?;
        if is_terminal(&run) {
            return Ok(run);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let why = why_of(&run);
            let why = if why.is_empty() {
                String::new()
            } else {
                format!(", waiting: {why}")
            };
            bail!(
                "timed out waiting for run {id} (state {}{why})",
                state_of(&run)
            );
        }
        let mut stream = seam
            .open_sse(EVENTS_PATH, &[], left.min(Duration::from_secs(30)))
            .await
            .map_err(|err| match err.downcast_ref::<HttpStatusError>() {
                Some(e) if matches!(e.status, 404 | 405 | 501) => {
                    unanswered("GET", EVENTS_PATH, e.status)
                }
                _ => err,
            })?;
        let (mut parser, mut buf) = (SseEventParser::default(), String::new());
        'stream: loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(Ok(Some(bytes))) = tokio::time::timeout(left, stream.chunk()).await else {
                break;
            };
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(nl) = buf.find('\n') {
                let line: String = buf.drain(..=nl).collect();
                let ended = parser
                    .feed_line(line.trim_end_matches('\n'))
                    .is_some_and(|ev| ev.is_terminal());
                if ended {
                    let run = get(seam, id).await?;
                    if is_terminal(&run) {
                        return Ok(run);
                    }
                    continue 'stream;
                }
            }
        }
        // The stream closed early: back off before asking for another.
        attempt = attempt.saturating_add(1);
        let backoff = Duration::from_millis(250 << attempt.min(5));
        tokio::time::sleep(backoff.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

fn rows(reply: &Value, key: &str) -> Option<Vec<Value>> {
    reply.get(key).and_then(Value::as_array).cloned()
}

/// The first of `keys` that holds text, a number, or an object with a name.
fn text<'a>(value: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .filter_map(|k| value.get(*k))
        .find_map(|v| {
            v.as_str()
                .or_else(|| v.get("name").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

pub fn id_of(run: &Value) -> &str {
    text(run, &["run_id", "id"])
}

pub fn state_of(run: &Value) -> &str {
    text(run, &["state", "status"])
}

pub fn machine_of(run: &Value) -> &str {
    text(run, &["machine_name", "machine", "target"])
}

pub fn asker_of(run: &Value) -> &str {
    text(run, &["asked_by"])
}

pub fn why_of(run: &Value) -> &str {
    text(run, &["waiting"])
}

pub fn is_terminal(run: &Value) -> bool {
    matches!(
        state_of(run).to_ascii_lowercase().as_str(),
        "completed"
            | "succeeded"
            | "failed"
            | "canceled"
            | "cancelled"
            | "timed_out"
            | "terminated"
    )
}

pub fn succeeded(run: &Value) -> bool {
    matches!(
        state_of(run).to_ascii_lowercase().as_str(),
        "completed" | "succeeded"
    )
}

fn or_dash(s: &str) -> &str {
    if s.is_empty() {
        "-"
    } else {
        s
    }
}

pub fn render_runs(runs: &[Value]) -> String {
    let mut out = format!(
        "{:<44} {:<6} {:<12} {:<16} {:<24} WHY",
        "RUN", "KIND", "STATE", "MACHINE", "ASKED BY"
    );
    for run in runs {
        out.push_str(&format!(
            "\n{:<44} {:<6} {:<12} {:<16} {:<24} {}",
            or_dash(id_of(run)),
            or_dash(text(run, &["kind"])),
            or_dash(state_of(run)),
            or_dash(machine_of(run)),
            or_dash(asker_of(run)),
            or_dash(why_of(run)),
        ));
    }
    out
}

pub fn render_run(run: &Value) -> String {
    let mut out = format!(
        "run      {}\nstate    {}\nmachine  {}\nasked by {}",
        or_dash(id_of(run)),
        or_dash(state_of(run)),
        or_dash(machine_of(run)),
        or_dash(asker_of(run)),
    );
    if !why_of(run).is_empty() {
        out.push_str(&format!("\nwaiting  {}", why_of(run)));
    }
    if !text(run, &["error"]).is_empty() {
        out.push_str(&format!("\nerror    {}", text(run, &["error"])));
    }
    if let Some(code) = run.get("exit_code").and_then(Value::as_i64) {
        out.push_str(&format!("\nexit     {code}"));
    }
    for artifact in run
        .get("artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let shown = artifact
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| artifact.to_string());
        out.push_str(&format!("\nartifact {shown}"));
    }
    let tail = output_of(run);
    if !tail.is_empty() {
        out.push_str(&format!("\n\n{}", tail.trim_end()));
    }
    out
}

pub fn output_of(run: &Value) -> &str {
    text(run, &["output_tail", "output"])
}

pub fn render_machines(machines: &[Value]) -> String {
    let mut out = format!(
        "{:<38} {:<16} {:<8} {:<10} RUNNING",
        "DEVICE", "NAME", "ONLINE", "MEMORY GB"
    );
    for m in machines {
        let online = match m.get("online").and_then(Value::as_bool) {
            Some(true) => "yes",
            Some(false) => "no",
            None => "-",
        };
        let memory = m
            .get("memory_gb")
            .and_then(Value::as_u64)
            .map_or_else(|| "-".to_string(), |gb| gb.to_string());
        let running = m
            .get("runs")
            .and_then(Value::as_array)
            .map(|runs| {
                runs.iter()
                    .map(|r| r.as_str().unwrap_or_else(|| id_of(r)))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "\n{:<38} {:<16} {:<8} {:<10} {}",
            or_dash(text(m, &["device_id", "id"])),
            or_dash(text(m, &["name"])),
            online,
            memory,
            or_dash(&running),
        ));
    }
    out
}

#[cfg(test)]
#[path = "science_runs_tests.rs"]
mod tests;
