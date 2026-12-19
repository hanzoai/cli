//! The command palette: one fuzzy list over every command, view, resource kind,
//! namespace, context and report, and over every action of everything the console
//! has read: "restart gateway", "logs sql-0", "go nodes". What was run last ranks
//! first, and an empty query lists the recent ones before the rest.

use super::app::{Act, Subject, ViewTab};
use super::fuzzy::Query;
use super::keys::{self, Cmd, Resolved};
use super::providers::kubernetes::{ResourceKind, ResourceRow};
use super::providers::workloads::UnifiedWorkload;
use crate::commands::up::compute::{Board, Unit};

/// What an entry does when it is chosen.
#[derive(Debug, Clone)]
pub(super) enum Pal {
    /// What a key of the table does.
    Cmd(Cmd),
    Tab(ViewTab),
    Kind(ResourceKind),
    Namespace(Option<String>),
    Context(String),
    Report(&'static str),
    /// Bring the console to this thing.
    Go(Subject),
    Do(Act, Subject),
}

#[derive(Debug, Clone)]
pub(super) struct Entry {
    /// What the line says and what the query is matched against.
    pub text: String,
    /// Other words that find it and are not shown: `kill` finds delete.
    pub also: String,
    /// Dim, at the end of the line: the key, or what the thing is.
    pub hint: String,
    pub what: Pal,
}

/// The most results listed.
const MOST: usize = 200;
/// The most things of one kind that get entries of their own.
const EACH: usize = 120;
/// How many recent choices are remembered.
pub(super) const RECENT: usize = 20;

#[derive(Debug, Clone)]
pub(super) struct Palette {
    pub query: String,
    pub at: usize,
    entries: Vec<Entry>,
    recent: Vec<String>,
    shown: Vec<usize>,
}

/// What the console has read, for the palette to offer.
pub(super) struct Known<'a> {
    pub board: &'a Board,
    pub units: &'a [Unit],
    pub rows: &'a [ResourceRow],
    pub pods: &'a [ResourceRow],
    pub services: &'a [UnifiedWorkload],
    pub namespaces: &'a [String],
    pub contexts: &'a [String],
}

/// The words that find an action besides its own.
fn aliases(act: Act) -> &'static str {
    match act {
        Act::Delete => "kill stop remove",
        Act::Restart => "reboot bounce",
        Act::Logs | Act::PreviousLogs => "tail",
        Act::Gpu => "toggle",
        Act::CopyId => "copy",
        Act::Browse => "browser open url",
        Act::Shell => "exec ssh",
        _ => "",
    }
}

fn subjects(k: &Known) -> Vec<Subject> {
    let mut out: Vec<Subject> = k.units.iter().cloned().map(Subject::Machine).collect();
    for u in k.units {
        out.extend(
            k.board
                .models_of(u)
                .into_iter()
                .take(EACH)
                .map(|m| Subject::Model(u.clone(), m)),
        );
    }
    out.extend(k.pods.iter().take(EACH).cloned().map(Subject::Row));
    out.extend(
        k.rows
            .iter()
            .filter(|r| r.kind != ResourceKind::Pods)
            .take(EACH)
            .cloned()
            .map(Subject::Row),
    );
    out.extend(k.services.iter().take(EACH).cloned().map(Subject::Service));
    out
}

pub(super) fn entries(k: &Known) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for (text, cmd, keys) in keys::commands() {
        out.push(Entry {
            text: text.to_string(),
            also: String::new(),
            hint: keys,
            what: Pal::Cmd(cmd),
        });
    }
    for tab in ViewTab::ALL {
        out.push(Entry {
            text: format!("view {}", tab.name()),
            also: "go show".to_string(),
            hint: format!("{}", tab as usize + 1),
            what: Pal::Tab(tab),
        });
    }
    for kind in ResourceKind::ALL {
        out.push(Entry {
            text: format!("go {}", kind.title()),
            also: "list resources".to_string(),
            hint: "cluster".to_string(),
            what: Pal::Kind(kind),
        });
    }
    for (name, what) in [
        ("pulse", "cluster and quorum health"),
        ("diagnose", "anomalies, read only"),
        ("xray", "pod to owner tree"),
        ("sql", "SQL pools and replication"),
        ("quorum", "Quasar and Kine listeners"),
        ("duplicates", "duplicate runtimes and excess pools"),
        ("plugins", "services and plugins census"),
        ("processes", "process census"),
        ("storage", "storage and claims"),
    ] {
        out.push(Entry {
            text: format!("report {name}"),
            also: "explain ask replication ports".to_string(),
            hint: what.to_string(),
            what: Pal::Report(name),
        });
    }
    out.push(Entry {
        text: "all namespaces".to_string(),
        also: "namespace".to_string(),
        hint: "0".to_string(),
        what: Pal::Namespace(None),
    });
    for ns in k.namespaces {
        out.push(Entry {
            text: format!("namespace {ns}"),
            also: String::new(),
            hint: "namespace".to_string(),
            what: Pal::Namespace(Some(ns.clone())),
        });
    }
    for ctx in k.contexts {
        out.push(Entry {
            text: format!("context {ctx}"),
            also: "cluster".to_string(),
            hint: "context".to_string(),
            what: Pal::Context(ctx.clone()),
        });
    }
    for s in subjects(k) {
        let (short, kind) = (s.short(), s.kind_name());
        out.push(Entry {
            text: format!("go {short}"),
            also: String::new(),
            hint: format!("{kind} · {}", s.place()),
            what: Pal::Go(s.clone()),
        });
        for act in s.acts().into_iter().filter(|a| *a != Act::Open) {
            out.push(Entry {
                text: format!("{} {short}", act.label()),
                also: aliases(act).to_string(),
                hint: format!("{kind} · {}", s.place()),
                what: Pal::Do(act, s.clone()),
            });
        }
    }
    out
}

impl Palette {
    pub(super) fn new(entries: Vec<Entry>, recent: Vec<String>) -> Palette {
        let mut p = Palette {
            query: String::new(),
            at: 0,
            entries,
            recent,
            shown: Vec::new(),
        };
        p.rank();
        p
    }

    /// Lists what the query finds, best first. What was run lately gets a lead
    /// that fades with each choice since; ties keep the order of the entries.
    fn rank(&mut self) {
        let q = Query::new(&self.query);
        let mut scored: Vec<(i32, usize)> = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let base = if q.is_empty() {
                0
            } else {
                match q.score(&[e.text.as_str(), e.also.as_str()]) {
                    Some(s) => s,
                    None => continue,
                }
            };
            let lead = self
                .recent
                .iter()
                .position(|r| *r == e.text)
                .map_or(0, |p| 40 - 2 * p.min(RECENT) as i32);
            scored.push((base + lead, i));
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        self.shown = scored.into_iter().take(MOST).map(|(_, i)| i).collect();
        self.at = self.at.min(self.shown.len().saturating_sub(1));
    }

    /// The listed entries, best first.
    pub(super) fn list(&self) -> impl Iterator<Item = &Entry> {
        self.shown.iter().map(|&i| &self.entries[i])
    }

    pub(super) fn len(&self) -> usize {
        self.shown.len()
    }

    pub(super) fn chosen(&self) -> Option<&Entry> {
        self.shown.get(self.at).map(|&i| &self.entries[i])
    }

    pub(super) fn step(&mut self, by: isize) {
        let n = self.shown.len();
        if n > 0 {
            self.at = (self.at as isize + by).clamp(0, n as isize - 1) as usize;
        }
    }

    /// Applies a typed key to the query; the list follows it from the top.
    pub(super) fn edit(&mut self, key: &Resolved) {
        if keys::edit(&mut self.query, key) {
            self.at = 0;
            self.rank();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(ns: &str, name: &str) -> ResourceRow {
        ResourceRow {
            kind: ResourceKind::Pods,
            namespace: ns.into(),
            name: name.into(),
            ready: "1/1".into(),
            status: "Running".into(),
            restarts: 0,
            node: "dbc".into(),
            age: "3d".into(),
            detail: String::new(),
            unhealthy: false,
            owner: String::new(),
        }
    }

    fn deploy(name: &str) -> ResourceRow {
        ResourceRow {
            kind: ResourceKind::Deployments,
            node: "-".into(),
            ..pod("hanzo", name)
        }
    }

    fn palette(recent: Vec<String>) -> Palette {
        let board = Board::default();
        let units = [Unit {
            label: "isis".into(),
            ..Default::default()
        }];
        let pods = [pod("hanzo", "gateway-1"), pod("hanzo", "sql-0")];
        let rows = [deploy("gateway"), deploy("sandbox")];
        let namespaces = ["hanzo".to_string(), "lab".to_string()];
        let contexts = ["k3s".to_string()];
        Palette::new(
            entries(&Known {
                board: &board,
                units: &units,
                rows: &rows,
                pods: &pods,
                services: &[],
                namespaces: &namespaces,
                contexts: &contexts,
            }),
            recent,
        )
    }

    fn type_in(p: &mut Palette, text: &str) {
        for c in text.chars() {
            p.edit(&Resolved::Text(c));
        }
    }

    fn top(p: &Palette) -> String {
        p.list().next().map(|e| e.text.clone()).unwrap_or_default()
    }

    #[test]
    fn it_offers_every_action_of_every_resource_and_every_view() {
        let mut p = palette(Vec::new());
        type_in(&mut p, "restart sandbox");
        assert_eq!(top(&p), "restart sandbox");
        assert!(matches!(p.chosen().unwrap().what, Pal::Do(Act::Restart, _)));
        let mut p = palette(Vec::new());
        type_in(&mut p, "logs sql");
        assert_eq!(top(&p), "logs sql-0");
        let mut p = palette(Vec::new());
        type_in(&mut p, "go nodes");
        assert_eq!(top(&p), "go nodes");
        assert!(matches!(
            p.chosen().unwrap().what,
            Pal::Kind(ResourceKind::Nodes)
        ));
        let mut p = palette(Vec::new());
        type_in(&mut p, "go isis");
        assert!(matches!(
            p.chosen().unwrap().what,
            Pal::Go(Subject::Machine(_))
        ));
        let mut p = palette(Vec::new());
        type_in(&mut p, "go machines");
        assert!(
            matches!(p.chosen().unwrap().what, Pal::Tab(ViewTab::Machines)),
            "{}",
            top(&p)
        );
    }

    #[test]
    fn a_synonym_finds_the_action_and_word_order_does_not_matter() {
        let mut p = palette(Vec::new());
        type_in(&mut p, "kill gateway-1");
        assert!(
            matches!(p.chosen().unwrap().what, Pal::Do(Act::Delete, _)),
            "{}",
            top(&p)
        );
        let mut p = palette(Vec::new());
        type_in(&mut p, "sandbox restart");
        assert!(
            matches!(p.chosen().unwrap().what, Pal::Do(Act::Restart, _)),
            "{}",
            top(&p)
        );
    }

    #[test]
    fn it_offers_the_commands_of_the_key_table_with_their_keys() {
        let mut p = palette(Vec::new());
        type_in(&mut p, "cycle sort");
        let e = p.chosen().unwrap();
        assert!(matches!(e.what, Pal::Cmd(Cmd::Sort)));
        assert_eq!(e.hint, "s");
        let mut p = palette(Vec::new());
        type_in(&mut p, "namespace lab");
        assert!(matches!(&p.chosen().unwrap().what, Pal::Namespace(Some(n)) if n == "lab"));
        let mut p = palette(Vec::new());
        type_in(&mut p, "context");
        assert!(matches!(&p.chosen().unwrap().what, Pal::Context(c) if c == "k3s"));
    }

    #[test]
    fn what_was_run_lately_comes_first_and_an_empty_query_lists_it_on_top() {
        let p = palette(vec!["go nodes".into(), "go events".into()]);
        let first: Vec<String> = p.list().take(2).map(|e| e.text.clone()).collect();
        assert_eq!(first, ["go nodes", "go events"]);
        // A query ranks by fit first, with the recent one ahead among equals.
        let mut p = palette(vec!["go services".into()]);
        type_in(&mut p, "go s");
        assert_eq!(top(&p), "go services");
    }

    #[test]
    fn typing_follows_from_the_top_and_nothing_found_is_empty() {
        let mut p = palette(Vec::new());
        p.step(5);
        assert_eq!(p.at, 5);
        type_in(&mut p, "g");
        assert_eq!(p.at, 0, "a new query starts from the best match");
        type_in(&mut p, "zzzzqqqq");
        assert_eq!(p.len(), 0);
        assert!(p.chosen().is_none());
        p.edit(&Resolved::Cmd(Cmd::EraseAll));
        assert!(p.len() > 20);
        p.step(-3);
        assert_eq!(p.at, 0, "the cursor stops at the top");
        p.step(10_000);
        assert_eq!(p.at, p.len() - 1, "and at the bottom");
    }
}
