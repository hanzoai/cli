//! Project agent reports. The managed queue has separate worker bindings.
use super::StepProgress;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FleetAgentRow {
    pub agent_id: String,
    pub session: String,
    pub harness: String,
    pub llm: String,
    pub machine: String,
    pub hardware: String,
    pub backend: String,
    pub model: String,
    pub study: String,
    pub phase: String,
    pub step_current: Option<u64>,
    pub step_total: Option<u64>,
    pub step_text: String,
    pub progress_pct: Option<f64>,
    pub metric: String,
    pub job_id: String,
    pub eta: String,
    pub lease_health: String,
    pub ttl_seconds: Option<u64>,
    pub ttl_remaining_seconds: Option<i64>,
    pub expires_at: String,
    pub last_heartbeat_at: String,
    pub stale: bool,
    pub collision: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FleetAlert {
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FleetSnapshot {
    pub agents: Vec<FleetAgentRow>,
    pub alerts: Vec<FleetAlert>,
}

fn str_field(obj: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    String::new()
}

fn u64_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_u64() {
                return Some(n);
            }
            if let Some(n) = v.as_i64().filter(|n| *n >= 0) {
                return Some(n as u64);
            }
        }
    }
    None
}

fn i64_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_i64() {
                return Some(n);
            }
            if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
                return Some(n.round() as i64);
            }
        }
    }
    None
}

fn f64_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(n) = obj
            .get(*key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
        {
            return Some(n);
        }
    }
    None
}

fn bool_field(obj: &Map<String, Value>, keys: &[&str]) -> bool {
    for key in keys {
        if let Some(b) = obj.get(*key).and_then(Value::as_bool) {
            return b;
        }
    }
    false
}

fn parse_agent_row(val: &Value) -> Option<FleetAgentRow> {
    let obj = val.as_object()?;
    let agent_id = str_field(obj, &["agent_id", "id", "agent"]);
    if agent_id.is_empty() {
        return None;
    }

    let mut step_current = u64_field(obj, &["step_current", "current_step"]);
    let mut step_total = u64_field(obj, &["step_total", "total_steps"]);
    let mut step_text = String::new();
    if let Some(step_val) = obj.get("step") {
        if let Some(s) = step_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(parsed) = StepProgress::parse(s) {
                step_current.get_or_insert(parsed.current);
                step_total.get_or_insert(parsed.total);
            } else {
                step_text = s.to_string();
            }
        } else if let Some(n) = step_val.as_u64() {
            step_current.get_or_insert(n);
        }
    }

    let lease_obj = obj.get("lease").and_then(Value::as_object);
    let lease_health = {
        let top = str_field(obj, &["status", "lease_health", "health", "lease_status"]);
        if !top.is_empty() {
            top
        } else if let Some(l) = lease_obj {
            str_field(l, &["health", "status"])
        } else {
            String::new()
        }
    };
    let ttl_seconds = u64_field(obj, &["ttl_seconds", "ttl"])
        .or_else(|| lease_obj.and_then(|l| u64_field(l, &["ttl_seconds", "ttl"])));
    let ttl_remaining_seconds = i64_field(
        obj,
        &[
            "ttl_remaining_seconds",
            "remaining_seconds",
            "ttl_remaining",
            "expires_in_seconds",
        ],
    )
    .or_else(|| {
        lease_obj.and_then(|l| {
            i64_field(
                l,
                &[
                    "ttl_remaining_seconds",
                    "remaining_seconds",
                    "ttl_remaining",
                    "expires_in_seconds",
                ],
            )
        })
    });
    let expires_at = {
        let top = str_field(obj, &["expires_at"]);
        if !top.is_empty() {
            top
        } else if let Some(l) = lease_obj {
            str_field(l, &["expires_at"])
        } else {
            String::new()
        }
    };
    let stale = bool_field(obj, &["stale", "is_stale"])
        || lease_health.eq_ignore_ascii_case("stale")
        || lease_health.eq_ignore_ascii_case("expired")
        || ttl_remaining_seconds.is_some_and(|rem| rem <= 0);
    let collision = bool_field(obj, &["collision", "has_collision", "conflicting"])
        || lease_health.eq_ignore_ascii_case("collision");

    Some(FleetAgentRow {
        agent_id,
        session: str_field(obj, &["session_name", "session", "track"]),
        harness: str_field(obj, &["agent_harness", "harness"]),
        llm: str_field(obj, &["agent_llm", "llm", "driving_llm", "agent_model"]),
        machine: str_field(obj, &["machine_id", "machine", "node", "host"]),
        hardware: str_field(obj, &["hardware_class", "hardware", "gpu", "accelerator"]),
        backend: str_field(obj, &["gpu_backend", "backend"]),
        model: str_field(obj, &["target_model", "model", "zoo_model"]),
        study: str_field(obj, &["study_id", "study"]),
        phase: str_field(obj, &["phase"]),
        step_current: step_current.or_else(|| step_total.map(|_| 0)),
        step_total,
        step_text,
        progress_pct: f64_field(obj, &["progress_pct", "progress"]),
        metric: str_field(obj, &["last_metric", "metric", "metrics_summary"]),
        job_id: str_field(obj, &["job_id", "job"]),
        eta: str_field(obj, &["eta"]),
        lease_health,
        ttl_seconds,
        ttl_remaining_seconds,
        expires_at,
        last_heartbeat_at: str_field(obj, &["last_heartbeat_at"]),
        stale,
        collision,
    })
}

fn parse_alert_item(val: &Value, default_kind: &str) -> Option<FleetAlert> {
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(FleetAlert {
            kind: default_kind.to_ascii_uppercase(),
            message: s.to_string(),
        });
    }
    let obj = val.as_object()?;
    let raw_kind = str_field(obj, &["kind", "type", "severity"]);
    let kind = if raw_kind.is_empty() {
        default_kind.to_ascii_uppercase()
    } else {
        raw_kind.to_ascii_uppercase()
    };
    let mut message = str_field(obj, &["message", "detail", "summary", "reason"]);
    if message.is_empty() {
        let mut parts = Vec::new();
        let machine = str_field(obj, &["machine", "node"]);
        let model = str_field(obj, &["model", "target_model", "resource"]);
        if !machine.is_empty() {
            parts.push(format!("machine={machine}"));
        }
        if !model.is_empty() {
            parts.push(format!("model={model}"));
        }
        let agent = str_field(obj, &["agent_id", "agent"]);
        if !agent.is_empty() {
            parts.push(format!("agent={agent}"));
        }
        if let Some(agents) = obj.get("agents").and_then(Value::as_array) {
            let names: Vec<&str> = agents
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !names.is_empty() {
                parts.push(format!("agents=[{}]", names.join(", ")));
            }
        }
        message = parts.join(" ");
    }
    if message.is_empty() {
        return None;
    }
    Some(FleetAlert { kind, message })
}

impl FleetSnapshot {
    /// Parse a `GET /v1/zoo/fleet` JSON payload (supporting top-level `agents`,
    /// `fleet`, or `{ "data": ... }` envelopes plus `alerts`, `collisions`, and
    /// `stale` / `stale_agents` arrays).
    pub fn from_value(val: &Value) -> Self {
        let root = val.get("data").filter(|d| d.is_object()).unwrap_or(val);

        let raw_agents = root
            .get("agents")
            .and_then(Value::as_array)
            .or_else(|| root.get("fleet").and_then(Value::as_array));

        let agents: Vec<FleetAgentRow> = raw_agents
            .map(|arr| arr.iter().filter_map(parse_agent_row).collect())
            .unwrap_or_default();

        let mut alerts = Vec::new();
        let mut seen = BTreeSet::new();
        fn push_alert(
            alerts: &mut Vec<FleetAlert>,
            seen: &mut BTreeSet<String>,
            alert: FleetAlert,
        ) {
            let key = format!("{}:{}", alert.kind, alert.message);
            if seen.insert(key) {
                alerts.push(alert);
            }
        }

        for source in [root, val] {
            if let Some(arr) = source.get("alerts").and_then(Value::as_array) {
                for item in arr {
                    if let Some(a) = parse_alert_item(item, "ALERT") {
                        push_alert(&mut alerts, &mut seen, a);
                    }
                }
            }
            if let Some(arr) = source.get("collisions").and_then(Value::as_array) {
                for item in arr {
                    if let Some(a) = parse_alert_item(item, "COLLISION") {
                        push_alert(&mut alerts, &mut seen, a);
                    }
                }
            }
            for stale_key in ["stale", "stale_agents"] {
                if let Some(arr) = source.get(stale_key).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(a) = parse_alert_item(item, "STALE") {
                            push_alert(&mut alerts, &mut seen, a);
                        }
                    }
                }
            }
        }

        // Only Cloud has the org/project lease and collision context.
        // Multiple reports about one model do not prove conflicting grants.
        Self { agents, alerts }
    }
}

fn dash_if_empty(s: &str) -> &str {
    if s.trim().is_empty() {
        "-"
    } else {
        s.trim()
    }
}

fn truncate(s: &str, max: usize) -> String {
    let clean = s.replace(['\n', '\r'], " ");
    let count = clean.chars().count();
    if count <= max {
        clean
    } else if max <= 1 {
        "…".to_string()
    } else {
        let head: String = clean.chars().take(max - 1).collect();
        format!("{head}…")
    }
}

fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let mut out = String::new();
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        out.push_str(&format!("{:<width$}", h, width = widths[i]));
    }
    out.push('\n');
    for (i, w) in widths.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        out.push_str(&"-".repeat(*w));
    }
    out.push('\n');
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let w = widths.get(i).copied().unwrap_or(cell.len());
            out.push_str(&format!("{:<width$}", cell, width = w));
        }
        out.push('\n');
    }
    out
}

fn format_agent_cell(row: &FleetAgentRow) -> String {
    let text = if !row.session.is_empty() && row.session != row.agent_id {
        format!("{} ({})", row.agent_id, row.session)
    } else {
        row.agent_id.clone()
    };
    truncate(&text, 28)
}

fn format_llm_cell(row: &FleetAgentRow) -> String {
    let text = match (row.llm.is_empty(), row.harness.is_empty()) {
        (false, false) => format!("{} [{}]", row.llm, row.harness),
        (false, true) => row.llm.clone(),
        (true, false) => row.harness.clone(),
        (true, true) => "-".to_string(),
    };
    truncate(&text, 28)
}

fn format_machine_cell(row: &FleetAgentRow) -> String {
    let mut base = match (row.machine.is_empty(), row.hardware.is_empty()) {
        (false, false) => format!("{} · {}", row.machine, row.hardware),
        (false, true) => row.machine.clone(),
        (true, false) => row.hardware.clone(),
        (true, true) => String::new(),
    };
    if !row.backend.is_empty() {
        if base.is_empty() {
            base = row.backend.clone();
        } else {
            base.push_str(&format!(" ({})", row.backend));
        }
    }
    if base.is_empty() {
        "-".to_string()
    } else {
        truncate(&base, 30)
    }
}

fn format_model_cell(row: &FleetAgentRow) -> String {
    let text = match (row.model.is_empty(), row.study.is_empty()) {
        (false, false) => format!("{} [{}]", row.model, row.study),
        (false, true) => row.model.clone(),
        (true, false) => format!("[{}]", row.study),
        (true, true) => "-".to_string(),
    };
    truncate(&text, 28)
}

fn format_phase_progress_cell(row: &FleetAgentRow) -> String {
    let mut parts = Vec::new();
    if !row.phase.is_empty() {
        parts.push(row.phase.clone());
    }
    match (row.step_current, row.step_total) {
        (Some(cur), Some(tot)) if tot > 0 => {
            let pct = row
                .progress_pct
                .unwrap_or_else(|| ((cur as f64) * 100.0) / (tot as f64));
            parts.push(format!("{cur}/{tot} ({pct:.0}%)"));
        }
        (Some(cur), None) => parts.push(format!("step {cur}")),
        _ if !row.step_text.is_empty() => parts.push(row.step_text.clone()),
        _ if row.progress_pct.is_some() => {
            parts.push(format!("{:.0}%", row.progress_pct.unwrap_or(0.0)));
        }
        _ => {}
    }
    if !row.eta.is_empty() {
        parts.push(format!("ETA {}", row.eta));
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        truncate(&parts.join(" "), 32)
    }
}

fn format_metric_cell(row: &FleetAgentRow) -> String {
    if !row.metric.is_empty() {
        truncate(&row.metric, 30)
    } else if !row.job_id.is_empty() {
        truncate(&format!("job:{}", row.job_id), 30)
    } else {
        "-".to_string()
    }
}

fn remaining_seconds(row: &FleetAgentRow, now: DateTime<Utc>) -> Option<i64> {
    if let Some(rem) = row.ttl_remaining_seconds {
        return Some(rem);
    }
    if !row.expires_at.is_empty() {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&row.expires_at) {
            return Some((dt.with_timezone(&Utc) - now).num_seconds());
        }
    }
    None
}

fn format_lease_health_cell(row: &FleetAgentRow, now: DateTime<Utc>) -> String {
    if matches!(
        row.lease_health.as_str(),
        "completed" | "failed" | "expired"
    ) {
        return row.lease_health.clone();
    }
    let rem = remaining_seconds(row, now);
    if row.collision {
        return match rem {
            Some(s) if s > 0 => format!("COLLISION ({s}s)"),
            _ => "COLLISION".to_string(),
        };
    }
    if row.stale {
        return match rem {
            Some(s) if s < 0 => format!("STALE ({}s ago)", -s),
            Some(0) => "STALE (0s)".to_string(),
            _ => "STALE".to_string(),
        };
    }
    if !row.lease_health.is_empty() {
        return match rem {
            Some(s) => format!("{} ({s}s)", row.lease_health),
            None => row.lease_health.clone(),
        };
    }
    if let Some(s) = rem {
        if s <= 0 {
            format!("STALE ({}s ago)", (-s).max(0))
        } else if s <= 60 {
            format!("expiring ({s}s)")
        } else {
            format!("healthy ({s}s)")
        }
    } else if let Some(ttl) = row.ttl_seconds {
        format!("ttl {ttl}s")
    } else {
        "-".to_string()
    }
}

/// Render the crisp terminal table and active collision/stale alerts for
/// `hanzo science fleet`.
pub fn render_fleet(snapshot: &FleetSnapshot) -> String {
    render_fleet_at(snapshot, Utc::now())
}

pub(crate) fn render_fleet_at(snapshot: &FleetSnapshot, now: DateTime<Utc>) -> String {
    let mut out = String::new();
    let total = snapshot.agents.len();
    out.push_str("Zoo Science Fleet · self-reported sessions\n");
    out.push_str("Use hanzo zoo fleet for managed jobs and execution evidence.\n");
    if total == 0 {
        out.push_str("No matching heartbeat reports.\n");
    } else {
        let count = |status: &str| {
            snapshot
                .agents
                .iter()
                .filter(|r| r.lease_health.eq_ignore_ascii_case(status))
                .count()
        };
        out.push_str(&format!(
            "{total} reports · {} active · {} stale · {} expired · {} completed · {} failed\n\n",
            count("active"),
            count("stale"),
            count("expired"),
            count("completed"),
            count("failed")
        ));
        let headers = [
            "AGENT",
            "DRIVING LLM",
            "MACHINE / GPU",
            "TARGET MODEL",
            "PHASE / PROGRESS",
            "METRIC",
            "REPORT STATUS",
            "LAST REPORT (UTC)",
        ];
        let rows: Vec<Vec<String>> = snapshot
            .agents
            .iter()
            .map(|row| {
                vec![
                    format_agent_cell(row),
                    format_llm_cell(row),
                    format_machine_cell(row),
                    format_model_cell(row),
                    format_phase_progress_cell(row),
                    format_metric_cell(row),
                    format_lease_health_cell(row, now),
                    dash_if_empty(&row.last_heartbeat_at).to_owned(),
                ]
            })
            .collect();
        out.push_str(&render_table(&headers, &rows));
    }

    if !snapshot.alerts.is_empty() {
        out.push_str(&format!("\nACTIVE ALERTS ({}):\n", snapshot.alerts.len()));
        for alert in &snapshot.alerts {
            out.push_str(&format!("  [{}] {}\n", alert.kind, alert.message));
        }
    } else {
        out.push_str("\nNo alerts returned.\n");
    }

    out
}
