//! `hanzo science heartbeat` & `hanzo science fleet` — live Zoo Science agent
//! heartbeats (`POST /v1/zoo/agents/heartbeat`, `DELETE /v1/zoo/agents/<id>`)
//! and real-time fleet visibility (`GET /v1/zoo/fleet`) with collision and
//! stale-lease alerting.
//!
//! Self-reports use the active Hanzo IAM session and configured transport.
//! Managed jobs and execution receipts are accessed through `hanzo zoo fleet`.

use anyhow::{bail, Context, Result};
use chrono::DateTime;
use clap::Args;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::Write;

use crate::commands::product::{enc, Seam};

#[path = "science_fleet_table.rs"]
mod table;
pub use table::{render_fleet, FleetSnapshot};

pub const HEARTBEAT_PATH: &str = "/v1/zoo/agents/heartbeat";
pub const AGENT_DELETE_PREFIX: &str = "/v1/zoo/agents";
pub const FLEET_PATH: &str = "/v1/zoo/fleet";
pub const DEFAULT_HARNESS: &str = "hanzo-cli";
pub const DEFAULT_HEARTBEAT_TTL_SECS: u64 = 300;
const MAX_HEARTBEAT_TTL_SECS: u64 = 3600;

pub const HEARTBEAT_BACKENDS: &[&str] = &["metal", "cuda", "rocm", "vulkan", "cpu"];
pub const HEARTBEAT_PHASES: &[&str] = &[
    "train", "distill", "quantize", "gate", "bench", "audit", "eval", "idle", "blocked",
];

// ── Validated CLI Types & Parsers ────────────────────────────────────────────

/// Parsed `CUR/TOT` progress step for `hanzo science heartbeat --step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepProgress {
    pub current: u64,
    pub total: u64,
}

impl StepProgress {
    /// Parse a `CUR/TOT` step string (e.g. `42/100`), rejecting zero totals,
    /// negative/non-numeric inputs, extra slashes, and `current > total`.
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        let mut parts = trimmed.split('/');
        let cur_str = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("invalid --step {raw:?}; expected CUR/TOT (e.g. 42/100)"))?;
        let tot_str = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("invalid --step {raw:?}; expected CUR/TOT (e.g. 42/100)"))?;
        if parts.next().is_some() {
            return Err(format!(
                "invalid --step {raw:?}; expected exactly one '/' (CUR/TOT)"
            ));
        }
        let current: u64 = cur_str.parse().map_err(|_| {
            format!("invalid --step current {cur_str:?}; expected non-negative integer")
        })?;
        let total: u64 = tot_str
            .parse()
            .map_err(|_| format!("invalid --step total {tot_str:?}; expected positive integer"))?;
        if total == 0 {
            return Err("invalid --step: total must be >= 1".to_string());
        }
        if current > total {
            return Err(format!(
                "invalid --step {raw:?}: current ({current}) exceeds total ({total})"
            ));
        }
        Ok(Self { current, total })
    }

    /// Percentage complete rounded to 0.1%.
    pub fn progress_pct(self) -> f64 {
        ((self.current as f64) * 1000.0 / (self.total as f64)).round() / 10.0
    }
}

fn parse_non_empty(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("value must not be empty".to_string());
    }
    Ok(trimmed.to_string())
}

fn parse_positive_u64(raw: &str) -> std::result::Result<u64, String> {
    let n: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid positive integer {raw:?}"))?;
    if n == 0 {
        return Err("ttl must be >= 1".to_string());
    }
    Ok(n)
}

pub fn parse_backend(raw: &str) -> std::result::Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if HEARTBEAT_BACKENDS.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!(
            "invalid backend {raw:?}; must be one of: {}",
            HEARTBEAT_BACKENDS.join(", ")
        ))
    }
}

pub fn parse_phase(raw: &str) -> std::result::Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if HEARTBEAT_PHASES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!(
            "invalid phase {raw:?}; must be one of: {}",
            HEARTBEAT_PHASES.join(", ")
        ))
    }
}

// ── CLI Argument Structs ─────────────────────────────────────────────────────

#[derive(Args, Debug, Clone)]
pub struct HeartbeatArgs {
    /// Unique agent ID (defaults to `$HANZO_AGENT_ID` or `<hostname>-<pid>`)
    #[arg(long, value_name = "ID", value_parser = parse_non_empty)]
    pub agent: Option<String>,
    /// Logical session or track name
    #[arg(long, value_name = "NAME")]
    pub session: Option<String>,
    /// Agent harness (antigravity, claude, codex, hanzo-agent or custom)
    #[arg(long, value_name = "NAME", default_value = DEFAULT_HARNESS)]
    pub harness: String,
    /// Driving LLM model (e.g. `claude-opus-4-6`, `gpt-5.4`, `zen7`)
    #[arg(long, value_name = "MODEL")]
    pub llm: Option<String>,
    /// Machine identifier (e.g. `dgx`, `isis`, `ra`, `evo`)
    #[arg(long, value_name = "ID")]
    pub machine: Option<String>,
    /// Hardware / GPU class (e.g. `gb10-blackwell`, `m4-max-128gb`)
    #[arg(long, value_name = "CLASS")]
    pub hardware: Option<String>,
    /// Execution backend (`metal|cuda|rocm|vulkan|cpu`)
    #[arg(long, value_name = "BACKEND", value_parser = parse_backend)]
    pub backend: Option<String>,
    /// Target Zoo model (e.g. `zen7-35b-a3b`, `zen6-9b-ptq1`)
    #[arg(long, value_name = "TARGET_ZOO_MODEL")]
    pub model: Option<String>,
    /// Associated Science study ID
    #[arg(long, value_name = "STUDY_ID")]
    pub study: Option<String>,
    /// Work phase (`train|distill|quantize|gate|bench|audit|eval|idle|blocked`)
    #[arg(long, value_name = "PHASE", value_parser = parse_phase)]
    pub phase: Option<String>,
    /// Progress step as `CUR/TOT` (e.g. `42/100`)
    #[arg(long, value_name = "CUR/TOT", value_parser = StepProgress::parse)]
    pub step: Option<StepProgress>,
    /// Latest live metric summary text (e.g. `loss=0.412 tok/s=68.4`)
    #[arg(long, value_name = "TEXT")]
    pub metric: Option<String>,
    /// Associated job ID
    #[arg(long, value_name = "JOB_ID")]
    pub job: Option<String>,
    /// Estimated time remaining (e.g. `12m`, `1h30m`)
    #[arg(long, value_name = "TEXT")]
    pub eta: Option<String>,
    /// Heartbeat lifetime in seconds (1–3600)
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = DEFAULT_HEARTBEAT_TTL_SECS,
        value_parser = parse_positive_u64
    )]
    pub ttl: u64,
    /// Mark agent work complete and deregister (`DELETE /v1/zoo/agents/<id>`)
    #[arg(long)]
    pub done: bool,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct FleetArgs {
    /// Filter agent reports by declared machine ID
    #[arg(long, value_name = "ID")]
    pub machine: Option<String>,
    /// Filter agent reports by target Zoo model
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Filter fleet by work phase (`train|distill|quantize|gate|bench|audit|eval|idle|blocked`)
    #[arg(long, value_name = "PHASE", value_parser = parse_phase)]
    pub phase: Option<String>,
    /// Emit raw JSON output
    #[arg(long)]
    pub json: bool,
}

// ── Agent ID, Path & Payload Builders ────────────────────────────────────────

fn local_hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

/// Resolve the effective agent ID with precedence:
/// explicit `--agent` > `$HANZO_AGENT_ID` > `<hostname>-<pid>`.
pub fn resolve_agent_id(
    explicit: Option<&str>,
    env_agent_id: Option<&str>,
    host: &str,
    pid: u32,
) -> String {
    if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    if let Some(id) = env_agent_id.map(str::trim).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    let clean_host = host.trim();
    let host_part = if clean_host.is_empty() {
        "localhost"
    } else {
        clean_host
    };
    format!("{host_part}-{pid}")
}

fn effective_agent_id(explicit: Option<&str>) -> String {
    let env_id = std::env::var("HANZO_AGENT_ID").ok();
    let host = local_hostname();
    resolve_agent_id(explicit, env_id.as_deref(), &host, std::process::id())
}

/// Build the percent-encoded `DELETE /v1/zoo/agents/<id>` path for `--done`.
pub fn agent_delete_path(agent_id: &str) -> String {
    format!("{AGENT_DELETE_PREFIX}/{}", enc(agent_id))
}

fn insert_opt_str(obj: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    if let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert(key.to_string(), json!(v));
    }
}

/// Construct the JSON payload sent to `POST /v1/zoo/agents/heartbeat`.
pub fn build_heartbeat_payload(args: &HeartbeatArgs, agent_id: &str) -> Value {
    let mut obj = Map::new();
    obj.insert("agent_id".to_string(), json!(agent_id));
    let harness = args.harness.trim().to_ascii_lowercase();
    // The CLI is only the submitting client. It is not an agent harness.
    if !harness.is_empty() && harness != DEFAULT_HARNESS {
        obj.insert("agent_harness".into(), json!(harness));
    }
    obj.insert("ttl_seconds".to_string(), json!(args.ttl));

    insert_opt_str(&mut obj, "session_name", args.session.as_deref());
    insert_opt_str(&mut obj, "agent_llm", args.llm.as_deref());
    insert_opt_str(&mut obj, "machine_id", args.machine.as_deref());
    insert_opt_str(&mut obj, "hardware_class", args.hardware.as_deref());
    insert_opt_str(&mut obj, "gpu_backend", args.backend.as_deref());
    insert_opt_str(&mut obj, "target_model", args.model.as_deref());
    insert_opt_str(&mut obj, "study_id", args.study.as_deref());
    insert_opt_str(&mut obj, "phase", args.phase.as_deref());
    if let Some(step) = args.step {
        obj.insert("step_current".to_string(), json!(step.current));
        obj.insert("step_total".to_string(), json!(step.total));
    }
    insert_opt_str(&mut obj, "last_metric", args.metric.as_deref());
    insert_opt_str(&mut obj, "job_id", args.job.as_deref());
    insert_opt_str(&mut obj, "eta", args.eta.as_deref());

    Value::Object(obj)
}

fn build_fleet_query(args: &FleetArgs) -> Vec<String> {
    let mut q = Vec::new();
    if let Some(m) = args
        .machine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        q.push(format!("machine_id={}", enc(m)));
    }
    if let Some(m) = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        q.push(format!("target_model={}", enc(m)));
    }
    if let Some(p) = args
        .phase
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        q.push(format!("phase={}", enc(p)));
    }
    q
}

pub(super) fn validate_id(id: &str) -> Result<()> {
    if id.len() > 128
        || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".:_-".contains(&c))
    {
        bail!("use a stable agent ID with letters, digits, dots, colons, underscores or dashes")
    }
    Ok(())
}

fn validate_payload(body: &Value) -> Result<()> {
    let fields = body.as_object().context("invalid heartbeat")?;
    validate_id(body["agent_id"].as_str().unwrap_or_default())?;
    if fields
        .values()
        .filter_map(Value::as_str)
        .any(|s| s.len() > 256 || s.chars().any(char::is_control))
    {
        bail!("a heartbeat field exceeds the server limit or contains a control character");
    }
    if fields.get("target_model").is_none() && fields.get("phase").is_none() {
        bail!("specify --model or --phase to report the session");
    }
    if let Some(h) = body["agent_harness"].as_str() {
        if !matches!(
            h,
            "antigravity" | "claude" | "codex" | "hanzo-agent" | "custom"
        ) {
            bail!("--harness must be antigravity, claude, codex, hanzo-agent or custom");
        }
    }
    if !matches!(
        body["ttl_seconds"].as_u64(),
        Some(1..=MAX_HEARTBEAT_TTL_SECS)
    ) {
        bail!("--ttl must be 1–3600 seconds");
    }
    if body["step_total"]
        .as_u64()
        .is_some_and(|n| n > i64::MAX as u64)
    {
        bail!("step exceeds the server's range");
    }
    Ok(())
}

fn report(row: &Value) -> Result<()> {
    validate_id(row["agent_id"].as_str().unwrap_or_default())?;
    let at = row["last_heartbeat_at"]
        .as_str()
        .context("heartbeat report missing its time")?;
    if row["source"] != "declared"
        || DateTime::parse_from_rfc3339(at).is_err()
        || !matches!(
            row["status"].as_str(),
            Some("active" | "stale" | "expired" | "completed" | "failed")
        )
    {
        bail!("Zoo returned a heartbeat without a valid source, time or status");
    }
    Ok(())
}

fn verify_ack(reply: &Value, expected: &Value) -> Result<()> {
    let row = &reply["agent"];
    report(row)?;
    if reply["visibility"] != "private_included" || row["status"] != "active" {
        bail!("Zoo returned no private active heartbeat acknowledgement");
    }
    for (key, value) in expected.as_object().context("invalid heartbeat request")? {
        // Go may omit the initial step when its value is zero.
        if key == "step_current" && value == 0 && row.get(key).is_none() {
            continue;
        }
        if row.get(key) != Some(value) {
            bail!("heartbeat acknowledgement does not match {key}. Inspect hanzo science fleet before retrying");
        }
    }
    Ok(())
}

fn verify_delete(reply: &Value, id: &str) -> Result<()> {
    if reply["deleted"] != true || reply["agent_id"] != id || reply["status"] != "completed" {
        bail!("missing completion receipt for that agent. Inspect hanzo science fleet before retrying");
    }
    Ok(())
}

fn verify_fleet(reply: &Value, query: &FleetArgs) -> Result<()> {
    if reply["visibility"] != "private_included" || !reply["alerts"].is_array() {
        bail!("Zoo did not return a scoped private fleet report");
    }
    let rows = reply["agents"]
        .as_array()
        .context("Zoo did not return agent reports")?;
    let mut seen = BTreeSet::new();
    for row in rows {
        report(row)?;
        if !seen.insert(row["agent_id"].as_str().unwrap_or_default()) {
            bail!("duplicate agent ID in private Zoo fleet");
        }
        for (key, filter) in [
            ("machine_id", &query.machine),
            ("target_model", &query.model),
            ("phase", &query.phase),
        ] {
            if filter
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|value| {
                    !row[key]
                        .as_str()
                        .unwrap_or_default()
                        .eq_ignore_ascii_case(value)
                })
            {
                bail!("Zoo did not honor the {key} filter");
            }
        }
    }
    Ok(())
}

fn render_heartbeat_confirmation(args: &HeartbeatArgs, agent_id: &str) -> String {
    if args.done {
        return format!("heartbeat done: deregistered agent={agent_id}\n");
    }
    let mut parts = vec![format!("agent={agent_id}")];
    if let Some(phase) = args.phase.as_deref() {
        parts.push(format!("phase={phase}"));
    }
    if let Some(model) = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("model={model}"));
    }
    if let Some(machine) = args
        .machine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("machine={machine}"));
    }
    if let Some(step) = args.step {
        parts.push(format!(
            "step={}/{} ({:.0}%)",
            step.current,
            step.total,
            step.progress_pct()
        ));
    }
    parts.push(format!("ttl={}s", args.ttl));
    format!("heartbeat ok: {}\n", parts.join(" "))
}

// ── Command Runners ──────────────────────────────────────────────────────────

pub async fn run_heartbeat(seam: &Seam, args: HeartbeatArgs, default_json: bool) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    execute_heartbeat(seam, args, default_json, &mut stdout).await
}

pub(crate) async fn execute_heartbeat(
    seam: &Seam,
    args: HeartbeatArgs,
    default_json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let as_json = args.json || default_json;
    let agent_id = effective_agent_id(args.agent.as_deref());

    validate_id(&agent_id)?;
    let reply = if args.done {
        if args.agent.is_none()
            && std::env::var("HANZO_AGENT_ID")
                .ok()
                .is_none_or(|v| v.trim().is_empty())
        {
            bail!("--done requires the original --agent or HANZO_AGENT_ID");
        }
        let reply = seam
            .send_json(
                Method::DELETE,
                &agent_delete_path(&agent_id),
                &[],
                None,
                "deregister Zoo Science agent heartbeat",
            )
            .await?;
        verify_delete(&reply, &agent_id)?;
        reply
    } else {
        let payload = build_heartbeat_payload(&args, &agent_id);
        validate_payload(&payload)?;
        let reply = seam
            .send_json(
                Method::POST,
                HEARTBEAT_PATH,
                &[],
                Some(payload.clone()),
                "emit Zoo Science agent heartbeat",
            )
            .await?;
        verify_ack(&reply, &payload)?;
        reply
    };

    if as_json {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&reply).context("serializing heartbeat response")?
        )?;
    } else {
        write!(out, "{}", render_heartbeat_confirmation(&args, &agent_id))?;
    }
    Ok(())
}

pub async fn run_fleet(seam: &Seam, args: FleetArgs, default_json: bool) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    execute_fleet(seam, args, default_json, &mut stdout).await
}

pub(crate) async fn execute_fleet(
    seam: &Seam,
    args: FleetArgs,
    default_json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let as_json = args.json || default_json;
    let query = build_fleet_query(&args);
    let reply = seam
        .send_json(
            Method::GET,
            FLEET_PATH,
            &query,
            None,
            "fetch Zoo Science agent fleet",
        )
        .await?;
    verify_fleet(&reply, &args)?;
    if as_json {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&reply).context("serializing fleet response")?
        )?;
    } else {
        let snapshot = FleetSnapshot::from_value(&reply);
        write!(out, "{}", render_fleet(&snapshot))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "science_fleet_tests.rs"]
mod tests;
