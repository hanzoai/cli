//! Unified Cloud Agents, Managed GPU Jobs, & Hanzo Factory CI Provider.
//!
//! Fetches concurrently across ALL live signed-in accounts held in the local
//! store (`Seam::open_all`, without mutating the active account) with bounded
//! per-request timeouts so slow endpoints never stall the TUI or CLI.
//!
//! Reuses `commands::factory` parsing helpers and `commands::gpu::decode_gpus`
//! directly to avoid schema duplication.

use crate::commands::console::providers::workloads::{
    verify_live_agent_pid, CensusSnapshot, UnifiedWorkload, WorkloadRuntime,
};
use crate::commands::factory;
use crate::commands::gpu::{self, Gpu};
use crate::commands::product::{enc, envelope_error, Seam};
use crate::commands::status;
use crate::commands::up::compute::{self, is_not_found, Linked, Target, TopRow};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use hanzo_client::{Method, Reply};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Bounded per-request timeout so slow endpoints never stall the console UI.
const CLOUD_TIMEOUT: Duration = Duration::from_secs(6);

/// A coding agent session (cloud `/v1/agents/sessions` or local detected process).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentSession {
    pub id: String,
    pub account: String,
    pub agent: String,
    pub host: String,
    pub status: String,
    pub title: String,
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
}

/// A managed GPU job from `/v1/gpus/runs` (fallback `/v1/gpus/queue`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GpuRun {
    pub id: String,
    pub status: String,
    /// Friendly resolved GPU/host label (e.g. `dgx`, `evo`, `isis`).
    pub gpu: String,
    /// Raw GPU identifier from the API (e.g. `dgx:0` or `gpu_...`).
    pub gpu_id: String,
    /// Friendly hostname used to join onto the `1 Machines` workloads pane.
    pub host: String,
    pub attempt: u32,
    pub zoo_family: String,
    pub study_id: String,
    pub run_type: String,
    pub created_at: String,
    pub account: String,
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
    pub gpu_runs: Vec<GpuRun>,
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
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Agent(s) if s.local => "Local",
            Self::Agent(_) => "Agent",
            Self::GpuRun(_) => "GPU Job",
        }
    }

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
            Self::GpuRun(r) => {
                if !r.gpu.is_empty() {
                    r.gpu.as_str()
                } else {
                    r.host.as_str()
                }
            }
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

    /// Converts an active cloud agent session or GPU run into a `TopRow` for
    /// the `1 Machines` board's `workloads` pane. Local agent processes are
    /// already placed onto `Board::top` by the local workload census.
    pub fn to_cloud_top_row(&self) -> Option<TopRow> {
        match self {
            Self::Agent(s) if s.local => None,
            Self::Agent(s) if self.is_finished() => None,
            Self::Agent(s) => Some(TopRow {
                name: self.short_name(),
                kind: "Agent".to_string(),
                host: s.host.clone(),
                status: s.status.clone(),
                cpu: s.cpu_pct.unwrap_or(0.0),
                mem: s.mem_pct.unwrap_or(0.0),
                bad: self.is_unhealthy(),
            }),
            Self::GpuRun(r) if self.is_finished() => None,
            Self::GpuRun(r) => Some(TopRow {
                name: self.short_name(),
                kind: "GPU Job".to_string(),
                host: r.host.clone(),
                status: r.status.clone(),
                cpu: 0.0,
                mem: 0.0,
                bad: self.is_unhealthy(),
            }),
        }
    }
}

/// Multi-account machine fleet summary for `hanzo console machines [--json]`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MachinesSummary {
    pub linked: Vec<Linked>,
    pub targets: Vec<Target>,
    pub gpus: Vec<Gpu>,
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

/// Converts local `WorkloadRuntime::Agent` rows from `CensusSnapshot` into
/// `AgentSession` entries so local coding agents (`agy`, `claude`, `codex`,
/// `cursor-agent`, `hanzo dev`, etc.) appear alongside cloud agent sessions.
pub(crate) fn local_agents_from_census(census: &CensusSnapshot) -> Vec<AgentSession> {
    census
        .workloads
        .iter()
        .filter(|w| w.runtime == WorkloadRuntime::Agent)
        .map(|w| local_agent_from_workload(w))
        .collect()
}

fn local_agent_from_workload(w: &UnifiedWorkload) -> AgentSession {
    let id = match w.pid {
        Some(pid) => format!("local:{}:{pid}", w.name),
        None => format!("local:{}", w.name),
    };
    AgentSession {
        id,
        account: "local".to_string(),
        agent: w.name.clone(),
        host: w.host.clone(),
        status: w.status.clone(),
        title: w.detail.clone(),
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

/// Sends a bounded GET to `primary_path` and falls back to `fallback_path` on 404.
async fn get_json_with_fallback(
    seam: &Seam,
    primary_path: &str,
    fallback_path: Option<&str>,
    query: &[String],
) -> Result<Value, String> {
    match get_json(seam, primary_path, query).await {
        Ok(v) => Ok(v),
        Err(e) if is_not_found(&e) => match fallback_path {
            Some(fb) => get_json(seam, fb, query).await,
            None => Err(e),
        },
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
            let status = {
                let s = first_str(v, &["status", "state"]);
                if s.is_empty() {
                    "unknown".to_string()
                } else {
                    s
                }
            };
            let org = first_str(v, &["org", "orgId", "org_id"]);
            let acct = if !account.is_empty() {
                account.to_string()
            } else {
                org
            };
            Some(AgentSession {
                id,
                account: acct,
                agent,
                host,
                status,
                title,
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
            })
        })
        .collect()
}

fn agent_status_rank(status: &str) -> u8 {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" | "active" => 0,
        "queued" | "pending" | "starting" => 1,
        "error" | "failed" => 2,
        "idle" | "suspended" => 3,
        _ => 4,
    }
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

/// Builds a map from GPU id / device id -> friendly hostname from `/v1/gpus`.
pub(crate) fn build_gpu_host_map(gpus: &[Gpu]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for g in gpus {
        let friendly = if !g.device_name.trim().is_empty() {
            g.device_name.trim().to_string()
        } else if let Some((h, _)) = g.id.split_once(':') {
            h.trim().to_string()
        } else if !g.device_id.trim().is_empty() {
            g.device_id.trim().to_string()
        } else {
            continue;
        };
        if !g.id.trim().is_empty() {
            map.insert(g.id.trim().to_string(), friendly.clone());
        }
        if !g.device_id.trim().is_empty() {
            map.insert(g.device_id.trim().to_string(), friendly);
        }
    }
    map
}

fn resolve_gpu_host(raw_gpu: &str, raw_device: &str, raw_worker: &str, map: &HashMap<String, String>) -> (String, String) {
    let resolved = map
        .get(raw_gpu)
        .or_else(|| map.get(raw_device))
        .cloned()
        .or_else(|| {
            if !raw_worker.is_empty() {
                Some(raw_worker.to_string())
            } else if let Some((h, _)) = raw_gpu.split_once(':') {
                if !h.trim().is_empty() {
                    Some(h.trim().to_string())
                } else {
                    None
                }
            } else if !raw_gpu.is_empty() {
                Some(raw_gpu.to_string())
            } else if !raw_device.is_empty() {
                Some(raw_device.to_string())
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

pub(crate) fn parse_gpu_runs(
    body: &Value,
    gpu_map: &HashMap<String, String>,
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
            let device = first_str(v, &["device", "device_id", "deviceId", "machine"]);
            let worker = first_str(
                v,
                &[
                    "worker",
                    "worker_node",
                    "workerNode",
                    "hostname",
                    "host",
                    "device_name",
                    "deviceName",
                ],
            );
            let (gpu, host) = resolve_gpu_host(&gpu_id, &device, &worker, gpu_map);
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
                        "https://factory.hanzo.ai/{}/{}/actions/runs/{id}",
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
pub(crate) async fn fetch_agents_from_seams(
    seams: &[(String, Seam)],
) -> (Vec<AgentSession>, Vec<String>) {
    let mut set = tokio::task::JoinSet::new();
    let query = vec!["limit=50".to_string()];
    for (idx, (account, seam)) in seams.iter().enumerate() {
        let acct = account.clone();
        let q = query.clone();
        let seam_clone = clone_seam_for_read(seam);
        set.spawn(async move {
            let res = get_json_with_fallback(
                &seam_clone,
                "/v1/agents/sessions",
                Some("/v1/agent/sessions"),
                &q,
            )
            .await
            .map(|v| parse_agent_sessions(&v, &acct));
            (idx, acct, res)
        });
    }
    let mut all = Vec::new();
    let mut errs = Vec::new();
    while let Some(Ok((idx, acct, res))) = set.join_next().await {
        match res {
            Ok(rows) => all.extend(rows),
            Err(e) if idx == 0 => errs.push(format!("agents({acct}): {e}")),
            Err(_) => {}
        }
    }
    (dedup_sort_agents(all), errs)
}

/// Concurrent multi-account fetch of managed GPU jobs + GPU inventory host map.
pub(crate) async fn fetch_gpu_runs_from_seams(
    seams: &[(String, Seam)],
) -> (Vec<GpuRun>, Vec<Gpu>, Vec<String>) {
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
            let gpus = gpus_res
                .ok()
                .and_then(|v| gpu::decode_gpus(&v).ok())
                .unwrap_or_default();
            let host_map = build_gpu_host_map(&gpus);
            let runs = runs_res.map(|v| parse_gpu_runs(&v, &host_map, &acct));
            (idx, acct, gpus, runs)
        });
    }
    let mut all_runs = Vec::new();
    let mut all_gpus = Vec::new();
    let mut seen_gpus = HashSet::new();
    let mut errs = Vec::new();
    while let Some(Ok((idx, acct, gpus, runs_res))) = set.join_next().await {
        for g in gpus {
            if seen_gpus.insert(g.id.clone()) {
                all_gpus.push(g);
            }
        }
        match runs_res {
            Ok(rows) => all_runs.extend(rows),
            Err(e) if idx == 0 => errs.push(format!("gpu-runs({acct}): {e}")),
            Err(_) => {}
        }
    }
    (dedup_sort_gpu_runs(all_runs), all_gpus, errs)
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
    let ((agents, agent_errs), (gpu_runs, _gpus, gpu_errs), factory) = tokio::join!(
        fetch_agents_from_seams(&seams),
        fetch_gpu_runs_from_seams(&seams),
        fetch_factory_from_seam(primary_seam),
    );
    let mut errors = Vec::new();
    errors.extend(agent_errs);
    errors.extend(gpu_errs);
    if let Some(ref e) = factory.error {
        errors.push(format!("factory: {e}"));
    }
    CloudSnapshot {
        agents,
        gpu_runs,
        factory,
        errors,
    }
}

/// Fetches fleet machines across all live signed-in accounts (`/v1/machines` ->
/// `/v1/devices`, `/v1/agents/targets` -> `/v1/agent/targets`, `/v1/gpus`).
pub(crate) async fn fetch_machines_summary(cfg: &mut Config) -> Result<MachinesSummary, String> {
    let mut cfg_linked = cfg.clone();
    let mut cfg_fleet = cfg.clone();
    let seams = Seam::open_all(cfg, DEFAULT_BRAND)
        .await
        .map_err(|e| status::opened(&e))?;
    let (linked_res, fleet_res, (_runs, gpus, gpu_errs)) = tokio::join!(
        compute::fetch_linked_all(&mut cfg_linked),
        compute::fetch_fleet_all(&mut cfg_fleet),
        fetch_gpu_runs_from_seams(&seams),
    );
    let mut errors = Vec::new();
    let linked = match linked_res {
        Ok(v) => v,
        Err(e) => {
            errors.push(format!("machines: {e}"));
            Vec::new()
        }
    };
    let targets = match fleet_res {
        Ok(v) => v,
        Err(e) => {
            errors.push(format!("targets: {e}"));
            Vec::new()
        }
    };
    errors.extend(gpu_errs);
    if linked.is_empty() && targets.is_empty() && gpus.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(MachinesSummary {
        linked,
        targets,
        gpus,
        errors,
    })
}

/// Builds the unified `9 Agents` row list from local census agents + cloud
/// agent sessions + managed GPU jobs.
pub(crate) fn combine_agent_rows(
    census: &CensusSnapshot,
    cloud_agents: &[AgentSession],
    gpu_runs: &[GpuRun],
) -> Vec<AgentRow> {
    let mut out = Vec::new();
    for local in local_agents_from_census(census) {
        out.push(AgentRow::Agent(local));
    }
    for s in cloud_agents {
        out.push(AgentRow::Agent(s.clone()));
    }
    for r in gpu_runs {
        out.push(AgentRow::GpuRun(r.clone()));
    }
    out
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
                {"id": "gpu_gb10_1", "device_id": "dev_dgx", "device_name": "dgx", "name": "NVIDIA GB10"},
                {"id": "gpu_rtx_1", "device_id": "dev_evo", "device_name": "evo", "name": "AMD Strix Halo"}
            ]
        }))
        .unwrap();
        let map = build_gpu_host_map(&gpus);
        let body = json!({
            "runs": [
                {"id": "run_done", "status": "completed", "gpu": "gpu_gb10_1", "created_at": "2027-01-01T12:00:00Z", "zoo_family": "zen7"},
                {"id": "run_q", "status": "queued", "gpu": "gpu_rtx_1", "created_at": "2027-01-01T10:00:00Z", "study_id": "s1"},
                {"id": "run_live", "status": "running", "gpu": "gpu_gb10_1", "attempt": 2, "created_at": "2027-01-01T09:00:00Z", "type": "research.bench"}
            ]
        });
        let runs = dedup_sort_gpu_runs(parse_gpu_runs(&body, &map, "hanzo/z"));
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["run_live", "run_q", "run_done"]);
        assert_eq!(runs[0].gpu, "dgx");
        assert_eq!(runs[0].host, "dgx");
        assert_eq!(runs[0].attempt, 2);
        assert_eq!(runs[1].gpu, "evo");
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

        assert!(validated_http_url("https://factory.hanzo.ai/hanzoai/cli/actions/runs/1").is_some());
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://factory.hanzo.ai/a b",
            "https://factory.hanzo.ai/org/repo\ninjected",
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
            "https://factory.hanzo.ai/hanzo%20ai/my%20repo/actions/runs/9"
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
            "https://factory.hanzo.ai/hanzoai/cli/actions/runs/77"
        );
        assert!(snap.runners_fault.is_some());
        let _ = srv.await;
    }

    #[tokio::test]
    async fn multi_account_agents_isolates_secondary_account_failure() {
        let (url_ok, srv_ok) = spawn_one_shot_http(vec![(
            "GET /v1/agents/sessions",
            "200 OK",
            json!({"sessions": [{"id": "sess_primary", "status": "running", "agent": "agy", "host": "ra"}]}).to_string(),
        )])
        .await;
        let (url_bad, srv_bad) = spawn_one_shot_http(vec![(
            "GET /v1/agents/sessions",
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
        let (agents, errs) = fetch_agents_from_seams(&seams).await;
        assert!(errs.is_empty(), "secondary error must not poison primary: {errs:?}");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].id, "sess_primary");
        assert_eq!(agents[0].account, "hanzo/z");
        let _ = tokio::join!(srv_ok, srv_bad);
    }
}
