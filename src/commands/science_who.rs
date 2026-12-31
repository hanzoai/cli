//! Cloud fleet, scientist declarations and GPU queue. Local diagnostics are opt-in.

mod cloud;
mod display;
mod local;
mod queue;
#[cfg(test)]
mod tests;

use crate::commands::gpu::{self, GpuLineage};
use crate::commands::product::Seam;
use crate::commands::science::{is_science_unavailable_error, send_with_fallback};
use crate::config::Config;
use crate::runtime::jobs::{workflow_read_namespaces, DEFAULT_FLOW_NAMESPACE};
use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::Args;
use cloud::{
    compute_attribution_health, is_online_status, parse_cloud_scientists, parse_fleet_workers,
    parse_newest_runs, parse_schedules,
};
use display::render_report;
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Args, Debug, Clone, Default)]
pub struct WhoArgs {
    /// Include legacy/duplicate offline worker entries in the fleet table
    #[arg(long)]
    pub all: bool,
    /// Maximum number of recent jobs and runs to show
    #[arg(long, default_value_t = 8)]
    pub limit: usize,
    /// Include separate diagnostics from local processes and the local engine
    #[arg(long)]
    pub include_local: bool,
    /// Emit structured JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FleetWorkerView {
    pub host: String,
    pub id: String,
    pub status: String,
    pub busy: bool,
    pub gpu: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_gib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub util_pct: Option<f64>,
    /// Host memory available after local leases. Distinct from free VRAM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_headroom_bytes: Option<u64>,
    #[serde(default)]
    pub loaded_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency_observed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_age: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveScientistView {
    pub host: String,
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleView {
    pub namespace: String,
    pub id: String,
    pub state: String,
    pub queue: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AttributionGroupSummary {
    pub harness: String,
    pub model: String,
    pub runs: u64,
    pub complete: u64,
    pub attributed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AttributionHealth {
    pub total_runs: u64,
    pub attributed_runs: u64,
    pub unattributed_runs: u64,
    pub health_pct: f64,
    pub groups: Vec<AttributionGroupSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecentRunView {
    pub id: String,
    pub benchmark: String,
    pub harness: String,
    pub model: String,
    pub completion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScienceWhoReport {
    pub generated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<local::LocalView>,
    pub cloud_connected: bool,
    pub fleet_available: bool,
    pub fleet: Vec<FleetWorkerView>,
    pub online_workers: usize,
    #[serde(flatten)]
    pub queue: queue::QueueView,
    pub schedules_available: bool,
    pub schedules: Vec<ScheduleView>,
    pub scientists_source: String,
    pub scientists: Vec<LiveScientistView>,
    pub attribution: Option<AttributionHealth>,
    pub newest_runs: Vec<RecentRunView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

fn is_sentinel(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("unknown")
        || t.eq_ignore_ascii_case("unattributed")
        || t.eq_ignore_ascii_case("none")
        || t.eq_ignore_ascii_case("null")
        || t.eq_ignore_ascii_case("default")
}

fn sanitize_host(raw: &str) -> String {
    let short = raw.trim().split('.').next().unwrap_or("").trim();
    let cleaned: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    if cleaned.is_empty() {
        "local".to_string()
    } else {
        cleaned
    }
}

fn format_age_secs(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs}s"),
        120..=7199 => format!("{}m", secs / 60),
        7200..=172_799 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn format_rfc3339_age(raw: &str, now: DateTime<Utc>) -> Option<String> {
    let ts = DateTime::parse_from_rfc3339(raw.trim())
        .ok()?
        .with_timezone(&Utc);
    let diff = (now - ts).num_seconds().max(0) as u64;
    Some(format!("{} ago", format_age_secs(diff)))
}

fn is_not_found(err: &anyhow::Error) -> bool {
    crate::commands::product::http_status_error(err)
        .is_some_and(|e| matches!(e.status, 404 | 405 | 501))
        || is_science_unavailable_error(err)
}

// Schedules can continue to produce work even when no jobs are running.
// Inventory both sources without moving or restarting a recurring job.
async fn schedules(seam: &Seam) -> Result<Vec<ScheduleView>> {
    let mut rows = Vec::new();
    for ns in workflow_read_namespaces(DEFAULT_FLOW_NAMESPACE) {
        let raw = seam
            .send_json(
                Method::GET,
                &format!("/v1/workflow/namespaces/{ns}/schedules"),
                &[],
                None,
                "list GPU schedules",
            )
            .await?;
        rows.extend(parse_schedules(&raw, ns)?);
    }
    rows.sort_by_key(|s| {
        (
            s.state != "active",
            s.namespace != crate::runtime::jobs::LEGACY_GPU_NAMESPACE,
        )
    });
    Ok(rows)
}

async fn fetch_fleet_raw(seam: &Seam) -> Result<Value> {
    match seam
        .send_json(
            Method::GET,
            "/v1/fleet/workers",
            &[],
            None,
            "list fleet workers",
        )
        .await
    {
        Ok(v) => Ok(v),
        Err(e) if is_not_found(&e) => {
            send_with_fallback(
                seam,
                Method::GET,
                "/v1/compute/fleet/workers",
                &[],
                None,
                "/v1/devices",
                &[],
                None,
                "list fleet workers",
            )
            .await
        }
        Err(e) => Err(e),
    }
}

// A display label, never a model path or arbitrary argument text.
fn is_model_label(s: &str) -> bool {
    !is_sentinel(s)
        && s.len() <= 128
        && !s.starts_with(['/', '.', '-'])
        && !s.contains("..")
        && !s.contains("//")
        && !s.contains(":/")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/@+".contains(&b))
}

// Retain a useful HTTP status without printing URLs, request fields or response bodies.
fn observed<T>(source: &str, result: Result<T>, degraded: &mut Vec<String>) -> Option<T> {
    match result {
        Ok(data) => Some(data),
        Err(error) => {
            let status = crate::commands::product::http_status_error(&error)
                .map(|e| format!(" (HTTP {})", e.status))
                .unwrap_or_default();
            degraded.push(format!("{source} unavailable{status}"));
            None
        }
    }
}

pub async fn run(cfg: &mut Config, args: WhoArgs, default_json: bool) -> Result<()> {
    let limit = args.limit.max(1);
    let mut degraded = Vec::new();
    let seam = observed("Cloud", gpu::open(cfg).await, &mut degraded);
    let (fleet, jobs, schedules, live, correlate, runs) = if let Some(s) =
        seam.as_ref().filter(|s| !s.token.trim().is_empty())
    {
        let runs_q = vec![("limit".to_string(), limit.to_string())];
        let lineage = GpuLineage::default();
        let (f, j, sc, lv, co, ru) = tokio::join!(
            fetch_fleet_raw(s),
            gpu::fetch_queue_with_lineage(s, None, None, None, &lineage),
            schedules(s),
            s.send_json(
                Method::GET,
                "/v1/research/scientists/live",
                &[],
                None,
                "list live scientists"
            ),
            send_with_fallback(
                s,
                Method::GET,
                "/v1/science/correlate",
                &[],
                None,
                "/v1/research/correlate",
                &[],
                None,
                "correlate scientist attribution",
            ),
            send_with_fallback(
                s,
                Method::GET,
                "/v1/science/runs",
                &runs_q,
                None,
                "/v1/research/runs",
                &runs_q,
                None,
                "list newest science runs",
            ),
        );
        (
            observed("Fleet", f, &mut degraded),
            observed("GPU queue", j, &mut degraded).map(|(_, rows)| queue::project(rows, limit)),
            observed("Schedules", sc, &mut degraded),
            observed("Scientist declarations", lv, &mut degraded),
            observed("Attribution", co, &mut degraded),
            observed("Runs", ru, &mut degraded),
        )
    } else {
        if seam.is_some() {
            degraded.push("Cloud unavailable (sign in with Hanzo IAM)".to_string());
        }
        (None, None, None, None, None, None)
    };
    let cloud_connected = fleet.is_some()
        || jobs.is_some()
        || schedules.is_some()
        || live.is_some()
        || correlate.is_some()
        || runs.is_some();
    let now = Utc::now();
    let fleet_available = fleet.is_some();
    let fleet = fleet
        .as_ref()
        .map(|v| parse_fleet_workers(v, args.all, now))
        .unwrap_or_default();
    let online_workers = fleet.iter().filter(|w| is_online_status(&w.status)).count();
    let report = ScienceWhoReport {
        generated_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        cloud_connected,
        fleet_available,
        fleet,
        online_workers,
        queue: jobs.unwrap_or_default(),
        schedules_available: schedules.is_some(),
        schedules: schedules.unwrap_or_default(),
        scientists_source: if live.is_some() {
            "cloud"
        } else {
            "unavailable"
        }
        .to_string(),
        scientists: live
            .as_ref()
            .map(|v| parse_cloud_scientists(v, now))
            .unwrap_or_default(),
        attribution: correlate.as_ref().map(compute_attribution_health),
        newest_runs: runs
            .as_ref()
            .map(|v| parse_newest_runs(v, limit.min(10)))
            .unwrap_or_default(),
        local: if args.include_local {
            Some(local::inspect().await)
        } else {
            None
        },
        degraded,
    };

    if args.json || default_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_report(&report));
    }
    Ok(())
}
