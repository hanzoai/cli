//! What may reach the terminal. A cluster names its own things and says what it
//! likes in logs, events, annotations and error messages. A character of that
//! text that the terminal reads as a command (an escape sequence, a control
//! character, a bidirectional override that reorders what is shown) must never
//! get there, and ratatui writes the text of a `Span` or a `Paragraph` into the
//! frame as it is.
//!
//! The text is cleaned once where it lands in the console (`Landed`, and the
//! status line), and the finished frame is scrubbed once more before it is
//! flushed, so what was drawn from anything else is clean too.

use super::providers::cloud::CloudSnapshot;
use super::providers::kubernetes::{ClusterHealth, ResourceRow};
use super::providers::workloads::{CensusSnapshot, UnifiedWorkload};
use ratatui::buffer::Buffer;

/// What a tab becomes: tabs are not a column, so a line of cells keeps its shape.
const TAB: &str = "    ";

/// A character the terminal could take as a command, or that reorders what is
/// shown: C0, DEL and C1 controls, and the bidirectional marks and overrides.
fn hostile(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// Text with its line breaks kept: a log, a describe, a YAML.
pub(super) fn text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str(TAB),
            c if hostile(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Text for one line: a name, a status, a cell. A line break is a space.
pub(super) fn line(s: &str) -> String {
    text(s).replace('\n', " ")
}

/// Whether `line` would change `s`.
pub(super) fn dirty(s: &str) -> bool {
    s.chars().any(|c| c == '\n' || c == '\t' || hostile(c))
}

fn tidy(s: &mut String) {
    if dirty(s) {
        *s = line(s);
    }
}

pub(super) fn row(r: &mut ResourceRow) {
    for s in [
        &mut r.namespace,
        &mut r.name,
        &mut r.ready,
        &mut r.status,
        &mut r.node,
        &mut r.age,
        &mut r.detail,
        &mut r.owner,
    ] {
        tidy(s);
    }
}

pub(super) fn rows(mut rows: Vec<ResourceRow>) -> Vec<ResourceRow> {
    rows.iter_mut().for_each(row);
    rows
}

fn workload(w: &mut UnifiedWorkload) {
    for s in [&mut w.name, &mut w.host, &mut w.status, &mut w.detail] {
        tidy(s);
    }
}

pub(super) fn census(c: &mut CensusSnapshot) {
    tidy(&mut c.hostname);
    c.workloads.iter_mut().for_each(workload);
    c.agents.iter_mut().for_each(workload);
    for s in c
        .embedded_plugins
        .iter_mut()
        .chain(c.standalone_legacy_plugins.iter_mut())
        .chain(c.cloud_version.iter_mut())
        .chain(c.cloud_revision.iter_mut())
    {
        tidy(s);
    }
    for a in &mut c.anomalies {
        tidy(&mut a.title);
        a.evidence = text(&a.evidence);
        a.remediation = text(&a.remediation);
    }
}

pub(super) fn health(h: ClusterHealth) -> ClusterHealth {
    match h {
        ClusterHealth::Connected => ClusterHealth::Connected,
        ClusterHealth::Degraded(s) => ClusterHealth::Degraded(line(&s)),
        ClusterHealth::Unauthorized(s) => ClusterHealth::Unauthorized(line(&s)),
        ClusterHealth::Offline(s) => ClusterHealth::Offline(line(&s)),
    }
}

pub(super) fn cloud(snap: &mut CloudSnapshot) {
    for a in &mut snap.agents {
        for s in [
            &mut a.id,
            &mut a.parent_session_id,
            &mut a.root_session_id,
            &mut a.account,
            &mut a.actor,
            &mut a.agent,
            &mut a.host,
            &mut a.gpu,
            &mut a.status,
            &mut a.title,
            &mut a.repo,
            &mut a.branch,
            &mut a.pr,
            &mut a.last_event,
            &mut a.progress,
            &mut a.error,
            &mut a.started_at,
            &mut a.updated_at,
            &mut a.kind,
            &mut a.mode,
            &mut a.sandbox,
        ] {
            tidy(s);
        }
    }
    for g in &mut snap.gpus {
        for s in [
            &mut g.id,
            &mut g.name,
            &mut g.device_id,
            &mut g.device_name,
            &mut g.backend,
            &mut g.status,
            &mut g.last_seen,
        ] {
            tidy(s);
        }
    }
    for r in &mut snap.gpu_runs {
        for s in [
            &mut r.id,
            &mut r.status,
            &mut r.gpu,
            &mut r.gpu_id,
            &mut r.host,
            &mut r.zoo_family,
            &mut r.study_id,
            &mut r.run_type,
            &mut r.created_at,
            &mut r.account,
        ] {
            tidy(s);
        }
    }
    for r in &mut snap.factory.runs {
        for s in [
            &mut r.org,
            &mut r.repo,
            &mut r.workflow,
            &mut r.branch,
            &mut r.sha,
            &mut r.status,
            &mut r.conclusion,
            &mut r.verdict,
            &mut r.title,
            &mut r.actor,
            &mut r.url,
            &mut r.started_at,
            &mut r.ended_at,
        ] {
            tidy(s);
        }
    }
    for p in &mut snap.factory.pools {
        tidy(&mut p.pool);
    }
    if let Some(ref mut f) = snap.factory.runners_fault {
        tidy(f);
    }
    if let Some(ref mut t) = snap.factory.fetched_at {
        tidy(t);
    }
    if let Some(ref mut e) = snap.factory.error {
        tidy(e);
    }
    for e in &mut snap.errors {
        tidy(e);
    }
}

/// The frame as it will be flushed: a cell that holds a control character shows
/// a space instead. This is the last stop for text that no other path cleaned.
pub(super) fn scrub(buf: &mut Buffer) {
    for cell in buf.content.iter_mut() {
        if cell.symbol().chars().any(hostile) {
            cell.set_symbol(" ");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::text::Span;
    use ratatui::widgets::{Paragraph, Widget};

    #[test]
    fn controls_are_dropped_tabs_are_spaces_and_line_breaks_stay_in_text() {
        assert_eq!(text("a\x1b[2Jb"), "a[2Jb", "the escape is gone");
        assert_eq!(
            text("a\x1b]52;c;ZXZpbA==\x07b"),
            "a]52;c;ZXZpbA==b",
            "OSC 52 and BEL"
        );
        assert_eq!(
            text("a\u{9b}31mb\u{9d}c\u{90}d"),
            "a31mbcd",
            "C1 CSI, OSC and DCS"
        );
        assert_eq!(text("a\x7fb\x00c\rd"), "abcd", "DEL, NUL, CR");
        assert_eq!(text("a\tb"), "a    b");
        assert_eq!(text("one\ntwo"), "one\ntwo");
        assert_eq!(
            text("e\u{301} 日本 🙂"),
            "e\u{301} 日本 🙂",
            "letters of every script stay"
        );
        assert_eq!(
            text("a\u{202e}b\u{2066}c\u{200f}d"),
            "abcd",
            "bidirectional overrides"
        );
    }

    #[test]
    fn a_line_has_no_line_break_and_dirty_says_when_it_changes() {
        assert_eq!(line("one\ntwo\x1b"), "one two");
        assert!(dirty("a\x1b") && dirty("a\n") && dirty("a\t") && dirty("a\u{85}"));
        assert!(!dirty("a plain line — with 日本"));
    }

    #[test]
    fn a_row_and_a_census_are_clean_in_every_field() {
        let mut r = ResourceRow {
            kind: super::super::providers::kubernetes::ResourceKind::Pods,
            namespace: "ns\x1b[2J".into(),
            name: "pod\x07".into(),
            ready: "1/1\x1b".into(),
            status: "Run\x1bning".into(),
            restarts: 0,
            node: "n\u{9b}".into(),
            age: "1d\t".into(),
            detail: "http://x\x1b]0;t\x07".into(),
            unhealthy: false,
            owner: "o\n".into(),
            uid: String::new(),
            containers: Vec::new(),
        };
        row(&mut r);
        for s in [
            &r.namespace,
            &r.name,
            &r.ready,
            &r.status,
            &r.node,
            &r.age,
            &r.detail,
            &r.owner,
        ] {
            assert!(!dirty(s), "{s:?}");
        }
        assert_eq!(r.detail, "http://x]0;t");
        let mut c = CensusSnapshot {
            hostname: "h\x1b".into(),
            agents: vec![UnifiedWorkload {
                name: "claude\x1b[31m".into(),
                runtime: super::super::providers::workloads::WorkloadRuntime::Agent,
                host: "ra\x07".into(),
                pid: Some(42),
                ppid: None,
                status: "run\nning".into(),
                cpu_pct: 0.0,
                mem_pct: 0.0,
                detail: "cmd\u{202e}arg".into(),
                unhealthy: false,
            }],
            embedded_plugins: vec!["p\x1b".into()],
            cloud_version: Some("v\x1b".into()),
            ..CensusSnapshot::default()
        };
        census(&mut c);
        assert!(!dirty(&c.hostname) && !dirty(&c.embedded_plugins[0]));
        assert_eq!(c.agents[0].name, "claude[31m");
        assert_eq!(c.agents[0].host, "ra");
        assert_eq!(c.agents[0].status, "run ning");
        assert_eq!(c.agents[0].detail, "cmdarg");
        assert_eq!(c.cloud_version.as_deref(), Some("v"));
        assert!(
            matches!(health(ClusterHealth::Offline("no\x1b".into())), ClusterHealth::Offline(s) if s == "no")
        );
    }

    #[test]
    fn the_scrub_leaves_no_control_character_in_a_frame() {
        let area = Rect::new(0, 0, 20, 2);
        let mut buf = Buffer::empty(area);
        Paragraph::new(vec![
            Span::raw("a\x1b[2Jb").into(),
            Span::raw("x\u{9b}y").into(),
        ])
        .render(area, &mut buf);
        // Whatever the widget did with them, a cell may also be set directly.
        buf[(10, 0)].set_symbol("\x1b");
        buf[(11, 0)].set_symbol("\u{9d}");
        buf[(12, 0)].set_symbol("\u{202e}");
        let held = |buf: &Buffer| buf.content.iter().any(|c| c.symbol().chars().any(hostile));
        assert!(held(&buf));
        scrub(&mut buf);
        assert!(!held(&buf));
        assert_eq!(buf[(0, 0)].symbol(), "a", "the text around it is kept");
        assert_eq!(buf[(10, 0)].symbol(), " ");
    }
}
