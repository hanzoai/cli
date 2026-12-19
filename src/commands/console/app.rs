//! `hanzo console`: the machines, models and workloads of the org, and the cluster
//! under them, in one terminal. Pick a machine and everything below follows it.
//! Every list is searched, filtered, sorted and acted on from the keyboard; the
//! pointer does the same things. Nothing here waits on the network: reads and
//! actions run beside the loop and land on it when they are done.

use super::drawer::{self, Body, Detail};
use super::input::{self, lens_mut, lens_ref, pick_for, InputMode, Intent, Names, Of, Ui};
use super::keys::Resolved;
use super::lens::{self, narrow, Facet, Ledger, Lens, Slice};
use super::palette::{self, Known, Pal, Palette};
use super::providers::kubernetes::{ClusterHealth, KubeProvider, ResourceKind, ResourceRow};
use super::providers::workloads::{
    collect_census, CensusSnapshot, UnifiedWorkload, WorkloadRuntime,
};
use super::screen;
use super::theme::{self, Depth};
use crate::commands::raw::{self, Raw};
use crate::commands::up::compute::{Board, ModelRow, Pane, TopRow, Unit};
use crate::config::{Config, ConsoleLayout};
use crate::iam::{context_switch, paths};
use anyhow::Result;
use base64::Engine;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::enable_raw_mode;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    Machines = 0,
    Workloads = 1,
    Models = 2,
    Services = 3,
    Network = 4,
    Storage = 5,
    Events = 6,
    Usage = 7,
}

impl ViewTab {
    pub const ALL: [ViewTab; 8] = [
        Self::Machines,
        Self::Workloads,
        Self::Models,
        Self::Services,
        Self::Network,
        Self::Storage,
        Self::Events,
        Self::Usage,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Machines => "1 Machines",
            Self::Workloads => "2 Workloads",
            Self::Models => "3 Models",
            Self::Services => "4 Services",
            Self::Network => "5 Network",
            Self::Storage => "6 Storage",
            Self::Events => "7 Events",
            Self::Usage => "8 Usage",
        }
    }

    /// The view's name, as the palette says it.
    pub fn name(self) -> &'static str {
        &self.title()[2..]
    }

    pub fn from_digit(c: char) -> Option<Self> {
        let at = c.to_digit(10)?.checked_sub(1)? as usize;
        Self::ALL.get(at).copied()
    }

    pub fn next(self) -> Self {
        let idx = (self as usize + 1) % Self::ALL.len();
        Self::ALL[idx]
    }

    pub fn prev(self) -> Self {
        let idx = (self as usize + Self::ALL.len() - 1) % Self::ALL.len();
        Self::ALL[idx]
    }

    /// The cluster list the view reads, when it has its own.
    fn kind(self) -> Option<ResourceKind> {
        match self {
            Self::Workloads => Some(ResourceKind::Pods),
            Self::Events => Some(ResourceKind::Events),
            Self::Network => Some(ResourceKind::Ingresses),
            Self::Storage => Some(ResourceKind::PersistentVolumeClaims),
            _ => None,
        }
    }
}

/// The view a kind of cluster row is read in.
fn view_of(kind: ResourceKind) -> ViewTab {
    match kind {
        ResourceKind::Events => ViewTab::Events,
        ResourceKind::Ingresses => ViewTab::Network,
        ResourceKind::PersistentVolumeClaims => ViewTab::Storage,
        _ => ViewTab::Workloads,
    }
}

/// What the person can ask of the thing under the cursor. Each one is something
/// the CLI already does; `mutates` ones ask to be confirmed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Open,
    Describe,
    Yaml,
    Logs,
    PreviousLogs,
    Shell,
    Forward,
    Events,
    Models,
    Workloads,
    Gpus,
    Restart,
    Delete,
    Gpu,
    CopyId,
    Browse,
}

impl Act {
    pub(super) fn label(self) -> &'static str {
        match self {
            Act::Open => "open detail",
            Act::Describe => "describe",
            Act::Yaml => "yaml",
            Act::Logs => "logs",
            Act::PreviousLogs => "previous logs",
            Act::Shell => "shell",
            Act::Forward => "port-forward tip",
            Act::Events => "events",
            Act::Models => "models",
            Act::Workloads => "workloads",
            Act::Gpus => "gpu list",
            Act::Restart => "restart",
            Act::Delete => "delete",
            Act::Gpu => "gpu on/off",
            Act::CopyId => "copy id",
            Act::Browse => "open in browser",
        }
    }

    pub(super) fn mutates(self) -> bool {
        matches!(self, Act::Restart | Act::Delete | Act::Gpu)
    }
}

/// The thing under the cursor.
#[derive(Debug, Clone)]
pub(super) enum Subject {
    Row(ResourceRow),
    Machine(Unit),
    Model(Unit, ModelRow),
    Work(TopRow),
    Service(UnifiedWorkload),
}

/// `ns/name` of a cluster row, or just its name when it has no namespace.
fn row_id(r: &ResourceRow) -> String {
    if r.namespace.is_empty() {
        r.name.clone()
    } else {
        format!("{}/{}", r.namespace, r.name)
    }
}

/// The first web address in a line of text.
fn web(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("http://") || w.starts_with("https://"))
        .map(|w| w.trim_end_matches(&[',', ';', ')'][..]).to_string())
}

impl Subject {
    pub(super) fn name(&self) -> String {
        match self {
            Subject::Row(r) => row_id(r),
            Subject::Machine(u) => u.label.clone(),
            Subject::Model(u, m) => format!("{} on {}", m.id, u.label),
            Subject::Work(w) => w.name.clone(),
            Subject::Service(w) => w.name.clone(),
        }
    }

    /// Its name without the place: what the palette says after a verb.
    pub(super) fn short(&self) -> String {
        match self {
            Subject::Row(r) => r.name.clone(),
            Subject::Machine(u) => u.label.clone(),
            Subject::Model(_, m) => m.id.clone(),
            Subject::Work(w) => w.name.clone(),
            Subject::Service(w) => w.name.clone(),
        }
    }

    pub(super) fn kind_name(&self) -> &'static str {
        match self {
            Subject::Row(r) => r.kind.title(),
            Subject::Machine(_) => "machine",
            Subject::Model(..) => "model",
            Subject::Work(_) => "workload",
            Subject::Service(_) => "service",
        }
    }

    /// Where it is: the namespace, the machine.
    pub(super) fn place(&self) -> String {
        match self {
            Subject::Row(r) if r.namespace.is_empty() => "cluster".to_string(),
            Subject::Row(r) => r.namespace.clone(),
            Subject::Machine(_) => "fleet".to_string(),
            Subject::Model(u, _) => u.label.clone(),
            Subject::Work(w) => w.host.clone(),
            Subject::Service(w) => w.host.clone(),
        }
    }

    /// What `y` copies: the id it is known by.
    pub(super) fn id(&self) -> String {
        match self {
            Subject::Row(r) => row_id(r),
            Subject::Machine(u) => u.record.clone().unwrap_or_else(|| u.label.clone()),
            Subject::Model(_, m) => m.id.clone(),
            Subject::Work(w) => w.name.clone(),
            Subject::Service(w) => w.name.clone(),
        }
    }

    /// What `o` opens: only an address the console really has. A model that is
    /// loaded on this machine answers at its port; a row may say where it is.
    pub(super) fn url(&self) -> Option<String> {
        match self {
            Subject::Row(r) => web(&r.detail),
            Subject::Model(u, m) if u.local && m.loaded => {
                m.port.map(|p| format!("http://127.0.0.1:{p}"))
            }
            Subject::Service(w) => web(&w.detail),
            _ => None,
        }
    }

    /// What the actions menu offers for it.
    pub(super) fn acts(&self) -> Vec<Act> {
        let mut acts = match self {
            Subject::Row(r) => {
                let mut acts = vec![Act::Describe, Act::Yaml];
                match r.kind {
                    ResourceKind::Pods => {
                        acts.extend([Act::Logs, Act::PreviousLogs, Act::Shell, Act::Forward]);
                    }
                    ResourceKind::Services => acts.push(Act::Forward),
                    _ => {}
                }
                acts.push(Act::Events);
                if matches!(
                    r.kind,
                    ResourceKind::Deployments
                        | ResourceKind::StatefulSets
                        | ResourceKind::DaemonSets
                ) {
                    acts.push(Act::Restart);
                }
                acts.push(Act::Delete);
                acts
            }
            Subject::Machine(u) => {
                let mut acts = Vec::new();
                if u.gpu_rows().len() > 1 {
                    acts.push(Act::Gpus);
                }
                acts.extend([
                    Act::Open,
                    Act::Models,
                    Act::Workloads,
                    Act::Events,
                    Act::Gpu,
                ]);
                acts
            }
            Subject::Model(..) | Subject::Work(_) | Subject::Service(_) => vec![Act::Open],
        };
        acts.push(Act::CopyId);
        if self.url().is_some() {
            acts.push(Act::Browse);
        }
        acts
    }
}

pub struct ConsoleConfig {
    pub context: Option<String>,
    pub namespace: Option<String>,
    pub all_namespaces: bool,
    pub machine: Option<String>,
    pub read_only: bool,
    pub initial_view: ViewTab,
    pub initial_resource: ResourceKind,
}

/// The split kept in the config file, or the default when there is none or it
/// cannot be read.
pub(super) fn kept_layout(config: Option<PathBuf>) -> ConsoleLayout {
    Config::load(config)
        .map(|c| c.layout.clamped())
        .unwrap_or_default()
}

/// Keeps the split in the config file, written atomically with the rest of it. A
/// config that cannot be read is left as it is.
pub(super) fn keep_layout(config: Option<PathBuf>, layout: ConsoleLayout) {
    if let Ok(mut c) = Config::load(config) {
        let _ = c.update(|c| {
            c.layout = layout.clamped();
            Ok(())
        });
    }
}

/// Whether a cluster row belongs to the machine in focus. Pods and nodes are
/// filed under the node they run on, an event under the node that reported it or
/// the pod it is about; everything else is the cluster's, not a machine's.
pub(super) fn on_machine(m: &Unit, row: &ResourceRow, pods: &[ResourceRow]) -> bool {
    match row.kind {
        ResourceKind::Pods => m.runs(&row.node),
        ResourceKind::Nodes => m.runs(&row.name),
        ResourceKind::Events => {
            m.runs(&row.node)
                || pods
                    .iter()
                    .any(|p| p.namespace == row.namespace && p.name == row.name && m.runs(&p.node))
        }
        _ => true,
    }
}

/// What the lists in front hold once the machine in focus and each list's lens
/// have narrowed them.
pub(super) struct Shown<'a> {
    pub rows: Vec<&'a ResourceRow>,
    pub svc: Vec<&'a UnifiedWorkload>,
    pub models: Vec<ModelRow>,
    /// What the lens of the table in front left, parallel to its rows.
    pub slice: Slice,
}

impl Shown<'_> {
    /// How many rows the table of `tab` has.
    pub(super) fn len(&self, tab: ViewTab) -> usize {
        match tab {
            ViewTab::Services => self.svc.len(),
            ViewTab::Models => self.models.len(),
            ViewTab::Usage | ViewTab::Machines => 0,
            _ => self.rows.len(),
        }
    }
}

/// The lists in front, narrowed.
pub(super) fn project<'a>(
    app: &'a App,
    ui: &Ui,
    board: &Board,
    machine: Option<&Unit>,
) -> Shown<'a> {
    let now = board.now();
    let how = lens_ref(ui, board);
    let (models, mut slice) = machine.map(|m| board.slice_models(m)).unwrap_or_default();
    let mut shown = Shown {
        rows: Vec::new(),
        svc: Vec::new(),
        models: Vec::new(),
        slice: Slice::default(),
    };
    match ui.tab {
        ViewTab::Models => shown.models = models,
        ViewTab::Services => {
            let base: Vec<&lens::Entry<UnifiedWorkload>> = app
                .services
                .entries
                .iter()
                .filter(|e| machine.is_none_or(|m| m.runs(&e.row.host)))
                .collect();
            slice = narrow(base.iter().map(|e| (&e.row, e.done_since)), how, now);
            shown.svc = slice.ids.iter().map(|&i| &base[i].row).collect();
        }
        ViewTab::Machines | ViewTab::Usage => {
            shown.models = models;
            slice = Slice::default();
        }
        _ => {
            let base: Vec<&lens::Entry<ResourceRow>> = app
                .rows
                .entries
                .iter()
                .filter(|e| machine.is_none_or(|m| on_machine(m, &e.row, &app.pods)))
                .collect();
            slice = narrow(base.iter().map(|e| (&e.row, e.done_since)), how, now);
            shown.rows = slice.ids.iter().map(|&i| &base[i].row).collect();
            shown.models = models;
        }
    }
    shown.slice = slice;
    shown
}

/// The thing under the cursor of the view in front.
pub(super) fn subject_of(
    ui: &Ui,
    board: &Board,
    shown: &Shown,
    pods: &[ResourceRow],
) -> Option<Subject> {
    let at = ui.table.selected();
    match ui.tab {
        ViewTab::Machines => {
            let u = board.machine()?;
            match board.pane {
                Pane::Machines => Some(Subject::Machine(u)),
                Pane::Models => board
                    .shown_models(&u)
                    .into_iter()
                    .nth(board.model)
                    .map(|m| Subject::Model(u, m)),
                Pane::Workloads => {
                    let w = *board.workloads(Some(&u)).get(board.work)?;
                    let pod = w
                        .name
                        .split_once('/')
                        .filter(|_| w.kind == WorkloadRuntime::Pod.label())
                        .and_then(|(ns, n)| pods.iter().find(|p| p.namespace == ns && p.name == n));
                    Some(pod.map_or_else(|| Subject::Work(w.clone()), |p| Subject::Row(p.clone())))
                }
            }
        }
        ViewTab::Models => Some(Subject::Model(
            board.machine()?,
            shown.models.get(at?)?.clone(),
        )),
        ViewTab::Services => Some(Subject::Service((*shown.svc.get(at?)?).clone())),
        ViewTab::Usage => None,
        _ => shown.rows.get(at?).map(|r| Subject::Row((*r).clone())),
    }
}

/// How often the drawer reads a row's long form again while it is open.
const BODY_EVERY: Duration = Duration::from_secs(10);
/// How many long forms are kept.
const BODIES: usize = 64;

/// A row's long form as last read.
struct Reading {
    at: Instant,
    body: Body,
    inflight: bool,
}

fn body_key(r: &ResourceRow) -> String {
    format!("{:?}/{}", r.kind, row_id(r))
}

/// The place of the first machine that `hit` says is the one.
fn index_of(board: &Board, hit: impl Fn(&Unit) -> bool) -> Option<usize> {
    board.units().iter().position(hit)
}

/// What came of an action.
enum Done {
    Status(String),
    /// Something changed in the cluster: say so and read it again.
    Changed(String),
    Modal(String, String),
}

/// What a read or an action beside the loop came back with.
enum Landed {
    Read {
        epoch: u64,
        rows: Result<Vec<ResourceRow>, String>,
        health: ClusterHealth,
        pods: Option<Vec<ResourceRow>>,
        nodes: Option<Vec<ResourceRow>>,
        census: Option<Box<CensusSnapshot>>,
    },
    Names(Result<Vec<String>, String>),
    Body {
        key: String,
        body: Result<String, String>,
    },
    Done(Done),
}

/// Everything the console has read, and what it is reading.
pub(super) struct App {
    kube: KubeProvider,
    ns: Option<String>,
    kind: ResourceKind,
    /// The list of the kind in front; what vanished from it stays as done.
    rows: Ledger<ResourceRow>,
    pods: Vec<ResourceRow>,
    nodes: Vec<ResourceRow>,
    services: Ledger<UnifiedWorkload>,
    census: CensusSnapshot,
    names: Names,
    /// When the cluster was last read well.
    read_at: Option<Instant>,
    /// Why the last read failed, until one succeeds.
    problem: Option<String>,
    due: Instant,
    failures: u32,
    /// Counts what the read is of: a new namespace, kind or cluster is a new one,
    /// and what a read of an older one brings back is dropped.
    epoch: u64,
    reading: Option<u64>,
    jobs: usize,
    described: HashMap<String, Reading>,
    recents: Vec<String>,
    depth: Depth,
    read_only: bool,
    quit: bool,
    tx: UnboundedSender<Landed>,
    rx: UnboundedReceiver<Landed>,
}

fn top_row(w: &UnifiedWorkload) -> TopRow {
    TopRow {
        name: w.name.clone(),
        kind: w.runtime.label().to_string(),
        host: w.host.clone(),
        status: w.status.clone(),
        cpu: w.cpu_pct,
        mem: w.mem_pct,
        bad: w.unhealthy,
    }
}

impl App {
    pub(super) fn new(
        kube: KubeProvider,
        ns: Option<String>,
        kind: ResourceKind,
        read_only: bool,
    ) -> App {
        let (tx, rx) = unbounded_channel();
        App {
            kube,
            ns,
            kind,
            rows: Ledger::default(),
            pods: Vec::new(),
            nodes: Vec::new(),
            services: Ledger::default(),
            census: CensusSnapshot::default(),
            names: Names::default(),
            read_at: None,
            problem: None,
            due: Instant::now(),
            failures: 0,
            epoch: 0,
            reading: None,
            jobs: 0,
            described: HashMap::new(),
            recents: Vec::new(),
            depth: Depth::detect(),
            read_only,
            quit: false,
            tx,
            rx,
        }
    }

    /// Starts reading again from nothing: the namespace, kind or cluster changed.
    fn reset_read(&mut self) {
        self.epoch += 1;
        self.rows.clear();
        self.read_at = None;
        self.problem = None;
        self.failures = 0;
        self.due = Instant::now();
    }

    fn busy(&self) -> bool {
        self.reading.is_some() || self.jobs > 0 || self.names.loading
    }

    /// When the cluster was last read, in the words the footer uses.
    pub(super) fn stamp(&self) -> String {
        let when = self
            .read_at
            .map(|t| format!("read {}", drawer::ago(t.elapsed().as_secs() as i64)));
        match (&self.problem, when) {
            (Some(_), Some(w)) => format!("cluster unreachable · last {w}"),
            (Some(_), None) => "cluster not read".to_string(),
            (None, Some(w)) => w,
            (None, None) => "reading the cluster…".to_string(),
        }
    }

    /// Reads the cluster when it is due, beside the loop.
    fn tick(&mut self) {
        if self.reading != Some(self.epoch) && Instant::now() >= self.due {
            self.spawn_read();
        }
    }

    fn spawn_read(&mut self) {
        let (kind, ns, epoch, tx) = (self.kind, self.ns.clone(), self.epoch, self.tx.clone());
        let known = self.pods.clone();
        let mut kube = self.kube.clone();
        self.reading = Some(epoch);
        tokio::spawn(async move {
            let scope = ns.as_deref();
            let rows = kube.list(kind, scope).await.map_err(|e| format!("{e:#}"));
            let health = kube.health.clone();
            let pods = if kind == ResourceKind::Pods {
                rows.as_ref().ok().cloned()
            } else {
                kube.list(ResourceKind::Pods, scope).await.ok()
            };
            let nodes = kube.list(ResourceKind::Nodes, None).await.ok();
            let seen = pods.clone().unwrap_or(known);
            let census = tokio::task::spawn_blocking(move || collect_census(&seen))
                .await
                .ok()
                .map(Box::new);
            let _ = tx.send(Landed::Read {
                epoch,
                rows,
                health,
                pods,
                nodes,
                census,
            });
        });
    }

    fn spawn_names(&mut self) {
        self.names.loading = true;
        let (mut kube, tx) = (self.kube.clone(), self.tx.clone());
        tokio::spawn(async move {
            let found = kube
                .list(ResourceKind::Namespaces, None)
                .await
                .map(|r| r.into_iter().map(|r| r.name).collect())
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Landed::Names(found));
        });
    }

    /// Reads the long form of the row under the drawer when it has none or it is old.
    fn fetch(&mut self, subject: Option<&Subject>) {
        let Some(Subject::Row(r)) = subject else {
            return;
        };
        let key = body_key(r);
        let stale = self
            .described
            .get(&key)
            .is_none_or(|d| !d.inflight && d.at.elapsed() > BODY_EVERY);
        if !stale {
            return;
        }
        let prior = self
            .described
            .get(&key)
            .map_or(Body::Loading, |d| d.body.clone());
        if self.described.len() >= BODIES {
            let oldest = self
                .described
                .iter()
                .filter(|(_, d)| !d.inflight)
                .min_by_key(|(_, d)| d.at)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.described.remove(&k);
            }
        }
        self.described.insert(
            key.clone(),
            Reading {
                at: Instant::now(),
                body: prior,
                inflight: true,
            },
        );
        let (kube, tx, r) = (self.kube.clone(), self.tx.clone(), r.clone());
        tokio::spawn(async move {
            let body = kube
                .describe(r.kind, &r.namespace, &r.name)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Landed::Body { key, body });
        });
    }

    /// What the drawer shows of a row's long form now.
    fn body_of(&self, subject: &Subject) -> Body {
        match subject {
            Subject::Row(r) => self
                .described
                .get(&body_key(r))
                .map_or(Body::Loading, |d| d.body.clone()),
            _ => Body::None,
        }
    }

    /// Takes what the reads and actions beside the loop have brought back.
    fn drain(&mut self, ui: &mut Ui, board: &mut Board) {
        while let Ok(landed) = self.rx.try_recv() {
            self.land(landed, ui, board);
        }
    }

    fn land(&mut self, landed: Landed, ui: &mut Ui, board: &mut Board) {
        match landed {
            Landed::Read {
                epoch,
                rows,
                health,
                pods,
                nodes,
                census,
            } => {
                if self.reading == Some(epoch) {
                    self.reading = None;
                }
                if epoch != self.epoch {
                    return;
                }
                let (now, at) = (board.now(), Instant::now());
                self.kube.health = health;
                match rows {
                    Ok(r) => {
                        self.rows.observe(now, r);
                        self.read_at = Some(at);
                        self.problem = None;
                        self.failures = 0;
                    }
                    Err(e) => {
                        self.failures = self.failures.saturating_add(1).min(5);
                        ui.status = format!("k8s refresh error: {e}");
                        self.problem = Some(e);
                    }
                }
                if let Some(p) = pods {
                    self.pods = p;
                }
                if let Some(n) = nodes {
                    self.nodes = n;
                }
                if let Some(c) = census {
                    board.set_top(c.workloads.iter().map(top_row).collect());
                    self.services.observe(
                        now,
                        c.workloads
                            .iter()
                            .filter(|w| w.runtime != WorkloadRuntime::Pod)
                            .cloned()
                            .collect(),
                    );
                    self.census = *c;
                }
                // Never hammer a cluster that is failing: wait longer each time.
                // The machines page is fed by hanzod's event stream, so the cluster
                // only needs reading now and then while it is in front.
                let wait = if self.failures > 0 {
                    Duration::from_secs((3u64 << self.failures).min(30))
                } else if matches!(ui.tab, ViewTab::Machines | ViewTab::Usage) {
                    Duration::from_secs(30)
                } else {
                    Duration::from_secs(10)
                };
                self.due = at + wait;
            }
            Landed::Names(found) => {
                self.names.loading = false;
                match found {
                    Ok(list) => {
                        self.names.list = list;
                        self.names.fresh = true;
                    }
                    Err(_) => self.names.fresh = false,
                }
                if let InputMode::Pick(p) = &mut ui.mode {
                    if p.of == Of::Namespace {
                        let fresh = pick_for(
                            Of::Namespace,
                            board,
                            &self.names,
                            self.ns.as_deref(),
                            p.anchor,
                        );
                        p.items = fresh.items;
                        p.current = fresh.current;
                        p.note = fresh.note;
                        p.at = p.at.min(p.shown().len().saturating_sub(1));
                    }
                }
            }
            Landed::Body { key, body } => {
                if let Some(d) = self.described.get_mut(&key) {
                    d.inflight = false;
                    d.at = Instant::now();
                    d.body = match body {
                        Ok(text) => Body::Text(text),
                        Err(why) => Body::Failed(why),
                    };
                }
            }
            Landed::Done(done) => {
                self.jobs = self.jobs.saturating_sub(1);
                match done {
                    Done::Status(s) => ui.status = s,
                    Done::Changed(s) => {
                        ui.status = s;
                        self.due = Instant::now();
                    }
                    Done::Modal(title, body) if matches!(ui.mode, InputMode::Normal) => {
                        ui.mode = InputMode::Modal {
                            title,
                            body,
                            scroll: 0,
                        };
                    }
                    Done::Modal(title, _) => {
                        ui.status = format!("{title} is ready: ask for it again")
                    }
                }
            }
        }
    }

    /// What the palette can offer: everything the console has read.
    fn known<'a>(
        &'a self,
        board: &'a Board,
        units: &'a [Unit],
        rows: &'a [ResourceRow],
        services: &'a [UnifiedWorkload],
    ) -> Known<'a> {
        Known {
            board,
            units,
            rows,
            pods: &self.pods,
            services,
            namespaces: &self.names.list,
            contexts: &self.kube.available_contexts,
        }
    }

    /// The values a facet takes over the list that has the keys.
    fn facet_values(&self, f: Facet, ui: &Ui, board: &Board) -> Vec<String> {
        let machine = board.machine();
        let models = || {
            machine
                .as_ref()
                .map(|u| lens::values(board.models_of(u).iter(), f))
                .unwrap_or_default()
        };
        match (ui.tab, board.pane) {
            (ViewTab::Machines, Pane::Machines) => lens::values(board.units().iter(), f),
            (ViewTab::Machines, Pane::Models) | (ViewTab::Models, _) => models(),
            (ViewTab::Machines, Pane::Workloads) => lens::values(
                board
                    .top
                    .entries
                    .iter()
                    .map(|e| &e.row)
                    .filter(|w| machine.as_ref().is_none_or(|u| u.runs(&w.host))),
                f,
            ),
            (ViewTab::Services, _) => lens::values(self.services.entries.iter().map(|e| &e.row), f),
            (ViewTab::Usage, _) => Vec::new(),
            _ => lens::values(self.rows.entries.iter().map(|e| &e.row), f),
        }
    }

    /// The action that goes to the network runs beside the loop and lands as a
    /// status, a changed cluster or a text to read.
    fn spawn_act(&mut self, act: Act, r: ResourceRow) {
        let (kube, tx, read_only) = (self.kube.clone(), self.tx.clone(), self.read_only);
        self.jobs += 1;
        tokio::spawn(async move {
            let id = row_id(&r);
            let done = match act {
                Act::Describe => match kube.describe(r.kind, &r.namespace, &r.name).await {
                    Ok(body) => Done::Modal(format!("Describe {id}"), body),
                    Err(e) => Done::Status(format!("describe error: {e:#}")),
                },
                Act::Yaml => match kube.get_yaml(r.kind, &r.namespace, &r.name).await {
                    Ok(body) => Done::Modal(format!("YAML {id} (secrets redacted)"), body),
                    Err(e) => Done::Status(format!("yaml error: {e:#}")),
                },
                Act::Logs | Act::PreviousLogs => {
                    let previous = act == Act::PreviousLogs;
                    match kube.logs(&r.namespace, &r.name, None, previous, 200).await {
                        Ok(body) => Done::Modal(
                            format!("Logs{} {id}", if previous { " (previous)" } else { "" }),
                            if body.trim().is_empty() {
                                "<no log output>".to_string()
                            } else {
                                body
                            },
                        ),
                        Err(e) => Done::Status(format!("logs error: {e:#}")),
                    }
                }
                Act::Restart => match kube
                    .restart_workload(r.kind, &r.namespace, &r.name, read_only)
                    .await
                {
                    Ok(msg) => Done::Changed(msg),
                    Err(e) => Done::Status(format!("restart: {e:#}")),
                },
                Act::Delete => match kube
                    .delete_resource(r.kind, &r.namespace, &r.name, read_only)
                    .await
                {
                    Ok(msg) => Done::Changed(msg),
                    Err(e) => Done::Status(format!("delete failed: {e:#}")),
                },
                other => Done::Status(format!("{} does not apply here", other.label())),
            };
            let _ = tx.send(Landed::Done(done));
        });
    }
}

/// Everything an intent may need beyond the app: the screen's state, the board,
/// the terminal, and the thing under the cursor.
struct Cx<'a> {
    ui: &'a mut Ui,
    board: &'a mut Board,
    terminal: &'a mut Terminal<CrosstermBackend<io::Stdout>>,
    subject: Option<Subject>,
    len: usize,
    half: isize,
}

impl App {
    /// Brings the console to a thing: its view, with its list searched for it.
    fn go_to(&mut self, s: Subject, cx: &mut Cx) {
        let (ui, board) = (&mut *cx.ui, &mut *cx.board);
        match s {
            Subject::Machine(u) => {
                board.lens[Pane::Machines as usize] = Lens::default();
                if let Some(i) = index_of(board, |x| x.label == u.label) {
                    board.select(i);
                }
                board.pane = Pane::Machines;
                ui.tab = ViewTab::Machines;
            }
            Subject::Model(u, m) => {
                board.lens[Pane::Machines as usize] = Lens::default();
                if let Some(i) = index_of(board, |x| x.label == u.label) {
                    board.select(i);
                }
                board.lens[Pane::Models as usize] = Lens {
                    query: m.id,
                    ..Lens::default()
                };
                board.model = 0;
                board.pane = Pane::Models;
                ui.tab = ViewTab::Machines;
            }
            Subject::Work(w) => {
                board.lens[Pane::Machines as usize] = Lens::default();
                if let Some(i) = index_of(board, |x| x.runs(&w.host)) {
                    board.select(i);
                }
                board.lens[Pane::Workloads as usize] = Lens {
                    query: w.name,
                    history: true,
                    ..Lens::default()
                };
                board.work = 0;
                board.pane = Pane::Workloads;
                ui.tab = ViewTab::Machines;
            }
            Subject::Service(w) => {
                ui.tab = ViewTab::Services;
                ui.lens[ViewTab::Services as usize] = Lens {
                    query: w.name,
                    history: true,
                    ..Lens::default()
                };
                ui.table.select(Some(0));
            }
            Subject::Row(r) => {
                let tab = view_of(r.kind);
                if self.kind != r.kind {
                    self.kind = r.kind;
                    self.reset_read();
                }
                ui.tab = tab;
                ui.lens[tab as usize] = Lens {
                    query: r.name,
                    history: true,
                    ..Lens::default()
                };
                ui.table.select(Some(0));
            }
        }
    }

    /// Does an action on a thing: at once when it is local, beside the loop when
    /// it goes to the network, after a yes when it changes something.
    fn run(&mut self, act: Act, subject: Subject, confirmed: bool, cx: &mut Cx) {
        if act.mutates() && !confirmed {
            if self.read_only {
                cx.ui.status = format!("read-only: {} needs --allow-mutations", act.label());
            } else {
                cx.ui.mode = InputMode::Confirm {
                    act,
                    subject: Box::new(subject),
                };
            }
            return;
        }
        let ui = &mut *cx.ui;
        match (act, &subject) {
            (Act::Open, _) => {
                ui.drawer = Some(drawer::Drawer {
                    focused: true,
                    ..drawer::Drawer::default()
                })
            }
            (
                Act::Describe
                | Act::Yaml
                | Act::Logs
                | Act::PreviousLogs
                | Act::Restart
                | Act::Delete,
                Subject::Row(r),
            ) if !matches!(act, Act::Logs | Act::PreviousLogs) || r.kind == ResourceKind::Pods => {
                self.spawn_act(act, r.clone());
                ui.status = format!("{} {}…", act.label(), row_id(r));
            }
            (Act::Shell, Subject::Row(r)) if r.kind == ResourceKind::Pods => {
                ui.status = run_interactive_kubectl(
                    cx.terminal,
                    self.kube.kubeconfig_path.as_deref(),
                    &self.kube.context_name,
                    &["-n", &r.namespace, "exec", "-it", &r.name, "--", "/bin/sh"],
                );
            }
            (Act::Forward, Subject::Row(r)) => {
                ui.status = format!(
                    "Port-forward tip: run `hanzo k8s -n {} port-forward {}/{} <local>:<remote>`",
                    r.namespace,
                    r.kind.title(),
                    r.name
                );
            }
            (Act::Events, Subject::Row(r)) => {
                let query = r.name.clone();
                self.events(Some(query), ui);
            }
            (Act::Events, Subject::Machine(_)) => self.events(None, ui),
            (Act::Models, Subject::Machine(_)) => cx.board.pane = Pane::Models,
            (Act::Workloads, Subject::Machine(_)) => cx.board.pane = Pane::Workloads,
            (Act::Gpu, Subject::Machine(_)) => ui.status = cx.board.toggle_gpu(),
            (Act::Gpus, Subject::Machine(_)) => {
                cx.board.gpus_open = !cx.board.gpus_open;
                ui.status = format!(
                    "GPU list {}",
                    if cx.board.gpus_open { "open" } else { "closed" }
                );
            }
            (Act::CopyId, s) => ui.status = copy(&s.id()),
            (Act::Browse, s) => {
                ui.status = match s.url() {
                    Some(url) => match webbrowser::open(&url) {
                        Ok(()) => format!("opened {url}"),
                        Err(e) => format!("could not open {url}: {e}"),
                    },
                    None => format!("{} has no address to open", s.short()),
                }
            }
            _ => ui.status = format!("{} does not apply here", act.label()),
        }
    }

    /// Events, read again, of one thing or of all.
    fn events(&mut self, about: Option<String>, ui: &mut Ui) {
        if self.kind != ResourceKind::Events {
            self.kind = ResourceKind::Events;
            self.reset_read();
        }
        ui.tab = ViewTab::Events;
        ui.lens[ViewTab::Events as usize] = Lens {
            query: about.unwrap_or_default(),
            ..Lens::default()
        };
        ui.table.select(Some(0));
    }

    /// A report the palette offers: a text to read, or a view to go to.
    fn report(&mut self, name: &str, cx: &mut Cx) {
        let c = &self.census;
        let (title, body) = match name {
            "pulse" => {
                let unhealthy = self.pods.iter().filter(|p| p.unhealthy).count();
                let ready = self.nodes.iter().filter(|n| !n.unhealthy).count();
                (
                    "Cluster Pulse",
                    format!(
                        "Cluster:     {} ({})\nNodes:       {}/{} Ready\nPods:        {} total ({} unhealthy)\nAnomalies:   {}\nQuasar 2380: {}\nKine 2379:   {}\nSQL pools:   {} backends\nEmbedded:    {}",
                        self.kube.context_name,
                        self.kube.server,
                        ready,
                        self.nodes.len(),
                        self.pods.len(),
                        unhealthy,
                        c.anomalies.len(),
                        if c.quasar_port_2380_open { "OPEN" } else { "CLOSED" },
                        if c.kine_port_2379_open { "OPEN" } else { "CLOSED" },
                        c.postgres_backends,
                        if c.embedded_plugins.is_empty() {
                            "none (legacy external mode)".to_string()
                        } else {
                            c.embedded_plugins.join(", ")
                        }
                    ),
                )
            }
            "diagnose" => {
                let body = if c.anomalies.is_empty() {
                    "No active anomalies detected across Kubernetes or host census.".to_string()
                } else {
                    c.anomalies
                        .iter()
                        .enumerate()
                        .map(|(i, a)| {
                            format!(
                                "{}. [{}] {} ({})\n   Evidence:    {}\n   Remediation: {}\n",
                                i + 1,
                                a.severity,
                                a.title,
                                a.code,
                                a.evidence,
                                a.remediation
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                ("Correlated Incident Diagnostics (Read-Only)", body)
            }
            "xray" => (
                "Resource Dependency Tree",
                self.pods
                    .iter()
                    .take(40)
                    .map(|p| {
                        let owner = if p.owner.is_empty() { "Standalone" } else { &p.owner };
                        format!("{}/{} -> {} [{}]", p.namespace, p.name, owner, p.status)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            "sql" => (
                "Hanzo SQL (PG18) Pools & Replication",
                format!(
                    "Host:             {}\nSQL Backends:     {}\nStatus:           {}\n\nTip: Wave 2 consolidation reduces per-plugin SQL pools from ~224 idle backends to <=48 bounded fleet connections.",
                    c.hostname,
                    c.postgres_backends,
                    if c.postgres_backends > 50 {
                        "WARN: excessive per-plugin SQL connection pools"
                    } else {
                        "OK: bounded connection count"
                    }
                ),
            ),
            "quorum" => (
                "Quasar Quorum & Control-Plane Listeners",
                format!(
                    "Host:               {}\nKine etcd (:2379):  {}\nQuasar ZAP (:2380): {}\nNodes Ready:        {}/{}\n\nListener ownership is checked read-only; no automatic restarts.",
                    c.hostname,
                    if c.kine_port_2379_open { "OPEN" } else { "CLOSED" },
                    if c.quasar_port_2380_open { "OPEN" } else { "CLOSED" },
                    self.nodes.iter().filter(|n| !n.unhealthy).count(),
                    self.nodes.len(),
                ),
            ),
            "duplicates" => {
                let lines: Vec<String> = c
                    .anomalies
                    .iter()
                    .filter(|a| {
                        matches!(
                            a.code,
                            "LEGACY_EXTERNAL_PLUGIN" | "DUPLICATE_CLOUD_RUNTIME" | "EXCESS_SQL_POOLS"
                        )
                    })
                    .map(|a| {
                        format!(
                            "[{}] {}\n  Evidence: {}\n  Fix:      {}\n",
                            a.severity, a.title, a.evidence, a.remediation
                        )
                    })
                    .collect();
                (
                    "Duplicate Runtimes & Excess Pools",
                    if lines.is_empty() {
                        "No duplicate Cloud runtimes, legacy external plugins, or excess SQL pools detected.".to_string()
                    } else {
                        lines.join("\n")
                    },
                )
            }
            "plugins" => {
                cx.ui.tab = ViewTab::Services;
                cx.ui.status = format!(
                    "Plugins: {} embedded, {} legacy external",
                    c.embedded_plugins.len(),
                    c.standalone_legacy_plugins.len()
                );
                return;
            }
            "processes" => {
                cx.ui.tab = ViewTab::Services;
                cx.ui.status = format!("Process census: {} unified workloads", c.workloads.len());
                return;
            }
            "storage" => {
                cx.ui.tab = ViewTab::Storage;
                if self.kind != ResourceKind::PersistentVolumeClaims {
                    self.kind = ResourceKind::PersistentVolumeClaims;
                    self.reset_read();
                }
                cx.ui.status = "Viewing Storage & PVCs".to_string();
                return;
            }
            other => {
                cx.ui.status = format!("no report called {other}");
                return;
            }
        };
        cx.ui.mode = InputMode::Modal {
            title: title.to_string(),
            body,
            scroll: 0,
        };
    }

    /// Does what an intent asks. What it answers is the next intent, when doing
    /// it asks for another.
    async fn intent(&mut self, intent: Intent, cx: &mut Cx<'_>) -> Option<Intent> {
        match intent {
            Intent::Tab(tab) => {
                cx.ui.tab = tab;
                if let Some(kind) = tab.kind() {
                    if kind != self.kind {
                        self.kind = kind;
                        self.reset_read();
                    }
                    self.due = Instant::now();
                }
            }
            Intent::Open(of) => {
                if of == Of::Namespace {
                    self.spawn_names();
                }
                let size = cx.terminal.size().unwrap_or_default();
                let area = Rect::new(0, 0, size.width, size.height);
                let machine = cx.board.machine();
                let head = screen::Head::of(self.ns.as_deref());
                let anchor = screen::header(
                    screen::frame(area)[0],
                    &head,
                    machine.as_ref().map(|u| u.label.as_str()),
                    cx.board.account.as_deref(),
                    cx.board.cloud(),
                )
                .chips
                .into_iter()
                .find(|c| c.of == of)
                .map(|c| c.rect);
                cx.ui.mode = InputMode::Pick(pick_for(
                    of,
                    cx.board,
                    &self.names,
                    self.ns.as_deref(),
                    anchor,
                ));
            }
            Intent::Menu => match cx.subject.clone() {
                Some(s) => {
                    cx.ui.mode = InputMode::Pick(pick_for(
                        Of::Action(s.acts()),
                        cx.board,
                        &self.names,
                        None,
                        None,
                    ));
                }
                None => cx.ui.status = "nothing selected".to_string(),
            },
            Intent::Facets => {
                let lens = lens_ref(cx.ui, cx.board).clone();
                let mut items: Vec<String> = Facet::ALL
                    .iter()
                    .map(|&f| match lens.facet(f) {
                        Some(v) => format!("{} = {v}", f.label()),
                        None => format!(
                            "{}  ({})",
                            f.label(),
                            self.facet_values(f, cx.ui, cx.board).len()
                        ),
                    })
                    .collect();
                items.push("clear all filters".to_string());
                cx.ui.mode = InputMode::Pick(pick_for(
                    Of::Facets(items),
                    cx.board,
                    &self.names,
                    None,
                    None,
                ));
            }
            Intent::Palette => {
                let units = cx.board.units();
                let rows: Vec<ResourceRow> =
                    self.rows.entries.iter().map(|e| e.row.clone()).collect();
                let services: Vec<UnifiedWorkload> = self
                    .services
                    .entries
                    .iter()
                    .map(|e| e.row.clone())
                    .collect();
                let entries = palette::entries(&self.known(cx.board, &units, &rows, &services));
                cx.ui.mode = InputMode::Palette(Palette::new(entries, self.recents.clone()));
            }
            Intent::Pal(entry) => {
                self.recents.retain(|r| *r != entry.text);
                self.recents.insert(0, entry.text.clone());
                self.recents.truncate(palette::RECENT);
                match entry.what {
                    Pal::Cmd(cmd) => {
                        return input::apply(Resolved::Cmd(cmd), cx.ui, cx.board, cx.len, cx.half);
                    }
                    Pal::Tab(tab) => return Some(Intent::Tab(tab)),
                    Pal::Kind(kind) => {
                        if self.kind != kind {
                            self.kind = kind;
                            self.reset_read();
                        }
                        cx.ui.tab = view_of(kind);
                        cx.ui.status = format!("viewing {}", kind.title());
                    }
                    Pal::Namespace(ns) => {
                        return Some(Intent::Chosen(
                            Of::Namespace,
                            usize::from(ns.is_some()),
                            ns.unwrap_or_else(|| "all".to_string()),
                        ))
                    }
                    Pal::Context(ctx) => {
                        self.kube = KubeProvider::connect(Some(&ctx));
                        self.names = Names::default();
                        self.reset_read();
                        cx.ui.status = format!("switched context to {}", self.kube.context_name);
                    }
                    Pal::Report(name) => self.report(name, cx),
                    Pal::Go(s) => self.go_to(s, cx),
                    Pal::Do(act, s) => self.run(act, s, false, cx),
                }
            }
            Intent::Cmd(cmd) => {
                return input::apply(Resolved::Cmd(cmd), cx.ui, cx.board, cx.len, cx.half);
            }
            Intent::AllNamespaces => {
                self.ns = None;
                self.reset_read();
                cx.ui.status = "Showing all authorized namespaces".to_string();
            }
            Intent::Quit => self.quit = true,
            Intent::Chosen(Of::Action(acts), i, _) => return acts.get(i).copied().map(Intent::Run),
            Intent::Chosen(Of::Account, _, who) => {
                match Config::load(None)
                    .and_then(|mut c| context_switch::select(&mut c, paths::DEFAULT_BRAND, &who))
                {
                    Ok(done) => {
                        // The reader holds the old account's session; a new board reads as the new one.
                        *cx.board = Board::start();
                        cx.board.set_layout(kept_layout(None));
                        cx.ui.status = format!("switched to {}", done.identity);
                        self.due = Instant::now();
                    }
                    Err(e) => cx.ui.status = format!("switch failed: {e:#}"),
                }
            }
            Intent::Chosen(Of::Namespace, i, name) => {
                self.ns = (i != 0).then_some(name);
                self.reset_read();
                cx.ui.status = format!("namespace {}", self.ns.as_deref().unwrap_or("all"));
            }
            Intent::Chosen(Of::Machine, i, _) => cx.board.select(i),
            Intent::Chosen(Of::Facets(_), i, _) => match Facet::ALL.get(i) {
                None => {
                    lens_mut(cx.ui, cx.board).facets = Default::default();
                    cx.ui.status = "filters cleared".to_string();
                }
                Some(&f) => {
                    let values = self.facet_values(f, cx.ui, cx.board);
                    if values.is_empty() {
                        cx.ui.status = format!("nothing to filter by {}", f.label());
                    } else {
                        let current = lens_ref(cx.ui, cx.board).facet(f).map(str::to_string);
                        let mut items = vec!["any".to_string()];
                        items.extend(values);
                        let mut pick =
                            pick_for(Of::Facet(f, items), cx.board, &self.names, None, None);
                        pick.at = current
                            .and_then(|c| pick.items.iter().position(|i| *i == c))
                            .unwrap_or(0);
                        pick.current = Some(pick.at).filter(|&a| a != 0);
                        cx.ui.mode = InputMode::Pick(pick);
                    }
                }
            },
            Intent::Chosen(Of::Facet(f, _), i, value) => {
                lens_mut(cx.ui, cx.board).set_facet(f, (i != 0).then_some(value));
                input::nav(cx.ui, cx.board, 1, input::Go::Top);
            }
            Intent::Keep => keep_layout(None, cx.board.layout()),
            Intent::SignIn => {
                cx.ui.status = sign_in(cx.terminal).await;
                // The reader holds the old session; a new board reads as the account just signed in.
                *cx.board = Board::start();
                cx.board.set_layout(kept_layout(None));
                self.due = Instant::now();
            }
            Intent::Run(act) => match cx.subject.clone() {
                Some(s) => self.run(act, s, false, cx),
                None => cx.ui.status = "nothing selected".to_string(),
            },
            Intent::Confirmed(act, subject) => self.run(act, *subject, true, cx),
        }
        None
    }
}

pub async fn run_tui(cfg: ConsoleConfig) -> Result<()> {
    let ns = if cfg.all_namespaces {
        None
    } else {
        Some(cfg.namespace.unwrap_or_else(|| "hanzo".to_string()))
    };
    let mut app = App::new(
        KubeProvider::connect(cfg.context.as_deref()),
        ns,
        cfg.initial_resource,
        cfg.read_only,
    );
    let mut ui = Ui::new(
        cfg.initial_view,
        if cfg.read_only {
            "Read-only mode (pass --allow-mutations for restart/delete/GPU)".to_string()
        } else {
            "Mutations enabled (each asks to confirm)".to_string()
        },
    );
    let mut pending_machine = cfg.machine;
    let mut board = Board::start();
    board.set_layout(kept_layout(None));
    let started = Instant::now();

    let _raw = Raw::take()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    loop {
        app.drain(&mut ui, &mut board);
        board.poll();
        if let Some(notice) = board.notice.take() {
            ui.status = notice;
        }
        app.tick();
        if let Some(want) = &pending_machine {
            if let Some(i) = board.units().iter().position(|u| u.named(want)) {
                board.select(i);
                pending_machine = None;
            }
        }
        board.settle();
        ui.busy = app.busy();
        ui.spin = (started.elapsed().as_millis() / 100) as usize;

        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        let half = (screen::frame(area)[1].height / 2).max(1) as isize;
        let (len, subject) = {
            let machine = board.machine();
            let shown = project(&app, &ui, &board, machine.as_ref());
            let len = shown.len(ui.tab);
            if len == 0 {
                ui.table.select(None);
            } else if ui.table.selected().is_none_or(|i| i >= len) {
                ui.table.select(Some(0));
            }
            let subject = subject_of(&ui, &board, &shown, &app.pods);
            let acts = subject.as_ref().map(Subject::acts).unwrap_or_default();
            let detail: Option<Detail> = ui.drawer.is_some().then(|| {
                subject.as_ref().map_or_else(Detail::nothing, |s| {
                    drawer::detail(s, &board, app.read_at, app.body_of(s))
                })
            });
            let head = screen::Head::of(app.ns.as_deref());
            let stamp = app.stamp();
            let depth = app.depth;
            let lens = lens_ref(&ui, &board).clone();
            terminal.draw(|f| {
                screen::draw(
                    f,
                    &mut ui,
                    &screen::View {
                        kind: app.kind,
                        ns: app.ns.as_deref(),
                        head: &head,
                        kube: &app.kube,
                        board: &board,
                        rows: &shown.rows,
                        svc: &shown.svc,
                        models: &shown.models,
                        census: &app.census,
                        machine: machine.as_ref(),
                        slice: &shown.slice,
                        lens: &lens,
                        acts: &acts,
                        detail: detail.as_ref(),
                        stamp: &stamp,
                    },
                );
                theme::finish(f.buffer_mut(), depth);
            })?;
            (len, subject)
        };
        if ui.drawer.is_some() {
            app.fetch(subject.as_ref());
        }

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let head = screen::Head::of(app.ns.as_deref());
        let mut intent = match event::read()? {
            Event::Mouse(m) => screen::press(m, area, &mut ui, &mut board, &head, len),
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
                    break;
                }
                input::key(k, &mut ui, &mut board, len, half)
            }
            _ => None,
        };
        if intent.is_none() {
            continue;
        }
        // What the pointer or the key moved the cursor to is what the intent is about.
        let subject = {
            let machine = board.machine();
            let shown = project(&app, &ui, &board, machine.as_ref());
            subject_of(&ui, &board, &shown, &app.pods)
        };
        let mut cx = Cx {
            ui: &mut ui,
            board: &mut board,
            terminal: &mut terminal,
            subject,
            len,
            half,
        };
        while let Some(next) = intent.take() {
            intent = app.intent(next, &mut cx).await;
        }
        if app.quit {
            break;
        }
    }
    keep_layout(None, board.layout());
    Ok(())
}

/// Sends text to the terminal's clipboard (OSC 52).
fn copy(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = io::stdout();
    match write!(out, "\x1b]52;c;{encoded}\x07").and_then(|()| out.flush()) {
        Ok(()) => format!("copied {text}"),
        Err(e) => format!("could not copy: {e}"),
    }
}

/// `hanzo auth login`, in the terminal the console was in: the console steps aside
/// for the device login and comes back when it is done.
async fn sign_in(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> String {
    let _ = raw::leave(&mut io::stdout());
    let done = match Config::load(None) {
        Ok(mut cfg) => crate::iam::login::login(&mut cfg, paths::DEFAULT_BRAND, None).await,
        Err(e) => Err(e),
    };
    let _ = enable_raw_mode();
    let _ = raw::enter(&mut io::stdout());
    let _ = terminal.clear();
    match done {
        Ok(()) => "signed in".to_string(),
        Err(e) => format!("sign in failed: {e:#}"),
    }
}

fn run_interactive_kubectl(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    kubeconfig: Option<&std::path::Path>,
    context: &str,
    args: &[&str],
) -> String {
    let _ = raw::leave(&mut io::stdout());

    let mut cmd = Command::new("kubectl");
    if let Some(kc) = kubeconfig {
        cmd.env("KUBECONFIG", kc);
    }
    if !context.is_empty() && context != "none" {
        cmd.args(["--context", context]);
    }
    cmd.args(args);
    let status = cmd.status();

    let _ = enable_raw_mode();
    let _ = raw::enter(&mut io::stdout());
    let _ = terminal.clear();

    match status {
        Ok(s) => format!("shell exited ({s})"),
        Err(e) => format!("failed to launch kubectl shell: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::input::scope_of;
    use super::*;
    use std::time::Duration;

    #[test]
    fn view_tab_arrows_cycle_1_to_8() {
        let mut t = ViewTab::Machines;
        for expected in ViewTab::ALL.iter().skip(1) {
            t = t.next();
            assert_eq!(t, *expected);
        }
        assert_eq!(t.next(), ViewTab::Machines);
        assert_eq!(ViewTab::Machines.prev(), ViewTab::Usage);
        assert_eq!(ViewTab::from_digit('1'), Some(ViewTab::Machines));
        assert_eq!(ViewTab::from_digit('8'), Some(ViewTab::Usage));
        assert_eq!(ViewTab::from_digit('9'), None);
        assert_eq!(ViewTab::Services.name(), "Services");
    }

    fn row(kind: ResourceKind, ns: &str, name: &str, node: &str) -> ResourceRow {
        ResourceRow {
            kind,
            namespace: ns.into(),
            name: name.into(),
            ready: String::new(),
            status: String::new(),
            restarts: 0,
            node: node.into(),
            age: String::new(),
            detail: String::new(),
            unhealthy: false,
            owner: String::new(),
        }
    }

    #[test]
    fn rows_follow_the_machine_by_its_host_name_never_its_label() {
        let isis = Unit {
            label: "isis".into(),
            host: "dbc".into(),
            ..Default::default()
        };
        let pods = [row(ResourceKind::Pods, "hanzo", "gw-1", "dbc")];
        assert!(
            on_machine(&isis, &pods[0], &pods),
            "a pod on the old host name"
        );
        assert!(!on_machine(
            &isis,
            &row(ResourceKind::Pods, "hanzo", "x", "evo"),
            &pods
        ));
        // An event is on the machine that reported it or the machine of its pod.
        assert!(on_machine(
            &isis,
            &row(ResourceKind::Events, "hanzo", "gw-1", "-"),
            &pods
        ));
        assert!(
            !on_machine(
                &isis,
                &row(ResourceKind::Events, "hanzo", "n", "isis"),
                &pods
            ),
            "a node name is a host name, never matched against the registry's"
        );
        assert!(!on_machine(
            &isis,
            &row(ResourceKind::Events, "hanzo", "other", "-"),
            &pods
        ));
        // The cluster's own things are not a machine's.
        assert!(on_machine(
            &isis,
            &row(ResourceKind::Ingresses, "hanzo", "i", "-"),
            &pods
        ));
    }

    #[test]
    fn only_mutations_ask_to_confirm() {
        let pod = Subject::Row(row(ResourceKind::Pods, "hanzo", "gw-1", "dbc"));
        let acts = pod.acts();
        assert!(acts.contains(&Act::Logs) && acts.contains(&Act::Describe));
        assert_eq!(
            acts.iter()
                .filter(|a| a.mutates())
                .copied()
                .collect::<Vec<_>>(),
            [Act::Delete]
        );
        let deploy = Subject::Row(row(ResourceKind::Deployments, "hanzo", "gw", "-"));
        assert!(deploy.acts().contains(&Act::Restart));
        assert!(!deploy.acts().contains(&Act::Logs));
        let machine = Subject::Machine(Unit::default());
        assert!(machine.acts().contains(&Act::Gpu) && Act::Gpu.mutates());
        assert!(!Act::Open.mutates() && !Act::Describe.mutates() && !Act::Logs.mutates());
        assert!(!Act::CopyId.mutates() && !Act::Browse.mutates());
    }

    #[test]
    fn copy_id_is_for_everything_and_the_browser_only_where_there_is_an_address() {
        let pod = Subject::Row(row(ResourceKind::Pods, "hanzo", "gw-1", "dbc"));
        assert_eq!(pod.id(), "hanzo/gw-1");
        assert!(pod.acts().contains(&Act::CopyId) && !pod.acts().contains(&Act::Browse));
        let node = Subject::Row(row(ResourceKind::Nodes, "", "dgx", "-"));
        assert_eq!(
            node.id(),
            "dgx",
            "a cluster-wide thing has no namespace to name"
        );
        let mut ingress = row(ResourceKind::Ingresses, "hanzo", "web", "-");
        ingress.detail = "https://hanzo.ai, extra".into();
        let ingress = Subject::Row(ingress);
        assert_eq!(ingress.url().as_deref(), Some("https://hanzo.ai"));
        assert!(ingress.acts().contains(&Act::Browse));
        // A model answers on loopback only on the machine that holds it.
        let model = ModelRow {
            id: "zen-7".into(),
            loaded: true,
            port: Some(36900),
            size_gib: None,
        };
        let here = Unit {
            local: true,
            ..Default::default()
        };
        assert_eq!(
            Subject::Model(here, model.clone()).url().as_deref(),
            Some("http://127.0.0.1:36900")
        );
        assert_eq!(Subject::Model(Unit::default(), model.clone()).url(), None);
        let idle = ModelRow {
            loaded: false,
            ..model
        };
        let here = Unit {
            local: true,
            ..Default::default()
        };
        assert_eq!(
            Subject::Model(here, idle).url(),
            None,
            "an unloaded model serves nothing"
        );
        let machine = Subject::Machine(Unit {
            record: Some("dev_isis".into()),
            label: "isis".into(),
            ..Default::default()
        });
        assert_eq!(machine.id(), "dev_isis");
        assert!(!machine.acts().contains(&Act::Browse));
    }

    fn app() -> App {
        App::new(
            KubeProvider::offline("default", "test"),
            Some("hanzo".into()),
            ResourceKind::Pods,
            true,
        )
    }

    fn pod(name: &str, status: &str) -> ResourceRow {
        ResourceRow {
            status: status.into(),
            ..row(ResourceKind::Pods, "hanzo", name, "dbc")
        }
    }

    #[test]
    fn a_pod_that_goes_away_stays_as_done_then_waits_in_the_history() {
        let mut board = Board::default();
        let t0 = Instant::now();
        board.at = Some(t0);
        let mut a = app();
        a.rows
            .observe(t0, vec![pod("gw-1", "Running"), pod("job-1", "Running")]);
        a.rows
            .observe(t0 + Duration::from_secs(5), vec![pod("gw-1", "Running")]);
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let names = |a: &App, ui: &Ui, b: &Board| -> (Vec<String>, Vec<bool>) {
            let s = project(a, ui, b, None);
            (
                s.rows.iter().map(|r| r.name.clone()).collect(),
                s.slice.done.clone(),
            )
        };
        board.at = Some(t0 + Duration::from_secs(10));
        let (n, done) = names(&a, &ui, &board);
        assert_eq!(n, ["gw-1", "job-1"], "the vanished pod stays, last");
        assert_eq!(done, [false, true], "marked done");
        board.at = Some(t0 + Duration::from_secs(120));
        let (n, _) = names(&a, &ui, &board);
        assert_eq!(
            n,
            ["gw-1"],
            "after the grace window it leaves the active view"
        );
        let slice = project(&a, &ui, &board, None).slice;
        assert_eq!(slice.hidden, 1, "and the title can say so");
        ui.lens[ViewTab::Workloads as usize].history = true;
        let (n, _) = names(&a, &ui, &board);
        assert_eq!(n, ["gw-1", "job-1"], "the history shows it again");
    }

    #[test]
    fn the_lens_of_each_view_narrows_only_that_view() {
        let board = Board::default();
        let mut a = app();
        let t0 = Instant::now();
        a.rows.observe(
            t0,
            vec![
                pod("gateway-1", "Running"),
                pod("sql-0", "Running"),
                pod("kv-0", "Failed"),
            ],
        );
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        ui.lens[ViewTab::Workloads as usize].query = "gw".into();
        let s = project(&a, &ui, &board, None);
        assert_eq!(s.rows.len(), 1);
        assert_eq!(s.rows[0].name, "gateway-1");
        assert_eq!((s.slice.ids.len(), s.slice.total), (1, 3));
        ui.tab = ViewTab::Events;
        assert_eq!(
            project(&a, &ui, &board, None).rows.len(),
            3,
            "events keep their own lens"
        );
        ui.tab = ViewTab::Workloads;
        ui.lens[ViewTab::Workloads as usize].query = String::new();
        ui.lens[ViewTab::Workloads as usize].set_facet(Facet::Status, Some("failed".into()));
        let s = project(&a, &ui, &board, None);
        assert_eq!(
            s.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["kv-0"]
        );
    }

    #[test]
    fn a_new_namespace_starts_a_new_read_and_drops_what_an_old_one_brings() {
        let mut a = app();
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let mut board = Board::default();
        let before = a.epoch;
        a.rows.observe(Instant::now(), vec![pod("gw-1", "Running")]);
        a.reset_read();
        assert_eq!(a.epoch, before + 1);
        assert!(
            a.rows.entries.is_empty(),
            "nothing of the old namespace is kept as done"
        );
        a.land(
            Landed::Read {
                epoch: before,
                rows: Ok(vec![pod("old-1", "Running")]),
                health: ClusterHealth::Connected,
                pods: None,
                nodes: None,
                census: None,
            },
            &mut ui,
            &mut board,
        );
        assert!(
            a.rows.entries.is_empty(),
            "a read of the old namespace is dropped"
        );
        a.land(
            Landed::Read {
                epoch: a.epoch,
                rows: Ok(vec![pod("new-1", "Running")]),
                health: ClusterHealth::Connected,
                pods: None,
                nodes: None,
                census: None,
            },
            &mut ui,
            &mut board,
        );
        assert_eq!(a.rows.entries.len(), 1);
        assert!(a.read_at.is_some() && a.problem.is_none());
        assert!(a.stamp().starts_with("read "), "{}", a.stamp());
        a.land(
            Landed::Read {
                epoch: a.epoch,
                rows: Err("connection refused".into()),
                health: ClusterHealth::Degraded("connection refused".into()),
                pods: None,
                nodes: None,
                census: None,
            },
            &mut ui,
            &mut board,
        );
        assert_eq!(
            a.rows.entries.len(),
            1,
            "a failed read keeps the last good list"
        );
        assert!(
            a.stamp().starts_with("cluster unreachable · last read"),
            "{}",
            a.stamp()
        );
        assert!(ui.status.contains("connection refused"));
        assert!(
            a.due > Instant::now(),
            "a failing cluster is read less often"
        );
    }

    #[test]
    fn a_text_that_lands_while_something_else_is_open_waits_to_be_asked_for() {
        let mut a = app();
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let mut board = Board::default();
        a.jobs = 2;
        ui.mode = InputMode::Help { scroll: 0 };
        a.land(
            Landed::Done(Done::Modal("Logs x".into(), "body".into())),
            &mut ui,
            &mut board,
        );
        assert!(matches!(ui.mode, InputMode::Help { .. }));
        assert!(ui.status.contains("Logs x is ready"));
        ui.mode = InputMode::Normal;
        a.land(
            Landed::Done(Done::Modal("Logs y".into(), "body".into())),
            &mut ui,
            &mut board,
        );
        assert!(matches!(&ui.mode, InputMode::Modal { title, .. } if title == "Logs y"));
        assert_eq!(a.jobs, 0);
    }

    #[test]
    fn the_scope_follows_what_is_open() {
        use super::super::keys::Scope;
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        assert_eq!(scope_of(&ui), Scope::List);
        ui.mode = InputMode::Search;
        assert_eq!(scope_of(&ui), Scope::Type);
        ui.mode = InputMode::Normal;
        ui.drawer = Some(drawer::Drawer {
            focused: true,
            ..drawer::Drawer::default()
        });
        assert_eq!(scope_of(&ui), Scope::Drawer);
    }
}
