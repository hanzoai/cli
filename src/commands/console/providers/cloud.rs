//! Unified Cloud Agents, Managed GPU Jobs, & Hanzo Factory CI Provider.
//!
//! Fetches concurrently across ALL live signed-in accounts held in the local
//! store (`Seam::open_all`, without mutating the active account) with bounded
//! per-request timeouts so slow endpoints never stall the TUI or CLI.
//!
//! Reuses `commands::factory` parsing helpers and `commands::gpu::decode_gpus`
//! directly to avoid schema duplication.

use crate::commands::console::providers::workloads::{
    hostname_local, verify_live_agent_pid, CensusSnapshot, UnifiedWorkload,
};
use crate::commands::factory;
use crate::commands::gpu::{self, Gpu};
use crate::commands::product::{enc, envelope_error, Seam};
use crate::commands::status;
use crate::commands::up::compute::{self, is_not_found, Linked, Target, TopRow};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use hanzo_client::{Method, Reply};
use hanzo_gen::sample::Sampler;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Bounded per-request timeout so slow endpoints never stall the console UI.
const CLOUD_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum age in seconds before a `/v1/gpus` telemetry timestamp is treated as stale.
const GPU_STALE_SECS: i64 = 300;

/// Aggregated GPU hardware & live utilization for a host or GPU identifier.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HostGpuInfo {
    /// Raw GPU model string from `/v1/gpus` or local hardware probe.
    pub raw_model: String,
    /// Compact display model (`GB10`, `8060S`, `M4 Max`, `M1 Max`, `RTX 4090`, or `GPU` fallback).
    pub model: String,
    /// GPU memory in GiB when reported (> 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<f64>,
    /// Live utilization percentage (0..=100) when actually measured/reported (`None` when unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub util_pct: Option<f64>,
    /// Number of GPUs represented on this host (at least 1).
    pub count: usize,
    /// Reported status (`idle`, `busy`, `offline`, `stale`, etc.).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Last freshness timestamp when reported (`updated_at`, `metrics_at`, `last_seen`, `heartbeat_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// True when the GPU row is offline, disconnected, explicitly stale, or older than `GPU_STALE_SECS`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

impl HostGpuInfo {
    /// Machine table GPU label: `model + VRAM` (e.g. `GB10 122G`, `8060S 122G`, `M4 Max 128G`, `M1 Max 64G`).
    pub fn format_machine_gpu(&self) -> String {
        if self.model.is_empty() {
            return match self.memory_gb.filter(|g| *g >= 1.0) {
                Some(gb) => format!("GPU {:.0}G", gb),
                None => String::new(),
            };
        }
        let name = if self.count > 1 {
            format!("{}× {}", self.count, self.model)
        } else {
            self.model.clone()
        };
        match self.memory_gb.filter(|g| *g >= 1.0) {
            Some(gb) => format!("{name} {:.0}G", gb),
            None => name,
        }
    }

    /// Agent table GPU label: `model + util%` when live, `~X% stale` / `stale`
    /// when stale, or `model` alone when utilization is unmeasured (never fabricates `0%`).
    pub fn format_agent_gpu(&self) -> String {
        let base = if self.model.is_empty() {
            match self.memory_gb.filter(|g| *g >= 1.0) {
                Some(gb) => format!("GPU {:.0}G", gb),
                None => String::new(),
            }
        } else if self.count > 1 {
            format!("{}× {}", self.count, self.model)
        } else {
            self.model.clone()
        };
        if base.is_empty() {
            return String::new();
        }
        match (self.util_pct, self.stale) {
            (Some(u), true) => format!("{base} ~{:.0}% stale", u.clamp(0.0, 100.0)),
            (Some(u), false) => format!("{base} {:.0}%", u.clamp(0.0, 100.0)),
            (None, true) => format!("{base} stale"),
            (None, false) => base,
        }
    }

    /// Jobs table GPU label: `model + VRAM + util%` (e.g. `GB10 122G 4%`, `8060S 122G 0%`),
    /// marking stale rows explicitly (`~4% stale`) and never fabricating `0%`.
    pub fn format_job_gpu(&self) -> String {
        let base = self.format_machine_gpu();
        if base.is_empty() {
            return String::new();
        }
        match (self.util_pct, self.stale) {
            (Some(u), true) => format!("{base} ~{:.0}% stale", u.clamp(0.0, 100.0)),
            (Some(u), false) => format!("{base} {:.0}%", u.clamp(0.0, 100.0)),
            (None, true) => format!("{base} stale"),
            (None, false) => base,
        }
    }
}

/// Fleet-wide GPU inventory & utilization summary shown in `1 Machines` and `hanzo console machines`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FleetGpuSummary {
    pub total_gpus: usize,
    pub total_vram_gb: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_util_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_util_pct: Option<f64>,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub available: bool,
}

impl FleetGpuSummary {
    pub fn format_line(&self) -> String {
        if !self.available && self.total_gpus == 0 {
            return "fleet GPU: unavailable".to_string();
        }
        if self.stale && self.total_gpus == 0 {
            return "fleet GPU: stale (last known)".to_string();
        }
        let unit = if self.total_gpus == 1 { "GPU" } else { "GPUs" };
        let vram = if self.total_vram_gb >= 1.0 {
            format!(" · {:.0}G", self.total_vram_gb)
        } else {
            String::new()
        };
        if self.stale {
            return match (self.avg_util_pct, self.max_util_pct) {
                (Some(avg), Some(max)) => format!(
                    "fleet GPU: {} {unit} · ~{avg:.0}% avg (max ~{max:.0}%){vram} · stale (last known)",
                    self.total_gpus
                ),
                _ => format!("fleet GPU: {} {unit}{vram} · stale (last known)", self.total_gpus),
            };
        }
        match (self.avg_util_pct, self.max_util_pct) {
            (Some(avg), Some(max)) => format!(
                "fleet GPU: {} {unit} · {avg:.0}% avg (max {max:.0}%){vram}",
                self.total_gpus
            ),
            _ => format!("fleet GPU: {} {unit} · — util{vram}", self.total_gpus),
        }
    }
}

/// A coding agent session (cloud `/v1/agent/sessions` / `/v1/agents/sessions` or local detected process).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentSession {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub root_session_id: String,
    pub account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor: String,
    pub agent: String,
    pub host: String,
    /// Resolved host GPU label (e.g. `M1 Max`, `GB10 4%`, `8060S 0%`, or `GB10 ~4% stale`).
    #[serde(default)]
    pub gpu: String,
    /// Live host GPU utilization percentage (0..=100) when measured/reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_util_pct: Option<f64>,
    /// True when the GPU telemetry attached to this host is stale/offline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpu_stale: bool,
    /// True when the session itself is preserved from a prior poll after a cloud fetch failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    pub status: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pr: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_event: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub started_at: String,
    pub updated_at: String,
    pub kind: String,
    pub mode: String,
    pub sandbox: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_pct: Option<f32>,
    #[serde(default)]
    pub local: bool,
    /// True once a previously detected local process has vanished from `ps`
    /// and is only retained in the ledger's done grace window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
    /// Visual hierarchy prefix computed by `order_agent_tree` (`""`, `"├─ "`, `"└─ "`).
    #[serde(skip)]
    pub tree_prefix: String,
}

impl AgentSession {
    /// Concise Antigravity-style activity column combining title, repo@branch,
    /// PR, last_event, progress, or error (with local pid/cpu when local).
    pub fn activity_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.title.trim().is_empty() {
            parts.push(self.title.trim().to_string());
        }
        if !self.repo.trim().is_empty() {
            let loc = if !self.branch.trim().is_empty() {
                format!("{}@{}", self.repo.trim(), self.branch.trim())
            } else {
                self.repo.trim().to_string()
            };
            parts.push(loc);
        } else if !self.branch.trim().is_empty() {
            parts.push(self.branch.trim().to_string());
        }
        if !self.pr.trim().is_empty() {
            parts.push(format!("pr:{}", self.pr.trim()));
        }
        if !self.progress.trim().is_empty() {
            parts.push(self.progress.trim().to_string());
        }
        if !self.last_event.trim().is_empty() {
            parts.push(self.last_event.trim().to_string());
        }
        if !self.error.trim().is_empty() {
            parts.push(format!("err: {}", self.error.trim()));
        }
        if self.local {
            if let Some(pid) = self.pid {
                parts.push(format!("pid={pid}"));
            }
            if let Some(cpu) = self.cpu_pct.filter(|c| *c >= 0.1) {
                parts.push(format!("cpu={cpu:.1}%"));
            }
        }
        if parts.is_empty() {
            "—".to_string()
        } else {
            parts.join(" · ")
        }
    }

    /// Compact relative age from `updated_at` / `started_at`, or `—` when absent.
    pub fn updated_age(&self) -> String {
        let raw = if !self.updated_at.trim().is_empty() {
            self.updated_at.trim()
        } else if !self.started_at.trim().is_empty() {
            self.started_at.trim()
        } else {
            return "—".to_string();
        };
        if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(raw) {
            let secs = chrono::Utc::now()
                .signed_duration_since(ts.with_timezone(&chrono::Utc))
                .num_seconds()
                .max(0);
            if secs < 60 {
                return format!("{secs}s");
            }
            if secs < 3600 {
                return format!("{}m", secs / 60);
            }
            if secs < 86_400 {
                return format!("{}h", secs / 3600);
            }
            return format!("{}d", secs / 86_400);
        }
        compact_ts(raw)
    }

    /// Status glyph matching Antigravity Agent View semantics.
    pub fn status_glyph(&self) -> &'static str {
        if self.gone {
            return "✓";
        }
        match self.status.trim().to_ascii_lowercase().as_str() {
            "running" | "active" => "●",
            "waiting" | "paused" | "queued" | "pending" | "starting" => "◐",
            "idle" | "suspended" => "○",
            "error" | "failed" | "timed_out" | "crashed" => "✗",
            "done" | "completed" | "succeeded" | "canceled" | "cancelled" | "stopped"
            | "exited" => "✓",
            _ => "?",
        }
    }
}

/// Source-level reachability & coverage summary for the Global Agent View.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudAgentReach {
    Ok(usize),
    Stale(usize),
    Unavailable,
}

pub(crate) fn format_agent_source_banner(
    local_host: &str,
    local_count: usize,
    cloud_reach: CloudAgentReach,
) -> String {
    let host = if local_host.trim().is_empty() {
        "local"
    } else {
        local_host.trim()
    };
    let cloud_part = match cloud_reach {
        CloudAgentReach::Ok(n) => format!("cloud: ok({n})"),
        CloudAgentReach::Stale(n) => format!("cloud: stale({n})"),
        CloudAgentReach::Unavailable => "cloud: unavailable".to_string(),
    };
    format!(
        "local({host}): {local_count} · {cloud_part} · remote hosts require cloud/peer session sync"
    )
}

/// A managed GPU job from `/v1/gpus/runs` (fallback `/v1/gpus/queue`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GpuRun {
    pub id: String,
    pub status: String,
    /// Resolved GPU hardware/utilization label (e.g. `GB10 122G 4%`, `8060S 122G 0%`).
    pub gpu: String,
    /// Raw GPU identifier from the API (e.g. `dev_5dcb6150...` or `dgx:0`).
    pub gpu_id: String,
    /// Friendly hostname (e.g. `dgx`, `evo`, `isis`, `ra`) used to join onto `1 Machines`.
    pub host: String,
    /// Live GPU utilization percentage (0..=100) when reported by `/v1/gpus`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_util_pct: Option<f64>,
    /// True when the GPU telemetry attached to this job's host is stale/offline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpu_stale: bool,
    /// True when this job is preserved from a prior poll after `/v1/gpus/runs` failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    pub attempt: u32,
    pub zoo_family: String,
    pub study_id: String,
    pub run_type: String,
    pub created_at: String,
    pub account: String,
}

impl GpuRun {
    pub fn short_name(&self) -> String {
        let mut parts = Vec::new();
        if !self.zoo_family.is_empty() {
            parts.push(self.zoo_family.as_str());
        }
        if !self.study_id.is_empty() {
            parts.push(self.study_id.as_str());
        } else if !self.run_type.is_empty() {
            parts.push(self.run_type.as_str());
        }
        if parts.is_empty() {
            self.id.clone()
        } else {
            format!("{} ({})", parts.join("/"), short_id(&self.id))
        }
    }

    pub fn is_finished(&self) -> bool {
        let st = self.status.trim().to_ascii_lowercase();
        matches!(
            st.as_str(),
            "completed" | "succeeded" | "canceled" | "cancelled" | "stopped" | "exited"
        )
    }

    pub fn is_unhealthy(&self) -> bool {
        let st = self.status.trim().to_ascii_lowercase();
        matches!(st.as_str(), "error" | "failed" | "timed_out" | "crashed")
    }

    /// Converts an active (non-finished) GPU run into a `TopRow` for the global
    /// `workloads` panel on Screen 1. Preserves `stale` so a polling failure
    /// never erases an active job or turns it into `completed`.
    pub fn to_top_row(&self) -> Option<TopRow> {
        if self.is_finished() {
            return None;
        }
        Some(TopRow {
            name: self.short_name(),
            kind: "job".to_string(),
            host: self.host.clone(),
            gpu: if self.gpu.is_empty() {
                "—".to_string()
            } else {
                self.gpu.clone()
            },
            status: self.status.clone(),
            account: self.account.clone(),
            stale: self.stale,
            cpu: 0.0,
            mem: 0.0,
            bad: self.is_unhealthy(),
        })
    }
}

/// One Hanzo Factory CI workflow run (`GET /v1/ci/runs`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FactoryRun {
    pub id: i64,
    pub org: String,
    pub repo: String,
    pub workflow: String,
    pub branch: String,
    pub sha: String,
    pub status: String,
    pub conclusion: String,
    pub verdict: String,
    pub title: String,
    pub actor: String,
    pub url: String,
    pub started_at: String,
    pub ended_at: String,
}

impl FactoryRun {
    pub fn repo_slug(&self) -> String {
        format!("{}/{}", self.org, self.repo)
    }

    /// Returns up to 7 Unicode scalar values of the commit SHA without slicing
    /// mid-codepoint on non-ASCII inputs.
    pub fn short_sha(&self) -> &str {
        let end = self
            .sha
            .char_indices()
            .nth(7)
            .map(|(idx, _)| idx)
            .unwrap_or(self.sha.len());
        &self.sha[..end]
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            self.verdict.as_str(),
            "failure" | "timed_out" | "error" | "action_required"
        )
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.verdict.as_str(),
            "in_progress" | "running" | "queued" | "waiting" | "pending"
        )
    }
}

/// One Hanzo Factory runner pool (`GET /v1/git/runners`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RunnerPool {
    pub pool: String,
    pub runners: i64,
    pub online: i64,
    pub busy: i64,
    pub queued: i64,
    pub dead: bool,
}

/// Live Hanzo Factory CI snapshot (runs + runner pools + staleness metadata).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FactorySnapshot {
    pub runs: Vec<FactoryRun>,
    pub pools: Vec<RunnerPool>,
    pub queued: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runners_fault: Option<String>,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Combined live cloud snapshot consumed by the Console TUI & CLI subcommands.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CloudSnapshot {
    pub agents: Vec<AgentSession>,
    /// True when at least one `/v1/agent/sessions` (or `/v1/agents/sessions`) read succeeded.
    #[serde(default)]
    pub agents_ok: bool,
    pub gpu_runs: Vec<GpuRun>,
    /// True when at least one `/v1/gpus/runs` (or fallback `/v1/gpus/queue`) read succeeded.
    #[serde(default)]
    pub gpu_runs_ok: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpus: Vec<Gpu>,
    /// True when at least one `/v1/gpus` read succeeded in this snapshot.
    #[serde(default)]
    pub gpus_ok: bool,
    /// True when at least one cloud endpoint (`agents`, `gpu_runs`, `gpus`, or `factory`) succeeded.
    #[serde(default)]
    pub cloud_ok: bool,
    pub factory: FactorySnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Unified row displayed in the `9 Agents` view: either a coding agent
/// (local detected process or cloud session) or a managed GPU job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "row_kind", rename_all = "snake_case")]
pub enum AgentRow {
    Agent(AgentSession),
    GpuRun(GpuRun),
}

impl AgentRow {
    pub fn short_name(&self) -> String {
        match self {
            Self::Agent(s) => {
                if !s.title.trim().is_empty() {
                    format!("{} · {}", s.agent, s.title.trim())
                } else if !s.id.is_empty() {
                    format!("{} ({})", s.agent, s.id)
                } else {
                    s.agent.clone()
                }
            }
            Self::GpuRun(r) => {
                let mut parts = Vec::new();
                if !r.zoo_family.is_empty() {
                    parts.push(r.zoo_family.as_str());
                }
                if !r.study_id.is_empty() {
                    parts.push(r.study_id.as_str());
                } else if !r.run_type.is_empty() {
                    parts.push(r.run_type.as_str());
                }
                if parts.is_empty() {
                    r.id.clone()
                } else {
                    format!("{} ({})", parts.join("/"), short_id(&r.id))
                }
            }
        }
    }

    pub fn id_for_copy(&self) -> String {
        match self {
            Self::Agent(s) => {
                if !s.id.is_empty() {
                    s.id.clone()
                } else if let Some(pid) = s.pid {
                    pid.to_string()
                } else {
                    s.agent.clone()
                }
            }
            Self::GpuRun(r) => r.id.clone(),
        }
    }

    pub fn host_display(&self) -> &str {
        match self {
            Self::Agent(s) => s.host.as_str(),
            Self::GpuRun(r) => r.host.as_str(),
        }
    }

    pub fn account_display(&self) -> &str {
        match self {
            Self::Agent(s) => s.account.as_str(),
            Self::GpuRun(r) => r.account.as_str(),
        }
    }

    pub fn status_display(&self) -> &str {
        match self {
            Self::Agent(s) => s.status.as_str(),
            Self::GpuRun(r) => r.status.as_str(),
        }
    }

    pub fn detail_summary(&self) -> String {
        match self {
            Self::Agent(s) => {
                if s.local {
                    let pid = s.pid.map(|p| format!("pid={p}")).unwrap_or_default();
                    let cpu = s
                        .cpu_pct
                        .map(|c| format!("cpu={c:.1}%"))
                        .unwrap_or_default();
                    [pid, cpu, s.title.clone()]
                        .into_iter()
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    let ts = if !s.updated_at.is_empty() {
                        &s.updated_at
                    } else {
                        &s.started_at
                    };
                    let mut parts = Vec::new();
                    if !ts.is_empty() {
                        parts.push(compact_ts(ts));
                    }
                    if !s.mode.is_empty() {
                        parts.push(s.mode.clone());
                    }
                    if !s.sandbox.is_empty() {
                        parts.push(s.sandbox.clone());
                    }
                    if !s.title.is_empty() {
                        parts.push(s.title.clone());
                    }
                    parts.join(" · ")
                }
            }
            Self::GpuRun(r) => {
                let mut parts = Vec::new();
                if !r.created_at.is_empty() {
                    parts.push(compact_ts(&r.created_at));
                }
                if r.attempt > 0 {
                    parts.push(format!("att#{}", r.attempt));
                }
                if !r.run_type.is_empty() {
                    parts.push(r.run_type.clone());
                }
                if !r.study_id.is_empty() {
                    parts.push(r.study_id.clone());
                }
                parts.join(" · ")
            }
        }
    }

    pub fn is_active(&self) -> bool {
        let st = self.status_display().trim().to_ascii_lowercase();
        matches!(
            st.as_str(),
            "running" | "active" | "queued" | "pending" | "starting" | "in_progress"
        )
    }

    pub fn is_unhealthy(&self) -> bool {
        let st = self.status_display().trim().to_ascii_lowercase();
        matches!(st.as_str(), "error" | "failed" | "timed_out" | "crashed")
    }

    pub fn is_finished(&self) -> bool {
        let st = self.status_display().trim().to_ascii_lowercase();
        matches!(
            st.as_str(),
            "completed" | "succeeded" | "canceled" | "cancelled" | "stopped" | "exited"
        )
    }

    pub fn is_cancellable(&self) -> bool {
        match self {
            Self::Agent(s) if s.local => !s.gone && s.pid.is_some_and(|p| p > 1),
            Self::Agent(s) => {
                let st = s.status.trim().to_ascii_lowercase();
                !s.id.is_empty()
                    && matches!(
                        st.as_str(),
                        "running" | "active" | "queued" | "pending" | "idle" | "suspended"
                    )
            }
            Self::GpuRun(r) => {
                let st = r.status.trim().to_ascii_lowercase();
                !r.id.is_empty()
                    && matches!(st.as_str(), "running" | "queued" | "pending" | "starting")
            }
        }
    }

    /// Marks a vanished row (retained in the ledger grace window) as gone so
    /// stale local PIDs are never offered or accepted for cancellation.
    pub fn mark_gone(&mut self) {
        if let Self::Agent(s) = self {
            if s.local {
                s.gone = true;
            }
        }
    }

    /// Converts an active managed GPU run into a `TopRow` for the `1 Machines`
    /// board's global `workloads` pane. Coding agents (`AgentSession`) are
    /// strictly separated into `9 Agents` and never mixed into `workloads`.
    #[cfg(test)]
    pub fn to_cloud_top_row(&self) -> Option<TopRow> {
        match self {
            Self::Agent(_) => None,
            Self::GpuRun(r) => r.to_top_row(),
        }
    }
}

/// Multi-account machine fleet summary for `hanzo console machines [--json]`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MachinesSummary {
    pub linked: Vec<Linked>,
    pub targets: Vec<Target>,
    pub gpus: Vec<Gpu>,
    pub fleet_gpu: FleetGpuSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

fn compact_ts(ts: &str) -> String {
    ts.get(..16).unwrap_or(ts).replace('T', " ")
}

/// Extracts string from the first matching JSON pointer or key.
fn first_str(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let got = if k.starts_with('/') {
            v.pointer(k)
        } else {
            v.get(*k)
        };
        if let Some(s) = got.and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// Infers a clean coding agent label (`agy`, `claude`, `codex`, `cursor`,
/// `gemini`, `opencode`, `hanzo`) from explicit metadata or title/backend.
pub(crate) fn infer_agent_name(explicit: &str, title: &str, backend: &str) -> String {
    let clean = explicit.trim();
    if !clean.is_empty() {
        return clean.to_string();
    }
    let hay = format!("{} {}", backend, title).to_ascii_lowercase();
    for (needle, label) in [
        ("antigravity", "antigravity"),
        ("agy", "agy"),
        ("claude", "claude"),
        ("codex", "codex"),
        ("cursor", "cursor"),
        ("gemini", "gemini"),
        ("opencode", "opencode"),
    ] {
        if hay.contains(needle) {
            return label.to_string();
        }
    }
    if !backend.trim().is_empty() {
        return backend.trim().to_string();
    }
    "hanzo".to_string()
}

/// Converts local coding agent rows from `CensusSnapshot.agents` into
/// `AgentSession` entries so local coding agents (`agy`, `claude`, `codex`,
/// `cursor-agent`, `hanzo dev`, etc.) appear alongside cloud agent sessions.
pub(crate) fn local_agents_from_census(census: &CensusSnapshot) -> Vec<AgentSession> {
    census
        .agents
        .iter()
        .map(local_agent_from_workload)
        .collect()
}

fn local_agent_from_workload(w: &UnifiedWorkload) -> AgentSession {
    let id = match w.pid {
        Some(pid) => format!("local:{}:{pid}", w.name),
        None => format!("local:{}", w.name),
    };
    AgentSession {
        id,
        parent_session_id: String::new(),
        root_session_id: String::new(),
        account: "local".to_string(),
        actor: String::new(),
        agent: w.name.clone(),
        host: w.host.clone(),
        gpu: String::new(),
        gpu_util_pct: None,
        gpu_stale: false,
        stale: false,
        status: w.status.clone(),
        title: w.detail.clone(),
        repo: String::new(),
        branch: String::new(),
        pr: String::new(),
        last_event: String::new(),
        progress: String::new(),
        error: String::new(),
        started_at: String::new(),
        updated_at: String::new(),
        kind: "local".to_string(),
        mode: "process".to_string(),
        sandbox: String::new(),
        pid: w.pid,
        cpu_pct: Some(w.cpu_pct),
        mem_pct: Some(w.mem_pct),
        local: true,
        gone: false,
        tree_prefix: String::new(),
    }
}

/// Sends a bounded GET request and parses the JSON body or returns an error string.
async fn get_json(seam: &Seam, path: &str, query: &[String]) -> Result<Value, String> {
    let call = seam.send(Method::GET, path, query, None);
    let reply = match tokio::time::timeout(CLOUD_TIMEOUT, call).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return Err(format!("{e:#}")),
        Err(_) => return Err(format!("timed out after {}s", CLOUD_TIMEOUT.as_secs())),
    };
    if !(200..300).contains(&reply.status) {
        return Err(status::reason(reply.status, &reply.body));
    }
    if let Some(msg) = envelope_error(&reply.body) {
        return Err(msg);
    }
    Ok(reply.body)
}

/// Sends a bounded GET to `primary_path` and falls back to `fallback_path` on 404,
/// with independent per-attempt timeout and 404 route caching per origin.
async fn get_json_with_fallback(
    seam: &Seam,
    primary_path: &str,
    fallback_path: Option<&str>,
    query: &[String],
) -> Result<Value, String> {
    let origin = seam.origin_key();
    if let Some(fb) = fallback_path {
        if compute::is_route_not_found_cached(&origin, primary_path) {
            return get_json(seam, fb, query).await;
        }
    }
    match get_json(seam, primary_path, query).await {
        Ok(v) => Ok(v),
        Err(e) if is_not_found(&e) => {
            if let Some(fb) = fallback_path {
                compute::remember_route_not_found(&origin, primary_path);
                get_json(seam, fb, query).await
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    }
}

fn extract_array<'a>(body: &'a Value, keys: &[&str]) -> Vec<&'a Value> {
    let payload = body.get("data").unwrap_or(body);
    for k in keys {
        if let Some(arr) = payload.get(*k).and_then(Value::as_array) {
            return arr.iter().collect();
        }
        if let Some(arr) = body.get(*k).and_then(Value::as_array) {
            return arr.iter().collect();
        }
    }
    if let Some(arr) = payload.as_array() {
        return arr.iter().collect();
    }
    if let Some(arr) = body.as_array() {
        return arr.iter().collect();
    }
    Vec::new()
}

pub(crate) fn parse_agent_sessions(body: &Value, account: &str) -> Vec<AgentSession> {
    extract_array(body, &["sessions", "items", "runs"])
        .into_iter()
        .filter_map(|v| {
            let id = first_str(v, &["id", "sessionId", "session_id"]);
            if id.is_empty() {
                return None;
            }
            let title = first_str(v, &["title", "name", "summary"]);
            let explicit = first_str(v, &["agent", "tool", "harness", "agentRef", "agent_ref"]);
            let backend = first_str(v, &["backend", "provider", "runtime"]);
            let agent = infer_agent_name(&explicit, &title, &backend);
            let host = first_str(
                v,
                &[
                    "host",
                    "targetHost",
                    "target_host",
                    "machine",
                    "deviceName",
                    "device_name",
                    "target",
                    "node",
                ],
            );
            let raw_status = first_str(v, &["status", "state"]);
            let status = normalize_agent_status(&raw_status);
            let org = first_str(v, &["org", "orgId", "org_id"]);
            let acct = if !account.is_empty() {
                account.to_string()
            } else {
                org
            };
            Some(AgentSession {
                id,
                parent_session_id: first_str(v, &["parentSessionId", "parent_session_id"]),
                root_session_id: first_str(v, &["rootSessionId", "root_session_id"]),
                account: acct,
                actor: first_str(v, &["actor", "user", "author"]),
                agent,
                host,
                gpu: String::new(),
                gpu_util_pct: None,
                gpu_stale: false,
                stale: false,
                status,
                title,
                repo: first_str(v, &["repo", "repository"]),
                branch: first_str(v, &["branch", "headBranch", "gitBranch", "git_branch"]),
                pr: first_str(v, &["pr", "pullRequest", "pull_request"]),
                last_event: first_str(v, &["lastEvent", "last_event", "event"]),
                progress: first_str(v, &["progress", "phase", "step"]),
                error: first_str(v, &["error", "lastError", "last_error"]),
                started_at: first_str(v, &["startedAt", "started_at", "createdAt", "created_at"]),
                updated_at: first_str(v, &["updatedAt", "updated_at"]),
                kind: first_str(v, &["kind", "type"]),
                mode: first_str(v, &["mode"]),
                sandbox: first_str(v, &["sandbox", "sandboxId", "sandbox_id"]),
                pid: None,
                cpu_pct: None,
                mem_pct: None,
                local: false,
                gone: false,
                tree_prefix: String::new(),
            })
        })
        .collect()
}

fn normalize_agent_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => "unknown".to_string(),
        "active" | "in_progress" | "running" => "running".to_string(),
        "waiting" | "queued" | "pending" | "starting" => "waiting".to_string(),
        "paused" | "suspended" => "paused".to_string(),
        "idle" => "idle".to_string(),
        "completed" | "succeeded" | "done" | "stopped" | "exited" | "canceled" | "cancelled" => {
            "done".to_string()
        }
        "error" | "failed" | "timed_out" | "crashed" => "error".to_string(),
        "stale" => "stale".to_string(),
        other => other.to_string(),
    }
}

fn agent_status_rank(status: &str) -> u8 {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" | "active" => 0,
        "waiting" | "queued" | "pending" | "starting" => 1,
        "paused" | "suspended" => 2,
        "idle" => 3,
        "error" | "failed" | "timed_out" => 4,
        "stale" | "unknown" => 5,
        _ => 6,
    }
}

/// Orders agent sessions into an Antigravity-style parent-child hierarchy,
/// grouping child subagents under their `parent_session_id` with compact tree
/// connectors (`├─ ` / `└─ `), active before inactive, fresher `updated_at` first.
pub(crate) fn order_agent_tree(rows: Vec<AgentSession>) -> Vec<AgentSession> {
    let sorted = dedup_sort_agents(rows);
    let ids: HashSet<String> = sorted.iter().map(|s| s.id.clone()).collect();
    let mut children_by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, s) in sorted.iter().enumerate() {
        if !s.parent_session_id.is_empty()
            && s.parent_session_id != s.id
            && ids.contains(&s.parent_session_id)
        {
            children_by_parent
                .entry(s.parent_session_id.clone())
                .or_default()
                .push(i);
        } else {
            roots.push(i);
        }
    }
    let mut visited = vec![false; sorted.len()];
    let mut out = Vec::with_capacity(sorted.len());

    fn walk(
        idx: usize,
        indent: &str,
        connector: &str,
        sorted: &[AgentSession],
        children_by_parent: &HashMap<String, Vec<usize>>,
        visited: &mut [bool],
        out: &mut Vec<AgentSession>,
    ) {
        if visited[idx] {
            return;
        }
        visited[idx] = true;
        let mut item = sorted[idx].clone();
        item.tree_prefix = format!("{indent}{connector}");
        out.push(item);
        if let Some(kids) = children_by_parent.get(&sorted[idx].id) {
            let next_indent = if connector.is_empty() {
                indent.to_string()
            } else if connector == "├─ " {
                format!("{indent}│  ")
            } else {
                format!("{indent}   ")
            };
            for (pos, &kid_idx) in kids.iter().enumerate() {
                let is_last = pos + 1 == kids.len();
                let conn = if is_last { "└─ " } else { "├─ " };
                walk(
                    kid_idx,
                    &next_indent,
                    conn,
                    sorted,
                    children_by_parent,
                    visited,
                    out,
                );
            }
        }
    }

    for r in roots {
        walk(r, "", "", &sorted, &children_by_parent, &mut visited, &mut out);
    }
    // Emit any remaining cyclic entries cleanly so no row is ever dropped.
    for i in 0..sorted.len() {
        if !visited[i] {
            walk(i, "", "", &sorted, &children_by_parent, &mut visited, &mut out);
        }
    }
    out
}

pub(crate) fn dedup_sort_agents(rows: Vec<AgentSession>) -> Vec<AgentSession> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<AgentSession> = Vec::new();
    for s in rows {
        if let Some(&pos) = seen.get(&s.id) {
            let prev = &out[pos];
            let prev_key = (
                agent_status_rank(&prev.status),
                std::cmp::Reverse(if prev.updated_at.is_empty() {
                    prev.started_at.as_str()
                } else {
                    prev.updated_at.as_str()
                }),
            );
            let next_key = (
                agent_status_rank(&s.status),
                std::cmp::Reverse(if s.updated_at.is_empty() {
                    s.started_at.as_str()
                } else {
                    s.updated_at.as_str()
                }),
            );
            if next_key < prev_key {
                out[pos] = s;
            }
        } else {
            seen.insert(s.id.clone(), out.len());
            out.push(s);
        }
    }
    out.sort_by(|a, b| {
        let ts_a = if a.updated_at.is_empty() {
            a.started_at.as_str()
        } else {
            a.updated_at.as_str()
        };
        let ts_b = if b.updated_at.is_empty() {
            b.started_at.as_str()
        } else {
            b.updated_at.as_str()
        };
        agent_status_rank(&a.status)
            .cmp(&agent_status_rank(&b.status))
            .then_with(|| ts_b.cmp(ts_a))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Returns true if `s` looks like a standard 36-char hyphenated UUID or 32-char
/// hex UUID (e.g. IAM user/worker IDs such as `2d4d67ab-30f1-474e-b81f-f60461852259`).
fn is_uuid_like(s: &str) -> bool {
    let t = s.trim();
    if t.len() == 36 {
        let b = t.as_bytes();
        return b[8] == b'-'
            && b[13] == b'-'
            && b[18] == b'-'
            && b[23] == b'-'
            && t.chars()
                .enumerate()
                .all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit());
    }
    t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit())
}

/// Builds a map from GPU id / device id / id-prefix-before-`:` -> friendly
/// hostname from `/v1/gpus`.
pub(crate) fn build_gpu_host_map(gpus: &[Gpu]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for g in gpus {
        let id = g.id.trim();
        let device_id = g.device_id.trim();
        let id_prefix = id.split_once(':').map(|(h, _)| h.trim()).unwrap_or("");
        let friendly = if !g.device_name.trim().is_empty() && !is_uuid_like(&g.device_name) {
            g.device_name.trim().to_string()
        } else if !id_prefix.is_empty() {
            id_prefix.to_string()
        } else if !device_id.is_empty() {
            device_id.to_string()
        } else {
            continue;
        };
        if !id.is_empty() {
            map.insert(id.to_string(), friendly.clone());
        }
        if !id_prefix.is_empty() {
            map.insert(id_prefix.to_string(), friendly.clone());
        }
        if !device_id.is_empty() {
            map.insert(device_id.to_string(), friendly);
        }
    }
    map
}

/// Resiliently supplements the GPU host map directly from raw `/v1/gpus` JSON
/// so friendly hostnames still resolve even if a live entry has duplicate serde
/// aliases or nested `device.name`.
fn extend_gpu_host_map_from_json(body: &Value, map: &mut HashMap<String, String>) {
    for v in extract_array(body, &["gpus", "items"]) {
        let id = first_str(v, &["id", "gpu_id", "gpuId"]);
        let device_id = first_str(
            v,
            &["device_id", "deviceId", "machine_id", "machine", "/device/id"],
        );
        let id_prefix = id.split_once(':').map(|(h, _)| h.trim()).unwrap_or("");
        let raw_friendly = first_str(
            v,
            &["hostname", "device_name", "deviceName", "/device/name", "host"],
        );
        let friendly = if !raw_friendly.is_empty() && !is_uuid_like(&raw_friendly) {
            raw_friendly
        } else if !id_prefix.is_empty() {
            id_prefix.to_string()
        } else if !device_id.is_empty() {
            device_id.clone()
        } else {
            continue;
        };
        if !id.is_empty() {
            map.entry(id.clone()).or_insert_with(|| friendly.clone());
        }
        if !id_prefix.is_empty() {
            map.entry(id_prefix.to_string())
                .or_insert_with(|| friendly.clone());
        }
        if !device_id.is_empty() {
            map.entry(device_id).or_insert(friendly);
        }
    }
}

/// Shortens verbose GPU model strings into crisp table labels:
/// `"NVIDIA GB10"` -> `"GB10"`, `"AMD Radeon 8060S Graphics"` -> `"8060S"`,
/// `"Apple M4 Max"` -> `"M4 Max"`, `"NVIDIA GeForce RTX 4090"` -> `"RTX 4090"`.
/// Uses char-boundary-safe slicing so trademark/Unicode symbols (`®`, `™`) never panic.
pub(crate) fn compact_gpu_model(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return String::new();
    }
    for prefix in [
        "nvidia geforce ",
        "nvidia tesla ",
        "nvidia ",
        "amd radeon ",
        "amd ",
        "radeon ",
        "apple ",
        "intel ",
    ] {
        if s.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        {
            if let Some(rest) = s.get(prefix.len()..) {
                s = rest.trim().to_string();
            }
        }
    }
    for suffix in [
        " graphics",
        " strix halo",
        " ada generation",
        " laptop gpu",
        " gpu",
    ] {
        if let Some(start) = s.len().checked_sub(suffix.len()) {
            if s.get(start..)
                .is_some_and(|t| t.eq_ignore_ascii_case(suffix))
            {
                if let Some(head) = s.get(..start) {
                    s = head.trim().to_string();
                }
            }
        }
    }
    s
}

/// Normalizes a hostname or machine label to its lowercase short name
/// (`"dgx.hanzo.zt"` -> `"dgx"`, `"Ra.local"` -> `"ra"`).
pub(crate) fn normalize_host_key(raw: &str) -> String {
    raw.trim()
        .split(':')
        .next()
        .unwrap_or("")
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Returns true when a `/v1/gpus` row status or freshness timestamp indicates
/// offline/stale telemetry (older than `GPU_STALE_SECS`).
pub(crate) fn is_gpu_telemetry_stale(status: &str, updated_at: Option<&str>) -> bool {
    let st = status.trim().to_ascii_lowercase();
    if matches!(
        st.as_str(),
        "offline" | "disconnected" | "stale" | "unavailable" | "dead"
    ) {
        return true;
    }
    if let Some(ts) = updated_at.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(ts) {
            let age = chrono::Utc::now()
                .signed_duration_since(parsed.with_timezone(&chrono::Utc))
                .num_seconds();
            if age > GPU_STALE_SECS {
                return true;
            }
        }
    }
    false
}

/// Extracts `HostGpuInfo` from a local `hanzo_gen::context::Machine` sample.
/// Only reports `util_pct` when a real GPU sensor/telemetry value was actually
/// measured (`gpu_util > 0.0`, or temp/power/VRAM usage was sampled) — never
/// fabricates `0%` on unmeasured local GPUs!
pub(crate) fn local_gpu_info_from_machine(
    m: &hanzo_gen::context::Machine,
) -> Option<HostGpuInfo> {
    let first = m.spec.gpus.first()?;
    let raw_model = if !first.model.trim().is_empty() {
        first.model.trim().to_string()
    } else if !first.vendor.trim().is_empty() {
        first.vendor.trim().to_string()
    } else {
        String::new()
    };
    let model = compact_gpu_model(&raw_model);
    let mem_bytes = if first.memory > 0 {
        first.memory
    } else {
        m.spec.memory
    };
    let memory_gb = (mem_bytes > 0).then(|| mem_bytes as f64 / (1u64 << 30) as f64);
    let util_measured = m.metrics.gpu_util.is_finite()
        && (m.metrics.gpu_util > 0.0
            || m.metrics.gpu_temp.is_some()
            || m.metrics.gpu_power.is_some()
            || m.metrics.gpu_mem_used.is_some());
    let util_pct = util_measured.then(|| (m.metrics.gpu_util * 100.0).clamp(0.0, 100.0));
    if model.is_empty() && memory_gb.is_none() && util_pct.is_none() {
        return None;
    }
    Some(HostGpuInfo {
        raw_model: if raw_model.is_empty() {
            "GPU".to_string()
        } else {
            raw_model
        },
        model: if model.is_empty() {
            "GPU".to_string()
        } else {
            model
        },
        memory_gb,
        util_pct,
        count: m.spec.gpus.len().max(1),
        status: "online".to_string(),
        updated_at: None,
        stale: false,
    })
}

/// Returns true when `model` names a specific GPU chip/model (`M1 Max`, `GB10`,
/// `8060S`) rather than empty or the generic `"GPU"` fallback.
pub(crate) fn is_specific_gpu_model(model: &str) -> bool {
    let t = model.trim();
    !t.is_empty() && !t.eq_ignore_ascii_case("gpu")
}

/// Merges two `HostGpuInfo` readings (e.g. local probe + `/v1/gpus`) using
/// specificity precedence: a specific hardware model (`M1 Max`, `GB10`, `8060S`)
/// ALWAYS beats generic `"GPU"` or empty; known VRAM is preserved from whichever
/// source has it; fresh measured utilization outranks stale/missing utilization.
pub(crate) fn merge_host_gpu_info(
    preferred: Option<HostGpuInfo>,
    supplement: Option<HostGpuInfo>,
) -> Option<HostGpuInfo> {
    match (preferred, supplement) {
        (None, None) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (Some(a), Some(b)) => {
            let (raw_model, model) = if is_specific_gpu_model(&a.model) {
                (a.raw_model, a.model)
            } else if is_specific_gpu_model(&b.model) {
                (b.raw_model, b.model)
            } else if !a.model.trim().is_empty() {
                (a.raw_model, a.model)
            } else {
                (b.raw_model, b.model)
            };
            let memory_gb = a.memory_gb.or(b.memory_gb);
            let (util_pct, stale) = match (a.util_pct, a.stale, b.util_pct, b.stale) {
                (Some(u), false, _, _) => (Some(u), false),
                (_, _, Some(u), false) => (Some(u), false),
                (Some(u), true, _, _) => (Some(u), true),
                (_, _, Some(u), true) => (Some(u), true),
                (None, sa, None, sb) => (None, sa && sb),
            };
            Some(HostGpuInfo {
                raw_model,
                model,
                memory_gb,
                util_pct,
                count: a.count.max(b.count).max(1),
                status: if !a.status.is_empty() { a.status } else { b.status },
                updated_at: a.updated_at.or(b.updated_at),
                stale,
            })
        }
    }
}

/// Probes the local host's GPU hardware and utilization asynchronously via `Sampler`.
pub(crate) async fn probe_local_gpu_info() -> Option<HostGpuInfo> {
    let mut sampler = Sampler::new();
    let machine = tokio::time::timeout(Duration::from_secs(3), sampler.machine())
        .await
        .ok()?;
    local_gpu_info_from_machine(&machine)
}

/// Collision-safe GPU attribution index.
///
/// Tracks exact GPU/device identities (`id`, `id` prefix before `:`, `device_id`)
/// separately from normalized short hostnames (`by_host`), and refuses hostname
/// fallback whenever (a) the caller already has an explicit `device_id`/`gpu_id`
/// that is absent from `/v1/gpus` (never steals another device's GPU!), OR (b)
/// multiple live/online distinct devices share the same hostname (`ambiguous_hosts`).
/// Offline/stale duplicate records under a hostname do not suppress a single
/// unambiguous live device sharing that hostname.
#[derive(Debug, Clone, Default)]
pub(crate) struct GpuInfoIndex {
    by_id: HashMap<String, HostGpuInfo>,
    by_host: HashMap<String, HostGpuInfo>,
    host_devices: HashMap<String, HashMap<String, HostGpuInfo>>,
    ambiguous_hosts: HashSet<String>,
}

/// Merges two `HostGpuInfo` readings for the SAME `device_key` without ever
/// clobbering an aggregated multi-GPU `count`, a specific model, VRAM, or max util%.
fn merge_same_device_info(existing: &mut HostGpuInfo, incoming: &HostGpuInfo) {
    existing.count = existing.count.max(incoming.count);
    if !is_specific_gpu_model(&existing.model) && is_specific_gpu_model(&incoming.model) {
        existing.model = incoming.model.clone();
        existing.raw_model = incoming.raw_model.clone();
    }
    if existing.memory_gb.is_none() {
        existing.memory_gb = incoming.memory_gb;
    }
    match (existing.util_pct, incoming.util_pct) {
        (None, Some(b)) => existing.util_pct = Some(b),
        (Some(_), Some(b)) if existing.stale && !incoming.stale => existing.util_pct = Some(b),
        (Some(a), Some(b)) if !(!existing.stale && incoming.stale) => {
            existing.util_pct = Some(a.max(b));
        }
        _ => {}
    }
    if existing.updated_at.is_none() {
        existing.updated_at = incoming.updated_at.clone();
    }
    if existing.status.is_empty() || existing.status == "unknown" {
        existing.status = incoming.status.clone();
    }
    existing.stale = existing.stale && incoming.stale;
}

impl GpuInfoIndex {
    /// Recomputes `by_host` and `ambiguous_hosts` for `host_key` from `host_devices`.
    /// - 1 device total -> unambiguous (`by_host[host_key] = device`).
    /// - >1 devices total: if exactly 1 device is live (`!stale`), that single live
    ///   device wins (so an offline/stale duplicate never suppresses a live host).
    ///   Otherwise (0 live or >1 live), marks `host_key` strictly ambiguous.
    fn recompute_host(&mut self, host_key: &str) {
        let Some(devs) = self.host_devices.get(host_key) else {
            self.ambiguous_hosts.remove(host_key);
            self.by_host.remove(host_key);
            return;
        };
        if devs.is_empty() {
            self.ambiguous_hosts.remove(host_key);
            self.by_host.remove(host_key);
        } else if devs.len() == 1 {
            if let Some(only) = devs.values().next() {
                self.ambiguous_hosts.remove(host_key);
                self.by_host.insert(host_key.to_string(), only.clone());
            }
        } else {
            let live: Vec<&HostGpuInfo> = devs.values().filter(|d| !d.stale).collect();
            if live.len() == 1 {
                self.ambiguous_hosts.remove(host_key);
                self.by_host.insert(host_key.to_string(), live[0].clone());
            } else {
                self.ambiguous_hosts.insert(host_key.to_string());
                self.by_host.remove(host_key);
            }
        }
    }

    /// Registers one GPU row under its exact device identity (`device_key`, `id`,
    /// `id_prefix`, `device_id`) and optional normalized hostname (`host_key`).
    /// Never merges two distinct `device_key`s under a shared hostname, and never
    /// clobbers an already-aggregated multi-GPU `count` / max-util entry for the
    /// same `device_key`!
    fn register_device(
        &mut self,
        device_key: &str,
        exact_ids: &[&str],
        host_key: &str,
        info: HostGpuInfo,
    ) {
        if info.model.is_empty() && info.memory_gb.is_none() && info.util_pct.is_none() {
            return;
        }
        for raw_id in exact_ids {
            let trimmed = raw_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.by_id
                .entry(trimmed.to_string())
                .and_modify(|existing| merge_same_device_info(existing, &info))
                .or_insert_with(|| info.clone());
        }
        if !host_key.is_empty() {
            let devs = self
                .host_devices
                .entry(host_key.to_string())
                .or_default();
            devs.entry(device_key.to_string())
                .and_modify(|existing| merge_same_device_info(existing, &info))
                .or_insert(info);
            self.recompute_host(host_key);
        }
    }

    /// Merges another `GpuInfoIndex` into `self`, preserving multi-GPU aggregation
    /// and ambiguity detection across accounts/sources.
    pub(crate) fn merge_from(&mut self, other: GpuInfoIndex) {
        for (k, v) in other.by_id {
            self.by_id
                .entry(k)
                .and_modify(|existing| merge_same_device_info(existing, &v))
                .or_insert(v);
        }
        let mut touched_hosts = Vec::new();
        for (h, devs) in other.host_devices {
            let entry = self.host_devices.entry(h.clone()).or_default();
            for (dev_key, info) in devs {
                entry
                    .entry(dev_key)
                    .and_modify(|existing| merge_same_device_info(existing, &info))
                    .or_insert(info);
            }
            touched_hosts.push(h);
        }
        for h in touched_hosts {
            self.recompute_host(&h);
        }
    }

    /// Resolves GPU info with strict identity isolation:
    /// 1. Checks `explicit_ids` (`gpu_id`, `device_id`, `id_prefix`) first.
    /// 2. If ANY explicit device/GPU ID was provided and NONE matched `by_id`,
    ///    returns `None` (NEVER falls back to hostname and steals a peer's GPU!).
    /// 3. Falls back to `hostnames` ONLY when no explicit ID was provided AND
    ///    the normalized hostname maps to exactly one device (`!ambiguous_hosts`).
    pub(crate) fn lookup(
        &self,
        explicit_ids: &[&str],
        hostnames: &[&str],
    ) -> Option<&HostGpuInfo> {
        let mut had_explicit_id = false;
        for raw in explicit_ids {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            had_explicit_id = true;
            if let Some(hit) = self.by_id.get(trimmed) {
                return Some(hit);
            }
            if let Some((prefix, _)) = trimmed.split_once(':') {
                let p = prefix.trim();
                if !p.is_empty() {
                    if let Some(hit) = self.by_id.get(p) {
                        return Some(hit);
                    }
                }
            }
        }
        if had_explicit_id {
            return None;
        }
        for raw in hostnames {
            let norm = normalize_host_key(raw);
            if norm.is_empty() || self.ambiguous_hosts.contains(&norm) {
                continue;
            }
            if let Some(hit) = self.by_host.get(&norm) {
                return Some(hit);
            }
        }
        None
    }
}

/// Returns true if `id` is a real cloud device/GPU identifier (not empty and
/// not a synthetic local prefix like `mesh:...` or `k3s:...`).
pub(crate) fn is_explicit_device_id(id: &str) -> bool {
    let t = id.trim();
    !t.is_empty() && !t.starts_with("mesh:") && !t.starts_with("k3s:")
}

/// Builds a collision-safe `GpuInfoIndex` from decoded `/v1/gpus`, aggregating
/// multi-GPU cards strictly within the SAME `device_id` and refusing hostname
/// fallback whenever two distinct devices share a hostname.
pub(crate) fn build_gpu_info_index(gpus: &[Gpu]) -> GpuInfoIndex {
    // Group per distinct device_key ONLY (never merging distinct device_ids!).
    let mut per_device: HashMap<String, (HostGpuInfo, Vec<String>, String)> = HashMap::new();
    let mut index = GpuInfoIndex::default();
    for g in gpus {
        let raw_model = g.name.trim().to_string();
        let compact = compact_gpu_model(&raw_model);
        let memory_gb = g.effective_memory_gb();
        let util_pct = g
            .utilization_pct
            .filter(|u| u.is_finite())
            .map(|u| u.clamp(0.0, 100.0));
        let status = g.effective_status().to_string();
        let updated_at = (!g.last_seen.trim().is_empty()).then(|| g.last_seen.trim().to_string());
        if compact.is_empty()
            && memory_gb.is_none()
            && util_pct.is_none()
            && status == "unknown"
        {
            continue;
        }
        let stale = is_gpu_telemetry_stale(&status, updated_at.as_deref());
        let model = if compact.is_empty() {
            "GPU".to_string()
        } else {
            compact
        };
        let info = HostGpuInfo {
            raw_model: if raw_model.is_empty() {
                model.clone()
            } else {
                raw_model
            },
            model,
            memory_gb,
            util_pct,
            count: 1,
            status,
            updated_at,
            stale,
        };
        let id = g.id.trim().to_string();
        let id_prefix = id
            .split_once(':')
            .map(|(h, _)| h.trim().to_string())
            .unwrap_or_default();
        let device_id = g.device_id.trim().to_string();
        let host_key = if !g.device_name.trim().is_empty() && !is_uuid_like(&g.device_name) {
            normalize_host_key(&g.device_name)
        } else {
            String::new()
        };
        // Exact per-GPU ID maps directly to that single GPU card.
        if !id.is_empty() {
            index.by_id.insert(id.clone(), info.clone());
        }
        let device_key = if !device_id.is_empty() {
            device_id.clone()
        } else if !id_prefix.is_empty() {
            id_prefix.clone()
        } else if !id.is_empty() {
            id.clone()
        } else if !host_key.is_empty() {
            format!("host:{host_key}")
        } else {
            continue;
        };
        let mut id_aliases = Vec::new();
        for alias in [&id_prefix, &device_id] {
            if !alias.is_empty() {
                id_aliases.push(alias.clone());
            }
        }
        per_device
            .entry(device_key)
            .and_modify(|(agg, aliases, hkey)| {
                agg.count += 1;
                if !is_specific_gpu_model(&agg.model) && is_specific_gpu_model(&info.model) {
                    agg.model = info.model.clone();
                    agg.raw_model = info.raw_model.clone();
                }
                if agg.memory_gb.is_none() {
                    agg.memory_gb = info.memory_gb;
                }
                if let Some(u) = info.util_pct {
                    agg.util_pct = Some(agg.util_pct.map_or(u, |prev| prev.max(u)));
                }
                agg.stale = agg.stale && info.stale;
                aliases.extend(id_aliases.iter().cloned());
                if hkey.is_empty() && !host_key.is_empty() {
                    *hkey = host_key.clone();
                }
            })
            .or_insert((info, id_aliases, host_key));
    }
    for (dev_key, (agg, aliases, host_key)) in per_device {
        let refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
        index.register_device(&dev_key, &refs, &host_key, agg);
    }
    index
}

/// Supplements `GpuInfoIndex` directly from raw `/v1/gpus` JSON with full field
/// aliases, aggregating multi-GPU cards per `device_key` so already-aggregated
/// multi-GPU `count` / max-util entries in `by_host` are never clobbered by
/// single-card rows, while preserving collision safety and empty-model rows.
pub(crate) fn extend_gpu_info_index_from_json(body: &Value, index: &mut GpuInfoIndex) {
    let mut per_device: HashMap<String, (HostGpuInfo, Vec<String>, String)> = HashMap::new();
    for v in extract_array(body, &["gpus", "items"]) {
        let raw_model = first_str(
            v,
            &["name", "model", "gpu_model", "gpu_name", "chip", "product"],
        );
        let compact = compact_gpu_model(&raw_model);
        let memory_gb = v
            .get("memory_gb")
            .or_else(|| v.get("vram_gb"))
            .and_then(Value::as_f64)
            .filter(|g| g.is_finite() && *g > 0.0)
            .or_else(|| {
                v.get("memory_mb")
                    .or_else(|| v.get("vram_mb"))
                    .and_then(Value::as_f64)
                    .filter(|m| m.is_finite() && *m > 0.0)
                    .map(|m| m / 1024.0)
            })
            .or_else(|| {
                v.get("memory_bytes")
                    .and_then(Value::as_f64)
                    .filter(|b| b.is_finite() && *b > 0.0)
                    .map(|b| b / (1u64 << 30) as f64)
            });
        // Percentage fields (`*_pct`, `utilization`, `gpu_utilization`) stay in 0..=100
        // (preserving 0.5% accurately); only `gpu_util` in (0, 1] is scaled as a fraction.
        let util_pct = v
            .get("utilization_pct")
            .or_else(|| v.get("util_pct"))
            .or_else(|| v.get("gpu_util_pct"))
            .or_else(|| v.get("utilization"))
            .or_else(|| v.get("gpu_utilization"))
            .and_then(Value::as_f64)
            .filter(|u| u.is_finite())
            .map(|u| u.clamp(0.0, 100.0))
            .or_else(|| {
                v.get("gpu_util")
                    .and_then(Value::as_f64)
                    .filter(|u| u.is_finite())
                    .map(|u| {
                        let scaled = if u > 0.0 && u <= 1.0 { u * 100.0 } else { u };
                        scaled.clamp(0.0, 100.0)
                    })
            });
        let status = first_str(v, &["status", "state"]);
        let updated_at = {
            let ts = first_str(v, &["updated_at", "metrics_at", "last_seen", "heartbeat_at"]);
            (!ts.is_empty()).then_some(ts)
        };
        if compact.is_empty() && memory_gb.is_none() && util_pct.is_none() && status.is_empty() {
            continue;
        }
        let stale = is_gpu_telemetry_stale(&status, updated_at.as_deref());
        let model = if compact.is_empty() {
            "GPU".to_string()
        } else {
            compact
        };
        let id = first_str(v, &["id", "gpu_id", "gpuId"]);
        let id_prefix = id
            .split_once(':')
            .map(|(h, _)| h.trim().to_string())
            .unwrap_or_default();
        let device_id = first_str(
            v,
            &["device_id", "deviceId", "machine_id", "machine", "/device/id"],
        );
        let raw_host = first_str(
            v,
            &["hostname", "device_name", "deviceName", "/device/name", "host"],
        );
        let host_key = if !raw_host.is_empty() && !is_uuid_like(&raw_host) {
            normalize_host_key(&raw_host)
        } else {
            String::new()
        };
        let device_key = if !device_id.is_empty() {
            device_id.clone()
        } else if !id_prefix.is_empty() {
            id_prefix.clone()
        } else if !id.is_empty() {
            id.clone()
        } else if !host_key.is_empty() {
            format!("host:{host_key}")
        } else {
            continue;
        };
        let info = HostGpuInfo {
            raw_model: if raw_model.is_empty() {
                model.clone()
            } else {
                raw_model
            },
            model,
            memory_gb,
            util_pct,
            count: 1,
            status,
            updated_at,
            stale,
        };
        // Exact per-GPU ID maps directly to that single card without clobbering richer fields.
        if !id.is_empty() {
            index
                .by_id
                .entry(id.clone())
                .and_modify(|existing| merge_same_device_info(existing, &info))
                .or_insert_with(|| info.clone());
        }
        let mut id_aliases = Vec::new();
        for alias in [&id_prefix, &device_id] {
            if !alias.is_empty() {
                id_aliases.push(alias.clone());
            }
        }
        per_device
            .entry(device_key)
            .and_modify(|(agg, aliases, hkey)| {
                agg.count += 1;
                if !is_specific_gpu_model(&agg.model) && is_specific_gpu_model(&info.model) {
                    agg.model = info.model.clone();
                    agg.raw_model = info.raw_model.clone();
                }
                if agg.memory_gb.is_none() {
                    agg.memory_gb = info.memory_gb;
                }
                if let Some(u) = info.util_pct {
                    agg.util_pct = Some(agg.util_pct.map_or(u, |prev| prev.max(u)));
                }
                agg.stale = agg.stale && info.stale;
                aliases.extend(id_aliases.iter().cloned());
                if hkey.is_empty() && !host_key.is_empty() {
                    *hkey = host_key.clone();
                }
            })
            .or_insert((info, id_aliases, host_key));
    }
    for (dev_key, (agg, aliases, host_key)) in per_device {
        let refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
        index.register_device(&dev_key, &refs, &host_key, agg);
    }
}

/// Computes a fleet-wide GPU usage summary across all known GPUs (cloud `/v1/gpus`
/// plus optional local host GPU probe).
pub(crate) fn summarize_fleet_gpus(
    gpus: &[Gpu],
    local_host: Option<&str>,
    local_gpu: Option<&HostGpuInfo>,
    gpus_ok: bool,
) -> FleetGpuSummary {
    let mut total_gpus = 0usize;
    let mut total_vram_gb = 0.0f64;
    let mut utils: Vec<f64> = Vec::new();
    let mut seen_hosts: HashSet<String> = HashSet::new();
    let mut any_live = false;
    let mut any_stale = false;

    for g in gpus {
        let host_key = if !g.device_name.trim().is_empty() && !is_uuid_like(&g.device_name) {
            normalize_host_key(&g.device_name)
        } else if !g.device_id.trim().is_empty() {
            normalize_host_key(&g.device_id)
        } else {
            normalize_host_key(&g.id)
        };
        if !host_key.is_empty() {
            seen_hosts.insert(host_key);
        }
        total_gpus += 1;
        if let Some(gb) = g.effective_memory_gb() {
            total_vram_gb += gb;
        }
        let updated_at = (!g.last_seen.trim().is_empty()).then(|| g.last_seen.trim());
        let stale = !gpus_ok || is_gpu_telemetry_stale(g.effective_status(), updated_at);
        if stale {
            any_stale = true;
        } else {
            any_live = true;
        }
        if let Some(u) = g.utilization_pct.filter(|u| u.is_finite()) {
            utils.push(u.clamp(0.0, 100.0));
        }
    }

    if let Some(lg) = local_gpu {
        let lk = local_host.map(normalize_host_key).unwrap_or_default();
        if lk.is_empty() || !seen_hosts.contains(&lk) {
            total_gpus += lg.count.max(1);
            if let Some(gb) = lg.memory_gb {
                total_vram_gb += gb * lg.count.max(1) as f64;
            }
            if let Some(u) = lg.util_pct {
                utils.push(u.clamp(0.0, 100.0));
            }
            any_live = true;
        }
    }

    if total_gpus == 0 {
        return FleetGpuSummary {
            available: false,
            stale: false,
            ..Default::default()
        };
    }

    let (avg_util_pct, max_util_pct) = if utils.is_empty() {
        (None, None)
    } else {
        let sum: f64 = utils.iter().sum();
        let max = utils.iter().copied().fold(0.0f64, f64::max);
        (Some(sum / utils.len() as f64), Some(max))
    };

    FleetGpuSummary {
        total_gpus,
        total_vram_gb,
        avg_util_pct,
        max_util_pct,
        stale: !any_live && any_stale,
        available: true,
    }
}

/// Populates `gpu` (`M1 Max`, `GB10 4%`, `8060S 0%`, `GB10 ~4% stale`),
/// `gpu_util_pct`, and `gpu_stale` on every local or cloud `AgentSession` from
/// the collision-safe `/v1/gpus` index plus the local machine GPU probe.
/// When `gpus_stale` is true (last `/v1/gpus` poll failed), non-local GPU
/// attributions are marked explicitly `stale` so cached readings are never
/// mistaken for live utilization.
pub(crate) fn enrich_agent_sessions_with_gpus(
    sessions: &mut [AgentSession],
    gpu_info: &GpuInfoIndex,
    local_host: Option<&str>,
    local_gpu: Option<&HostGpuInfo>,
    gpus_stale: bool,
) {
    let local_key = local_host.map(normalize_host_key).unwrap_or_default();
    for s in sessions.iter_mut() {
        let host_key = normalize_host_key(&s.host);
        let is_local_host = s.local
            || host_key == "this machine"
            || (!local_key.is_empty() && host_key == local_key);
        let cloud_hit = gpu_info.lookup(&[], &[&s.host]).cloned();
        let matched = if is_local_host {
            merge_host_gpu_info(local_gpu.cloned(), cloud_hit)
        } else {
            cloud_hit
        };
        if let Some(mut info) = matched {
            if !is_local_host && gpus_stale {
                info.stale = true;
            }
            s.gpu = info.format_agent_gpu();
            s.gpu_util_pct = info.util_pct;
            s.gpu_stale = info.stale;
        } else if !is_local_host && gpus_stale && !s.gpu.is_empty() {
            s.gpu_stale = true;
        }
    }
}

/// Returns true when `/v1/gpus` (`gpu_info`) attributes a physical GPU to `t`.
pub(crate) fn target_has_cloud_gpu(gpu_info: &GpuInfoIndex, t: &Target) -> bool {
    let explicit: Vec<&str> = t
        .device_id
        .as_deref()
        .filter(|id| is_explicit_device_id(id))
        .into_iter()
        .collect();
    gpu_info.lookup(&explicit, &[&t.host, &t.label]).is_some()
}

/// Returns true when `/v1/gpus` (`gpu_info`) attributes a physical GPU to `l`.
pub(crate) fn linked_has_cloud_gpu(gpu_info: &GpuInfoIndex, l: &Linked) -> bool {
    let explicit: Vec<&str> = is_explicit_device_id(&l.id)
        .then_some(l.id.as_str())
        .into_iter()
        .collect();
    gpu_info.lookup(&explicit, &[&l.name]).is_some()
}

/// Converts GPU-less bot/agent fleet targets & linked bot VMs (such as
/// `grok-bot-vm-420529443` / `tgt_a20501202b3d665cb9d44f0e3d00614b`) into
/// `AgentSession` entries for `9 Agents` while preserving their exact stable IDs
/// and underlying VM/host in the `MACHINE` (`host`) column.
///
/// Deduplicates across `targets` and `linked` by both ID (`t.id`, `t.device_id`)
/// and normalized hostname (`host`/`label`), and NEVER classifies any host with
/// a physical GPU (inline or in `cloud_gpus`) as a GPU-less bot.
pub(crate) fn bot_agents_from_fleet(
    linked: &[Linked],
    targets: &[Target],
    cloud_gpus: &[Gpu],
) -> Vec<AgentSession> {
    let gpu_info = build_gpu_info_index(cloud_gpus);
    let mut out = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_hosts: HashSet<String> = HashSet::new();
    for t in targets
        .iter()
        .filter(|t| compute::is_bot_target(t) && !target_has_cloud_gpu(&gpu_info, t))
    {
        let id = if !t.id.trim().is_empty() {
            t.id.trim().to_string()
        } else if !t.host.trim().is_empty() {
            format!("bot:{}", t.host.trim())
        } else {
            continue;
        };
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        if let Some(dev_id) = t.device_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            seen_ids.insert(dev_id.to_string());
        }
        let raw_name = if !t.label.trim().is_empty() {
            t.label.as_str()
        } else {
            t.host.as_str()
        };
        let host = if !t.host.trim().is_empty() {
            t.host.trim().to_string()
        } else {
            t.label.trim().to_string()
        };
        let hk = normalize_host_key(&host);
        if !hk.is_empty() {
            seen_hosts.insert(hk);
        }
        let lk = normalize_host_key(&t.label);
        if !lk.is_empty() {
            seen_hosts.insert(lk);
        }
        let status = match t.status.trim().to_ascii_lowercase().as_str() {
            "online" | "running" | "active" => "running".to_string(),
            "idle" => "idle".to_string(),
            "offline" | "stopped" => "offline".to_string(),
            "" => "unknown".to_string(),
            other => other.to_string(),
        };
        out.push(AgentSession {
            id,
            agent: compute::bot_display_name(raw_name),
            account: t.account.clone().unwrap_or_default(),
            status,
            host,
            mode: if t.kind.trim().is_empty() {
                "bot".to_string()
            } else {
                t.kind.trim().to_string()
            },
            updated_at: t.metrics_at.clone().unwrap_or_default(),
            local: false,
            ..Default::default()
        });
    }
    for l in linked
        .iter()
        .filter(|l| compute::is_bot_linked(l) && !linked_has_cloud_gpu(&gpu_info, l))
    {
        let id = if !l.id.trim().is_empty() {
            l.id.trim().to_string()
        } else if !l.name.trim().is_empty() {
            format!("bot:{}", l.name.trim())
        } else {
            continue;
        };
        let hk = normalize_host_key(&l.name);
        if seen_ids.contains(&id) || (!hk.is_empty() && seen_hosts.contains(&hk)) {
            continue;
        }
        seen_ids.insert(id.clone());
        if !hk.is_empty() {
            seen_hosts.insert(hk);
        }
        let raw_name = l
            .agent
            .as_deref()
            .filter(|a| !a.trim().is_empty())
            .unwrap_or(l.name.as_str());
        let status = match l.state.trim().to_ascii_lowercase().as_str() {
            "online" | "running" | "active" => "running".to_string(),
            "idle" => "idle".to_string(),
            "offline" | "stopped" => "offline".to_string(),
            "" => "unknown".to_string(),
            other => other.to_string(),
        };
        out.push(AgentSession {
            id,
            agent: compute::bot_display_name(raw_name),
            account: l.account.clone().unwrap_or_default(),
            status,
            host: l.name.trim().to_string(),
            mode: if l.kind.trim().is_empty() {
                "bot".to_string()
            } else {
                l.kind.trim().to_string()
            },
            updated_at: l.last_seen.clone().unwrap_or_default(),
            local: false,
            ..Default::default()
        });
    }
    out
}

/// Merges `/v1/gpus` hardware + utilization (`model + VRAM`, `util%`, `gpu_stale`)
/// onto every machine row in `linked` and `targets` with strict identity
/// isolation (exact `device_id` first; never falls back to hostname when an
/// explicit `device_id` misses, and never uses ambiguous hostnames!), and
/// appends any GPU-only fleet hosts reported by `/v1/gpus` not yet in `linked`.
pub(crate) fn merge_gpus_into_machines(
    linked: &mut Vec<Linked>,
    targets: &mut [Target],
    gpus: &[Gpu],
    local_host: Option<&str>,
    local_gpu: Option<&HostGpuInfo>,
) {
    let info_index = build_gpu_info_index(gpus);
    let local_key = local_host.map(normalize_host_key).unwrap_or_default();
    let mut matched_hosts: HashSet<String> = HashSet::new();
    let mut matched_ids: HashSet<String> = HashSet::new();
    for m in linked.iter_mut() {
        if !m.id.trim().is_empty() {
            matched_ids.insert(m.id.trim().to_string());
        }
        let hk = normalize_host_key(&m.name);
        if !hk.is_empty() {
            matched_hosts.insert(hk.clone());
        }
        let explicit: Vec<&str> = is_explicit_device_id(&m.id)
            .then_some(m.id.as_str())
            .into_iter()
            .collect();
        let cloud_hit = info_index.lookup(&explicit, &[&m.name]).cloned();
        let is_local = !local_key.is_empty() && hk == local_key;
        let resolved = if is_local {
            merge_host_gpu_info(local_gpu.cloned(), cloud_hit)
        } else {
            cloud_hit
        };
        if let Some(info) = resolved {
            let formatted = info.format_machine_gpu();
            if !formatted.is_empty() {
                m.gpu_model = Some(formatted);
            }
            if info.util_pct.is_some() {
                m.gpu_util_pct = info.util_pct;
            }
            m.gpu_stale = info.stale || !m.state.eq_ignore_ascii_case("online");
        }
    }
    // Surface GPU-only fleet hosts from `/v1/gpus` not yet present in `/v1/machines`.
    for g in gpus {
        let dev_id = g.device_id.trim();
        let id_prefix = g.id.split_once(':').map(|(p, _)| p.trim()).unwrap_or(g.id.trim());
        let host_label = if !g.device_name.trim().is_empty() && !is_uuid_like(&g.device_name) {
            g.device_name.trim()
        } else if !dev_id.is_empty() {
            dev_id
        } else {
            id_prefix
        };
        if host_label.is_empty() {
            continue;
        }
        let hk = normalize_host_key(host_label);
        if (!dev_id.is_empty() && matched_ids.contains(dev_id))
            || (!id_prefix.is_empty() && matched_ids.contains(id_prefix))
            || (dev_id.is_empty() && !hk.is_empty() && matched_hosts.contains(&hk))
        {
            continue;
        }
        if !dev_id.is_empty() {
            matched_ids.insert(dev_id.to_string());
        }
        if !hk.is_empty() {
            matched_hosts.insert(hk);
        }
        let info = info_index.lookup(&[&g.id, dev_id], &[host_label]);
        let stale = info.map(|i| i.stale).unwrap_or_else(|| {
            let ts = (!g.last_seen.trim().is_empty()).then(|| g.last_seen.trim());
            is_gpu_telemetry_stale(g.effective_status(), ts)
        });
        linked.push(Linked {
            id: if !dev_id.is_empty() {
                dev_id.to_string()
            } else {
                id_prefix.to_string()
            },
            name: host_label.to_string(),
            kind: "gpu".to_string(),
            state: if stale { "offline" } else { "online" }.to_string(),
            os: String::new(),
            arch: String::new(),
            gpu_model: info
                .map(HostGpuInfo::format_machine_gpu)
                .filter(|s| !s.is_empty()),
            gpu_util_pct: info.and_then(|i| i.util_pct),
            gpu_stale: stale,
            last_seen: (!g.last_seen.trim().is_empty()).then(|| g.last_seen.trim().to_string()),
            agent: None,
            origin: Some("gpu".into()),
            account: None,
        });
    }
    for t in targets.iter_mut() {
        let explicit: Vec<&str> = t
            .device_id
            .as_deref()
            .filter(|id| is_explicit_device_id(id))
            .into_iter()
            .collect();
        if let Some(info) = info_index.lookup(&explicit, &[&t.host, &t.label]) {
            if t.spec.gpus.is_empty() {
                t.spec.gpus.push(hanzo_gen::context::Gpu {
                    vendor: String::new(),
                    model: info.raw_model.clone(),
                    memory: (info.memory_gb.unwrap_or(0.0) * (1u64 << 30) as f64) as i64,
                });
            }
            if t.metrics_at.is_none() {
                if let Some(u) = info.util_pct {
                    t.metrics.gpu_util = u / 100.0;
                }
            }
        }
    }
}

fn lookup_gpu_host(key: &str, map: &HashMap<String, String>) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hit) = map.get(trimmed) {
        return Some(hit.clone());
    }
    if let Some((prefix, _)) = trimmed.split_once(':') {
        let p = prefix.trim();
        if !p.is_empty() {
            if let Some(hit) = map.get(p) {
                return Some(hit.clone());
            }
        }
    }
    None
}

fn resolve_gpu_host(
    raw_gpu: &str,
    raw_device: &str,
    raw_host: &str,
    raw_worker: &str,
    map: &HashMap<String, String>,
) -> (String, String) {
    let resolved = lookup_gpu_host(raw_gpu, map)
        .or_else(|| lookup_gpu_host(raw_device, map))
        .or_else(|| lookup_gpu_host(raw_worker, map))
        .or_else(|| {
            let h = raw_host.trim();
            if !h.is_empty() && !is_uuid_like(h) {
                Some(h.to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            let g = raw_gpu.trim();
            if let Some((h, _)) = g.split_once(':') {
                if !h.trim().is_empty() {
                    return Some(h.trim().to_string());
                }
            }
            if !g.is_empty() {
                Some(g.to_string())
            } else if !raw_device.trim().is_empty() {
                Some(raw_device.trim().to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            let w = raw_worker.trim();
            if !w.is_empty() && !is_uuid_like(w) {
                Some(w.to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let host = resolved
        .split(':')
        .next()
        .unwrap_or(&resolved)
        .trim()
        .to_string();
    (resolved, host)
}

pub(crate) fn parse_gpu_runs_with_info(
    body: &Value,
    gpu_map: &HashMap<String, String>,
    gpu_info: &GpuInfoIndex,
    account: &str,
) -> Vec<GpuRun> {
    extract_array(body, &["runs", "jobs", "queue", "items"])
        .into_iter()
        .filter_map(|v| {
            let id = first_str(v, &["id", "run_id", "runId", "job_id", "jobId", "activityId"]);
            if id.is_empty() {
                return None;
            }
            let status = {
                let s = first_str(v, &["status", "state"]);
                if s.is_empty() {
                    "unknown".to_string()
                } else {
                    s
                }
            };
            let gpu_id = first_str(v, &["gpu", "gpu_id", "gpuId"]);
            let device = first_str(
                v,
                &[
                    "device",
                    "device_id",
                    "deviceId",
                    "machine",
                    "machine_id",
                    "/device/id",
                ],
            );
            let explicit_host = first_str(
                v,
                &[
                    "hostname",
                    "host",
                    "device_name",
                    "deviceName",
                    "/device/name",
                    "worker_node",
                    "workerNode",
                ],
            );
            let worker = first_str(v, &["worker"]);
            let (_resolved, host) =
                resolve_gpu_host(&gpu_id, &device, &explicit_host, &worker, gpu_map);
            let hw = gpu_info.lookup(&[&gpu_id, &device], &[&host]);
            let gpu = hw.map(HostGpuInfo::format_job_gpu).unwrap_or_default();
            let gpu_util_pct = hw.and_then(|h| h.util_pct);
            let gpu_stale = hw.is_some_and(|h| h.stale);
            let attempt = v
                .get("attempt")
                .or_else(|| v.get("attempt_number"))
                .or_else(|| v.get("attempts"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let zoo_family = first_str(
                v,
                &[
                    "zoo_family",
                    "zooFamily",
                    "/input/zoo_family",
                    "/metadata/zoo_family",
                ],
            );
            let study_id = first_str(
                v,
                &[
                    "study_id",
                    "studyId",
                    "/input/study_id",
                    "/metadata/study_id",
                ],
            );
            let run_type = first_str(v, &["type", "activity_type", "job_type"]);
            let created_at = first_str(
                v,
                &[
                    "created_at",
                    "createdAt",
                    "queued_at",
                    "submitted_at",
                    "started_at",
                    "startedAt",
                ],
            );
            let acct = if !account.is_empty() {
                account.to_string()
            } else {
                first_str(v, &["org", "org_id", "account"])
            };
            Some(GpuRun {
                id,
                status,
                gpu,
                gpu_id,
                host,
                gpu_util_pct,
                gpu_stale,
                stale: false,
                attempt,
                zoo_family,
                study_id,
                run_type,
                created_at,
                account: acct,
            })
        })
        .collect()
}

fn gpu_status_rank(status: &str) -> u8 {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" | "active" => 0,
        "queued" | "pending" | "starting" => 1,
        "failed" | "error" => 2,
        _ => 3,
    }
}

pub(crate) fn dedup_sort_gpu_runs(rows: Vec<GpuRun>) -> Vec<GpuRun> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<GpuRun> = Vec::new();
    for r in rows {
        if let Some(&pos) = seen.get(&r.id) {
            let prev = &out[pos];
            if (gpu_status_rank(&r.status), std::cmp::Reverse(r.created_at.as_str()))
                < (
                    gpu_status_rank(&prev.status),
                    std::cmp::Reverse(prev.created_at.as_str()),
                )
            {
                out[pos] = r;
            }
        } else {
            seen.insert(r.id.clone(), out.len());
            out.push(r);
        }
    }
    out.sort_by(|a, b| {
        gpu_status_rank(&a.status)
            .cmp(&gpu_status_rank(&b.status))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Strictly validates a browser-openable HTTP(S) URL: rejects whitespace,
/// control characters, non-HTTP(S) schemes, empty-authority `https:///...`,
/// or missing hosts. Preserves the validated input string without altering it.
pub(crate) fn validated_http_url(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let after_scheme = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))?;
    if after_scheme.is_empty() || after_scheme.starts_with('/') {
        return None;
    }
    let parsed = reqwest::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return None;
    }
    Some(raw.to_string())
}

pub(crate) fn parse_factory_runs(body: &Value) -> Result<Vec<FactoryRun>, String> {
    let list = factory::rows(body)?;
    let arr = list.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut out = Vec::with_capacity(arr.len());
    for r in arr {
        let id = r.get("id").and_then(Value::as_i64).unwrap_or(0);
        let org = first_str(r, &["org", "owner"]);
        let repo = first_str(r, &["repo", "repository"]);
        let workflow = first_str(r, &["workflow", "workflowName", "name"]);
        let branch = first_str(r, &["branch", "headBranch", "ref"]);
        let sha = first_str(r, &["sha", "headSha", "commit"]);
        let status = first_str(r, &["status"]);
        let conclusion = first_str(r, &["conclusion"]);
        let verdict = factory::verdict_of(r).to_string();
        let title = first_str(r, &["title", "displayTitle", "message"]);
        let actor = first_str(r, &["actor", "author", "triggerUser"]);
        let started_at = first_str(r, &["startedAt", "started_at", "createdAt", "created_at"]);
        let ended_at = first_str(r, &["endedAt", "ended_at", "completedAt", "completed_at"]);
        let explicit_url = first_str(r, &["url", "htmlUrl", "html_url"]);
        let url = validated_http_url(&explicit_url)
            .or_else(|| {
                if !org.is_empty() && !repo.is_empty() && id > 0 {
                    let candidate = format!(
                        "https://git.zt/{}/{}/actions/runs/{id}",
                        enc(&org),
                        enc(&repo)
                    );
                    validated_http_url(&candidate)
                } else {
                    None
                }
            })
            .unwrap_or_default();
        out.push(FactoryRun {
            id,
            org,
            repo,
            workflow,
            branch,
            sha,
            status,
            conclusion,
            verdict,
            title,
            actor,
            url,
            started_at,
            ended_at,
        });
    }
    Ok(dedup_sort_factory_runs(out))
}

fn factory_verdict_rank(verdict: &str) -> u8 {
    match verdict {
        "in_progress" | "running" | "queued" | "waiting" | "pending" => 0,
        "failure" | "timed_out" | "error" => 1,
        _ => 2,
    }
}

pub(crate) fn dedup_sort_factory_runs(rows: Vec<FactoryRun>) -> Vec<FactoryRun> {
    let mut seen: HashSet<(String, String, i64)> = HashSet::new();
    let mut out = Vec::new();
    for r in rows {
        if seen.insert((r.org.clone(), r.repo.clone(), r.id)) {
            out.push(r);
        }
    }
    out.sort_by(|a, b| {
        factory_verdict_rank(&a.verdict)
            .cmp(&factory_verdict_rank(&b.verdict))
            .then_with(|| b.id.cmp(&a.id))
            .then_with(|| b.started_at.cmp(&a.started_at))
    });
    out
}

pub(crate) fn parse_runner_pools(body: &Value) -> Result<(Vec<RunnerPool>, i64, Option<String>), String> {
    let v = factory::pools(body)?;
    let fault = v
        .get("fault")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut pools = Vec::new();
    let mut queued = 0i64;
    if let Some(arr) = v.get("pools").and_then(Value::as_array) {
        for p in arr {
            let q = p.get("queued").and_then(Value::as_i64).unwrap_or(0);
            queued += q;
            pools.push(RunnerPool {
                pool: p
                    .get("pool")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                runners: p.get("runners").and_then(Value::as_i64).unwrap_or(0),
                online: p.get("online").and_then(Value::as_i64).unwrap_or(0),
                busy: p.get("busy").and_then(Value::as_i64).unwrap_or(0),
                queued: q,
                dead: p.get("dead").and_then(Value::as_bool).unwrap_or(false),
            });
        }
    }
    Ok((pools, queued, fault))
}

/// Concurrent multi-account fetch of coding agent sessions.
/// Reads canonical `/v1/agent/sessions` with fallback to `/v1/agents/sessions`
/// (and per-origin 404 caching). Returns `(sessions, any_ok, errors)`.
pub(crate) async fn fetch_agents_from_seams(
    seams: &[(String, Seam)],
) -> (Vec<AgentSession>, bool, Vec<String>) {
    let mut set = tokio::task::JoinSet::new();
    let query = vec!["limit=25".to_string()];
    for (idx, (account, seam)) in seams.iter().enumerate() {
        let acct = account.clone();
        let q = query.clone();
        let seam_clone = clone_seam_for_read(seam);
        set.spawn(async move {
            let res = get_json_with_fallback(
                &seam_clone,
                "/v1/agent/sessions",
                Some("/v1/agents/sessions"),
                &q,
            )
            .await
            .map(|v| parse_agent_sessions(&v, &acct));
            (idx, acct, res)
        });
    }
    let mut all = Vec::new();
    let mut any_ok = false;
    let mut errs = Vec::new();
    while let Some(Ok((idx, acct, res))) = set.join_next().await {
        match res {
            Ok(rows) => {
                any_ok = true;
                all.extend(rows);
            }
            Err(e) if idx == 0 => errs.push(format!("agents({acct}): {e}")),
            Err(_) => {}
        }
    }
    (order_agent_tree(all), any_ok, errs)
}

/// Concurrent multi-account fetch of managed GPU jobs + GPU inventory host map.
/// Returns `(runs, gpus, gpus_ok, runs_ok, errors)`.
pub(crate) async fn fetch_gpu_runs_from_seams(
    seams: &[(String, Seam)],
) -> (Vec<GpuRun>, Vec<Gpu>, bool, bool, Vec<String>) {
    let mut set = tokio::task::JoinSet::new();
    let runs_query = vec!["limit=50".to_string()];
    for (idx, (account, seam)) in seams.iter().enumerate() {
        let acct = account.clone();
        let q = runs_query.clone();
        let s1 = clone_seam_for_read(seam);
        let s2 = clone_seam_for_read(seam);
        set.spawn(async move {
            let (gpus_res, runs_res) = tokio::join!(
                get_json(&s1, "/v1/gpus", &[]),
                get_json_with_fallback(&s2, "/v1/gpus/runs", Some("/v1/gpus/queue"), &q),
            );
            (idx, acct, gpus_res.ok(), runs_res)
        });
    }
    let mut raw_runs = Vec::new();
    let mut all_gpus = Vec::new();
    let mut seen_gpus = HashSet::new();
    let mut host_map = HashMap::new();
    let mut gpu_info = GpuInfoIndex::default();
    let mut gpus_ok = false;
    while let Some(Ok((idx, acct, gpus_val, runs_res))) = set.join_next().await {
        if let Some(v) = gpus_val {
            gpus_ok = true;
            if let Ok(decoded) = gpu::decode_gpus(&v) {
                for (k, val) in build_gpu_host_map(&decoded) {
                    host_map.entry(k).or_insert(val);
                }
                gpu_info.merge_from(build_gpu_info_index(&decoded));
                for g in decoded {
                    if seen_gpus.insert(g.id.clone()) {
                        all_gpus.push(g);
                    }
                }
            }
            extend_gpu_host_map_from_json(&v, &mut host_map);
            extend_gpu_info_index_from_json(&v, &mut gpu_info);
        }
        raw_runs.push((idx, acct, runs_res));
    }
    let mut all_runs = Vec::new();
    let mut runs_ok = false;
    let mut errs = Vec::new();
    for (idx, acct, runs_res) in raw_runs {
        match runs_res {
            Ok(v) => {
                runs_ok = true;
                all_runs.extend(parse_gpu_runs_with_info(&v, &host_map, &gpu_info, &acct));
            }
            Err(e) if idx == 0 => errs.push(format!("gpu-runs({acct}): {e}")),
            Err(_) => {}
        }
    }
    (
        dedup_sort_gpu_runs(all_runs),
        all_gpus,
        gpus_ok,
        runs_ok,
        errs,
    )
}

/// Fetches live Hanzo Factory CI runs + runner pools concurrently.
/// Never fails the whole Factory snapshot if `/v1/git/runners` is unreadable!
pub(crate) async fn fetch_factory_from_seam(seam: &Seam) -> FactorySnapshot {
    let query = vec!["limit=50".to_string()];
    let (runs_res, runners_res) = tokio::join!(
        get_json(seam, factory::RUNS_ROUTE, &query),
        get_json(seam, factory::RUNNERS_ROUTE, &[]),
    );
    let mut snap = FactorySnapshot::default();
    match runs_res {
        Ok(body) => {
            let meta = factory::snapshot(&body);
            snap.stale = meta["stale"].as_bool().unwrap_or(false);
            snap.fetched_at = meta["fetchedAt"].as_str().map(str::to_string);
            match parse_factory_runs(&body) {
                Ok(runs) => snap.runs = runs,
                Err(e) => snap.error = Some(e),
            }
        }
        Err(e) => snap.error = Some(e),
    }
    match runners_res {
        Ok(body) => match parse_runner_pools(&body) {
            Ok((pools, queued, fault)) => {
                snap.pools = pools;
                snap.queued = queued;
                snap.runners_fault = fault;
            }
            Err(e) => snap.runners_fault = Some(e),
        },
        Err(e) => snap.runners_fault = Some(e),
    }
    snap
}

/// Helper to create a lightweight read-only handle sharing the same origin/token/org.
fn clone_seam_for_read(seam: &Seam) -> Seam {
    seam.clone_for_read()
}

/// Fetches ALL live cloud surfaces (agents, GPU jobs, Factory CI) concurrently
/// across all live signed-in accounts. Never fails hard — partial errors are
/// recorded in `CloudSnapshot.errors` / `factory.error`.
pub(crate) async fn fetch_all_cloud(cfg: &mut Config) -> CloudSnapshot {
    let seams = match tokio::time::timeout(CLOUD_TIMEOUT, Seam::open_all(cfg, DEFAULT_BRAND)).await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let msg = status::opened(&e);
            return CloudSnapshot {
                factory: FactorySnapshot {
                    error: Some(msg.clone()),
                    ..Default::default()
                },
                errors: vec![msg],
                ..Default::default()
            };
        }
        Err(_) => {
            let msg = format!("cloud auth timed out after {}s", CLOUD_TIMEOUT.as_secs());
            return CloudSnapshot {
                factory: FactorySnapshot {
                    error: Some(msg.clone()),
                    ..Default::default()
                },
                errors: vec![msg],
                ..Default::default()
            };
        }
    };
    if seams.is_empty() {
        return CloudSnapshot::default();
    }
    let primary_seam = &seams[0].1;
    let ((mut agents, agents_ok, agent_errs), (gpu_runs, gpus, gpus_ok, runs_ok, gpu_errs), factory) =
        tokio::join!(
            fetch_agents_from_seams(&seams),
            fetch_gpu_runs_from_seams(&seams),
            fetch_factory_from_seam(primary_seam),
        );
    let cloud_ok = agents_ok || gpus_ok || runs_ok || factory.error.is_none();
    let gpu_info = build_gpu_info_index(&gpus);
    enrich_agent_sessions_with_gpus(&mut agents, &gpu_info, None, None, !gpus_ok);
    let mut errors = Vec::new();
    errors.extend(agent_errs);
    errors.extend(gpu_errs);
    if let Some(ref e) = factory.error {
        errors.push(format!("factory: {e}"));
    }
    CloudSnapshot {
        agents,
        agents_ok,
        gpu_runs,
        gpu_runs_ok: runs_ok,
        gpus,
        gpus_ok,
        cloud_ok,
        factory,
        errors,
    }
}

/// Fetches fleet machines across all live signed-in accounts (`/v1/machines` ->
/// `/v1/devices`, `/v1/agents/targets` -> `/v1/agent/targets`, `/v1/gpus`),
/// opening `Seam::open_all` ONCE and merging `/v1/gpus` hardware + utilization
/// onto every machine row.
pub(crate) async fn fetch_machines_summary(cfg: &mut Config) -> Result<MachinesSummary, String> {
    let seams = Seam::open_all(cfg, DEFAULT_BRAND)
        .await
        .map_err(|e| status::opened(&e))?;
    let (linked_res, fleet_res, (_runs, gpus, gpus_ok, _runs_ok, gpu_errs), local_gpu) = tokio::join!(
        compute::fetch_linked_from_seams(&seams),
        compute::fetch_fleet_from_seams(&seams),
        fetch_gpu_runs_from_seams(&seams),
        probe_local_gpu_info(),
    );
    let mut errors = Vec::new();
    let mut linked = match linked_res {
        Ok(v) => v,
        Err(e) => {
            errors.push(format!("machines: {e}"));
            Vec::new()
        }
    };
    let mut targets = match fleet_res {
        Ok(v) => v,
        Err(e) => {
            errors.push(format!("targets: {e}"));
            Vec::new()
        }
    };
    let local_host = hostname_local();
    // Merge `/v1/gpus` hardware BEFORE filtering GPU-less bots so any machine
    // with a physical GPU in `/v1/gpus` is NEVER stripped even if bound to an agent.
    merge_gpus_into_machines(
        &mut linked,
        &mut targets,
        &gpus,
        Some(&local_host),
        local_gpu.as_ref(),
    );
    linked.retain(|m| !compute::is_bot_linked(m));
    targets.retain(|t| !compute::is_bot_target(t));
    let fleet_gpu = summarize_fleet_gpus(&gpus, Some(&local_host), local_gpu.as_ref(), gpus_ok);
    errors.extend(gpu_errs);
    if linked.is_empty() && targets.is_empty() && gpus.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(MachinesSummary {
        linked,
        targets,
        gpus,
        fleet_gpu,
        errors,
    })
}

/// Fetches cloud coding agent sessions, `/v1/gpus`, and separated fleet bot
/// agents (`Grokbot`, etc.) in ONE `Seam::open_all` pass for 1:1 parity between
/// `hanzo console agents [--json]` and TUI `9 Agents`.
pub(crate) async fn fetch_agents_cli(
    cfg: &mut Config,
) -> (Vec<AgentSession>, bool, Vec<Gpu>, bool, Vec<AgentSession>) {
    let Ok(Ok(seams)) =
        tokio::time::timeout(CLOUD_TIMEOUT, Seam::open_all(cfg, DEFAULT_BRAND)).await
    else {
        return (Vec::new(), false, Vec::new(), false, Vec::new());
    };
    if seams.is_empty() {
        return (Vec::new(), false, Vec::new(), false, Vec::new());
    }
    let ((agents, agents_ok, _agent_errs), (_runs, gpus, gpus_ok, _runs_ok, _gpu_errs), linked_res, fleet_res) =
        tokio::join!(
            fetch_agents_from_seams(&seams),
            fetch_gpu_runs_from_seams(&seams),
            compute::fetch_linked_from_seams(&seams),
            compute::fetch_fleet_from_seams(&seams),
        );
    let linked = linked_res.unwrap_or_default();
    let targets = fleet_res.unwrap_or_default();
    let bot_agents = bot_agents_from_fleet(&linked, &targets, &gpus);
    (agents, agents_ok, gpus, gpus_ok, bot_agents)
}

/// Builds the `9 Agents` row list from local census coding agents, cloud coding
/// agent sessions, and separated fleet bot agents (`Grokbot`, etc.) ONLY
/// (strictly separated from `/v1/gpus/runs`, which belong to running `workloads`
/// and `hanzo console jobs`). Enriches every agent row with host GPU hardware +
/// utilization from `/v1/gpus` and the local GPU probe, propagating `gpus_stale`
/// when `/v1/gpus` polling failed.
pub(crate) fn combine_agent_rows(
    census: &CensusSnapshot,
    cloud_agents: &[AgentSession],
    bot_agents: &[AgentSession],
    cloud_gpus: &[Gpu],
    local_gpu: Option<&HostGpuInfo>,
    gpus_stale: bool,
) -> Vec<AgentRow> {
    let gpu_info = build_gpu_info_index(cloud_gpus);
    let local_host = if census.hostname.is_empty() {
        None
    } else {
        Some(census.hostname.as_str())
    };
    let mut all = local_agents_from_census(census);
    let mut seen_ids: HashSet<String> = all.iter().map(|s| s.id.clone()).collect();
    for s in cloud_agents {
        if seen_ids.insert(s.id.clone()) {
            all.push(s.clone());
        }
    }
    for b in bot_agents {
        if seen_ids.insert(b.id.clone()) {
            all.push(b.clone());
        }
    }
    enrich_agent_sessions_with_gpus(&mut all, &gpu_info, local_host, local_gpu, gpus_stale);
    order_agent_tree(all)
        .into_iter()
        .map(AgentRow::Agent)
        .collect()
}

/// Validates a remote resource identifier before interpolating it into any
/// cancel URL path (primary or fallback). Rejects empty strings, `.`, `..`,
/// path separators (`/`, `\`), query/fragment/percent characters, whitespace,
/// control characters, and any character outside safe ID characters.
pub(crate) fn validate_remote_id(id: &str, kind: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err(format!("{kind} cannot be empty"));
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err(format!("invalid {kind}: path traversal segment rejected"));
    }
    if trimmed.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '/' | '\\' | '?' | '#' | '%')
            || !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    }) {
        return Err(format!("invalid {kind}: contains disallowed characters"));
    }
    Ok(trimmed.to_string())
}

/// Builds the `POST /v1/gpus/runs/{id}/cancel` path safely after strict validation.
pub(crate) fn gpu_run_cancel_path(id: &str) -> Result<String, String> {
    let valid = validate_remote_id(id, "GPU run ID")?;
    Ok(format!("/v1/gpus/runs/{}/cancel", enc(&valid)))
}

/// Builds the `DELETE /v1/gpus/queue/{id}` fallback path using the same strict validation.
pub(crate) fn gpu_queue_cancel_fallback_path(id: &str) -> Result<String, String> {
    let valid = validate_remote_id(id, "GPU run ID")?;
    Ok(format!("/v1/gpus/queue/{}", enc(&valid)))
}

/// Builds the `POST /v1/agents/sessions/{id}/cancel` path safely after strict validation.
pub(crate) fn agent_session_cancel_path(id: &str) -> Result<String, String> {
    let valid = validate_remote_id(id, "agent session ID")?;
    Ok(format!("/v1/agents/sessions/{}/cancel", enc(&valid)))
}

/// Builds the `POST /v1/agent/sessions/{id}/cancel` fallback path using the same strict validation.
pub(crate) fn agent_session_cancel_fallback_path(id: &str) -> Result<String, String> {
    let valid = validate_remote_id(id, "agent session ID")?;
    Ok(format!("/v1/agent/sessions/{}/cancel", enc(&valid)))
}

/// Cancels a managed GPU run via `POST /v1/gpus/runs/{id}/cancel`, falling back
/// to `DELETE /v1/gpus/queue/{id}` if the runs cancel route answers 404/405.
pub(crate) async fn cancel_gpu_run_on_seam(seam: &Seam, id: &str) -> Result<String, String> {
    let path = gpu_run_cancel_path(id)?;
    let fb = gpu_queue_cancel_fallback_path(id)?;
    let Reply { status: code, body } = tokio::time::timeout(
        CLOUD_TIMEOUT,
        seam.send(Method::POST, &path, &[], None),
    )
    .await
    .map_err(|_| format!("cancel GPU run timed out after {}s", CLOUD_TIMEOUT.as_secs()))?
    .map_err(|e| format!("{e:#}"))?;
    if (200..300).contains(&code) {
        if let Some(msg) = envelope_error(&body) {
            return Err(msg);
        }
        return Ok(format!("cancelled GPU job {id}"));
    }
    if code == 404 || code == 405 {
        let Reply { status: fb_code, body: fb_body } = tokio::time::timeout(
            CLOUD_TIMEOUT,
            seam.send(Method::DELETE, &fb, &[], None),
        )
        .await
        .map_err(|_| format!("cancel GPU job timed out after {}s", CLOUD_TIMEOUT.as_secs()))?
        .map_err(|e| format!("{e:#}"))?;
        if (200..300).contains(&fb_code) {
            if let Some(msg) = envelope_error(&fb_body) {
                return Err(msg);
            }
            return Ok(format!("cancelled GPU job {id}"));
        }
        return Err(status::reason(fb_code, &fb_body));
    }
    Err(status::reason(code, &body))
}

/// Cancels a cloud agent session via `POST /v1/agents/sessions/{id}/cancel`,
/// falling back to `/v1/agent/sessions/{id}/cancel` on 404.
pub(crate) async fn cancel_agent_session_on_seam(seam: &Seam, id: &str) -> Result<String, String> {
    let path = agent_session_cancel_path(id)?;
    let fb = agent_session_cancel_fallback_path(id)?;
    let Reply { status: code, body } = tokio::time::timeout(
        CLOUD_TIMEOUT,
        seam.send(Method::POST, &path, &[], None),
    )
    .await
    .map_err(|_| format!("cancel session timed out after {}s", CLOUD_TIMEOUT.as_secs()))?
    .map_err(|e| format!("{e:#}"))?;
    if (200..300).contains(&code) {
        if let Some(msg) = envelope_error(&body) {
            return Err(msg);
        }
        return Ok(format!("cancelled agent session {id}"));
    }
    if code == 404 {
        let Reply { status: fb_code, body: fb_body } = tokio::time::timeout(
            CLOUD_TIMEOUT,
            seam.send(Method::POST, &fb, &[], None),
        )
        .await
        .map_err(|_| format!("cancel session timed out after {}s", CLOUD_TIMEOUT.as_secs()))?
        .map_err(|e| format!("{e:#}"))?;
        if (200..300).contains(&fb_code) {
            if let Some(msg) = envelope_error(&fb_body) {
                return Err(msg);
            }
            return Ok(format!("cancelled agent session {id}"));
        }
        return Err(status::reason(fb_code, &fb_body));
    }
    Err(status::reason(code, &body))
}

/// Executes cancellation for an `AgentRow` (GPU run cancel, cloud agent cancel,
/// or local PID `SIGTERM`). Always enforces `read_only` and guards against PID
/// reuse before signaling local processes.
pub(crate) async fn cancel_agent_row(row: &AgentRow, read_only: bool) -> Result<String, String> {
    if read_only {
        return Err("read-only: cancel needs --allow-mutations".to_string());
    }
    match row {
        AgentRow::Agent(s) if s.local => {
            if s.gone {
                return Err("local agent process has already exited".to_string());
            }
            let pid = s
                .pid
                .ok_or_else(|| "local agent has no PID to stop".to_string())?;
            if pid <= 1 || pid == std::process::id() {
                return Err(format!("refusing to signal protected PID {pid}"));
            }
            // Re-verify live process identity right before signaling to prevent PID reuse.
            let verified = verify_live_agent_pid(pid, &s.agent)?;
            #[cfg(unix)]
            {
                let status = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status()
                    .map_err(|e| format!("failed to send SIGTERM to pid {pid}: {e}"))?;
                if status.success() {
                    Ok(format!("sent SIGTERM to {verified} (pid {pid})"))
                } else {
                    Err(format!("kill -TERM {pid} exited with {status}"))
                }
            }
            #[cfg(not(unix))]
            {
                Err(format!(
                    "local SIGTERM not supported on this platform ({verified}, pid {pid})"
                ))
            }
        }
        AgentRow::Agent(s) => {
            let mut cfg = Config::load(None).unwrap_or_default();
            let seam = Seam::open_account(&mut cfg, DEFAULT_BRAND, &s.account)
                .await
                .map_err(|e| status::opened(&e))?;
            cancel_agent_session_on_seam(&seam, &s.id).await
        }
        AgentRow::GpuRun(r) => {
            let mut cfg = Config::load(None).unwrap_or_default();
            let seam = Seam::open_account(&mut cfg, DEFAULT_BRAND, &r.account)
                .await
                .map_err(|e| status::opened(&e))?;
            cancel_gpu_run_on_seam(&seam, &r.id).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn spawn_one_shot_http(
        responses: Vec<(&'static str, &'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..responses.len() {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).await.unwrap();
                let parts: Vec<&str> = req_line.split_whitespace().collect();
                let req_key = format!(
                    "{} {}",
                    parts.first().copied().unwrap_or(""),
                    parts.get(1).copied().unwrap_or("")
                );
                seen.push(req_key.clone());
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.unwrap() == 0 || h == "\r\n" {
                        break;
                    }
                }
                let not_found = ("", "404 Not Found", "{\"error\":\"not found\"}".to_string());
                let (_, status, body) = responses
                    .iter()
                    .find(|(prefix, _, _)| req_key.starts_with(prefix))
                    .unwrap_or(&not_found);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (addr, handle)
    }

    #[test]
    fn gpu_runs_resolve_friendly_hostnames_and_sort_running_queued_first() {
        let gpus = gpu::decode_gpus(&json!({
            "gpus": [
                {"id": "gpu_gb10_1", "device_id": "dev_dgx", "device_name": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 4.0},
                {"id": "gpu_rtx_1", "device_id": "dev_evo", "device_name": "evo", "name": "AMD Radeon 8060S Graphics", "memory_gb": 122, "utilization_pct": 0.0}
            ]
        }))
        .unwrap();
        let map = build_gpu_host_map(&gpus);
        let info = build_gpu_info_index(&gpus);
        let body = json!({
            "runs": [
                {"id": "run_done", "status": "completed", "gpu": "gpu_gb10_1", "created_at": "2027-01-01T12:00:00Z", "zoo_family": "zen7"},
                {"id": "run_q", "status": "queued", "gpu": "gpu_rtx_1", "created_at": "2027-01-01T10:00:00Z", "study_id": "s1"},
                {"id": "run_live", "status": "running", "gpu": "gpu_gb10_1", "attempt": 2, "created_at": "2027-01-01T09:00:00Z", "type": "research.bench"}
            ]
        });
        let runs = dedup_sort_gpu_runs(parse_gpu_runs_with_info(&body, &map, &info, "hanzo/z"));
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["run_live", "run_q", "run_done"]);
        assert_eq!(runs[0].host, "dgx");
        assert_eq!(runs[0].gpu, "GB10 122G 4%");
        assert_eq!(runs[0].gpu_util_pct, Some(4.0));
        assert_eq!(runs[0].attempt, 2);
        assert_eq!(runs[1].host, "evo");
        assert_eq!(runs[1].gpu, "8060S 122G 0%");
        assert_eq!(runs[1].account, "hanzo/z");
    }

    #[test]
    fn agent_sessions_infer_agent_and_dedup_across_accounts() {
        let a = parse_agent_sessions(
            &json!({
                "sessions": [
                    {"id": "s1", "status": "running", "title": "Fix claude MCP", "host": "dgx", "startedAt": "2027-01-01T10:00:00Z"},
                    {"id": "s2", "status": "completed", "agent": "codex", "host": "evo", "updatedAt": "2027-01-01T11:00:00Z"}
                ]
            }),
            "hanzo/z",
        );
        let b = parse_agent_sessions(
            &json!({
                "sessions": [
                    {"id": "s1", "status": "idle", "title": "dup", "host": "dgx", "startedAt": "2027-01-01T09:00:00Z"},
                    {"id": "s3", "status": "active", "title": "Antigravity console", "host": "ra", "updatedAt": "2027-01-01T12:00:00Z"}
                ]
            }),
            "admin/z",
        );
        let merged = dedup_sort_agents(a.into_iter().chain(b).collect());
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].id, "s3");
        assert_eq!(merged[0].agent, "antigravity");
        assert_eq!(merged[0].account, "admin/z");
        assert_eq!(merged[1].id, "s1");
        assert_eq!(merged[1].status, "running");
        assert_eq!(merged[1].agent, "claude");
        assert_eq!(merged[2].id, "s2");
    }

    #[tokio::test]
    async fn cancel_gpu_run_hits_canonical_post_and_rejects_traversal_and_unsafe_ids() {
        assert_eq!(
            gpu_run_cancel_path("run_42").unwrap(),
            "/v1/gpus/runs/run_42/cancel"
        );
        assert_eq!(
            gpu_queue_cancel_fallback_path("run_42").unwrap(),
            "/v1/gpus/queue/run_42"
        );
        assert_eq!(
            agent_session_cancel_path("sess-42:1").unwrap(),
            "/v1/agents/sessions/sess-42%3A1/cancel"
        );
        assert_eq!(
            agent_session_cancel_fallback_path("sess-42").unwrap(),
            "/v1/agent/sessions/sess-42/cancel"
        );
        for bad in ["", "  ", ".", "..", "../x", "a/b", "a\\b", "id?x=1", "id#frag", "id with space", "id\nnewline"] {
            assert!(gpu_run_cancel_path(bad).is_err(), "gpu primary accepted {bad:?}");
            assert!(gpu_queue_cancel_fallback_path(bad).is_err(), "gpu fallback accepted {bad:?}");
            assert!(agent_session_cancel_path(bad).is_err(), "agent primary accepted {bad:?}");
            assert!(agent_session_cancel_fallback_path(bad).is_err(), "agent fallback accepted {bad:?}");
        }

        let (url, srv) = spawn_one_shot_http(vec![(
            "POST /v1/gpus/runs/run_42/cancel",
            "200 OK",
            json!({"status": "canceled"}).to_string(),
        )])
        .await;
        let seam = Seam::for_http_test(url, "tok", None);
        let msg = cancel_gpu_run_on_seam(&seam, "run_42").await.unwrap();
        assert!(msg.contains("run_42"), "{msg}");
        let reqs = srv.await.unwrap();
        assert_eq!(reqs, vec!["POST /v1/gpus/runs/run_42/cancel"]);
    }

    #[test]
    fn short_sha_is_utf8_safe_and_urls_are_strictly_validated() {
        let run = FactoryRun {
            sha: "12345🔥abc".into(),
            ..Default::default()
        };
        assert_eq!(run.short_sha(), "12345🔥a");

        assert!(validated_http_url("https://git.zt/hanzoai/cli/actions/runs/1").is_some());
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://git.zt/a b",
            "https://git.zt/org/repo\ninjected",
            "https:///no-host",
        ] {
            assert!(validated_http_url(bad).is_none(), "accepted bad url {bad:?}");
        }

        let parsed = parse_factory_runs(&json!({
            "runs": [
                {"id": 9, "org": "hanzo ai", "repo": "my repo", "url": "javascript:alert(1)", "status": "completed", "conclusion": "success"}
            ]
        }))
        .unwrap();
        assert_eq!(
            parsed[0].url,
            "https://git.zt/hanzo%20ai/my%20repo/actions/runs/9"
        );
    }

    #[test]
    fn vanished_local_agent_row_is_not_cancellable() {
        let mut row = AgentRow::Agent(AgentSession {
            id: "local:agy:99999".into(),
            agent: "agy".into(),
            local: true,
            pid: Some(99999),
            status: "Running".into(),
            ..Default::default()
        });
        assert!(row.is_cancellable());
        row.mark_gone();
        assert!(!row.is_cancellable());
    }

    #[tokio::test]
    async fn factory_snapshot_succeeds_even_when_runners_unreadable() {
        let (url, srv) = spawn_one_shot_http(vec![
            (
                "GET /v1/ci/runs",
                "200 OK",
                json!({
                    "runs": [
                        {"id": 77, "org": "hanzoai", "repo": "cli", "workflow": "ci", "branch": "main", "sha": "4bf04cba123", "status": "in_progress", "conclusion": "", "title": "console", "actor": "z"}
                    ]
                })
                .to_string(),
            ),
            (
                "GET /v1/git/runners",
                "403 Forbidden",
                json!({"error": "runners forbidden"}).to_string(),
            ),
        ])
        .await;
        let seam = Seam::for_http_test(url, "tok", None);
        let snap = fetch_factory_from_seam(&seam).await;
        assert!(snap.error.is_none());
        assert_eq!(snap.runs.len(), 1);
        assert_eq!(snap.runs[0].id, 77);
        assert_eq!(
            snap.runs[0].url,
            "https://git.zt/hanzoai/cli/actions/runs/77"
        );
        assert!(snap.runners_fault.is_some());
        let _ = srv.await;
    }

    #[tokio::test]
    async fn multi_account_agents_isolates_secondary_account_failure() {
        let (url_ok, srv_ok) = spawn_one_shot_http(vec![(
            "GET /v1/agent/sessions",
            "200 OK",
            json!({"sessions": [{"id": "sess_primary", "status": "running", "agent": "agy", "host": "ra"}]}).to_string(),
        )])
        .await;
        let (url_bad, srv_bad) = spawn_one_shot_http(vec![(
            "GET /v1/agent/sessions",
            "401 Unauthorized",
            json!({"error": "expired"}).to_string(),
        )])
        .await;
        let seams = vec![
            ("hanzo/z".to_string(), Seam::for_http_test(url_ok, "t1", None)),
            (
                "admin/z".to_string(),
                Seam::for_http_test(url_bad, "t2", None),
            ),
        ];
        let (agents, agents_ok, errs) = fetch_agents_from_seams(&seams).await;
        assert!(agents_ok);
        assert!(errs.is_empty(), "secondary error must not poison primary: {errs:?}");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].id, "sess_primary");
        assert_eq!(agents[0].account, "hanzo/z");
        let _ = tokio::join!(srv_ok, srv_bad);
    }

    #[test]
    fn gpu_runs_resolve_live_device_prefix_hostname_and_never_shadow_with_worker_uuid() {
        let gpus = gpu::decode_gpus(&json!({
            "gpus": [
                {
                    "id": "dev_5dcb6150abcdef:0",
                    "device_id": "dev_5dcb6150abcdef",
                    "hostname": "dgx",
                    "name": "NVIDIA GB10",
                    "memory_gb": 122,
                    "utilization_pct": 4.0
                },
                {
                    "id": "dev_1d469999:0",
                    "hostname": "evo",
                    "name": "Radeon 8060S Graphics",
                    "memory_gb": 122,
                    "utilization_pct": 0.0
                },
                {
                    "id": "dev_isis0001:0",
                    "device_id": "dev_isis0001",
                    "hostname": "isis",
                    "name": "Apple M4 Max",
                    "memory_gb": 128,
                    "utilization_pct": 3.0
                }
            ]
        }))
        .unwrap();
        let map = build_gpu_host_map(&gpus);
        let info = build_gpu_info_index(&gpus);
        assert_eq!(map.get("dev_5dcb6150abcdef:0").map(String::as_str), Some("dgx"));
        assert_eq!(map.get("dev_5dcb6150abcdef").map(String::as_str), Some("dgx"));
        assert_eq!(map.get("dev_1d469999:0").map(String::as_str), Some("evo"));
        assert_eq!(map.get("dev_1d469999").map(String::as_str), Some("evo"));

        let worker_uuid = "2d4d67ab-30f1-474e-b81f-f60461852259";
        let body = json!({
            "runs": [
                {
                    "id": "run_dgx",
                    "status": "running",
                    "gpu": "dev_5dcb6150abcdef",
                    "gpu_index": 0,
                    "worker": worker_uuid
                },
                {
                    "id": "run_evo_prefix_only",
                    "status": "queued",
                    "gpu": "dev_1d469999",
                    "gpu_index": 0,
                    "worker": worker_uuid
                },
                {
                    "id": "run_isis_with_index",
                    "status": "completed",
                    "gpu": "dev_isis0001:0",
                    "worker": worker_uuid
                },
                {
                    "id": "run_unmapped_device",
                    "status": "completed",
                    "gpu": "dev_unlisted99",
                    "worker": worker_uuid
                },
                {
                    "id": "run_explicit_host",
                    "status": "running",
                    "gpu": "dev_unlisted88",
                    "hostname": "ra",
                    "worker": worker_uuid
                },
                {
                    "id": "run_uuid_only",
                    "status": "queued",
                    "worker": worker_uuid
                }
            ]
        });
        let runs = parse_gpu_runs_with_info(&body, &map, &info, "hanzo/z");
        let by_id: HashMap<&str, &GpuRun> = runs.iter().map(|r| (r.id.as_str(), r)).collect();

        assert_eq!(by_id["run_dgx"].host, "dgx");
        assert_eq!(by_id["run_dgx"].gpu, "GB10 122G 4%");
        assert_eq!(by_id["run_evo_prefix_only"].host, "evo");
        assert_eq!(by_id["run_evo_prefix_only"].gpu, "8060S 122G 0%");
        assert_eq!(by_id["run_isis_with_index"].host, "isis");
        assert_eq!(by_id["run_isis_with_index"].gpu, "M4 Max 128G 3%");
        assert_eq!(by_id["run_unmapped_device"].host, "dev_unlisted99");
        assert_eq!(by_id["run_unmapped_device"].gpu, "");
        assert_eq!(by_id["run_explicit_host"].host, "ra");
        assert_eq!(by_id["run_uuid_only"].host, "");
        assert_eq!(by_id["run_uuid_only"].gpu, "");
    }

    #[test]
    fn gpu_info_merges_onto_machines_and_agents_with_local_probe_and_gpu_only_host() {
        let gpus = gpu::decode_gpus(&json!({
            "gpus": [
                {"id": "dev_5dcb:0", "device_id": "dev_5dcb", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 4.0},
                {"id": "dev_1d46:0", "device_id": "dev_1d46", "hostname": "evo", "name": "AMD Radeon 8060S Graphics", "memory_gb": 122, "utilization_pct": 0.0},
                {"id": "dev_isis:0", "device_id": "dev_isis", "hostname": "isis", "name": "Apple M4 Max", "memory_gb": 128, "utilization_pct": 3.0},
                {"id": "dev_solo:0", "device_id": "dev_solo", "hostname": "b200-node", "name": "NVIDIA B200", "memory_gb": 192, "utilization_pct": 50.0}
            ]
        }))
        .unwrap();
        let local_ra = HostGpuInfo {
            raw_model: "Apple M1 Max".into(),
            model: "M1 Max".into(),
            memory_gb: Some(64.0),
            util_pct: None,
            count: 1,
            status: "online".into(),
            updated_at: None,
            stale: false,
        };
        let mut linked = vec![
            Linked { id: "dev_5dcb".into(), name: "dgx".into(), state: "online".into(), ..Default::default() },
            Linked { id: "dev_1d46".into(), name: "evo.hanzo.zt".into(), state: "online".into(), ..Default::default() },
            Linked { id: "dev_isis".into(), name: "isis".into(), state: "online".into(), ..Default::default() },
            Linked { id: "dev_ra".into(), name: "ra".into(), state: "online".into(), ..Default::default() },
        ];
        let mut targets = Vec::new();
        merge_gpus_into_machines(&mut linked, &mut targets, &gpus, Some("ra"), Some(&local_ra));
        assert_eq!(linked[0].gpu_model.as_deref(), Some("GB10 122G"));
        assert_eq!(linked[0].gpu_util_pct, Some(4.0));
        assert_eq!(linked[1].gpu_model.as_deref(), Some("8060S 122G"));
        assert_eq!(linked[1].gpu_util_pct, Some(0.0));
        assert_eq!(linked[2].gpu_model.as_deref(), Some("M4 Max 128G"));
        assert_eq!(linked[2].gpu_util_pct, Some(3.0));
        assert_eq!(linked[3].gpu_model.as_deref(), Some("M1 Max 64G"));
        assert_eq!(linked[3].gpu_util_pct, None);
        // GPU-only host `b200-node` is preserved rather than silently dropped!
        assert!(linked.iter().any(|m| m.name == "b200-node" && m.gpu_model.as_deref() == Some("B200 192G")));

        let fleet = summarize_fleet_gpus(&gpus, Some("ra"), Some(&local_ra), true);
        assert_eq!(fleet.total_gpus, 5);
        assert!(!fleet.stale);
        assert!(fleet.format_line().contains("5 GPUs"), "{}", fleet.format_line());
        assert!(fleet.format_line().contains("max 50%"), "{}", fleet.format_line());

        let mut sessions = vec![
            AgentSession { id: "local:agy:1".into(), agent: "agy".into(), host: "ra".into(), local: true, ..Default::default() },
            AgentSession { id: "s_dgx".into(), agent: "antigravity".into(), host: "dgx".into(), ..Default::default() },
            AgentSession { id: "s_evo".into(), agent: "claude".into(), host: "evo".into(), ..Default::default() },
            AgentSession { id: "s_isis".into(), agent: "codex".into(), host: "isis".into(), ..Default::default() },
        ];
        let info_index = build_gpu_info_index(&gpus);
        enrich_agent_sessions_with_gpus(
            &mut sessions,
            &info_index,
            Some("ra"),
            Some(&local_ra),
            false,
        );
        // Unmeasured local GPU shows model without fabricating 0%.
        assert_eq!(sessions[0].gpu, "M1 Max");
        assert_eq!(sessions[0].gpu_util_pct, None);
        assert_eq!(sessions[1].gpu, "GB10 4%");
        assert_eq!(sessions[1].gpu_util_pct, Some(4.0));
        assert_eq!(sessions[2].gpu, "8060S 0%");
        assert_eq!(sessions[2].gpu_util_pct, Some(0.0));
        assert_eq!(sessions[3].gpu, "M4 Max 3%");
        assert_eq!(sessions[3].gpu_util_pct, Some(3.0));
    }

    #[test]
    fn empty_model_gpu_rows_are_never_dropped_and_stale_or_unavailable_are_marked() {
        let mut index = GpuInfoIndex::default();
        extend_gpu_info_index_from_json(
            &json!({
                "gpus": [
                    {
                        "id": "dev_nomodel:0",
                        "device_id": "dev_nomodel",
                        "hostname": "dgx",
                        "model": null,
                        "vram_gb": 122,
                        "util_pct": 4.0,
                        "status": "busy"
                    },
                    {
                        "id": "dev_stale:0",
                        "device_id": "dev_stale",
                        "hostname": "evo",
                        "chip": "Radeon 8060S",
                        "memory_bytes": 130996502528i64,
                        "gpu_util": 0.42,
                        "status": "offline",
                        "updated_at": "2020-01-01T00:00:00Z"
                    },
                    {
                        "id": "dev_lowpct:0",
                        "device_id": "dev_lowpct",
                        "hostname": "isis",
                        "product": "Apple M4 Max",
                        "utilization_pct": 0.5,
                        "status": "idle"
                    }
                ]
            }),
            &mut index,
        );
        let dgx = index
            .lookup(&[], &["dgx"])
            .expect("null-model GPU row must not be dropped");
        assert_eq!(dgx.model, "GPU");
        assert_eq!(dgx.memory_gb, Some(122.0));
        assert_eq!(dgx.util_pct, Some(4.0));
        assert!(!dgx.stale);
        assert_eq!(dgx.format_machine_gpu(), "GPU 122G");

        let evo = index
            .lookup(&[], &["evo"])
            .expect("stale GPU row must be retained");
        assert!(evo.stale);
        assert_eq!(evo.util_pct, Some(42.0));
        assert!(evo.format_agent_gpu().contains("stale"), "{}", evo.format_agent_gpu());

        let isis = index
            .lookup(&[], &["isis"])
            .expect("fractional pct 0.5% must not be multiplied by 100");
        assert_eq!(isis.util_pct, Some(0.5));

        // Unavailable fleet telemetry renders `fleet GPU: unavailable` (never 0%).
        let unavail = summarize_fleet_gpus(&[], None, None, false);
        assert_eq!(unavail.format_line(), "fleet GPU: unavailable");

        // Unmeasured local machine GPU must not fabricate 0% utilization.
        let unmeasured = hanzo_gen::context::Machine {
            spec: hanzo_gen::context::Spec {
                memory: 64 * (1i64 << 30),
                gpus: vec![hanzo_gen::context::Gpu {
                    vendor: "apple".into(),
                    model: "Apple M1 Max".into(),
                    memory: 0,
                }],
                ..Default::default()
            },
            metrics: hanzo_gen::context::Metrics {
                gpu_util: 0.0,
                ..Default::default()
            },
        };
        let local_info = local_gpu_info_from_machine(&unmeasured).unwrap();
        assert_eq!(local_info.model, "M1 Max");
        assert_eq!(local_info.util_pct, None);
        assert_eq!(local_info.format_agent_gpu(), "M1 Max");
    }

    #[test]
    fn agent_tree_nests_children_separates_jobs_and_formats_source_banner() {
        let parsed = parse_agent_sessions(
            &json!({
                "sessions": [
                    {"id": "child_2", "parentSessionId": "root_1", "status": "running", "agent": "claude", "host": "dgx", "title": "subtask 2", "repo": "hanzoai/cli", "branch": "main", "updatedAt": "2027-01-02T05:00:00Z"},
                    {"id": "root_1", "status": "running", "agent": "antigravity", "host": "ra", "title": "orchestrate", "repo": "hanzoai/cli", "branch": "main", "lastEvent": "tests green", "updatedAt": "2027-01-02T06:00:00Z"},
                    {"id": "child_1", "parentSessionId": "root_1", "status": "waiting", "agent": "codex", "host": "evo", "title": "subtask 1", "updatedAt": "2027-01-02T05:30:00Z"},
                    {"id": "root_done", "status": "completed", "agent": "opencode", "host": "isis", "title": "finished", "updatedAt": "2027-01-01T00:00:00Z"}
                ]
            }),
            "hanzo/z",
        );
        let ordered = order_agent_tree(parsed);
        let ids: Vec<&str> = ordered.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["root_1", "child_2", "child_1", "root_done"]);
        assert_eq!(ordered[0].tree_prefix, "");
        assert_eq!(ordered[1].tree_prefix, "├─ ");
        assert_eq!(ordered[2].tree_prefix, "└─ ");
        assert_eq!(ordered[3].tree_prefix, "");
        assert_eq!(ordered[3].status, "done");
        assert!(ordered[0].activity_summary().contains("hanzoai/cli@main"));
        assert!(ordered[0].activity_summary().contains("tests green"));

        // Coding agents must never convert into workload TopRows; GPU runs must!
        let agent_row = AgentRow::Agent(ordered[0].clone());
        assert!(agent_row.to_cloud_top_row().is_none());
        let gpu_run = GpuRun {
            id: "run_1".into(),
            status: "running".into(),
            host: "dgx".into(),
            gpu: "GB10 122G 4%".into(),
            zoo_family: "zen7".into(),
            study_id: "qual".into(),
            ..Default::default()
        };
        let top = gpu_run.to_top_row().expect("active GPU run flows to workloads");
        assert_eq!(top.host, "dgx");
        assert_eq!(top.gpu, "GB10 122G 4%");

        // Source banner clearly distinguishes cloud ok vs stale vs unavailable.
        let ok_banner = format_agent_source_banner("ra", 2, CloudAgentReach::Ok(4));
        assert!(ok_banner.contains("local(ra): 2") && ok_banner.contains("cloud: ok(4)"));
        let stale_banner = format_agent_source_banner("ra", 1, CloudAgentReach::Stale(3));
        assert!(stale_banner.contains("cloud: stale(3)"));
        let unavail_banner = format_agent_source_banner("ra", 1, CloudAgentReach::Unavailable);
        assert!(unavail_banner.contains("cloud: unavailable"));
    }

    #[tokio::test]
    async fn fetch_agents_uses_canonical_route_with_fallback_and_limit_25() {
        assert_eq!(CLOUD_TIMEOUT, Duration::from_secs(15));
        let (url, srv) = spawn_one_shot_http(vec![
            (
                "GET /v1/agent/sessions?limit=25",
                "404 Not Found",
                json!({"error": "not found"}).to_string(),
            ),
            (
                "GET /v1/agents/sessions?limit=25",
                "200 OK",
                json!({"sessions": [{"id": "sess_dgx", "status": "running", "agent": "antigravity", "host": "dgx"}]}).to_string(),
            ),
        ])
        .await;
        let seams = vec![("hanzo/z".to_string(), Seam::for_http_test(url, "tok", None))];
        let (agents, ok, errs) = fetch_agents_from_seams(&seams).await;
        assert!(ok);
        assert!(errs.is_empty(), "unexpected errors: {errs:?}");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].id, "sess_dgx");
        assert_eq!(agents[0].host, "dgx");
        let reqs = srv.await.unwrap();
        assert_eq!(
            reqs,
            vec![
                "GET /v1/agent/sessions?limit=25",
                "GET /v1/agents/sessions?limit=25"
            ]
        );
    }

    #[tokio::test]
    async fn fetch_gpu_runs_resolves_hostname_even_with_duplicate_gpu_aliases() {
        let (url, srv) = spawn_one_shot_http(vec![
            (
                "GET /v1/gpus/runs",
                "200 OK",
                json!({
                    "runs": [{
                        "id": "run_live_dgx",
                        "status": "running",
                        "gpu": "dev_5dcb6150",
                        "gpu_index": 0,
                        "worker": "2d4d67ab-30f1-474e-b81f-f60461852259"
                    }]
                })
                .to_string(),
            ),
            (
                "GET /v1/gpus",
                "200 OK",
                json!({
                    "gpus": [{
                        "id": "dev_5dcb6150:0",
                        "device_id": "dev_5dcb6150",
                        "hostname": "dgx",
                        "device_name": "dgx",
                        "name": "NVIDIA GB10",
                        "memory_gb": 122,
                        "utilization_pct": 4.0
                    }]
                })
                .to_string(),
            ),
        ])
        .await;
        let seams = vec![("hanzo/z".to_string(), Seam::for_http_test(url, "tok", None))];
        let (runs, _gpus, gpus_ok, runs_ok, errs) = fetch_gpu_runs_from_seams(&seams).await;
        assert!(gpus_ok && runs_ok);
        assert!(errs.is_empty(), "unexpected errors: {errs:?}");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].host, "dgx");
        assert_eq!(runs[0].gpu, "GB10 122G 4%");
        assert_eq!(runs[0].gpu_util_pct, Some(4.0));
        let _ = srv.await;
    }

    #[test]
    fn gpu_attribution_refuses_ambiguous_hostnames_and_never_steals_peer_gpu_on_explicit_id_miss() {
        // Two distinct devices both named "dgx" with different GPUs!
        let gpus = gpu::decode_gpus(&json!({
            "gpus": [
                {"id": "dev_aaa:0", "device_id": "dev_aaa", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 80.0},
                {"id": "dev_bbb:0", "device_id": "dev_bbb", "hostname": "dgx", "name": "NVIDIA GeForce RTX 4090", "memory_gb": 24, "utilization_pct": 10.0}
            ]
        }))
        .unwrap();
        let index = build_gpu_info_index(&gpus);

        // 1. Exact device_id lookup returns each device's OWN GPU (zero cross-merging!).
        let a = index.lookup(&["dev_aaa"], &["dgx"]).expect("dev_aaa exact hit");
        assert_eq!(a.model, "GB10");
        assert_eq!(a.util_pct, Some(80.0));
        let b = index.lookup(&["dev_bbb"], &["dgx"]).expect("dev_bbb exact hit");
        assert_eq!(b.model, "RTX 4090");
        assert_eq!(b.util_pct, Some(10.0));

        // 2. Hostname-only lookup for ambiguous "dgx" MUST return None (never picks random peer!).
        assert_eq!(
            index.lookup(&[], &["dgx"]),
            None,
            "ambiguous hostname must refuse fallback"
        );

        // 3. Machine `dev_ccc` also named "dgx" with NO entry in /v1/gpus MUST NOT steal `dev_aaa`'s GPU!
        let single_gpu = gpu::decode_gpus(&json!({
            "gpus": [
                {"id": "dev_aaa:0", "device_id": "dev_aaa", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 80.0}
            ]
        }))
        .unwrap();
        let single_idx = build_gpu_info_index(&single_gpu);
        assert_eq!(
            single_idx.lookup(&["dev_ccc"], &["dgx"]),
            None,
            "explicit device_id miss must NOT fall back to hostname and steal peer GPU"
        );
        let mut linked = vec![
            Linked { id: "dev_aaa".into(), name: "dgx".into(), state: "online".into(), ..Default::default() },
            Linked { id: "dev_ccc".into(), name: "dgx".into(), state: "online".into(), ..Default::default() },
        ];
        let mut targets = Vec::new();
        merge_gpus_into_machines(&mut linked, &mut targets, &single_gpu, None, None);
        assert_eq!(linked[0].gpu_model.as_deref(), Some("GB10 122G"));
        assert_eq!(linked[1].gpu_model, None, "dev_ccc must remain unattributed (—)");
    }

    #[test]
    fn compact_gpu_model_is_utf8_safe_with_trademark_symbols() {
        // Must never panic when prefix/suffix byte offsets fall inside multi-byte UTF-8 chars (`®`, `™`).
        assert_eq!(
            compact_gpu_model("NVIDIA® GeForce RTX 4090"),
            "NVIDIA® GeForce RTX 4090"
        );
        assert_eq!(
            compact_gpu_model("AMD Radeon™ 8060S Graphics"),
            "Radeon™ 8060S"
        );
        assert_eq!(compact_gpu_model("Intel® Arc™"), "Intel® Arc™");
        assert_eq!(compact_gpu_model("A™BC"), "A™BC");
        assert_eq!(compact_gpu_model("NVIDIA GeForce RTX 4090"), "RTX 4090");
    }

    #[test]
    fn extend_gpu_info_index_preserves_multi_gpu_count_and_offline_duplicate_does_not_suppress_live_host()
    {
        // Multi-GPU host (2× RTX 5090, max util 75%) built via decode_gpus then supplemented by raw JSON:
        // single-card raw entries MUST NOT overwrite count=2 or max util 75% in by_host!
        let payload = json!({
            "gpus": [
                {"id": "dev_rig:0", "device_id": "dev_rig", "hostname": "rig", "name": "NVIDIA RTX 5090", "memory_gb": 32, "utilization_pct": 75.0, "status": "busy"},
                {"id": "dev_rig:1", "device_id": "dev_rig", "hostname": "rig", "name": "NVIDIA RTX 5090", "memory_gb": 32, "utilization_pct": 12.0, "status": "idle"},
                // Stale/offline duplicate `dev_cf486934` sharing hostname `isis` alongside live `dev_2f257ba0`:
                {"id": "dev_cf486934:0", "device_id": "dev_cf486934", "hostname": "isis", "name": "Apple M4 Max", "memory_gb": 128, "utilization_pct": 0.0, "status": "offline"},
                {"id": "dev_2f257ba0:0", "device_id": "dev_2f257ba0", "hostname": "isis", "name": "Apple M4 Max", "memory_gb": 128, "utilization_pct": 22.0, "status": "online"}
            ]
        });
        let decoded = gpu::decode_gpus(&payload).unwrap();
        let mut idx = build_gpu_info_index(&decoded);
        extend_gpu_info_index_from_json(&payload, &mut idx);

        let rig = idx.lookup(&[], &["rig"]).expect("rig by_host lookup");
        assert_eq!(rig.count, 2, "multi-GPU count must not be clobbered to 1");
        assert_eq!(rig.util_pct, Some(75.0), "max util across cards must be preserved");
        assert_eq!(rig.format_machine_gpu(), "2× RTX 5090 32G");

        let isis = idx
            .lookup(&[], &["isis"])
            .expect("unambiguous live isis must not be suppressed by offline duplicate");
        assert_eq!(isis.model, "M4 Max");
        assert_eq!(isis.util_pct, Some(22.0));
        assert!(!isis.stale);
    }

    #[test]
    fn bot_agents_from_fleet_surfaces_grokbot_and_propagates_stale_gpus_to_agents() {
        let targets = vec![Target {
            id: "tgt_a20501202b3d665cb9d44f0e3d00614b".into(),
            label: "grok-bot-vm-420529443".into(),
            kind: "bot".into(),
            status: "online".into(),
            host: "grok-bot-vm-420529443".into(),
            device_id: Some("mch_grok_vm".into()),
            account: Some("hanzo/z".into()),
            ..Default::default()
        }];
        // Same bot VM also present in `linked` (both by device_id AND by host name),
        // plus a GPU-equipped host with an `agent` binding whose GPU comes from `/v1/gpus`:
        let linked = vec![
            Linked {
                id: "mch_grok_vm".into(),
                name: "grok-bot-vm-420529443".into(),
                kind: "vm".into(),
                state: "online".into(),
                agent: Some("grok-bot".into()),
                ..Default::default()
            },
            Linked {
                id: "mch_grok_dup_by_host".into(),
                name: "grok-bot-vm-420529443.hanzo.zt".into(),
                kind: "bot".into(),
                state: "online".into(),
                agent: Some("grok-bot".into()),
                ..Default::default()
            },
            Linked {
                id: "dev_dgx".into(),
                name: "dgx".into(),
                kind: "byo".into(),
                state: "online".into(),
                agent: Some("grok-bot".into()),
                ..Default::default()
            },
        ];
        let gpus = gpu::decode_gpus(&json!({
            "gpus": [{"id": "dev_dgx:0", "device_id": "dev_dgx", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 14.0, "status": "busy"}]
        }))
        .unwrap();
        let bots = bot_agents_from_fleet(&linked, &targets, &gpus);
        assert_eq!(
            bots.len(),
            1,
            "duplicate target+linked Grokbot VM must collapse into 1 row and GPU host `dgx` must not become a bot: {bots:?}"
        );
        assert_eq!(bots[0].id, "tgt_a20501202b3d665cb9d44f0e3d00614b");
        assert_eq!(bots[0].agent, "Grokbot");
        assert_eq!(bots[0].host, "grok-bot-vm-420529443");
        assert_eq!(bots[0].status, "running");

        let cloud_agents = vec![AgentSession {
            id: "s_dgx".into(),
            agent: "claude".into(),
            host: "dgx".into(),
            status: "running".into(),
            ..Default::default()
        }];
        let rows = combine_agent_rows(
            &CensusSnapshot::default(),
            &cloud_agents,
            &bots,
            &gpus,
            None,
            true,
        );
        assert_eq!(rows.len(), 2);
        let dgx_agent = rows
            .iter()
            .find_map(|r| match r {
                AgentRow::Agent(s) if s.id == "s_dgx" => Some(s),
                _ => None,
            })
            .expect("dgx cloud agent");
        assert!(dgx_agent.gpu_stale, "failed /v1/gpus poll must propagate gpu_stale");
        assert!(dgx_agent.gpu.contains("stale"), "{}", dgx_agent.gpu);
        let grok = rows
            .iter()
            .find_map(|r| match r {
                AgentRow::Agent(s) if s.id == "tgt_a20501202b3d665cb9d44f0e3d00614b" => Some(s),
                _ => None,
            })
            .expect("Grokbot must appear in combined agent rows");
        assert_eq!(grok.agent, "Grokbot");
        assert_eq!(grok.host, "grok-bot-vm-420529443");
    }
}
