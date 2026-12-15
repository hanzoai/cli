//! The console's home: compute, the way sparkDash shows a DGX Spark.
//!
//! One data model for every machine on the page. This machine is read locally
//! every two seconds by a [`Sampler`]; its siblings are the org's run-targets
//! (`GET /v1/agent/targets`), each carrying the SAME `spec` + `metrics` its own
//! heartbeat sent — the rows platform.hanzo.ai draws — and every other machine
//! the person has linked (`GET /v1/machines`), which has no reading but is on
//! the page, online or not. Networks are the org's zero-trust overlay
//! (`GET /v1/network`); accounts are the identities this CLI holds. While the
//! console is open the machine beats, so it is on the platform too.
//!
//! Graphs follow sparkDash: the last 30 samples, GPU util and temperature, CPU
//! temperature, memory, decode and prefill tokens/s. A reading nobody gave is
//! `—`, never 0.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
    Frame,
};
use serde::Deserialize;

mod panels;
use panels::{render_charts, render_machines, render_side, render_top};

#[cfg(test)]
mod tests;

use crate::commands::product::Seam;
use crate::commands::{network, status};
use crate::config::Config;
use crate::iam::{paths, store};
use hanzo_gen::context::{self, Gpu, Machine, Metrics, Spec};
use hanzo_gen::sample::Sampler;
use hanzo_gen::{target, Root};

/// How often this machine's local CPU/GPU gauges sample in-memory.
const TICK: Duration = Duration::from_secs(2);
/// Slow cloud reconcile interval (local state + mesh peers push via hanzod SSE).
const FLEET: Duration = Duration::from_secs(30);
const NET_EVERY: u64 = 3;
/// How long one cloud read may take before the page says so.
const PATIENCE: Duration = Duration::from_secs(10);
/// Points kept per series: twenty minutes of this machine at one every two seconds.
const POINTS: usize = 600;
/// Points an inline sparkline draws.
const TAIL: usize = 16;

/// A run-target as `GET /v1/agent/targets` answers it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub host: String,
    pub spec: Spec,
    pub metrics: Metrics,
    pub metrics_at: Option<String>,
}

/// One zero-trust network as `GET /v1/network` answers it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub status: String,
    pub nodes: i64,
}

/// One linked machine as `GET /v1/machines` answers it: a device the person
/// linked, whether or not it beats as a run-target.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Linked {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub state: String,
    pub os: String,
    pub arch: String,
    #[serde(default)]
    pub gpu_model: Option<String>,
    pub last_seen: Option<String>,
}

impl Linked {
    /// Merges another discovery record for the same host without losing
    /// non-empty OS/arch/GPU telemetry or live online state.
    fn online_or_merge(&mut self, other: &Linked, other_is_newer: bool) {
        if other.state == "online" {
            self.state = "online".into();
        }
        if other_is_newer {
            if !other.id.is_empty() {
                self.id = other.id.clone();
            }
            if other.last_seen.is_some() {
                self.last_seen = other.last_seen.clone();
            }
        }
        if self.os.is_empty() && !other.os.is_empty() {
            self.os = other.os.clone();
        }
        if self.arch.is_empty() && !other.arch.is_empty() {
            self.arch = other.arch.clone();
        }
        if self.gpu_model.as_deref().is_none_or(str::is_empty)
            && other.gpu_model.as_deref().is_some_and(|s| !s.is_empty())
        {
            self.gpu_model = other.gpu_model.clone();
        }
    }
}

/// Normalizes `(os, arch)` deterministically into canonical OCI/Go labels so
/// Rust (`macos`/`aarch64`, `linux`/`x86_64`) and Go/k3s (`darwin`/`arm64`,
/// `linux`/`amd64`) sources always match.
pub(crate) fn canonical_os_arch(os: &str, arch: &str) -> (String, String) {
    let norm_os = match os.trim().to_ascii_lowercase().as_str() {
        "macos" | "osx" | "darwin" => "darwin".to_string(),
        "linux" => "linux".to_string(),
        "windows" | "win32" => "windows".to_string(),
        other => other.to_string(),
    };
    let norm_arch = match arch.trim().to_ascii_lowercase().as_str() {
        "aarch64" | "arm64" => "arm64".to_string(),
        "x86_64" | "amd64" => "amd64".to_string(),
        other => other.to_string(),
    };
    (norm_os, norm_arch)
}

/// One local inference model (either currently loaded in a local server or
/// available on disk in `hanzod`'s catalog).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelRow {
    pub id: String,
    pub loaded: bool,
    pub port: Option<u16>,
    pub size_gib: Option<f64>,
}

/// Counts a machine has or may schedule, as its hanzod's mesh card states them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Capacity {
    pub gpus: u64,
    pub cpus: u64,
    pub memory_bytes: u64,
}

/// Where a machine's hanzod answers, what its capacity policy lets
/// schedulers use now (`effective`), and the machine as detected (`physical`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Caps {
    pub host: String,
    pub effective: Capacity,
    pub physical: Capacity,
}

impl Caps {
    /// True while the policy holds back a GPU the machine has.
    pub fn gpu_off(&self) -> bool {
        self.physical.gpus > 0 && self.effective.gpus == 0
    }

    /// What the policy holds back, as `cpu 8/16` and `mem 48/128G`; `full` when nothing.
    pub fn held(&self) -> String {
        let (e, p) = (self.effective, self.physical);
        let mut parts = Vec::new();
        if e.cpus < p.cpus {
            parts.push(format!("cpu {}/{}", e.cpus, p.cpus));
        }
        if e.memory_bytes < p.memory_bytes {
            parts.push(format!(
                "mem {}/{}G",
                e.memory_bytes >> 30,
                p.memory_bytes >> 30
            ));
        }
        if parts.is_empty() {
            "full".into()
        } else {
            parts.join(" ")
        }
    }
}

/// What the background reader sends the page.
pub enum Update {
    Local(Box<Machine>),
    Fleet(Result<Vec<Target>, String>),
    Linked(Result<Vec<Linked>, String>),
    ClusterNodes(Vec<Linked>),
    /// Every mesh card's capacity, by lowercase hostname.
    Caps(HashMap<String, Caps>),
    /// The answer to a GPU toggle: the machine's capacity after it and whether
    /// the GPU is now available, or why it did not change.
    Gpu {
        key: String,
        label: String,
        result: Result<(Caps, bool), String>,
    },
    Models(Vec<ModelRow>),
    Networks(Result<Vec<Network>, String>),
    Accounts {
        active: Option<String>,
        all: Vec<String>,
        api: String,
    },
}

/// One machine on the page: this one, or a sibling.
#[derive(Debug, Clone, Default)]
pub struct Unit {
    pub key: String,
    pub label: String,
    pub local: bool,
    pub online: bool,
    /// Unix seconds of the reading; `None` for this machine (it is now).
    pub at: Option<i64>,
    pub spec: Spec,
    pub metrics: Metrics,
}

/// The series sparkDash draws, newest last.
#[derive(Debug, Clone, Default)]
pub struct History {
    last: Option<i64>,
    pub gpu: VecDeque<f64>,
    pub cpu: VecDeque<f64>,
    pub gpu_temp: VecDeque<f64>,
    pub cpu_temp: VecDeque<f64>,
    pub mem: VecDeque<f64>,
    pub swap: VecDeque<f64>,
    pub decode: VecDeque<f64>,
    pub prefill: VecDeque<f64>,
}

impl History {
    fn push(&mut self, spec: &Spec, m: &Metrics) {
        let put = |q: &mut VecDeque<f64>, v: Option<f64>| {
            if let Some(v) = v.filter(|v| v.is_finite()) {
                q.push_back(v);
                while q.len() > POINTS {
                    q.pop_front();
                }
            }
        };
        put(
            &mut self.gpu,
            (!spec.gpus.is_empty()).then_some(m.gpu_util * 100.0),
        );
        put(&mut self.cpu, m.cpu_util.map(|c| c * 100.0));
        put(&mut self.gpu_temp, m.gpu_temp);
        put(&mut self.cpu_temp, m.cpu_temp);
        put(&mut self.mem, mem_pct(spec, m));
        put(&mut self.swap, swap_pct(m));
        put(&mut self.decode, m.decode);
        put(&mut self.prefill, m.prefill);
    }
}

/// Where a cloud read stands.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Reading {
    #[default]
    Pending,
    Ok,
    Failed(String),
}

/// The compute page's state.
#[derive(Default)]
pub struct Board {
    pub host: String,
    pub local: Option<Machine>,
    pub targets: Vec<Target>,
    pub fleet: Reading,
    pub linked: Vec<Linked>,
    pub links: Reading,
    pub cluster_nodes: Vec<Linked>,
    pub caps: HashMap<String, Caps>,
    /// A line for the status bar, taken by the page once shown.
    pub notice: Option<String>,
    pub models: Vec<ModelRow>,
    pub models_state: Reading,
    pub networks: Vec<Network>,
    pub net: Reading,
    pub account: Option<String>,
    pub accounts: Vec<String>,
    pub api: String,
    pub history: HashMap<String, History>,
    pub selected: usize,
    pub panes: Panes,
    /// The live filter (`/`): narrows machines, workloads and models together.
    pub filter: String,
    /// What runs on this host, pods first among equals; the page ranks it by CPU.
    pub top: Vec<TopRow>,
    rx: Option<Receiver<Update>>,
    tx: Option<Sender<Update>>,
}

/// One running thing in the workloads panel under the machines.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TopRow {
    pub name: String,
    pub kind: String,
    pub host: String,
    pub status: String,
    pub cpu: f32,
    pub mem: f32,
    pub bad: bool,
}

/// What the person has sized by hand: chart rows and the side column's share
/// of the width. Dragging a border or pressing +/- and </> changes them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Panes {
    pub charts: u16,
    pub side: u16,
    drag: Option<Handle>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    Charts,
    Side,
}

impl Default for Panes {
    fn default() -> Self {
        Panes {
            charts: CHART_ROWS,
            side: SIDE_PCT,
            drag: None,
        }
    }
}

/// Sparkline rows per chart: four, the height of a block of core bars.
const CHART_ROWS: u16 = 4;
/// Side column's share of the width.
const SIDE_PCT: u16 = 32;

/// Where the page's parts land for an area and a board.
pub struct Grid {
    pub unit: Rect,
    pub cores: Rect,
    pub charts: Rect,
    pub machines: Rect,
    pub top: Rect,
    pub side: Rect,
    pub per_row: usize,
}

pub fn grid(area: Rect, board: &Board, units: &[Unit]) -> Grid {
    let cores = units
        .get(board.selected)
        .and_then(|u| u.metrics.cores.as_ref())
        .map(|c| c.len())
        .unwrap_or(0);
    let per_row = (area.width.saturating_sub(2) as usize / CORE_CELL).max(1);
    let cores_h = if cores == 0 {
        0
    } else {
        cores.div_ceil(per_row) as u16 + 2
    };
    // The charts keep their sized height; the table takes what is left and
    // scrolls. On a short terminal the charts shrink, then vanish.
    let unit_h: u16 = if units
        .get(board.selected)
        .is_some_and(|u| u.metrics.model.is_some())
    {
        9
    } else {
        8
    };
    let room = area.height.saturating_sub(unit_h + cores_h + 5);
    let charts_h = match (board.panes.charts + 2).min(room) {
        h if h < 4 => 0,
        h => h,
    };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(unit_h),
            Constraint::Length(cores_h),
            Constraint::Length(charts_h),
            Constraint::Min(5),
        ])
        .split(area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(100 - board.panes.side),
            Constraint::Percentage(board.panes.side),
        ])
        .split(rows[3]);
    // Machines take the rows they need; the workloads panel takes the rest
    // when there is room for it, otherwise the table keeps the whole column.
    let left = cols[0];
    let (machines, top) = if left.height >= 12 {
        let want = (board.visible(units).len() as u16 + 3).clamp(5, left.height - 5);
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(want), Constraint::Min(5)])
            .split(left);
        (parts[0], parts[1])
    } else {
        (left, Rect::new(left.x, left.bottom(), left.width, 0))
    };
    Grid {
        unit: rows[0],
        cores: rows[1],
        charts: rows[2],
        machines,
        top,
        side: cols[1],
        per_row,
    }
}

impl Board {
    /// A board fed by a background reader on the current tokio runtime. Without a
    /// runtime (a unit test) it is a board nobody feeds.
    pub fn start() -> Board {
        let (tx, rx) = channel();
        let answers = tx.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let local = tx.clone();
            handle.spawn(async move {
                let mut sampler = Sampler::new();
                while local
                    .send(Update::Local(Box::new(sampler.machine().await)))
                    .is_ok()
                {
                    tokio::time::sleep(TICK).await;
                }
            });
            let local_probe = tx.clone();
            handle.spawn(async move {
                // Subscribe to hanzod's coalesced SSE stream (`GET /v1/events`) for
                // instant model + mesh peer updates with zero polling. Falls back to
                // bounded probing only if an older hanzod does not expose /v1/events.
                stream_hanzod_events(local_probe).await;
            });
            handle.spawn(async move {
                let mut cfg = Config::load(None).unwrap_or_default();
                let held = store::list(&cfg, paths::DEFAULT_BRAND);
                let active = store::active(&cfg, paths::DEFAULT_BRAND);
                let api = network::active(&cfg).api.trim_end_matches('/').to_string();
                let _ = tx.send(Update::Accounts {
                    active: active.as_ref().map(|i| format!("{}/{}", i.owner, i.name)),
                    all: held
                        .iter()
                        .map(|i| format!("{}/{}", i.owner, i.name))
                        .collect(),
                    api: api.clone(),
                });
                let root = Root::user();
                let _beat = root.as_ref().filter(|_| active.is_some()).map(|root| {
                    target::beat(
                        crate::commands::dev::Store::host(cfg.clone()),
                        root,
                        paths::DEFAULT_BRAND,
                        &api,
                        &context::machine_id(root),
                        &context::hostname(root),
                    )
                });
                for tick in 0u64.. {
                    if tick % NET_EVERY == 0
                        && tx.send(Update::Networks(networks(&mut cfg).await)).is_err()
                    {
                        break;
                    }
                    if tx.send(Update::Fleet(fleet(&mut cfg).await)).is_err()
                        || tx.send(Update::Linked(linked(&mut cfg).await)).is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(FLEET).await;
                }
            });
        }
        let host = Root::user()
            .map(|r| context::hostname(&r))
            .unwrap_or_default();
        Board {
            host,
            rx: Some(rx),
            tx: Some(answers),
            ..Default::default()
        }
    }

    /// Take everything the reader has sent since the last frame.
    pub fn poll(&mut self) {
        let updates: Vec<Update> = match &self.rx {
            Some(rx) => rx.try_iter().collect(),
            None => return,
        };
        for u in updates {
            self.apply(u);
        }
    }

    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Local(m) => {
                self.history
                    .entry("local".into())
                    .or_default()
                    .push(&m.spec, &m.metrics);
                self.local = Some(*m);
            }
            Update::Fleet(Ok(targets)) => {
                for t in &targets {
                    let at = seen(t);
                    let h = self.history.entry(t.id.clone()).or_default();
                    if at.is_some() && at != h.last {
                        h.last = at;
                        h.push(&t.spec, &t.metrics);
                    }
                }
                self.targets = targets;
                self.fleet = Reading::Ok;
            }
            Update::Fleet(Err(e)) => self.fleet = Reading::Failed(e),
            Update::Linked(Ok(l)) => {
                self.linked = l;
                self.links = Reading::Ok;
            }
            Update::Linked(Err(e)) => self.links = Reading::Failed(e),
            Update::ClusterNodes(nodes) => self.cluster_nodes = nodes,
            Update::Caps(caps) => self.caps = caps,
            Update::Gpu { key, label, result } => match result {
                Ok((caps, on)) => {
                    self.caps.insert(key, caps);
                    let state = if on { "available" } else { "offline" };
                    self.notice = Some(format!("✓ {label}: GPU {state}"));
                }
                Err(e) => self.notice = Some(format!("✗ {label}: {e}")),
            },
            Update::Models(models) => {
                self.models = models;
                self.models_state = Reading::Ok;
            }
            Update::Networks(Ok(n)) => {
                self.networks = n;
                self.net = Reading::Ok;
            }
            Update::Networks(Err(e)) => self.net = Reading::Failed(e),
            Update::Accounts { active, all, api } => {
                self.account = active;
                self.accounts = all;
                self.api = api;
            }
        }
        self.selected = self.selected.min(self.units().len().saturating_sub(1));
    }

    /// Every machine, this one first: its own live reading stands in for its
    /// target row, then the online siblings, GPU machines before the rest. A
    /// linked machine that is not a target is on the page too, with no reading.
    pub fn units(&self) -> Vec<Unit> {
        let mut out = Vec::new();
        let mine = self.targets.iter().find(|t| t.host == self.host);
        if let Some(m) = &self.local {
            out.push(Unit {
                key: "local".into(),
                label: self.host.clone(),
                local: true,
                online: true,
                at: None,
                spec: m.spec.clone(),
                metrics: m.metrics.clone(),
            });
        }
        // One row per machine: a host re-registered under a second target keeps
        // only its newest reading.
        let mut newest: HashMap<&str, &Target> = HashMap::new();
        for t in &self.targets {
            let key = if t.host.is_empty() {
                t.id.as_str()
            } else {
                t.host.as_str()
            };
            if newest.get(key).is_none_or(|n| seen(n) < seen(t)) {
                newest.insert(key, t);
            }
        }
        let mut rest: Vec<Unit> = newest
            .into_values()
            .filter(|t| {
                self.local.is_none() || mine.map(|m| m.host.as_str()) != Some(t.host.as_str())
            })
            .map(|t| Unit {
                key: t.id.clone(),
                label: if t.label.is_empty() {
                    t.host.clone()
                } else {
                    t.label.clone()
                },
                local: false,
                online: t.status == "online",
                at: seen(t),
                spec: t.spec.clone(),
                metrics: t.metrics.clone(),
            })
            .collect();
        // One row per linked name; merge fields from cloud linked + local LAN
        // mesh + k3s nodes so freshest status, canonical os/arch, and detected
        // GPU model are preserved regardless of arrival order.
        let mut links: HashMap<String, Linked> = HashMap::new();
        for l in self.linked.iter().chain(self.cluster_nodes.iter()) {
            let key = l.name.to_lowercase();
            let (norm_os, norm_arch) = canonical_os_arch(&l.os, &l.arch);
            let mut incoming = l.clone();
            incoming.os = norm_os;
            incoming.arch = norm_arch;
            match links.get_mut(&key) {
                None => {
                    links.insert(key, incoming);
                }
                Some(prev) => {
                    let newer = linked_at(prev) < linked_at(&incoming);
                    prev.online_or_merge(&incoming, newer);
                }
            }
        }
        // A link named `<host>-hanzod` or `<host>-queue` is a daemon's seat on
        // that host, not a machine: it folds into the host's row and keeps it
        // online, or stands in for a host that has no row of its own.
        let mut seats: HashMap<String, (bool, Option<i64>, Linked)> = HashMap::new();
        let mut machines: Vec<Linked> = Vec::new();
        for (key, l) in links {
            match seat(&key) {
                Some(host) => {
                    let host_key = host.to_string();
                    let entry = seats
                        .entry(host_key)
                        .or_insert_with(|| (false, None, l.clone()));
                    entry.0 |= l.state == "online";
                    entry.1 = entry.1.max(linked_at(&l));
                    if entry.2.gpu_model.is_none() && l.gpu_model.is_some() {
                        entry.2.gpu_model = l.gpu_model.clone();
                    }
                    if entry.2.os.is_empty() && !l.os.is_empty() {
                        entry.2.os = l.os.clone();
                    }
                    if entry.2.arch.is_empty() && !l.arch.is_empty() {
                        entry.2.arch = l.arch.clone();
                    }
                }
                None => machines.push(l),
            }
        }
        // Index non-seat machines by lowercase name so fleet targets can
        // backfill missing GPU/OS/arch from LAN mesh/linked records.
        let by_name: HashMap<String, &Linked> = machines
            .iter()
            .map(|l| (l.name.to_lowercase(), l))
            .collect();
        for u in rest.iter_mut() {
            let key = u.label.to_lowercase();
            let (norm_os, norm_arch) = canonical_os_arch(&u.spec.os, &u.spec.arch);
            u.spec.os = norm_os;
            u.spec.arch = norm_arch;
            if let Some((online, at, seat_link)) = seats.get(&key) {
                u.online |= *online;
                u.at = u.at.max(*at);
                if u.spec.gpus.is_empty() {
                    if let Some(model) = seat_link.gpu_model.as_deref().filter(|s| !s.is_empty()) {
                        u.spec.gpus.push(Gpu {
                            vendor: String::new(),
                            model: model.to_string(),
                            memory: 0,
                        });
                    }
                }
            }
            if let Some(l) = by_name.get(&key) {
                u.online |= l.state == "online";
                u.at = u.at.max(linked_at(l));
                if u.spec.os.is_empty() && !l.os.is_empty() {
                    u.spec.os = l.os.clone();
                }
                if u.spec.arch.is_empty() && !l.arch.is_empty() {
                    u.spec.arch = l.arch.clone();
                }
                if u.spec.gpus.is_empty() {
                    if let Some(model) = l.gpu_model.as_deref().filter(|s| !s.is_empty()) {
                        u.spec.gpus.push(Gpu {
                            vendor: String::new(),
                            model: model.to_string(),
                            memory: 0,
                        });
                    }
                }
            }
        }
        let hosts: HashSet<String> = std::iter::once(self.host.to_lowercase())
            .chain(rest.iter().map(|u| u.label.to_lowercase()))
            .chain(machines.iter().map(|l| l.name.to_lowercase()))
            .collect();
        for (host, (_, _, l)) in &seats {
            if !hosts.contains(host) {
                machines.push(l.clone());
            }
        }
        let on_page = |name: &str| {
            let name = name.to_lowercase();
            self.host.to_lowercase() == name || rest.iter().any(|u| u.label.to_lowercase() == name)
        };
        let mut more: Vec<Unit> = machines
            .into_iter()
            .filter(|l| !on_page(&l.name))
            .map(|l| {
                let label = seat(&l.name).unwrap_or(&l.name).to_string();
                let seat_entry = seats.get(&label.to_lowercase());
                let (os, arch) = canonical_os_arch(
                    if l.os.is_empty() {
                        seat_entry.map(|s| s.2.os.as_str()).unwrap_or("")
                    } else {
                        &l.os
                    },
                    if l.arch.is_empty() {
                        seat_entry.map(|s| s.2.arch.as_str()).unwrap_or("")
                    } else {
                        &l.arch
                    },
                );
                let gpu_model = l
                    .gpu_model
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        seat_entry.and_then(|s| s.2.gpu_model.as_deref().filter(|g| !g.is_empty()))
                    });
                let gpus = gpu_model
                    .map(|model| {
                        vec![Gpu {
                            vendor: String::new(),
                            model: model.to_string(),
                            memory: 0,
                        }]
                    })
                    .unwrap_or_default();
                Unit {
                    key: l.id.clone(),
                    label,
                    local: false,
                    online: l.state == "online" || seat_entry.is_some_and(|s| s.0),
                    at: linked_at(&l).max(seat_entry.and_then(|s| s.1)),
                    spec: Spec {
                        os,
                        arch,
                        gpus,
                        ..Default::default()
                    },
                    metrics: Metrics::default(),
                }
            })
            .collect();
        rest.append(&mut more);
        rest.sort_by(|a, b| {
            (
                !a.online,
                a.spec.gpus.is_empty(),
                a.label.as_str(),
                std::cmp::Reverse(a.at),
            )
                .cmp(&(
                    !b.online,
                    b.spec.gpus.is_empty(),
                    b.label.as_str(),
                    std::cmp::Reverse(b.at),
                ))
        });
        out.extend(rest);
        out
    }

    /// `g`: flips the selected machine's GPU between available and offline on
    /// its hanzod (see [`flip_gpu`]). Returns the line to show now; the answer
    /// arrives as a notice.
    pub fn toggle_gpu(&mut self) -> String {
        let units = self.units();
        let Some(u) = units.get(self.selected) else {
            return "no machine selected".into();
        };
        let key = u.label.to_lowercase();
        let label = u.label.clone();
        let Some(caps) = self.caps.get(&key).cloned() else {
            return format!("{label}: not on the hanzod mesh");
        };
        if caps.physical.gpus == 0 {
            return format!("{label}: no GPU");
        }
        let (Some(tx), Ok(rt)) = (self.tx.clone(), tokio::runtime::Handle::try_current()) else {
            return format!("{label}: the console is not reading machines");
        };
        let line = format!("→ {label}: switching GPU…");
        rt.spawn(async move {
            let mut cfg = Config::load(None).unwrap_or_default();
            let bearer = crate::commands::daemon::bearer(&mut cfg)
                .await
                .unwrap_or_default();
            let url = format!(
                "http://{}/v1/node/capacity",
                authority(&caps.host, HANZOD_PORT)
            );
            let result = flip_gpu(&url, &bearer)
                .await
                .map(|(effective, physical, on)| {
                    (
                        Caps {
                            host: caps.host,
                            effective,
                            physical,
                        },
                        on,
                    )
                });
            let _ = tx.send(Update::Gpu { key, label, result });
        });
        line
    }

    /// Indices of the machines that match the filter, in list order.
    pub fn visible(&self, units: &[Unit]) -> Vec<usize> {
        let q = self.filter.trim().to_ascii_lowercase();
        units
            .iter()
            .enumerate()
            .filter(|(_, u)| {
                q.is_empty()
                    || [
                        u.label.as_str(),
                        u.spec.os.as_str(),
                        u.spec.arch.as_str(),
                        gpu_name(&u.spec).as_str(),
                        u.metrics.model.as_deref().unwrap_or(""),
                    ]
                    .iter()
                    .any(|f| f.to_ascii_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Moves the selection `by` rows through the visible machines, wrapping.
    pub fn step(&mut self, by: isize) {
        let units = self.units();
        let vis = self.visible(&units);
        if vis.is_empty() {
            return;
        }
        let at = vis.iter().position(|&i| i == self.selected);
        let to = match at {
            Some(p) => (p as isize + by).rem_euclid(vis.len() as isize) as usize,
            None => 0,
        };
        self.selected = vis[to];
    }

    pub fn next(&mut self) {
        self.step(1);
    }

    pub fn previous(&mut self) {
        self.step(-1);
    }

    pub fn first(&mut self) {
        self.step_to(true);
    }

    pub fn last(&mut self) {
        self.step_to(false);
    }

    fn step_to(&mut self, first: bool) {
        let units = self.units();
        let vis = self.visible(&units);
        if let Some(&i) = if first { vis.first() } else { vis.last() } {
            self.selected = i;
        }
    }

    /// Chart rows, by keyboard: `+` and `-`.
    pub fn grow(&mut self, rows: i16) {
        self.panes.charts = (self.panes.charts as i16 + rows).clamp(2, 16) as u16;
    }

    /// Side column share, by keyboard: `<` widens it, `>` narrows it.
    pub fn widen(&mut self, pct: i16) {
        self.panes.side = (self.panes.side as i16 + pct).clamp(15, 60) as u16;
    }

    /// Drag the border under the charts to resize them and the border left of
    /// the side column to widen it; the wheel walks the machine list.
    pub fn mouse(&mut self, m: MouseEvent, area: Rect) {
        let units = self.units();
        let g = grid(area, self, &units);
        let (x, y) = (m.column, m.row);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let under_charts = g.charts.height > 0
                    && (g.charts.bottom().saturating_sub(1)..=g.machines.y).contains(&y);
                let beside =
                    y >= g.machines.y && (g.side.x.saturating_sub(1)..=g.side.x).contains(&x);
                self.panes.drag = if under_charts {
                    Some(Handle::Charts)
                } else if beside {
                    Some(Handle::Side)
                } else {
                    None
                };
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.panes.drag {
                Some(Handle::Charts) => {
                    self.panes.charts = (y as i16 - g.charts.y as i16 - 1).clamp(2, 16) as u16;
                }
                Some(Handle::Side) => {
                    let right = area.right().saturating_sub(x) as u32;
                    self.panes.side = (right * 100 / area.width.max(1) as u32).clamp(15, 60) as u16;
                }
                None => {}
            },
            MouseEventKind::Up(_) => self.panes.drag = None,
            MouseEventKind::ScrollDown => self.next(),
            MouseEventKind::ScrollUp => self.previous(),
            _ => {}
        }
    }
}

/// When a target's reading was taken, from the server-stamped `metricsAt`.
fn seen(t: &Target) -> Option<i64> {
    t.metrics_at
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp())
}

/// When a linked machine was last seen, from the server-stamped `last_seen`.
/// The host a daemon's seat belongs to: `evo-hanzod` → `evo`, `ra-queue` → `ra`.
fn seat(name: &str) -> Option<&str> {
    let (host, role) = name.rsplit_once('-')?;
    matches!(role, "hanzod" | "queue").then_some(host)
}

fn linked_at(l: &Linked) -> Option<i64> {
    l.last_seen
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp())
}

async fn linked(cfg: &mut Config) -> Result<Vec<Linked>, String> {
    let rows = read(cfg, "/v1/machines", "machines").await?;
    Ok(rows
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

async fn fleet(cfg: &mut Config) -> Result<Vec<Target>, String> {
    let rows = read(cfg, "/v1/agent/targets", "targets").await?;
    Ok(rows
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

async fn networks(cfg: &mut Config) -> Result<Vec<Network>, String> {
    let rows = read(cfg, "/v1/network", "networks").await?;
    Ok(rows
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

/// Normalizes model display IDs to the canonical hyphenated `family-version`
/// convention (`zen-7`, `kai-2`, `enso-1`).
pub(super) fn canonical_model_id(raw: &str) -> String {
    let name = raw.trim().rsplit('/').next().unwrap_or("").trim();
    let name = name
        .strip_suffix(".gguf")
        .unwrap_or(name)
        .to_ascii_lowercase();
    if name == "zen7" {
        return "zen-7".to_string();
    }
    if let Some(rest) = name.strip_prefix("zen7-") {
        return format!("zen-7-{rest}");
    }
    // One name per family generation: `kai-2.0`, `kai-1.14` and `zkai-2` are kai-2, kai-1, kai-2.
    if let Some(rest) = name
        .strip_prefix("zkai-")
        .or_else(|| name.strip_prefix("kai-"))
    {
        let major: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !major.is_empty()
            && rest[major.len()..]
                .chars()
                .all(|c| c == '.' || c.is_ascii_digit())
        {
            return format!("kai-{major}");
        }
    }
    name
}

/// Directories `hanzod` scans under the models root that hold no model.
fn is_catalog_noise(id: &str) -> bool {
    matches!(
        id,
        "patches" | "hf" | "lmstudio" | "quarantine" | "speech" | "studio"
    )
}

/// Parses an OpenAI-compatible `/v1/models` payload, dropping the `"default"`
/// alias, normalizing `"zen7"` → `"zen-7"`, mapping Kai's `"kai"` alias and
/// `"zkai-2"` to canonical `"kai-2"`, and collapsing Enso
/// routing tiers (`enso-flash`, `enso-pro`, `enso-max`, `enso-ultra`) into a
/// single `"enso-1"`.
pub(super) fn parse_model_ids(source: &str, body: &serde_json::Value) -> Vec<String> {
    let Some(arr) = body.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = arr
        .iter()
        .filter_map(|item| item.get("id").and_then(|v| v.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    ids.retain(|id| !id.eq_ignore_ascii_case("default"));
    if source == "enso"
        && !ids.is_empty()
        && ids.iter().all(|id| id == "enso" || id.starts_with("enso-"))
    {
        return vec!["enso-1".to_string()];
    }
    for id in &mut ids {
        if source == "kai" && id == "kai" {
            *id = "kai-2".to_string();
        } else {
            *id = canonical_model_id(id);
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Probes local inference ports (`:36900` Zen7, `:8082` Kai, `:8080` Enso) for
/// loaded models plus `hanzod` (`:3690/v1/ai/models`) for available models on disk.
async fn probe_local_models() -> Vec<ModelRow> {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(450))
        .build()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let mut rows: Vec<ModelRow> = Vec::new();
    let mut loaded_ids: HashSet<String> = HashSet::new();

    for (port, src) in [(36900u16, "engine"), (8082u16, "kai"), (8080u16, "enso")] {
        let url = format!("http://127.0.0.1:{port}/v1/models");
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<serde_json::Value>().await {
                    for id in parse_model_ids(src, &val) {
                        if loaded_ids.insert(id.to_lowercase()) {
                            rows.push(ModelRow {
                                id,
                                loaded: true,
                                port: Some(port),
                                size_gib: None,
                            });
                        }
                    }
                }
            }
        }
    }

    // Available models on disk + any hanzod-managed loaded model.
    if let Ok(resp) = client
        .get("http://127.0.0.1:3690/v1/ai/models")
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(arr) = val.get("data").and_then(|v| v.as_array()) {
                    let mut disk: Vec<ModelRow> = Vec::new();
                    for item in arr {
                        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                        if id.is_empty()
                            || id.starts_with("adapters/")
                            || item
                                .get("is_drafter")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                        {
                            continue;
                        }
                        let title = canonical_model_id(id);
                        if is_catalog_noise(&title) {
                            continue;
                        }
                        let canon_id = title.clone();
                        if loaded_ids.contains(&id.to_lowercase())
                            || loaded_ids.contains(&canon_id.to_lowercase())
                        {
                            continue;
                        }
                        let loaded = item
                            .get("loaded")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let size_gib = item
                            .get("size_bytes")
                            .and_then(|v| v.as_u64())
                            .filter(|&b| b > 0)
                            .map(|b| b as f64 / (1024.0 * 1024.0 * 1024.0));
                        disk.push(ModelRow {
                            id: title,
                            loaded,
                            port: if loaded { Some(3690) } else { None },
                            size_gib,
                        });
                    }
                    disk.sort_by(|a, b| {
                        (!a.loaded)
                            .cmp(&(!b.loaded))
                            .then_with(|| {
                                b.size_gib
                                    .unwrap_or(0.0)
                                    .partial_cmp(&a.size_gib.unwrap_or(0.0))
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    for m in disk {
                        if loaded_ids.insert(m.id.to_lowercase()) {
                            rows.push(m);
                        }
                    }
                }
            }
        }
    }

    rows
}

/// How a mesh peer ranks against another report of the same host.
type PeerRank = (bool, bool, u64, u64);

/// Parses `hanzod`'s `/v1/mesh` peer list into deduplicated `Linked` LAN rows
/// (so macOS & Linux LAN siblings such as `ra`, `dbc`/`isis`, `dgx`, `van`
/// appear live in `machines` even when cloud OAuth has expired).
pub(super) fn parse_mesh_peers(val: &serde_json::Value) -> Vec<Linked> {
    let Some(peers) = val.get("peers").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut best: HashMap<String, (PeerRank, Linked)> = HashMap::new();
    for p in peers {
        let hostname = p
            .get("hostname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if hostname.is_empty() {
            continue;
        }
        let addr = p.get("mesh_addr").and_then(|v| v.as_str()).unwrap_or("");
        let mem = p.get("memory_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        let seen_ms = p.get("last_seen_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        let (os, arch) = canonical_os_arch(
            p.get("os").and_then(|v| v.as_str()).unwrap_or(""),
            p.get("arch").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let gpu_model = p
            .get("gpu_model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let state = match p.get("state").and_then(|v| v.as_str()).unwrap_or("") {
            "healthy" | "online" | "active" => "online",
            _ => "offline",
        };
        let last_seen = if seen_ms > 0 {
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(seen_ms as i64)
                .map(|dt| dt.to_rfc3339())
        } else {
            None
        };
        let score = (addr.contains(":3691"), gpu_model.is_some(), mem, seen_ms);
        let key = hostname.to_lowercase();
        if best.get(&key).is_none_or(|(prev, _)| score > *prev) {
            best.insert(
                key,
                (
                    score,
                    Linked {
                        id: format!("mesh:{hostname}"),
                        name: hostname.to_string(),
                        kind: "mesh".into(),
                        state: state.into(),
                        os,
                        arch,
                        gpu_model,
                        last_seen,
                    },
                ),
            );
        }
    }
    let mut out: Vec<Linked> = best.into_values().map(|(_, l)| l).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Reads local `hanzod`'s mesh (`/v1/mesh`, zero cloud auth required): its own
/// card and its live LAN peers'.
async fn probe_mesh() -> Option<serde_json::Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .ok()?;
    let resp = client
        .get("http://127.0.0.1:3690/v1/mesh")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<serde_json::Value>().await.ok()
}

/// hanzod's HTTP port on every machine.
const HANZOD_PORT: u16 = 3690;

/// `host:port`, with an IPv6 host in brackets.
fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Every mesh card (its own and its peers') on hanzod's `/v1/mesh` (`self`) or a
/// `/v1/events` snapshot (`self_card`), as capacity by lowercase hostname. A peer
/// seen at several addresses keeps the card on the mesh port, then the newest;
/// this machine's hanzod answers on loopback.
pub(super) fn parse_mesh_caps(val: &serde_json::Value) -> HashMap<String, Caps> {
    let peers = val
        .get("peers")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .map(|p| (p, false));
    let own = val.get("self").or_else(|| val.get("self_card"));
    let cards = peers.chain(own.filter(|c| c.is_object()).map(|c| (c, true)));
    let mut best: HashMap<String, ((bool, bool, u64), Caps)> = HashMap::new();
    for (card, local) in cards {
        let name = card
            .get("hostname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if name.is_empty() {
            continue;
        }
        let addr = card.get("mesh_addr").and_then(|v| v.as_str()).unwrap_or("");
        let host = if local {
            "127.0.0.1".to_string()
        } else {
            match addr.parse::<std::net::SocketAddr>() {
                Ok(a) => a.ip().to_string(),
                Err(_) => addr.rsplit_once(':').map_or(addr, |(h, _)| h).to_string(),
            }
        };
        if host.is_empty() {
            continue;
        }
        let effective: Capacity = serde_json::from_value(card.clone()).unwrap_or_default();
        let physical = card
            .get("physical")
            .and_then(|p| serde_json::from_value(p.clone()).ok())
            .unwrap_or(effective);
        let rank = (
            local,
            addr.contains(":3691"),
            card.get("last_seen_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        );
        if best.get(&name).is_none_or(|(r, _)| rank > *r) {
            best.insert(
                name,
                (
                    rank,
                    Caps {
                        host,
                        effective,
                        physical,
                    },
                ),
            );
        }
    }
    best.into_iter().map(|(k, (_, c))| (k, c)).collect()
}

/// Flips a machine's GPU between available and offline: reads its hanzod's
/// capacity policy (`GET`), sets the policy's own `gpu`, and puts the whole
/// policy back (`PUT`, which needs the person's bearer). A window still
/// overrides it while active. Returns the capacity after the change and
/// whether the policy now has the GPU available.
pub(super) async fn flip_gpu(
    url: &str,
    bearer: &str,
) -> Result<(Capacity, Capacity, bool), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let unreachable = |e: reqwest::Error| {
        if e.is_connect() || e.is_timeout() {
            "its hanzod does not answer on :3690 (hanzod serves HTTP on loopback unless http_addr says otherwise)".to_string()
        } else {
            e.to_string()
        }
    };
    let cur: serde_json::Value = client
        .get(url)
        .send()
        .await
        .map_err(unreachable)?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    if let Some(e) = cur.get("error").and_then(|v| v.as_str()) {
        return Err(format!("its stored policy does not parse ({e})"));
    }
    let mut policy = cur
        .get("policy")
        .filter(|p| p.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let on = policy.get("gpu").and_then(|v| v.as_bool()) != Some(false);
    policy["gpu"] = serde_json::json!(!on);
    let mut put = client.put(url).json(&policy);
    if !bearer.is_empty() {
        put = put.bearer_auth(bearer);
    }
    let resp = put.send().await.map_err(unreachable)?;
    let status = resp.status();
    let doc: serde_json::Value = resp.json().await.unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err("not signed in for it — `hanzo auth login`".into());
    }
    if !status.is_success() {
        let why = doc.get("error").and_then(|v| v.as_str()).unwrap_or("");
        return Err(format!("{status} {why}").trim().to_string());
    }
    let read = |k: &str| -> Capacity {
        doc.get(k)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    };
    Ok((read("effective"), read("physical"), !on))
}

/// Extracts `(models, peers)` from a `hanzod` `GET /v1/events` SSE snapshot payload.
pub(crate) fn parse_event_snapshot(val: &serde_json::Value) -> (Vec<ModelRow>, Vec<Linked>) {
    let mut rows: Vec<ModelRow> = Vec::new();
    let mut seen_models: HashSet<String> = HashSet::new();

    if let Some(arr) = val.get("loaded").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .map(canonical_model_id)
                .unwrap_or_default();
            if id.is_empty() || id == "default" || !seen_models.insert(id.to_lowercase()) {
                continue;
            }
            let port = item.get("port").and_then(|v| v.as_u64()).map(|p| p as u16);
            rows.push(ModelRow {
                id,
                loaded: true,
                port,
                size_gib: None,
            });
        }
    }

    if let Some(arr) = val.get("disk_models").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let title = canonical_model_id(id);
            if title.is_empty()
                || is_catalog_noise(&title)
                || !seen_models.insert(title.to_lowercase())
            {
                continue;
            }
            let size_gib = item
                .get("size_gib")
                .and_then(|v| v.as_f64())
                .filter(|&g| g > 0.0);
            rows.push(ModelRow {
                id: title,
                loaded: false,
                port: None,
                size_gib,
            });
        }
    }

    let peers = parse_mesh_peers(val);
    (rows, peers)
}

/// Incrementally parses SSE frames from a text buffer, returning complete
/// `(id, event, data)` triples. Ignores SSE comments (`: keepalive`).
pub(crate) fn drain_sse_frames(buf: &mut String) -> Vec<(Option<String>, String, String)> {
    let mut frames = Vec::new();
    while let Some(pos) = buf.find("\n\n").or_else(|| buf.find("\r\n\r\n")) {
        let sep_len = if buf[pos..].starts_with("\r\n\r\n") {
            4
        } else {
            2
        };
        let block = buf[..pos].to_string();
        buf.drain(..pos + sep_len);

        let mut id: Option<String> = None;
        let mut event = "message".to_string();
        let mut data_lines: Vec<String> = Vec::new();
        for raw_line in block.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            if let Some(v) = line.strip_prefix("id:") {
                id = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("event:") {
                event = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data_lines.push(v.trim_start().to_string());
            }
        }
        if !data_lines.is_empty() {
            frames.push((id, event, data_lines.join("\n")));
        }
    }
    frames
}

/// Persistent SSE consumer for `http://127.0.0.1:3690/v1/events` with exponential
/// backoff reconnect and fallback to bounded probing only on older `hanzod` builds.
async fn stream_hanzod_events(tx: std::sync::mpsc::Sender<Update>) {
    let sse_client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    // One-shot initial k3s node snapshot (never polled repeatedly when SSE is active).
    let k3s_nodes = probe_cluster_nodes().await;
    let merge_k3s = |mut peers: Vec<Linked>, k3s: &[Linked]| -> Vec<Linked> {
        let seen_mesh: HashSet<String> = peers.iter().map(|n| n.name.to_lowercase()).collect();
        for n in k3s {
            if !seen_mesh.contains(&n.name.to_lowercase()) {
                peers.push(n.clone());
            }
        }
        peers
    };

    let mut last_event_id: Option<String> = None;
    let mut backoff_secs: u64 = 1;

    loop {
        let mut req = sse_client
            .get("http://127.0.0.1:3690/v1/events")
            .header("Accept", "text/event-stream");
        if let Some(ref id) = last_event_id {
            req = req.header("Last-Event-ID", id);
        }

        match req.send().await {
            Ok(mut resp) if resp.status().is_success() => {
                backoff_secs = 1;
                let mut buf = String::new();
                while let Ok(Some(chunk)) = resp.chunk().await {
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    for (id, event, data) in drain_sse_frames(&mut buf) {
                        if let Some(i) = id {
                            last_event_id = Some(i);
                        }
                        if event == "snapshot" || event == "message" {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&data) {
                                let (models, peers) = parse_event_snapshot(&val);
                                let merged = merge_k3s(peers, &k3s_nodes);
                                if tx.send(Update::Models(models)).is_err()
                                    || tx.send(Update::Caps(parse_mesh_caps(&val))).is_err()
                                    || tx.send(Update::ClusterNodes(merged)).is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            _ => {
                // Fallback for older hanzod daemons without /v1/events or temporary restarts.
                let models = probe_local_models().await;
                let mesh = probe_mesh().await.unwrap_or_default();
                let peers = merge_k3s(parse_mesh_peers(&mesh), &k3s_nodes);
                if tx.send(Update::Models(models)).is_err()
                    || tx.send(Update::Caps(parse_mesh_caps(&mesh))).is_err()
                    || tx.send(Update::ClusterNodes(peers)).is_err()
                {
                    return;
                }
            }
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(15);
    }
}

/// Parses `kubectl get nodes -o json` output into `Linked` LAN cluster rows.
pub(super) fn parse_k3s_nodes(val: &serde_json::Value) -> Vec<Linked> {
    let Some(items) = val.get("items").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|n| {
            let name = n
                .pointer("/metadata/name")
                .and_then(|v| v.as_str())?
                .trim()
                .to_string();
            if name.is_empty() {
                return None;
            }
            let os = n
                .pointer("/status/nodeInfo/operatingSystem")
                .and_then(|v| v.as_str())
                .unwrap_or("linux")
                .to_string();
            let arch = n
                .pointer("/status/nodeInfo/architecture")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let ready = n
                .pointer("/status/conditions")
                .and_then(|v| v.as_array())
                .map(|conds| {
                    conds.iter().any(|c| {
                        c.get("type").and_then(|v| v.as_str()) == Some("Ready")
                            && c.get("status").and_then(|v| v.as_str()) == Some("True")
                    })
                })
                .unwrap_or(false);
            let (os, arch) = canonical_os_arch(&os, &arch);
            Some(Linked {
                id: format!("k3s:{name}"),
                name,
                kind: "k3s".into(),
                state: if ready { "online" } else { "offline" }.into(),
                os,
                arch,
                gpu_model: None,
                last_seen: None,
            })
        })
        .collect()
}

/// Reads local k3s cluster nodes (zero cloud auth required) so LAN siblings
/// (`dgx`, `evo`, `van`) always appear in `machines`.
async fn probe_cluster_nodes() -> Vec<Linked> {
    let call = tokio::process::Command::new("kubectl")
        .args(["get", "nodes", "-o", "json"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(2), call).await else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .map(|v| parse_k3s_nodes(&v))
        .unwrap_or_default()
}

/// One list off the cloud through the one authenticated seam `hanzo status` reads by.
async fn read(cfg: &mut Config, path: &str, key: &str) -> Result<Vec<serde_json::Value>, String> {
    let call = async {
        let seam = Seam::open(cfg, paths::DEFAULT_BRAND)
            .await
            .map_err(|e| format!("{e:#}"))?;
        status::read(&seam, path, key).await
    };
    tokio::time::timeout(PATIENCE, call)
        .await
        .unwrap_or_else(|_| Err(format!("no answer in {}s", PATIENCE.as_secs())))
}

// ---- values -----------------------------------------------------------------

/// Memory in use as a percentage of the machine's RAM.
fn mem_pct(spec: &Spec, m: &Metrics) -> Option<f64> {
    (spec.memory > 0 && m.mem_used > 0).then(|| m.mem_used as f64 * 100.0 / spec.memory as f64)
}

/// Swap in use as a percentage, when the machine has any.
fn swap_pct(m: &Metrics) -> Option<f64> {
    match (m.swap_used, m.swap_total) {
        (Some(used), Some(total)) if total > 0 => Some(used as f64 * 100.0 / total as f64),
        _ => None,
    }
}

/// Whether the GPU shares system memory: it has GPUs and no dedicated VRAM.
pub fn unified(spec: &Spec, m: &Metrics) -> bool {
    !spec.gpus.is_empty() && m.gpu_mem_total.is_none()
}

pub fn gib(bytes: i64) -> String {
    let g = bytes as f64 / (1u64 << 30) as f64;
    if g >= 1024.0 {
        format!("{:.1} TiB", g / 1024.0)
    } else {
        format!("{g:.1} GiB")
    }
}

/// GiB as a bare number, for a list whose last entry names the unit.
fn num(bytes: i64) -> String {
    format!("{:.1}", bytes as f64 / (1u64 << 30) as f64)
}

pub fn rate(bps: f64) -> String {
    const UNITS: [&str; 4] = ["B/s", "KiB/s", "MiB/s", "GiB/s"];
    let mut v = bps;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", UNITS[i])
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub fn tokens(t: f64) -> String {
    if t >= 1000.0 {
        format!("{:.1}k", t / 1000.0)
    } else {
        format!("{t:.1}")
    }
}

pub fn seconds(s: f64) -> String {
    if s < 1.0 {
        format!("{:.0} ms", s * 1000.0)
    } else {
        format!("{s:.2} s")
    }
}

pub fn age(secs: i64) -> String {
    match secs.max(0) {
        s if s < 90 => "now".into(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// The accelerator a row is named by: "GB10", "2× RTX 4090".
fn gpu_name(spec: &Spec) -> String {
    match spec.gpus.first() {
        None => "—".into(),
        Some(g) => {
            let model = product(&g.model);
            let name = if model.is_empty() {
                g.vendor.clone()
            } else {
                model
            };
            if spec.gpus.len() > 1 {
                format!("{}× {name}", spec.gpus.len())
            } else {
                name
            }
        }
    }
}

/// The product in an lspci name: "Advanced Micro Devices, Inc. [AMD/ATI] Strix
/// [Radeon 8060S]" is a "Radeon 8060S", and "… [AMD/ATI] Device 1586" an
/// "AMD/ATI Device 1586". A plain name ("GB10") is itself.
fn product(model: &str) -> String {
    let m = model.trim();
    if let Some(inner) = m
        .strip_suffix(']')
        .and_then(|h| h.rsplit_once('['))
        .map(|(_, p)| p)
    {
        return inner.trim().to_string();
    }
    match m.split_once('[') {
        Some((_, rest)) => rest
            .replace(']', "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        None => m.to_string(),
    }
}

/// A sparkline of the last `width` values, scaled to `max` (or the series' own
/// peak), right-aligned. Under two points there is no line yet.
pub fn spark(values: &VecDeque<f64>, width: usize, max: Option<f64>) -> String {
    const TICKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if values.len() < 2 {
        return " ".repeat(width);
    }
    let tail: Vec<f64> = values
        .iter()
        .skip(values.len().saturating_sub(width))
        .copied()
        .collect();
    let top = max
        .unwrap_or_else(|| tail.iter().copied().fold(0.0, f64::max))
        .max(f64::EPSILON);
    let line: String = tail
        .iter()
        .map(|v| TICKS[((v / top).clamp(0.0, 1.0) * 7.0).round() as usize])
        .collect();
    format!("{}{line}", " ".repeat(width - tail.len()))
}

pub fn bar(frac: f64, width: usize) -> String {
    let filled = ((frac.clamp(0.0, 1.0)) * width as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

// ---- colors (sparkDash's bands) ---------------------------------------------

const DIM: Color = Color::Rgb(140, 145, 155);
const ACCENT: Color = Color::Cyan;

/// Bars: warning above 60%, danger above 85%.
pub fn load_color(pct: f64) -> Color {
    if pct > 85.0 {
        Color::Red
    } else if pct > 60.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

/// GPU temperature: warning above 65 °C, danger above 85 °C.
pub fn gpu_temp_color(t: f64) -> Color {
    if t > 85.0 {
        Color::Red
    } else if t > 65.0 {
        Color::Yellow
    } else {
        ACCENT
    }
}

/// CPU temperature: warning above 85 °C, danger above 95 °C.
pub fn cpu_temp_color(t: f64) -> Color {
    if t > 95.0 {
        Color::Red
    } else if t > 85.0 {
        Color::Yellow
    } else {
        ACCENT
    }
}

fn label(s: &str) -> Span<'static> {
    Span::styled(
        format!("{s:<7}"),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )
}

fn dim(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), Style::default().fg(DIM))
}

fn val(s: impl Into<String>, c: Color) -> Span<'static> {
    Span::styled(
        s.into(),
        Style::default().fg(c).add_modifier(Modifier::BOLD),
    )
}

fn none() -> Span<'static> {
    dim("—")
}

// ---- rendering --------------------------------------------------------------

pub fn render(f: &mut Frame, area: Rect, board: &Board) {
    let units = board.units();
    let g = grid(area, board, &units);
    match units.get(board.selected) {
        Some(u) => {
            let empty = History::default();
            let h = board.history.get(&u.key).unwrap_or(&empty);
            render_unit(f, g.unit, u, h, &board.models);
            if let Some(c) = u.metrics.cores.as_ref().filter(|_| g.cores.height > 0) {
                render_cores(f, g.cores, c, g.per_row);
            }
            if g.charts.height > 0 {
                render_charts(f, g.charts, u, h);
            }
        }
        None => {
            let block = panel(" this machine ".into());
            f.render_widget(
                Paragraph::new(dim("  reading this machine…")).block(block),
                g.unit,
            );
        }
    }
    render_machines(f, g.machines, board, &units);
    if g.top.height > 0 {
        render_top(f, g.top, board);
    }
    render_side(f, g.side, board);
}

/// Width of one core cell in the grid: `31[████████░░░░ 67%] `.
const CORE_CELL: usize = 24;

/// htop's per-core bars, `per_row` to a line, each coloured by its own load.
fn render_cores(f: &mut Frame, area: Rect, cores: &[f64], per_row: usize) {
    let block = panel(format!(" cores · {} ", cores.len()));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let lines: Vec<Line> = cores
        .chunks(per_row)
        .enumerate()
        .map(|(row, chunk)| {
            let mut spans = Vec::new();
            for (j, busy) in chunk.iter().enumerate() {
                let pct = busy * 100.0;
                spans.push(dim(format!("{:>2}[", row * per_row + j)));
                spans.push(Span::styled(
                    bar(*busy, CORE_CELL - 9),
                    Style::default().fg(load_color(pct)),
                ));
                spans.push(val(format!("{pct:>3.0}%"), load_color(pct)));
                spans.push(dim("] "));
            }
            Line::from(spans)
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn panel(title: String) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ))
}

fn render_unit(f: &mut Frame, area: Rect, u: &Unit, h: &History, local_models: &[ModelRow]) {
    let s = &u.spec;
    let m = &u.metrics;
    let mut title = format!(" {} · {}", u.label, gpu_name(s));
    if !s.os.is_empty() {
        title.push_str(&format!(" · {}/{}", s.os, s.arch));
    }
    if s.cpus > 0 {
        title.push_str(&format!(" · {} cpu", s.cpus));
    }
    if s.memory > 0 {
        title.push_str(&format!(" · {}", gib(s.memory)));
    }
    title.push(' ');
    let state = match (u.local, u.online, u.at) {
        (true, _, _) => Span::styled(" ● this machine · live ", Style::default().fg(Color::Green)),
        (false, true, _) => Span::styled(" ● online ", Style::default().fg(Color::Green)),
        (false, false, Some(at)) => dim(format!(" ○ offline · seen {} ago ", age(now() - at))),
        (false, false, None) => dim(" ○ offline "),
    };
    let block = panel(title).title(Line::from(state).right_aligned());
    let inner = block.inner(area);
    f.render_widget(block, area);

    let halves = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(Rect {
            height: inner.height.min(5),
            ..inner
        });
    let w = TAIL;

    let mut left = Vec::new();
    if s.gpus.is_empty() {
        left.push(Line::from(vec![label("GPU"), none()]));
        left.push(Line::from(""));
    } else {
        let util = m.gpu_util * 100.0;
        left.push(Line::from(vec![
            label("GPU"),
            dim("util "),
            Span::styled(
                spark(&h.gpu, w, Some(100.0)),
                Style::default().fg(load_color(util)),
            ),
            val(format!(" {util:>3.0}%"), load_color(util)),
        ]));
        let mut temp = vec![label(""), dim("temp ")];
        match m.gpu_temp {
            Some(t) => {
                temp.push(Span::styled(
                    spark(&h.gpu_temp, w, Some(100.0)),
                    Style::default().fg(gpu_temp_color(t)),
                ));
                temp.push(val(format!(" {t:>3.0}°C"), gpu_temp_color(t)));
            }
            None => temp.push(none()),
        }
        if let Some(p) = m.gpu_power {
            temp.push(dim("  power "));
            temp.push(val(format!("{p:.1} W"), Color::White));
            temp.push(dim(m
                .gpu_power_limit
                .map(|l| format!(" / {l:.0} W"))
                .unwrap_or_default()));
        }
        left.push(Line::from(temp));
    }
    let mut cpu = vec![label("CPU")];
    match m.cpu_util {
        Some(c) => {
            let pct = c * 100.0;
            cpu.push(Span::styled(
                bar(pct / 100.0, 14),
                Style::default().fg(load_color(pct)),
            ));
            cpu.push(val(format!(" {pct:>3.0}%"), load_color(pct)));
        }
        None => cpu.push(none()),
    }
    cpu.push(dim(format!("  load {:.1}", m.load1)));
    if s.cpus > 0 {
        cpu.push(dim(format!(" / {}", s.cpus)));
    }
    left.push(Line::from(cpu));
    let mut ct = vec![label(""), dim("temp ")];
    match m.cpu_temp {
        Some(t) => {
            ct.push(Span::styled(
                spark(&h.cpu_temp, w, Some(100.0)),
                Style::default().fg(cpu_temp_color(t)),
            ));
            ct.push(val(format!(" {t:>3.0}°C"), cpu_temp_color(t)));
        }
        None => ct.push(none()),
    }
    left.push(Line::from(ct));
    left.push(match (m.net_rx, m.net_tx) {
        (Some(rx), Some(tx)) => Line::from(vec![
            label("NET"),
            dim("↓ "),
            val(rate(rx), Color::White),
            dim("   ↑ "),
            val(rate(tx), Color::White),
        ]),
        _ => Line::from(vec![label("NET"), none()]),
    });
    f.render_widget(Paragraph::new(left), halves[0]);

    let mut right = Vec::new();
    let used_frac = |used: i64, total: i64| {
        if total > 0 {
            used as f64 / total as f64
        } else {
            0.0
        }
    };
    if s.memory > 0 && m.mem_used > 0 {
        let pct = used_frac(m.mem_used, s.memory) * 100.0;
        if unified(s, m) {
            right.push(Line::from(vec![
                label("MEMORY"),
                dim("unified "),
                Span::styled(bar(pct / 100.0, 14), Style::default().fg(load_color(pct))),
                val(format!(" {pct:.0}%"), load_color(pct)),
                dim("  "),
                Span::styled(spark(&h.mem, 10, Some(100.0)), Style::default().fg(DIM)),
            ]));
            let gpu = m.gpu_mem_used.unwrap_or(0);
            right.push(Line::from(vec![
                label(""),
                val(
                    format!("{} / {}", gib(m.mem_used), gib(s.memory)),
                    Color::White,
                ),
                dim(format!(
                    "  gpu {} · cpu {} · avail {}",
                    num(gpu),
                    num((m.mem_used - gpu).max(0)),
                    gib(m.mem_free)
                )),
            ]));
        } else {
            right.push(Line::from(vec![
                label("RAM"),
                Span::styled(bar(pct / 100.0, 14), Style::default().fg(load_color(pct))),
                val(format!(" {pct:.0}%"), load_color(pct)),
                dim(format!("  {} / {}", gib(m.mem_used), gib(s.memory))),
            ]));
            right.push(match (m.gpu_mem_used, m.gpu_mem_total) {
                (Some(used), Some(total)) => {
                    let vp = used_frac(used, total) * 100.0;
                    Line::from(vec![
                        label("VRAM"),
                        Span::styled(bar(vp / 100.0, 14), Style::default().fg(load_color(vp))),
                        val(format!(" {vp:.0}%"), load_color(vp)),
                        dim(format!("  {} / {}", gib(used), gib(total))),
                    ])
                }
                _ => Line::from(vec![label("VRAM"), none()]),
            });
        }
    } else {
        right.push(Line::from(vec![label("MEMORY"), none()]));
        right.push(Line::from(""));
    }
    right.push(match (m.swap_used, m.swap_total) {
        (Some(used), Some(total)) if total > 0 => {
            let pct = used_frac(used, total) * 100.0;
            Line::from(vec![
                label("SWAP"),
                Span::styled(bar(pct / 100.0, 14), Style::default().fg(load_color(pct))),
                val(format!(" {pct:.0}%"), load_color(pct)),
                dim(format!("  {} / {}", gib(used), gib(total))),
            ])
        }
        _ => Line::from(vec![label("SWAP"), none()]),
    });
    match (m.disk_used, m.disk_total) {
        (Some(used), Some(total)) if total > 0 => {
            let pct = used_frac(used, total) * 100.0;
            right.push(Line::from(vec![
                label("DISK"),
                Span::styled(bar(pct / 100.0, 14), Style::default().fg(load_color(pct))),
                val(format!(" {pct:.0}%"), load_color(pct)),
                dim(format!("  {} / {}", gib(used), gib(total))),
            ]));
        }
        _ => right.push(Line::from(vec![label("DISK"), none()])),
    }
    right.push(match (m.disk_read, m.disk_write) {
        (Some(r), Some(w)) => Line::from(vec![
            label(""),
            dim("read "),
            val(rate(r), Color::White),
            dim("   write "),
            val(rate(w), Color::White),
        ]),
        _ => Line::from(""),
    });
    f.render_widget(Paragraph::new(right), halves[1]);

    let serve_area = Rect {
        y: inner.y + 5,
        height: inner.height.saturating_sub(5),
        ..inner
    };
    let serve = match &m.model {
        Some(model) => {
            let rate = |v: Option<f64>| {
                v.map(|v| format!("{} tok/s", tokens(v)))
                    .unwrap_or_else(|| "—".into())
            };
            vec![
                Line::from(vec![
                    label("SERVE"),
                    val(canonical_model_id(model), ACCENT),
                    dim("   decode "),
                    Span::styled(spark(&h.decode, w, None), Style::default().fg(ACCENT)),
                    val(rate(m.decode), Color::White),
                    dim("   prefill "),
                    Span::styled(spark(&h.prefill, 10, None), Style::default().fg(DIM)),
                    val(rate(m.prefill), Color::White),
                ]),
                Line::from(vec![
                    label(""),
                    dim("ttft "),
                    m.ttft
                        .map(|t| val(seconds(t), Color::White))
                        .unwrap_or_else(none),
                    dim("   run "),
                    m.running
                        .map(|r| val(r.to_string(), Color::White))
                        .unwrap_or_else(none),
                    dim(" · wait "),
                    m.waiting
                        .map(|r| val(r.to_string(), Color::White))
                        .unwrap_or_else(none),
                    dim(" · kv "),
                    m.kv_cache
                        .map(|k| {
                            val(
                                format!("{:.1}%", k * 100.0),
                                if k >= 0.8 {
                                    Color::Red
                                } else if k >= 0.5 {
                                    Color::Yellow
                                } else {
                                    Color::Green
                                },
                            )
                        })
                        .unwrap_or_else(none),
                ]),
            ]
        }
        None => {
            let loaded: Vec<&str> = if u.local {
                local_models
                    .iter()
                    .filter(|m| m.loaded)
                    .map(|m| m.id.as_str())
                    .collect()
            } else {
                Vec::new()
            };
            if loaded.is_empty() {
                vec![Line::from(vec![
                    label("SERVE"),
                    dim("no model server answering /metrics"),
                ])]
            } else {
                vec![Line::from(vec![
                    label("SERVE"),
                    Span::styled("● ", Style::default().fg(Color::Green)),
                    val(loaded.join(" · "), ACCENT),
                ])]
            }
        }
    };
    f.render_widget(Paragraph::new(serve), serve_area);
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
