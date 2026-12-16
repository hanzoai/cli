//! `hanzo console`: the machines, models and workloads of the org, and the cluster
//! under them, in one terminal. Pick a machine and everything below follows it.
//! The pointer works everywhere the keyboard does.

use crate::commands::console::providers::kubernetes::{KubeProvider, ResourceKind, ResourceRow};
use crate::commands::console::providers::workloads::{
    collect_census, CensusSnapshot, UnifiedWorkload, WorkloadRuntime,
};
use crate::commands::console::screen;
use crate::commands::raw::{self, Raw};
use crate::commands::up::compute::{self, Board, ModelRow, Pane, TopRow, Unit};
use crate::config::{Config, ConsoleLayout};
use crate::iam::{context_switch, paths};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::terminal::enable_raw_mode;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::widgets::TableState;
use ratatui::Terminal;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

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

/// What the person can ask of the thing under the cursor. Each one is something
/// the CLI already does; `mutates` ones ask to be confirmed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Act {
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

impl Subject {
    pub(super) fn name(&self) -> String {
        match self {
            Subject::Row(r) => format!("{}/{}", r.namespace, r.name),
            Subject::Machine(u) => u.label.clone(),
            Subject::Model(u, m) => format!("{} on {}", m.id, u.label),
            Subject::Work(w) => w.name.clone(),
            Subject::Service(w) => w.name.clone(),
        }
    }

    /// What the actions menu offers for it.
    pub(super) fn acts(&self) -> Vec<Act> {
        match self {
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
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum InputMode {
    Normal,
    Command(String),
    /// Typing into the focused list's filter.
    Filter,
    Modal {
        title: String,
        body: String,
        scroll: u16,
    },
    /// A mutation waiting for `y`.
    Confirm {
        act: Act,
        subject: Box<Subject>,
    },
    /// A dropdown open: the actions menu, or a header item's list.
    Pick(Pick),
}

/// What a dropdown picks. Every header item and the actions menu are the same
/// list with a different `Of`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Of {
    Account,
    Cluster,
    Namespace,
    Machine,
    Action(Vec<Act>),
}

impl Of {
    pub(super) fn title(&self) -> &'static str {
        match self {
            Of::Account => "accounts",
            Of::Cluster => "clusters",
            Of::Namespace => "namespaces",
            Of::Machine => "machines",
            Of::Action(_) => "actions",
        }
    }
}

/// An open dropdown: the items, which one is the current value, where the cursor
/// is among the items `/` leaves, and the header item it hangs from.
#[derive(Debug, Clone)]
pub(super) struct Pick {
    pub of: Of,
    pub items: Vec<String>,
    pub current: Option<usize>,
    pub at: usize,
    /// What `/` has typed so far; `None` while it is not being typed.
    pub typing: Option<String>,
    /// A line under the items: why the list is short or stale.
    pub note: Option<String>,
    pub anchor: Option<Rect>,
}

/// What a key did inside a dropdown.
pub(super) enum PickKey {
    Stay,
    Close,
    /// Apply this item, by its place among all the items.
    Choose(usize),
}

impl Pick {
    pub(super) fn new(
        of: Of,
        items: Vec<String>,
        current: Option<usize>,
        note: Option<String>,
        anchor: Option<Rect>,
    ) -> Pick {
        let mut p = Pick {
            of,
            items,
            current,
            at: 0,
            typing: None,
            note,
            anchor,
        };
        p.at = current
            .and_then(|c| p.shown().iter().position(|&i| i == c))
            .unwrap_or(0);
        p
    }

    /// The items `/` leaves, by their place among all the items.
    pub(super) fn shown(&self) -> Vec<usize> {
        let q = self.typing.as_deref().unwrap_or("").to_ascii_lowercase();
        (0..self.items.len())
            .filter(|&i| q.is_empty() || self.items[i].to_ascii_lowercase().contains(&q))
            .collect()
    }

    pub(super) fn step(&mut self, by: isize) {
        let n = self.shown().len();
        if n > 0 {
            self.at = (self.at as isize + by).rem_euclid(n as isize) as usize;
        }
    }

    pub(super) fn key(&mut self, code: KeyCode) -> PickKey {
        match (self.typing.as_mut(), code) {
            (Some(t), KeyCode::Char(c)) => {
                t.push(c);
                self.at = 0;
            }
            (Some(t), KeyCode::Backspace) => {
                t.pop();
                self.at = 0;
            }
            (Some(_), KeyCode::Esc) => {
                self.typing = None;
                self.at = 0;
            }
            (None, KeyCode::Esc | KeyCode::Char('q')) => return PickKey::Close,
            (None, KeyCode::Char('/')) => self.typing = Some(String::new()),
            (None, KeyCode::Char('j')) | (_, KeyCode::Down) => self.step(1),
            (None, KeyCode::Char('k')) | (_, KeyCode::Up) => self.step(-1),
            (_, KeyCode::Enter) => {
                if let Some(&i) = self.shown().get(self.at) {
                    return PickKey::Choose(i);
                }
            }
            _ => {}
        }
        PickKey::Stay
    }
}

/// The namespaces of the cluster this session is connected to, as the API last
/// told it. Read when the namespace dropdown opens and kept until the cluster
/// changes.
#[derive(Default)]
pub(super) struct Names {
    pub list: Vec<String>,
    pub fresh: bool,
}

/// The dropdown a header item opens.
pub(super) fn pick_for(
    of: Of,
    kube: &KubeProvider,
    board: &Board,
    names: &Names,
    ns: Option<&str>,
    anchor: Option<Rect>,
) -> Pick {
    match of {
        Of::Account => Pick::new(
            of,
            board.accounts.clone(),
            board
                .accounts
                .iter()
                .position(|a| Some(a) == board.account.as_ref()),
            board
                .accounts
                .is_empty()
                .then(|| "not signed in — `hanzo auth login`".to_string()),
            anchor,
        ),
        Of::Cluster => {
            let mut items = kube.available_contexts.clone();
            let note = items
                .is_empty()
                .then(|| "no contexts in the kubeconfig".to_string());
            if !items.contains(&kube.context_name) {
                items.push(kube.context_name.clone());
            }
            let at = items.iter().position(|c| *c == kube.context_name);
            Pick::new(of, items, at, note, anchor)
        }
        Of::Namespace => {
            let mut items = vec!["all".to_string()];
            items.extend(names.list.iter().cloned());
            if let Some(cur) = ns.filter(|c| !items.iter().any(|i| i == c)) {
                items.push(cur.to_string());
            }
            let at = ns
                .and_then(|n| items.iter().position(|i| i == n))
                .or(Some(0));
            let note = (!names.fresh).then(|| match names.list.is_empty() {
                true => "unreachable".to_string(),
                false => "unreachable — the last known list".to_string(),
            });
            Pick::new(of, items, at, note, anchor)
        }
        Of::Machine => Pick::new(
            of,
            board.units().into_iter().map(|u| u.label).collect(),
            Some(board.selected),
            None,
            anchor,
        ),
        Of::Action(ref acts) => {
            let items = acts
                .iter()
                .map(|a| match a.mutates() {
                    true => format!("{} (asks to confirm)", a.label()),
                    false => a.label().to_string(),
                })
                .collect();
            Pick::new(of, items, None, None, None)
        }
    }
}

/// What the person has on screen apart from the data: the view, the mode, the
/// cursor of a table view, and the filter that table view is narrowed by.
pub(super) struct Ui {
    pub tab: ViewTab,
    pub mode: InputMode,
    pub table: TableState,
    pub filter: String,
    pub status: String,
}

/// What a click or key asks the loop to do, which the pointer or the key
/// handler cannot do by itself.
#[derive(Debug, Clone)]
pub(super) enum Intent {
    Tab(ViewTab),
    /// Open the dropdown of a header item.
    Open(Of),
    /// The actions menu of the thing under the cursor.
    Menu,
    /// An item was chosen: its list, its place among the items and its text.
    Chosen(Of, usize, String),
    Run(Act),
    Confirmed(Act, Box<Subject>),
    /// Sign in again: the same device login as `hanzo auth login`.
    SignIn,
    /// A drag let go of a border: keep the split.
    Keep,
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

/// The text a list's `/` edits: the focused list's on the machines page, the
/// models list's on its view, the view's own elsewhere.
pub(super) fn filter_slot<'a>(ui: &'a mut Ui, board: &'a mut Board) -> &'a mut String {
    match ui.tab {
        ViewTab::Machines => &mut board.filters[board.pane as usize],
        ViewTab::Models => &mut board.filters[Pane::Models as usize],
        _ => &mut ui.filter,
    }
}

/// Moves the cursor of the list that has the keys.
pub(super) fn nav(ui: &mut Ui, board: &mut Board, len: usize, code: KeyCode) {
    if ui.tab == ViewTab::Machines {
        match code {
            KeyCode::Down => board.next(),
            KeyCode::Up => board.previous(),
            KeyCode::Home => board.first(),
            KeyCode::End => board.last(),
            KeyCode::PageDown => board.step(5),
            KeyCode::PageUp => board.step(-5),
            _ => {}
        }
        return;
    }
    if len == 0 {
        return;
    }
    let i = ui.table.selected().unwrap_or(0);
    let to = match code {
        KeyCode::Down => (i + 1) % len,
        KeyCode::Up => i.checked_sub(1).unwrap_or(len - 1),
        KeyCode::Home => 0,
        KeyCode::End => len - 1,
        KeyCode::PageDown => (i + 10).min(len - 1),
        KeyCode::PageUp => i.saturating_sub(10),
        _ => return,
    };
    ui.table.select(Some(to));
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

/// The thing under the cursor of the view in front.
fn subject_of(
    ui: &Ui,
    board: &Board,
    rows: &[&ResourceRow],
    svc: &[&UnifiedWorkload],
    models: &[ModelRow],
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
        ViewTab::Models => Some(Subject::Model(board.machine()?, models.get(at?)?.clone())),
        ViewTab::Services => Some(Subject::Service((*svc.get(at?)?).clone())),
        ViewTab::Usage => None,
        _ => rows.get(at?).map(|r| Subject::Row((*r).clone())),
    }
}

/// What came of running an act.
enum Done {
    Status(String),
    /// Something changed in the cluster: say so and read it again.
    Changed(String),
    Modal(String, String),
    Confirm,
    Events(Option<String>),
    Focus(Pane),
}

#[allow(clippy::too_many_arguments)]
async fn perform(
    act: Act,
    subject: &Subject,
    confirmed: bool,
    read_only: bool,
    kube: &mut KubeProvider,
    board: &mut Board,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) -> Done {
    if act.mutates() && !confirmed {
        return if read_only {
            Done::Status(format!(
                "read-only: {} needs --allow-mutations",
                act.label()
            ))
        } else {
            Done::Confirm
        };
    }
    match (act, subject) {
        (Act::Open | Act::Describe, Subject::Row(r)) => {
            match kube.describe(r.kind, &r.namespace, &r.name).await {
                Ok(body) => Done::Modal(format!("Describe {}/{}", r.namespace, r.name), body),
                Err(e) => Done::Status(format!("describe error: {e:#}")),
            }
        }
        (Act::Yaml, Subject::Row(r)) => match kube.get_yaml(r.kind, &r.namespace, &r.name).await {
            Ok(body) => Done::Modal(
                format!("YAML {}/{} (secrets redacted)", r.namespace, r.name),
                body,
            ),
            Err(e) => Done::Status(format!("yaml error: {e:#}")),
        },
        (Act::Logs | Act::PreviousLogs, Subject::Row(r)) if r.kind == ResourceKind::Pods => {
            let previous = act == Act::PreviousLogs;
            match kube.logs(&r.namespace, &r.name, None, previous, 200).await {
                Ok(body) => Done::Modal(
                    format!(
                        "Logs{} {}/{}",
                        if previous { " (previous)" } else { "" },
                        r.namespace,
                        r.name
                    ),
                    if body.trim().is_empty() {
                        "<no log output>".to_string()
                    } else {
                        body
                    },
                ),
                Err(e) => Done::Status(format!("logs error: {e:#}")),
            }
        }
        (Act::Shell, Subject::Row(r)) if r.kind == ResourceKind::Pods => {
            Done::Status(run_interactive_kubectl(
                terminal,
                kube.kubeconfig_path.as_deref(),
                &kube.context_name,
                &["-n", &r.namespace, "exec", "-it", &r.name, "--", "/bin/sh"],
            ))
        }
        (Act::Forward, Subject::Row(r)) => Done::Status(format!(
            "Port-forward tip: run `hanzo k8s -n {} port-forward {}/{} <local>:<remote>`",
            r.namespace,
            r.kind.title(),
            r.name
        )),
        (Act::Events, Subject::Row(r)) => Done::Events(Some(r.name.clone())),
        (Act::Events, Subject::Machine(_)) => Done::Events(None),
        (Act::Models, Subject::Machine(_)) => Done::Focus(Pane::Models),
        (Act::Workloads, Subject::Machine(_)) => Done::Focus(Pane::Workloads),
        (Act::Open, Subject::Machine(u)) => Done::Modal(
            format!("Machine {}", u.label),
            machine_detail(u, board.caps.get(&u.host.to_lowercase())),
        ),
        (Act::Open, Subject::Model(u, m)) => {
            Done::Modal(format!("Model {} on {}", m.id, u.label), model_detail(u, m))
        }
        (Act::Open, Subject::Work(w)) => {
            Done::Modal(format!("Workload {}", w.name), work_detail(w))
        }
        (Act::Open, Subject::Service(w)) => {
            Done::Modal(format!("Service {}", w.name), service_detail(w))
        }
        (Act::Restart, Subject::Row(r)) => {
            match kube
                .restart_workload(r.kind, &r.namespace, &r.name, read_only)
                .await
            {
                Ok(msg) => Done::Changed(msg),
                Err(e) => Done::Status(format!("restart: {e:#}")),
            }
        }
        (Act::Delete, Subject::Row(r)) => {
            match kube
                .delete_resource(r.kind, &r.namespace, &r.name, read_only)
                .await
            {
                Ok(msg) => Done::Changed(msg),
                Err(e) => Done::Status(format!("delete failed: {e:#}")),
            }
        }
        (Act::Gpu, Subject::Machine(_)) => Done::Status(board.toggle_gpu()),
        (Act::Gpus, Subject::Machine(_)) => {
            board.gpus_open = !board.gpus_open;
            Done::Status(format!(
                "GPU list {}",
                if board.gpus_open { "open" } else { "closed" }
            ))
        }
        _ => Done::Status(format!("{} does not apply here", act.label())),
    }
}

/// A line of a detail view: a name and its value.
fn field(name: &str, value: impl std::fmt::Display) -> String {
    format!("{name:<10}{value}\n")
}

fn machine_detail(u: &Unit, caps: Option<&compute::Caps>) -> String {
    let (s, m) = (&u.spec, &u.metrics);
    let state = match (u.local, u.online, u.at) {
        (true, _, _) => "this machine".to_string(),
        (false, true, _) => "online".to_string(),
        (false, false, Some(at)) => {
            format!("offline · seen {} ago", compute::age(compute::now() - at))
        }
        (false, false, None) => "offline".to_string(),
    };
    let mut out = field("name", &u.label);
    if !u.host.eq_ignore_ascii_case(&u.label) {
        out += &field("host", &u.host);
    }
    out += &field("state", state);
    out += &field(
        "platform",
        format!(
            "{}/{} · {} cpu · {}",
            s.os,
            s.arch,
            u.logical_cpus(),
            compute::gib(s.memory)
        ),
    );
    out += &field("gpu", compute::gpu_name(s));
    if m.mem_used > 0 || m.load1 > 0.0 {
        out += &field("load", format!("{:.1}", m.load1));
    }
    if !s.gpus.is_empty() {
        out += &field("gpu util", format!("{:.0}%", m.gpu_util * 100.0));
    }
    if let Some(c) = caps {
        out += &field("capacity", c.held());
    }
    out
}

fn model_detail(u: &Unit, m: &ModelRow) -> String {
    let mut out = field("model", &m.id);
    out += &field("machine", &u.label);
    out += &field(
        "state",
        match (m.loaded, m.port) {
            (true, Some(p)) => format!("loaded on :{p}"),
            (true, None) => "loaded".to_string(),
            (false, _) => "on disk".to_string(),
        },
    );
    if let Some(g) = m.size_gib {
        out += &field("size", format!("{g:.1} GiB"));
    }
    let serving = u.metrics.model.as_deref().map(compute::canonical_model_id);
    if serving.as_deref() == Some(m.id.as_str()) {
        let met = &u.metrics;
        let rate = |v: Option<f64>| {
            v.map(|v| format!("{} tok/s", compute::tokens(v)))
                .unwrap_or_else(|| "—".into())
        };
        out += &field("decode", rate(met.decode));
        out += &field("prefill", rate(met.prefill));
        out += &field(
            "ttft",
            met.ttft.map(compute::seconds).unwrap_or_else(|| "—".into()),
        );
        let n = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_else(|| "—".into());
        out += &field("running", n(met.running.map(|v| v as u64)));
        out += &field("waiting", n(met.waiting.map(|v| v as u64)));
        out += &field(
            "kv cache",
            met.kv_cache
                .map(|k| format!("{:.1}%", k * 100.0))
                .unwrap_or_else(|| "—".into()),
        );
    }
    out
}

fn work_detail(w: &TopRow) -> String {
    let mut out = field("name", &w.name);
    out += &field("kind", &w.kind);
    out += &field("host", &w.host);
    out += &field("status", &w.status);
    out += &field("cpu", format!("{:.1}%", w.cpu));
    out += &field("memory", format!("{:.1}%", w.mem));
    out
}

fn service_detail(w: &UnifiedWorkload) -> String {
    let mut out = field("name", &w.name);
    out += &field("runtime", w.runtime.label());
    out += &field("host", &w.host);
    if let Some(pid) = w.pid {
        out += &field("pid", pid);
    }
    out += &field("status", &w.status);
    out += &field("cpu", format!("{:.1}%", w.cpu_pct));
    out += &field("memory", format!("{:.1}%", w.mem_pct));
    out += &field("detail", &w.detail);
    out
}

pub async fn run_tui(cfg: ConsoleConfig) -> Result<()> {
    let mut kube = KubeProvider::connect(cfg.context.as_deref());
    let mut active_ns: Option<String> = if cfg.all_namespaces {
        None
    } else {
        Some(cfg.namespace.unwrap_or_else(|| "hanzo".to_string()))
    };
    let mut active_kind = cfg.initial_resource;
    let mut ui = Ui {
        tab: cfg.initial_view,
        mode: InputMode::Normal,
        table: TableState::default(),
        filter: String::new(),
        status: if cfg.read_only {
            "Read-only mode (pass --allow-mutations for restart/delete/GPU)".to_string()
        } else {
            "Mutations enabled (each asks to confirm)".to_string()
        },
    };
    let mut pending_machine = cfg.machine;
    let mut names = Names::default();

    let mut board = Board::start();
    board.set_layout(kept_layout(None));
    let mut rows: Vec<ResourceRow> = Vec::new();
    let mut pod_rows_cache: Vec<ResourceRow> = Vec::new();
    let mut node_rows_cache: Vec<ResourceRow> = Vec::new();
    let mut census: CensusSnapshot = collect_census(&[]);

    // Bounded refresh with exponential backoff on API failure (never DDoS the API server).
    let mut consecutive_failures: u32 = 0;
    let mut next_refresh = Instant::now();

    let _raw = Raw::take()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    loop {
        board.poll();
        if let Some(notice) = board.notice.take() {
            ui.status = notice;
        }

        if Instant::now() >= next_refresh {
            let ns_ref = active_ns.as_deref();
            let mut failed = false;

            match kube.list(active_kind, ns_ref).await {
                Ok(r) => {
                    rows = r;
                    if active_kind == ResourceKind::Pods {
                        pod_rows_cache = rows.clone();
                    }
                }
                Err(e) => {
                    failed = true;
                    rows.clear();
                    ui.status = format!("k8s refresh error: {e:#}");
                }
            }
            if active_kind != ResourceKind::Pods {
                if let Ok(p) = kube.list(ResourceKind::Pods, ns_ref).await {
                    pod_rows_cache = p;
                }
            }
            if let Ok(n) = kube.list(ResourceKind::Nodes, None).await {
                node_rows_cache = n;
            }
            census = collect_census(&pod_rows_cache);
            board.top = census
                .workloads
                .iter()
                .map(|w| TopRow {
                    name: w.name.clone(),
                    kind: w.runtime.label().to_string(),
                    host: w.host.clone(),
                    status: w.status.clone(),
                    cpu: w.cpu_pct,
                    mem: w.mem_pct,
                    bad: w.unhealthy,
                })
                .collect();

            if failed {
                consecutive_failures = consecutive_failures.saturating_add(1).min(5);
                let backoff_secs = (3u64 << consecutive_failures).min(30);
                next_refresh = Instant::now() + Duration::from_secs(backoff_secs);
            } else {
                consecutive_failures = 0;
                // The machines page is fed by hanzod's event stream; the cluster
                // only needs reading now and then while it is in front.
                let cadence = match ui.tab {
                    ViewTab::Machines | ViewTab::Usage => Duration::from_secs(30),
                    _ => Duration::from_secs(10),
                };
                next_refresh = Instant::now() + cadence;
            }
        }

        if let Some(want) = &pending_machine {
            if let Some(i) = board.units().iter().position(|u| u.runs(want)) {
                board.select(i);
                pending_machine = None;
            }
        }
        board.settle();
        let machine: Option<Unit> = board.machine();

        let text = ui.filter.trim().to_ascii_lowercase();
        let hit = |fields: &[&str]| {
            text.is_empty()
                || fields
                    .iter()
                    .any(|f| f.to_ascii_lowercase().contains(&text))
        };
        let filtered: Vec<&ResourceRow> = rows
            .iter()
            .filter(|r| hit(&[&r.name, &r.namespace, &r.status, &r.node]))
            .filter(|r| {
                machine
                    .as_ref()
                    .is_none_or(|m| on_machine(m, r, &pod_rows_cache))
            })
            .collect();
        let svc_rows: Vec<&UnifiedWorkload> = census
            .workloads
            .iter()
            .filter(|w| w.runtime != WorkloadRuntime::Pod)
            .filter(|w| machine.as_ref().is_none_or(|m| m.runs(&w.host)))
            .filter(|w| hit(&[&w.name, w.runtime.label(), &w.host, &w.status, &w.detail]))
            .collect();
        let model_rows: Vec<ModelRow> = machine
            .as_ref()
            .map(|m| board.shown_models(m))
            .unwrap_or_default();
        // How many rows the table in front has, for ↑/↓/Home/End/PgUp/PgDn.
        let list_len = match ui.tab {
            ViewTab::Services => svc_rows.len(),
            ViewTab::Models => model_rows.len(),
            ViewTab::Usage | ViewTab::Machines => 0,
            _ => filtered.len(),
        };

        if list_len == 0 {
            ui.table.select(None);
        } else if ui.table.selected().is_none_or(|i| i >= list_len) {
            ui.table.select(Some(0));
        }

        let head = screen::Head::of(&kube, active_ns.as_deref());
        terminal.draw(|f| {
            screen::draw(
                f,
                &mut ui,
                &screen::View {
                    kind: active_kind,
                    ns: active_ns.as_deref(),
                    head: &head,
                    kube: &kube,
                    board: &board,
                    rows: &filtered,
                    svc: &svc_rows,
                    models: &model_rows,
                    census: &census,
                    machine: machine.as_ref(),
                },
            )
        })?;

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        let mut intent: Option<Intent> = None;
        match event::read()? {
            Event::Mouse(m) => {
                let s = terminal.size()?;
                intent = screen::press(
                    m,
                    Rect::new(0, 0, s.width, s.height),
                    &mut ui,
                    &mut board,
                    &head,
                    list_len,
                );
            }
            Event::Key(key) => match ui.mode.clone() {
                InputMode::Modal { .. } => {
                    if let InputMode::Modal { scroll, .. } = &mut ui.mode {
                        match key.code {
                            KeyCode::Down | KeyCode::Char('j') => {
                                *scroll = scroll.saturating_add(1)
                            }
                            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                            KeyCode::PageDown => *scroll = scroll.saturating_add(15),
                            KeyCode::PageUp => *scroll = scroll.saturating_sub(15),
                            _ => {}
                        }
                    }
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        ui.mode = InputMode::Normal;
                    }
                }
                InputMode::Confirm { act, subject } => match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        ui.mode = InputMode::Normal;
                        intent = Some(Intent::Confirmed(act, subject));
                    }
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                        ui.mode = InputMode::Normal;
                        ui.status = format!("{} cancelled", act.label());
                    }
                    _ => {}
                },
                InputMode::Pick(mut p) => match p.key(key.code) {
                    PickKey::Stay => ui.mode = InputMode::Pick(p),
                    PickKey::Close => ui.mode = InputMode::Normal,
                    PickKey::Choose(i) => {
                        ui.mode = InputMode::Normal;
                        intent = Some(Intent::Chosen(p.of, i, p.items[i].clone()));
                    }
                },
                InputMode::Command(mut buf) => match key.code {
                    KeyCode::Esc => ui.mode = InputMode::Normal,
                    KeyCode::Backspace => {
                        buf.pop();
                        ui.mode = InputMode::Command(buf);
                    }
                    KeyCode::Enter => {
                        let cmd = buf.trim().to_string();
                        ui.mode = InputMode::Normal;
                        if cmd == "q" || cmd == "quit" {
                            break;
                        }
                        if let Some(msg) = handle_palette_command(
                            &cmd,
                            &mut kube,
                            &mut ui.tab,
                            &mut active_kind,
                            &mut active_ns,
                            &census,
                            &pod_rows_cache,
                            &node_rows_cache,
                            &mut ui.mode,
                        )
                        .await
                        {
                            ui.status = msg;
                        }
                        next_refresh = Instant::now();
                    }
                    KeyCode::Char(c) => {
                        buf.push(c);
                        ui.mode = InputMode::Command(buf);
                    }
                    _ => {}
                },
                InputMode::Filter => match key.code {
                    KeyCode::Esc => {
                        filter_slot(&mut ui, &mut board).clear();
                        ui.mode = InputMode::Normal;
                    }
                    KeyCode::Enter => ui.mode = InputMode::Normal,
                    KeyCode::Backspace => {
                        filter_slot(&mut ui, &mut board).pop();
                    }
                    KeyCode::Char(c) => filter_slot(&mut ui, &mut board).push(c),
                    code => nav(&mut ui, &mut board, list_len, code),
                },
                InputMode::Normal => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Char('c') if ctrl => break,
                        KeyCode::Char('d') if ctrl => intent = Some(Intent::Run(Act::Delete)),
                        KeyCode::Char('q') => break,
                        KeyCode::Esc if !filter_slot(&mut ui, &mut board).is_empty() => {
                            filter_slot(&mut ui, &mut board).clear();
                            ui.status = "Filter cleared".to_string();
                        }
                        KeyCode::Char(':') => ui.mode = InputMode::Command(String::new()),
                        KeyCode::Char('/') => ui.mode = InputMode::Filter,
                        KeyCode::Char('0') => {
                            active_ns = None;
                            ui.status = "Showing all authorized namespaces".to_string();
                            next_refresh = Instant::now();
                        }
                        KeyCode::Char('?') => {
                            ui.mode = InputMode::Modal {
                                title: "Hanzo Console Shortcuts".to_string(),
                                body: HELP_TEXT.to_string(),
                                scroll: 0,
                            };
                        }
                        KeyCode::Char(c) if ('1'..='8').contains(&c) => {
                            intent = ViewTab::from_digit(c).map(Intent::Tab);
                        }
                        KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
                            if ctrl && ui.tab == ViewTab::Machines =>
                        {
                            match key.code {
                                KeyCode::Left => board.resize(-1, 0),
                                KeyCode::Right => board.resize(1, 0),
                                KeyCode::Up => board.resize(0, 1),
                                _ => board.resize(0, -1),
                            }
                        }
                        KeyCode::Right => intent = Some(Intent::Tab(ui.tab.next())),
                        KeyCode::Left => intent = Some(Intent::Tab(ui.tab.prev())),
                        KeyCode::Tab | KeyCode::BackTab if ui.tab == ViewTab::Machines => {
                            board.focus(if key.code == KeyCode::Tab { 1 } else { -1 });
                        }
                        KeyCode::Char('a') => intent = Some(Intent::Menu),
                        KeyCode::Char('u') => intent = Some(Intent::Open(Of::Account)),
                        KeyCode::Char('c') => intent = Some(Intent::Open(Of::Cluster)),
                        KeyCode::Char('n') => intent = Some(Intent::Open(Of::Namespace)),
                        KeyCode::Char('m') => intent = Some(Intent::Open(Of::Machine)),
                        KeyCode::Char('>') if ui.tab == ViewTab::Machines => board.resize(1, 0),
                        KeyCode::Char('<') if ui.tab == ViewTab::Machines => board.resize(-1, 0),
                        KeyCode::Char('+') if ui.tab == ViewTab::Machines => board.resize(0, 1),
                        KeyCode::Char('-') if ui.tab == ViewTab::Machines => board.resize(0, -1),
                        KeyCode::Char('=') if ui.tab == ViewTab::Machines => {
                            board.set_layout(ConsoleLayout::default());
                            intent = Some(Intent::Keep);
                        }
                        KeyCode::Char('j') => nav(&mut ui, &mut board, list_len, KeyCode::Down),
                        KeyCode::Char('k') => nav(&mut ui, &mut board, list_len, KeyCode::Up),
                        KeyCode::Down
                        | KeyCode::Up
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::PageDown
                        | KeyCode::PageUp => nav(&mut ui, &mut board, list_len, key.code),
                        KeyCode::Enter => {
                            // On a machine with several GPUs Enter opens or closes their list.
                            let several = ui.tab == ViewTab::Machines
                                && board.pane == Pane::Machines
                                && machine.as_ref().is_some_and(|u| u.gpu_rows().len() > 1);
                            intent = Some(Intent::Run(if several { Act::Gpus } else { Act::Open }));
                        }
                        KeyCode::Char('d') => intent = Some(Intent::Run(Act::Describe)),
                        KeyCode::Char('y') => intent = Some(Intent::Run(Act::Yaml)),
                        KeyCode::Char('l') => intent = Some(Intent::Run(Act::Logs)),
                        KeyCode::Char('L') => intent = Some(Intent::Run(Act::PreviousLogs)),
                        KeyCode::Char('s') => intent = Some(Intent::Run(Act::Shell)),
                        KeyCode::Char('F') => intent = Some(Intent::Run(Act::Forward)),
                        KeyCode::Char('r') => intent = Some(Intent::Run(Act::Restart)),
                        KeyCode::Char('g') => intent = Some(Intent::Run(Act::Gpu)),
                        _ => {}
                    }
                }
            },
            _ => {}
        }

        let Some(intent) = intent else { continue };
        // A menu item is the act it names, run on the row the menu was opened for.
        let intent = match intent {
            Intent::Chosen(Of::Action(acts), i, _) => Intent::Run(acts[i]),
            other => other,
        };
        let subject = subject_of(
            &ui,
            &board,
            &filtered,
            &svc_rows,
            &model_rows,
            &pod_rows_cache,
        );
        match intent {
            Intent::Tab(tab) => {
                ui.tab = tab;
                if let Some(kind) = tab.kind() {
                    active_kind = kind;
                }
                next_refresh = Instant::now();
            }
            Intent::Open(of) => {
                let size = terminal.size()?;
                let area = Rect::new(0, 0, size.width, size.height);
                if of == Of::Namespace {
                    match kube.list(ResourceKind::Namespaces, None).await {
                        Ok(found) => {
                            names = Names {
                                list: found.into_iter().map(|r| r.name).collect(),
                                fresh: true,
                            }
                        }
                        Err(_) => names.fresh = false,
                    }
                }
                let anchor = screen::header(
                    screen::frame(area)[0],
                    &head,
                    machine.as_ref().map(|u| u.label.as_str()),
                    board.account.as_deref(),
                    board.cloud(),
                )
                .chips
                .into_iter()
                .find(|c| c.of == of)
                .map(|c| c.rect);
                let pick = pick_for(of, &kube, &board, &names, active_ns.as_deref(), anchor);
                ui.mode = InputMode::Pick(pick);
            }
            Intent::Menu => match subject {
                Some(s) => {
                    let pick = pick_for(Of::Action(s.acts()), &kube, &board, &names, None, None);
                    ui.mode = InputMode::Pick(pick);
                }
                None => ui.status = "nothing selected".to_string(),
            },
            Intent::Chosen(Of::Account, _, who) => match Config::load(None)
                .and_then(|mut c| context_switch::select(&mut c, paths::DEFAULT_BRAND, &who))
            {
                Ok(done) => {
                    // The reader holds the old account's session; a new board reads as the new one.
                    board = Board::start();
                    ui.status = format!("switched to {}", done.identity);
                    next_refresh = Instant::now();
                }
                Err(e) => ui.status = format!("switch failed: {e:#}"),
            },
            Intent::Chosen(Of::Cluster, _, name) => {
                // This session only: the kubeconfig is read, never written.
                kube = KubeProvider::connect(Some(&name));
                rows.clear();
                pod_rows_cache.clear();
                node_rows_cache.clear();
                names = Names::default();
                consecutive_failures = 0;
                ui.status = format!("cluster {}", kube.context_name);
                next_refresh = Instant::now();
            }
            Intent::Chosen(Of::Namespace, i, name) => {
                active_ns = (i != 0).then_some(name);
                ui.status = format!("namespace {}", active_ns.as_deref().unwrap_or("all"));
                next_refresh = Instant::now();
            }
            Intent::Chosen(Of::Machine, i, _) => board.select(i),
            Intent::Chosen(Of::Action(..), ..) => {}
            Intent::Keep => keep_layout(None, board.layout()),
            Intent::SignIn => {
                ui.status = sign_in(&mut terminal).await;
                // The reader holds the old session; a new board reads as the account just signed in.
                board = Board::start();
                board.set_layout(kept_layout(None));
                next_refresh = Instant::now();
            }
            Intent::Run(act) | Intent::Confirmed(act, _) => {
                let confirmed = matches!(intent, Intent::Confirmed(..));
                let subject = match intent {
                    Intent::Confirmed(_, s) => Some(*s),
                    _ => subject,
                };
                let Some(subject) = subject else {
                    ui.status = "nothing selected".to_string();
                    continue;
                };
                match perform(
                    act,
                    &subject,
                    confirmed,
                    cfg.read_only,
                    &mut kube,
                    &mut board,
                    &mut terminal,
                )
                .await
                {
                    Done::Status(msg) => ui.status = msg,
                    Done::Changed(msg) => {
                        ui.status = msg;
                        next_refresh = Instant::now();
                    }
                    Done::Modal(title, body) => {
                        ui.mode = InputMode::Modal {
                            title,
                            body,
                            scroll: 0,
                        };
                    }
                    Done::Confirm => {
                        ui.mode = InputMode::Confirm {
                            act,
                            subject: Box::new(subject),
                        };
                    }
                    Done::Events(name) => {
                        ui.tab = ViewTab::Events;
                        active_kind = ResourceKind::Events;
                        ui.filter = name.unwrap_or_default();
                        next_refresh = Instant::now();
                    }
                    Done::Focus(pane) => board.pane = pane,
                }
            }
        }
    }
    keep_layout(None, board.layout());
    Ok(())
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

#[allow(clippy::too_many_arguments)]
async fn handle_palette_command(
    cmd: &str,
    kube: &mut KubeProvider,
    active_tab: &mut ViewTab,
    active_kind: &mut ResourceKind,
    active_ns: &mut Option<String>,
    census: &CensusSnapshot,
    pods: &[ResourceRow],
    nodes: &[ResourceRow],
    mode: &mut InputMode,
) -> Option<String> {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    let head = parts.first().copied().unwrap_or("");
    let arg = parts.get(1).copied();

    if head == "ns" {
        match arg {
            None | Some("all") | Some("-A") => {
                *active_ns = None;
                return Some("Namespace: all".to_string());
            }
            Some(ns) => {
                *active_ns = Some(ns.to_string());
                return Some(format!("Namespace: {ns}"));
            }
        }
    }
    if head == "ctx" {
        match arg {
            Some(ctx) => {
                *kube = KubeProvider::connect(Some(ctx));
                return Some(format!("Switched context to {}", kube.context_name));
            }
            None => {
                let list = if kube.available_contexts.is_empty() {
                    "(no contexts discovered)".to_string()
                } else {
                    kube.available_contexts.join("\n")
                };
                *mode = InputMode::Modal {
                    title: format!(
                        "Kubernetes Contexts (active: {}) — use `:ctx <name>`",
                        kube.context_name
                    ),
                    body: list,
                    scroll: 0,
                };
                return None;
            }
        }
    }
    if head == "plugins" {
        *active_tab = ViewTab::Services;
        return Some(format!(
            "Plugins: {} embedded, {} legacy external",
            census.embedded_plugins.len(),
            census.standalone_legacy_plugins.len()
        ));
    }
    if head == "processes" {
        *active_tab = ViewTab::Services;
        return Some(format!(
            "Process census: {} unified workloads",
            census.workloads.len()
        ));
    }
    if head == "sql" || head == "replication" {
        *active_tab = ViewTab::Storage;
        *mode = InputMode::Modal {
            title: "Hanzo SQL (PG18) Pools & Replication".to_string(),
            body: format!(
                "Host:             {}\nSQL Backends:     {}\nStatus:           {}\n\nTip: Wave 2 consolidation reduces per-plugin SQL pools from ~224 idle backends to <=48 bounded fleet connections.",
                census.hostname,
                census.postgres_backends,
                if census.postgres_backends > 50 {
                    "WARN: excessive per-plugin SQL connection pools"
                } else {
                    "OK: bounded connection count"
                }
            ),
            scroll: 0,
        };
        return None;
    }
    if head == "quorum" || head == "ports" {
        *active_tab = ViewTab::Network;
        *mode = InputMode::Modal {
            title: "Quasar Quorum & Control-Plane Listeners".to_string(),
            body: format!(
                "Host:               {}\nKine etcd (:2379):  {}\nQuasar ZAP (:2380): {}\nNodes Ready:        {}/{}\n\nListener ownership is checked read-only; no automatic restarts.",
                census.hostname,
                if census.kine_port_2379_open { "OPEN" } else { "CLOSED" },
                if census.quasar_port_2380_open { "OPEN" } else { "CLOSED" },
                nodes.iter().filter(|n| !n.unhealthy).count(),
                nodes.len(),
            ),
            scroll: 0,
        };
        return None;
    }
    if head == "storage" {
        *active_tab = ViewTab::Storage;
        *active_kind = ResourceKind::PersistentVolumeClaims;
        return Some("Viewing Storage & PVCs".to_string());
    }
    if head == "duplicates" {
        let dup_lines: Vec<String> = census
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
        *mode = InputMode::Modal {
            title: "Duplicate Runtimes & Excess Pools (:duplicates)".to_string(),
            body: if dup_lines.is_empty() {
                "No duplicate Cloud runtimes, legacy external plugins, or excess SQL pools detected.".to_string()
            } else {
                dup_lines.join("\n")
            },
            scroll: 0,
        };
        return None;
    }
    if head == "pulse" {
        let unhealthy_pods = pods.iter().filter(|p| p.unhealthy).count();
        let ready_nodes = nodes.iter().filter(|n| !n.unhealthy).count();
        let body = format!(
            "Cluster:     {} ({})\nNodes:       {}/{} Ready\nPods:        {} total ({} unhealthy)\nAnomalies:   {}\nQuasar 2380: {}\nKine 2379:   {}\nSQL pools:   {} backends\nEmbedded:    {}",
            kube.context_name,
            kube.server,
            ready_nodes,
            nodes.len(),
            pods.len(),
            unhealthy_pods,
            census.anomalies.len(),
            if census.quasar_port_2380_open { "OPEN" } else { "CLOSED" },
            if census.kine_port_2379_open { "OPEN" } else { "CLOSED" },
            census.postgres_backends,
            if census.embedded_plugins.is_empty() {
                "none (legacy external mode)".to_string()
            } else {
                census.embedded_plugins.join(", ")
            }
        );
        *mode = InputMode::Modal {
            title: "Cluster Pulse".to_string(),
            body,
            scroll: 0,
        };
        return None;
    }
    if head == "diagnose" || head == "explain" || head == "ask" {
        let mut lines = Vec::new();
        if census.anomalies.is_empty() {
            lines
                .push("No active anomalies detected across Kubernetes or host census.".to_string());
        } else {
            for (i, a) in census.anomalies.iter().enumerate() {
                lines.push(format!(
                    "{}. [{}] {} ({})\n   Evidence:    {}\n   Remediation: {}\n",
                    i + 1,
                    a.severity,
                    a.title,
                    a.code,
                    a.evidence,
                    a.remediation
                ));
            }
        }
        *mode = InputMode::Modal {
            title: "Correlated Incident Diagnostics (Read-Only)".to_string(),
            body: lines.join("\n"),
            scroll: 0,
        };
        return None;
    }
    if head == "xray" {
        let mut lines = Vec::new();
        for p in pods.iter().take(40) {
            let owner = if p.owner.is_empty() {
                "Standalone"
            } else {
                &p.owner
            };
            lines.push(format!(
                "{}/{} -> {} [{}]",
                p.namespace, p.name, owner, p.status
            ));
        }
        *mode = InputMode::Modal {
            title: "Resource Dependency Tree (:xray)".to_string(),
            body: lines.join("\n"),
            scroll: 0,
        };
        return None;
    }
    if let Some(kind) = ResourceKind::from_alias(head) {
        *active_kind = kind;
        *active_tab = ViewTab::Workloads;
        if parts.contains(&"-A") || parts.contains(&"--all") {
            *active_ns = None;
        }
        return Some(format!("Viewing {}", kind.title()));
    }
    Some(format!("Unknown command `:{cmd}` (press `?` for help)"))
}

const HELP_TEXT: &str = "\
Navigation:
  ← / → / 1..8  Switch views (Machines, Workloads, Models, Services, Network, Storage, Events, Usage)
  Tab / Shift+Tab  Machines view: move between the machines, models and workloads lists
  j / k / ↑ / ↓ Move the cursor (Home/End, PgUp/PgDn jump); the mouse wheel does the same
  click         A tab, a header item, a machine, a model, a workload, a table row
  right-click   The actions menu of the row under the pointer
  /             Filter the focused list as you type (Esc clears it)
  0             Show all authorized namespaces
  :             Command palette

Machines:
  The first view is the machine picker. The machine under the cursor decides what the
  models, readings, workloads, pods, services and events show; its name is the one it is
  registered under now. Click a machine, or move to it with ↑/↓.

Header (each is a dropdown: click it, or press its key; ↑/↓ and Enter choose, / filters, Esc closes):
  c  cluster     The kubeconfig contexts; switching reconnects this session only
  n  namespace   The namespaces of the cluster, or `all`
  m  machine     Which machine the whole view follows
  u  account     The accounts this CLI holds; switching is `hanzo auth switch`

Layout (machines page):
  Machines over models on the left, the workloads down the right. Drag any border to resize;
  Ctrl+←/→/↑/↓, < > + - resize the focused list; = restores the default. The split is kept
  as shares of the screen in the config file. A narrow terminal shows one list at a time.

K9s & Hanzo Commands (:):
  :pods [-A]    List pods (aliases: :po, :nodes, :deploy, :sts, :ds, :svc, :ing, :jobs, :cj, :pv, :pvc, :cm, :secrets, :crds, :helm, :rbac, :events)
  :plugins      Unified Services & Cloud plugin census (embedded vs external)
  :processes    Complete local process & runtime census
  :sql          Hanzo SQL (PG18) connection pools & replication status (:replication)
  :quorum       Quasar (:2380) & Kine (:2379) leadership & listener check (:ports)
  :storage      Storage, PVCs & Hanzo SQL pressure
  :duplicates   Detect duplicate Cloud runtimes, legacy plugins & excess pools
  :ns <name>    Switch namespace (or `:ns all`)
  :ctx [name]   List or switch Kubernetes context
  :pulse        Cluster & quorum health summary
  :xray         Pod -> owner dependency tree
  :diagnose     Correlated read-only incident diagnostics
  :q            Quit console

Row actions (a, or right-click; each lists only what applies):
  Enter         Detail: describe for a cluster row, the readings for a machine, model or workload
  d / y         Describe / YAML (Secret values automatically redacted)
  l / Shift+L   Current / previous container logs
  s             Open interactive pod shell
  Shift+F       Port-forward command helper
  g             Machine: GPU on/off
  r             Restart deployment / statefulset / daemonset
  Ctrl+D        Delete the selected resource
  Restart, delete and GPU on/off need --allow-mutations and ask to confirm first.
";

#[cfg(test)]
mod tests {
    use super::*;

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
    fn rows_follow_the_machine_by_either_of_its_names() {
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
        assert!(on_machine(
            &isis,
            &row(ResourceKind::Events, "hanzo", "n", "isis"),
            &pods
        ));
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
    }
}
