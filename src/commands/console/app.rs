//! `hanzo console`: the machines, models and workloads of the org, and the cluster
//! under them, in one terminal. Pick a machine and everything below follows it.
//! Every list is searched, filtered, sorted and acted on from the keyboard; the
//! pointer does the same things. Nothing here waits on the network: reads and
//! actions run beside the loop and land on it when they are done.

use super::clean;
use super::drawer::{self, Body, Detail};
use super::input::{self, lens_mut, lens_ref, pick_for, InputMode, Intent, Names, Of, Ui};
use super::keys::Resolved;
use super::lens::{self, narrow, Facet, Ledger, Lens, Slice};
use super::palette::{self, Known, Pal, Palette};
use super::providers::cloud::{
    self, AgentRow, AgentSession, CloudSnapshot, FactoryRun, FactorySnapshot, GpuRun,
};
use super::providers::kubernetes::{ClusterHealth, KubeProvider, ResourceKind, ResourceRow};
use super::providers::workloads::{
    collect_census, CensusSnapshot, UnifiedWorkload, WorkloadRuntime,
};
use super::screen;
use super::theme::{self, Depth};
use crate::commands::raw::{self, Raw};
use crate::commands::up::compute::{Board, FleetModelRow, ModelRow, Pane, TopRow, Unit};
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
use std::sync::atomic::Ordering;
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
    Agents = 8,
    Factory = 9,
}

impl ViewTab {
    pub const ALL: [ViewTab; 10] = [
        Self::Machines,
        Self::Workloads,
        Self::Models,
        Self::Services,
        Self::Network,
        Self::Storage,
        Self::Events,
        Self::Usage,
        Self::Agents,
        Self::Factory,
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
            Self::Agents => "9 Agents",
            Self::Factory => "0 Factory",
        }
    }

    /// Compact tab label used on narrow terminals (< ~112 cols) so all 10 tabs
    /// remain visible and clickable at 80+ cols without clipping `9 Agents` / `0 Factory`.
    pub fn compact_title(self) -> &'static str {
        match self {
            Self::Machines => "1 Mach",
            Self::Workloads => "2 Work",
            Self::Models => "3 Mod",
            Self::Services => "4 Svc",
            Self::Network => "5 Net",
            Self::Storage => "6 Stor",
            Self::Events => "7 Evt",
            Self::Usage => "8 Use",
            Self::Agents => "9 Agt",
            Self::Factory => "0 CI",
        }
    }

    /// The view's name, as the palette says it.
    pub fn name(self) -> &'static str {
        &self.title()[2..]
    }

    pub fn from_digit(c: char) -> Option<Self> {
        match c {
            '1'..='9' => Self::ALL.get((c as u8 - b'1') as usize).copied(),
            '0' => Some(Self::Factory),
            _ => None,
        }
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
    Cancel,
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
            Act::Cancel => "cancel",
            Act::Gpu => "gpu on/off",
            Act::CopyId => "copy id",
            Act::Browse => "open in browser",
        }
    }

    /// Changes something, or runs something inside the cluster: needs
    /// `--allow-mutations`, and a yes.
    pub(super) fn mutates(self) -> bool {
        matches!(
            self,
            Act::Restart | Act::Delete | Act::Cancel | Act::Gpu | Act::Shell
        )
    }

    /// Asks before it does: everything that mutates, and opening an address.
    pub(super) fn asks(self) -> bool {
        self.mutates() || self == Act::Browse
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
    Agent(AgentRow),
    Factory(FactoryRun),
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
            Subject::Agent(a) => a.short_name(),
            Subject::Factory(r) => format!("{} #{}", r.repo_slug(), r.id),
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
            Subject::Agent(a) => a.short_name(),
            Subject::Factory(r) => format!("{} #{}", r.repo_slug(), r.id),
        }
    }

    pub(super) fn kind_name(&self) -> &'static str {
        match self {
            Subject::Row(r) => r.kind.title(),
            Subject::Machine(_) => "machine",
            Subject::Model(..) => "model",
            Subject::Work(_) => "workload",
            Subject::Service(_) => "service",
            Subject::Agent(AgentRow::Agent(s)) if s.local => "local agent",
            Subject::Agent(AgentRow::Agent(_)) => "agent session",
            Subject::Agent(AgentRow::GpuRun(_)) => "gpu job",
            Subject::Factory(_) => "ci run",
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
            Subject::Agent(a) => {
                let host = a.host_display();
                let acct = a.account_display();
                match (host.is_empty(), acct.is_empty()) {
                    (false, false) => format!("{host} ({acct})"),
                    (false, true) => host.to_string(),
                    (true, false) => acct.to_string(),
                    (true, true) => "cloud".to_string(),
                }
            }
            Subject::Factory(r) => r.repo_slug(),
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
            Subject::Agent(a) => a.id_for_copy(),
            Subject::Factory(r) => {
                if r.sha.is_empty() {
                    format!("#{}", r.id)
                } else {
                    format!("#{} {}", r.id, r.short_sha())
                }
            }
        }
    }

    /// What `o` opens: only a validated HTTP(S) address the console really has.
    pub(super) fn url(&self) -> Option<String> {
        let candidate = match self {
            Subject::Row(r) => web(&r.detail),
            Subject::Model(u, m) if u.local && m.loaded => {
                m.port.map(|p| format!("http://127.0.0.1:{p}"))
            }
            Subject::Service(w) => web(&w.detail),
            Subject::Factory(r) if !r.url.is_empty() => Some(r.url.clone()),
            _ => None,
        }?;
        cloud::validated_http_url(&candidate)
    }

    /// What a dialog says before `act` is done to it: the act, the kind, the
    /// name, where it lives and which cluster it is in, one fact to a line.
    pub(super) fn question(&self, act: Act, context: &str) -> Vec<String> {
        let mut said = vec![format!("{}?", act.label())];
        match self {
            Subject::Row(r) => {
                said.push(format!("kind:       {}", r.kind.title()));
                said.push(format!("name:       {}", r.name));
                said.push(format!(
                    "namespace:  {}",
                    if r.namespace.is_empty() {
                        "(cluster-wide)"
                    } else {
                        &r.namespace
                    }
                ));
                said.push(format!("context:    {context}"));
            }
            other => {
                said.push(format!("kind:       {}", other.kind_name()));
                said.push(format!("name:       {}", other.name()));
                said.push(format!("where:      {}", other.place()));
            }
        }
        if act == Act::Browse {
            said.push(format!("address:    {}", self.url().unwrap_or_default()));
        }
        said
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
                if r.kind.deletable() {
                    acts.push(Act::Delete);
                }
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
            Subject::Agent(a) => {
                let mut acts = vec![Act::Open];
                if a.is_cancellable() {
                    acts.push(Act::Cancel);
                }
                acts
            }
            Subject::Factory(_) => vec![Act::Open],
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
    pub models: Vec<FleetModelRow>,
    pub agents: Vec<&'a AgentRow>,
    pub factory: Vec<&'a FactoryRun>,
    /// What the lens of the table in front left, parallel to its rows.
    pub slice: Slice,
}

impl Shown<'_> {
    /// How many rows the table of `tab` has.
    pub(super) fn len(&self, tab: ViewTab) -> usize {
        match tab {
            ViewTab::Services => self.svc.len(),
            ViewTab::Models => self.models.len(),
            ViewTab::Agents => self.agents.len(),
            ViewTab::Factory => self.factory.len(),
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
    let mut slice = Slice::default();
    let mut shown = Shown {
        rows: Vec::new(),
        svc: Vec::new(),
        models: Vec::new(),
        agents: Vec::new(),
        factory: Vec::new(),
        slice: Slice::default(),
    };
    match ui.tab {
        ViewTab::Models => {
            let (fleet_models, model_slice, _, _) = board.slice_fleet_models(how);
            shown.models = fleet_models;
            slice = model_slice;
        }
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
        ViewTab::Agents => {
            let base: Vec<&lens::Entry<AgentRow>> = app.agent_rows.entries.iter().collect();
            slice = narrow(base.iter().map(|e| (&e.row, e.done_since)), how, now);
            shown.agents = slice.ids.iter().map(|&i| &base[i].row).collect();
        }
        ViewTab::Factory => {
            let base: Vec<&lens::Entry<FactoryRun>> = app.factory_rows.entries.iter().collect();
            slice = narrow(base.iter().map(|e| (&e.row, e.done_since)), how, now);
            shown.factory = slice.ids.iter().map(|&i| &base[i].row).collect();
        }
        ViewTab::Machines | ViewTab::Usage => {
            slice = Slice::default();
        }
        ViewTab::Workloads => {
            // Always show ALL fleet/cluster workloads globally across every machine.
            let base: Vec<&lens::Entry<ResourceRow>> = app.rows.entries.iter().collect();
            slice = narrow(base.iter().map(|e| (&e.row, e.done_since)), how, now);
            shown.rows = slice.ids.iter().map(|&i| &base[i].row).collect();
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
        }
    }
    shown.slice = slice;
    shown
}

/// Who the row at `i` of the table in front is, across refreshes.
fn row_key(tab: ViewTab, shown: &Shown, i: usize) -> Option<String> {
    use lens::Item;
    match tab {
        ViewTab::Services => shown.svc.get(i).map(|w| w.key()),
        ViewTab::Models => shown.models.get(i).map(|m| m.key()),
        ViewTab::Agents => shown.agents.get(i).map(|a| a.key()),
        ViewTab::Factory => shown.factory.get(i).map(|r| r.key()),
        ViewTab::Machines | ViewTab::Usage => None,
        _ => shown.rows.get(i).map(|r| r.key()),
    }
}

/// Keeps the cursor on its row. The lists move under it when the cluster is read
/// again or a finished row leaves, and what a key then does is done to the row
/// the person was looking at, not to whichever took its place.
pub(super) fn follow(ui: &mut Ui, shown: &Shown) {
    if let (Some((tab, key)), Some(at)) = (ui.follow.take(), ui.table.selected()) {
        if tab == ui.tab && row_key(tab, shown, at).as_deref() != Some(key.as_str()) {
            let moved = (0..shown.len(tab))
                .find(|&i| row_key(tab, shown, i).as_deref() == Some(key.as_str()));
            if let Some(i) = moved {
                ui.table.select(Some(i));
            }
        }
    }
    ui.follow = ui
        .table
        .selected()
        .and_then(|i| row_key(ui.tab, shown, i))
        .map(|k| (ui.tab, k));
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
                Pane::Agents => board
                    .shown_agents()
                    .get(board.agent)
                    .map(|a| Subject::Agent((*a).clone())),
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
        ViewTab::Models => {
            let row = shown.models.get(at?)?;
            let unit = board
                .units()
                .into_iter()
                .find(|u| u.key == row.machine_key || u.label == row.machine)
                .or_else(|| board.machine())?;
            Some(Subject::Model(unit, row.model.clone()))
        }
        ViewTab::Services => Some(Subject::Service((*shown.svc.get(at?)?).clone())),
        ViewTab::Agents => {
            let idx = at?;
            let mut row = (*shown.agents.get(idx)?).clone();
            if shown.slice.done.get(idx).copied().unwrap_or(false) {
                row.mark_gone();
            }
            Some(Subject::Agent(row))
        }
        ViewTab::Factory => Some(Subject::Factory((*shown.factory.get(at?)?).clone())),
        ViewTab::Usage => None,
        _ => shown.rows.get(at?).map(|r| Subject::Row((*r).clone())),
    }
}

/// How often the drawer reads a row's long form again while it is open.
const BODY_EVERY: Duration = Duration::from_secs(10);
/// How long the drawer rests on a row before it reads it: a cursor held down
/// walks past rows without asking the cluster about each.
const BODY_AFTER: Duration = Duration::from_millis(300);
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

/// A kind whose rows are not read until they are asked for: a secret's long form
/// is not fetched because the cursor passed over it.
fn withheld(kind: ResourceKind) -> bool {
    matches!(kind, ResourceKind::Secrets | ResourceKind::HelmReleases)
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

/// What was lost when a task beside the loop panicked: what it was to bring.
enum Lost {
    Read(u64),
    Cloud,
    Names,
    Body(String),
    Act,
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
    Cloud(Box<CloudSnapshot>),
    Names(Result<Vec<String>, String>),
    Body {
        key: String,
        body: Result<String, String>,
    },
    Done(Done),
    Lost(Lost),
}

impl Landed {
    /// The same, with every text from outside made safe for the terminal.
    fn cleaned(self) -> Landed {
        match self {
            Landed::Read {
                epoch,
                rows,
                health,
                pods,
                nodes,
                census,
            } => Landed::Read {
                epoch,
                rows: rows.map(clean::rows).map_err(|e| clean::line(&e)),
                health: clean::health(health),
                pods: pods.map(clean::rows),
                nodes: nodes.map(clean::rows),
                census: census.map(|mut c| {
                    clean::census(&mut c);
                    c
                }),
            },
            Landed::Cloud(mut snap) => {
                clean::cloud(&mut snap);
                Landed::Cloud(snap)
            }
            Landed::Names(found) => Landed::Names(
                found
                    .map(|l| l.iter().map(|n| clean::line(n)).collect())
                    .map_err(|e| clean::line(&e)),
            ),
            Landed::Body { key, body } => Landed::Body {
                key,
                body: body.map(|t| clean::text(&t)).map_err(|e| clean::line(&e)),
            },
            Landed::Done(done) => Landed::Done(match done {
                Done::Status(s) => Done::Status(clean::line(&s)),
                Done::Changed(s) => Done::Changed(clean::line(&s)),
                Done::Modal(t, b) => Done::Modal(clean::line(&t), clean::text(&b)),
            }),
            Landed::Lost(l) => Landed::Lost(l),
        }
    }
}

/// Runs `work` beside the loop. If it panics, what it was to bring lands as lost,
/// so the loop never waits on something that is gone.
fn beside<F>(tx: UnboundedSender<Landed>, lost: Lost, work: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let task = tokio::spawn(work);
    tokio::spawn(async move {
        if task.await.is_err() {
            let _ = tx.send(Landed::Lost(lost));
        }
    });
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
    cloud_agents: Vec<AgentSession>,
    agents_cloud_ok: Option<bool>,
    gpu_runs: Vec<GpuRun>,
    gpu_runs_ok: Option<bool>,
    cloud_gpus: Vec<crate::commands::gpu::Gpu>,
    gpus_ok: Option<bool>,
    agent_rows: Ledger<AgentRow>,
    factory_meta: FactorySnapshot,
    factory_rows: Ledger<FactoryRun>,
    cloud_read_at: Option<Instant>,
    cloud_due: Instant,
    cloud_reading: bool,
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
    /// The row the drawer has been on, and since when: it is read once it stays.
    watch: Option<(String, Instant)>,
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
        gpu: String::new(),
        status: w.status.clone(),
        account: String::new(),
        stale: false,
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
            cloud_agents: Vec::new(),
            agents_cloud_ok: None,
            gpu_runs: Vec::new(),
            gpu_runs_ok: None,
            cloud_gpus: Vec::new(),
            gpus_ok: None,
            agent_rows: Ledger::default(),
            factory_meta: FactorySnapshot::default(),
            factory_rows: Ledger::default(),
            cloud_read_at: None,
            cloud_due: Instant::now(),
            cloud_reading: false,
            names: Names::default(),
            read_at: None,
            problem: None,
            due: Instant::now(),
            failures: 0,
            epoch: 0,
            reading: None,
            jobs: 0,
            described: HashMap::new(),
            watch: None,
            recents: Vec::new(),
            depth: Depth::detect(),
            read_only,
            quit: false,
            tx,
            rx,
        }
    }

    /// Starts reading again from nothing: the kind, namespace or cluster changed.
    fn reset_read(&mut self) {
        self.epoch += 1;
        self.rows.clear();
        self.read_at = None;
        self.problem = None;
        self.failures = 0;
        self.due = Instant::now();
    }

    /// The namespace changed: the pods it had are not the pods it has.
    fn reset_scope(&mut self) {
        self.reset_read();
        self.pods.clear();
        self.described.clear();
    }

    /// Another cluster: nothing of the last one is kept, so no row, reading or
    /// list of names of it can be taken for this one's.
    fn reset_cluster(&mut self, board: &mut Board) {
        self.reset_scope();
        self.nodes.clear();
        self.services.clear();
        self.census = CensusSnapshot::default();
        self.names = Names::default();
        self.watch = None;
        board.set_top(Vec::new());
    }

    fn busy(&self) -> bool {
        self.reading.is_some() || self.cloud_reading || self.jobs > 0 || self.names.loading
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

    /// Reads the cluster and cloud surfaces when due, beside the loop.
    fn tick(&mut self) {
        let now = Instant::now();
        if self.reading != Some(self.epoch) && now >= self.due {
            self.spawn_read();
        }
        if !self.cloud_reading && now >= self.cloud_due {
            self.spawn_cloud_read();
        }
    }

    fn spawn_cloud_read(&mut self) {
        self.cloud_reading = true;
        let tx = self.tx.clone();
        beside(self.tx.clone(), Lost::Cloud, async move {
            let mut cfg = Config::load(None).unwrap_or_default();
            let snap = cloud::fetch_all_cloud(&mut cfg).await;
            let _ = tx.send(Landed::Cloud(Box::new(snap)));
        });
    }

    /// Rebuilds the `9 Agents` ledger (local coding agents + cloud coding
    /// agent sessions + separated bot agents ONLY — strictly separated from
    /// running GPU jobs) and syncs active managed GPU runs onto the `1 Machines`
    /// global `workloads` pane.
    fn rebuild_agents(&mut self, now: Instant, board: &mut Board) {
        let local_gpu = board
            .local
            .as_ref()
            .and_then(cloud::local_gpu_info_from_machine);
        let bot_agents = board.bot_agent_sessions();
        let gpus_stale = self.gpus_ok == Some(false);
        let combined = cloud::combine_agent_rows(
            &self.census,
            &self.cloud_agents,
            &bot_agents,
            &self.cloud_gpus,
            local_gpu.as_ref(),
            gpus_stale,
        );
        let cloud_top: Vec<TopRow> = self
            .gpu_runs
            .iter()
            .filter_map(GpuRun::to_top_row)
            .collect();
        board.set_cloud_workloads(cloud_top);
        board.set_agents(combined.clone());
        self.agent_rows.observe(now, combined);
    }

    fn agents_source_banner(&self, board: &Board) -> String {
        let local_host = if !self.census.hostname.is_empty() {
            self.census.hostname.as_str()
        } else if !board.host.is_empty() {
            board.host.as_str()
        } else {
            "local"
        };
        let local_count = self.census.agents.len();
        let cloud_reach = match self.agents_cloud_ok {
            Some(true) => cloud::CloudAgentReach::Ok(self.cloud_agents.len()),
            Some(false) if !self.cloud_agents.is_empty() => {
                cloud::CloudAgentReach::Stale(self.cloud_agents.len())
            }
            Some(false) => cloud::CloudAgentReach::Unavailable,
            None => cloud::CloudAgentReach::Unavailable,
        };
        cloud::format_agent_source_banner(local_host, local_count, cloud_reach)
    }

    fn spawn_read(&mut self) {
        let (kind, ns, epoch, tx) = (self.kind, self.ns.clone(), self.epoch, self.tx.clone());
        let known = self.pods.clone();
        let mut kube = self.kube.clone();
        self.reading = Some(epoch);
        beside(self.tx.clone(), Lost::Read(epoch), async move {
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
        beside(self.tx.clone(), Lost::Names, async move {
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
            self.watch = None;
            return;
        };
        if withheld(r.kind) {
            return;
        }
        let key = body_key(r);
        match &self.watch {
            Some((k, _)) if *k == key => {}
            _ => self.watch = Some((key.clone(), Instant::now())),
        }
        let rested = self
            .watch
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= BODY_AFTER);
        // One read at a time, and only of the row the drawer has stayed on.
        if !rested || self.described.values().any(|d| d.inflight) {
            return;
        }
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
        beside(self.tx.clone(), Lost::Body(key.clone()), async move {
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
            Subject::Row(r) if withheld(r.kind) => Body::Text(
                "Not read until you ask: d describes it, Y shows its YAML with the values redacted."
                    .to_string(),
            ),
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
        match landed.cleaned() {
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
                    self.rebuild_agents(now, board);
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
            Landed::Cloud(snap) => {
                self.cloud_reading = false;
                let now = board.now();
                let at = Instant::now();
                self.cloud_read_at = Some(at);
                // Preserve prior cloud agents on poll failure and mark explicitly stale
                // (never conflating failed polling with `done` or erasing active sessions!).
                if snap.agents_ok {
                    self.cloud_agents = snap.agents;
                } else {
                    for a in &mut self.cloud_agents {
                        a.stale = true;
                    }
                }
                self.agents_cloud_ok = Some(snap.agents_ok);

                // Preserve prior GPU runs on poll failure and mark explicitly stale
                // (never wiping running jobs from `workloads` or turning them into `completed`!).
                if snap.gpu_runs_ok {
                    self.gpu_runs = snap.gpu_runs;
                } else {
                    for r in &mut self.gpu_runs {
                        r.stale = true;
                    }
                }
                self.gpu_runs_ok = Some(snap.gpu_runs_ok);

                if snap.gpus_ok {
                    self.cloud_gpus = snap.gpus.clone();
                }
                self.gpus_ok = Some(snap.gpus_ok);
                board.set_cloud_gpus_result(snap.gpus, snap.gpus_ok);
                board.mark_cloud_reachable(snap.cloud_ok);

                // Preserve prior Factory runs on poll failure and mark `factory_meta.stale = true`.
                if snap.factory.error.is_none() {
                    self.factory_meta = snap.factory;
                    self.factory_rows
                        .observe(now, self.factory_meta.runs.clone());
                } else if !self.factory_meta.runs.is_empty() {
                    self.factory_meta.stale = true;
                    self.factory_meta.error = snap.factory.error;
                } else {
                    self.factory_meta = snap.factory;
                }
                self.rebuild_agents(now, board);
                self.cloud_due = at + Duration::from_secs(15);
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
                if let InputMode::Palette(p) = &mut ui.mode {
                    p.refill(self.palette_entries(board));
                }
                if let InputMode::Pick(p) = &mut ui.mode {
                    if matches!(p.of, Of::Namespace) {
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
            Landed::Lost(lost) => match lost {
                Lost::Read(epoch) => {
                    if self.reading == Some(epoch) {
                        self.reading = None;
                    }
                    if epoch == self.epoch {
                        self.failures = self.failures.saturating_add(1).min(5);
                        self.problem = Some("the read stopped unexpectedly".to_string());
                        ui.status =
                            "the cluster read stopped unexpectedly; trying again".to_string();
                        self.due =
                            Instant::now() + Duration::from_secs((3u64 << self.failures).min(30));
                    }
                }
                Lost::Cloud => {
                    self.cloud_reading = false;
                    self.cloud_due = Instant::now() + Duration::from_secs(15);
                }
                Lost::Names => {
                    self.names.loading = false;
                    self.names.fresh = false;
                }
                Lost::Body(key) => {
                    if let Some(d) = self.described.get_mut(&key) {
                        d.inflight = false;
                        d.at = Instant::now();
                        d.body = Body::Failed("the read stopped unexpectedly".to_string());
                    }
                }
                Lost::Act => {
                    self.jobs = self.jobs.saturating_sub(1);
                    ui.status =
                        "the action stopped unexpectedly: look at the cluster before doing it again"
                            .to_string();
                }
            },
            Landed::Done(done) => {
                self.jobs = self.jobs.saturating_sub(1);
                match done {
                    Done::Status(s) => ui.status = s,
                    Done::Changed(s) => {
                        ui.status = s;
                        self.due = Instant::now();
                        self.cloud_due = Instant::now();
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

    /// Every entry the palette offers now.
    fn palette_entries(&self, board: &Board) -> Vec<palette::Entry> {
        let units = board.units();
        let rows: Vec<ResourceRow> = self.rows.entries.iter().map(|e| e.row.clone()).collect();
        let services: Vec<UnifiedWorkload> = self
            .services
            .entries
            .iter()
            .map(|e| e.row.clone())
            .collect();
        let agents: Vec<AgentRow> = self
            .agent_rows
            .entries
            .iter()
            .map(|e| e.row.clone())
            .collect();
        let factory: Vec<FactoryRun> = self
            .factory_rows
            .entries
            .iter()
            .map(|e| e.row.clone())
            .collect();
        palette::entries(&self.known(board, &units, &rows, &services, &agents, &factory))
    }

    /// What the palette can offer: everything the console has read.
    fn known<'a>(
        &'a self,
        board: &'a Board,
        units: &'a [Unit],
        rows: &'a [ResourceRow],
        services: &'a [UnifiedWorkload],
        agents: &'a [AgentRow],
        factory: &'a [FactoryRun],
    ) -> Known<'a> {
        Known {
            board,
            units,
            rows,
            pods: &self.pods,
            services,
            agents,
            factory,
            namespaces: &self.names.list,
            contexts: &self.kube.available_contexts,
        }
    }

    /// The values a facet takes over the list that has the keys.
    fn facet_values(&self, f: Facet, ui: &Ui, board: &Board) -> Vec<String> {
        let machine = board.machine();
        match (ui.tab, board.pane) {
            (ViewTab::Machines, Pane::Machines) => lens::values(board.units().iter(), f),
            (ViewTab::Machines, Pane::Agents) | (ViewTab::Agents, _) => {
                lens::values(self.agent_rows.entries.iter().map(|e| &e.row), f)
            }
            (ViewTab::Models, _) => lens::values(board.fleet_models().0.iter(), f),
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
            (ViewTab::Factory, _) => {
                lens::values(self.factory_rows.entries.iter().map(|e| &e.row), f)
            }
            (ViewTab::Usage, _) => Vec::new(),
            _ => lens::values(self.rows.entries.iter().map(|e| &e.row), f),
        }
    }

    fn spawn_cancel_agent(&mut self, row: AgentRow) {
        let (tx, read_only) = (self.tx.clone(), self.read_only);
        self.jobs += 1;
        beside(self.tx.clone(), Lost::Act, async move {
            let done = match cloud::cancel_agent_row(&row, read_only).await {
                Ok(msg) => Done::Changed(msg),
                Err(e) => Done::Status(format!("cancel failed: {e}")),
            };
            let _ = tx.send(Landed::Done(done));
        });
    }

    /// The action that goes to the network runs beside the loop and lands as a
    /// status, a changed cluster or a text to read.
    fn spawn_act(&mut self, act: Act, r: ResourceRow) {
        let (kube, tx, read_only) = (self.kube.clone(), self.tx.clone(), self.read_only);
        self.jobs += 1;
        beside(self.tx.clone(), Lost::Act, async move {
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
                ui.tab = ViewTab::Models;
                ui.lens[ViewTab::Models as usize] = Lens {
                    query: m.id,
                    ..Lens::default()
                };
                ui.table.select(Some(0));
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
            Subject::Agent(a) => {
                ui.tab = ViewTab::Agents;
                ui.lens[ViewTab::Agents as usize] = Lens {
                    query: a.id_for_copy(),
                    history: true,
                    ..Lens::default()
                };
                ui.table.select(Some(0));
            }
            Subject::Factory(r) => {
                ui.tab = ViewTab::Factory;
                ui.lens[ViewTab::Factory as usize] = Lens {
                    query: format!("#{}", r.id),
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
        // Read-only is checked every time, a yes included.
        if act.mutates() && self.read_only {
            cx.ui.status = format!("read-only: {} needs --allow-mutations", act.label());
            return;
        }
        if act == Act::Browse && subject.url().is_none() {
            cx.ui.status = format!("{} has no address to open", subject.short());
            return;
        }
        if act.asks() && !confirmed {
            cx.ui.mode = InputMode::Confirm {
                act,
                subject: Box::new(subject),
            };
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
            (Act::Models, Subject::Machine(_)) => ui.tab = ViewTab::Models,
            (Act::Workloads, Subject::Machine(_)) => cx.board.pane = Pane::Workloads,
            (Act::Gpu, Subject::Machine(u)) => ui.status = cx.board.toggle_gpu_of(u),
            (Act::Cancel, Subject::Agent(a)) => {
                if !a.is_cancellable() {
                    ui.status = format!("{} cannot be cancelled ({})", a.short_name(), a.status_display());
                } else {
                    self.spawn_cancel_agent(a.clone());
                    ui.status = format!("cancelling {}…", a.short_name());
                }
            }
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
                        "Cluster:     {} ({})\nNodes:       {}/{} Ready\nPods:        {} total ({} unhealthy)\nAnomalies:   {}\nQuasar 2380: {}\nSQL pools:   {} backends\nEmbedded:    {}",
                        self.kube.context_name,
                        self.kube.server,
                        ready,
                        self.nodes.len(),
                        self.pods.len(),
                        unhealthy,
                        c.anomalies.len(),
                        if c.quasar_port_2380_open { "OPEN" } else { "CLOSED" },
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
                    "Host:               {}\nQuasar ZAP (:2380): {}\nNodes Ready:        {}/{}\n\nListener ownership is checked read-only; no automatic restarts.",
                    c.hostname,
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
                if matches!(tab, ViewTab::Agents | ViewTab::Factory) && self.cloud_read_at.is_none()
                {
                    self.cloud_due = Instant::now();
                }
                if let Some(kind) = tab.kind() {
                    if kind != self.kind {
                        self.kind = kind;
                        self.reset_read();
                    }
                    self.due = Instant::now();
                }
            }
            Intent::Open(of) => {
                if matches!(of, Of::Namespace) {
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
                .find(|c| c.of.is(&of))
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
                        Of::Action(s.acts(), Box::new(s)),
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
                // The namespaces are listed before the palette is asked for them.
                if !self.names.fresh && !self.names.loading {
                    self.spawn_names();
                }
                let entries = self.palette_entries(cx.board);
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
                        self.reset_cluster(cx.board);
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
                self.reset_scope();
                cx.ui.status = "Showing all authorized namespaces".to_string();
            }
            Intent::Quit => self.quit = true,
            // The menu was opened on a row: it is that row, not whichever is under
            // the cursor when the choice is made, that the act is done to.
            Intent::Chosen(Of::Action(acts, subject), i, _) => {
                return acts.get(i).map(|&act| Intent::Do(act, subject))
            }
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
                        self.cloud_due = Instant::now();
                    }
                    Err(e) => cx.ui.status = format!("switch failed: {e:#}"),
                }
            }
            Intent::Chosen(Of::Namespace, i, name) => {
                self.ns = (i != 0).then_some(name);
                self.reset_scope();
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
                self.cloud_due = Instant::now();
            }
            Intent::Run(act) => match cx.subject.clone() {
                Some(s) => self.run(act, s, false, cx),
                None => cx.ui.status = "nothing selected".to_string(),
            },
            Intent::Do(act, subject) => self.run(act, *subject, false, cx),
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

    let terminal_mode = Raw::take()?;
    let ended = raw::ended();
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    app.spawn_names();

    loop {
        if ended.load(Ordering::SeqCst) || terminal_mode.disconnected() {
            break;
        }
        app.drain(&mut ui, &mut board);
        board.poll();
        if let Some(notice) = board.notice.take() {
            ui.status = notice;
        }
        if let Some(why) = raw::panicked() {
            ui.status = why;
        }
        // Whatever set it, the status line holds no control character.
        tidy_status(&mut ui);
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
            follow(&mut ui, &shown);
            let subject = subject_of(&ui, &board, &shown, &app.pods);
            let acts = subject.as_ref().map(Subject::acts).unwrap_or_default();
            let detail: Option<Detail> = ui.drawer.is_some().then(|| {
                subject.as_ref().map_or_else(Detail::nothing, |s| {
                    let read_at = match s {
                        Subject::Agent(_) | Subject::Factory(_) => app.cloud_read_at,
                        _ => app.read_at,
                    };
                    drawer::detail(s, &board, read_at, app.body_of(s))
                })
            });
            let head = screen::Head::of(app.ns.as_deref());
            let stamp = app.stamp();
            let agents_banner = app.agents_source_banner(&board);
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
                        agents: &shown.agents,
                        agents_banner: &agents_banner,
                        factory: &shown.factory,
                        factory_meta: &app.factory_meta,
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
        let event = event::read()?;
        // The cursor is put where the person puts it: it follows its row again
        // from the next frame.
        ui.follow = None;
        let mut intent = match event {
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

/// The status line, made clean of whatever put a control character in it.
fn tidy_status(ui: &mut Ui) {
    if clean::dirty(&ui.status) {
        ui.status = clean::line(&ui.status);
    }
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

/// `hanzo login`, in the terminal the console was in: the console steps aside
/// for the device login and comes back when it is done.
async fn sign_in(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> String {
    let _ = raw::leave(&mut io::stdout());
    let done = match Config::load(None) {
        Ok(mut cfg) => crate::iam::login::login(&mut cfg, paths::DEFAULT_BRAND, None, None).await,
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
    use ratatui::{TerminalOptions, Viewport};
    use std::time::Duration;

    #[test]
    fn view_tab_arrows_cycle_1_to_0() {
        let mut t = ViewTab::Machines;
        for expected in ViewTab::ALL.iter().skip(1) {
            t = t.next();
            assert_eq!(t, *expected);
        }
        assert_eq!(t.next(), ViewTab::Machines);
        assert_eq!(ViewTab::Machines.prev(), ViewTab::Factory);
        assert_eq!(ViewTab::from_digit('1'), Some(ViewTab::Machines));
        assert_eq!(ViewTab::from_digit('8'), Some(ViewTab::Usage));
        assert_eq!(ViewTab::from_digit('9'), Some(ViewTab::Agents));
        assert_eq!(ViewTab::from_digit('0'), Some(ViewTab::Factory));
        assert_eq!(ViewTab::Services.name(), "Services");
        assert_eq!(ViewTab::Agents.name(), "Agents");
        assert_eq!(ViewTab::Factory.name(), "Factory");
    }

    #[test]
    fn subject_url_rejects_non_http_and_whitespace_urls() {
        let good = Subject::Factory(FactoryRun {
            id: 1,
            org: "hanzoai".into(),
            repo: "cli".into(),
            url: "https://git.zt/hanzoai/cli/actions/runs/1".into(),
            ..Default::default()
        });
        assert_eq!(
            good.url().as_deref(),
            Some("https://git.zt/hanzoai/cli/actions/runs/1")
        );
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://git.zt/hanzoai/cli actions/1",
            "https://git.zt/hanzoai/cli\nfoo",
        ] {
            let s = Subject::Factory(FactoryRun {
                id: 1,
                org: "hanzoai".into(),
                repo: "cli".into(),
                url: bad.into(),
                ..Default::default()
            });
            assert!(s.url().is_none(), "accepted bad url {bad:?}");
            assert!(!s.acts().contains(&Act::Browse));
        }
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
            uid: String::new(),
            containers: Vec::new(),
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
            [Act::Shell, Act::Delete],
            "a shell in a pod runs something in the cluster: it asks like a delete"
        );
        let deploy = Subject::Row(row(ResourceKind::Deployments, "hanzo", "gw", "-"));
        assert!(deploy.acts().contains(&Act::Restart));
        assert!(!deploy.acts().contains(&Act::Logs));
        let machine = Subject::Machine(Unit::default());
        assert!(machine.acts().contains(&Act::Gpu) && Act::Gpu.mutates());
        assert!(!Act::Open.mutates() && !Act::Describe.mutates() && !Act::Logs.mutates());
        assert!(!Act::CopyId.mutates() && !Act::Browse.mutates());
        assert!(Act::Shell.mutates() && Act::Shell.asks());
        assert!(
            Act::Browse.asks() && !Act::CopyId.asks(),
            "opening an address asks, though it changes nothing"
        );
    }

    #[test]
    fn delete_is_offered_only_for_what_a_list_may_delete_and_the_question_names_all_of_it() {
        for kind in [
            ResourceKind::Namespaces,
            ResourceKind::Nodes,
            ResourceKind::PersistentVolumes,
            ResourceKind::Crds,
        ] {
            let s = Subject::Row(row(kind, "", "x", "-"));
            assert!(!s.acts().contains(&Act::Delete), "{}", kind.title());
        }
        for kind in [
            ResourceKind::Pods,
            ResourceKind::Jobs,
            ResourceKind::ConfigMaps,
        ] {
            let s = Subject::Row(row(kind, "hanzo", "x", "-"));
            assert!(s.acts().contains(&Act::Delete), "{}", kind.title());
        }
        let pod = Subject::Row(row(ResourceKind::Pods, "hanzo", "gw-1", "dbc"));
        let said = pod.question(Act::Delete, "k3s-prod").join("\n");
        for want in ["delete?", "pods", "gw-1", "hanzo", "k3s-prod"] {
            assert!(said.contains(want), "{want}: {said}");
        }
        let mut ingress = row(ResourceKind::Ingresses, "hanzo", "web", "-");
        ingress.detail = "https://hanzo.ai".into();
        let said = Subject::Row(ingress)
            .question(Act::Browse, "k3s-prod")
            .join("\n");
        assert!(
            said.contains("open in browser?") && said.contains("https://hanzo.ai"),
            "{said}"
        );
        let said = Subject::Machine(Unit {
            label: "isis".into(),
            ..Default::default()
        })
        .question(Act::Gpu, "k3s-prod")
        .join("\n");
        assert!(said.contains("machine") && said.contains("isis"), "{said}");
    }

    fn terminal() -> Terminal<CrosstermBackend<io::Stdout>> {
        Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap()
    }

    fn run_act(a: &mut App, ui: &mut Ui, act: Act, subject: Subject, confirmed: bool) {
        let mut board = Board::default();
        let mut terminal = terminal();
        let mut cx = Cx {
            ui,
            board: &mut board,
            terminal: &mut terminal,
            subject: None,
            len: 0,
            half: 1,
        };
        a.run(act, subject, confirmed, &mut cx);
    }

    #[test]
    fn read_only_refuses_every_act_that_mutates_a_shell_and_a_yes_included() {
        let mut a = app();
        assert!(a.read_only);
        let pod = Subject::Row(row(ResourceKind::Pods, "hanzo", "gw-1", "dbc"));
        for act in [Act::Shell, Act::Delete, Act::Restart, Act::Gpu] {
            for confirmed in [false, true] {
                let mut ui = Ui::new(ViewTab::Workloads, String::new());
                run_act(&mut a, &mut ui, act, pod.clone(), confirmed);
                assert!(
                    matches!(ui.mode, InputMode::Normal),
                    "{act:?} {confirmed}: no dialog in read-only"
                );
                assert!(
                    ui.status.contains("read-only") && ui.status.contains("--allow-mutations"),
                    "{act:?} {confirmed}: {}",
                    ui.status
                );
            }
        }
        assert_eq!(a.jobs, 0, "nothing was started");
    }

    #[test]
    fn a_shell_and_an_address_ask_first_and_the_asking_is_the_same_everywhere() {
        let mut a = app();
        a.read_only = false;
        let pod = Subject::Row(row(ResourceKind::Pods, "hanzo", "gw-1", "dbc"));
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        run_act(&mut a, &mut ui, Act::Shell, pod, false);
        assert!(
            matches!(
                &ui.mode,
                InputMode::Confirm {
                    act: Act::Shell,
                    ..
                }
            ),
            "the shell waits for a yes"
        );
        let mut ingress = row(ResourceKind::Ingresses, "hanzo", "web", "-");
        ingress.detail = "https://hanzo.ai".into();
        let mut ui = Ui::new(ViewTab::Network, String::new());
        run_act(&mut a, &mut ui, Act::Browse, Subject::Row(ingress), false);
        assert!(
            matches!(
                &ui.mode,
                InputMode::Confirm {
                    act: Act::Browse,
                    ..
                }
            ),
            "the browser waits for a yes and the dialog shows the address"
        );
        // Read-only does not stop looking at an address, only asking first.
        a.read_only = true;
        let mut ingress = row(ResourceKind::Ingresses, "hanzo", "web", "-");
        ingress.detail = "https://hanzo.ai".into();
        let mut ui = Ui::new(ViewTab::Network, String::new());
        run_act(&mut a, &mut ui, Act::Browse, Subject::Row(ingress), false);
        assert!(matches!(ui.mode, InputMode::Confirm { .. }));
        // Nothing to open is said, not asked.
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let pod = Subject::Row(row(ResourceKind::Pods, "hanzo", "gw-1", "dbc"));
        run_act(&mut a, &mut ui, Act::Browse, pod, false);
        assert!(matches!(ui.mode, InputMode::Normal));
        assert!(ui.status.contains("no address"), "{}", ui.status);
    }

    #[tokio::test]
    async fn a_menu_does_its_act_to_the_row_it_was_opened_on_however_the_cursor_moved() {
        let mut a = app();
        a.read_only = false;
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let mut board = Board::default();
        let mut terminal = terminal();
        let (first, second) = (
            Subject::Row(row(ResourceKind::Pods, "hanzo", "first-0", "dbc")),
            Subject::Row(row(ResourceKind::Pods, "hanzo", "second-0", "dbc")),
        );
        let mut cx = Cx {
            ui: &mut ui,
            board: &mut board,
            terminal: &mut terminal,
            subject: Some(first),
            len: 2,
            half: 1,
        };
        assert!(a.intent(Intent::Menu, &mut cx).await.is_none());
        let InputMode::Pick(p) = cx.ui.mode.clone() else {
            panic!("the menu is open")
        };
        let at = p
            .items
            .iter()
            .position(|i| i.starts_with("delete"))
            .unwrap();
        // The lists moved: the row under the cursor is another one now.
        cx.subject = Some(second);
        let next = a
            .intent(
                Intent::Chosen(p.of.clone(), at, p.items[at].clone()),
                &mut cx,
            )
            .await;
        let Some(Intent::Do(Act::Delete, subject)) = next else {
            panic!("{next:?}")
        };
        assert_eq!(subject.name(), "hanzo/first-0");
        // And the dialog that follows is about that one.
        a.intent(Intent::Do(Act::Delete, subject), &mut cx).await;
        assert!(
            matches!(&cx.ui.mode, InputMode::Confirm { subject, .. } if subject.name() == "hanzo/first-0")
        );
    }

    fn rows_of<'a>(names: &[&'a ResourceRow]) -> Shown<'a> {
        Shown {
            rows: names.to_vec(),
            svc: Vec::new(),
            models: Vec::new(),
            agents: Vec::new(),
            factory: Vec::new(),
            slice: Slice::default(),
        }
    }

    #[test]
    fn the_cursor_stays_on_its_row_when_the_list_moves_and_a_key_puts_it_where_it_is_pressed() {
        let (a, b, c, x) = (
            pod("a-0", "Running"),
            pod("b-0", "Running"),
            pod("c-0", "Running"),
            pod("x-0", "Running"),
        );
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        ui.table.select(Some(1));
        follow(&mut ui, &rows_of(&[&a, &b, &c]));
        // A new row sorts in above: b is third now, and the cursor goes with it.
        follow(&mut ui, &rows_of(&[&x, &a, &b, &c]));
        assert_eq!(ui.table.selected(), Some(2));
        // The row leaves: the cursor stays where it was, on whatever is there.
        follow(&mut ui, &rows_of(&[&x, &a, &c]));
        assert_eq!(ui.table.selected(), Some(2));
        // A key moved the cursor: the list is not to move it back.
        ui.table.select(Some(0));
        ui.follow = None;
        follow(&mut ui, &rows_of(&[&a, &x, &c]));
        assert_eq!(ui.table.selected(), Some(0));
        // Another view starts over.
        ui.tab = ViewTab::Events;
        follow(&mut ui, &rows_of(&[&x, &a]));
        assert_eq!(ui.table.selected(), Some(0));
    }

    #[test]
    fn what_lands_is_cleaned_of_everything_a_terminal_would_obey() {
        let mut a = app();
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let mut board = Board::default();
        let mut bad = pod("gw-\x1b[2J1", "Run\x07ning");
        bad.detail = "http://x.example/\x1b]0;t\x07".into();
        bad.owner = "o\u{9b}\n".into();
        let census = CensusSnapshot {
            hostname: "h\x1b[1m".into(),
            workloads: vec![UnifiedWorkload {
                name: "svc\x1b".into(),
                runtime: WorkloadRuntime::Process,
                host: "h\x1b".into(),
                pid: None,
                ppid: None,
                status: "up\x07".into(),
                cpu_pct: 0.0,
                mem_pct: 0.0,
                detail: "d\x1b".into(),
                unhealthy: false,
            }],
            ..CensusSnapshot::default()
        };
        a.land(
            Landed::Read {
                epoch: a.epoch,
                rows: Ok(vec![bad.clone()]),
                health: ClusterHealth::Degraded("slow\x1b[2J".into()),
                pods: Some(vec![bad.clone()]),
                nodes: Some(vec![bad]),
                census: Some(Box::new(census)),
            },
            &mut ui,
            &mut board,
        );
        let rows: Vec<&ResourceRow> = a
            .rows
            .entries
            .iter()
            .map(|e| &e.row)
            .chain(&a.pods)
            .chain(&a.nodes)
            .collect();
        assert_eq!(rows.len(), 3);
        for r in rows {
            for text in [&r.name, &r.status, &r.detail, &r.owner] {
                assert!(!clean::dirty(text), "{text:?}");
            }
        }
        assert_eq!(a.rows.entries[0].row.name, "gw-[2J1");
        assert!(a.services.entries.iter().all(|e| !clean::dirty(&e.row.name)
            && !clean::dirty(&e.row.status)
            && !clean::dirty(&e.row.detail)));
        assert!(!clean::dirty(&a.census.hostname));
        assert!(matches!(&a.kube.health, ClusterHealth::Degraded(s) if !clean::dirty(s)));
        // A failed read says why, in a status that holds no escape.
        a.land(
            Landed::Read {
                epoch: a.epoch,
                rows: Err("refused\x1b]52;c;ZXZpbA==\x07".into()),
                health: ClusterHealth::Offline("no\x1b".into()),
                pods: None,
                nodes: None,
                census: None,
            },
            &mut ui,
            &mut board,
        );
        assert!(
            ui.status.contains("refused") && !clean::dirty(&ui.status),
            "{:?}",
            ui.status
        );
        // A describe lands with its line breaks and nothing else.
        a.described.insert(
            "k".into(),
            Reading {
                at: Instant::now(),
                body: Body::Loading,
                inflight: true,
            },
        );
        a.land(
            Landed::Body {
                key: "k".into(),
                body: Ok("Name: x\x1b[2J\n\tLabel: y\u{9b}".into()),
            },
            &mut ui,
            &mut board,
        );
        assert!(
            matches!(&a.described["k"].body, Body::Text(t) if t == "Name: x[2J\n    Label: y"),
            "{:?}",
            a.described["k"].body
        );
        // An action's answer, as a status and as a text to read.
        a.jobs = 2;
        a.land(
            Landed::Done(Done::Status("failed\x1b[31m".into())),
            &mut ui,
            &mut board,
        );
        assert_eq!(ui.status, "failed[31m");
        a.land(
            Landed::Done(Done::Modal("Logs\x1b".into(), "l1\x1b[2J\nl2\x07".into())),
            &mut ui,
            &mut board,
        );
        assert!(
            matches!(&ui.mode, InputMode::Modal { title, body, .. } if title == "Logs" && body == "l1[2J\nl2")
        );
        // The names of the namespaces.
        a.land(
            Landed::Names(Ok(vec!["a\x1bb".into(), "c".into()])),
            &mut ui,
            &mut board,
        );
        assert_eq!(a.names.list, ["ab", "c"]);
    }

    #[test]
    fn the_status_line_is_made_clean_whatever_set_it() {
        let mut ui = Ui::new(ViewTab::Workloads, "x\x1b[2Jy\n".into());
        tidy_status(&mut ui);
        assert_eq!(ui.status, "x[2Jy ");
        tidy_status(&mut ui);
        assert_eq!(ui.status, "x[2Jy ", "a clean one is left alone");
    }

    #[test]
    fn another_cluster_keeps_nothing_of_the_last_one() {
        let mut a = app();
        let mut board = Board::default();
        a.pods = vec![pod("old-0", "Running")];
        a.nodes = vec![row(ResourceKind::Nodes, "", "old-node", "-")];
        a.census.hostname = "old".into();
        a.services.observe(Instant::now(), Vec::new());
        a.rows
            .observe(Instant::now(), vec![pod("old-0", "Running")]);
        a.names.list = vec!["old-ns".into()];
        a.names.fresh = true;
        a.described.insert(
            "k".into(),
            Reading {
                at: Instant::now(),
                body: Body::Text("old".into()),
                inflight: false,
            },
        );
        let epoch = a.epoch;
        a.reset_cluster(&mut board);
        assert!(a.epoch > epoch);
        assert!(a.pods.is_empty() && a.nodes.is_empty() && a.rows.entries.is_empty());
        assert!(a.services.entries.is_empty() && a.described.is_empty());
        assert!(a.census.hostname.is_empty() && a.names.list.is_empty() && !a.names.fresh);
        assert!(board.top.entries.is_empty());
        // A namespace change drops the pods it had, and keeps the cluster's own.
        a.pods = vec![pod("old-0", "Running")];
        a.nodes = vec![row(ResourceKind::Nodes, "", "n", "-")];
        a.reset_scope();
        assert!(a.pods.is_empty());
        assert_eq!(a.nodes.len(), 1);
        // A change of view drops only the rows.
        a.pods = vec![pod("old-0", "Running")];
        a.reset_read();
        assert_eq!(a.pods.len(), 1);
    }

    #[tokio::test]
    async fn a_task_beside_the_loop_that_panics_lands_as_lost_and_the_loop_stops_waiting() {
        let mut a = app();
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let mut board = Board::default();
        a.jobs = 1;
        a.reading = Some(a.epoch);
        a.names.loading = true;
        a.described.insert(
            "k".into(),
            Reading {
                at: Instant::now(),
                body: Body::Loading,
                inflight: true,
            },
        );
        beside(a.tx.clone(), Lost::Act, async {
            panic!("an action fell over")
        });
        beside(a.tx.clone(), Lost::Read(a.epoch), async {
            panic!("a read fell over")
        });
        beside(a.tx.clone(), Lost::Names, async {
            panic!("names fell over")
        });
        beside(a.tx.clone(), Lost::Body("k".into()), async {
            panic!("a body fell over")
        });
        for _ in 0..4 {
            let landed = tokio::time::timeout(Duration::from_secs(5), a.rx.recv())
                .await
                .expect("a loss lands")
                .unwrap();
            assert!(matches!(landed, Landed::Lost(_)));
            a.land(landed, &mut ui, &mut board);
        }
        assert_eq!(a.jobs, 0);
        assert_eq!(
            a.reading, None,
            "the next read is not waiting on the dead one"
        );
        assert!(a.problem.is_some() && a.failures > 0 && a.due > Instant::now());
        assert!(!a.names.loading);
        assert!(!a.described["k"].inflight);
        assert!(matches!(a.described["k"].body, Body::Failed(_)));
        assert!(ui.status.contains("stopped unexpectedly"), "{}", ui.status);
    }

    #[tokio::test]
    async fn the_drawer_reads_a_row_only_once_it_stays_one_read_at_a_time_and_never_a_secret() {
        let mut a = app();
        let (p1, p2) = (pod("a-0", "Running"), pod("b-0", "Running"));
        let secret = row(ResourceKind::Secrets, "hanzo", "tls", "-");
        a.fetch(Some(&Subject::Row(p1.clone())));
        assert!(
            a.described.is_empty(),
            "a row that was only passed over is not read"
        );
        tokio::time::sleep(BODY_AFTER + Duration::from_millis(60)).await;
        a.fetch(Some(&Subject::Row(p1.clone())));
        assert_eq!(a.described.len(), 1);
        assert!(a.described.values().all(|d| d.inflight));
        // While that one is out, the next is not asked for.
        a.fetch(Some(&Subject::Row(p2.clone())));
        tokio::time::sleep(BODY_AFTER + Duration::from_millis(60)).await;
        a.fetch(Some(&Subject::Row(p2)));
        assert_eq!(a.described.len(), 1, "one in flight at a time");
        // A secret is never read because the cursor rests on it.
        a.described.clear();
        a.fetch(Some(&Subject::Row(secret.clone())));
        tokio::time::sleep(BODY_AFTER + Duration::from_millis(60)).await;
        a.fetch(Some(&Subject::Row(secret.clone())));
        assert!(a.described.is_empty());
        let shown = a.body_of(&Subject::Row(secret));
        assert!(
            matches!(&shown, Body::Text(t) if t.contains("Not read until you ask")),
            "{shown:?}"
        );
        // Leaving the row forgets it was rested on.
        a.fetch(None);
        assert!(a.watch.is_none());
    }

    #[tokio::test]
    async fn the_palette_lists_the_namespaces_without_the_dropdown_and_takes_any_typed_one() {
        let mut a = app();
        let mut ui = Ui::new(ViewTab::Workloads, String::new());
        let mut board = Board::default();
        let mut terminal = terminal();
        let mut cx = Cx {
            ui: &mut ui,
            board: &mut board,
            terminal: &mut terminal,
            subject: None,
            len: 0,
            half: 1,
        };
        assert!(a.intent(Intent::Palette, &mut cx).await.is_none());
        assert!(a.names.loading, "opening the palette reads the namespaces");
        let InputMode::Palette(p) = &cx.ui.mode else {
            panic!()
        };
        assert!(!p.list().any(|e| e.text == "namespace alpha"));
        // They land while it is open: the open palette has them.
        a.land(
            Landed::Names(Ok(vec!["alpha".into(), "beta".into()])),
            cx.ui,
            cx.board,
        );
        let InputMode::Palette(p) = &mut cx.ui.mode else {
            panic!()
        };
        assert!(p.list().any(|e| e.text == "namespace alpha"));
        // Any namespace is gone to by typing it, the list or not.
        for c in "ns gamma".chars() {
            p.edit(&Resolved::Text(c));
        }
        let first = p.chosen().cloned().unwrap();
        assert_eq!(first.text, "namespace gamma");
        let next = a.intent(Intent::Pal(Box::new(first)), &mut cx).await;
        let Some(Intent::Chosen(Of::Namespace, i, name)) = next else {
            panic!("{next:?}")
        };
        a.intent(Intent::Chosen(Of::Namespace, i, name), &mut cx)
            .await;
        assert_eq!(a.ns.as_deref(), Some("gamma"));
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

    #[test]
    fn failed_cloud_poll_preserves_jobs_agents_and_factory_as_stale_then_recovers_cleanly() {
        let mut a = app();
        let mut ui = Ui::new(ViewTab::Machines, String::new());
        let mut board = Board::default();

        // Tick 1: Live poll succeeds with active GPU job `j1`, active cloud agent `s1`, and Factory run `#10`.
        a.land(
            Landed::Cloud(Box::new(CloudSnapshot {
                agents: vec![AgentSession {
                    id: "s1".into(),
                    agent: "claude".into(),
                    host: "dgx".into(),
                    status: "running".into(),
                    title: "live work".into(),
                    ..Default::default()
                }],
                agents_ok: true,
                gpu_runs: vec![GpuRun {
                    id: "j1".into(),
                    status: "running".into(),
                    host: "dgx".into(),
                    gpu: "GB10 122G 4%".into(),
                    zoo_family: "zen7".into(),
                    study_id: "qual".into(),
                    ..Default::default()
                }],
                gpu_runs_ok: true,
                gpus: crate::commands::gpu::decode_gpus(&serde_json::json!({
                    "gpus": [{"id": "dev_dgx:0", "device_id": "dev_dgx", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 4.0, "status": "busy"}]
                }))
                .unwrap(),
                gpus_ok: true,
                cloud_ok: true,
                factory: FactorySnapshot {
                    runs: vec![FactoryRun {
                        id: 10,
                        org: "hanzoai".into(),
                        repo: "cli".into(),
                        verdict: "in_progress".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                errors: Vec::new(),
            })),
            &mut ui,
            &mut board,
        );
        assert_eq!(a.gpu_runs.len(), 1);
        assert!(!a.gpu_runs[0].stale);
        assert_eq!(a.cloud_agents.len(), 1);
        assert!(!a.cloud_agents[0].stale);
        let w1 = board.workloads(None);
        assert_eq!(w1.len(), 1);
        assert!(!w1[0].stale);
        assert_eq!(w1[0].status, "running");

        // Tick 2: Polling fails (`gpu_runs_ok=false`, `agents_ok=false`, `factory.error=Some(...)`) with empty vecs.
        // Active job `j1`, agent `s1`, and Factory run `#10` MUST NOT vanish or become `completed`/`done` —
        // they stay preserved and explicitly marked `stale`!
        a.land(
            Landed::Cloud(Box::new(CloudSnapshot {
                agents: Vec::new(),
                agents_ok: false,
                gpu_runs: Vec::new(),
                gpu_runs_ok: false,
                gpus: Vec::new(),
                gpus_ok: false,
                cloud_ok: false,
                factory: FactorySnapshot {
                    error: Some("timed out after 15s".into()),
                    ..Default::default()
                },
                errors: vec!["timed out after 15s".into()],
            })),
            &mut ui,
            &mut board,
        );
        assert_eq!(a.gpu_runs.len(), 1, "failed job poll must preserve prior job");
        assert!(a.gpu_runs[0].stale, "preserved job must be marked stale");
        assert_eq!(a.gpu_runs[0].status, "running", "stale job must NOT become completed");
        let w2 = board.workloads(None);
        assert_eq!(w2.len(), 1, "active job must stay in Board workloads during poll failure");
        assert!(w2[0].stale, "Board TopRow must carry stale=true");
        assert_eq!(w2[0].status, "running");

        assert_eq!(a.cloud_agents.len(), 1, "failed agent poll must preserve prior cloud agent");
        assert!(a.cloud_agents[0].stale, "preserved cloud agent must be marked stale");
        assert_eq!(a.cloud_agents[0].status, "running", "stale agent must NOT become done");
        assert!(a.agents_source_banner(&board).contains("cloud: stale(1)"));
        let stale_row = a
            .agent_rows
            .entries
            .iter()
            .find_map(|e| match &e.row {
                AgentRow::Agent(s) if s.id == "s1" => Some(s),
                _ => None,
            })
            .expect("preserved agent row s1");
        assert!(
            stale_row.gpu_stale,
            "failed /v1/gpus poll must propagate gpu_stale to preserved AgentSession row"
        );
        assert!(stale_row.gpu.contains("stale"), "{}", stale_row.gpu);

        assert_eq!(a.factory_meta.runs.len(), 1, "failed factory poll must preserve prior runs");
        assert!(a.factory_meta.stale);

        // Tick 3: Poll recovers (`gpu_runs_ok=true`, `agents_ok=true`): `j1` genuinely completes and clears stale!
        a.land(
            Landed::Cloud(Box::new(CloudSnapshot {
                agents: vec![AgentSession {
                    id: "s1".into(),
                    agent: "claude".into(),
                    host: "dgx".into(),
                    status: "done".into(),
                    ..Default::default()
                }],
                agents_ok: true,
                gpu_runs: vec![GpuRun {
                    id: "j1".into(),
                    status: "completed".into(),
                    host: "dgx".into(),
                    gpu: "GB10 122G 0%".into(),
                    ..Default::default()
                }],
                gpu_runs_ok: true,
                gpus: crate::commands::gpu::decode_gpus(&serde_json::json!({
                    "gpus": [{"id": "dev_dgx:0", "device_id": "dev_dgx", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 4.0, "status": "busy"}]
                }))
                .unwrap(),
                gpus_ok: true,
                cloud_ok: true,
                factory: FactorySnapshot::default(),
                errors: Vec::new(),
            })),
            &mut ui,
            &mut board,
        );
        assert_eq!(a.gpu_runs.len(), 1);
        assert!(!a.gpu_runs[0].stale, "recovery must clear stale on gpu_runs");
        assert_eq!(a.gpu_runs[0].status, "completed");
        assert!(!a.cloud_agents[0].stale, "recovery must clear stale on cloud_agents");
        assert_eq!(a.cloud_agents[0].status, "done");
        assert!(a.agents_source_banner(&board).contains("cloud: ok(1)"));
    }
}
