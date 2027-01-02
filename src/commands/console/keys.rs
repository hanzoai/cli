//! The keys of the console. One table says what every key does in every mode; the
//! key handler, the help overlay, the footer's hints and the palette's commands
//! all read it, so none of them can disagree with another or with the keys.
//!
//! A key is looked up in the scope of what has the keys now (the list, the
//! drawer, a text field, a dropdown, a yes-or-no, a scrolling text). `g` starts a
//! chord: `gg` is the top, `gn` the namespace menu; any other second key drops it.

use super::app::Act;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::{Duration, Instant};

/// What has the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// A list, on the machines page or in a table view.
    List,
    /// The detail drawer, scrolling.
    Drawer,
    /// A text field: the search, the palette, a dropdown's filter.
    Type,
    /// A dropdown.
    Pick,
    Confirm,
    /// A scrolling text: a describe, logs, a report.
    Modal,
    Help,
}

/// What a key asks for. The loop in `app.rs` does it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Down,
    Up,
    Top,
    Bottom,
    HalfDown,
    HalfUp,
    /// The next or previous row of a searched list, wrapping.
    Next,
    Prev,
    Left,
    Right,
    PaneNext,
    PanePrev,
    /// A view by its number, from 1.
    Tab(u8),
    TabNext,
    TabPrev,
    Search,
    Facets,
    Sort,
    Done,
    Palette,
    Help,
    Open,
    Menu,
    /// Close what is open, or clear the search.
    Back,
    /// Close what is open, clear the search, and at the end leave.
    Quit,
    Namespace,
    Machine,
    Account,
    AllNamespaces,
    Narrower,
    Wider,
    Taller,
    Shorter,
    Reset,
    Act(Act),
    Accept,
    Cancel,
    Erase,
    EraseWord,
    EraseAll,
    Yes,
    No,
    /// A mouse gesture, listed in the help and never sent by a key.
    Pointer,
}

/// One row of the table.
pub struct Bind {
    pub scopes: &'static [Scope],
    /// How the keys are written: `j`, `Down`, `ctrl-d`, `Shift-Tab`, `gg`.
    pub keys: &'static [&'static str],
    pub cmd: Cmd,
    pub group: &'static str,
    pub help: &'static str,
    /// What the footer prints for the key when it is not the first of `keys`.
    pub show: &'static str,
    /// The footer's word for it; empty keeps it off the footer.
    pub hint: &'static str,
    /// The palette's line for it; empty keeps it out of the palette.
    pub palette: &'static str,
}

#[allow(clippy::too_many_arguments)]
const fn bind(
    scopes: &'static [Scope],
    keys: &'static [&'static str],
    cmd: Cmd,
    group: &'static str,
    help: &'static str,
    show: &'static str,
    hint: &'static str,
    palette: &'static str,
) -> Bind {
    Bind {
        scopes,
        keys,
        cmd,
        group,
        help,
        show,
        hint,
        palette,
    }
}

use Scope::{Confirm, Drawer, Help, List, Modal, Pick, Type};

const MOVING: &[Scope] = &[List, Drawer, Pick, Modal, Help];
const ROWS: &[Scope] = &[List, Drawer];
const OVERLAYS: &[Scope] = &[List, Drawer, Pick, Modal, Help];

/// Every key of the console, in the order the help and the footer list them.
pub static BINDINGS: &[Bind] = &[
    // Move
    bind(
        MOVING,
        &["j", "Down"],
        Cmd::Down,
        "Move",
        "move down",
        "j/k",
        "move",
        "",
    ),
    bind(MOVING, &["k", "Up"], Cmd::Up, "Move", "move up", "", "", ""),
    bind(
        MOVING,
        &["gg", "Home"],
        Cmd::Top,
        "Move",
        "jump to the top",
        "",
        "",
        "",
    ),
    bind(
        MOVING,
        &["G", "End"],
        Cmd::Bottom,
        "Move",
        "jump to the bottom",
        "",
        "",
        "",
    ),
    bind(
        MOVING,
        &["ctrl-d", "PageDown"],
        Cmd::HalfDown,
        "Move",
        "half a page down",
        "",
        "",
        "",
    ),
    bind(
        MOVING,
        &["ctrl-u", "PageUp"],
        Cmd::HalfUp,
        "Move",
        "half a page up",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["n"],
        Cmd::Next,
        "Move",
        "next match, wrapping",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["N"],
        Cmd::Prev,
        "Move",
        "previous match, wrapping",
        "",
        "",
        "",
    ),
    // Panes and views
    bind(
        ROWS,
        &["h", "Left"],
        Cmd::Left,
        "Panes and views",
        "pane to the left, or back from the detail",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["l", "Right"],
        Cmd::Right,
        "Panes and views",
        "pane to the right, or into the detail",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["Tab"],
        Cmd::PaneNext,
        "Panes and views",
        "next pane",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["Shift-Tab"],
        Cmd::PanePrev,
        "Panes and views",
        "previous pane",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["1"],
        Cmd::Tab(1),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["2"],
        Cmd::Tab(2),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["3"],
        Cmd::Tab(3),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["4"],
        Cmd::Tab(4),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["5"],
        Cmd::Tab(5),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["6"],
        Cmd::Tab(6),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["7"],
        Cmd::Tab(7),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["8"],
        Cmd::Tab(8),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["9"],
        Cmd::Tab(9),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["0"],
        Cmd::Tab(0),
        "Panes and views",
        "jump to a view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["["],
        Cmd::TabPrev,
        "Panes and views",
        "previous view",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["]"],
        Cmd::TabNext,
        "Panes and views",
        "next view",
        "",
        "",
        "",
    ),
    // Search and filter
    bind(
        &[List],
        &["Enter"],
        Cmd::Open,
        "Search and filter",
        "open the detail drawer",
        "Enter",
        "open",
        "",
    ),
    bind(
        &[List],
        &["/"],
        Cmd::Search,
        "Search and filter",
        "search this list, fuzzy; Enter keeps it, Esc clears it",
        "",
        "search",
        "search this list",
    ),
    bind(
        &[List],
        &["f"],
        Cmd::Facets,
        "Search and filter",
        "filter by status, org, node or model",
        "",
        "facets",
        "filter by facet",
    ),
    bind(
        &[List],
        &["s"],
        Cmd::Sort,
        "Search and filter",
        "cycle the sort: natural, name, state",
        "",
        "sort",
        "cycle the sort",
    ),
    bind(
        &[List],
        &["t"],
        Cmd::Done,
        "Search and filter",
        "show or hide finished items",
        "",
        "done",
        "show or hide finished items",
    ),
    // Go
    bind(
        ROWS,
        &[":", "ctrl-k"],
        Cmd::Palette,
        "Go",
        "command palette over every action and resource",
        "",
        "palette",
        "",
    ),
    bind(
        ROWS,
        &["gn"],
        Cmd::Namespace,
        "Go",
        "namespace menu",
        "",
        "",
        "switch namespace",
    ),
    bind(
        ROWS,
        &["gm"],
        Cmd::Machine,
        "Go",
        "machine menu",
        "",
        "",
        "switch machine",
    ),
    bind(
        ROWS,
        &["gu"],
        Cmd::Account,
        "Go",
        "account menu",
        "",
        "",
        "switch account",
    ),
    bind(
        ROWS,
        &["ga"],
        Cmd::AllNamespaces,
        "Go",
        "all namespaces",
        "",
        "",
        "all namespaces",
    ),
    bind(
        ROWS,
        &["?"],
        Cmd::Help,
        "Go",
        "this help",
        "",
        "help",
        "show the keys",
    ),
    bind(
        OVERLAYS,
        &["Esc"],
        Cmd::Back,
        "Go",
        "close what is open, or clear the search",
        "",
        "back",
        "",
    ),
    bind(
        OVERLAYS,
        &["q"],
        Cmd::Quit,
        "Go",
        "close what is open, then leave",
        "",
        "quit",
        "quit",
    ),
    // Row actions: the footer lists only those the selected row has
    bind(
        ROWS,
        &["d"],
        Cmd::Act(Act::Describe),
        "Row actions",
        "describe",
        "",
        "describe",
        "",
    ),
    bind(
        ROWS,
        &["Y"],
        Cmd::Act(Act::Yaml),
        "Row actions",
        "yaml, secrets redacted",
        "",
        "yaml",
        "",
    ),
    bind(
        ROWS,
        &["L"],
        Cmd::Act(Act::Logs),
        "Row actions",
        "logs",
        "",
        "logs",
        "",
    ),
    bind(
        ROWS,
        &["P"],
        Cmd::Act(Act::PreviousLogs),
        "Row actions",
        "previous logs",
        "",
        "prev logs",
        "",
    ),
    bind(
        ROWS,
        &["S"],
        Cmd::Act(Act::Shell),
        "Row actions",
        "shell into the pod",
        "",
        "shell",
        "",
    ),
    bind(
        ROWS,
        &["F"],
        Cmd::Act(Act::Forward),
        "Row actions",
        "port-forward command",
        "",
        "",
        "",
    ),
    bind(
        ROWS,
        &["r"],
        Cmd::Act(Act::Restart),
        "Row actions",
        "restart; asks first",
        "",
        "restart",
        "",
    ),
    bind(
        ROWS,
        &["x"],
        Cmd::Act(Act::Delete),
        "Row actions",
        "delete, which stops a pod; asks first",
        "",
        "delete",
        "",
    ),
    bind(
        ROWS,
        &["c"],
        Cmd::Act(Act::Cancel),
        "Row actions",
        "cancel a GPU job or agent session; asks first",
        "",
        "cancel",
        "",
    ),
    bind(
        ROWS,
        &["ctrl-g"],
        Cmd::Act(Act::Gpu),
        "Row actions",
        "turn the machine's GPU on or off; asks first",
        "",
        "gpu",
        "",
    ),
    bind(
        ROWS,
        &["y"],
        Cmd::Act(Act::CopyId),
        "Row actions",
        "copy the id to the terminal's clipboard",
        "",
        "copy id",
        "",
    ),
    bind(
        ROWS,
        &["o"],
        Cmd::Act(Act::Browse),
        "Row actions",
        "open in the browser",
        "",
        "browser",
        "",
    ),
    bind(
        ROWS,
        &["a"],
        Cmd::Menu,
        "Row actions",
        "every action the row has, in a menu",
        "",
        "actions",
        "",
    ),
    // Layout of the machines page
    bind(
        &[List],
        &["<", "ctrl-Left"],
        Cmd::Narrower,
        "Layout",
        "narrow the focused list",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &[">", "ctrl-Right"],
        Cmd::Wider,
        "Layout",
        "widen the focused list",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["+", "ctrl-Up"],
        Cmd::Taller,
        "Layout",
        "make the focused list taller",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["-", "ctrl-Down"],
        Cmd::Shorter,
        "Layout",
        "make the focused list shorter",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["="],
        Cmd::Reset,
        "Layout",
        "reset the split",
        "",
        "",
        "reset the layout",
    ),
    // While typing
    bind(
        &[Type],
        &["Enter"],
        Cmd::Accept,
        "Typing",
        "keep the search, or run the palette's choice",
        "",
        "accept",
        "",
    ),
    bind(
        &[Type],
        &["Esc", "ctrl-k"],
        Cmd::Cancel,
        "Typing",
        "clear what was typed and leave",
        "",
        "cancel",
        "",
    ),
    bind(
        &[Type],
        &["Down", "ctrl-n"],
        Cmd::Down,
        "Typing",
        "next result",
        "↑/↓",
        "move",
        "",
    ),
    bind(
        &[Type],
        &["Up", "ctrl-p"],
        Cmd::Up,
        "Typing",
        "previous result",
        "",
        "",
        "",
    ),
    bind(
        &[Type],
        &["PageDown"],
        Cmd::HalfDown,
        "Typing",
        "half a page down",
        "",
        "",
        "",
    ),
    bind(
        &[Type],
        &["PageUp"],
        Cmd::HalfUp,
        "Typing",
        "half a page up",
        "",
        "",
        "",
    ),
    bind(
        &[Type],
        &["Backspace"],
        Cmd::Erase,
        "Typing",
        "erase a character",
        "",
        "",
        "",
    ),
    bind(
        &[Type],
        &["ctrl-w"],
        Cmd::EraseWord,
        "Typing",
        "erase a word",
        "",
        "",
        "",
    ),
    bind(
        &[Type],
        &["ctrl-u"],
        Cmd::EraseAll,
        "Typing",
        "erase it all",
        "",
        "",
        "",
    ),
    // Dialogs
    bind(
        &[Pick],
        &["Enter"],
        Cmd::Accept,
        "Dialogs",
        "choose the item",
        "",
        "choose",
        "",
    ),
    bind(
        &[Pick],
        &["/"],
        Cmd::Search,
        "Dialogs",
        "filter the items",
        "",
        "filter",
        "",
    ),
    bind(
        &[Help],
        &["?"],
        Cmd::Back,
        "Dialogs",
        "close the help",
        "",
        "",
        "",
    ),
    bind(
        &[Confirm],
        &["y", "Y"],
        Cmd::Yes,
        "Dialogs",
        "confirm the action",
        "",
        "yes",
        "",
    ),
    bind(
        &[Confirm],
        &["n", "N", "Esc"],
        Cmd::No,
        "Dialogs",
        "cancel the action",
        "",
        "no",
        "",
    ),
    // The pointer
    bind(
        &[List],
        &["click"],
        Cmd::Pointer,
        "Mouse",
        "select a row, a view or a header item",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["double-click"],
        Cmd::Pointer,
        "Mouse",
        "open the detail drawer",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["right-click"],
        Cmd::Pointer,
        "Mouse",
        "the actions of the row",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["wheel"],
        Cmd::Pointer,
        "Mouse",
        "scroll the list under the pointer",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["click a hint"],
        Cmd::Pointer,
        "Mouse",
        "do what the key in the footer does",
        "",
        "",
        "",
    ),
    bind(
        &[List],
        &["drag a border"],
        Cmd::Pointer,
        "Mouse",
        "resize the lists of the machines page",
        "",
        "",
        "",
    ),
];

/// What a key came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Cmd(Cmd),
    /// A character typed into a text field.
    Text(char),
    /// The first key of a chord.
    Pending,
    Miss,
}

/// A key spec: `j`, `Down`, `ctrl-d`, `Shift-Tab`.
fn parse(spec: &str) -> Option<(KeyCode, bool)> {
    let (ctrl, name) = match spec.strip_prefix("ctrl-") {
        Some(rest) => (true, rest),
        None => (false, spec),
    };
    let code = match name {
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Tab" => KeyCode::Tab,
        "Shift-Tab" => KeyCode::BackTab,
        "Backspace" => KeyCode::Backspace,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        s if s.chars().count() == 1 => KeyCode::Char(s.chars().next()?),
        _ => return None,
    };
    Some((code, ctrl))
}

/// `gg`, `gn`: two lowercase letters. Named keys start with a capital.
fn chord(spec: &str) -> Option<(char, char)> {
    let mut c = spec.chars();
    let (a, b) = (c.next()?, c.next()?);
    (c.next().is_none() && a.is_ascii_lowercase() && b.is_ascii_lowercase()).then_some((a, b))
}

fn is(spec: &str, ev: &KeyEvent) -> bool {
    let Some((code, ctrl)) = parse(spec) else {
        return false;
    };
    let ctrl_held = ev.modifiers.contains(KeyModifiers::CONTROL);
    if ev.modifiers.contains(KeyModifiers::ALT) || ctrl != ctrl_held {
        return false;
    }
    match (code, ev.code) {
        // A capital arrives as the letter, with or without shift.
        (KeyCode::Char(a), KeyCode::Char(b)) => a == b,
        (a, b) => a == b,
    }
}

fn rows(scope: Scope) -> impl Iterator<Item = &'static Bind> {
    BINDINGS.iter().filter(move |b| b.scopes.contains(&scope))
}

/// What a key means in `scope`, given the chord it may be the end of.
pub fn lookup(scope: Scope, pending: &mut Option<char>, ev: KeyEvent) -> Resolved {
    if ev.kind == KeyEventKind::Release {
        return Resolved::Miss;
    }
    let plain = match ev.code {
        KeyCode::Char(c)
            if !ev
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    };
    if let Some(first) = pending.take() {
        return plain
            .and_then(|second| {
                rows(scope)
                    .filter(|b| b.cmd != Cmd::Pointer)
                    .find(|b| b.keys.iter().any(|k| chord(k) == Some((first, second))))
            })
            .map_or(Resolved::Miss, |b| Resolved::Cmd(b.cmd));
    }
    if let Some(b) = rows(scope)
        .filter(|b| b.cmd != Cmd::Pointer)
        .find(|b| b.keys.iter().any(|k| chord(k).is_none() && is(k, &ev)))
    {
        return Resolved::Cmd(b.cmd);
    }
    if let Some(c) = plain {
        if rows(scope).any(|b| b.keys.iter().any(|k| chord(k).is_some_and(|(a, _)| a == c))) {
            *pending = Some(c);
            return Resolved::Pending;
        }
        if scope == Scope::Type {
            return Resolved::Text(c);
        }
    }
    Resolved::Miss
}

/// Applies a typed key to the text of a field. Whether it changed the text.
pub fn edit(text: &mut String, key: &Resolved) -> bool {
    match key {
        Resolved::Text(c) => text.push(*c),
        Resolved::Cmd(Cmd::Erase) => {
            if text.pop().is_none() {
                return false;
            }
        }
        Resolved::Cmd(Cmd::EraseWord) => {
            // The cut is just after the last space of the text before its trailing
            // spaces: past the whole character, whatever its width in bytes.
            let kept = text
                .trim_end()
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map_or(0, |(i, c)| i + c.len_utf8());
            if text.len() == kept {
                return false;
            }
            text.truncate(kept);
        }
        Resolved::Cmd(Cmd::EraseAll) => {
            if text.is_empty() {
                return false;
            }
            text.clear();
        }
        _ => return false,
    }
    true
}

/// How a key is printed in a hint.
pub fn show(spec: &str) -> String {
    match spec {
        "Down" => "↓".into(),
        "Up" => "↑".into(),
        "Left" => "←".into(),
        "Right" => "→".into(),
        "PageDown" => "PgDn".into(),
        "PageUp" => "PgUp".into(),
        "Shift-Tab" => "S-Tab".into(),
        "Backspace" => "Bksp".into(),
        s => s
            .strip_prefix("ctrl-")
            .map_or_else(|| s.to_string(), |k| format!("^{}", k.to_uppercase())),
    }
}

/// One entry of the footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub keys: String,
    pub label: &'static str,
    pub cmd: Cmd,
}

/// What the footer lists for `scope`: the rows with a hint, the actions only when
/// `acts` (what the selected row can do) has them.
pub fn hints(scope: Scope, acts: &[Act]) -> Vec<Hint> {
    rows(scope)
        .filter(|b| !b.hint.is_empty())
        .filter(|b| match b.cmd {
            Cmd::Act(a) => acts.contains(&a),
            _ => true,
        })
        .map(|b| Hint {
            keys: if b.show.is_empty() {
                show(b.keys[0])
            } else {
                b.show.to_string()
            },
            label: b.hint,
            cmd: b.cmd,
        })
        .collect()
}

/// A line of the help overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpLine {
    Group(&'static str),
    Row { keys: String, help: &'static str },
}

/// `1 2 3 … 9` as `1-9`: runs of digits collapse.
fn squeeze(keys: Vec<&str>) -> String {
    let digit = |k: &str| {
        k.chars()
            .next()
            .filter(|c| k.len() == 1 && c.is_ascii_digit())
    };
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < keys.len() {
        let mut j = i;
        while j + 1 < keys.len()
            && matches!((digit(keys[j]), digit(keys[j + 1])), (Some(a), Some(b)) if b as u8 == a as u8 + 1)
        {
            j += 1;
        }
        out.push(if j > i + 1 {
            format!("{}-{}", keys[i], keys[j])
        } else {
            keys[i..=j].join(" ")
        });
        i = j + 1;
    }
    out.join(" ")
}

/// Every key, by group, as the help overlay shows it. Rows of one group with the
/// same words share a line.
pub fn help() -> Vec<HelpLine> {
    let mut out: Vec<HelpLine> = Vec::new();
    let mut groups: Vec<&'static str> = Vec::new();
    for b in BINDINGS {
        if !groups.contains(&b.group) {
            groups.push(b.group);
        }
    }
    for g in groups {
        out.push(HelpLine::Group(g));
        let mut lines: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
        for b in BINDINGS.iter().filter(|b| b.group == g) {
            let keys = b.keys.iter().copied();
            match lines.iter_mut().find(|l| l.0 == b.help) {
                Some(l) => {
                    l.1.extend(keys.filter(|k| !l.1.contains(k)).collect::<Vec<_>>())
                }
                None => lines.push((b.help, keys.collect())),
            }
        }
        out.extend(lines.into_iter().map(|(help, keys)| HelpLine::Row {
            keys: squeeze(keys),
            help,
        }));
    }
    out
}

/// The palette's own commands: its line, what it does and the key that does it.
pub fn commands() -> Vec<(&'static str, Cmd, String)> {
    BINDINGS
        .iter()
        .filter(|b| !b.palette.is_empty())
        .map(|b| (b.palette, b.cmd, b.keys.join(" ")))
        .collect()
}

/// A press on a row that is the second of a double click. A row is known by its
/// list and its place in it, not by where it was drawn: the first press can move
/// the page (a machine's heading is as tall as its readings), and the second still
/// lands on the same row.
#[derive(Debug, Default)]
pub struct Clicks {
    last: Option<(Instant, u8, usize)>,
}

impl Clicks {
    const WITHIN: Duration = Duration::from_millis(400);

    /// Records a press; whether it completes a double click.
    pub fn press(&mut self, now: Instant, list: u8, row: usize) -> bool {
        let double = self.last.is_some_and(|(t, l, r)| {
            (l, r) == (list, row) && now.saturating_duration_since(t) <= Self::WITHIN
        });
        self.last = (!double).then_some((now, list, row));
        double
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c))
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn go(scope: Scope, keys: &[KeyEvent]) -> Vec<Resolved> {
        let mut pending = None;
        keys.iter()
            .map(|k| lookup(scope, &mut pending, *k))
            .collect()
    }

    #[test]
    fn every_spec_is_a_key_or_a_chord_or_a_pointer_gesture() {
        for b in BINDINGS {
            for k in b.keys {
                let ok = b.cmd == Cmd::Pointer || parse(k).is_some() || chord(k).is_some();
                assert!(ok, "`{k}` is not a key");
            }
            assert!(!b.help.is_empty(), "{:?} has no help line", b.keys);
            assert!(!b.keys.is_empty());
        }
    }

    #[test]
    fn no_key_means_two_things_in_one_scope() {
        for scope in [List, Drawer, Type, Pick, Confirm, Modal, Help] {
            let mut seen: Vec<(&str, Cmd)> = Vec::new();
            for b in rows(scope).filter(|b| b.cmd != Cmd::Pointer) {
                for k in b.keys {
                    assert!(
                        !seen.iter().any(|(s, c)| s == k && *c != b.cmd),
                        "{scope:?}: `{k}` is bound twice"
                    );
                    seen.push((k, b.cmd));
                }
            }
        }
    }

    #[test]
    fn only_g_starts_a_chord_and_no_chord_hides_a_key() {
        for b in BINDINGS {
            for k in b.keys {
                if let Some((a, _)) = chord(k) {
                    assert_eq!(a, 'g', "`{k}`");
                }
            }
        }
        for scope in [List, Drawer] {
            assert!(
                !rows(scope).any(|b| b.keys.contains(&"g")),
                "a bare `g` would hide the chords"
            );
        }
    }

    #[test]
    fn vim_motions_move_the_cursor() {
        let got = go(
            List,
            &[
                ch('j'),
                ch('k'),
                key(KeyCode::Down),
                ch('G'),
                key(KeyCode::End),
            ],
        );
        assert_eq!(
            got,
            [
                Resolved::Cmd(Cmd::Down),
                Resolved::Cmd(Cmd::Up),
                Resolved::Cmd(Cmd::Down),
                Resolved::Cmd(Cmd::Bottom),
                Resolved::Cmd(Cmd::Bottom)
            ]
        );
        let got = go(List, &[ch('g'), ch('g'), ctrl('d'), ctrl('u')]);
        assert_eq!(
            got,
            [
                Resolved::Pending,
                Resolved::Cmd(Cmd::Top),
                Resolved::Cmd(Cmd::HalfDown),
                Resolved::Cmd(Cmd::HalfUp)
            ]
        );
    }

    #[test]
    fn a_chord_ends_on_its_second_key_and_a_wrong_one_drops_it() {
        let got = go(
            List,
            &[ch('g'), ch('n'), ch('g'), ch('m'), ch('g'), ch('u')],
        );
        assert_eq!(
            got.iter()
                .filter_map(|r| match r {
                    Resolved::Cmd(c) => Some(*c),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [Cmd::Namespace, Cmd::Machine, Cmd::Account]
        );
        // `gx` is nothing, and `x` is not run on the way: the chord is dropped whole.
        assert_eq!(
            go(List, &[ch('g'), ch('x'), ch('x')]),
            [
                Resolved::Pending,
                Resolved::Miss,
                Resolved::Cmd(Cmd::Act(Act::Delete))
            ]
        );
        // Esc is not a second key; it ends the chord and is lost with it.
        assert_eq!(
            go(List, &[ch('g'), key(KeyCode::Esc)]),
            [Resolved::Pending, Resolved::Miss]
        );
    }

    #[test]
    fn panes_views_and_modes_have_their_keys() {
        let want = [
            (ch('h'), Cmd::Left),
            (key(KeyCode::Right), Cmd::Right),
            (key(KeyCode::Tab), Cmd::PaneNext),
            (key(KeyCode::BackTab), Cmd::PanePrev),
            (ch('3'), Cmd::Tab(3)),
            (ch(']'), Cmd::TabNext),
            (ch('/'), Cmd::Search),
            (ch(':'), Cmd::Palette),
            (ctrl('k'), Cmd::Palette),
            (ch('f'), Cmd::Facets),
            (ch('s'), Cmd::Sort),
            (ch('t'), Cmd::Done),
            (ch('?'), Cmd::Help),
            (ch('q'), Cmd::Quit),
            (key(KeyCode::Esc), Cmd::Back),
            (key(KeyCode::Enter), Cmd::Open),
            (ch('n'), Cmd::Next),
            (ch('N'), Cmd::Prev),
            (ch('L'), Cmd::Act(Act::Logs)),
            (ch('r'), Cmd::Act(Act::Restart)),
            (ch('x'), Cmd::Act(Act::Delete)),
            (ch('y'), Cmd::Act(Act::CopyId)),
            (ch('o'), Cmd::Act(Act::Browse)),
        ];
        for (k, cmd) in want {
            assert_eq!(go(List, &[k]), [Resolved::Cmd(cmd)], "{k:?}");
        }
        // Shift arrives with a capital, or without: the letter is what counts.
        let shifted = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(go(List, &[shifted]), [Resolved::Cmd(Cmd::Bottom)]);
        // Alt is nobody's.
        let alt = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT);
        assert_eq!(go(List, &[alt]), [Resolved::Miss]);
    }

    #[test]
    fn typing_takes_letters_and_keeps_the_arrows_for_the_results() {
        let got = go(
            Type,
            &[
                ch('j'),
                ch('g'),
                ch('/'),
                key(KeyCode::Down),
                ctrl('p'),
                key(KeyCode::Enter),
                key(KeyCode::Esc),
            ],
        );
        assert_eq!(
            got,
            [
                Resolved::Text('j'),
                Resolved::Text('g'),
                Resolved::Text('/'),
                Resolved::Cmd(Cmd::Down),
                Resolved::Cmd(Cmd::Up),
                Resolved::Cmd(Cmd::Accept),
                Resolved::Cmd(Cmd::Cancel),
            ]
        );
        let mut t = String::from("restart  foo bar");
        assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseWord)));
        assert_eq!(t, "restart  foo ");
        assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseWord)));
        assert_eq!(t, "restart  ");
        assert!(edit(&mut t, &Resolved::Text('x')));
        assert!(edit(&mut t, &Resolved::Cmd(Cmd::Erase)));
        assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseAll)));
        assert!(!edit(&mut t, &Resolved::Cmd(Cmd::Erase)));
        assert!(!edit(&mut t, &Resolved::Cmd(Cmd::Down)));
    }

    #[test]
    fn erasing_a_word_cuts_after_a_space_of_any_width() {
        for space in ['\u{a0}', '\u{2003}', '\u{3000}', '\t'] {
            let mut t = format!("ns{space}foo");
            assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseWord)), "{space:?}");
            assert_eq!(t, format!("ns{space}"));
            assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseWord)));
            assert_eq!(t, "");
        }
        let mut t = String::from("日本語\u{3000}日本");
        assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseWord)));
        assert_eq!(t, "日本語\u{3000}");
        let mut t = String::from("a\u{3000}\u{3000}");
        assert!(edit(&mut t, &Resolved::Cmd(Cmd::EraseWord)));
        assert_eq!(t, "");
    }

    #[test]
    fn dialogs_answer_to_their_own_keys() {
        assert_eq!(
            go(Confirm, &[ch('y'), ch('N'), key(KeyCode::Esc), ch('j')]),
            [
                Resolved::Cmd(Cmd::Yes),
                Resolved::Cmd(Cmd::No),
                Resolved::Cmd(Cmd::No),
                Resolved::Miss,
            ]
        );
        assert_eq!(
            go(Help, &[ch('?'), ch('q'), ch('j')]),
            [
                Resolved::Cmd(Cmd::Back),
                Resolved::Cmd(Cmd::Quit),
                Resolved::Cmd(Cmd::Down),
            ]
        );
        assert_eq!(
            go(Pick, &[ch('/'), key(KeyCode::Enter)]),
            [Resolved::Cmd(Cmd::Search), Resolved::Cmd(Cmd::Accept),]
        );
        assert_eq!(
            go(Drawer, &[ch('j'), ch('h')]),
            [Resolved::Cmd(Cmd::Down), Resolved::Cmd(Cmd::Left),]
        );
    }

    #[test]
    fn the_footer_lists_only_the_actions_the_row_has() {
        let has = |acts: &[Act]| -> Vec<&'static str> {
            hints(List, acts).iter().map(|h| h.label).collect()
        };
        let pod = has(&[Act::Describe, Act::Logs, Act::Delete]);
        assert!(pod.contains(&"logs") && pod.contains(&"delete"));
        assert!(!pod.contains(&"restart") && !pod.contains(&"gpu"));
        let machine = has(&[Act::Gpu]);
        assert!(machine.contains(&"gpu") && !machine.contains(&"logs"));
        for always in [
            "move", "search", "facets", "sort", "done", "palette", "help", "quit",
        ] {
            assert!(
                pod.contains(&always) && machine.contains(&always),
                "{always}"
            );
        }
        let logs = hints(List, &[Act::Logs])
            .into_iter()
            .find(|h| h.label == "logs")
            .unwrap();
        assert_eq!((logs.keys.as_str(), logs.cmd), ("L", Cmd::Act(Act::Logs)));
        let mv = hints(List, &[])
            .into_iter()
            .find(|h| h.label == "move")
            .unwrap();
        assert_eq!(mv.keys, "j/k");
        // A scrolling drawer lists the keys it answers to, and a confirm only yes and no.
        let confirm: Vec<_> = hints(Confirm, &[]).iter().map(|h| h.label).collect();
        assert_eq!(confirm, ["yes", "no"]);
    }

    #[test]
    fn the_help_is_the_table_every_key_once_and_the_views_squeezed() {
        let lines = help();
        let rows: Vec<(String, &str)> = lines
            .iter()
            .filter_map(|l| match l {
                HelpLine::Row { keys, help } => Some((keys.clone(), *help)),
                _ => None,
            })
            .collect();
        for b in BINDINGS {
            assert!(
                rows.iter().any(|(_, h)| *h == b.help),
                "{} is not in the help",
                b.help
            );
            for k in b.keys {
                let squeezed = k.len() == 1 && k.chars().all(|c| c.is_ascii_digit());
                if !squeezed {
                    assert!(
                        rows.iter()
                            .any(|(keys, _)| keys.split(' ').any(|x| x == *k) || keys.contains(k)),
                        "`{k}` is not in the help"
                    );
                }
            }
        }
        assert!(
            rows.iter()
                .any(|(k, h)| k == "1-9 0" && *h == "jump to a view"),
            "{rows:?}"
        );
        assert!(lines.contains(&HelpLine::Group("Mouse")));
        assert_eq!(squeeze(vec!["1", "2", "3", "x"]), "1-3 x");
        assert_eq!(squeeze(vec!["1", "2"]), "1 2");
    }

    #[test]
    fn the_palette_offers_the_commands_the_table_names() {
        let cmds = commands();
        for (label, cmd) in [
            ("search this list", Cmd::Search),
            ("cycle the sort", Cmd::Sort),
            ("show or hide finished items", Cmd::Done),
            ("filter by facet", Cmd::Facets),
            ("switch namespace", Cmd::Namespace),
            ("quit", Cmd::Quit),
        ] {
            assert!(
                cmds.iter().any(|(l, c, _)| *l == label && *c == cmd),
                "{label}"
            );
        }
    }

    #[test]
    fn a_double_click_is_two_presses_on_one_row_close_together() {
        let mut c = Clicks::default();
        let t = Instant::now();
        assert!(!c.press(t, 0, 5));
        assert!(c.press(t + Duration::from_millis(200), 0, 5));
        assert!(
            !c.press(t + Duration::from_millis(250), 0, 5),
            "the pair is spent"
        );
        assert!(
            !c.press(t + Duration::from_millis(300), 0, 6),
            "another row"
        );
        assert!(
            !c.press(t + Duration::from_millis(350), 1, 6),
            "another list"
        );
        assert!(!c.press(t + Duration::from_millis(900), 1, 6), "too late");
    }

    #[test]
    fn keys_print_the_way_a_hint_shows_them() {
        assert_eq!(show("Down"), "↓");
        assert_eq!(show("ctrl-d"), "^D");
        assert_eq!(show("Shift-Tab"), "S-Tab");
        assert_eq!(show("gg"), "gg");
    }
}
