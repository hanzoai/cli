//! The detail drawer: everything the console knows of the row under the cursor,
//! beside the list, from the same data the lists draw. What a source did not say is
//! `—`, never a zero; what is still being read says so, and what could not be read
//! says why.

use super::app::Subject;
use super::providers::cloud::AgentRow;
use crate::commands::up::compute::{self, Board, Unit, BORDER_FOCUS, RAISED, RAISED_BORDER};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::time::Instant;

/// Below this many columns the drawer takes the whole body.
const SIDE_MIN: u16 = 100;

/// The drawer's own state: how far it is scrolled, whether it has the keys, and
/// whether it fills the whole body, which a narrow terminal makes it do.
#[derive(Debug, Clone, Default)]
pub(super) struct Drawer {
    pub scroll: u16,
    pub focused: bool,
    pub full: bool,
}

/// What a row's long-form reading is now.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Body {
    /// This kind of row has none.
    None,
    Loading,
    Text(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Detail {
    pub kind: &'static str,
    pub title: String,
    /// How fresh it is: `read 4s ago`, `sampled live`, `no reading yet`.
    pub stamp: String,
    /// A field the source did not state is `None` and reads `—`.
    pub fields: Vec<(&'static str, Option<String>)>,
    pub body: Body,
}

/// Where the drawer sits in a body: down the right side, or over all of it on a
/// narrow terminal.
pub(super) fn rect(body: Rect) -> Rect {
    if body.width < SIDE_MIN {
        return body;
    }
    let w = (body.width * 2 / 5).clamp(44, body.width.saturating_sub(40));
    Rect::new(body.right() - w, body.y, w, body.height)
}

fn field<V: ToString>(name: &'static str, value: Option<V>) -> (&'static str, Option<String>) {
    (name, value.map(|v| v.to_string()).filter(|v| !v.is_empty()))
}

fn pct(v: Option<f64>) -> Option<String> {
    v.filter(|v| v.is_finite()).map(|v| format!("{v:.0}%"))
}

/// How long ago, in the words a stamp uses.
pub(super) fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 90 => format!("{s}s ago"),
        s => format!("{} ago", compute::age(s)),
    }
}

/// When a cluster list was last read, as the stamp says it.
fn read(at: Option<Instant>) -> String {
    match at {
        Some(t) => format!("read {}", ago(t.elapsed().as_secs() as i64)),
        None => "no reading yet".to_string(),
    }
}

fn unit_stamp(u: &Unit) -> String {
    match (u.local, u.at) {
        (true, _) => "this machine, sampled live".to_string(),
        (false, Some(at)) => format!("reading from {}", ago(compute::now() - at)),
        (false, None) => "no reading yet".to_string(),
    }
}

fn machine(u: &Unit, board: &Board) -> Vec<(&'static str, Option<String>)> {
    let (s, m) = (&u.spec, &u.metrics);
    let state = match (u.local, u.online, u.at) {
        (true, _, _) => "this machine".to_string(),
        (false, true, _) => "online".to_string(),
        (false, false, Some(at)) => {
            format!("offline · seen {}", ago(compute::now() - at))
        }
        (false, false, None) => "offline".to_string(),
    };
    let read = u.local || (u.online && u.beat);
    let gpus = !s.gpus.is_empty();
    // The OS's name for it is worth a row only when it is not the registered one.
    let host = (!u.host.is_empty() && !u.host.eq_ignore_ascii_case(&u.label))
        .then(|| field("host", Some(u.host.clone())));
    let mut rows: Vec<(&'static str, Option<String>)> = vec![
        field("name", Some(u.label.clone())),
        field("state", Some(state)),
        field(
            "platform",
            (!s.os.is_empty()).then(|| {
                format!(
                    "{}/{} · {} cpu · {}",
                    s.os,
                    s.arch,
                    u.logical_cpus(),
                    compute::gib(s.memory)
                )
            }),
        ),
        field("gpu", gpus.then(|| compute::gpu_name(s))),
        field("load", read.then(|| format!("{:.1}", m.load1))),
        field("cpu", pct(m.cpu_util.filter(|_| read).map(|c| c * 100.0))),
        field(
            "gpu util",
            pct((read && gpus).then_some(m.gpu_util * 100.0)),
        ),
        field("memory", pct(compute::mem_pct(s, m).filter(|_| read))),
        field(
            "gpu temp",
            m.gpu_temp.filter(|_| read).map(|t| format!("{t:.0}°C")),
        ),
        field("serving", m.model.clone()),
        field(
            "decode",
            m.decode
                .filter(|_| read)
                .map(|d| format!("{} tok/s", compute::tokens(d))),
        ),
        field(
            "capacity",
            board.caps.get(&u.host.to_lowercase()).map(|c| c.held()),
        ),
        field("record", u.record.clone()),
        field("account", u.account.clone()),
    ];
    if let Some(h) = host {
        rows.insert(1, h);
    }
    rows
}

fn model(u: &Unit, m: &compute::ModelRow) -> Vec<(&'static str, Option<String>)> {
    let serving = u.metrics.model.as_deref().map(compute::canonical_model_id);
    let live = serving.as_deref() == Some(m.id.as_str());
    let met = &u.metrics;
    vec![
        field("model", Some(m.id.clone())),
        field("machine", Some(u.label.clone())),
        field(
            "state",
            Some(match (m.loaded, m.port) {
                (true, Some(p)) => format!("loaded on :{p}"),
                (true, None) => "loaded".to_string(),
                (false, _) => "on disk".to_string(),
            }),
        ),
        field("size", m.size_gib.map(|g| format!("{g:.1} GiB"))),
        field(
            "decode",
            met.decode
                .filter(|_| live)
                .map(|d| format!("{} tok/s", compute::tokens(d))),
        ),
        field(
            "prefill",
            met.prefill
                .filter(|_| live)
                .map(|d| format!("{} tok/s", compute::tokens(d))),
        ),
        field("ttft", met.ttft.filter(|_| live).map(compute::seconds)),
        field("running", met.running.filter(|_| live)),
        field("waiting", met.waiting.filter(|_| live)),
        field(
            "kv cache",
            pct(met.kv_cache.filter(|_| live).map(|k| k * 100.0)),
        ),
    ]
}

/// The drawer's reading of `subject`, from what the board and the lists hold now.
/// `read_at` is when the cluster lists were last read; `body` the row's long form.
pub(super) fn detail(
    subject: &Subject,
    board: &Board,
    read_at: Option<Instant>,
    body: Body,
) -> Detail {
    match subject {
        Subject::Machine(u) => Detail {
            kind: "machine",
            title: u.label.clone(),
            stamp: unit_stamp(u),
            fields: machine(u, board),
            body: Body::None,
        },
        Subject::Model(u, m) => Detail {
            kind: "model",
            title: m.id.clone(),
            stamp: unit_stamp(u),
            fields: model(u, m),
            body: Body::None,
        },
        Subject::Work(w) => Detail {
            kind: "workload",
            title: w.name.clone(),
            stamp: read(read_at),
            fields: vec![
                field("name", Some(w.name.clone())),
                field("kind", Some(w.kind.clone())),
                field("host", Some(w.host.clone())),
                field("status", Some(w.status.clone())),
                field("cpu", Some(format!("{:.1}%", w.cpu))),
                field("memory", Some(format!("{:.1}%", w.mem))),
            ],
            body: Body::None,
        },
        Subject::Service(w) => Detail {
            kind: "service",
            title: w.name.clone(),
            stamp: read(read_at),
            fields: vec![
                field("name", Some(w.name.clone())),
                field("runtime", Some(w.runtime.label())),
                field("host", Some(w.host.clone())),
                field("pid", w.pid),
                field("status", Some(w.status.clone())),
                field("cpu", Some(format!("{:.1}%", w.cpu_pct))),
                field("memory", Some(format!("{:.1}%", w.mem_pct))),
                field("detail", Some(w.detail.clone())),
            ],
            body: Body::None,
        },
        Subject::Row(r) => Detail {
            kind: r.kind.title(),
            title: if r.namespace.is_empty() {
                r.name.clone()
            } else {
                format!("{}/{}", r.namespace, r.name)
            },
            stamp: read(read_at),
            fields: vec![
                field("name", Some(r.name.clone())),
                field("namespace", Some(r.namespace.clone())),
                field("ready", Some(r.ready.clone())),
                field("status", Some(r.status.clone())),
                field("restarts", Some(r.restarts)),
                field("node", Some(r.node.clone()).filter(|n| n != "-")),
                field("age", Some(r.age.clone())),
                field("detail", Some(r.detail.clone())),
                field("owner", Some(r.owner.clone())),
            ],
            body,
        },
        Subject::Agent(AgentRow::Agent(s)) => Detail {
            kind: if s.local { "local agent" } else { "agent" },
            title: if s.title.is_empty() {
                s.agent.clone()
            } else {
                s.title.clone()
            },
            stamp: if s.local {
                "local process".to_string()
            } else {
                read(read_at)
            },
            fields: vec![
                field("id", Some(s.id.clone())),
                field("parent", Some(s.parent_session_id.clone())),
                field("machine", Some(s.host.clone())),
                field("account", Some(s.account.clone())),
                field("agent", Some(s.agent.clone())),
                field("actor", Some(s.actor.clone())),
                field("status", Some(s.status.clone())),
                field(
                    "gpu",
                    if s.gpu.is_empty() {
                        Some("—".to_string())
                    } else if s.gpu_stale && !s.gpu.contains("stale") {
                        Some(format!("{} (stale)", s.gpu))
                    } else {
                        Some(s.gpu.clone())
                    },
                ),
                field("repo", Some(s.repo.clone())),
                field("branch", Some(s.branch.clone())),
                field("pr", Some(s.pr.clone())),
                field("mode", Some(s.mode.clone())),
                field("title", Some(s.title.clone())),
                field("last_event", Some(s.last_event.clone())),
                field("progress", Some(s.progress.clone())),
                field("error", Some(s.error.clone())),
                field("pid", s.pid),
                field("cpu", s.cpu_pct.map(|c| format!("{c:.1}%"))),
                field("memory", s.mem_pct.map(|m| format!("{m:.1}%"))),
                field("started", Some(s.started_at.clone())),
                field("updated", Some(s.updated_at.clone())),
            ],
            body: Body::None,
        },
        Subject::Agent(AgentRow::GpuRun(r)) => Detail {
            kind: "gpu job",
            title: r.id.clone(),
            stamp: read(read_at),
            fields: vec![
                field("id", Some(r.id.clone())),
                field("status", Some(r.status.clone())),
                field("host", Some(r.host.clone())),
                field("gpu", Some(r.gpu.clone())),
                field("gpu id", Some(r.gpu_id.clone())),
                field("account", Some(r.account.clone())),
                field("type", Some(r.run_type.clone())),
                field("attempt", (r.attempt > 0).then_some(r.attempt)),
                field("zoo family", Some(r.zoo_family.clone())),
                field("study", Some(r.study_id.clone())),
                field("created", Some(r.created_at.clone())),
            ],
            body: Body::None,
        },
        Subject::Factory(r) => Detail {
            kind: "ci run",
            title: format!("{} #{}", r.repo_slug(), r.id),
            stamp: read(read_at),
            fields: vec![
                field("repo", Some(r.repo_slug())),
                field("run", Some(format!("#{}", r.id))),
                field("verdict", Some(r.verdict.clone())),
                field("status", Some(r.status.clone())),
                field("conclusion", Some(r.conclusion.clone())),
                field("workflow", Some(r.workflow.clone())),
                field("branch", Some(r.branch.clone())),
                field("sha", Some(r.sha.clone())),
                field("actor", Some(r.actor.clone())),
                field("started", Some(r.started_at.clone())),
                field("ended", Some(r.ended_at.clone())),
                field("title", Some(r.title.clone())),
                field("url", Some(r.url.clone())),
            ],
            body: Body::None,
        },
    }
}

impl Detail {
    /// What the drawer says when the list under it has no row to read.
    pub(super) fn nothing() -> Detail {
        Detail {
            kind: "detail",
            title: "nothing selected".to_string(),
            stamp: String::new(),
            fields: Vec::new(),
            body: Body::None,
        }
    }

    /// The drawer's lines, wrapped by the paragraph that draws them.
    fn lines(&self, spin: &str) -> Vec<Line<'static>> {
        let dim = Style::default().fg(Color::DarkGray);
        let plain = Style::default().fg(Color::Gray);
        let mut out = vec![
            Line::from(Span::styled(self.stamp.clone(), dim)),
            Line::default(),
        ];
        for (name, value) in &self.fields {
            out.push(Line::from(vec![
                Span::styled(format!("{name:<11} "), dim),
                match value {
                    Some(v) => Span::styled(v.clone(), plain),
                    None => Span::styled("—", dim),
                },
            ]));
        }
        match &self.body {
            Body::None => {}
            Body::Loading => {
                out.push(Line::default());
                out.push(Line::from(Span::styled(format!("{spin} reading…"), dim)));
            }
            Body::Failed(why) => {
                out.push(Line::default());
                out.push(Line::from(Span::styled(
                    format!("could not read: {}", why.lines().next().unwrap_or("")),
                    Style::default().fg(Color::Yellow),
                )));
            }
            Body::Text(text) => {
                out.push(Line::default());
                out.push(Line::from(Span::styled("── describe ──", dim)));
                out.extend(
                    text.lines()
                        .map(|l| Line::from(Span::styled(l.to_string(), plain))),
                );
            }
        }
        out
    }
}

/// The rows a wrapped line takes in `width` columns.
fn height(lines: &[Line], width: u16) -> usize {
    lines
        .iter()
        .map(|l| (l.width().max(1)).div_ceil(width.max(1) as usize))
        .sum()
}

/// Draws the drawer over `area`, keeping its scroll inside what it holds.
pub(super) fn draw(f: &mut Frame, area: Rect, d: &mut Drawer, detail: &Detail, spin: &str) {
    f.render_widget(Clear, area);
    let border = if d.focused {
        BORDER_FOCUS
    } else {
        RAISED_BORDER
    };
    let block = Block::default()
        .title(format!(" {} {} ", detail.kind, detail.title))
        .title_style(Style::default().fg(Color::Gray).add_modifier(if d.focused {
            Modifier::BOLD
        } else {
            Modifier::empty()
        }))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .style(Style::default().bg(RAISED));
    let inner = block.inner(area);
    let lines = detail.lines(spin);
    let most = height(&lines, inner.width).saturating_sub(inner.height as usize);
    d.scroll = d.scroll.min(most as u16);
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((d.scroll, 0))
            .wrap(Wrap { trim: false }),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::console::providers::kubernetes::{ResourceKind, ResourceRow};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn pod() -> ResourceRow {
        ResourceRow {
            kind: ResourceKind::Pods,
            namespace: "hanzo".into(),
            name: "gateway-1".into(),
            ready: "1/1".into(),
            status: "Running".into(),
            restarts: 0,
            node: "dgx".into(),
            age: "3d".into(),
            detail: "10.0.0.7".into(),
            unhealthy: false,
            owner: String::new(),
            uid: String::new(),
            containers: Vec::new(),
        }
    }

    fn shown(d: &mut Drawer, detail: &Detail, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, f.area(), d, detail, "⠋")).unwrap();
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_wide_body_gives_the_drawer_its_right_side_and_a_narrow_one_all_of_it() {
        let wide = Rect::new(0, 3, 160, 40);
        let r = rect(wide);
        assert_eq!((r.right(), r.y, r.height), (160, 3, 40));
        assert!(r.width >= 44 && r.width <= 70, "{r:?}");
        let narrow = Rect::new(0, 3, 80, 20);
        assert_eq!(rect(narrow), narrow);
    }

    #[test]
    fn a_field_the_source_did_not_state_reads_absent_never_zero() {
        let d = detail(&Subject::Row(pod()), &Board::default(), None, Body::None);
        assert_eq!(d.stamp, "no reading yet");
        let mut u = Drawer::default();
        let text = shown(&mut u, &d, 60, 20);
        assert!(
            text.contains("gateway-1") && text.contains("10.0.0.7"),
            "{text}"
        );
        let owner = text.lines().find(|l| l.contains("owner")).unwrap();
        assert!(owner.contains('—'), "{owner}");
        // A machine nobody has heard from has no load, no cpu and no memory: all absent.
        let unit = Unit {
            label: "van".into(),
            host: "van".into(),
            ..Default::default()
        };
        let d = detail(&Subject::Machine(unit), &Board::default(), None, Body::None);
        let text = shown(&mut Drawer::default(), &d, 60, 24);
        for name in ["load", "cpu", "memory", "gpu util"] {
            let line = text
                .lines()
                .find(|l| l.contains(name))
                .unwrap_or_else(|| panic!("{name}:\n{text}"));
            assert!(line.contains('—') && !line.contains('0'), "{name}: {line}");
        }
        assert!(text.contains("no reading yet"), "{text}");
    }

    #[test]
    fn what_is_being_read_says_so_and_what_failed_says_why() {
        let row = Subject::Row(pod());
        let board = Board::default();
        let loading = detail(&row, &board, Some(Instant::now()), Body::Loading);
        let text = shown(&mut Drawer::default(), &loading, 60, 24);
        assert!(
            text.contains("⠋ reading…") && text.contains("read 0s ago"),
            "{text}"
        );
        let failed = detail(
            &row,
            &board,
            None,
            Body::Failed("HTTP 403\nforbidden".into()),
        );
        let text = shown(&mut Drawer::default(), &failed, 60, 24);
        assert!(
            text.contains("could not read: HTTP 403") && !text.contains("forbidden"),
            "{text}"
        );
        let done = detail(
            &row,
            &board,
            None,
            Body::Text("Name: gateway-1\nNode: dgx".into()),
        );
        let text = shown(&mut Drawer::default(), &done, 60, 24);
        assert!(
            text.contains("── describe ──") && text.contains("Node: dgx"),
            "{text}"
        );
    }

    #[test]
    fn the_scroll_stops_at_the_end_of_what_the_drawer_holds() {
        let long = Body::Text(
            (0..80)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let d = detail(&Subject::Row(pod()), &Board::default(), None, long);
        let mut state = Drawer {
            scroll: 5000,
            focused: true,
            ..Drawer::default()
        };
        let text = shown(&mut state, &d, 60, 20);
        assert!(text.contains("line 79"), "{text}");
        assert!(state.scroll < 200, "{}", state.scroll);
        state.scroll = 0;
        assert!(shown(&mut state, &d, 60, 20).contains("gateway-1"));
    }
}
