use std::collections::VecDeque;

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Sparkline},
    Frame,
};

use super::{
    age, canonical_os_arch, cpu_temp_color, dim, gpu_name, gpu_temp_color, load_color, mem_pct,
    now, panel, swap_pct, tokens, val, Board, History, Reading, Unit, ACCENT, DIM,
};

/// The history row: sparkDash's area charts over everything kept, newest at the
/// right edge. CPU and memory always; swap when the machine has any; GPU util and
/// temperature when it has one, else CPU temperature; decode when it serves.
pub(super) fn render_charts(f: &mut Frame, area: Rect, u: &Unit, h: &History) {
    let m = &u.metrics;
    let pct = |v: Option<f64>| v.map(|v| format!("{v:.0}%")).unwrap_or_else(|| "—".into());
    let deg = |v: Option<f64>| v.map(|v| format!("{v:.0}°C")).unwrap_or_else(|| "—".into());
    let gpu = !u.spec.gpus.is_empty();
    let mut cells: Vec<(String, &VecDeque<f64>, Option<f64>, Color)> = vec![
        (
            format!(" CPU util  {} ", pct(m.cpu_util.map(|c| c * 100.0))),
            &h.cpu,
            Some(100.0),
            m.cpu_util.map(|c| load_color(c * 100.0)).unwrap_or(DIM),
        ),
        (
            format!(" memory  {} ", pct(mem_pct(&u.spec, m))),
            &h.mem,
            Some(100.0),
            mem_pct(&u.spec, m).map(load_color).unwrap_or(DIM),
        ),
    ];
    if swap_pct(m).is_some() {
        cells.push((
            format!(" swap  {} ", pct(swap_pct(m))),
            &h.swap,
            Some(100.0),
            swap_pct(m).map(load_color).unwrap_or(DIM),
        ));
    }
    if gpu {
        cells.push((
            format!(" GPU util  {} ", pct(Some(m.gpu_util * 100.0))),
            &h.gpu,
            Some(100.0),
            load_color(m.gpu_util * 100.0),
        ));
        cells.push((
            format!(" GPU temp  {} ", deg(m.gpu_temp)),
            &h.gpu_temp,
            Some(100.0),
            m.gpu_temp.map(gpu_temp_color).unwrap_or(DIM),
        ));
    } else {
        cells.push((
            format!(" CPU temp  {} ", deg(m.cpu_temp)),
            &h.cpu_temp,
            Some(100.0),
            m.cpu_temp.map(cpu_temp_color).unwrap_or(DIM),
        ));
    }
    if m.model.is_some() || !h.decode.is_empty() {
        cells.push((
            format!(
                " decode  {} ",
                m.decode
                    .map(|d| format!("{} tok/s", tokens(d)))
                    .unwrap_or_else(|| "—".into())
            ),
            &h.decode,
            None,
            ACCENT,
        ));
    }
    let n = cells.len() as u32;
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(vec![Constraint::Ratio(1, n); n as usize])
        .split(area);
    for (i, (title, series, max, color)) in cells.into_iter().enumerate() {
        let block = panel(title);
        let inner = block.inner(cols[i]);
        f.render_widget(block, cols[i]);
        let width = inner.width as usize;
        let tail: Vec<f64> = series
            .iter()
            .skip(series.len().saturating_sub(width))
            .copied()
            .collect();
        let top = max
            .unwrap_or_else(|| tail.iter().copied().fold(0.0, f64::max))
            .max(1.0);
        let mut data = vec![0u64; width - tail.len()];
        data.extend(
            tail.iter()
                .map(|v| (v.clamp(0.0, top) * 100.0 / top).round() as u64),
        );
        f.render_widget(
            Sparkline::default()
                .data(&data)
                .max(100)
                .style(Style::default().fg(color)),
            inner,
        );
    }
}

pub(super) fn render_machines(f: &mut Frame, area: Rect, board: &Board, units: &[Unit]) {
    let title = match (&board.account, board.filter.trim()) {
        (Some(a), "") => format!(" machines · {a} "),
        (Some(a), q) => format!(" machines · {a} · /{q} "),
        (None, "") => " machines ".into(),
        (None, q) => format!(" machines · /{q} "),
    };
    let block = panel(title);
    // The model column goes first when the panel is narrow, then the capacity
    // column, then the GPU name shrinks. A GPU the capacity policy holds back
    // reads `off` in the GPU column at every width.
    let inner = area.width.saturating_sub(2) as usize;
    let capped = inner >= 110;
    let wide = inner >= 134;
    let gw = if inner >= 90 || wide { 18 } else { 12 };
    let row = |name: &str,
               os: &str,
               load: &str,
               mem: &str,
               gpu: &str,
               util: &str,
               temp: &str,
               tps: &str,
               cap: &str,
               model: &str,
               when: &str| {
        let mut s =
            format!("{name:<14}{os:<14}{load:>6}{mem:>6}  {gpu:<gw$}{util:>6}{temp:>7}{tps:>9}");
        if capped {
            s.push_str(&format!("  {cap:<20}"));
        }
        if wide {
            s.push_str(&format!("  {model:<22}"));
        }
        s.push_str(&format!("{when:>6}"));
        s
    };
    let head = Line::from(Span::styled(
        format!(
            "  {}",
            row(
                "MACHINE", "OS", "LOAD", "MEM", "GPU", "UTIL", "TEMP", "TOK/S", "CAP", "MODEL",
                "SEEN"
            )
        ),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    ));
    let mut lines = vec![head];
    // Rows past the panel scroll: the window slides so the selection stays on it.
    let room = area.height.saturating_sub(3) as usize;
    let vis = board.visible(units);
    let pos = vis.iter().position(|&i| i == board.selected).unwrap_or(0);
    let fit = if vis.len() > room {
        room.saturating_sub(2)
    } else {
        room
    }
    .max(1);
    let first = pos
        .saturating_sub(fit - 1)
        .min(vis.len().saturating_sub(fit));
    if first > 0 {
        lines.push(Line::from(dim(format!("  ↑ {first} more"))));
    }
    if vis.is_empty() && !units.is_empty() {
        lines.push(Line::from(dim(
            "  no machine matches the filter — Esc clears it",
        )));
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
        // A reading carries a load; a linked machine without one reads `—`.
        let load = if fresh && (u.local || m.load1 > 0.0 || m.mem_used > 0) {
            format!("{:.1}", m.load1)
        } else {
            "—".into()
        };
        let util = if u.spec.gpus.is_empty() || !fresh {
            "—".into()
        } else {
            format!("{:.0}%", m.gpu_util * 100.0)
        };
        let temp = m
            .gpu_temp
            .filter(|_| fresh)
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or_else(|| "—".into());
        let mem = mem_pct(&u.spec, m)
            .filter(|_| fresh)
            .map(|p| format!("{p:.0}%"))
            .unwrap_or_else(|| "—".into());
        let tps = m
            .decode
            .filter(|_| fresh)
            .map(tokens)
            .unwrap_or_else(|| "—".into());
        let model: String = m
            .model
            .as_deref()
            .map(|id| hanzo_gen::enso::format_model_id(hanzo_gen::enso::normalize_enso_model(id)))
            .unwrap_or_else(|| "—".into())
            .chars()
            .take(21)
            .collect();
        let when = if u.local {
            "live".into()
        } else {
            u.at.map(|a| age(now() - a)).unwrap_or_else(|| "—".into())
        };
        let name: String = u.label.chars().take(13).collect();
        let caps = board.caps.get(&u.label.to_lowercase());
        let off = caps.is_some_and(|c| c.gpu_off());
        let gpu: String = match (off, u.spec.gpus.is_empty()) {
            (true, true) => "off".into(),
            (true, false) => format!("off · {}", gpu_name(&u.spec))
                .chars()
                .take(gw - 1)
                .collect(),
            (false, true) => "—".into(),
            (false, false) => gpu_name(&u.spec).chars().take(gw - 1).collect(),
        };
        let cap: String = caps
            .map(|c| c.held())
            .unwrap_or_else(|| "—".into())
            .chars()
            .take(20)
            .collect();
        let text = row(
            &name, &os, &load, &mem, &gpu, &util, &temp, &tps, &cap, &model, &when,
        );
        let mut style = Style::default().fg(if fresh { Color::White } else { Color::DarkGray });
        if i == board.selected {
            style = style
                .bg(Color::Rgb(40, 44, 58))
                .add_modifier(Modifier::BOLD);
        }
        lines.push(Line::from(vec![dot, Span::styled(text, style)]));
    }
    let rest = vis.len().saturating_sub(first + fit);
    if rest > 0 {
        lines.push(Line::from(dim(format!("  ↓ {rest} more"))));
    }
    match (&board.fleet, &board.links) {
        (Reading::Pending, _) | (_, Reading::Pending) => {
            lines.push(Line::from(dim("  reading the org's machines…")))
        }
        (Reading::Failed(e), _) | (_, Reading::Failed(e)) => {
            let hint = short_cloud_error(e);
            lines.push(Line::from(vec![
                Span::styled("  auth: ", Style::default().fg(Color::Yellow)),
                dim(hint),
            ]));
        }
        (Reading::Ok, Reading::Ok)
            if board.targets.is_empty()
                && board.linked.is_empty()
                && board.cluster_nodes.is_empty() =>
        {
            lines.push(Line::from(dim(
                "  no other machines linked — `hanzo machines link` on one",
            )))
        }
        (Reading::Ok, Reading::Ok) => {}
    }
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// Condenses verbose OAuth/HTTP refresh failures into a crisp 1-line hint so
/// `machines` never looks like it has a broken host named `cloud`.
pub(super) fn short_cloud_error(err: &str) -> String {
    let low = err.to_ascii_lowercase();
    if low.contains("invalid_grant")
        || low.contains("session has ended")
        || low.contains("400 bad request")
        || low.contains("401 unauthorized")
        || low.contains("not signed in")
    {
        "session expired — run `hanzo auth login` to sync cloud fleet".into()
    } else {
        format!("cloud fleet unavailable ({err})")
    }
}

pub(super) fn render_side(f: &mut Frame, area: Rect, board: &Board) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(board.accounts.len().max(1) as u16 + 2),
        ])
        .split(area);

    let loaded_cnt = board.models.iter().filter(|m| m.loaded).count();
    let title = if loaded_cnt > 0 {
        format!(" models · {loaded_cnt} loaded ")
    } else {
        " models ".into()
    };
    let mut model_lines = Vec::new();
    let max_rows = rows[0].height.saturating_sub(2) as usize;
    match &board.models_state {
        Reading::Pending if board.models.is_empty() => {
            model_lines.push(Line::from(dim(" scanning local models…")));
        }
        _ if board.models.is_empty() => {
            model_lines.push(Line::from(dim(" none loaded — `hanzo engine serve`")));
        }
        _ => {
            let q = board.filter.trim().to_ascii_lowercase();
            let shown: Vec<&super::ModelRow> = board
                .models
                .iter()
                .filter(|m| q.is_empty() || m.id.to_ascii_lowercase().contains(&q))
                .collect();
            let total = shown.len();
            let fit = if total > max_rows && max_rows > 1 {
                max_rows - 1
            } else {
                max_rows
            };
            for m in shown.iter().take(fit) {
                let dot = if m.loaded {
                    Span::styled(" ● ", Style::default().fg(Color::Green))
                } else {
                    dim(" ○ ")
                };
                let meta = match (m.loaded, m.port, m.size_gib) {
                    (true, Some(p), _) => format!("  :{p}"),
                    (true, None, _) => "  loaded".into(),
                    (false, _, Some(g)) if g >= 0.1 => format!("  {g:.1}G"),
                    (false, _, _) => String::new(),
                };
                model_lines.push(Line::from(vec![
                    dot,
                    val(m.id.clone(), if m.loaded { Color::White } else { DIM }),
                    dim(meta),
                ]));
            }
            if total > fit {
                model_lines.push(Line::from(dim(format!("   +{} more on disk", total - fit))));
            }
        }
    }
    f.render_widget(Paragraph::new(model_lines).block(panel(title)), rows[0]);

    let mut accts = Vec::new();
    if board.accounts.is_empty() {
        accts.push(Line::from(dim(" not signed in — `hanzo auth login`")));
    }
    for a in &board.accounts {
        let active = board.account.as_deref() == Some(a.as_str());
        accts.push(Line::from(vec![
            if active {
                Span::styled(" * ", Style::default().fg(ACCENT))
            } else {
                dim("   ")
            },
            val(a.clone(), if active { Color::White } else { DIM }),
        ]));
    }
    f.render_widget(
        Paragraph::new(accts).block(panel(" accounts ".into())),
        rows[1],
    );
}

/// What runs on this host under the machine table: pods, services and
/// inference workers ranked by CPU, narrowed by the same `/` filter.
pub(super) fn render_top(f: &mut Frame, area: Rect, board: &Board) {
    let q = board.filter.trim().to_ascii_lowercase();
    let mut rows: Vec<&super::TopRow> = board
        .top
        .iter()
        .filter(|w| {
            q.is_empty()
                || [
                    w.name.as_str(),
                    w.kind.as_str(),
                    w.host.as_str(),
                    w.status.as_str(),
                ]
                .iter()
                .any(|f| f.to_ascii_lowercase().contains(&q))
        })
        .collect();
    rows.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    let title = if q.is_empty() {
        format!(" workloads · {} by cpu ", rows.len())
    } else {
        format!(" workloads · {} match /{q} ", rows.len())
    };
    let inner = area.width.saturating_sub(2) as usize;
    let name_w = inner.saturating_sub(2 + 10 + 11 + 14 + 6 + 6).clamp(12, 40);
    let line = |name: &str, kind: &str, host: &str, status: &str, cpu: &str, mem: &str| {
        format!("{name:<name_w$}{kind:<10}{host:<11}{status:<14}{cpu:>6}{mem:>6}")
    };
    let mut lines = vec![Line::from(Span::styled(
        format!(
            "  {}",
            line("WORKLOAD", "KIND", "HOST", "STATUS", "CPU", "MEM")
        ),
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    ))];
    let room = area.height.saturating_sub(3) as usize;
    let fit = if rows.len() > room {
        room.saturating_sub(1)
    } else {
        room
    };
    if rows.is_empty() {
        lines.push(Line::from(dim(if board.top.is_empty() {
            "  reading what runs here…"
        } else {
            "  no workload matches the filter — Esc clears it"
        })));
    }
    for w in rows.iter().take(fit) {
        let color = if w.bad { Color::Yellow } else { Color::White };
        let name: String = w.name.chars().take(name_w - 1).collect();
        let cpu = format!("{:.1}", w.cpu);
        let mem = format!("{:.1}", w.mem);
        lines.push(Line::from(vec![
            Span::styled(
                if w.bad { "▲ " } else { "  " },
                Style::default().fg(Color::Yellow),
            ),
            Span::styled(
                line(
                    &name,
                    &w.kind.chars().take(9).collect::<String>(),
                    &w.host.chars().take(10).collect::<String>(),
                    &w.status.chars().take(13).collect::<String>(),
                    &cpu,
                    &mem,
                ),
                Style::default().fg(color),
            ),
        ]));
    }
    if rows.len() > fit {
        lines.push(Line::from(dim(format!(
            "  ↓ {} more — 5 Services lists them all",
            rows.len() - fit
        ))));
    }
    f.render_widget(Paragraph::new(lines).block(panel(title)), area);
}
