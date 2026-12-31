//! Cloud metadata only. Do not project free-text tasks, working directories or commands.

use super::{
    format_age_secs, format_rfc3339_age, is_model_label, is_sentinel, sanitize_host,
    AttributionGroupSummary, AttributionHealth, FleetWorkerView, LiveScientistView, RecentRunView,
    ScheduleView,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

fn parse_mib_to_gib(raw: &str) -> Option<u64> {
    let lower = raw.trim().to_ascii_lowercase();
    let num: f64 = lower
        .split_whitespace()
        .next()?
        .trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.')
        .parse()
        .ok()?;
    if lower.contains("mib") || lower.contains("mb") {
        Some((num / 1024.0).round() as u64)
    } else if lower.contains("gib") || lower.contains("gb") {
        Some(num.round() as u64)
    } else if num > 2048.0 {
        Some((num / 1024.0).round() as u64)
    } else {
        Some(num.round() as u64)
    }
}

pub(super) fn is_online_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "online" | "ready" | "idle" | "busy" | "running" | "active"
    )
}

// A worker's last registration advertises inventory and routing. Only the
// current heartbeat can report what its primary engine still has in memory.
fn recent(raw: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let at = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
    (at <= now && now.signed_duration_since(at) <= chrono::Duration::seconds(90)).then_some(at)
}

fn residency(
    w: &Value,
    beat: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<(Vec<String>, String)> {
    let report = w.get("residency")?;
    let observed = report.get("observed_at")?.as_str()?;
    if recent(observed, now)?.timestamp() > beat?.timestamp() {
        return None;
    }
    let models = report.get("models")?.as_array()?;
    if models.is_empty() || models.len() > 64 {
        return None;
    }
    let mut labels = Vec::with_capacity(models.len());
    for model in models {
        let label = model.as_str()?;
        if !is_model_label(label)
            || label.matches('/').count() > 1
            || labels.iter().any(|x| x == label)
        {
            return None;
        }
        labels.push(label.to_owned());
    }
    Some((labels, observed.to_string()))
}

pub fn parse_fleet_workers(
    raw: &Value,
    include_all: bool,
    now: DateTime<Utc>,
) -> Vec<FleetWorkerView> {
    let rows = ["workers", "devices", "data", "machines"]
        .iter()
        .find_map(|k| raw.get(*k).and_then(Value::as_array))
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();

    let mut by_host: BTreeMap<String, FleetWorkerView> = BTreeMap::new();
    let mut extras: Vec<FleetWorkerView> = Vec::new();

    for w in &rows {
        let id = w
            .get("id")
            .or_else(|| w.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let host_raw = w
            .get("hostname")
            .or_else(|| w.get("name"))
            .or_else(|| w.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if host_raw.is_empty() && id.is_empty() {
            continue;
        }
        let host = sanitize_host(if host_raw.is_empty() { &id } else { host_raw });
        let status = w
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("offline")
            .to_ascii_lowercase();

        let gpus = w.get("gpus").and_then(Value::as_array);
        let (gpu, vram_gib) = if let Some(arr) = gpus.filter(|a| !a.is_empty()) {
            let first = &arr[0];
            let name = first
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("GPU")
                .trim();
            let vram = first
                .get("memoryTotal")
                .or_else(|| first.get("memory_total"))
                .and_then(Value::as_str)
                .and_then(parse_mib_to_gib)
                .or_else(|| first.get("memory_gb").and_then(Value::as_u64));
            let label = if arr.len() > 1 {
                format!("{}x {name}", arr.len())
            } else {
                name.to_string()
            };
            (label, vram)
        } else {
            let mem_gib = w
                .get("memory")
                .and_then(Value::as_u64)
                .filter(|&b| b > 0)
                .map(|b| b >> 30);
            ("CPU-only".to_string(), mem_gib)
        };

        let util_pct = w
            .get("gpu_util")
            .or_else(|| w.get("gpuUtil"))
            .or_else(|| w.pointer("/details/gpu_util"))
            .and_then(Value::as_f64);

        let last_hb = w
            .get("lastHeartbeat")
            .or_else(|| w.get("last_heartbeat"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let heartbeat_age = last_hb
            .as_deref()
            .and_then(|ts| format_rfc3339_age(ts, now));

        let live = is_online_status(&status);
        let beat = last_hb
            .as_deref()
            .and_then(|ts| recent(ts, now))
            .filter(|_| live);
        let status = if live && beat.is_none() {
            "unknown".to_owned()
        } else {
            status
        };
        let busy = beat.is_some()
            && (matches!(status.as_str(), "busy" | "running" | "active")
                || ["busy", "gpuBusy", "gpu_busy"]
                    .iter()
                    .any(|k| w.get(k).and_then(Value::as_bool) == Some(true))
                || ["activeResearchRuns", "activeDevSessions"]
                    .iter()
                    .any(|k| w.get(k).and_then(Value::as_u64).is_some_and(|n| n > 0)));
        let util_pct = util_pct.filter(|u| beat.is_some() && (0.0..=100.0).contains(u));
        let host_headroom_bytes = beat.and_then(|_| w.get("memoryFree")?.as_u64());
        let (loaded_models, residency_observed_at) = residency(w, beat, now)
            .map(|(models, when)| (models, Some(when)))
            .unwrap_or_default();

        let view = FleetWorkerView {
            host: host.clone(),
            id: if id.is_empty() { host.clone() } else { id },
            status,
            busy,
            gpu,
            vram_gib,
            util_pct,
            host_headroom_bytes,
            loaded_models,
            residency_observed_at,
            last_heartbeat: last_hb,
            heartbeat_age,
        };

        // Collapse legacy `<host>-hanzod` / `<host>-queue` offline duplicates unless `--all`.
        let canonical_key = host
            .strip_suffix("-hanzod")
            .or_else(|| host.strip_suffix("-queue"))
            .unwrap_or(&host)
            .to_string();

        if include_all {
            extras.push(view);
        } else {
            let prefer_new = match by_host.get(&canonical_key) {
                None => true,
                Some(prev) => {
                    let new_online = is_online_status(&view.status);
                    let prev_online = is_online_status(&prev.status);
                    if new_online != prev_online {
                        new_online
                    } else if (view.host == canonical_key) != (prev.host == canonical_key) {
                        view.host == canonical_key
                    } else {
                        view.last_heartbeat.as_deref().unwrap_or("")
                            > prev.last_heartbeat.as_deref().unwrap_or("")
                    }
                }
            };
            if prefer_new {
                by_host.insert(canonical_key, view);
            }
        }
    }

    let mut workers: Vec<FleetWorkerView> = if include_all {
        extras
    } else {
        by_host.into_values().collect()
    };

    workers.sort_by(|a, b| {
        is_online_status(&b.status)
            .cmp(&is_online_status(&a.status))
            .then_with(|| a.host.cmp(&b.host))
    });
    workers
}
pub(super) fn parse_schedules(raw: &Value, namespace: &str) -> anyhow::Result<Vec<ScheduleView>> {
    use anyhow::{ensure, Context};
    ensure!(
        raw.get("error").is_none_or(Value::is_null) && raw.get("ok") != Some(&Value::Bool(false)),
        "schedule listing unavailable"
    );
    let rows = raw
        .get("schedules")
        .or_else(|| raw.get("data"))
        .unwrap_or(raw)
        .as_array()
        .context("missing schedule listing")?;
    let mut ids = HashSet::new();
    rows.iter()
        .map(|s| {
            let id = s
                .get("scheduleId")
                .or_else(|| s.get("id"))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .context("schedule ID missing")?;
            ensure!(
                s.get("namespace").is_none_or(|ns| ns == namespace) && ids.insert(id),
                "ambiguous schedule identity"
            );
            let paused = s
                .pointer("/state/paused")
                .or_else(|| s.get("paused"))
                .and_then(Value::as_bool)
                .context("missing schedule state")?;
            let queue = s
                .pointer("/action/taskQueue")
                .or_else(|| s.get("taskQueue"))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .context("missing schedule queue")?;
            let spec = [
                "/spec/cronString/0",
                "/spec/interval/0/interval",
                "/spec/cronExpressions/0",
                "/cron",
                "/spec/intervals/0/every",
            ]
            .iter()
            .find_map(|path| s.pointer(path).and_then(Value::as_str))
            .map(String::from);
            Ok(ScheduleView {
                namespace: namespace.to_owned(),
                id: id.to_owned(),
                state: if paused { "paused" } else { "active" }.to_owned(),
                queue: queue.to_owned(),
                spec,
            })
        })
        .collect()
}

pub fn parse_cloud_scientists(raw: &Value, now: DateTime<Utc>) -> Vec<LiveScientistView> {
    let rows = ["scientists", "agents", "data"]
        .iter()
        .find_map(|k| raw.get(*k).and_then(Value::as_array))
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for item in rows {
        // Support both flat agent objects and host-grouped `{ host, agents: [...] }` shapes.
        if let Some(nested) = item.get("agents").and_then(Value::as_array) {
            let host = item
                .get("host")
                .or_else(|| item.get("hostname"))
                .and_then(Value::as_str)
                .map(sanitize_host)
                .unwrap_or_else(|| "unknown".to_string());
            let parent_seen = item
                .get("last_seen")
                .or_else(|| item.get("ts"))
                .and_then(Value::as_str);
            for a in nested {
                out.push(scientist_row_from_value(a, Some(&host), parent_seen, now));
            }
        } else {
            out.push(scientist_row_from_value(&item, None, None, now));
        }
    }
    out
}

fn scientist_row_from_value(
    v: &Value,
    default_host: Option<&str>,
    default_ts: Option<&str>,
    now: DateTime<Utc>,
) -> LiveScientistView {
    let host = v
        .get("host")
        .or_else(|| v.get("hostname"))
        .or_else(|| v.get("agent_host"))
        .and_then(Value::as_str)
        .map(sanitize_host)
        .or_else(|| default_host.map(String::from))
        .unwrap_or_else(|| "unknown".to_string());
    let harness = v
        .get("harness")
        .or_else(|| v.get("agent_harness"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let model = v
        .get("model")
        .or_else(|| v.get("agent_model"))
        .and_then(Value::as_str)
        .filter(|s| is_model_label(s))
        .map(String::from);
    let pid = v
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
        .or_else(|| {
            v.get("agent_id")
                .and_then(Value::as_str)
                .and_then(|s| s.rsplit_once(':').or_else(|| s.rsplit_once('-')))
                .and_then(|(_, tail)| tail.parse::<u32>().ok())
        });
    let age_s = v.get("age_s").and_then(Value::as_u64);
    let raw_ts = v
        .get("last_seen")
        .or_else(|| v.get("lastSeen"))
        .or_else(|| v.get("ts"))
        .and_then(Value::as_str)
        .or(default_ts);
    let last_seen = raw_ts
        .and_then(|ts| format_rfc3339_age(ts, now))
        .or_else(|| age_s.map(|s| format!("up {}", format_age_secs(s))));
    LiveScientistView {
        host,
        harness,
        model,
        pid,
        age_s,
        last_seen,
        source: "cloud".to_string(),
    }
}

pub fn compute_attribution_health(correlate_val: &Value) -> AttributionHealth {
    let root = correlate_val.get("upstream").unwrap_or(correlate_val);
    let raw_groups = root
        .get("groups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut groups = Vec::new();
    let mut total_runs = 0u64;
    let mut attributed_runs = 0u64;
    let mut unattributed_runs = 0u64;

    for g in raw_groups {
        let harness = g
            .get("agent_harness")
            .and_then(Value::as_str)
            .unwrap_or("unattributed")
            .to_string();
        let model = g
            .get("agent_model")
            .and_then(Value::as_str)
            .filter(|s| is_model_label(s))
            .unwrap_or("unattributed")
            .to_string();
        let complete = g.get("complete_count").and_then(Value::as_u64).unwrap_or(0);
        let runs = g
            .get("run_count")
            .or_else(|| g.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(complete);
        let attributed = !is_sentinel(&harness) || !is_sentinel(&model);
        total_runs = total_runs.saturating_add(runs);
        if attributed {
            attributed_runs = attributed_runs.saturating_add(runs);
        } else {
            unattributed_runs = unattributed_runs.saturating_add(runs);
        }
        groups.push(AttributionGroupSummary {
            harness,
            model,
            runs,
            complete,
            attributed,
        });
    }

    groups.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.harness.cmp(&b.harness)));
    let health_pct = if total_runs == 0 {
        0.0
    } else {
        (attributed_runs as f64) * 100.0 / (total_runs as f64)
    };
    AttributionHealth {
        total_runs,
        attributed_runs,
        unattributed_runs,
        health_pct,
        groups,
    }
}

pub(super) fn parse_newest_runs(raw: &Value, limit: usize) -> Vec<RecentRunView> {
    let rows = raw
        .get("data")
        .or_else(|| raw.get("runs"))
        .or_else(|| raw.pointer("/upstream/data"))
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();

    rows.into_iter()
        .take(limit)
        .filter_map(|r| {
            let id = r
                .get("id")
                .or_else(|| r.get("run_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())?
                .to_string();
            let benchmark = r
                .get("benchmark")
                .or_else(|| r.get("benchmark_id"))
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let harness = r
                .get("agent_harness")
                .and_then(Value::as_str)
                .filter(|s| !is_sentinel(s))
                .unwrap_or("unattributed")
                .to_string();
            let model = r
                .get("agent_model")
                .and_then(Value::as_str)
                .filter(|s| is_model_label(s))
                .unwrap_or("unattributed")
                .to_string();
            let completion = r
                .get("completion")
                .or_else(|| r.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            Some(RecentRunView {
                id,
                benchmark,
                harness,
                model,
                completion,
            })
        })
        .collect()
}
