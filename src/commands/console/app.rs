//! Unified 9-view monochrome Ratatui console (`hanzo console`).
//! Replaces separate K9s, htop, GPU monitors, and SSH terminals in one interface.

use crate::commands::console::providers::kubernetes::{
    ClusterHealth, KubeProvider, ResourceKind, ResourceRow,
};
use crate::commands::console::providers::workloads::{
    collect_census, CensusSnapshot, UnifiedWorkload, WorkloadRuntime,
};
use crate::commands::up::compute;
use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Terminal;
use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    Overview = 0,
    Machines = 1,
    Workloads = 2,
    Models = 3,
    Services = 4,
    Network = 5,
    Storage = 6,
    Events = 7,
    Usage = 8,
}

impl ViewTab {
    pub const ALL: [ViewTab; 9] = [
        Self::Overview,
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
            Self::Overview => "1 Overview",
            Self::Machines => "2 Machines",
            Self::Workloads => "3 Workloads",
            Self::Models => "4 Models",
            Self::Services => "5 Services",
            Self::Network => "6 Network",
            Self::Storage => "7 Storage",
            Self::Events => "8 Events",
            Self::Usage => "9 Usage",
        }
    }

    pub fn from_digit(c: char) -> Option<Self> {
        match c {
            '1' => Some(Self::Overview),
            '2' => Some(Self::Machines),
            '3' => Some(Self::Workloads),
            '4' => Some(Self::Models),
            '5' => Some(Self::Services),
            '6' => Some(Self::Network),
            '7' => Some(Self::Storage),
            '8' => Some(Self::Events),
            '9' => Some(Self::Usage),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputMode {
    Normal,
    Command(String),
    Filter(String),
    Modal {
        title: String,
        body: String,
        scroll: u16,
    },
    ConfirmDelete {
        kind: ResourceKind,
        ns: String,
        name: String,
    },
}

pub struct ConsoleConfig {
    pub context: Option<String>,
    pub namespace: Option<String>,
    pub all_namespaces: bool,
    pub read_only: bool,
    pub initial_view: ViewTab,
    pub initial_resource: ResourceKind,
}

pub async fn run_tui(cfg: ConsoleConfig) -> Result<()> {
    let mut kube = KubeProvider::connect(cfg.context.as_deref());
    let mut active_ns: Option<String> = if cfg.all_namespaces {
        None
    } else {
        Some(cfg.namespace.unwrap_or_else(|| "hanzo".to_string()))
    };
    let mut active_kind = cfg.initial_resource;
    let mut active_tab = cfg.initial_view;
    let mut mode = InputMode::Normal;
    let mut filter_text = String::new();
    let mut status_msg = if cfg.read_only {
        "Read-only mode (pass --allow-mutations for restart/delete/GPU)".to_string()
    } else {
        "Mutations enabled (confirmed delete & restart)".to_string()
    };

    let mut compute_board = compute::Board::start();
    let mut rows: Vec<ResourceRow> = Vec::new();
    let mut pod_rows_cache: Vec<ResourceRow> = Vec::new();
    let mut node_rows_cache: Vec<ResourceRow> = Vec::new();
    let mut event_rows_cache: Vec<ResourceRow> = Vec::new();
    let mut census: CensusSnapshot = collect_census(&[]);
    let mut table_state = TableState::default();

    // Bounded refresh with exponential backoff on API failure (never DDoS the API server).
    let mut consecutive_failures: u32 = 0;
    let mut next_refresh = Instant::now();

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    stdout.execute(EnterAlternateScreen)?;
    stdout.execute(EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = loop {
        compute_board.poll();
        if let Some(notice) = compute_board.notice.take() {
            status_msg = notice;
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
                    status_msg = format!("k8s refresh error: {e:#}");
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
            if active_tab == ViewTab::Events || active_tab == ViewTab::Machines {
                if let Ok(ev) = kube.list(ResourceKind::Events, ns_ref).await {
                    event_rows_cache = ev;
                }
            }
            census = collect_census(&pod_rows_cache);
            compute_board.top = census
                .workloads
                .iter()
                .map(|w| compute::TopRow {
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
                // Overview/Machines receive live SSE updates from hanzod; avoid
                // hammering the k8s API every 2.5s while viewing non-k8s tabs.
                let cadence = match active_tab {
                    ViewTab::Overview | ViewTab::Machines | ViewTab::Usage => {
                        Duration::from_secs(30)
                    }
                    _ => Duration::from_secs(10),
                };
                next_refresh = Instant::now() + cadence;
            }
        }

        let filtered: Vec<&ResourceRow> = rows
            .iter()
            .filter(|r| {
                if filter_text.is_empty() {
                    return true;
                }
                let q = filter_text.to_ascii_lowercase();
                r.name.to_ascii_lowercase().contains(&q)
                    || r.namespace.to_ascii_lowercase().contains(&q)
                    || r.status.to_ascii_lowercase().contains(&q)
                    || r.node.to_ascii_lowercase().contains(&q)
            })
            .collect();

        if compute_board.filter != filter_text {
            compute_board.filter = filter_text.clone();
        }
        let q = filter_text.trim().to_ascii_lowercase();
        let hit = |fields: &[&str]| {
            q.is_empty() || fields.iter().any(|f| f.to_ascii_lowercase().contains(&q))
        };
        let svc_rows: Vec<&UnifiedWorkload> = census
            .workloads
            .iter()
            .filter(|w| w.runtime != WorkloadRuntime::Pod)
            .filter(|w| hit(&[&w.name, w.runtime.label(), &w.host, &w.status, &w.detail]))
            .collect();
        let model_rows: Vec<&compute::ModelRow> = compute_board
            .models
            .iter()
            .filter(|m| hit(&[&m.id, if m.loaded { "loaded" } else { "disk" }]))
            .collect();
        // How many rows the active list has, for ↑/↓/Home/End/PgUp/PgDn.
        let list_len = match active_tab {
            ViewTab::Services => svc_rows.len(),
            ViewTab::Models => model_rows.len(),
            _ => filtered.len(),
        };

        if list_len == 0 {
            table_state.select(None);
        } else if table_state.selected().is_none_or(|i| i >= list_len) {
            table_state.select(Some(0));
        }

        terminal.draw(|f| {
            draw_ui(
                f,
                active_tab,
                active_kind,
                active_ns.as_deref(),
                &kube,
                &compute_board,
                &filtered,
                &svc_rows,
                &model_rows,
                &node_rows_cache,
                &event_rows_cache,
                &census,
                &filter_text,
                &status_msg,
                &mode,
                &mut table_state,
            );
        })?;

        if event::poll(Duration::from_millis(120))? {
            let ev = event::read()?;
            if let Event::Mouse(m) = &ev {
                if active_tab == ViewTab::Overview && matches!(mode, InputMode::Normal) {
                    let s = terminal.size()?;
                    compute_board.mouse(*m, frame(Rect::new(0, 0, s.width, s.height))[1]);
                }
            }
            if let Event::Key(key) = ev {
                match &mut mode {
                    InputMode::Modal { scroll, .. } => match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => mode = InputMode::Normal,
                        KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                        KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                        KeyCode::PageDown => *scroll = scroll.saturating_add(15),
                        KeyCode::PageUp => *scroll = scroll.saturating_sub(15),
                        _ => {}
                    },
                    InputMode::ConfirmDelete { kind, ns, name } => match key.code {
                        KeyCode::Char('y') | KeyCode::Char('Y') => {
                            let (k, n, nm) = (*kind, ns.clone(), name.clone());
                            mode = InputMode::Normal;
                            match kube.delete_resource(k, &n, &nm, cfg.read_only).await {
                                Ok(msg) => {
                                    status_msg = msg;
                                    next_refresh = Instant::now();
                                }
                                Err(e) => status_msg = format!("delete failed: {e:#}"),
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                            mode = InputMode::Normal;
                            status_msg = "Delete cancelled".to_string();
                        }
                        _ => {}
                    },
                    InputMode::Command(buf) => match key.code {
                        KeyCode::Esc => mode = InputMode::Normal,
                        KeyCode::Backspace => {
                            buf.pop();
                        }
                        KeyCode::Enter => {
                            let cmd = buf.trim().to_string();
                            mode = InputMode::Normal;
                            if cmd == "q" || cmd == "quit" {
                                break Ok(());
                            }
                            if let Some(msg) = handle_palette_command(
                                &cmd,
                                &mut kube,
                                &mut active_tab,
                                &mut active_kind,
                                &mut active_ns,
                                &census,
                                &pod_rows_cache,
                                &node_rows_cache,
                                &mut mode,
                            )
                            .await
                            {
                                status_msg = msg;
                            }
                            next_refresh = Instant::now();
                        }
                        KeyCode::Char(c) => buf.push(c),
                        _ => {}
                    },
                    InputMode::Filter(buf) => match key.code {
                        KeyCode::Esc => {
                            filter_text.clear();
                            mode = InputMode::Normal;
                        }
                        KeyCode::Enter => {
                            filter_text = buf.clone();
                            mode = InputMode::Normal;
                        }
                        KeyCode::Backspace => {
                            buf.pop();
                            filter_text = buf.clone();
                        }
                        KeyCode::Down if active_tab == ViewTab::Overview => compute_board.next(),
                        KeyCode::Up if active_tab == ViewTab::Overview => compute_board.previous(),
                        KeyCode::Down if list_len > 0 => {
                            let i = table_state.selected().unwrap_or(0);
                            table_state.select(Some((i + 1) % list_len));
                        }
                        KeyCode::Up if list_len > 0 => {
                            let i = table_state.selected().unwrap_or(0);
                            table_state.select(Some(if i == 0 { list_len - 1 } else { i - 1 }));
                        }
                        KeyCode::Char(c) => {
                            buf.push(c);
                            filter_text = buf.clone();
                        }
                        _ => {}
                    },
                    InputMode::Normal => {
                        if key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            break Ok(());
                        }
                        if key.code == KeyCode::Char('d')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            if let Some(sel) = selected_row(active_tab, &table_state, &filtered) {
                                mode = InputMode::ConfirmDelete {
                                    kind: sel.kind,
                                    ns: sel.namespace.clone(),
                                    name: sel.name.clone(),
                                };
                            }
                            continue;
                        }
                        match key.code {
                            KeyCode::Char('q') => break Ok(()),
                            KeyCode::Esc if !filter_text.is_empty() => {
                                filter_text.clear();
                                status_msg = "Filter cleared".to_string();
                            }
                            KeyCode::Char(':') => mode = InputMode::Command(String::new()),
                            KeyCode::Char('/') => mode = InputMode::Filter(filter_text.clone()),
                            KeyCode::Char('0') => {
                                active_ns = None;
                                status_msg = "Showing all authorized namespaces".to_string();
                                next_refresh = Instant::now();
                            }
                            KeyCode::Char('?') => {
                                mode = InputMode::Modal {
                                    title: "Hanzo Console Shortcuts (K9s-compatible)".to_string(),
                                    body: HELP_TEXT.to_string(),
                                    scroll: 0,
                                };
                            }
                            KeyCode::Char(c) if ('1'..='9').contains(&c) => {
                                if let Some(tab) = ViewTab::from_digit(c) {
                                    active_tab = tab;
                                    match tab {
                                        ViewTab::Workloads => {
                                            active_kind = ResourceKind::Pods;
                                        }
                                        ViewTab::Events => {
                                            active_kind = ResourceKind::Events;
                                        }
                                        ViewTab::Network => {
                                            active_kind = ResourceKind::Ingresses;
                                        }
                                        ViewTab::Storage => {
                                            active_kind = ResourceKind::PersistentVolumeClaims;
                                        }
                                        _ => {}
                                    }
                                    next_refresh = Instant::now();
                                }
                            }
                            KeyCode::Right | KeyCode::Tab => {
                                active_tab = active_tab.next();
                                match active_tab {
                                    ViewTab::Workloads => active_kind = ResourceKind::Pods,
                                    ViewTab::Events => active_kind = ResourceKind::Events,
                                    ViewTab::Network => active_kind = ResourceKind::Ingresses,
                                    ViewTab::Storage => {
                                        active_kind = ResourceKind::PersistentVolumeClaims
                                    }
                                    _ => {}
                                }
                                next_refresh = Instant::now();
                            }
                            KeyCode::Left | KeyCode::BackTab => {
                                active_tab = active_tab.prev();
                                match active_tab {
                                    ViewTab::Workloads => active_kind = ResourceKind::Pods,
                                    ViewTab::Events => active_kind = ResourceKind::Events,
                                    ViewTab::Network => active_kind = ResourceKind::Ingresses,
                                    ViewTab::Storage => {
                                        active_kind = ResourceKind::PersistentVolumeClaims
                                    }
                                    _ => {}
                                }
                                next_refresh = Instant::now();
                            }
                            KeyCode::Char('+') | KeyCode::Char('=')
                                if active_tab == ViewTab::Overview =>
                            {
                                compute_board.grow(1);
                            }
                            KeyCode::Char('-') if active_tab == ViewTab::Overview => {
                                compute_board.grow(-1);
                            }
                            KeyCode::Char('g') if active_tab == ViewTab::Overview => {
                                status_msg = if cfg.read_only {
                                    "GPU on/off requires --allow-mutations".to_string()
                                } else {
                                    compute_board.toggle_gpu()
                                };
                            }
                            KeyCode::Char('<') if active_tab == ViewTab::Overview => {
                                compute_board.widen(4);
                            }
                            KeyCode::Char('>') if active_tab == ViewTab::Overview => {
                                compute_board.widen(-4);
                            }
                            KeyCode::Down | KeyCode::Char('j')
                                if active_tab == ViewTab::Overview =>
                            {
                                compute_board.next();
                            }
                            KeyCode::Up | KeyCode::Char('k') if active_tab == ViewTab::Overview => {
                                compute_board.previous();
                            }
                            KeyCode::Home if active_tab == ViewTab::Overview => {
                                compute_board.first();
                            }
                            KeyCode::End if active_tab == ViewTab::Overview => {
                                compute_board.last();
                            }
                            KeyCode::PageDown if active_tab == ViewTab::Overview => {
                                compute_board.step(5);
                            }
                            KeyCode::PageUp if active_tab == ViewTab::Overview => {
                                compute_board.step(-5);
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if list_len > 0 {
                                    let i = table_state.selected().unwrap_or(0);
                                    table_state.select(Some((i + 1) % list_len));
                                }
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                if list_len > 0 {
                                    let i = table_state.selected().unwrap_or(0);
                                    table_state.select(Some(if i == 0 {
                                        list_len - 1
                                    } else {
                                        i - 1
                                    }));
                                }
                            }
                            KeyCode::Home => {
                                if list_len > 0 {
                                    table_state.select(Some(0));
                                }
                            }
                            KeyCode::End => {
                                if list_len > 0 {
                                    table_state.select(Some(list_len - 1));
                                }
                            }
                            KeyCode::PageDown => {
                                if list_len > 0 {
                                    let i = table_state.selected().unwrap_or(0);
                                    table_state.select(Some((i + 10).min(list_len - 1)));
                                }
                            }
                            KeyCode::PageUp => {
                                if list_len > 0 {
                                    let i = table_state.selected().unwrap_or(0);
                                    table_state.select(Some(i.saturating_sub(10)));
                                }
                            }
                            KeyCode::Enter | KeyCode::Char('d') => {
                                if let Some(sel) = selected_row(active_tab, &table_state, &filtered)
                                {
                                    match kube.describe(sel.kind, &sel.namespace, &sel.name).await {
                                        Ok(body) => {
                                            mode = InputMode::Modal {
                                                title: format!(
                                                    "Describe {}/{}",
                                                    sel.namespace, sel.name
                                                ),
                                                body,
                                                scroll: 0,
                                            };
                                        }
                                        Err(e) => status_msg = format!("describe error: {e:#}"),
                                    }
                                }
                            }
                            KeyCode::Char('y') => {
                                if let Some(sel) = selected_row(active_tab, &table_state, &filtered)
                                {
                                    match kube.get_yaml(sel.kind, &sel.namespace, &sel.name).await {
                                        Ok(body) => {
                                            mode = InputMode::Modal {
                                                title: format!(
                                                    "YAML {}/{} (secrets redacted)",
                                                    sel.namespace, sel.name
                                                ),
                                                body,
                                                scroll: 0,
                                            };
                                        }
                                        Err(e) => status_msg = format!("yaml error: {e:#}"),
                                    }
                                }
                            }
                            KeyCode::Char('l') | KeyCode::Char('L') => {
                                let previous = key.code == KeyCode::Char('L');
                                if let Some(sel) = selected_row(active_tab, &table_state, &filtered)
                                {
                                    if sel.kind == ResourceKind::Pods {
                                        match kube
                                            .logs(&sel.namespace, &sel.name, None, previous, 200)
                                            .await
                                        {
                                            Ok(body) => {
                                                mode = InputMode::Modal {
                                                    title: format!(
                                                        "Logs{} {}/{}",
                                                        if previous { " (previous)" } else { "" },
                                                        sel.namespace,
                                                        sel.name
                                                    ),
                                                    body: if body.trim().is_empty() {
                                                        "<no log output>".to_string()
                                                    } else {
                                                        body
                                                    },
                                                    scroll: 0,
                                                };
                                            }
                                            Err(e) => status_msg = format!("logs error: {e:#}"),
                                        }
                                    } else {
                                        status_msg = "Logs shortcut applies to pods".to_string();
                                    }
                                }
                            }
                            KeyCode::Char('r') => {
                                if let Some(sel) = selected_row(active_tab, &table_state, &filtered)
                                {
                                    match kube
                                        .restart_workload(
                                            sel.kind,
                                            &sel.namespace,
                                            &sel.name,
                                            cfg.read_only,
                                        )
                                        .await
                                    {
                                        Ok(msg) => {
                                            status_msg = msg;
                                            next_refresh = Instant::now();
                                        }
                                        Err(e) => status_msg = format!("restart: {e:#}"),
                                    }
                                }
                            }
                            KeyCode::Char('s') => {
                                if let Some(sel) = selected_row(active_tab, &table_state, &filtered)
                                {
                                    if sel.kind == ResourceKind::Pods {
                                        status_msg = run_interactive_kubectl(
                                            &mut terminal,
                                            kube.kubeconfig_path.as_deref(),
                                            &kube.context_name,
                                            &[
                                                "-n",
                                                &sel.namespace,
                                                "exec",
                                                "-it",
                                                &sel.name,
                                                "--",
                                                "/bin/sh",
                                            ],
                                        );
                                    }
                                }
                            }
                            KeyCode::Char('F') => {
                                if let Some(sel) = selected_row(active_tab, &table_state, &filtered)
                                {
                                    if matches!(
                                        sel.kind,
                                        ResourceKind::Pods | ResourceKind::Services
                                    ) {
                                        status_msg = format!(
                                            "Port-forward tip: run `hanzo k8s -n {} port-forward {}/{} <local>:<remote>`",
                                            sel.namespace,
                                            sel.kind.title(),
                                            sel.name
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    };

    disable_raw_mode()?;
    terminal.backend_mut().execute(DisableMouseCapture)?;
    terminal.backend_mut().execute(LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    res
}

fn run_interactive_kubectl(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    kubeconfig: Option<&std::path::Path>,
    context: &str,
    args: &[&str],
) -> String {
    let _ = disable_raw_mode();
    let _ = terminal.backend_mut().execute(DisableMouseCapture);
    let _ = terminal.backend_mut().execute(LeaveAlternateScreen);
    let _ = terminal.show_cursor();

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
    let _ = terminal.backend_mut().execute(EnterAlternateScreen);
    let _ = terminal.backend_mut().execute(EnableMouseCapture);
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

#[allow(clippy::too_many_arguments)]
/// Header, body, footer.
fn frame(area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(2),
        ])
        .split(area)
}

/// The k8s row under the cursor; the Services and Models tabs have their own lists.
fn selected_row<'a>(
    tab: ViewTab,
    state: &TableState,
    rows: &[&'a ResourceRow],
) -> Option<&'a ResourceRow> {
    if matches!(tab, ViewTab::Services | ViewTab::Models) {
        return None;
    }
    state.selected().and_then(|i| rows.get(i)).copied()
}

#[allow(clippy::too_many_arguments)]
fn draw_ui(
    f: &mut ratatui::Frame,
    active_tab: ViewTab,
    active_kind: ResourceKind,
    active_ns: Option<&str>,
    kube: &KubeProvider,
    compute_board: &compute::Board,
    rows: &[&ResourceRow],
    svc_rows: &[&UnifiedWorkload],
    model_rows: &[&compute::ModelRow],
    nodes: &[ResourceRow],
    events: &[ResourceRow],
    census: &CensusSnapshot,
    filter_text: &str,
    status_msg: &str,
    mode: &InputMode,
    table_state: &mut TableState,
) {
    let chunks = frame(f.area());

    // Header: monochrome Hanzo identity + cluster status + 9 primary views
    let health_label = match &kube.health {
        ClusterHealth::Connected => Span::styled("● LIVE", Style::default().fg(Color::Green)),
        ClusterHealth::Unauthorized(_) => {
            Span::styled("● RBAC", Style::default().fg(Color::Yellow))
        }
        ClusterHealth::Degraded(_) => {
            Span::styled("● DEGRADED", Style::default().fg(Color::Yellow))
        }
        ClusterHealth::Offline(_) => Span::styled("● OFFLINE", Style::default().fg(Color::Red)),
    };
    let ns_label = active_ns.unwrap_or("all");
    let mut tab_spans = vec![
        Span::styled(
            " hanzo console ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        health_label,
        Span::raw(format!("  ctx:{}  ns:{}  ", kube.context_name, ns_label)),
    ];
    for tab in ViewTab::ALL {
        let style = if tab == active_tab {
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        tab_spans.push(Span::styled(format!(" {} ", tab.title()), style));
    }
    let header = Paragraph::new(Line::from(tab_spans)).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, chunks[0]);

    // Main body per active view
    match active_tab {
        // The landing page: this machine read every two seconds — CPU, memory,
        // swap, GPU, disk, network, serving — then every machine the person has
        // linked or that beats for the org, with the reading each one sent.
        ViewTab::Overview => compute::render(f, chunks[1], compute_board),
        // The cluster: its nodes, what runs on them, and what the census found.
        ViewTab::Machines => {
            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(6), Constraint::Min(6)])
                .split(chunks[1]);

            let cards = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                ])
                .split(split[0]);

            let ready_nodes = nodes.iter().filter(|n| !n.unhealthy).count();
            let unhealthy = rows.iter().filter(|r| r.unhealthy).count();
            let linked = compute_board.units();
            let online = linked.iter().filter(|u| u.online).count();

            render_card(
                f,
                cards[0],
                "Nodes",
                &format!("{ready_nodes}/{} Ready", nodes.len()),
                &census.hostname,
            );
            render_card(
                f,
                cards[1],
                "Machines",
                &format!("{online}/{} online", linked.len()),
                "linked · 1 Overview",
            );
            render_card(
                f,
                cards[2],
                "Workloads",
                &format!("{} shown", rows.len()),
                &format!("{unhealthy} attention"),
            );
            render_card(
                f,
                cards[3],
                "Diagnostics",
                &format!("{} anomalies", census.anomalies.len()),
                &format!("PG backends: {}", census.postgres_backends),
            );

            let lower = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
                .split(split[1]);
            let node_refs: Vec<&ResourceRow> = nodes.iter().collect();
            render_k8s_table(
                f,
                lower[0],
                ResourceKind::Nodes,
                ns_label,
                filter_text,
                &node_refs,
                table_state,
            );
            render_anomalies_panel(f, lower[1], census);
        }
        ViewTab::Services => {
            let header = Row::new(["NAME", "RUNTIME", "HOST", "PID", "STATUS", "CPU%", "DETAIL"])
                .style(Style::default().add_modifier(Modifier::BOLD));
            let wrows: Vec<Row> = svc_rows
                .iter()
                .map(|w| {
                    let style = if w.unhealthy {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default().fg(Color::Gray)
                    };
                    Row::new([
                        Cell::from(w.name.clone()),
                        Cell::from(w.runtime.label()),
                        Cell::from(w.host.clone()),
                        Cell::from(w.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into())),
                        Cell::from(w.status.clone()),
                        Cell::from(format!("{:.1}", w.cpu_pct)),
                        Cell::from(w.detail.clone()),
                    ])
                    .style(style)
                })
                .collect();
            let title = if filter_text.is_empty() {
                format!(" Services & Cloud plugins [{}] ", svc_rows.len())
            } else {
                format!(
                    " Services & Cloud plugins [{}] /{} ",
                    svc_rows.len(),
                    filter_text
                )
            };
            let t = Table::new(
                wrows,
                [
                    Constraint::Length(24),
                    Constraint::Length(11),
                    Constraint::Length(10),
                    Constraint::Length(9),
                    Constraint::Length(16),
                    Constraint::Length(7),
                    Constraint::Min(20),
                ],
            )
            .header(header)
            .row_highlight_style(Style::default().fg(Color::Black).bg(Color::White))
            .block(Block::default().title(title).borders(Borders::ALL));
            f.render_stateful_widget(t, chunks[1], table_state);
        }
        ViewTab::Models => {
            let header = Row::new(["MODEL", "STATE", "PORT", "SIZE"])
                .style(Style::default().add_modifier(Modifier::BOLD));
            let mrows: Vec<Row> = model_rows
                .iter()
                .map(|m| {
                    let (state, color) = if m.loaded {
                        ("● loaded", Color::Green)
                    } else {
                        ("○ on disk", Color::DarkGray)
                    };
                    Row::new([
                        Cell::from(m.id.clone()),
                        Cell::from(state).style(Style::default().fg(color)),
                        Cell::from(m.port.map(|p| format!(":{p}")).unwrap_or_default()),
                        Cell::from(m.size_gib.map(|g| format!("{g:.1}G")).unwrap_or_default()),
                    ])
                })
                .collect();
            let loaded = model_rows.iter().filter(|m| m.loaded).count();
            let title = if filter_text.is_empty() {
                format!(" Models · {loaded} loaded · {} total ", model_rows.len())
            } else {
                format!(" Models · {} match /{} ", model_rows.len(), filter_text)
            };
            let t = Table::new(
                mrows,
                [
                    Constraint::Length(36),
                    Constraint::Length(12),
                    Constraint::Length(8),
                    Constraint::Length(9),
                ],
            )
            .header(header)
            .row_highlight_style(Style::default().fg(Color::Black).bg(Color::White))
            .block(Block::default().title(title).borders(Borders::ALL));
            f.render_stateful_widget(t, chunks[1], table_state);
        }
        ViewTab::Events => {
            let ev_refs: Vec<&ResourceRow> = events.iter().collect();
            render_k8s_table(
                f,
                chunks[1],
                ResourceKind::Events,
                ns_label,
                filter_text,
                &ev_refs,
                table_state,
            );
        }
        ViewTab::Usage => {
            let body = format!(
                "Cloud Version:    {}\nCloud Revision:   {}\nEmbedded Plugins: {}\nLegacy External:  {}\nSQL Backends:     {}\nTotal Unified:    {} workloads\n\nTip: Run `hanzo savings` for detailed inference cost & quota savings.",
                census.cloud_version.as_deref().unwrap_or("unknown"),
                census.cloud_revision.as_deref().unwrap_or("unknown"),
                if census.embedded_plugins.is_empty() { "none".to_string() } else { census.embedded_plugins.join(", ") },
                census.standalone_legacy_plugins.len(),
                census.postgres_backends,
                census.workloads.len(),
            );
            let p = Paragraph::new(body)
                .block(
                    Block::default()
                        .title(" Usage, Efficiency & Runtime Consolidation ")
                        .borders(Borders::ALL),
                )
                .wrap(Wrap { trim: false });
            f.render_widget(p, chunks[1]);
        }
        ViewTab::Workloads | ViewTab::Network | ViewTab::Storage => {
            render_k8s_table(
                f,
                chunks[1],
                active_kind,
                ns_label,
                filter_text,
                rows,
                table_state,
            );
        }
    }

    // Footer bar: command/filter input or shortcuts + live status
    let live = if filter_text.is_empty() {
        String::new()
    } else {
        format!("[/{filter_text}  Esc clears]  ")
    };
    let footer_text = match mode {
        InputMode::Command(buf) => format!(":{buf}_"),
        InputMode::Filter(buf) => format!("/{buf}_   (↑/↓ select · Enter keeps · Esc clears)"),
        _ if active_tab == ViewTab::Overview => format!(
            " {live}←/→ View  ↑/↓ Machine  / Filter  g GPU on/off  : Command  +/- Charts  </> Side  ? Help  |  {status_msg}"
        ),
        _ if matches!(active_tab, ViewTab::Services | ViewTab::Models) => format!(
            " {live}←/→ View  ↑/↓ Select  / Filter  Home/End  : Command  ? Help  |  {status_msg}"
        ),
        _ => format!(
            " {live}←/→ View  ↑/↓ Select  / Filter  Enter Describe  y YAML  l Logs  s Shell  : Command  ? Help  |  {status_msg}"
        ),
    };
    let footer = Paragraph::new(footer_text)
        .style(Style::default().fg(Color::Gray))
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    f.render_widget(footer, chunks[2]);

    // Overlay modals
    match mode {
        InputMode::Modal {
            title,
            body,
            scroll,
        } => {
            let area = centered_rect(86, 82, f.area());
            f.render_widget(Clear, area);
            let modal = Paragraph::new(body.as_str())
                .block(
                    Block::default()
                        .title(format!(" {title} [Esc/q close, j/k scroll] "))
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::White)),
                )
                .scroll((*scroll, 0))
                .wrap(Wrap { trim: false });
            f.render_widget(modal, area);
        }
        InputMode::ConfirmDelete { kind, ns, name } => {
            let area = centered_rect(54, 24, f.area());
            f.render_widget(Clear, area);
            let modal = Paragraph::new(format!(
                "Confirm deletion of {} {}/{}\n\nPress [y] to delete or [n]/[Esc] to cancel.",
                kind.title(),
                ns,
                name
            ))
            .block(
                Block::default()
                    .title(" Confirm Delete ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Red)),
            )
            .wrap(Wrap { trim: false });
            f.render_widget(modal, area);
        }
        _ => {}
    }
}

fn render_card(f: &mut ratatui::Frame, area: Rect, title: &str, big: &str, sub: &str) {
    let text = vec![
        Line::from(Span::styled(
            big,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(sub, Style::default().fg(Color::DarkGray))),
    ];
    let p = Paragraph::new(text).block(
        Block::default()
            .title(format!(" {title} "))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(p, area);
}

fn render_k8s_table(
    f: &mut ratatui::Frame,
    area: Rect,
    kind: ResourceKind,
    ns_label: &str,
    filter_text: &str,
    rows: &[&ResourceRow],
    state: &mut TableState,
) {
    let header = Row::new([
        "NAMESPACE",
        "NAME",
        "READY",
        "STATUS",
        "RESTARTS",
        "NODE/IP",
        "AGE",
        "DETAIL",
    ])
    .style(
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    );
    let items: Vec<Row> = rows
        .iter()
        .map(|r| {
            let style = if r.unhealthy {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Gray)
            };
            Row::new([
                Cell::from(r.namespace.as_str()),
                Cell::from(r.name.as_str()),
                Cell::from(r.ready.as_str()),
                Cell::from(r.status.as_str()),
                Cell::from(r.restarts.to_string()),
                Cell::from(r.node.as_str()),
                Cell::from(r.age.as_str()),
                Cell::from(r.detail.as_str()),
            ])
            .style(style)
        })
        .collect();
    let title = if filter_text.is_empty() {
        format!(" {}({}) [{}] ", kind.title(), ns_label, rows.len())
    } else {
        format!(
            " {}({}) [{}] /{} ",
            kind.title(),
            ns_label,
            rows.len(),
            filter_text
        )
    };
    let table = Table::new(
        items,
        [
            Constraint::Length(14),
            Constraint::Length(34),
            Constraint::Length(8),
            Constraint::Length(16),
            Constraint::Length(8),
            Constraint::Length(14),
            Constraint::Length(6),
            Constraint::Min(12),
        ],
    )
    .header(header)
    .row_highlight_style(Style::default().fg(Color::Black).bg(Color::White))
    .block(Block::default().title(title).borders(Borders::ALL));
    f.render_stateful_widget(table, area, state);
}

fn render_anomalies_panel(f: &mut ratatui::Frame, area: Rect, census: &CensusSnapshot) {
    let body = if census.anomalies.is_empty() {
        "All checks nominal.\nNo duplicate runtimes, port conflicts, or unhealthy pods detected."
            .to_string()
    } else {
        census
            .anomalies
            .iter()
            .take(8)
            .map(|a| {
                format!(
                    "[{}] {}\n  {}\n  -> {}\n",
                    a.severity, a.title, a.evidence, a.remediation
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let p = Paragraph::new(body)
        .block(
            Block::default()
                .title(" Correlated Incidents (:diagnose) ")
                .borders(Borders::ALL),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(p, area);
}

fn centered_rect(pct_x: u16, pct_y: u16, r: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(v[1])[1]
}

const HELP_TEXT: &str = "\
Navigation:
  ← / → / 1..9  Switch views (Overview, Machines, Workloads, Models, Services, Network, Storage, Events, Usage)
  Tab / Shift+Tab  Next / previous view
  j / k / ↑ / ↓ Move selection (Home/End, PgUp/PgDn jump)
  0             Show all authorized namespaces
  /             Live filter: machines, workloads, models, services, tables (Esc clears)
  :             Command palette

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

Resource Actions:
  Enter / d     Describe selected resource + events
  y             View YAML (Secret values automatically redacted)
  l / Shift+L   View current / previous container logs
  g             Overview: selected machine's GPU on/off (requires --allow-mutations)
  s             Open interactive pod shell
  Shift+F       Port-forward command helper
  r             Restart deployment / statefulset / daemonset (requires --allow-mutations)
  Ctrl+D        Delete selected resource with confirmation (requires --allow-mutations)
";

#[cfg(test)]
mod tests {
    use super::ViewTab;

    #[test]
    fn view_tab_arrows_cycle_1_to_9() {
        let mut t = ViewTab::Overview;
        for expected in ViewTab::ALL.iter().skip(1) {
            t = t.next();
            assert_eq!(t, *expected);
        }
        assert_eq!(t.next(), ViewTab::Overview);
        assert_eq!(ViewTab::Overview.prev(), ViewTab::Usage);
        assert_eq!(ViewTab::Usage.prev(), ViewTab::Events);
    }
}
