use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use super::{
    age, canonical_os_arch, dim, mem_pct, now, panel, tokens, Board, Pane, Reading, Unit, BORDER,
    BORDER_FOCUS, DIM, SOFT,
};
use crate::commands::console::fuzzy::Query;
use crate::commands::console::lens::{self, lit};
use crate::commands::console::providers::cloud;

/// The search words of a list that are fuzzy: what `gpu:5090` and `mem:unified`
/// say is not text to light up.
fn plain(query: &str) -> Query {
    Query::new(
        &query
            .split_whitespace()
            .filter(|w| !w.starts_with("gpu:") && !w.starts_with("mem:"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The first `n` characters of `text`, and the rest.
fn split_at_char(text: &str, n: usize) -> (&str, &str) {
    let at = text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    text.split_at(at)
}

/// A list's panel: its border is a lighter grey while it has the keys.
fn pane(title: String, board: &Board, which: Pane) -> ratatui::widgets::Block<'static> {
    let on = board.pane == which;
    panel(title).border_style(Style::default().fg(if on { BORDER_FOCUS } else { BORDER }))
}

/// The rows of a list that fit in `room` lines around the cursor `at`: where the
/// window starts and how many rows it holds. A list that overflows gives two
/// lines to its `↑ n more` and `↓ n more` markers.
pub(super) fn window(len: usize, at: usize, room: usize) -> (usize, usize) {
    let fit = if len > room {
        room.saturating_sub(2)
    } else {
        room
    }
    .max(1);
    let first = at.saturating_sub(fit - 1).min(len.saturating_sub(fit));
    (first, fit)
}

/// The cell of each row of a list that is on screen, with the row's number in
/// `ids`: a panel at `panel` with `head` lines above its first row and the
/// cursor on row `at`.
pub(super) fn row_rects(panel: Rect, head: u16, ids: &[usize], at: usize) -> Vec<(Rect, usize)> {
    let inner = Rect::new(
        panel.x + 1,
        panel.y + 1,
        panel.width.saturating_sub(2),
        panel.height.saturating_sub(2),
    );
    let (first, fit) = window(ids.len(), at, inner.height.saturating_sub(head) as usize);
    let top = inner.y + head + u16::from(first > 0);
    ids.iter()
        .enumerate()
        .skip(first)
        .take(fit)
        .map(|(n, &id)| {
            (
                Rect::new(inner.x, top + (n - first) as u16, inner.width, 1),
                id,
            )
        })
        .collect()
}

pub(super) fn render_machines(f: &mut Frame, area: Rect, board: &Board, units: &[Unit]) {
    let slice = board.slice_units(units);
    let tag = lens::tag(&board.lens[Pane::Machines as usize], &slice);
    let title = match &board.account {
        Some(a) => format!(" machines · {a}{tag} "),
        None => format!(" machines{tag} "),
    };
    let block = pane(title, board, Pane::Machines);
    // Columns go as the panel narrows: capacity first, then temp/tok/s, load,
    // OS, disk, cpu/mem — keeping explicit MACHINE + GPU + GPU% visible even in
    // narrow split panes down to `inner >= 36`. Models belong on `3 Models`.
    let min_nw = if area.width < 52 { 10 } else { 14 };
    let nw = units
        .iter()
        .map(|u| u.label.chars().count() + 1)
        .max()
        .unwrap_or(0)
        .clamp(min_nw, 24);
    let inner = (area.width.saturating_sub(2) as usize).saturating_sub(nw.saturating_sub(min_nw));
    let gpu_on = inner >= 36;
    let cpu_mem_on = inner >= 48;
    let disk_on = inner >= 54;
    let os_on = inner >= 76;
    let load_on = inner >= 86;
    let temp_on = inner >= 98;
    let capped = inner >= 120;
    let gw = if inner >= 94 {
        18
    } else if inner >= 56 {
        13
    } else {
        11
    };
    let row = |name: &str,
               os: &str,
               cpu: &str,
               mem: &str,
               disk: &str,
               gpu: &str,
               gpu_pct: &str,
               load: &str,
               temp: &str,
               tps: &str,
               cap: &str,
               when: &str| {
        let mut s = format!("{name:<nw$}");
        if os_on {
            s.push_str(&format!("{os:<14}"));
        }
        if cpu_mem_on {
            s.push_str(&format!("{cpu:>5}{mem:>6}"));
        }
        if disk_on {
            s.push_str(&format!("{disk:>6}"));
        }
        if gpu_on {
            s.push_str(&format!("  {gpu:<gw$}"));
        }
        s.push_str(&format!("{gpu_pct:>6}"));
        if load_on {
            s.push_str(&format!("{load:>6}"));
        }
        if temp_on {
            s.push_str(&format!("{temp:>7}{tps:>9}"));
        }
        if capped {
            s.push_str(&format!("  {cap:<20}"));
        }
        s.push_str(&format!("{when:>6}"));
        s
    };
    let head = Line::from(Span::styled(
        format!(
            "  {}",
            row(
                "MACHINE", "OS", "CPU", "MEM", "DISK", "GPU", "GPU%", "LOAD", "TEMP", "TOK/S",
                "CAP", "SEEN"
            )
        ),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    ));
    let mut lines = vec![head];
    // Rows past the panel scroll: the window slides so the selection stays on it.
    let room = area.height.saturating_sub(3) as usize;
    let vis = slice.ids.clone();
    let pos = vis.iter().position(|&i| i == board.selected).unwrap_or(0);
    let (first, fit) = window(vis.len(), pos, room);
    let search = plain(&board.lens[Pane::Machines as usize].query);
    if first > 0 {
        lines.push(Line::from(dim(format!("  ↑ {first} more"))));
    }
    if vis.is_empty() && !units.is_empty() {
        lines.push(Line::from(dim("  no match — Esc clears the filter")));
    }
    for &i in vis.iter().skip(first).take(fit) {
        let u = &units[i];
        let m = &u.metrics;
        let fresh = u.local || u.online;
        let dot = if i == board.selected {
            Span::styled(
                "▶ ",
                Style::default().fg(if fresh { Color::Cyan } else { Color::DarkGray }),
            )
        } else if fresh {
            Span::styled("● ", Style::default().fg(Color::Green))
        } else {
            dim("○ ")
        };
        let (norm_os, norm_arch) = canonical_os_arch(&u.spec.os, &u.spec.arch);
        let os = match (norm_os.is_empty(), norm_arch.is_empty()) {
            (true, _) => "—".to_string(),
            (false, true) => norm_os,
            (false, false) => format!("{norm_os}/{norm_arch}"),
        };
        let os: String = os.chars().take(13).collect();
        // Real metrics ONLY — never fabricate 0% when unmeasured (`—`).
        let cpu = m
            .cpu_util
            .filter(|_| fresh && u.beat)
            .and_then(super::normalize_cpu_pct)
            .map(|p| format!("{p:.0}%"))
            .unwrap_or_else(|| "—".into());
        let load = if fresh && u.beat {
            format!("{:.1}", m.load1)
        } else {
            "—".into()
        };
        let stale = !u.local && board.cloud() != super::Cloud::Ok;
        let gpu_pct = if let Some(pct) = u.gpu_util_pct {
            if u.gpu_stale || stale || !fresh {
                format!("~{pct:.0}%")
            } else {
                format!("{pct:.0}%")
            }
        } else if u.spec.gpus.is_empty() || !fresh || !u.beat {
            "—".into()
        } else if m.gpu_util > 0.0
            || m.gpu_temp.is_some()
            || m.gpu_power.is_some()
            || m.gpu_mem_used.is_some()
            || (!u.local && u.beat)
        {
            format!("{:.0}%", m.gpu_util * 100.0)
        } else {
            "—".into()
        };
        let temp = m
            .gpu_temp
            .filter(|_| fresh && u.beat)
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or_else(|| "—".into());
        let mem = mem_pct(&u.spec, m)
            .filter(|_| fresh)
            .map(|p| format!("{p:.0}%"))
            .unwrap_or_else(|| "—".into());
        let disk = super::disk_pct(m)
            .filter(|_| fresh)
            .map(|p| format!("{p:.0}%"))
            .unwrap_or_else(|| "—".into());
        let tps = m
            .decode
            .filter(|_| fresh && u.beat)
            .map(tokens)
            .unwrap_or_else(|| "—".into());
        let when = if u.local {
            age(0)
        } else {
            u.at.map(|a| age(now() - a)).unwrap_or_else(|| "—".into())
        };
        let name: String = u.label.chars().take(nw - 1).collect();
        let caps = board.caps.get(&u.host.to_lowercase());
        let off = caps.is_some_and(|c| c.gpu_off());
        let gpu: String = match (off, u.spec.gpus.is_empty(), u.gpu_summary.as_deref()) {
            (true, true, _) => "off".into(),
            (true, false, _) => format!(
                "off · {}",
                super::gpu_display(&u.spec, gw.saturating_sub(7))
            ),
            (false, _, Some(summary)) if !summary.is_empty() => {
                if summary.chars().count() <= gw.saturating_sub(1) {
                    summary.to_string()
                } else {
                    // In narrow split panes, drop VRAM first so compact model
                    // (`M1 Max`, `GB10`, `8060S`, `8× RTX 5090`) stays legible.
                    let short = u
                        .spec
                        .gpus
                        .first()
                        .map(|g| {
                            let compact = cloud::compact_gpu_model(&g.model);
                            if u.spec.gpus.len() > 1 && !compact.is_empty() {
                                format!("{}× {}", u.spec.gpus.len(), compact)
                            } else {
                                compact
                            }
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| summary.to_string());
                    short.chars().take(gw.saturating_sub(1)).collect()
                }
            }
            (false, true, _) => "—".into(),
            (false, false, _) => {
                let display = super::gpu_display(&u.spec, gw.saturating_sub(1));
                if gw <= 12 {
                    let compact = u
                        .spec
                        .gpus
                        .first()
                        .map(|g| cloud::compact_gpu_model(&g.model))
                        .filter(|s| !s.is_empty());
                    if let Some(c) = compact {
                        if c.chars().count() < display.chars().count() {
                            c.chars().take(gw.saturating_sub(1)).collect()
                        } else {
                            display
                        }
                    } else {
                        display
                    }
                } else {
                    display
                }
            }
        };
        let cap: String = caps
            .map(|c| c.held())
            .unwrap_or_else(|| "—".into())
            .chars()
            .take(20)
            .collect();
        let text = row(
            &name, &os, &cpu, &mem, &disk, &gpu, &gpu_pct, &load, &temp, &tps, &cap, &when,
        );
        // Rows the cloud last gave are grey while it is not answering.
        let mut style = Style::default().fg(if fresh && !stale {
            Color::Gray
        } else {
            Color::DarkGray
        });
        if i == board.selected {
            style = Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD);
        }
        let (head, tail) = split_at_char(&text, nw);
        let mut spans = vec![dot];
        spans.extend(lit(head, &search.marks(&name), style));
        spans.push(Span::styled(tail.to_string(), style));
        let mut line = Line::from(spans);
        if i == board.selected {
            line = line.style(Style::default().bg(SOFT));
        }
        lines.push(line);
    }
    let rest = vis.len().saturating_sub(first + fit);
    if rest > 0 {
        lines.push(Line::from(dim(format!("  ↓ {rest} more"))));
    }
    let cloud = board.cloud();
    let warn = |text: String| Line::from(Span::styled(text, Style::default().fg(Color::Yellow)));
    match (&board.fleet, &board.links) {
        // Signed out, the page lists this machine alone and names no other.
        _ if cloud.signs_in() => {
            lines.push(warn(format!("  {}", cloud.message().unwrap_or_default())))
        }
        (Reading::Pending, Reading::Pending)
        | (Reading::Pending, Reading::Failed(_))
        | (Reading::Failed(_), Reading::Pending)
            if !board.cloud_ok && !matches!(board.gpus_state, Reading::Ok) =>
        {
            lines.push(Line::from(dim("  reading the org's machines…")))
        }
        (Reading::Failed(_), Reading::Failed(_))
            if !board.cloud_ok && !matches!(board.gpus_state, Reading::Ok) =>
        {
            // All cloud reads failed: rows above are the last the cloud gave, greyed.
            lines.push(warn(format!(
                "  {} - these are the last known values",
                cloud.message().unwrap_or("cloud not reachable")
            )));
        }
        (Reading::Ok, _) | (_, Reading::Ok)
            if board.targets.is_empty()
                && board.linked.as_ref().is_none_or(Vec::is_empty)
                && board.cluster_nodes.is_empty()
                && board.cloud_gpus.is_empty() =>
        {
            lines.push(Line::from(dim(
                "  no other machines linked — `hanzo link` on one",
            )))
        }
        _ => {}
    }
    let fleet_gpu = board.fleet_gpu_summary();
    let gpu_line = format!("  {}", fleet_gpu.format_line());
    lines.push(if fleet_gpu.stale {
        warn(gpu_line)
    } else {
        Line::from(dim(gpu_line))
    });
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// All detected local + cloud + bot (`Grokbot`, etc.) coding agents on Screen 1,
/// sharing the exact unified deduplicated agent list from `9 Agents` so machine,
/// status, and GPU attribution are 100% consistent.
pub(super) fn render_agents(f: &mut Frame, area: Rect, board: &Board) {
    let (rows, slice) = board.slice_agents();
    let l = &board.lens[Pane::Agents as usize];
    let q = l.query.trim();
    let title = format!(
        " agents · all machines · {}{} ",
        rows.len(),
        lens::tag(l, &slice)
    );
    let search = Query::new(q);
    let block = pane(title, board, Pane::Agents);
    let inner = area.width.saturating_sub(2) as usize;
    let gpu_on = inner >= 46;
    let gpu_w = if inner >= 66 { 16 } else { 12 };
    let mach_w = 12usize;
    let stat_w = 10usize;
    let fixed = 2 + mach_w + stat_w + if gpu_on { gpu_w } else { 0 };
    let name_w = inner.saturating_sub(fixed).clamp(12, 30);
    let line = |agent: &str, machine: &str, status: &str, gpu: &str| {
        let mut s = format!("{agent:<name_w$}{machine:<mach_w$}{status:<stat_w$}");
        if gpu_on {
            s.push_str(&format!("{gpu:<gpu_w$}"));
        }
        s
    };
    let mut lines = vec![Line::from(Span::styled(
        format!("  {}", line("AGENT", "MACHINE", "STATUS", "GPU")),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    ))];
    let room = area.height.saturating_sub(3) as usize;
    let (first, fit) = window(rows.len(), board.agent, room);
    if rows.is_empty() {
        lines.push(Line::from(dim(if !q.is_empty() {
            "  no match — Esc clears the filter"
        } else {
            "  no coding agents detected"
        })));
    }
    if first > 0 {
        lines.push(Line::from(dim(format!("  ↑ {first} more"))));
    }
    for (i, row) in rows.iter().enumerate().skip(first).take(fit) {
        let at = i == board.agent && board.pane == Pane::Agents;
        let done = slice.done.get(i).copied().unwrap_or(false);
        let st_low = row.status_display().trim().to_ascii_lowercase();
        let is_stale = matches!(row, cloud::AgentRow::Agent(s) if s.stale)
            || matches!(row, cloud::AgentRow::GpuRun(r) if r.stale);
        let color = if at {
            Color::White
        } else if done {
            DIM
        } else if row.is_unhealthy() {
            Color::Red
        } else if is_stale {
            Color::Yellow
        } else if matches!(st_low.as_str(), "running" | "active") {
            Color::Green
        } else if matches!(
            st_low.as_str(),
            "waiting" | "paused" | "queued" | "pending" | "starting" | "stale"
        ) {
            Color::Yellow
        } else {
            Color::Gray
        };
        let style = Style::default().fg(color).add_modifier(if at {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
        let (raw_name, raw_machine, raw_status, raw_gpu) = match row {
            cloud::AgentRow::Agent(s) => (
                format!("{} {}{}", s.status_glyph(), s.tree_prefix, s.agent),
                if s.host.is_empty() { "—" } else { s.host.as_str() },
                if done {
                    "done"
                } else if s.stale {
                    "stale"
                } else if s.status.is_empty() {
                    "unknown"
                } else {
                    s.status.as_str()
                },
                if s.gpu.is_empty() { "—" } else { s.gpu.as_str() },
            ),
            cloud::AgentRow::GpuRun(r) => (
                r.short_name(),
                if r.host.is_empty() { "—" } else { r.host.as_str() },
                if done {
                    "done"
                } else if r.stale {
                    "stale"
                } else {
                    r.status.as_str()
                },
                if r.gpu.is_empty() { "—" } else { r.gpu.as_str() },
            ),
        };
        let name: String = raw_name.chars().take(name_w.saturating_sub(1)).collect();
        let rest = line(
            "",
            &raw_machine.chars().take(mach_w - 1).collect::<String>(),
            &raw_status.chars().take(stat_w - 1).collect::<String>(),
            &raw_gpu.chars().take(gpu_w.saturating_sub(1)).collect::<String>(),
        );
        let pad = name_w.saturating_sub(name.chars().count());
        let mark = if at {
            "▶ "
        } else if done {
            "✓ "
        } else {
            "  "
        };
        let mut spans = vec![Span::styled(
            mark,
            Style::default().fg(if at {
                Color::White
            } else if done {
                DIM
            } else {
                color
            }),
        )];
        spans.extend(lit(&name, &search.marks(&name), style));
        spans.push(Span::styled(
            format!("{}{}", " ".repeat(pad), &rest[name_w..]),
            style,
        ));
        let mut out_line = Line::from(spans);
        if at {
            out_line = out_line.style(Style::default().bg(SOFT));
        }
        lines.push(out_line);
    }
    if rows.len() > first + fit {
        lines.push(Line::from(dim(format!(
            "  ↓ {} more",
            rows.len() - first - fit
        ))));
    }
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// All fleet workloads AND managed GPU jobs globally across every machine,
/// ranked by CPU and narrowed only by the user's explicit workloads filter.
/// Agents are strictly separated into the Agents pane and `9 Agents`.
pub(super) fn render_top(
    f: &mut Frame,
    area: Rect,
    board: &Board,
    units: &[Unit],
    unit: Option<&Unit>,
) {
    let (rows, slice) = board.slice_work(unit);
    let l = &board.lens[Pane::Workloads as usize];
    let q = l.query.trim();
    let title = format!(
        " workloads & jobs · all machines · {}{} ",
        rows.len(),
        lens::tag(l, &slice)
    );
    let search = Query::new(q);
    let inner = area.width.saturating_sub(2) as usize;
    // Drop CPU/MEM first, then ACCOUNT on narrow panes — ALWAYS preserving MACHINE & GPU.
    let acct_on = inner >= 72;
    let cpu_mem_on = inner >= 86;
    let gpu_w = if inner >= 80 { 16 } else { 12 };
    let acct_w = if acct_on { 12 } else { 0 };
    let fixed = 2 + 10 + gpu_w + 13 + acct_w + if cpu_mem_on { 12 } else { 0 };
    let name_w = inner.saturating_sub(fixed).clamp(12, 36);
    let line = |name: &str,
                machine: &str,
                gpu: &str,
                status: &str,
                acct: &str,
                cpu: &str,
                mem: &str| {
        let mut s = format!("{name:<name_w$}{machine:<10}{gpu:<gpu_w$}{status:<13}");
        if acct_on {
            s.push_str(&format!("{acct:<12}"));
        }
        if cpu_mem_on {
            s.push_str(&format!("{cpu:>6}{mem:>6}"));
        }
        s
    };
    let mut lines = vec![Line::from(Span::styled(
        format!(
            "  {}",
            line("WORKLOAD", "MACHINE", "GPU", "STATUS", "ACCOUNT", "CPU", "MEM")
        ),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    ))];
    let room = area.height.saturating_sub(3) as usize;
    let (first, fit) = window(rows.len(), board.work, room);
    if rows.is_empty() {
        lines.push(Line::from(dim(if !q.is_empty() {
            "  no match — Esc clears the filter"
        } else if board.top.entries.is_empty() {
            "  reading what runs here…"
        } else {
            "  nothing known runs here"
        })));
    }
    if first > 0 {
        lines.push(Line::from(dim(format!("  ↑ {first} more"))));
    }
    for (i, w) in rows.iter().enumerate().skip(first).take(fit) {
        let at = i == board.work && board.pane == Pane::Workloads;
        let done = slice.done.get(i).copied().unwrap_or(false);
        let color = if at {
            Color::White
        } else if done {
            DIM
        } else if w.bad || w.stale {
            Color::Yellow
        } else {
            Color::Gray
        };
        let style = Style::default().fg(color).add_modifier(if at {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
        let is_job = matches!(w.kind.as_str(), "job" | "GPU Job");
        let display_name = if is_job {
            format!("job · {}", w.name)
        } else {
            w.name.clone()
        };
        let name: String = display_name.chars().take(name_w - 1).collect();
        let cpu = format!("{:.1}", w.cpu);
        let mem = format!("{:.1}", w.mem);
        let machine_label = if !w.host.is_empty() {
            let key = cloud::normalize_host_key(&w.host);
            units
                .iter()
                .find(|u| {
                    !u.label.is_empty()
                        && (u.host.eq_ignore_ascii_case(&w.host)
                            || (!key.is_empty() && cloud::normalize_host_key(&u.host) == key))
                })
                .map(|u| u.label.as_str())
                .unwrap_or(w.host.as_str())
        } else {
            "—"
        };
        let gpu_label = if !w.gpu.is_empty() {
            w.gpu.as_str()
        } else {
            "—"
        };
        let acct_label = if !w.account.is_empty() {
            w.account.as_str()
        } else {
            "—"
        };
        let status_label = if done {
            "done".to_string()
        } else if w.stale {
            format!("{} (stale)", w.status)
        } else {
            w.status.clone()
        };
        let rest = line(
            "",
            &machine_label.chars().take(9).collect::<String>(),
            &gpu_label.chars().take(gpu_w.saturating_sub(1)).collect::<String>(),
            &status_label.chars().take(12).collect::<String>(),
            &acct_label.chars().take(11).collect::<String>(),
            &cpu,
            &mem,
        );
        let pad = name_w.saturating_sub(name.chars().count());
        let mark = if at {
            "▶ "
        } else if done {
            "✓ "
        } else if w.bad {
            "▲ "
        } else {
            "  "
        };
        let mut spans = vec![Span::styled(
            mark,
            Style::default().fg(if at {
                Color::White
            } else if done {
                DIM
            } else {
                Color::Yellow
            }),
        )];
        spans.extend(lit(&name, &search.marks(&name), style));
        spans.push(Span::styled(
            format!("{}{}", " ".repeat(pad), &rest[name_w..]),
            style,
        ));
        let mut line = Line::from(spans);
        if at {
            line = line.style(Style::default().bg(SOFT));
        }
        lines.push(line);
    }
    if rows.len() > first + fit {
        lines.push(Line::from(dim(format!(
            "  ↓ {} more",
            rows.len() - first - fit
        ))));
    }
    f.render_widget(
        Paragraph::new(lines).block(pane(title, board, Pane::Workloads)),
        area,
    );
}
