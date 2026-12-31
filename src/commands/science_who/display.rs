use super::{is_online_status, ScienceWhoReport};
use colored::Colorize;

fn clip(s: &str, max: usize) -> String {
    if s.chars().any(char::is_control) {
        return "—".to_owned();
    }
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

pub fn render_report(r: &ScienceWhoReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{}\n",
        "Hanzo Science — Fleet & Scientists".bold()
    ));
    if r.fleet_available {
        out.push_str(&format!(
            "  {} online / {} workers\n",
            r.online_workers,
            r.fleet.len()
        ));
    }
    // 1. Fleet GPU Workers
    out.push_str(&format!("\n{}\n", "Fleet GPU Workers".bold().underline()));
    if !r.fleet_available {
        out.push_str("  unavailable\n");
    } else if r.fleet.is_empty() {
        out.push_str("  (no fleet workers reported)\n");
    } else {
        out.push_str(&format!(
            "  {:<12} {:<10} {:<24} {:>6} {:>10}  {:<28} {}\n",
            "HOST", "STATUS", "GPU / VRAM", "UTIL", "HOST AVAIL", "LOADED MODELS", "HEARTBEAT"
        ));
        for w in &r.fleet {
            let status_txt = if w.busy {
                "busy".yellow().to_string()
            } else if is_online_status(&w.status) {
                w.status.green().to_string()
            } else {
                clip(&w.status, 10).dimmed().to_string()
            };
            let gpu_vram = match w.vram_gib {
                Some(gb) => format!("{} ({gb}G)", clip(&w.gpu, 16)),
                None => clip(&w.gpu, 24),
            };
            let util = w
                .util_pct
                .map(|u| format!("{u:.0}%"))
                .unwrap_or_else(|| "—".to_string());
            let headroom = w
                .host_headroom_bytes
                .map(|bytes| format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0))
                .unwrap_or_else(|| "—".to_owned());
            let models = if w.loaded_models.is_empty() {
                "unknown".to_string()
            } else {
                clip(&w.loaded_models.join(", "), 28)
            };
            let hb = w.heartbeat_age.as_deref().unwrap_or("—");
            // Pad uncolored status width cleanly.
            let raw_status = if w.busy { "busy" } else { w.status.as_str() };
            let pad = 10usize.saturating_sub(raw_status.len());
            out.push_str(&format!(
                "  {:<12} {status_txt}{} {:<24} {:>6} {:>10}  {:<28} {hb}\n",
                clip(&w.host, 12),
                " ".repeat(pad),
                gpu_vram,
                util,
                headroom,
                models,
            ));
        }
    }

    render_agents(&mut out, r);
    render_queue(&mut out, r);
    // 4. Attribution Health & Newest Runs
    out.push_str(&format!(
        "\n{}\n",
        "Attribution Health & Newest Runs".bold().underline()
    ));
    if let Some(health) = &r.attribution {
        let health_badge = if health.total_runs == 0 {
            "no runs yet".dimmed().to_string()
        } else {
            let pct_str = format!("{:.1}%", health.health_pct);
            let colored_pct = if health.health_pct >= 80.0 {
                pct_str.green().to_string()
            } else if health.health_pct >= 40.0 {
                pct_str.yellow().to_string()
            } else {
                pct_str.red().to_string()
            };
            format!(
                "{colored_pct} attributed ({}/{} runs)",
                health.attributed_runs, health.total_runs
            )
        };
        out.push_str(&format!("  Health: {health_badge}\n"));
        for g in health.groups.iter().take(5) {
            out.push_str(&format!(
                "    {:<14} {:<22} {:>4} runs ({} complete)\n",
                clip(&g.harness, 14),
                clip(&g.model, 22),
                g.runs,
                g.complete,
            ));
        }
    } else {
        out.push_str("  Attribution unavailable\n");
    }
    if !r.newest_runs.is_empty() {
        out.push_str(&format!(
            "  {:<28} {:<18} {:<24} {}\n",
            "RUN ID", "BENCHMARK", "HARNESS / MODEL", "STATUS"
        ));
        for run in r.newest_runs.iter().take(5) {
            let who = format!("{}/{}", run.harness, run.model);
            out.push_str(&format!(
                "  {:<28} {:<18} {:<24} {}\n",
                clip(&run.id, 28),
                clip(&run.benchmark, 18),
                clip(&who, 24),
                clip(&run.completion, 32),
            ));
        }
    }

    if !r.degraded.is_empty() {
        out.push_str(&format!(
            "\n  {} {}\n",
            "note:".dimmed(),
            r.degraded.join(" | ").dimmed()
        ));
    }
    out
}

fn render_agents(out: &mut String, report: &ScienceWhoReport) {
    out.push_str(&format!(
        "\n{}\n",
        "Cloud Scientist Declarations".bold().underline()
    ));
    if report.scientists_source == "unavailable" {
        out.push_str("  unavailable\n");
    } else if report.scientists.is_empty() {
        out.push_str("  No declarations reported\n");
    } else {
        out.push_str(&format!(
            "  {:<12} {:<16} {:<28} {}\n",
            "HOST", "HARNESS", "AGENT MODEL", "LAST SEEN"
        ));
        for a in &report.scientists {
            out.push_str(&format!(
                "  {:<12} {:<16} {:<28} {}\n",
                clip(&a.host, 12),
                clip(&a.harness, 16),
                clip(a.model.as_deref().unwrap_or("—"), 28),
                a.last_seen.as_deref().unwrap_or("—")
            ));
        }
    }
    if let Some(local) = &report.local {
        out.push_str(&format!(
            "\n{} ({})\n",
            "Local diagnostics only".bold().underline(),
            clip(&local.host, 32)
        ));
        match &local.processes {
            None => out.push_str("  Process list unavailable\n"),
            Some(rows) if rows.is_empty() => out.push_str("  No local agent processes detected\n"),
            Some(rows) => {
                for a in rows {
                    out.push_str(&format!(
                        "  Process {:<16} model flag {}\n",
                        clip(&a.harness, 16),
                        clip(a.model.as_deref().unwrap_or("—"), 32),
                    ));
                }
            }
        }
        match &local.engine_models {
            None => out.push_str("  Local engine listing unavailable\n"),
            Some(models) if models.is_empty() => {
                out.push_str("  No local engine models reported\n")
            }
            Some(models) => out.push_str(&format!(
                "  Local engine listing {}\n",
                clip(&models.join(", "), 80)
            )),
        }
    }
}

fn render_queue(out: &mut String, report: &ScienceWhoReport) {
    let queue = &report.queue;
    out.push_str(&format!("\n{}\n", "Cloud GPU Queue".bold().underline()));
    if let Some(c) = &queue.queue_counts {
        out.push_str(&format!(
            "  {} reported running · {} waiting · {} paused · {} stalled · {} terminal · {} unknown\n",
            c.reported_running, c.waiting, c.paused, c.stalled, c.terminal, c.unknown
        ));
        if c.legacy_waiting > 0 {
            out.push_str(&format!(
                "  {} of {} waiting jobs predate the queue migration. Check the original IDs before retrying.\n",
                c.legacy_waiting, c.waiting
            ));
        }
        if !queue.active_jobs.is_empty() || !queue.unknown_jobs.is_empty() {
            out.push_str(&format!(
                "  {:<24} {:<10} {:<11} {:<10} {:<21} {}\n",
                "JOB ID", "SOURCE", "STATUS", "ATTEMPT", "TARGET", "REPORTED WORKER"
            ));
            for j in queue.active_jobs.iter().chain(&queue.unknown_jobs) {
                let target = j.gpu.as_deref().or(j.device.as_deref()).unwrap_or("—");
                out.push_str(&format!(
                    "  {:<24} {:<10} {:<11} {:<10} {:<21} {}\n",
                    clip(&j.id, 24),
                    clip(j.namespace.as_deref().unwrap_or("—"), 10),
                    clip(&j.status, 11),
                    j.attempt
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "—".to_owned()),
                    clip(target, 21),
                    clip(j.worker.as_deref().unwrap_or("—"), 21),
                ));
            }
        }
    } else {
        out.push_str("  GPU queue unavailable\n");
    }
    if !report.schedules_available {
        out.push_str("  Schedules unavailable\n");
    } else {
        out.push_str(&format!(
            "  Schedules reported {}\n",
            report.schedules.len()
        ));
        let legacy = report
            .schedules
            .iter()
            .filter(|s| {
                s.namespace == crate::runtime::jobs::LEGACY_GPU_NAMESPACE && s.state == "active"
            })
            .count();
        if legacy > 0 {
            out.push_str(&format!("  {legacy} active schedules still target the retired namespace. Reconcile before cutover.\n"));
        }
        for s in report.schedules.iter().take(5) {
            out.push_str(&format!(
                "  schedule {:<22} [{:<6}] {:<20} {}\n",
                clip(&s.id, 22),
                s.state,
                clip(&s.queue, 20),
                clip(s.spec.as_deref().unwrap_or("—"), 48)
            ));
        }
    }
}
