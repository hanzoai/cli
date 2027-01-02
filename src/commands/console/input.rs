//! What the keys do to the screen's state. A key is looked up in the one table
//! (`keys.rs`) in the scope of what has the keys now, and what it asks for is done
//! here when the screen's own state is enough (the cursor, the search, the sort,
//! the drawer, a dropdown, a dialog) and handed back as an `Intent` when it needs
//! the network, the clipboard or the rest of the console.

use super::app::{Act, Subject, ViewTab};
use super::drawer::Drawer;
use super::keys::{self, Clicks, Cmd, Resolved, Scope};
use super::lens::Lens;
use super::palette::{Entry, Palette};
use crate::commands::up::compute::{Board, Pane};
use crate::config::ConsoleLayout;
use crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::widgets::TableState;

#[derive(Debug, Clone)]
pub(super) enum InputMode {
    Normal,
    /// Typing into the focused list's search.
    Search,
    Palette(Palette),
    Help {
        scroll: u16,
    },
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

/// What a dropdown picks. Every header item, the facets and the actions menu are
/// the same list with a different `Of`.
#[derive(Debug, Clone)]
pub(super) enum Of {
    Account,
    Namespace,
    Machine,
    /// The actions of one thing: the thing goes with them, so the menu does what
    /// it was opened on however the lists have moved since.
    Action(Vec<Act>, Box<Subject>),
    /// Which facet to filter by: its items are the facets, then `clear all`.
    Facets(Vec<String>),
    /// The values of one facet: `any` first.
    Facet(super::lens::Facet, Vec<String>),
}

impl Of {
    /// Whether both are the same kind of dropdown.
    pub(super) fn is(&self, other: &Of) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    pub(super) fn title(&self) -> &'static str {
        match self {
            Of::Account => "accounts",
            Of::Namespace => "namespaces",
            Of::Machine => "machines",
            Of::Action(..) => "actions",
            Of::Facets(_) => "filter by",
            Of::Facet(f, _) => f.label(),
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

/// How far a page key moves a dropdown.
const PAGE: isize = 6;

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

    /// Moves the cursor, wrapping.
    pub(super) fn step(&mut self, by: isize) {
        let n = self.shown().len();
        if n > 0 {
            self.at = (self.at as isize + by).rem_euclid(n as isize) as usize;
        }
    }

    fn jump(&mut self, by: isize) {
        let n = self.shown().len();
        if n > 0 {
            self.at = (self.at as isize + by).clamp(0, n as isize - 1) as usize;
        }
    }

    fn choose(&self) -> PickKey {
        self.shown()
            .get(self.at)
            .map_or(PickKey::Stay, |&i| PickKey::Choose(i))
    }

    /// What a key means to a dropdown: while `/` is being typed the keys are the
    /// text field's, otherwise the dropdown's own.
    pub(super) fn input(&mut self, r: Resolved) -> PickKey {
        if let Some(t) = self.typing.as_mut() {
            if keys::edit(t, &r) {
                self.at = 0;
                return PickKey::Stay;
            }
            match r {
                Resolved::Cmd(Cmd::Cancel) => {
                    self.typing = None;
                    self.at = 0;
                }
                Resolved::Cmd(Cmd::Accept) => return self.choose(),
                Resolved::Cmd(Cmd::Down) => self.step(1),
                Resolved::Cmd(Cmd::Up) => self.step(-1),
                Resolved::Cmd(Cmd::HalfDown) => self.jump(PAGE),
                Resolved::Cmd(Cmd::HalfUp) => self.jump(-PAGE),
                _ => {}
            }
            return PickKey::Stay;
        }
        match r {
            Resolved::Cmd(Cmd::Back | Cmd::Quit) => return PickKey::Close,
            Resolved::Cmd(Cmd::Search) => self.typing = Some(String::new()),
            Resolved::Cmd(Cmd::Down) => self.step(1),
            Resolved::Cmd(Cmd::Up) => self.step(-1),
            Resolved::Cmd(Cmd::Top) => self.at = 0,
            Resolved::Cmd(Cmd::Bottom) => self.at = self.shown().len().saturating_sub(1),
            Resolved::Cmd(Cmd::HalfDown) => self.jump(PAGE),
            Resolved::Cmd(Cmd::HalfUp) => self.jump(-PAGE),
            Resolved::Cmd(Cmd::Accept) => return self.choose(),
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
    /// A read is under way.
    pub loading: bool,
}

/// The dropdown a header item or the actions menu opens.
pub(super) fn pick_for(
    of: Of,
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
                .then(|| "not signed in — `hanzo login`".to_string()),
            anchor,
        ),
        Of::Namespace => {
            let mut items = vec!["all".to_string()];
            items.extend(names.list.iter().cloned());
            if let Some(cur) = ns.filter(|c| !items.iter().any(|i| i == c)) {
                items.push(cur.to_string());
            }
            let at = ns
                .and_then(|n| items.iter().position(|i| i == n))
                .or(Some(0));
            let note = if names.loading {
                Some("reading…".to_string())
            } else if names.fresh {
                None
            } else if names.list.is_empty() {
                Some("unreachable".to_string())
            } else {
                Some("unreachable — the last known list".to_string())
            };
            Pick::new(of, items, at, note, anchor)
        }
        Of::Machine => Pick::new(
            of,
            board.units().into_iter().map(|u| u.label).collect(),
            Some(board.selected),
            None,
            anchor,
        ),
        Of::Action(ref acts, _) => {
            let items = acts
                .iter()
                .map(|a| match a.mutates() {
                    true => format!("{} (asks to confirm)", a.label()),
                    false => a.label().to_string(),
                })
                .collect();
            Pick::new(of, items, None, None, None)
        }
        Of::Facets(ref items) => Pick::new(of.clone(), items.clone(), None, None, None),
        Of::Facet(_, ref items) => Pick::new(of.clone(), items.clone(), None, None, None),
    }
}

/// What the person has on screen apart from the data: the view, the mode, the
/// cursor of a table view, the lens of each table view, the drawer, and what the
/// footer last drew where.
pub(super) struct Ui {
    pub tab: ViewTab,
    pub mode: InputMode,
    pub table: TableState,
    /// How each table view is narrowed, by `ViewTab`. The lists of the machines
    /// page and the models view are narrowed by the board's own.
    pub lens: [Lens; ViewTab::ALL.len()],
    pub status: String,
    /// The detail drawer; it follows the row under the cursor.
    pub drawer: Option<Drawer>,
    /// The first key of a chord.
    pub pending: Option<char>,
    pub clicks: Clicks,
    /// The footer's hints as last drawn, for the pointer.
    pub hints: Vec<(Rect, Cmd)>,
    /// Something is being read; the footer spins.
    pub busy: bool,
    pub spin: usize,
    /// Whether the question of a dialog was drawn whole: `y` is not taken until it
    /// was, so nothing is confirmed that could not be read.
    pub asked: bool,
    /// The row the cursor is on, by what it is and not by its place: the lists
    /// move under the cursor when the cluster is read again, and it moves with
    /// its row. A key or a click starts over from where the cursor is put.
    pub follow: Option<(ViewTab, String)>,
}

impl Ui {
    pub(super) fn new(tab: ViewTab, status: String) -> Ui {
        Ui {
            tab,
            mode: InputMode::Normal,
            table: TableState::default(),
            lens: Default::default(),
            status,
            drawer: None,
            pending: None,
            clicks: Clicks::default(),
            hints: Vec::new(),
            busy: false,
            spin: 0,
            asked: false,
            follow: None,
        }
    }
}

/// What a key or a click asks the loop to do, which the screen's own state cannot
/// do by itself.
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
    /// An act on a thing already chosen: from a menu opened on it.
    Do(Act, Box<Subject>),
    Confirmed(Act, Box<Subject>),
    /// Sign in again: the same device login as `hanzo login`.
    SignIn,
    /// A drag let go of a border: keep the split.
    Keep,
    /// A press on a hint of the footer: do what its key does.
    Cmd(Cmd),
    /// The facet menu of the focused list.
    Facets,
    Palette,
    /// The palette's choice.
    Pal(Box<Entry>),
    AllNamespaces,
    Quit,
}

/// What has the keys now.
pub(super) fn scope_of(ui: &Ui) -> Scope {
    match &ui.mode {
        InputMode::Normal if ui.drawer.as_ref().is_some_and(|d| d.focused) => Scope::Drawer,
        InputMode::Normal => Scope::List,
        InputMode::Search | InputMode::Palette(_) => Scope::Type,
        InputMode::Help { .. } => Scope::Help,
        InputMode::Modal { .. } => Scope::Modal,
        InputMode::Confirm { .. } => Scope::Confirm,
        InputMode::Pick(p) if p.typing.is_some() => Scope::Type,
        InputMode::Pick(_) => Scope::Pick,
    }
}

/// How the list that has the keys is narrowed.
pub(super) fn lens_ref<'a>(ui: &'a Ui, board: &'a Board) -> &'a Lens {
    match ui.tab {
        ViewTab::Machines => &board.lens[board.pane as usize],
        ViewTab::Models => &board.lens[Pane::Models as usize],
        t => &ui.lens[t as usize],
    }
}

pub(super) fn lens_mut<'a>(ui: &'a mut Ui, board: &'a mut Board) -> &'a mut Lens {
    match ui.tab {
        ViewTab::Machines => &mut board.lens[board.pane as usize],
        ViewTab::Models => &mut board.lens[Pane::Models as usize],
        t => &mut ui.lens[t as usize],
    }
}

/// Where a motion takes a cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Go {
    /// Rows down (negative: up), stopping at an end.
    By(isize),
    /// Rows down (negative: up), wrapping round.
    Wrap(isize),
    Top,
    Bottom,
}

/// Moves the cursor of the list that has the keys.
pub(super) fn nav(ui: &mut Ui, board: &mut Board, len: usize, go: Go) {
    if ui.tab == ViewTab::Machines {
        match go {
            Go::By(n) => board.walk(n, false),
            Go::Wrap(n) => board.walk(n, true),
            Go::Top => board.first(),
            Go::Bottom => board.last(),
        }
        return;
    }
    if len == 0 {
        return;
    }
    let at = ui.table.selected().unwrap_or(0) as isize;
    let last = len as isize - 1;
    let to = match go {
        Go::By(n) => (at + n).clamp(0, last),
        Go::Wrap(n) => (at + n).rem_euclid(len as isize),
        Go::Top => 0,
        Go::Bottom => last,
    };
    ui.table.select(Some(to as usize));
}

/// The first row of the list that has the keys.
fn top(ui: &mut Ui, board: &mut Board) {
    nav(ui, board, 1, Go::Top);
}

fn motion(cmd: Cmd, half: isize) -> Option<Go> {
    Some(match cmd {
        Cmd::Down => Go::By(1),
        Cmd::Up => Go::By(-1),
        Cmd::Top => Go::Top,
        Cmd::Bottom => Go::Bottom,
        Cmd::HalfDown => Go::By(half),
        Cmd::HalfUp => Go::By(-half),
        Cmd::Next => Go::Wrap(1),
        Cmd::Prev => Go::Wrap(-1),
        _ => return None,
    })
}

/// A scroll position moved by a motion; the drawing keeps it inside the text.
pub(super) fn scrolled(at: u16, go: Go) -> u16 {
    match go {
        Go::By(n) | Go::Wrap(n) => (at as isize + n).clamp(0, u16::MAX as isize) as u16,
        Go::Top => 0,
        Go::Bottom => u16::MAX,
    }
}

/// Closes what is open, or clears what narrows the list. Whether it did either.
fn back(ui: &mut Ui, board: &mut Board) -> bool {
    if ui.drawer.take().is_some() {
        return true;
    }
    let lens = lens_mut(ui, board);
    let said = if !lens.query.trim().is_empty() {
        lens.query.clear();
        "search cleared"
    } else if lens.facets.iter().any(Option::is_some) {
        lens.facets = Default::default();
        "filters cleared"
    } else {
        return false;
    };
    ui.status = said.to_string();
    true
}

fn open_drawer(ui: &mut Ui) {
    match ui.drawer.as_mut() {
        Some(d) => d.focused = true,
        None => {
            ui.drawer = Some(Drawer {
                focused: true,
                ..Drawer::default()
            })
        }
    }
}

/// A key, in the scope of what has the keys. `len` is the rows of the table in
/// front and `half` how far a half page moves.
pub(super) fn key(
    ev: KeyEvent,
    ui: &mut Ui,
    board: &mut Board,
    len: usize,
    half: isize,
) -> Option<Intent> {
    let got = keys::lookup(scope_of(ui), &mut ui.pending, ev);
    apply(got, ui, board, len, half)
}

/// What a resolved key does in the mode the screen is in.
pub(super) fn apply(
    got: Resolved,
    ui: &mut Ui,
    board: &mut Board,
    len: usize,
    half: isize,
) -> Option<Intent> {
    if matches!(got, Resolved::Pending | Resolved::Miss) {
        return None;
    }
    match std::mem::replace(&mut ui.mode, InputMode::Normal) {
        InputMode::Normal => match got {
            Resolved::Cmd(cmd) => normal(cmd, ui, board, len, half),
            _ => None,
        },
        InputMode::Search => {
            ui.mode = InputMode::Search;
            search(got, ui, board, len, half)
        }
        InputMode::Palette(mut p) => match got {
            Resolved::Cmd(Cmd::Accept) => match p.chosen().cloned() {
                Some(e) => Some(Intent::Pal(Box::new(e))),
                None => {
                    ui.mode = InputMode::Palette(p);
                    None
                }
            },
            Resolved::Cmd(Cmd::Cancel) => None,
            Resolved::Cmd(Cmd::Down) => stay(ui, p, 1),
            Resolved::Cmd(Cmd::Up) => stay(ui, p, -1),
            Resolved::Cmd(Cmd::HalfDown) => stay(ui, p, half),
            Resolved::Cmd(Cmd::HalfUp) => stay(ui, p, -half),
            other => {
                p.edit(&other);
                ui.mode = InputMode::Palette(p);
                None
            }
        },
        InputMode::Help { scroll } => {
            if let Resolved::Cmd(c) = got {
                if let Some(go) = motion(c, half) {
                    ui.mode = InputMode::Help {
                        scroll: scrolled(scroll, go),
                    };
                }
            }
            None
        }
        InputMode::Modal {
            title,
            body,
            scroll,
        } => {
            if let Resolved::Cmd(c) = got {
                if let Some(go) = motion(c, half) {
                    ui.mode = InputMode::Modal {
                        title,
                        body,
                        scroll: scrolled(scroll, go),
                    };
                }
            }
            None
        }
        InputMode::Confirm { act, subject } => match got {
            Resolved::Cmd(Cmd::Yes) if !ui.asked => {
                ui.status =
                    "the question does not fit this terminal: make it larger, or n".to_string();
                ui.mode = InputMode::Confirm { act, subject };
                None
            }
            Resolved::Cmd(Cmd::Yes) => Some(Intent::Confirmed(act, subject)),
            Resolved::Cmd(Cmd::No) => {
                ui.status = format!("{} cancelled", act.label());
                None
            }
            _ => {
                ui.mode = InputMode::Confirm { act, subject };
                None
            }
        },
        InputMode::Pick(mut p) => match p.input(got) {
            PickKey::Stay => {
                ui.mode = InputMode::Pick(p);
                None
            }
            PickKey::Close => None,
            PickKey::Choose(i) => Some(Intent::Chosen(p.of.clone(), i, p.items[i].clone())),
        },
    }
}

/// The palette's cursor moved; it stays open.
fn stay(ui: &mut Ui, mut p: Palette, by: isize) -> Option<Intent> {
    p.step(by);
    ui.mode = InputMode::Palette(p);
    None
}

/// A key while the search is being typed.
fn search(
    got: Resolved,
    ui: &mut Ui,
    board: &mut Board,
    len: usize,
    half: isize,
) -> Option<Intent> {
    match got {
        Resolved::Cmd(Cmd::Accept) => ui.mode = InputMode::Normal,
        Resolved::Cmd(Cmd::Cancel) => {
            lens_mut(ui, board).query.clear();
            ui.mode = InputMode::Normal;
        }
        Resolved::Cmd(c @ (Cmd::Down | Cmd::Up | Cmd::HalfDown | Cmd::HalfUp)) => {
            if let Some(go) = motion(c, half) {
                nav(ui, board, len, go);
            }
        }
        other => {
            // The list follows what is typed: its best match is its first row.
            if keys::edit(&mut lens_mut(ui, board).query, &other) {
                top(ui, board);
            }
        }
    }
    None
}

/// A command while the list or the drawer has the keys.
fn normal(cmd: Cmd, ui: &mut Ui, board: &mut Board, len: usize, half: isize) -> Option<Intent> {
    let drawer = ui.drawer.as_ref().is_some_and(|d| d.focused);
    let machines = ui.tab == ViewTab::Machines;
    if let Some(go) = motion(cmd, half) {
        match ui.drawer.as_mut() {
            Some(d) if drawer => d.scroll = scrolled(d.scroll, go),
            _ => nav(ui, board, len, go),
        }
        return None;
    }
    match cmd {
        Cmd::Left => {
            if let (true, Some(d)) = (drawer, ui.drawer.as_mut()) {
                if d.full {
                    ui.drawer = None;
                } else {
                    d.focused = false;
                }
            } else if machines {
                if board.pane != Pane::Machines {
                    board.focus(-1);
                }
            } else {
                return Some(Intent::Tab(ui.tab.prev()));
            }
        }
        Cmd::Right => {
            if machines && !drawer && board.pane != Pane::Workloads {
                board.focus(1);
            } else {
                open_drawer(ui);
            }
        }
        Cmd::PaneNext | Cmd::PanePrev => {
            let by = if cmd == Cmd::PaneNext { 1 } else { -1 };
            if machines && !drawer {
                board.focus(by);
            } else if let Some(d) = ui.drawer.as_mut().filter(|d| !d.full) {
                d.focused = !d.focused;
            }
        }
        Cmd::Tab(n) => return ViewTab::from_digit(char::from(b'0' + n)).map(Intent::Tab),
        Cmd::TabNext => return Some(Intent::Tab(ui.tab.next())),
        Cmd::TabPrev => return Some(Intent::Tab(ui.tab.prev())),
        Cmd::Search => {
            if ui.tab == ViewTab::Usage {
                ui.status = "nothing to search in this view".to_string();
            } else {
                ui.mode = InputMode::Search;
            }
        }
        Cmd::Facets => return Some(Intent::Facets),
        Cmd::Sort => {
            let lens = lens_mut(ui, board);
            lens.sort = lens.sort.next();
            let said = format!("sort: {}", lens.sort.label());
            ui.status = said;
            // The cursor of a list that is not the machines goes by place, so it starts over.
            if !(machines && board.pane == Pane::Machines) {
                top(ui, board);
            }
        }
        Cmd::Done => {
            let lens = lens_mut(ui, board);
            lens.history = !lens.history;
            let said = if lens.history {
                "showing finished items"
            } else {
                "finished items leave after a minute"
            };
            ui.status = said.to_string();
        }
        Cmd::Palette => return Some(Intent::Palette),
        Cmd::Help => ui.mode = InputMode::Help { scroll: 0 },
        Cmd::Open => open_drawer(ui),
        Cmd::Menu => return Some(Intent::Menu),
        Cmd::Back => {
            back(ui, board);
        }
        Cmd::Quit => {
            if !back(ui, board) {
                return Some(Intent::Quit);
            }
        }
        Cmd::Namespace => return Some(Intent::Open(Of::Namespace)),
        Cmd::Machine => return Some(Intent::Open(Of::Machine)),
        Cmd::Account => return Some(Intent::Open(Of::Account)),
        Cmd::AllNamespaces => return Some(Intent::AllNamespaces),
        Cmd::Narrower if machines => board.resize(-1, 0),
        Cmd::Wider if machines => board.resize(1, 0),
        Cmd::Taller if machines => board.resize(0, 1),
        Cmd::Shorter if machines => board.resize(0, -1),
        Cmd::Reset if machines => {
            board.set_layout(ConsoleLayout::default());
            return Some(Intent::Keep);
        }
        Cmd::Act(act) => return Some(Intent::Run(act)),
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ch(c: char) -> KeyEvent {
        code(KeyCode::Char(c))
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// Types `keys` into a table view of `len` rows; what the last one asked of the loop.
    fn type_keys(ui: &mut Ui, board: &mut Board, len: usize, keys: &[KeyEvent]) -> Option<Intent> {
        let mut last = None;
        for k in keys {
            last = key(*k, ui, board, len, 5);
        }
        last
    }

    fn text(s: &str) -> Vec<KeyEvent> {
        s.chars().map(ch).collect()
    }

    fn table() -> (Ui, Board) {
        let mut ui = Ui::new(ViewTab::Services, String::new());
        ui.table.select(Some(0));
        (ui, Board::default())
    }

    #[test]
    fn j_and_k_stop_at_the_ends_and_n_wraps_round() {
        let (mut ui, mut b) = table();
        type_keys(&mut ui, &mut b, 5, &text("jjjjjjjjjj"));
        assert_eq!(ui.table.selected(), Some(4), "j stops at the last row");
        type_keys(&mut ui, &mut b, 5, &[ch('n')]);
        assert_eq!(ui.table.selected(), Some(0), "n wraps to the first");
        type_keys(&mut ui, &mut b, 5, &[ch('N')]);
        assert_eq!(ui.table.selected(), Some(4), "N wraps back");
        type_keys(&mut ui, &mut b, 5, &text("kkkkkkkk"));
        assert_eq!(ui.table.selected(), Some(0), "k stops at the first");
        type_keys(&mut ui, &mut b, 5, &[ch('G')]);
        assert_eq!(ui.table.selected(), Some(4));
        type_keys(&mut ui, &mut b, 5, &[ch('g'), ch('g')]);
        assert_eq!(ui.table.selected(), Some(0));
        type_keys(&mut ui, &mut b, 50, &[ctrl('d')]);
        assert_eq!(ui.table.selected(), Some(5), "half a page is `half` rows");
        type_keys(&mut ui, &mut b, 50, &[ctrl('u')]);
        assert_eq!(ui.table.selected(), Some(0));
        type_keys(
            &mut ui,
            &mut b,
            50,
            &[code(KeyCode::Down), code(KeyCode::Down), code(KeyCode::Up)],
        );
        assert_eq!(ui.table.selected(), Some(1));
        // An empty list has no cursor to move.
        let (mut ui, mut b) = table();
        ui.table.select(None);
        type_keys(&mut ui, &mut b, 0, &text("jjG"));
        assert_eq!(ui.table.selected(), None);
    }

    #[test]
    fn the_search_types_into_the_lens_keeps_on_enter_and_clears_on_escape() {
        let (mut ui, mut b) = table();
        ui.table.select(Some(3));
        type_keys(&mut ui, &mut b, 5, &[ch('/')]);
        assert!(matches!(ui.mode, InputMode::Search));
        // Letters that are commands elsewhere are text here.
        type_keys(&mut ui, &mut b, 5, &text("jgate"));
        assert_eq!(ui.lens[ViewTab::Services as usize].query, "jgate");
        assert_eq!(
            ui.table.selected(),
            Some(0),
            "the list follows the best match"
        );
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Backspace)]);
        type_keys(&mut ui, &mut b, 5, &[ctrl('w'), ch('g'), ch('w')]);
        assert_eq!(ui.lens[ViewTab::Services as usize].query, "gw");
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Down)]);
        assert_eq!(
            ui.table.selected(),
            Some(1),
            "arrows move among the results while typing"
        );
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Enter)]);
        assert!(matches!(ui.mode, InputMode::Normal));
        assert_eq!(
            ui.lens[ViewTab::Services as usize].query,
            "gw",
            "Enter keeps it"
        );
        // Esc in the list clears a kept search before anything else.
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Esc)]);
        assert_eq!(ui.lens[ViewTab::Services as usize].query, "");
        // Esc while typing clears and leaves.
        type_keys(&mut ui, &mut b, 5, &[ch('/'), ch('x'), code(KeyCode::Esc)]);
        assert!(matches!(ui.mode, InputMode::Normal));
        assert_eq!(ui.lens[ViewTab::Services as usize].query, "");
        // The other views keep their own search.
        assert!(ui.lens[ViewTab::Events as usize].query.is_empty());
    }

    #[test]
    fn the_machines_page_searches_the_focused_pane_only() {
        let mut ui = Ui::new(ViewTab::Machines, String::new());
        let mut b = Board::default();
        b.focus(1);
        type_keys(&mut ui, &mut b, 0, &[ch('/'), ch('z'), ch('e'), ch('n')]);
        assert_eq!(b.lens[Pane::Models as usize].query, "zen");
        assert!(b.lens[Pane::Machines as usize].query.is_empty());
        assert!(b.lens[Pane::Workloads as usize].query.is_empty());
    }

    #[test]
    fn sort_cycles_and_the_done_toggle_flips() {
        let (mut ui, mut b) = table();
        ui.table.select(Some(2));
        let lens = |ui: &Ui| ui.lens[ViewTab::Services as usize].clone();
        type_keys(&mut ui, &mut b, 5, &[ch('s')]);
        assert_eq!(lens(&ui).sort, super::super::lens::Sort::Name);
        assert_eq!(
            ui.table.selected(),
            Some(0),
            "a new order starts from the top"
        );
        type_keys(&mut ui, &mut b, 5, &[ch('s'), ch('s')]);
        assert_eq!(lens(&ui).sort, super::super::lens::Sort::Natural);
        assert!(!lens(&ui).history);
        type_keys(&mut ui, &mut b, 5, &[ch('t')]);
        assert!(lens(&ui).history);
        type_keys(&mut ui, &mut b, 5, &[ch('t')]);
        assert!(!lens(&ui).history);
    }

    #[test]
    fn enter_opens_the_drawer_which_takes_the_scroll_keys_until_it_is_left() {
        let (mut ui, mut b) = table();
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Enter)]);
        let d = ui.drawer.as_ref().expect("the drawer opens");
        assert!(d.focused);
        type_keys(&mut ui, &mut b, 5, &text("jjj"));
        assert_eq!(
            ui.drawer.as_ref().unwrap().scroll,
            3,
            "j scrolls the drawer"
        );
        assert_eq!(ui.table.selected(), Some(0), "and not the list");
        type_keys(&mut ui, &mut b, 5, &[ch('h')]);
        assert!(
            !ui.drawer.as_ref().unwrap().focused,
            "h gives the keys back"
        );
        type_keys(&mut ui, &mut b, 5, &[ch('j')]);
        assert_eq!(ui.table.selected(), Some(1), "the drawer follows the list");
        type_keys(&mut ui, &mut b, 5, &[ch('l')]);
        assert!(ui.drawer.as_ref().unwrap().focused, "l goes into it");
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Esc)]);
        assert!(ui.drawer.is_none(), "Esc closes it");
        // q closes the drawer first; the next one leaves.
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Enter)]);
        assert!(type_keys(&mut ui, &mut b, 5, &[ch('q')]).is_none());
        assert!(ui.drawer.is_none());
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('q')]),
            Some(Intent::Quit)
        ));
    }

    #[test]
    fn q_clears_a_search_before_it_leaves() {
        let (mut ui, mut b) = table();
        type_keys(
            &mut ui,
            &mut b,
            5,
            &[ch('/'), ch('a'), code(KeyCode::Enter)],
        );
        assert!(type_keys(&mut ui, &mut b, 5, &[ch('q')]).is_none());
        assert!(ui.lens[ViewTab::Services as usize].query.is_empty());
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('q')]),
            Some(Intent::Quit)
        ));
    }

    #[test]
    fn views_have_their_digits_and_brackets_and_chords_open_the_header_menus() {
        let (mut ui, mut b) = table();
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('3')]),
            Some(Intent::Tab(ViewTab::Models))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('9')]),
            Some(Intent::Tab(ViewTab::Agents))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('0')]),
            Some(Intent::Tab(ViewTab::Factory))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch(']')]),
            Some(Intent::Tab(ViewTab::Network))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('[')]),
            Some(Intent::Tab(ViewTab::Models))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('g'), ch('n')]),
            Some(Intent::Open(Of::Namespace))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('g'), ch('m')]),
            Some(Intent::Open(Of::Machine))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('g'), ch('u')]),
            Some(Intent::Open(Of::Account))
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('g'), ch('a')]),
            Some(Intent::AllNamespaces)
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ctrl('k')]),
            Some(Intent::Palette)
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch(':')]),
            Some(Intent::Palette)
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('f')]),
            Some(Intent::Facets)
        ));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('a')]),
            Some(Intent::Menu)
        ));
        // In a view of one pane the arrows go to the neighbouring view, until the drawer is open.
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Left)]),
            Some(Intent::Tab(ViewTab::Models))
        ));
    }

    #[test]
    fn row_actions_are_single_keys_and_ask_the_loop() {
        let (mut ui, mut b) = table();
        for (k, act) in [
            ('L', Act::Logs),
            ('d', Act::Describe),
            ('Y', Act::Yaml),
            ('r', Act::Restart),
            ('x', Act::Delete),
            ('y', Act::CopyId),
            ('o', Act::Browse),
            ('S', Act::Shell),
        ] {
            let got = type_keys(&mut ui, &mut b, 5, &[ch(k)]);
            assert!(
                matches!(got, Some(Intent::Run(a)) if a == act),
                "{k}: {got:?}"
            );
        }
        let got = type_keys(&mut ui, &mut b, 5, &[ctrl('g')]);
        assert!(matches!(got, Some(Intent::Run(Act::Gpu))));
    }

    #[test]
    fn help_scrolls_and_closes_and_nothing_leaks_through_it() {
        let (mut ui, mut b) = table();
        type_keys(&mut ui, &mut b, 5, &[ch('?')]);
        assert!(matches!(ui.mode, InputMode::Help { scroll: 0 }));
        type_keys(&mut ui, &mut b, 5, &[ch('j'), ch('j'), ch('x'), ch('/')]);
        assert!(matches!(ui.mode, InputMode::Help { scroll: 2 }));
        assert!(ui.lens[ViewTab::Services as usize].query.is_empty());
        type_keys(&mut ui, &mut b, 5, &[ch('G')]);
        assert!(matches!(ui.mode, InputMode::Help { scroll: u16::MAX }));
        type_keys(&mut ui, &mut b, 5, &[ch('?')]);
        assert!(matches!(ui.mode, InputMode::Normal));
        type_keys(&mut ui, &mut b, 5, &[ch('?'), code(KeyCode::Esc)]);
        assert!(matches!(ui.mode, InputMode::Normal));
        type_keys(&mut ui, &mut b, 5, &[ch('?'), ch('q')]);
        assert!(
            matches!(ui.mode, InputMode::Normal),
            "q closes it and does not leave"
        );
    }

    #[test]
    fn a_confirm_answers_yes_or_no_and_ignores_the_rest() {
        let (mut ui, mut b) = table();
        let ask = |ui: &mut Ui| {
            ui.mode = InputMode::Confirm {
                act: Act::Delete,
                subject: Box::new(Subject::Machine(Default::default())),
            }
        };
        ask(&mut ui);
        ui.asked = true;
        assert!(type_keys(&mut ui, &mut b, 5, &[ch('j'), ch('x')]).is_none());
        assert!(matches!(ui.mode, InputMode::Confirm { .. }));
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('y')]),
            Some(Intent::Confirmed(Act::Delete, _))
        ));
        ask(&mut ui);
        assert!(type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Esc)]).is_none());
        assert!(matches!(ui.mode, InputMode::Normal));
        assert_eq!(ui.status, "delete cancelled");
    }

    #[test]
    fn a_yes_is_not_taken_for_a_question_that_was_not_shown_whole() {
        let (mut ui, mut b) = table();
        ui.mode = InputMode::Confirm {
            act: Act::Delete,
            subject: Box::new(Subject::Machine(Default::default())),
        };
        ui.asked = false;
        assert!(type_keys(&mut ui, &mut b, 5, &[ch('y')]).is_none());
        assert!(
            matches!(ui.mode, InputMode::Confirm { .. }),
            "it is still asking"
        );
        assert!(ui.status.contains("does not fit"), "{}", ui.status);
        assert!(type_keys(&mut ui, &mut b, 5, &[ch('n')]).is_none());
        assert!(matches!(ui.mode, InputMode::Normal), "no is always taken");
        ui.mode = InputMode::Confirm {
            act: Act::Delete,
            subject: Box::new(Subject::Machine(Default::default())),
        };
        ui.asked = true;
        assert!(matches!(
            type_keys(&mut ui, &mut b, 5, &[ch('y')]),
            Some(Intent::Confirmed(Act::Delete, _))
        ));
    }

    #[test]
    fn a_dropdown_moves_filters_and_chooses_through_the_same_keys() {
        let (mut ui, mut b) = table();
        let items: Vec<String> = ["all", "prod", "lab"].map(String::from).to_vec();
        ui.mode = InputMode::Pick(Pick::new(Of::Namespace, items, Some(0), None, None));
        type_keys(&mut ui, &mut b, 5, &[ch('j'), ch('j'), ch('k')]);
        let InputMode::Pick(p) = &ui.mode else {
            panic!()
        };
        assert_eq!(p.at, 1);
        type_keys(&mut ui, &mut b, 5, &[ch('/'), ch('l'), ch('a')]);
        let InputMode::Pick(p) = &ui.mode else {
            panic!()
        };
        assert_eq!(
            p.shown(),
            vec![2],
            "typing narrows, letters are not commands"
        );
        let got = type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Enter)]);
        assert!(
            matches!(got, Some(Intent::Chosen(Of::Namespace, 2, ref t)) if t == "lab"),
            "{got:?}"
        );
        assert!(matches!(ui.mode, InputMode::Normal));
        ui.mode = InputMode::Pick(Pick::new(Of::Machine, vec!["a".into()], None, None, None));
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Esc)]);
        assert!(matches!(ui.mode, InputMode::Normal));
    }

    #[test]
    fn the_palette_types_moves_runs_and_cancels() {
        let (mut ui, mut b) = table();
        let entry = |text: &str, cmd: Cmd| Entry {
            text: text.into(),
            also: String::new(),
            hint: String::new(),
            what: super::super::palette::Pal::Cmd(cmd),
        };
        let open = |ui: &mut Ui| {
            ui.mode = InputMode::Palette(Palette::new(
                vec![entry("cycle the sort", Cmd::Sort), entry("quit", Cmd::Quit)],
                Vec::new(),
            ))
        };
        open(&mut ui);
        type_keys(&mut ui, &mut b, 5, &text("qu"));
        let got = type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Enter)]);
        assert!(
            matches!(got, Some(Intent::Pal(ref e)) if e.text == "quit"),
            "{got:?}"
        );
        assert!(matches!(ui.mode, InputMode::Normal));
        open(&mut ui);
        type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Down)]);
        let InputMode::Palette(p) = &ui.mode else {
            panic!()
        };
        assert_eq!(p.at, 1);
        let got = type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Esc)]);
        assert!(got.is_none() && matches!(ui.mode, InputMode::Normal));
        // Nothing found: Enter runs nothing and the palette stays.
        open(&mut ui);
        type_keys(&mut ui, &mut b, 5, &text("zzzz"));
        assert!(type_keys(&mut ui, &mut b, 5, &[code(KeyCode::Enter)]).is_none());
        assert!(
            matches!(ui.mode, InputMode::Palette(_)),
            "it stays for another try"
        );
    }

    #[test]
    fn the_machines_page_moves_between_panes_and_the_last_pane_opens_the_drawer() {
        let mut ui = Ui::new(ViewTab::Machines, String::new());
        let mut b = Board::default();
        assert_eq!(b.pane, Pane::Machines);
        type_keys(&mut ui, &mut b, 0, &[ch('h')]);
        assert_eq!(b.pane, Pane::Machines, "nothing to the left of the first");
        type_keys(&mut ui, &mut b, 0, &[ch('l')]);
        assert_eq!(b.pane, Pane::Models);
        type_keys(&mut ui, &mut b, 0, &[code(KeyCode::Tab)]);
        assert_eq!(b.pane, Pane::Workloads);
        assert!(ui.drawer.is_none());
        type_keys(&mut ui, &mut b, 0, &[ch('l')]);
        assert!(
            ui.drawer.as_ref().is_some_and(|d| d.focused),
            "l on the last pane goes into the detail"
        );
        type_keys(&mut ui, &mut b, 0, &[ch('h')]);
        assert!(ui.drawer.as_ref().is_some_and(|d| !d.focused));
        type_keys(&mut ui, &mut b, 0, &[ch('l')]);
        assert!(ui.drawer.as_ref().is_some_and(|d| d.focused));
        type_keys(&mut ui, &mut b, 0, &[code(KeyCode::BackTab)]);
        assert!(
            ui.drawer.as_ref().is_some_and(|d| !d.focused),
            "Shift-Tab leaves the detail"
        );
        type_keys(
            &mut ui,
            &mut b,
            0,
            &[code(KeyCode::Esc), code(KeyCode::BackTab)],
        );
        assert!(ui.drawer.is_none());
        assert_eq!(
            b.pane,
            Pane::Models,
            "and with the detail shut it moves to the pane before"
        );
    }

    #[test]
    fn the_layout_keys_work_on_the_machines_page_only() {
        let mut ui = Ui::new(ViewTab::Machines, String::new());
        let mut b = Board::default();
        type_keys(&mut ui, &mut b, 0, &[ch('>')]);
        assert_eq!(b.layout().cols, 55);
        assert!(matches!(
            type_keys(&mut ui, &mut b, 0, &[ch('=')]),
            Some(Intent::Keep)
        ));
        assert_eq!(b.layout(), ConsoleLayout::default());
        let (mut ui, mut b) = table();
        type_keys(&mut ui, &mut b, 5, &[ch('>')]);
        assert_eq!(b.layout(), ConsoleLayout::default());
    }

    #[test]
    fn keys_that_mean_nothing_do_nothing() {
        let (mut ui, mut b) = table();
        assert!(type_keys(&mut ui, &mut b, 5, &[ch('z'), ch('g'), ch('z'), ctrl('x')]).is_none());
        assert!(matches!(ui.mode, InputMode::Normal));
        assert_eq!(ui.table.selected(), Some(0));
        let release = KeyEvent {
            kind: crossterm::event::KeyEventKind::Release,
            ..ch('j')
        };
        assert!(key(release, &mut ui, &mut b, 5, 5).is_none());
        assert_eq!(ui.table.selected(), Some(0), "a key release is not a press");
    }
}
