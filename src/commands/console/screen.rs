//! Drawing the console and reading the pointer. The two share one set of
//! rectangles, so what a click lands on is what was drawn there: every clickable
//! thing is a `Target` at a `Rect`, found the same way whether it is a tab, a
//! header item, a list row or an item of an open dropdown.

use super::app::{nav, InputMode, Intent, Of, Pick, Ui, ViewTab};
use super::providers::kubernetes::{ClusterHealth, KubeProvider, ResourceKind, ResourceRow};
use super::providers::workloads::{CensusSnapshot, UnifiedWorkload};
use crate::commands::up::compute::{
    self, Board, Cloud, Drag, ModelRow, Pane, Unit, BORDER, RAISED, RAISED_BORDER, SOFT,
};
use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;

/// What the screen shows: the data the views read, already narrowed to the
/// machine in focus.
pub(super) struct View<'a> {
    pub kind: ResourceKind,
    pub ns: Option<&'a str>,
    pub head: &'a Head,
    pub kube: &'a KubeProvider,
    pub board: &'a Board,
    pub rows: &'a [&'a ResourceRow],
    pub svc: &'a [&'a UnifiedWorkload],
    pub models: &'a [ModelRow],
    pub census: &'a CensusSnapshot,
    pub machine: Option<&'a Unit>,
}

/// What the header says of the cluster: the namespace it reads.
pub(super) struct Head {
    pub ns: String,
}

impl Head {
    pub(super) fn of(ns: Option<&str>) -> Head {
        Head {
            ns: ns.unwrap_or("all").to_string(),
        }
    }
}

/// Header, body, footer.
pub(super) fn frame(area: Rect) -> [Rect; 3] {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(2),
        ])
        .split(area);
    [parts[0], parts[1], parts[2]]
}

/// A header item that opens a dropdown: its label, its value, and a `▾`.
pub(super) struct Chip {
    pub of: Of,
    pub rect: Rect,
    label: &'static str,
    value: String,
}

/// Where the header's parts sit: the title, then namespace and machine
/// on the first line, the account flush with the right edge, and one cell per
/// view on the line under it.
pub(super) struct Header {
    pub chips: Vec<Chip>,
    /// What the cloud says about the account, left of the account's own item.
    pub auth: Rect,
    pub tabs: Vec<(ViewTab, Rect)>,
}

const TITLE: &str = " hanzo console ";

pub(super) fn header(
    area: Rect,
    head: &Head,
    machine: Option<&str>,
    account: Option<&str>,
    cloud: Cloud,
) -> Header {
    let signed = account.unwrap_or("not signed in");
    let width =
        |label: &str, value: &str| (label.chars().count() + value.chars().count() + 6) as u16;
    let account_w = width("account", signed).min(area.width);
    let auth_w = cloud.message().map_or(0, |m| m.chars().count() as u16 + 4);
    let auth = Rect::new(
        (area.right() - account_w).saturating_sub(auth_w),
        area.y,
        auth_w,
        1,
    );
    let room = Rect::new(area.x, area.y, auth.x.saturating_sub(area.x), 1);
    // Each item follows the one before it; one that does not fit is cut short.
    let chip = |of: Of, label: &'static str, value: String, x: u16| Chip {
        of,
        rect: Rect::new(x, area.y, width(label, &value), 1).intersection(room),
        label,
        value,
    };
    let x_ns = area.x + TITLE.chars().count() as u16;
    let x_machine = x_ns + width("namespace", &head.ns);
    let mut chips = vec![chip(Of::Namespace, "namespace", head.ns.clone(), x_ns)];
    if let Some(m) = machine {
        chips.push(chip(Of::Machine, "machine", m.to_string(), x_machine));
    }
    chips.push(Chip {
        of: Of::Account,
        rect: Rect::new(area.right() - account_w, area.y, account_w, 1),
        label: "account",
        value: signed.to_string(),
    });
    let mut tabs = Vec::new();
    let mut x = area.x;
    for tab in ViewTab::ALL {
        let w = tab.title().chars().count() as u16 + 2;
        tabs.push((tab, Rect::new(x, area.y + 1, w, 1).intersection(area)));
        x += w;
    }
    Header { chips, auth, tabs }
}

/// The most items a dropdown shows at once.
const SHOWN: usize = 12;

/// Where an open dropdown is: under the header item that opened it (the account's
/// flush with the right edge), or in the upper middle for the actions menu.
pub(super) fn pick_rect(area: Rect, p: &Pick) -> Rect {
    // A row is `▶ `, the item and `  ●`; the note is a space and its words; the frame adds two.
    let items = p.items.iter().map(|i| i.chars().count() + 5);
    let note = p.note.iter().map(|n| n.chars().count() + 1);
    let widest = items.chain(note).max().unwrap_or(0);
    let w = (widest.max(26) as u16 + 2).min(area.width);
    let rows = p.shown().len().clamp(1, SHOWN) + usize::from(p.note.is_some());
    let h = (rows as u16 + 2).min(area.height);
    let (x, y) = match (&p.of, p.anchor) {
        (_, None) => (
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 3,
        ),
        (Of::Account, Some(a)) => (a.right().saturating_sub(w), a.y + 1),
        (_, Some(a)) => (a.x.min(area.right().saturating_sub(w)), a.y + 1),
    };
    Rect::new(x, y, w, h)
}

/// The visible items on screen, with where each sits: the window of at most
/// `SHOWN` that keeps the cursor in view.
fn pick_lines(area: Rect, p: &Pick) -> Vec<(Rect, usize)> {
    let r = pick_rect(area, p);
    let shown = p.shown();
    let first = (p.at + 1).saturating_sub(SHOWN);
    shown
        .iter()
        .enumerate()
        .skip(first)
        .take(SHOWN)
        .map(|(k, _)| {
            (
                Rect::new(r.x + 1, r.y + 1 + (k - first) as u16, r.width - 2, 1),
                k,
            )
        })
        .filter(|(l, _)| l.bottom() <= r.bottom())
        .collect()
}

/// Everything on the screen that answers a press.
pub(super) enum Target {
    Tab(ViewTab),
    /// A header item: it opens its dropdown.
    Chip(Of),
    /// The sign-in message of the header.
    SignIn,
    /// The focused machine's GPU lines: they open its list of GPUs.
    Gpus,
    /// A row of a list on the machines page, or its frame (`None`).
    Row(Pane, Option<usize>),
    /// A row of the table in front.
    Cell(usize),
    /// An item of the open dropdown, by its place among the visible ones.
    Item(usize),
}

/// The cells that answer a press now, in the order they win. While a dropdown is
/// open only its items do; a press anywhere else closes it.
pub(super) fn targets(
    area: Rect,
    ui: &Ui,
    board: &Board,
    head: &Head,
    len: usize,
) -> Vec<(Rect, Target)> {
    if let InputMode::Pick(p) = &ui.mode {
        return pick_lines(area, p)
            .into_iter()
            .map(|(r, k)| (r, Target::Item(k)))
            .collect();
    }
    let [top, body, _] = frame(area);
    let machine = board.machine();
    let h = header(
        top,
        head,
        machine.as_ref().map(|u| u.label.as_str()),
        board.account.as_deref(),
        board.cloud(),
    );
    let mut out: Vec<(Rect, Target)> = h
        .chips
        .iter()
        .map(|c| (c.rect, Target::Chip(c.of.clone())))
        .collect();
    if board.cloud().signs_in() {
        out.push((h.auth, Target::SignIn));
    }
    out.extend(h.tabs.into_iter().map(|(t, r)| (r, Target::Tab(t))));
    if ui.tab == ViewTab::Machines {
        out.extend(board.gpus_hit(body).map(|r| (r, Target::Gpus)));
        out.extend(
            board
                .hits(body)
                .into_iter()
                .map(|(r, pane, row)| (r, Target::Row(pane, row))),
        );
    } else {
        // The table fills the body: a border, a header line, then the rows.
        let off = ui.table.offset();
        let room = body.height.saturating_sub(3) as usize;
        out.extend((off..len.min(off + room)).map(|i| {
            let r = Rect::new(
                body.x + 1,
                body.y + 2 + (i - off) as u16,
                body.width.saturating_sub(2),
                1,
            );
            (r, Target::Cell(i))
        }));
    }
    out
}

/// A click, a right click, a wheel turn or a drag at `m` on a screen of `area`,
/// with `len` rows in the table in front. It moves what the pointer moves by
/// itself and answers what it needs the loop to do.
pub(super) fn press(
    m: MouseEvent,
    area: Rect,
    ui: &mut Ui,
    board: &mut Board,
    head: &Head,
    len: usize,
) -> Option<Intent> {
    let [_, body, _] = frame(area);
    let at = Rect::new(m.column, m.row, 1, 1);
    let left = m.kind == MouseEventKind::Down(MouseButton::Left);
    let right = m.kind == MouseEventKind::Down(MouseButton::Right);
    let wheel = match m.kind {
        MouseEventKind::ScrollDown => Some(1),
        MouseEventKind::ScrollUp => Some(-1),
        _ => None,
    };
    match ui.mode.clone() {
        InputMode::Pick(mut p) => {
            if let Some(by) = wheel {
                p.step(by);
                ui.mode = InputMode::Pick(p);
                return None;
            }
            if !(left || right) {
                return None;
            }
            let hit = targets(area, ui, board, head, len)
                .into_iter()
                .find(|(r, _)| r.intersects(at));
            match hit {
                Some((_, Target::Item(k))) => {
                    let i = *p.shown().get(k)?;
                    ui.mode = InputMode::Normal;
                    Some(Intent::Chosen(p.of.clone(), i, p.items[i].clone()))
                }
                // Inside the frame but not on an item: it stays open. Anywhere else closes it.
                _ => {
                    if !pick_rect(area, &p).intersects(at) {
                        ui.mode = InputMode::Normal;
                    }
                    None
                }
            }
        }
        InputMode::Modal { .. } => {
            if let (Some(by), InputMode::Modal { scroll, .. }) = (wheel, &mut ui.mode) {
                *scroll = if by < 0 {
                    scroll.saturating_sub(3)
                } else {
                    scroll.saturating_add(3)
                };
            }
            None
        }
        InputMode::Normal => {
            if let Some(by) = wheel {
                nav(
                    ui,
                    board,
                    len,
                    if by < 0 { KeyCode::Up } else { KeyCode::Down },
                );
                return None;
            }
            if ui.tab == ViewTab::Machines {
                match board.drag(m, body) {
                    Drag::Held => return None,
                    Drag::Released => return Some(Intent::Keep),
                    Drag::None => {}
                }
            }
            if !(left || right) {
                return None;
            }
            let (_, target) = targets(area, ui, board, head, len)
                .into_iter()
                .find(|(r, _)| r.intersects(at))?;
            match target {
                Target::Tab(t) => left.then_some(Intent::Tab(t)),
                Target::Chip(of) => left.then_some(Intent::Open(of)),
                Target::SignIn => left.then_some(Intent::SignIn),
                Target::Gpus => {
                    if left {
                        board.gpus_open = !board.gpus_open;
                    }
                    None
                }
                Target::Row(pane, row) => {
                    board.press(pane, row);
                    (right && row.is_some()).then_some(Intent::Menu)
                }
                Target::Cell(i) => {
                    ui.table.select(Some(i));
                    right.then_some(Intent::Menu)
                }
                Target::Item(_) => None,
            }
        }
        _ => None,
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// The row under the cursor: bright text on a soft grey fill, never white and
/// never reversed.
fn selected() -> Style {
    Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD)
        .bg(SOFT)
}

/// A column heading: light grey and bold.
fn heading() -> Style {
    Style::default()
        .fg(Color::Gray)
        .add_modifier(Modifier::BOLD)
}

pub(super) fn draw(f: &mut Frame, ui: &mut Ui, v: &View) {
    let [head, body, foot] = frame(f.area());
    draw_header(f, head, ui, v);
    match ui.tab {
        ViewTab::Machines => compute::render_page(f, body, v.board),
        ViewTab::Services => draw_services(f, body, ui, v),
        ViewTab::Models => draw_models(f, body, ui, v),
        ViewTab::Usage => {
            let c = v.census;
            let text = format!(
                "Cloud Version:    {}\nCloud Revision:   {}\nEmbedded Plugins: {}\nLegacy External:  {}\nSQL Backends:     {}\nTotal Unified:    {} workloads\n\nTip: Run `hanzo savings` for detailed inference cost & quota savings.",
                c.cloud_version.as_deref().unwrap_or("unknown"),
                c.cloud_revision.as_deref().unwrap_or("unknown"),
                if c.embedded_plugins.is_empty() {
                    "none".to_string()
                } else {
                    c.embedded_plugins.join(", ")
                },
                c.standalone_legacy_plugins.len(),
                c.postgres_backends,
                c.workloads.len(),
            );
            f.render_widget(
                Paragraph::new(text)
                    .block(framed(" Usage, Efficiency & Runtime Consolidation "))
                    .wrap(Wrap { trim: false }),
                body,
            );
        }
        ViewTab::Workloads | ViewTab::Network | ViewTab::Storage | ViewTab::Events => {
            draw_cluster(f, body, ui, v)
        }
    }
    draw_footer(f, foot, ui, v.board);
    draw_overlay(f, ui);
}

fn draw_header(f: &mut Frame, area: Rect, ui: &Ui, v: &View) {
    f.render_widget(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(BORDER)),
        area,
    );
    let h = header(
        area,
        v.head,
        v.machine.map(|u| u.label.as_str()),
        v.board.account.as_deref(),
        v.board.cloud(),
    );
    let white = Style::default().fg(Color::White);
    if let Some(message) = v.board.cloud().message() {
        let color = if v.board.cloud().signs_in() {
            Color::Yellow
        } else {
            Color::DarkGray
        };
        f.render_widget(
            Paragraph::new(Span::styled(
                format!(" ⚠ {message} "),
                Style::default().fg(color),
            )),
            h.auth,
        );
    }
    f.render_widget(
        Paragraph::new(Span::styled(TITLE, white.add_modifier(Modifier::BOLD))),
        Rect::new(area.x, area.y, TITLE.chars().count() as u16, 1).intersection(area),
    );
    for c in &h.chips {
        let signed_out = c.of == Of::Account && v.board.account.is_none();
        let value = if signed_out {
            dim()
        } else {
            white.add_modifier(Modifier::BOLD)
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(format!(" {} ", c.label), dim()),
                Span::styled(c.value.clone(), value),
                Span::styled(" ▾ ", dim()),
            ])),
            c.rect,
        );
    }
    // The active view is bold white; the others are dim. Nothing is filled or underlined.
    for (tab, r) in h.tabs {
        let title = if tab == ui.tab {
            Span::styled(tab.title(), white.add_modifier(Modifier::BOLD))
        } else {
            Span::styled(tab.title(), dim())
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::raw(" "), title, Span::raw(" ")])),
            r,
        );
    }
}

/// A framed panel: a dim border and a light grey title that is not bold.
fn framed(title: impl Into<Line<'static>>) -> Block<'static> {
    Block::default()
        .title(title)
        .title_style(Style::default().fg(Color::Gray))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
}

/// A list view: a framed table with the cursor row in white, or one line saying
/// why it is empty.
#[allow(clippy::too_many_arguments)]
fn table(
    f: &mut Frame,
    area: Rect,
    title: String,
    head: &[&str],
    widths: &[Constraint],
    rows: Vec<Row>,
    state: &mut TableState,
    empty: String,
) {
    let block = framed(title);
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(format!(" {empty}"), dim())).block(block),
            area,
        );
        return;
    }
    let t = Table::new(rows, widths.to_vec())
        .header(Row::new(head.to_vec()).style(heading()))
        .row_highlight_style(selected())
        .highlight_symbol("▶ ")
        .block(block);
    f.render_stateful_widget(t, area, state);
}

/// What to say in a list with nothing in it.
fn nothing(filter: &str, machine: Option<&Unit>, cluster: Option<&KubeProvider>) -> String {
    if !filter.trim().is_empty() {
        return "no match — Esc clears the filter".into();
    }
    match cluster.map(|k| &k.health) {
        Some(ClusterHealth::Offline(why)) => format!("cluster offline: {why}"),
        Some(ClusterHealth::Degraded(why) | ClusterHealth::Unauthorized(why)) => {
            format!("cluster unreachable: {}", why.lines().next().unwrap_or(""))
        }
        _ => match machine {
            Some(u) => format!("nothing on {}", u.label),
            None => "nothing here".into(),
        },
    }
}

/// ` · isis` for a list that follows the machine in focus.
fn on(machine: Option<&Unit>) -> String {
    machine
        .map(|u| format!(" · {}", u.label))
        .unwrap_or_default()
}

fn draw_cluster(f: &mut Frame, area: Rect, ui: &mut Ui, v: &View) {
    let items: Vec<Row> = v
        .rows
        .iter()
        .map(|r| {
            let style = Style::default().fg(if r.unhealthy {
                Color::Yellow
            } else {
                Color::Gray
            });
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
    let scoped = matches!(
        v.kind,
        ResourceKind::Pods | ResourceKind::Nodes | ResourceKind::Events
    );
    let who = if scoped { v.machine } else { None };
    let q = ui.filter.trim();
    let title = format!(
        " {}({}) [{}]{}{} ",
        v.kind.title(),
        v.ns.unwrap_or("all"),
        v.rows.len(),
        on(who),
        if q.is_empty() {
            String::new()
        } else {
            format!(" /{q}")
        },
    );
    let empty = nothing(&ui.filter, who, Some(v.kube));
    table(
        f,
        area,
        title,
        &[
            "NAMESPACE",
            "NAME",
            "READY",
            "STATUS",
            "RESTARTS",
            "NODE/IP",
            "AGE",
            "DETAIL",
        ],
        &[
            Constraint::Length(14),
            Constraint::Length(34),
            Constraint::Length(8),
            Constraint::Length(16),
            Constraint::Length(8),
            Constraint::Length(14),
            Constraint::Length(6),
            Constraint::Min(12),
        ],
        items,
        &mut ui.table,
        empty,
    );
}

fn draw_services(f: &mut Frame, area: Rect, ui: &mut Ui, v: &View) {
    let rows: Vec<Row> = v
        .svc
        .iter()
        .map(|w| {
            Row::new([
                Cell::from(w.name.clone()),
                Cell::from(w.runtime.label()),
                Cell::from(w.host.clone()),
                Cell::from(w.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into())),
                Cell::from(w.status.clone()),
                Cell::from(format!("{:.1}", w.cpu_pct)),
                Cell::from(w.detail.clone()),
            ])
            .style(Style::default().fg(if w.unhealthy {
                Color::Yellow
            } else {
                Color::Gray
            }))
        })
        .collect();
    let q = ui.filter.trim();
    let title = format!(
        " Services & Cloud plugins [{}]{}{} ",
        v.svc.len(),
        on(v.machine),
        if q.is_empty() {
            String::new()
        } else {
            format!(" /{q}")
        },
    );
    let empty = nothing(&ui.filter, v.machine, None);
    table(
        f,
        area,
        title,
        &["NAME", "RUNTIME", "HOST", "PID", "STATUS", "CPU%", "DETAIL"],
        &[
            Constraint::Length(24),
            Constraint::Length(11),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Length(16),
            Constraint::Length(7),
            Constraint::Min(20),
        ],
        rows,
        &mut ui.table,
        empty,
    );
}

fn draw_models(f: &mut Frame, area: Rect, ui: &mut Ui, v: &View) {
    let rows: Vec<Row> = v
        .models
        .iter()
        .map(|m| {
            let rate = v.machine.and_then(|u| u.rate(&m.id));
            let (state, color) = match (m.loaded, rate) {
                (true, Some(d)) => (format!("● {} tok/s", compute::tokens(d)), Color::Green),
                (true, None) => ("● idle".to_string(), Color::Green),
                (false, _) => ("○ on disk".to_string(), Color::DarkGray),
            };
            Row::new([
                Cell::from(m.id.clone()),
                Cell::from(state).style(Style::default().fg(color)),
                Cell::from(m.port.map(|p| format!(":{p}")).unwrap_or_default()),
                Cell::from(m.size_gib.map(|g| format!("{g:.1}G")).unwrap_or_default()),
            ])
        })
        .collect();
    let loaded = v.models.iter().filter(|m| m.loaded).count();
    let q = v.board.filters[Pane::Models as usize].trim().to_string();
    let title = if q.is_empty() {
        format!(
            " Models{} · {loaded} loaded · {} total ",
            on(v.machine),
            v.models.len()
        )
    } else {
        format!(" Models{} · {} match /{q} ", on(v.machine), v.models.len())
    };
    let empty = nothing(&q, v.machine, None);
    table(
        f,
        area,
        title,
        &["MODEL", "STATE", "PORT", "SIZE"],
        &[
            Constraint::Length(36),
            Constraint::Length(16),
            Constraint::Length(8),
            Constraint::Length(9),
        ],
        rows,
        &mut ui.table,
        empty,
    );
}

/// The keys that do something now, for the list that has them.
fn legend(ui: &Ui, board: &Board) -> &'static str {
    match (&ui.mode, ui.tab) {
        (InputMode::Pick(p), _) if p.typing.is_some() => {
            "type to narrow  ↑/↓ choose  Enter apply  Esc clears"
        }
        (InputMode::Pick(_), _) => "↑/↓ choose  Enter apply  / filter  click an item  Esc close",
        (InputMode::Confirm { .. }, _) => "y confirm  n/Esc cancel",
        (InputMode::Modal { .. }, _) => "↑/↓ scroll  Esc close",
        (_, ViewTab::Machines) => match board.pane {
            Pane::Machines => {
                "↑/↓ machine  Enter detail  a actions  / filter  Tab pane  n namespace  u account  ? help"
            }
            Pane::Models => {
                "↑/↓ model  Enter detail  a actions  / filter  Tab pane  n namespace  u account  ? help"
            }
            Pane::Workloads => {
                "↑/↓ workload  Enter detail  l logs  a actions  / filter  Tab pane  n namespace  ? help"
            }
        },
        (_, ViewTab::Models | ViewTab::Services) => {
            "↑/↓ select  Enter detail  a actions  / filter  m machine  n namespace  u account  ? help"
        }
        (_, ViewTab::Usage) => "←/→ view  m machine  n namespace  u account  ? help",
        _ => "↑/↓ select  Enter describe  y yaml  l logs  s shell  a actions  / filter  m machine  n namespace  ? help",
    }
}

fn draw_footer(f: &mut Frame, area: Rect, ui: &Ui, board: &Board) {
    let slot = match ui.tab {
        ViewTab::Machines => &board.filters[board.pane as usize],
        ViewTab::Models => &board.filters[Pane::Models as usize],
        _ => &ui.filter,
    };
    let text = match &ui.mode {
        InputMode::Command(buf) => format!(":{buf}_"),
        InputMode::Filter => {
            format!("/{slot}_   (type to narrow · ↑/↓ select · Enter keeps · Esc clears)")
        }
        _ => {
            let chip = if slot.is_empty() {
                String::new()
            } else {
                format!("[/{slot}  Esc clears]  ")
            };
            format!(" {chip}{}  |  {}", legend(ui, board), ui.status)
        }
    };
    f.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(Color::Gray))
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(Style::default().fg(BORDER)),
            ),
        area,
    );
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

/// An open dropdown: its items under the header item that opened it, raised off
/// the page by its own background and a lighter border. The cursor item sits on a
/// soft grey fill, the current value is marked `●`, what is typed in `/` is in the
/// title, and a line says so when nothing matches or the list is a stale one.
fn draw_pick(f: &mut Frame, area: Rect, p: &Pick) {
    let r = pick_rect(area, p);
    f.render_widget(Clear, r);
    let shown = p.shown();
    let first = (p.at + 1).saturating_sub(SHOWN);
    let mut lines: Vec<Line> = shown
        .iter()
        .enumerate()
        .skip(first)
        .take(SHOWN)
        .map(|(k, &i)| {
            let line = Line::from(vec![
                Span::raw(if k == p.at { "▶ " } else { "  " }),
                Span::raw(p.items[i].clone()),
                Span::styled(
                    if p.current == Some(i) { "  ●" } else { "" },
                    Style::default().fg(Color::Green),
                ),
            ]);
            if k == p.at {
                line.style(selected())
            } else {
                line.style(Style::default().fg(Color::Gray))
            }
        })
        .collect();
    if shown.is_empty() {
        lines.push(Line::from(Span::styled(
            if p.typing.is_some() {
                " no match"
            } else {
                " none"
            },
            dim(),
        )));
    }
    if let Some(note) = &p.note {
        lines.push(Line::from(Span::styled(format!(" {note}"), dim())));
    }
    let title = match &p.typing {
        Some(t) => format!(" {} /{t}_ ", p.of.title()),
        None => format!(" {} ", p.of.title()),
    };
    f.render_widget(Paragraph::new(lines).block(raised(title, RAISED_BORDER)), r);
}

/// A popup's frame: its own background, a lighter grey border, a light grey title.
fn raised(title: String, border: Color) -> Block<'static> {
    Block::default()
        .title(title)
        .title_style(Style::default().fg(Color::Gray))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .style(Style::default().bg(RAISED))
}

fn draw_overlay(f: &mut Frame, ui: &Ui) {
    let area = f.area();
    match &ui.mode {
        InputMode::Modal {
            title,
            body,
            scroll,
        } => {
            let r = centered_rect(86, 82, area);
            f.render_widget(Clear, r);
            f.render_widget(
                Paragraph::new(body.as_str())
                    .block(raised(
                        format!(" {title} [Esc/q close, j/k scroll] "),
                        RAISED_BORDER,
                    ))
                    .scroll((*scroll, 0))
                    .wrap(Wrap { trim: false }),
                r,
            );
        }
        InputMode::Confirm { act, subject } => {
            let r = centered_rect(54, 24, area);
            f.render_widget(Clear, r);
            f.render_widget(
                Paragraph::new(format!(
                    "{} {}?\n\nPress [y] to confirm or [n]/[Esc] to cancel.",
                    act.label(),
                    subject.name()
                ))
                .block(raised(" Confirm ".into(), Color::Red))
                .wrap(Wrap { trim: false }),
                r,
            );
        }
        InputMode::Pick(p) => draw_pick(f, area, p),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::{keep_layout, kept_layout, pick_for, Act, Names, PickKey};
    use super::*;
    use crate::commands::console::providers::kubernetes::ResourceKind;
    use crate::commands::console::providers::workloads::CensusSnapshot;
    use crate::commands::up::compute::tests::light;
    use crate::commands::up::compute::{Linked, Target as Registered, TopRow, Update};
    use crate::config::ConsoleLayout;
    use crossterm::event::KeyModifiers;
    use hanzo_gen::context::{Gpu, Machine, Metrics, Spec};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 120,
        height: 40,
    };

    fn machine() -> Machine {
        Machine {
            spec: Spec {
                os: "darwin".into(),
                arch: "arm64".into(),
                cpus: 12,
                memory: 36 << 30,
                gpus: vec![Gpu {
                    vendor: "apple".into(),
                    model: "M3 Max".into(),
                    memory: 0,
                }],
                ..Default::default()
            },
            metrics: Metrics {
                load1: 2.4,
                mem_used: 22 << 30,
                gpu_util: 0.12,
                cpu_util: Some(0.3),
                model: Some("zen-7".into()),
                decode: Some(41.2),
                prefill: Some(1200.0),
                ttft: Some(0.21),
                running: Some(1),
                waiting: Some(0),
                kv_cache: Some(0.12),
                ..Default::default()
            },
        }
    }

    /// A heartbeat from `host` for the record `dev_<label>`.
    fn target(id: &str, label: &str, host: &str) -> Registered {
        serde_json::from_value(serde_json::json!({
            "id": id, "label": label, "kind": "gpu", "status": "online", "host": host,
            "deviceId": format!("dev_{label}"),
            "spec": {"os": "linux", "arch": "amd64", "cpus": 32, "memory": 68719476736i64},
            "metricsAt": "2026-12-15T00:00:00Z"
        }))
        .unwrap()
    }

    /// This machine's OS calls it `dbc`; its registry record is named `isis`.
    fn board() -> Board {
        let mut b = Board::default();
        b.host = "dbc".into();
        b.device = Some("dev_isis".into());
        b.apply(Update::Local(Box::new(machine())));
        b.apply(Update::Fleet(Ok(vec![
            target("tgt_isis", "isis", "dbc"),
            target("tgt_dgx", "dgx", "dgx"),
            target("tgt_evo", "evo", "evo"),
        ])));
        b.apply(Update::ClusterNodes(vec![
            serde_json::from_value::<Linked>(
                serde_json::json!({"id": "mesh:dbc", "name": "dbc", "state": "online"}),
            )
            .unwrap(),
        ]));
        let record = |name: &str| {
            serde_json::from_value::<Linked>(
                serde_json::json!({"id": format!("dev_{name}"), "name": name, "state": "online"}),
            )
            .unwrap()
        };
        b.apply(Update::Linked(Ok(vec![
            record("isis"),
            record("dgx"),
            record("evo"),
        ])));
        let model = |id: &str, loaded: bool, port: Option<u16>, size: Option<f64>| ModelRow {
            id: id.into(),
            loaded,
            port,
            size_gib: size,
        };
        b.apply(Update::Models(vec![
            model("zen-7", true, Some(36900), None),
            model("kai-2", true, Some(8082), None),
            model("zen-7-mini", false, None, Some(13.0)),
        ]));
        b.apply(Update::Accounts {
            active: Some("hanzo/z".into()),
            all: vec!["hanzo/z".into(), "hanzo/dev".into()],
            api: "https://api.hanzo.ai".into(),
        });
        let work = |name: &str, host: &str, cpu: f32| TopRow {
            name: name.into(),
            kind: "Pod".into(),
            host: host.into(),
            status: "Running (1/1)".into(),
            cpu,
            mem: 1.0,
            bad: false,
        };
        b.top = vec![
            work("hanzo/gateway-1", "dbc", 4.0),
            work("hanzo/sql-0", "dbc", 2.0),
            work("hanzo/other-0", "dgx", 1.0),
        ];
        b
    }

    fn census() -> CensusSnapshot {
        CensusSnapshot {
            hostname: "dbc".into(),
            workloads: Vec::new(),
            embedded_plugins: Vec::new(),
            standalone_legacy_plugins: Vec::new(),
            postgres_backends: 0,
            quasar_port_2380_open: false,
            kine_port_2379_open: false,
            cloud_version: None,
            cloud_revision: None,
            anomalies: Vec::new(),
        }
    }

    fn ui(tab: ViewTab) -> Ui {
        Ui {
            tab,
            mode: InputMode::Normal,
            table: TableState::default(),
            filter: String::new(),
            status: "Read-only mode".into(),
        }
    }

    fn pod(name: &str, node: &str) -> ResourceRow {
        ResourceRow {
            kind: ResourceKind::Pods,
            namespace: "hanzo".into(),
            name: name.into(),
            ready: "1/1".into(),
            status: "Running".into(),
            restarts: 0,
            node: node.into(),
            age: "3d".into(),
            detail: String::new(),
            unhealthy: false,
            owner: String::new(),
        }
    }

    fn head_of(_: &KubeProvider) -> Head {
        Head::of(Some("hanzo"))
    }

    fn render(ui: &mut Ui, board: &Board, kube: &KubeProvider, rows: &[&ResourceRow]) -> Buffer {
        let head = head_of(kube);
        let models = board
            .machine()
            .map(|u| board.shown_models(&u))
            .unwrap_or_default();
        let machine = board.machine();
        let mut term = Terminal::new(TestBackend::new(AREA.width, AREA.height)).unwrap();
        term.draw(|f| {
            draw(
                f,
                ui,
                &View {
                    kind: ResourceKind::Pods,
                    ns: Some("hanzo"),
                    head: &head,
                    kube,
                    board,
                    rows,
                    svc: &[],
                    models: &models,
                    census: &census(),
                    machine: machine.as_ref(),
                },
            )
        })
        .unwrap();
        term.backend().buffer().clone()
    }

    fn lines(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn text(buf: &Buffer) -> String {
        lines(buf).join("\n")
    }

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::empty(),
        }
    }

    fn click(x: u16, y: u16) -> MouseEvent {
        mouse(MouseEventKind::Down(MouseButton::Left), x, y)
    }

    fn offline() -> KubeProvider {
        KubeProvider::offline("default", "no readable kubeconfig found")
    }

    /// The row on screen of the `i`th line of a list panel.
    fn first_row(panel: Rect, head: u16, i: u16) -> (u16, u16) {
        (panel.x + 6, panel.y + 1 + head + i)
    }

    /// What the loop does when a header item asks for its dropdown.
    fn open(of: Of, _kube: &KubeProvider, b: &Board, names: &Names, ui: &mut Ui) {
        let h = header(
            frame(AREA)[0],
            &Head::of(Some("hanzo")),
            b.machine().as_ref().map(|u| u.label.as_str()),
            b.account.as_deref(),
            Cloud::Ok,
        );
        let anchor = h.chips.iter().find(|c| c.of == of).map(|c| c.rect);
        ui.mode = InputMode::Pick(pick_for(of, b, names, Some("hanzo"), anchor));
    }

    fn page(b: &Board) -> compute::Page {
        compute::page(frame(AREA)[1], b, &b.units())
    }

    fn panel_first_rows(buf: &Buffer, r: Rect) -> String {
        (r.x + 1..r.right().saturating_sub(1))
            .map(|x| buf[(x, r.y + 1)].symbol())
            .collect()
    }

    #[test]
    fn nothing_is_filled_light_and_nothing_says_live_serve_or_accounts() {
        let b = board();
        let kube = offline();
        let p = pod("gateway-1", "dbc");
        for tab in ViewTab::ALL {
            for mode in [
                InputMode::Normal,
                InputMode::Modal {
                    title: "Machine isis".into(),
                    body: "name      isis".into(),
                    scroll: 0,
                },
            ] {
                let mut u = ui(tab);
                u.mode = mode;
                u.table.select(Some(0));
                let buf = render(&mut u, &b, &kube, &[&p]);
                for c in buf.content() {
                    assert!(!light(c.bg), "{tab:?}: light fill under {:?}", c.symbol());
                    assert!(
                        !c.modifier.contains(ratatui::style::Modifier::REVERSED),
                        "{tab:?}: reversed cell {:?}",
                        c.symbol()
                    );
                }
                let lines = lines(&buf);
                let all = lines.join("\n").to_lowercase();
                for word in ["live", "serving", "serve"] {
                    // The footer's legend and the model names are the only places it may appear.
                    let body: String = lines[..lines.len() - 2].join("\n").to_lowercase();
                    assert!(!body.contains(word), "{tab:?} says {word}:\n{all}");
                }
                assert!(
                    !lines[1..].iter().any(|l| l.contains("accounts")),
                    "{tab:?}: accounts appear below the header"
                );
            }
        }
    }

    fn near_white(c: Color) -> bool {
        match c {
            Color::White | Color::Gray => true,
            Color::Rgb(r, g, b) => r.min(g).min(b) >= 170,
            Color::Indexed(i) => i == 7 || i == 15 || i >= 250,
            _ => false,
        }
    }

    #[test]
    fn no_border_is_white_nothing_is_underlined_and_popups_are_raised() {
        let b = board();
        let kube = offline();
        let p = pod("gateway-1", "dbc");
        let borders = "─│┌┐└┘╭╮╰╯├┤┬┴┼";
        let mut seen = 0;
        for tab in ViewTab::ALL {
            let mut modes = vec![
                InputMode::Normal,
                InputMode::Modal {
                    title: "Machine isis".into(),
                    body: "name      isis".into(),
                    scroll: 0,
                },
            ];
            for of in [Of::Account, Of::Namespace, Of::Machine] {
                let mut u = ui(tab);
                open(of, &kube, &b, &Names::default(), &mut u);
                modes.push(u.mode);
            }
            for mode in modes {
                let mut u = ui(tab);
                u.mode = mode.clone();
                u.table.select(Some(0));
                let buf = render(&mut u, &b, &kube, &[&p]);
                for c in buf.content() {
                    assert!(
                        !c.modifier.contains(ratatui::style::Modifier::UNDERLINED),
                        "{tab:?}: underlined {:?}",
                        c.symbol()
                    );
                    if c.symbol().chars().all(|ch| borders.contains(ch)) && !c.symbol().is_empty() {
                        seen += 1;
                        assert!(
                            !near_white(c.fg),
                            "{tab:?}: bright border {:?} {:?}",
                            c.symbol(),
                            c.fg
                        );
                    }
                }
                // An open dropdown is raised: its own background, with a soft grey cursor row.
                if let InputMode::Pick(pick) = &mode {
                    let r = pick_rect(AREA, pick);
                    assert_eq!(
                        buf[(r.x, r.y)].bg,
                        compute::RAISED,
                        "{tab:?}: {:?}",
                        pick.of
                    );
                    let lines = pick_lines(AREA, pick);
                    assert!(
                        lines.iter().any(|(_, k)| *k == pick.at),
                        "{tab:?}: {:?} shows its cursor row",
                        pick.of
                    );
                    for (line, k) in lines {
                        let want = if k == pick.at {
                            compute::SOFT
                        } else {
                            compute::RAISED
                        };
                        assert_eq!(
                            buf[(line.x + 1, line.y)].bg,
                            want,
                            "{tab:?}: {:?} row {k}",
                            pick.of
                        );
                    }
                }
            }
        }
        assert!(seen > 500, "borders were checked: {seen}");
    }

    #[test]
    fn the_machine_list_shows_the_registered_name_never_the_hostname() {
        let b = board();
        let labels: Vec<String> = b.units().into_iter().map(|u| u.label).collect();
        assert_eq!(
            labels,
            ["isis", "dgx", "evo"],
            "`dbc` joins its record `isis` by device id"
        );
        let buf = render(&mut ui(ViewTab::Machines), &b, &offline(), &[]);
        let t = text(&buf);
        assert!(t.contains("isis"), "{t}");
        assert!(!t.contains("dbc"), "the old host name leaked:\n{t}");
        assert!(
            t.contains("hanzo/gateway-1") && !t.contains("hanzo/other-0"),
            "{t}"
        );
    }

    #[test]
    fn the_account_switcher_sits_in_the_top_right_and_a_click_opens_it() {
        let mut b = board();
        let head = head_of(&offline());
        let h = header(
            frame(AREA)[0],
            &head,
            Some("isis"),
            b.account.as_deref(),
            Cloud::Ok,
        );
        let acct = h.chips.iter().find(|c| c.of == Of::Account).unwrap().rect;
        assert_eq!(acct.y, 0);
        assert_eq!(acct.right(), AREA.width, "flush with the right edge");
        let mut u = ui(ViewTab::Machines);
        let buf = render(&mut u, &b, &offline(), &[]);
        let top: String = (acct.x..acct.right())
            .map(|x| buf[(x, 0)].symbol())
            .collect();
        // Like every item it ends in a one-cell gap, which here is the margin at the edge.
        assert_eq!(top, " account hanzo/z ▾  ");
        let got = press(click(acct.x + 3, 0), AREA, &mut u, &mut b, &head, 0);
        assert!(matches!(got, Some(Intent::Open(Of::Account))), "{got:?}");
    }

    #[test]
    fn a_click_on_a_machine_brings_the_whole_view_to_it() {
        let mut b = board();
        let head = head_of(&offline());
        let mut u = ui(ViewTab::Machines);
        let (x, y) = first_row(page(&b).machines, 1, 1);
        assert!(press(click(x, y), AREA, &mut u, &mut b, &head, 0).is_none());
        assert_eq!(b.machine().unwrap().label, "dgx");
        let t = text(&render(&mut u, &b, &offline(), &[]));
        assert!(t.contains("machine dgx"), "{t}");
        assert!(t.contains("models · dgx"), "{t}");
        assert!(t.contains("workloads · dgx"), "{t}");
        assert!(
            t.contains("hanzo/other-0") && !t.contains("hanzo/gateway-1"),
            "{t}"
        );
    }

    #[test]
    fn a_click_on_a_model_focuses_it_and_the_models_say_what_serves() {
        let mut b = board();
        let head = head_of(&offline());
        let mut u = ui(ViewTab::Machines);
        let (x, y) = first_row(page(&b).models, 0, 1);
        press(click(x, y), AREA, &mut u, &mut b, &head, 0);
        assert_eq!((b.pane, b.model), (Pane::Models, 1));
        let t = text(&render(&mut u, &b, &offline(), &[]));
        assert!(t.contains("41.2 tok/s") && t.contains("idle"), "{t}");
    }

    #[test]
    fn every_tab_label_is_clickable_across_its_whole_cell_range() {
        let head = head_of(&offline());
        let h = header(
            frame(AREA)[0],
            &head,
            Some("isis"),
            Some("hanzo/z"),
            Cloud::Ok,
        );
        let mut right = 0;
        for (i, (tab, r)) in h.tabs.iter().enumerate() {
            assert_eq!(r.x, right, "no dead gap before {tab:?}");
            right = r.right();
            let digit = tab.title().chars().next().unwrap();
            assert_eq!(digit.to_digit(10), Some(i as u32 + 1));
            assert_eq!(
                ViewTab::from_digit(digit),
                Some(*tab),
                "the digit key still works"
            );
            for x in r.x..r.right() {
                let (mut u, mut b) = (ui(ViewTab::Usage), board());
                let got = press(click(x, r.y), AREA, &mut u, &mut b, &head, 0);
                assert!(
                    matches!(got, Some(Intent::Tab(t)) if t == *tab),
                    "{tab:?} at x={x}: {got:?}"
                );
            }
            // Clicked, the label is the active one: white, bold and underlined.
            let mut u = ui(*tab);
            let buf = render(&mut u, &board(), &offline(), &[]);
            let cell = &buf[(r.x + 1, r.y)];
            assert!(
                cell.modifier.contains(ratatui::style::Modifier::BOLD)
                    && cell.fg == Color::White
                    && !cell.modifier.contains(ratatui::style::Modifier::UNDERLINED),
                "{tab:?} is not drawn active"
            );
            let other = h.tabs.iter().find(|(t, _)| t != tab).unwrap().1;
            let cell = &buf[(other.x + 1, other.y)];
            assert!(
                !cell.modifier.contains(ratatui::style::Modifier::BOLD) && cell.fg != Color::White,
                "an inactive tab is dim"
            );
        }
    }

    #[test]
    fn inert_areas_do_nothing() {
        let head = head_of(&offline());
        let (mut u, mut b) = (ui(ViewTab::Workloads), board());
        let (p1, p2) = (pod("a-1", "dbc"), pod("b-2", "dbc"));
        render(&mut u, &b, &offline(), &[&p1, &p2]);
        u.table.select(Some(0));
        let before = (u.tab, u.table.selected(), b.selected, b.pane);
        for (x, y) in [
            (3, 0),
            (60, 0),
            (118, 2),
            (50, AREA.height - 1),
            (40, AREA.height - 4),
        ] {
            let got = press(click(x, y), AREA, &mut u, &mut b, &head, 2);
            assert!(got.is_none(), "({x},{y}) did something: {got:?}");
        }
        assert_eq!(before, (u.tab, u.table.selected(), b.selected, b.pane));
        assert!(matches!(u.mode, InputMode::Normal));
    }

    #[test]
    fn header_items_open_the_one_kind_of_dropdown() {
        let head = head_of(&offline());
        let b = board();
        let h = header(
            frame(AREA)[0],
            &head,
            Some("isis"),
            b.account.as_deref(),
            Cloud::Ok,
        );
        let wants = [Of::Namespace, Of::Machine, Of::Account];
        assert_eq!(
            h.chips.iter().map(|c| c.of.clone()).collect::<Vec<_>>(),
            wants
        );
        for c in &h.chips {
            for x in c.rect.x..c.rect.right() {
                let (mut u, mut b) = (ui(ViewTab::Machines), board());
                let got = press(click(x, 0), AREA, &mut u, &mut b, &head, 0);
                assert!(
                    matches!(&got, Some(Intent::Open(of)) if *of == c.of),
                    "{:?} at {x}: {got:?}",
                    c.of
                );
            }
        }
    }

    #[test]
    fn the_namespace_list_is_never_empty_when_the_cluster_is_down() {
        let kube = offline();
        let (b, mut u) = (board(), ui(ViewTab::Machines));
        open(Of::Namespace, &kube, &b, &Names::default(), &mut u);
        let t = text(&render(&mut u, &b, &kube, &[]));
        assert!(
            t.contains("namespaces") && t.contains("all") && t.contains("hanzo"),
            "{t}"
        );
        assert!(t.contains("unreachable"), "{t}");
        // A cluster that answered once leaves its last list.
        let names = Names {
            list: vec!["hanzo".into(), "tenant-a".into()],
            fresh: false,
        };
        open(Of::Namespace, &kube, &b, &names, &mut u);
        let t = text(&render(&mut u, &b, &kube, &[]));
        assert!(t.contains("tenant-a") && t.contains("last known"), "{t}");
    }

    #[test]
    fn a_click_outside_closes_any_dropdown_and_inside_the_frame_keeps_it() {
        let kube = offline();
        for of in [Of::Account, Of::Namespace, Of::Machine] {
            let (mut b, mut u) = (board(), ui(ViewTab::Machines));
            open(of, &kube, &b, &Names::default(), &mut u);
            let InputMode::Pick(p) = &u.mode else {
                panic!()
            };
            let pop = pick_rect(AREA, p);
            let head = head_of(&kube);
            // On the frame's own border: it stays.
            press(
                click(pop.x, pop.bottom() - 1),
                AREA,
                &mut u,
                &mut b,
                &head,
                0,
            );
            assert!(matches!(u.mode, InputMode::Pick(_)));
            // Anywhere else: it closes, and nothing else is clicked through it.
            let got = press(click(2, AREA.height - 4), AREA, &mut u, &mut b, &head, 0);
            assert!(got.is_none() && matches!(u.mode, InputMode::Normal));
        }
    }

    #[test]
    fn the_filter_works_inside_a_dropdown() {
        let kube = offline();
        let (b, mut u) = (board(), ui(ViewTab::Machines));
        let names = Names {
            list: vec!["prod".into(), "lab".into()],
            fresh: true,
        };
        open(Of::Namespace, &kube, &b, &names, &mut u);
        let InputMode::Pick(mut p) = u.mode.clone() else {
            panic!()
        };
        assert!(matches!(p.key(KeyCode::Char('/')), PickKey::Stay));
        for c in "pro".chars() {
            p.key(KeyCode::Char(c));
        }
        assert_eq!(p.shown(), vec![1]);
        u.mode = InputMode::Pick(p.clone());
        let t = text(&render(&mut u, &b, &kube, &[]));
        assert!(
            t.contains("/pro_") && t.contains("prod") && !t.contains("lab"),
            "{t}"
        );
        assert!(matches!(p.key(KeyCode::Enter), PickKey::Choose(1)));
        for c in "zz".chars() {
            p.key(KeyCode::Char(c));
        }
        u.mode = InputMode::Pick(p.clone());
        assert!(text(&render(&mut u, &b, &kube, &[])).contains("no match"));
        assert!(
            matches!(p.key(KeyCode::Esc), PickKey::Stay),
            "Esc clears the filter first"
        );
        assert!(
            matches!(p.key(KeyCode::Esc), PickKey::Close),
            "and closes the second time"
        );
    }

    #[test]
    fn right_click_opens_the_actions_and_the_wheel_walks_the_focused_list() {
        let (mut b, mut u) = (board(), ui(ViewTab::Machines));
        let head = head_of(&offline());
        let (x, y) = first_row(page(&b).machines, 1, 2);
        let got = press(
            mouse(MouseEventKind::Down(MouseButton::Right), x, y),
            AREA,
            &mut u,
            &mut b,
            &head,
            0,
        );
        assert!(matches!(got, Some(Intent::Menu)));
        assert_eq!(
            b.machine().unwrap().label,
            "evo",
            "the row under the pointer is picked first"
        );
        b.select(0);
        b.focus(1);
        assert_eq!(b.pane, Pane::Models);
        press(
            mouse(MouseEventKind::ScrollDown, 10, 10),
            AREA,
            &mut u,
            &mut b,
            &head,
            0,
        );
        assert_eq!(b.model, 1, "the wheel moves the list that has the keys");
    }

    #[test]
    fn a_table_row_is_clickable_and_a_menu_item_runs() {
        let (mut b, mut u) = (board(), ui(ViewTab::Workloads));
        b.select(1);
        let head = head_of(&offline());
        let (p1, p2) = (pod("a-1", "dgx"), pod("b-2", "dgx"));
        let rows = [&p1, &p2];
        render(&mut u, &b, &offline(), &rows);
        let body = frame(AREA)[1];
        assert!(press(click(8, body.y + 3), AREA, &mut u, &mut b, &head, 2).is_none());
        assert_eq!(u.table.selected(), Some(1));
        u.mode = InputMode::Pick(pick_for(
            Of::Action(vec![Act::Describe, Act::Logs]),
            &b,
            &Names::default(),
            None,
            None,
        ));
        let InputMode::Pick(p) = &u.mode else {
            panic!()
        };
        let pop = pick_rect(AREA, p);
        let got = press(click(pop.x + 2, pop.y + 2), AREA, &mut u, &mut b, &head, 2);
        assert!(
            matches!(got, Some(Intent::Chosen(Of::Action(_), 1, _))),
            "{got:?}"
        );
    }

    #[test]
    fn a_filter_narrows_the_focused_list_and_no_match_says_so() {
        let mut b = board();
        b.filters[Pane::Machines as usize] = "dg".into();
        b.settle();
        assert_eq!(
            b.machine().unwrap().label,
            "dgx",
            "focus moves to what the filter shows"
        );
        let t = text(&render(&mut ui(ViewTab::Machines), &b, &offline(), &[]));
        assert!(t.contains("/dg") && !t.contains("evo"), "{t}");

        let mut b = board();
        b.focus(1);
        b.filters[Pane::Models as usize] = "zzz".into();
        let t = text(&render(&mut ui(ViewTab::Machines), &b, &offline(), &[]));
        assert!(
            t.contains("models · isis · /zzz") && t.contains("no match"),
            "{t}"
        );

        let mut u = ui(ViewTab::Workloads);
        u.filter = "zzz".into();
        let t = text(&render(&mut u, &board(), &offline(), &[]));
        assert!(t.contains("no match") && t.contains("/zzz"), "{t}");
    }

    #[test]
    fn an_unreachable_cluster_renders_cleanly() {
        let b = board();
        for tab in ViewTab::ALL {
            let t = text(&render(&mut ui(tab), &b, &offline(), &[]));
            assert!(t.contains("namespace hanzo"), "{tab:?}:\n{t}");
            assert!(
                !t.contains("connected") && !t.contains("degraded"),
                "no status dot: {t}"
            );
            assert!(!t.contains("cluster default"), "no cluster item: {t}");
        }
        let t = text(&render(&mut ui(ViewTab::Workloads), &b, &offline(), &[]));
        assert!(
            t.contains("cluster offline: no readable kubeconfig found"),
            "{t}"
        );
    }

    #[test]
    fn the_footer_names_the_keys_of_the_focused_list() {
        let mut b = board();
        let footer = |b: &Board| {
            lines(&render(&mut ui(ViewTab::Machines), b, &offline(), &[]))[AREA.height as usize - 1]
                .clone()
        };
        assert!(footer(&b).contains("↑/↓ machine"));
        b.focus(1);
        assert!(footer(&b).contains("↑/↓ model"));
        b.focus(1);
        assert!(footer(&b).contains("l logs"));
    }

    #[test]
    fn the_page_is_split_evenly_and_the_workloads_take_the_whole_right_column() {
        let b = board();
        let g = page(&b);
        let body = frame(AREA)[1];
        let rest_h = body.height - g.unit.height;
        assert_eq!(g.machines.width, g.models.width);
        assert!(
            g.machines.height.abs_diff(g.models.height) <= 1,
            "50/50: {g:?}",
            g = (g.machines, g.models)
        );
        assert_eq!(g.machines.x, g.models.x);
        assert_eq!(g.workloads.height, rest_h, "full height");
        assert!(g.workloads.height > g.machines.height && g.workloads.height > g.models.height);
        assert_eq!(g.workloads.right(), body.right());
        assert!(
            g.unit.height <= 9,
            "the heading stays compact: {}",
            g.unit.height
        );
    }

    #[test]
    fn a_drag_of_a_border_resizes_live_clamps_and_keeps_the_ratio() {
        let (mut b, mut u) = (board(), ui(ViewTab::Machines));
        let head = head_of(&offline());
        let g = page(&b);
        // The border between machines and models.
        let y = g.models.y;
        assert!(press(click(10, y), AREA, &mut u, &mut b, &head, 0).is_none());
        press(
            mouse(MouseEventKind::Drag(MouseButton::Left), 10, y + 4),
            AREA,
            &mut u,
            &mut b,
            &head,
            0,
        );
        let g2 = page(&b);
        assert!(
            g2.machines.height > g.machines.height,
            "the next render reflects it"
        );
        assert!(b.layout().rows > 50 && b.layout().cols == 50);
        let released = press(
            mouse(MouseEventKind::Up(MouseButton::Left), 10, y + 4),
            AREA,
            &mut u,
            &mut b,
            &head,
            0,
        );
        assert!(matches!(released, Some(Intent::Keep)), "{released:?}");
        // The border between the left column and the workloads, dragged to the far edge, stops at the minimum.
        let x = g2.workloads.x;
        press(click(x, g2.workloads.y + 3), AREA, &mut u, &mut b, &head, 0);
        press(
            mouse(MouseEventKind::Drag(MouseButton::Left), 119, 12),
            AREA,
            &mut u,
            &mut b,
            &head,
            0,
        );
        let g3 = page(&b);
        assert!(
            g3.workloads.width >= 24 && g3.machines.width >= 24,
            "no pane vanishes"
        );
        press(
            mouse(MouseEventKind::Drag(MouseButton::Left), 0, 12),
            AREA,
            &mut u,
            &mut b,
            &head,
            0,
        );
        let g4 = page(&b);
        assert!(g4.workloads.width >= 24 && g4.machines.width >= 24);
        // Keys do the same; = restores the default.
        b.set_layout(ConsoleLayout::default());
        b.resize(1, 0);
        assert_eq!(b.layout().cols, 55);
        b.pane = Pane::Models;
        b.resize(0, 1);
        assert_eq!(b.layout().rows, 45, "taller models take from the machines");
        b.set_layout(ConsoleLayout::default());
        assert_eq!(b.layout(), ConsoleLayout { cols: 50, rows: 50 });
    }

    #[test]
    fn the_layout_is_kept_as_ratios_and_a_corrupt_file_falls_back() {
        let dir = std::env::temp_dir().join(format!("hanzo-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        let _ = std::fs::remove_file(&file);
        assert_eq!(
            kept_layout(Some(file.clone())),
            ConsoleLayout::default(),
            "missing: the default"
        );
        keep_layout(Some(file.clone()), ConsoleLayout { cols: 35, rows: 60 });
        assert_eq!(
            kept_layout(Some(file.clone())),
            ConsoleLayout { cols: 35, rows: 60 }
        );
        let kept = std::fs::read_to_string(&file).unwrap();
        assert!(
            kept.contains("cols = 35") && kept.contains("rows = 60"),
            "{kept}"
        );
        std::fs::write(&file, "layout = [[[ not toml").unwrap();
        assert_eq!(
            kept_layout(Some(file.clone())),
            ConsoleLayout::default(),
            "corrupt: the default"
        );
        keep_layout(Some(file.clone()), ConsoleLayout { cols: 20, rows: 20 });
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "layout = [[[ not toml",
            "a config it cannot read is left alone"
        );
        std::fs::write(&file, "[layout]\ncols = 900\nrows = 1\n").unwrap();
        assert_eq!(
            kept_layout(Some(file)),
            ConsoleLayout { cols: 85, rows: 15 },
            "out of range: clamped"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_narrow_terminal_shows_one_list_at_a_time_under_a_strip() {
        let area = Rect::new(0, 0, 80, 24);
        let mut b = board();
        let body = frame(area)[1];
        let g = compute::page(body, &b, &b.units());
        let strip = g.strip.expect("the strip");
        assert!(g.machines.area() > 0 && g.models.area() == 0 && g.workloads.area() == 0);
        let (mut u, head) = (ui(ViewTab::Machines), head_of(&offline()));
        // Click the models label: that list takes the whole body.
        let models = compute::strip_cells(strip)[1].1;
        press(
            click(models.x + 2, models.y),
            area,
            &mut u,
            &mut b,
            &head,
            0,
        );
        assert_eq!(b.pane, Pane::Models);
        let g = compute::page(body, &b, &b.units());
        assert!(g.models.area() > 0 && g.machines.area() == 0);
        assert_eq!(g.models.width, 80);
    }

    #[test]
    fn no_panel_begins_with_a_blank_row_at_any_size() {
        for (w, h) in [(120, 30), (120, 40), (80, 24)] {
            let area = Rect::new(0, 0, w, h);
            let b = board();
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let kube = offline();
            let head = head_of(&kube);
            let models = b.machine().map(|u| b.shown_models(&u)).unwrap_or_default();
            let machine = b.machine();
            let mut u = ui(ViewTab::Machines);
            term.draw(|f| {
                draw(
                    f,
                    &mut u,
                    &View {
                        kind: ResourceKind::Pods,
                        ns: Some("hanzo"),
                        head: &head,
                        kube: &kube,
                        board: &b,
                        rows: &[],
                        svc: &[],
                        models: &models,
                        census: &census(),
                        machine: machine.as_ref(),
                    },
                )
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            let g = compute::page(frame(area)[1], &b, &b.units());
            for (name, r) in [
                ("unit", g.unit),
                ("machines", g.machines),
                ("models", g.models),
                ("workloads", g.workloads),
            ] {
                if r.area() == 0 {
                    continue;
                }
                let first = panel_first_rows(&buf, r);
                assert!(
                    !first.trim().is_empty(),
                    "{w}x{h}: {name} begins blank:\n{}",
                    text(&buf)
                );
            }
        }
    }

    #[test]
    fn every_list_row_on_screen_answers_a_press() {
        let b = board();
        let (mut u, head) = (ui(ViewTab::Machines), head_of(&offline()));
        let buf = render(&mut u, &b, &offline(), &[]);
        let hits = targets(AREA, &u, &b, &head, 0);
        let covered = |label: &str, panel: Rect| {
            let y = (panel.y + 1..panel.bottom() - 1)
                .find(|&y| {
                    let row: String = (panel.x..panel.right())
                        .map(|x| buf[(x, y)].symbol())
                        .collect();
                    row.contains(label)
                })
                .unwrap_or_else(|| panic!("{label} is not drawn:\n{}", text(&buf)));
            assert!(
                hits.iter()
                    .any(|(r, t)| matches!(t, Target::Row(_, Some(_)))
                        && r.y == y
                        && r.intersects(Rect::new(panel.x + 3, y, 1, 1))),
                "{label} on row {y} answers no press"
            );
        };
        let g = page(&b);
        for label in ["isis", "dgx", "evo"] {
            covered(label, g.machines);
        }
        for label in ["zen-7", "kai-2", "zen-7-mini"] {
            covered(label, g.models);
        }
        for label in ["gateway-1", "sql-0"] {
            covered(label, g.workloads);
        }
        // Every tab label and header item is a target too.
        for tab in ViewTab::ALL {
            assert!(hits
                .iter()
                .any(|(_, t)| matches!(t, Target::Tab(x) if *x == tab)));
        }
        for of in [Of::Namespace, Of::Machine, Of::Account] {
            assert!(hits
                .iter()
                .any(|(_, t)| matches!(t, Target::Chip(x) if *x == of)));
        }
    }

    #[test]
    fn the_sign_in_item_is_clickable_and_each_cloud_state_has_its_own_words() {
        let head = head_of(&offline());
        let words = |b: &Board| text(&render(&mut ui(ViewTab::Machines), b, &offline(), &[]));
        let click_auth = |b: &mut Board| {
            let h = header(
                frame(AREA)[0],
                &head,
                Some("isis"),
                b.account.as_deref(),
                b.cloud(),
            );
            press(
                click(h.auth.x + 3, 0),
                AREA,
                &mut ui(ViewTab::Machines),
                b,
                &head,
                0,
            )
        };
        // The session has ended: the account is held, the cloud refuses it.
        let mut b = board();
        b.apply(Update::Fleet(Err(
            "session has ended (400 Bad Request): invalid_grant".into(),
        )));
        assert!(words(&b).contains("signed out — sign in"));
        assert!(matches!(click_auth(&mut b), Some(Intent::SignIn)));
        // No account held at all.
        b.accounts.clear();
        b.account = None;
        assert!(words(&b).contains("signed out — sign in"));
        assert!(matches!(click_auth(&mut b), Some(Intent::SignIn)));
        // The cloud simply does not answer: said, but there is nothing to sign in to.
        let mut b = board();
        b.apply(Update::Fleet(Err("connection refused".into())));
        let t = words(&b);
        assert!(t.contains("cloud not reachable"), "{t}");
        assert!(click_auth(&mut b).is_none());
        for b in [board(), b] {
            let t = words(&b);
            assert!(
                !t.contains("fleet unavailable") && !t.contains("auth:"),
                "{t}"
            );
        }
    }

    #[test]
    fn a_click_on_the_gpu_line_opens_and_closes_the_list_of_gpus() {
        let mut m = machine();
        m.spec.gpus.push(m.spec.gpus[0].clone());
        let mut b = board();
        b.apply(Update::Local(Box::new(m)));
        let (mut u, head) = (ui(ViewTab::Machines), head_of(&offline()));
        let line = b
            .gpus_hit(frame(AREA)[1])
            .expect("a machine with two GPUs has a GPU line");
        // The header's dropdown items carry a `▾` of their own: only the GPU line's caret counts.
        let caret = |u: &mut Ui, b: &Board| {
            text(&render(u, b, &offline(), &[]))
                .lines()
                .find(|l| l.contains("GPU") && l.contains("util"))
                .and_then(|l| l.chars().find(|c| matches!(c, '▸' | '▾')))
        };
        assert_eq!(caret(&mut u, &b), Some('▸'));
        press(click(line.x + 2, line.y), AREA, &mut u, &mut b, &head, 0);
        assert!(b.gpus_open);
        assert_eq!(caret(&mut u, &b), Some('▾'));
        let t = text(&render(&mut u, &b, &offline(), &[]));
        assert_eq!(
            t.lines()
                .filter(|l| l.contains("M3 Max") && l.contains("util"))
                .count(),
            2,
            "{t}"
        );
        let line = b.gpus_hit(frame(AREA)[1]).unwrap();
        press(click(line.x + 2, line.y), AREA, &mut u, &mut b, &head, 0);
        assert!(!b.gpus_open);
        assert_eq!(caret(&mut u, &b), Some('▸'));
        // A machine with one GPU has no list to open.
        assert!(board().gpus_hit(frame(AREA)[1]).is_none());
    }

    #[test]
    fn snapshot_120x40() {
        let mut b = board();
        b.select(0);
        let p = pod("gateway-1", "dbc");
        let buf = render(&mut ui(ViewTab::Machines), &b, &offline(), &[&p]);
        let shot = lines(&buf)
            .iter()
            .map(|l| l.trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        println!("{shot}");
        assert_eq!(buf.area, AREA);
    }
}
