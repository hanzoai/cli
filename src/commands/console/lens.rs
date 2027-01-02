//! What narrows and orders a list: the search text, the facets, the sort, and the
//! done window. Every list of the console reads through the same `narrow`, so a
//! filter, a sort and a finished row mean the same thing in each of them.
//!
//! A finished row (a pod that completed, a process that exited, a row the source
//! stopped reporting) stays in its list, marked done, for `GRACE`. After that it
//! leaves the active view and waits in the history, which `t` shows. It never just
//! disappears: the list's title counts what the history holds.

use super::fuzzy::Query;
use super::providers::cloud::{AgentRow, FactoryRun};
use super::providers::kubernetes::ResourceRow;
use super::providers::workloads::UnifiedWorkload;
use crate::commands::up::compute::{gpu_name, FleetModelRow, ModelRow, TopRow, Unit};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::time::{Duration, Instant};

/// How long a finished row stays in the active view.
pub const GRACE: Duration = Duration::from_secs(60);
/// How long the history keeps a finished row, and how many.
const KEEP: Duration = Duration::from_secs(3600);
const KEEP_MAX: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// The order the source gives.
    #[default]
    Natural,
    Name,
    /// What needs a look first: unhealthy, then offline, then the rest.
    State,
}

impl Sort {
    pub fn next(self) -> Sort {
        match self {
            Sort::Natural => Sort::Name,
            Sort::Name => Sort::State,
            Sort::State => Sort::Natural,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Sort::Natural => "natural",
            Sort::Name => "name",
            Sort::State => "state",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facet {
    Status,
    Org,
    Node,
    Model,
}

impl Facet {
    pub const ALL: [Facet; 4] = [Facet::Status, Facet::Org, Facet::Node, Facet::Model];

    pub fn label(self) -> &'static str {
        match self {
            Facet::Status => "status",
            Facet::Org => "org",
            Facet::Node => "node",
            Facet::Model => "model",
        }
    }
}

/// One list's narrowing, as the person set it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lens {
    pub query: String,
    pub sort: Sort,
    pub facets: [Option<String>; 4],
    /// Show the finished rows that have left the active view.
    pub history: bool,
}

impl Lens {
    pub fn facet(&self, f: Facet) -> Option<&str> {
        self.facets[f as usize].as_deref()
    }

    pub fn set_facet(&mut self, f: Facet, value: Option<String>) {
        self.facets[f as usize] = value;
    }

    /// Whether anything but the finished rows is narrowing the list.
    pub fn narrows(&self) -> bool {
        !self.query.trim().is_empty() || self.facets.iter().any(Option::is_some)
    }
}

/// What a list row offers the lens.
pub trait Item {
    /// Who it is across refreshes.
    fn key(&self) -> String;
    fn name(&self) -> &str;
    /// The text a search reads, the most telling first.
    fn fields(&self) -> Vec<String>;
    /// Where `Sort::State` puts it: lower first.
    fn rank(&self) -> u8 {
        1
    }
    /// It has finished: completed, stopped, exited.
    fn done(&self) -> bool {
        false
    }
    fn facet(&self, _facet: Facet) -> Option<String> {
        None
    }
}

/// A row and when it was first seen finished, if it is.
#[derive(Debug, Clone)]
pub struct Entry<T> {
    pub row: T,
    pub done_since: Option<Instant>,
}

/// A list's rows with the ones that finished or went missing kept.
#[derive(Debug, Clone)]
pub struct Ledger<T> {
    pub entries: Vec<Entry<T>>,
}

impl<T> Default for Ledger<T> {
    fn default() -> Self {
        Ledger {
            entries: Vec::new(),
        }
    }
}

impl<T: Item> Ledger<T> {
    /// Takes what the source reports now. A row it no longer reports is kept as
    /// the last it said and counts as finished from this moment; a row that
    /// finished and then runs again is not finished any more.
    pub fn observe(&mut self, now: Instant, fresh: Vec<T>) {
        let mut old: Vec<Option<Entry<T>>> = std::mem::take(&mut self.entries)
            .into_iter()
            .map(Some)
            .collect();
        let mut next: Vec<Entry<T>> = Vec::with_capacity(fresh.len());
        for row in fresh {
            let key = row.key();
            let before = old
                .iter_mut()
                .find(|e| e.as_ref().is_some_and(|e| e.row.key() == key))
                .and_then(Option::take);
            let done_since = row
                .done()
                .then(|| before.and_then(|e| e.done_since).unwrap_or(now));
            next.push(Entry { row, done_since });
        }
        for mut gone in old.into_iter().flatten() {
            gone.done_since.get_or_insert(now);
            next.push(gone);
        }
        next.retain(|e| {
            e.done_since
                .is_none_or(|t| now.saturating_duration_since(t) < KEEP)
        });
        let finished = next.iter().filter(|e| e.done_since.is_some()).count();
        if finished > KEEP_MAX {
            let mut drop = finished - KEEP_MAX;
            next.retain(|e| {
                let oldest = e.done_since.is_some() && drop > 0;
                if oldest {
                    drop -= 1;
                }
                !oldest
            });
        }
        self.entries = next;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// What a lens leaves of a list: the rows in the order to show them, by their
/// place in the source, with how many there were and how many finished ones the
/// active view has let go.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Slice {
    pub ids: Vec<usize>,
    /// Parallel to `ids`: the row has finished.
    pub done: Vec<bool>,
    /// Rows before the search: what the facets and the done window leave.
    pub total: usize,
    pub hidden: usize,
}

/// Narrows and orders `rows` (each with when it was first seen finished).
pub fn narrow<'a, T: Item + 'a>(
    rows: impl IntoIterator<Item = (&'a T, Option<Instant>)>,
    lens: &Lens,
    now: Instant,
) -> Slice {
    struct Kept {
        at: usize,
        score: i32,
        done: bool,
        name: String,
        rank: u8,
    }
    let query = Query::new(&lens.query);
    let mut kept: Vec<Kept> = Vec::new();
    let (mut hidden, mut total) = (0, 0);
    for (at, (row, done_since)) in rows.into_iter().enumerate() {
        let done = done_since.is_some();
        let past = done_since.is_some_and(|t| now.saturating_duration_since(t) > GRACE);
        if past && !lens.history {
            hidden += 1;
            continue;
        }
        let facets_ok = Facet::ALL.iter().all(|&f| {
            lens.facet(f).is_none_or(|want| {
                row.facet(f)
                    .is_some_and(|got| got.eq_ignore_ascii_case(want))
            })
        });
        if !facets_ok {
            continue;
        }
        total += 1;
        let score = if query.is_empty() {
            0
        } else {
            let fields = row.fields();
            let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
            match query.score(&fields) {
                Some(s) => s,
                None => continue,
            }
        };
        kept.push(Kept {
            at,
            score,
            done,
            name: row.name().to_lowercase(),
            rank: row.rank(),
        });
    }
    kept.sort_by(|a, b| {
        a.done
            .cmp(&b.done)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| match lens.sort {
                Sort::Natural => a.at.cmp(&b.at),
                Sort::Name => a.name.cmp(&b.name).then(a.at.cmp(&b.at)),
                Sort::State => a.rank.cmp(&b.rank).then(a.at.cmp(&b.at)),
            })
    });
    Slice {
        ids: kept.iter().map(|k| k.at).collect(),
        done: kept.iter().map(|k| k.done).collect(),
        total,
        hidden,
    }
}

/// The distinct values a facet takes over `rows`, sorted.
pub fn values<'a, T: Item + 'a>(
    rows: impl IntoIterator<Item = &'a T>,
    facet: Facet,
) -> Vec<String> {
    let mut out: Vec<String> = rows.into_iter().filter_map(|r| r.facet(facet)).collect();
    out.sort_by_key(|v| v.to_lowercase());
    out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    out
}

/// What a list's title says of its lens: the search with how many rows it left,
/// the sort, the facets, and the finished rows the active view has let go.
pub fn tag(lens: &Lens, slice: &Slice) -> String {
    let mut parts: Vec<String> = Vec::new();
    let q = lens.query.trim();
    if !q.is_empty() {
        parts.push(format!("/{q} {}/{}", slice.ids.len(), slice.total));
    }
    if lens.sort != Sort::Natural {
        parts.push(format!("sort {}", lens.sort.label()));
    }
    for f in Facet::ALL {
        if let Some(v) = lens.facet(f) {
            parts.push(format!("{}={v}", f.label()));
        }
    }
    if lens.history {
        parts.push("history".to_string());
    } else if slice.hidden > 0 {
        parts.push(format!("{} done hidden (t)", slice.hidden));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" · "))
    }
}

/// The style of a character the search matched.
pub fn hot(base: Style) -> Style {
    base.fg(Color::Yellow).add_modifier(Modifier::BOLD)
}

/// `text` as spans, the characters at `marks` bright.
pub fn lit(text: &str, marks: &[usize], base: Style) -> Vec<Span<'static>> {
    if marks.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_hot = false;
    for (i, c) in text.chars().enumerate() {
        let is_hot = marks.binary_search(&i).is_ok();
        if is_hot != run_hot && !run.is_empty() {
            out.push(Span::styled(
                std::mem::take(&mut run),
                if run_hot { hot(base) } else { base },
            ));
        }
        run_hot = is_hot;
        run.push(c);
    }
    if !run.is_empty() {
        out.push(Span::styled(run, if run_hot { hot(base) } else { base }));
    }
    out
}

/// Whether a status says the thing is over, not that it needs attention.
pub fn finished(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "succeeded" | "completed" | "complete" | "terminated" | "stopped" | "exited"
    )
}

impl Item for ResourceRow {
    fn key(&self) -> String {
        format!("{:?}/{}/{}", self.kind, self.namespace, self.name)
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn fields(&self) -> Vec<String> {
        [
            &self.name,
            &self.namespace,
            &self.status,
            &self.node,
            &self.detail,
        ]
        .map(String::clone)
        .to_vec()
    }
    fn rank(&self) -> u8 {
        u8::from(!self.unhealthy)
    }
    fn done(&self) -> bool {
        finished(&self.status)
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        let real = |s: &str| (!s.is_empty() && s != "-").then(|| s.to_string());
        match facet {
            Facet::Status => real(&self.status),
            Facet::Org => real(&self.namespace),
            Facet::Node => real(&self.node),
            Facet::Model => None,
        }
    }
}

impl Item for UnifiedWorkload {
    fn key(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.runtime.label(),
            self.host,
            self.name,
            self.pid.map_or_else(String::new, |p| p.to_string())
        )
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn fields(&self) -> Vec<String> {
        vec![
            self.name.clone(),
            self.runtime.label().to_string(),
            self.host.clone(),
            self.status.clone(),
            self.detail.clone(),
        ]
    }
    fn rank(&self) -> u8 {
        u8::from(!self.unhealthy)
    }
    fn done(&self) -> bool {
        finished(&self.status)
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        let real = |s: &str| (!s.is_empty()).then(|| s.to_string());
        match facet {
            Facet::Status => real(&self.status),
            Facet::Node => real(&self.host),
            Facet::Org | Facet::Model => None,
        }
    }
}

impl Item for TopRow {
    fn key(&self) -> String {
        format!("{}/{}/{}", self.kind, self.host, self.name)
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn fields(&self) -> Vec<String> {
        [&self.name, &self.kind, &self.host, &self.status]
            .map(String::clone)
            .to_vec()
    }
    fn rank(&self) -> u8 {
        u8::from(!self.bad)
    }
    fn done(&self) -> bool {
        finished(&self.status)
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        match facet {
            Facet::Status => Some(self.status.clone()).filter(|s| !s.is_empty()),
            Facet::Org => self.name.split_once('/').map(|(ns, _)| ns.to_string()),
            Facet::Node => Some(self.host.clone()).filter(|s| !s.is_empty()),
            Facet::Model => None,
        }
    }
}

impl Item for ModelRow {
    fn key(&self) -> String {
        self.id.clone()
    }
    fn name(&self) -> &str {
        &self.id
    }
    fn fields(&self) -> Vec<String> {
        vec![self.id.clone()]
    }
    fn rank(&self) -> u8 {
        u8::from(!self.loaded)
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        match facet {
            Facet::Status => Some(if self.loaded { "loaded" } else { "on disk" }.to_string()),
            Facet::Model => Some(self.id.clone()),
            _ => None,
        }
    }
}

impl Item for FleetModelRow {
    fn key(&self) -> String {
        format!("{}:{}", self.machine_key, self.model.id)
    }
    fn name(&self) -> &str {
        &self.model.id
    }
    fn fields(&self) -> Vec<String> {
        vec![self.machine.clone(), self.model.id.clone()]
    }
    fn rank(&self) -> u8 {
        u8::from(!self.model.loaded)
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        match facet {
            Facet::Status => Some(
                if self.model.loaded {
                    "loaded"
                } else {
                    "available"
                }
                .to_string(),
            ),
            Facet::Node => Some(self.machine.clone()).filter(|s| !s.is_empty()),
            Facet::Model => Some(self.model.id.clone()),
            _ => None,
        }
    }
}

impl Item for Unit {
    fn key(&self) -> String {
        format!("{}/{}", self.key, self.label)
    }
    fn name(&self) -> &str {
        &self.label
    }
    fn fields(&self) -> Vec<String> {
        vec![
            self.label.clone(),
            self.spec.os.clone(),
            self.spec.arch.clone(),
            gpu_name(&self.spec),
            self.metrics.model.clone().unwrap_or_default(),
        ]
    }
    fn rank(&self) -> u8 {
        u8::from(!(self.local || self.online))
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        match facet {
            Facet::Status => Some(
                if self.local || self.online {
                    "online"
                } else {
                    "offline"
                }
                .to_string(),
            ),
            Facet::Node => Some(self.label.clone()),
            Facet::Model => self.metrics.model.clone(),
            Facet::Org => self.account.clone(),
        }
    }
}

impl Item for AgentRow {
    fn key(&self) -> String {
        match self {
            AgentRow::Agent(s) => format!("agent:{}:{}", s.account, s.id),
            AgentRow::GpuRun(r) => format!("gpu:{}:{}", r.account, r.id),
        }
    }
    fn name(&self) -> &str {
        match self {
            AgentRow::Agent(s) => {
                if !s.agent.is_empty() {
                    &s.agent
                } else {
                    &s.id
                }
            }
            AgentRow::GpuRun(r) => &r.id,
        }
    }
    fn fields(&self) -> Vec<String> {
        match self {
            AgentRow::Agent(s) => vec![
                s.agent.clone(),
                s.title.clone(),
                s.host.clone(),
                s.account.clone(),
                s.status.clone(),
                s.id.clone(),
                s.kind.clone(),
                s.mode.clone(),
                s.sandbox.clone(),
            ],
            AgentRow::GpuRun(r) => vec![
                r.id.clone(),
                r.gpu.clone(),
                r.host.clone(),
                r.account.clone(),
                r.status.clone(),
                r.zoo_family.clone(),
                r.study_id.clone(),
                r.run_type.clone(),
            ],
        }
    }
    fn rank(&self) -> u8 {
        if self.is_unhealthy() {
            0
        } else if self.is_active() {
            1
        } else if self.is_finished() {
            3
        } else {
            2
        }
    }
    fn done(&self) -> bool {
        self.is_finished()
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        let real = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        match (self, facet) {
            (row, Facet::Status) => real(row.status_display()),
            (row, Facet::Org) => real(row.account_display()),
            (row, Facet::Node) => real(row.host_display()),
            (AgentRow::Agent(s), Facet::Model) => real(&s.agent),
            (AgentRow::GpuRun(r), Facet::Model) => {
                real(&r.zoo_family).or_else(|| real(&r.run_type))
            }
        }
    }
}

impl Item for FactoryRun {
    fn key(&self) -> String {
        format!("{}/{}/#{}", self.org, self.repo, self.id)
    }
    fn name(&self) -> &str {
        if !self.repo.is_empty() {
            &self.repo
        } else {
            &self.workflow
        }
    }
    fn fields(&self) -> Vec<String> {
        vec![
            self.repo_slug(),
            self.verdict.clone(),
            format!("#{}", self.id),
            self.workflow.clone(),
            self.branch.clone(),
            self.sha.clone(),
            self.title.clone(),
            self.actor.clone(),
        ]
    }
    fn rank(&self) -> u8 {
        if self.is_failed() {
            0
        } else if self.is_active() {
            1
        } else {
            2
        }
    }
    fn done(&self) -> bool {
        // Keep completed CI runs visible in the Factory view without hiding after GRACE.
        false
    }
    fn facet(&self, facet: Facet) -> Option<String> {
        let real = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        match facet {
            Facet::Status => real(&self.verdict),
            Facet::Org => real(&self.org),
            Facet::Node => real(&self.repo_slug()),
            Facet::Model => real(&self.branch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Row {
        name: &'static str,
        status: &'static str,
        bad: bool,
    }

    fn row(name: &'static str, status: &'static str) -> Row {
        Row {
            name,
            status,
            bad: false,
        }
    }

    impl Item for Row {
        fn key(&self) -> String {
            self.name.to_string()
        }
        fn name(&self) -> &str {
            self.name
        }
        fn fields(&self) -> Vec<String> {
            vec![self.name.to_string(), self.status.to_string()]
        }
        fn rank(&self) -> u8 {
            u8::from(!self.bad)
        }
        fn done(&self) -> bool {
            finished(self.status)
        }
        fn facet(&self, facet: Facet) -> Option<String> {
            (facet == Facet::Status).then(|| self.status.to_string())
        }
    }

    fn plain(rows: &[Row]) -> impl Iterator<Item = (&Row, Option<Instant>)> {
        rows.iter().map(|r| (r, None))
    }

    fn names(rows: &[Row], s: &Slice) -> Vec<&'static str> {
        s.ids.iter().map(|&i| rows[i].name).collect()
    }

    fn lens(q: &str) -> Lens {
        Lens {
            query: q.into(),
            ..Lens::default()
        }
    }

    #[test]
    fn a_search_keeps_the_matches_best_first_and_counts_what_it_left() {
        let rows = [
            row("sql-0", "Running"),
            row("agate-1", "Running"),
            row("gateway", "Running"),
            row("hanzo/gateway-1", "Running"),
        ];
        let s = narrow(plain(&rows), &lens("gate"), Instant::now());
        assert_eq!(names(&rows, &s), ["gateway", "hanzo/gateway-1", "agate-1"]);
        assert_eq!((s.ids.len(), s.total, s.hidden), (3, 4, 0));
        assert_eq!(tag(&lens("gate"), &s), " · /gate 3/4");
    }

    #[test]
    fn no_search_keeps_the_sources_order_and_the_sorts_reorder_it() {
        let mut rows = [
            row("b", "Running"),
            row("C", "Running"),
            row("a", "Pending"),
        ];
        rows[1].bad = true;
        let now = Instant::now();
        let natural = narrow(plain(&rows), &Lens::default(), now);
        assert_eq!(names(&rows, &natural), ["b", "C", "a"]);
        let by_name = narrow(
            plain(&rows),
            &Lens {
                sort: Sort::Name,
                ..Lens::default()
            },
            now,
        );
        assert_eq!(names(&rows, &by_name), ["a", "b", "C"]);
        let by_state = narrow(
            plain(&rows),
            &Lens {
                sort: Sort::State,
                ..Lens::default()
            },
            now,
        );
        assert_eq!(
            names(&rows, &by_state),
            ["C", "b", "a"],
            "unhealthy first, then the source's order"
        );
        assert_eq!(Sort::Natural.next().next().next(), Sort::Natural);
    }

    #[test]
    fn a_facet_keeps_the_rows_that_have_that_value_and_drops_those_without_it() {
        let rows = [
            row("a", "Running"),
            row("b", "Pending"),
            row("c", "running"),
        ];
        let mut l = Lens::default();
        l.set_facet(Facet::Status, Some("Running".into()));
        let s = narrow(plain(&rows), &l, Instant::now());
        assert_eq!(names(&rows, &s), ["a", "c"], "case does not matter");
        assert_eq!(tag(&l, &s), " · status=Running");
        let mut l = Lens::default();
        l.set_facet(Facet::Node, Some("evo".into()));
        let s = narrow(plain(&rows), &l, Instant::now());
        assert!(s.ids.is_empty(), "a row with no node is not on evo");
        assert!(l.narrows());
        assert_eq!(values(rows.iter(), Facet::Status), ["Pending", "Running"]);
    }

    #[test]
    fn a_finished_row_is_shown_done_then_leaves_for_the_history() {
        let t0 = Instant::now();
        let mut ledger: Ledger<Row> = Ledger::default();
        ledger.observe(t0, vec![row("job", "Running"), row("web", "Running")]);
        ledger.observe(
            t0 + Duration::from_secs(5),
            vec![row("job", "Completed"), row("web", "Running")],
        );
        let soon = t0 + Duration::from_secs(30);
        let s = narrow(
            ledger.entries.iter().map(|e| (&e.row, e.done_since)),
            &Lens::default(),
            soon,
        );
        assert_eq!(s.ids.len(), 2);
        assert_eq!(
            s.done,
            [false, true],
            "the finished row sinks and is marked"
        );
        let later = t0 + Duration::from_secs(5) + GRACE + Duration::from_secs(1);
        let s = narrow(
            ledger.entries.iter().map(|e| (&e.row, e.done_since)),
            &Lens::default(),
            later,
        );
        assert_eq!(s.ids.len(), 1);
        assert_eq!(
            s.hidden, 1,
            "it left the active view, and the title says so"
        );
        assert_eq!(tag(&Lens::default(), &s), " · 1 done hidden (t)");
        let history = Lens {
            history: true,
            ..Lens::default()
        };
        let s = narrow(
            ledger.entries.iter().map(|e| (&e.row, e.done_since)),
            &history,
            later,
        );
        assert_eq!(s.ids.len(), 2);
        assert_eq!((s.hidden, tag(&history, &s).as_str()), (0, " · history"));
    }

    #[test]
    fn a_row_the_source_stops_reporting_stays_as_the_last_it_said() {
        let t0 = Instant::now();
        let mut ledger: Ledger<Row> = Ledger::default();
        ledger.observe(t0, vec![row("a", "Running"), row("b", "Running")]);
        let t1 = t0 + Duration::from_secs(10);
        ledger.observe(t1, vec![row("a", "Running")]);
        assert_eq!(ledger.entries.len(), 2, "b did not vanish");
        let s = narrow(
            ledger.entries.iter().map(|e| (&e.row, e.done_since)),
            &Lens::default(),
            t1,
        );
        assert_eq!((s.ids.len(), s.done.clone()), (2, vec![false, true]));
        // The time it went missing is when it began to count as finished, not each refresh.
        ledger.observe(t1 + Duration::from_secs(20), vec![row("a", "Running")]);
        assert_eq!(ledger.entries[1].done_since, Some(t1));
    }

    #[test]
    fn a_finished_row_that_runs_again_is_active_and_the_history_is_bounded() {
        let t0 = Instant::now();
        let mut ledger: Ledger<Row> = Ledger::default();
        ledger.observe(t0, vec![row("job", "Completed")]);
        assert!(ledger.entries[0].done_since.is_some());
        ledger.observe(t0 + Duration::from_secs(1), vec![row("job", "Running")]);
        assert!(ledger.entries[0].done_since.is_none());
        // Gone for longer than the history keeps: only then does it leave.
        ledger.observe(t0 + Duration::from_secs(2), vec![]);
        assert_eq!(ledger.entries.len(), 1);
        ledger.observe(
            t0 + Duration::from_secs(2) + KEEP + Duration::from_secs(1),
            vec![],
        );
        assert!(ledger.entries.is_empty());
        let many: Vec<Row> = (0..300)
            .map(|i| Row {
                name: Box::leak(format!("j{i}").into_boxed_str()),
                status: "Completed",
                bad: false,
            })
            .collect();
        ledger.observe(t0, many);
        assert_eq!(ledger.entries.len(), KEEP_MAX);
    }

    #[test]
    fn matched_characters_are_cut_into_bright_runs() {
        let base = Style::default().fg(Color::Gray);
        let spans = lit("gateway", &[0, 4], base);
        let text: Vec<&str> = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, ["g", "ate", "w", "ay"]);
        assert_eq!(spans[0].style.fg, Some(Color::Yellow));
        assert_eq!(spans[1].style, base);
        assert_eq!(lit("plain", &[], base).len(), 1);
    }

    #[test]
    fn terminal_words_finish_a_row_and_attention_words_do_not() {
        for s in ["Completed", "succeeded", "Terminated", "Stopped", "exited"] {
            assert!(finished(s), "{s}");
        }
        for s in [
            "Running",
            "Error",
            "Failed",
            "CrashLoopBackOff",
            "Pending",
            "",
        ] {
            assert!(!finished(s), "{s}");
        }
    }
}
