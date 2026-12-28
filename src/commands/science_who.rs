//! IAM-scoped Science activity. Zoo reconciles signed compute claims and
//! Science records. The CLI never joins a local process to a remote job.
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use clap::Args;
use hanzo_client::zoo::research::{EvidencePage, FleetQuery};
use hanzo_client::zoo_types::ScopeQuery;
use serde_json::{json, Value};
use std::collections::HashSet;

#[path = "science_attribution.rs"]
mod attribution;
#[path = "science_presence.rs"]
mod presence;
use presence::{Presence, ZooAgents};

#[derive(Args, Debug, Clone)]
pub struct WhoArgs {
    /// Include expired controller reports, offline workers and available job history
    #[arg(long)]
    pub all: bool,
    /// Maximum number of recent jobs and ledger records. Live assignments are never truncated.
    #[arg(long,default_value_t=8,value_parser=clap::value_parser!(u32).range(1..=10_000))]
    pub limit: u32,
    /// Emit IAM-scoped JSON
    #[arg(long)]
    pub json: bool,
}
impl Default for WhoArgs {
    fn default() -> Self {
        Self {
            all: false,
            limit: 8,
            json: false,
        }
    }
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}
fn time(v: &Value, k: &str) -> Option<DateTime<Utc>> {
    Some(DateTime::parse_from_rfc3339(field(v, k)?).ok()?.to_utc())
}

// Worker inventory and agent reports are independent observations.
// Expired or incomplete signed claims never become an execution here.
fn live(v: &Value, now: DateTime<Utc>) -> bool {
    v["status"] == "running" && signed_assignment(&v["job"], now)
}

fn signed_assignment(j: &Value, now: DateTime<Utc>) -> bool {
    let Some(start) = time(j, "started") else {
        return false;
    };
    j["state"] == "running"
        && j["heartbeat_state"] == "fresh"
        && j["claim"] == "signed_device"
        && field(j, "claimed_worker").is_some()
        && ["namespace", "job_id", "run_id"]
            .iter()
            .all(|k| field(j, k).is_some())
        && j["attempt"].as_u64().is_some_and(|n| n > 0)
        && j.get("closed").is_none_or(|c| c == "")
        && time(j, "lease_expiry").is_some_and(|expiry| expiry > now)
        && time(j, "heartbeat").is_some_and(|beat| start <= beat && beat <= now)
        // Compute records the signed observation at whole-second precision.
        // The Tasks heartbeat retains the full timestamp.
        && time(j, "worker_observed_at").is_some_and(|seen| {
            seen.timestamp() >= start.timestamp()
                && seen <= now
                && now - seen <= chrono::Duration::seconds(90)
        })
}

// Registered capacity is not a signed execution. A current queue page
// can contain an expired worker, or an older producer's default busy=false.
fn worker_status(
    row: &mut serde_json::Map<String, Value>,
    observed: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<()> {
    let state = row.get("status").and_then(Value::as_str);
    let w = row.get("worker").context("No managed worker record")?;
    ensure!(
        row.get("source").and_then(Value::as_str) == Some("compute")
            && field(w, "id").is_some()
            && row.get("id") == w.get("id"),
        "Unconfirmed worker report"
    );
    let heartbeat = time(w, "heartbeat");
    let current = observed.is_some_and(|at| {
        at <= now
            && now - at <= chrono::Duration::seconds(90)
            && heartbeat
                .is_some_and(|beat| beat <= at && now - beat <= chrono::Duration::seconds(90))
    });
    let status = match (state, field(w, "state")) {
        (Some("online"), Some("online")) if current => "online",
        (Some("offline"), Some("offline"))
            if observed.is_some_and(|at| {
                at <= now
                    && now - at <= chrono::Duration::seconds(90)
                    && heartbeat.is_some_and(|beat| beat <= at)
            }) =>
        {
            "offline"
        }
        _ => "unavailable",
    };
    let busy = w["busy"]
        .as_bool()
        .filter(|_| status == "online" && w["busy_known"] == true);
    row.insert("status".into(), json!(status));
    let w = row.get_mut("worker").context("Missing worker")?;
    w["state"] = json!(status);
    w["busy_known"] = json!(busy.is_some());
    w["busy"] = json!(busy);
    Ok(())
}

pub(crate) fn project_workers(page: &mut EvidencePage, now: DateTime<Utc>) -> Result<()> {
    let observed = page
        .details
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.to_utc());
    for row in &mut page.data {
        if row.get("kind").and_then(Value::as_str) == Some("worker") {
            ensure!(
                page.sources.get("fleet").and_then(Value::as_str) == Some("ready"),
                "Managed worker inventory unavailable"
            );
            worker_status(row, observed, now)?;
        } else if row.get("kind").and_then(Value::as_str) == Some("job") {
            let trusted = row.get("source").and_then(Value::as_str) == Some("compute")
                && row.get("status").and_then(Value::as_str) == Some("running")
                && ["claims", "queue"]
                    .iter()
                    .all(|s| page.sources.get(*s).and_then(Value::as_str) == Some("ready"))
                && observed
                    .is_some_and(|at| at <= now && now - at <= chrono::Duration::seconds(90))
                && row
                    .get("job")
                    .is_some_and(|job| signed_assignment(job, now));
            // Zoo fleet exposes the queue's raw state. Withhold stale claims
            // without rewriting the scheduler's observation or desired target.
            if !trusted {
                if row.get("status").and_then(Value::as_str) == Some("running") {
                    row.insert("status".into(), json!("unknown"));
                }
                if let Some(job) = row.get_mut("job").and_then(Value::as_object_mut) {
                    for key in [
                        "claimed_worker",
                        "worker_name",
                        "worker_observed_at",
                        "claim",
                    ] {
                        job.remove(key);
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Pages {
    rows: Vec<Value>,
    seen: HashSet<(String, String)>,
    cursors: HashSet<String>,
    total: Option<usize>,
    source: Option<Value>,
    observed: String,
    history_truncated: bool,
    workspace: Option<(String, String)>,
    zoo_reports: Option<ZooAgents>,
}
impl Pages {
    fn unavailable(reason: &str) -> Self {
        Self {
            source: Some(
                json!({"queue":reason,"fleet":reason,"claims":reason,"research":"omitted"}),
            ),
            ..Default::default()
        }
    }

    fn append(
        &mut self,
        mut page: EvidencePage,
        scope: &Presence,
        requested_org: Option<&str>,
    ) -> Result<Option<String>> {
        ensure!(
            page.visibility == "private_included"
                && page.sources.get("queue").and_then(Value::as_str) == Some("ready"),
            "Authorized managed queue evidence unavailable"
        );
        project_workers(&mut page, Utc::now())?;
        let mut sources = Value::Object(page.sources);
        if let Some(fields) = sources.as_object_mut() {
            fields.retain(|key, v| {
                matches!(
                    key.as_str(),
                    "queue" | "claims" | "fleet" | "scope" | "research"
                ) && matches!(
                    v.as_str(),
                    Some(
                        "ready"
                            | "omitted"
                            | "unavailable"
                            | "scope_unavailable"
                            | "registered_models"
                    )
                )
            });
        }
        ensure!(
            self.source.get_or_insert_with(|| sources.clone()) == &sources,
            "Zoo source availability changed. Refresh the report"
        );
        ensure!(
            *self.total.get_or_insert(page.total) == page.total,
            "Fleet size changed during pagination. Refresh the report"
        );
        let mut details = Value::Object(page.details);
        let org = field(&details, "org")
            .context("Missing managed fleet organization")?
            .to_owned();
        let project = field(&details, "project").unwrap_or_default().to_owned();
        ensure!(
            requested_org.is_none_or(|o| o == org)
                && scope
                    .workspace()
                    .is_none_or(|(o, p)| o == org && p == project),
            "Managed fleet and Science have different IAM workspaces"
        );
        let workspace = (org, project);
        ensure!(
            self.workspace.get_or_insert_with(|| workspace.clone()) == &workspace,
            "Managed fleet workspace changed during pagination"
        );
        if self.observed.is_empty() && scope.read_zoo_reports() {
            self.zoo_reports = ZooAgents::read(&mut details);
        }
        let observed = field(&details, "observed_at").context("Missing fleet observation time")?;
        DateTime::parse_from_rfc3339(observed).context("Invalid fleet observation time")?;
        if self.observed.is_empty() {
            self.observed = observed.to_owned();
        }
        self.history_truncated |= details["history_truncated"] == true;
        for raw in page.data {
            let row = Value::Object(raw);
            let kind = field(&row, "kind").context("Missing fleet record kind")?;
            let id = field(&row, "id").context("Missing fleet record ID")?;
            ensure!(
                row["source"] == "compute"
                    && matches!(kind, "job" | "worker")
                    && row[kind].is_object()
                    && self.seen.insert((kind.into(), id.into())),
                "Invalid or duplicate fleet record"
            );
            self.rows.push(row);
        }
        let cursor = match details.get("next_cursor") {
            None => None,
            Some(v) => Some(v.as_str().context("Invalid fleet cursor")?.to_string()),
        };
        if let Some(c) = &cursor {
            ensure!(
                !c.is_empty() && self.rows.len() < page.total && self.cursors.insert(c.clone()),
                "Invalid or repeated fleet cursor"
            );
        } else {
            ensure!(
                self.rows.len() == page.total,
                "Incomplete managed fleet report"
            );
        }
        Ok(cursor)
    }

    fn report(self, args: &WhoArgs, runs: Option<Value>, now: DateTime<Utc>) -> Result<Value> {
        let src = self.source.context("Missing compute sources")?;
        if src["queue"] == "ready" {
            let at = DateTime::parse_from_rfc3339(&self.observed)?.to_utc();
            if at > now || now - at > chrono::Duration::seconds(90) {
                return Self::unavailable("stale").report(args, runs, now);
            }
        }
        let mut alerts = Vec::<&str>::new();
        if src["queue"] != "ready" {
            alerts.push("Managed queue unavailable in this workspace");
        }
        if src["fleet"] != "ready" {
            alerts.push("Worker inventory unavailable");
        }
        if src["claims"] != "ready" {
            alerts.push("Signed device claims unavailable");
        }
        if src["research"] == "unavailable" {
            alerts.push("Scientific attribution unavailable");
        }
        if self.history_truncated {
            alerts.push("Earlier activity history omitted");
        }
        if runs.is_none() {
            alerts.push("Recent Science ledger unavailable");
        }
        let runs_partial = runs.as_ref().is_some_and(|r| r.get("next").is_some());
        if runs_partial {
            alerts.push("Recent Science ledger limited to the requested page");
        }
        let mut workers = vec![];
        let mut active = vec![];
        let mut pending = vec![];
        let mut people = vec![];
        let mut recent = vec![];
        for mut row in self.rows {
            if row["kind"] == "worker" {
                ensure!(
                    src["fleet"] == "ready" && row["worker"]["id"] == row["id"],
                    "Unconfirmed worker report"
                );
                worker_status(
                    row.as_object_mut().context("Invalid worker")?,
                    // Per-page clocks were checked at ingestion. Recheck age now.
                    Some(now),
                    now,
                )?;
                if args.all || row["status"] != "offline" {
                    let w = &row["worker"];
                    workers.push(json!({"id":w["id"],"host":w["hostname"],"status":w["state"],
                        "gpu":w["gpus"],"busy":w["busy"],"busy_known":w["busy_known"],"last_heartbeat":w["heartbeat"],"task_claim_mode":w["task_claim_mode"]}));
                }
                continue;
            }
            let j = &row["job"];
            let running = src["claims"] == "ready" && live(&row, now);
            let mut state = field(&row, "status").unwrap_or("unknown");
            if state == "running" && !running {
                state = "unknown";
            }
            let worker = if running {
                field(j, "claimed_worker")
            } else {
                None
            };
            let conflict = row["attribution"]["conflict"] == true;
            let mut job = json!({"id":j["job_id"],"run_id":j["run_id"],"namespace":j["namespace"],
                "attempt":j["attempt"],"started":j["started"],"status":state,"type":j["type"],"target":j["target"],
                "worker":worker,"target_model":j["model"],"agent_id":j["agent"],
                "agent_model":j["agent_model"],"harness":j["harness"],"declared_trigger":j["declared_trigger"],
                "trigger":j["trigger"],"schedule_id":j["schedule_id"],"heartbeat":j["heartbeat"],
                "lease_expiry":j["lease_expiry"],"attribution_conflict":conflict});
            attribution::attach(
                &mut job,
                &row,
                self.workspace.as_ref().map(|(_, project)| project.as_str()),
                src["research"] == "ready",
            );
            if running {
                job["worker_name"] = j["worker_name"].clone();
                job["worker_observed_at"] = j["worker_observed_at"].clone();
                job["claim"] = j["claim"].clone();
                if !conflict
                    && ["agent", "agent_model", "harness"]
                        .iter()
                        .any(|key| field(j, key).is_some())
                {
                    people.push(json!({"source":"declared","agent_id":j["agent"],"model":j["agent_model"],
                        "harness":j["harness"],"worker":worker,"task":j["job_id"],"run_id":j["run_id"],"attempt":j["attempt"],
                        "namespace":j["namespace"],"target_model":j["model"]}));
                }
                active.push(job);
            } else if matches!(
                state,
                "failed" | "completed" | "cancelled" | "canceled" | "succeeded" | "closed"
            ) {
                if recent.len() < args.limit as usize {
                    recent.push(job);
                }
            } else {
                pending.push(job);
            }
        }
        let missing = workers.iter().any(|w| w["status"] == "unavailable");
        if missing {
            alerts.push("Some worker heartbeats are unavailable. Online total unknown");
        }
        let online = (src["fleet"] == "ready" && !missing)
            .then(|| workers.iter().filter(|w| w["status"] == "online").count());
        let newest = runs.as_ref().and_then(|v| v.get("data"));
        let mut out = json!({"generated_at":now.to_rfc3339(),"observed_at":(!self.observed.is_empty()).then_some(self.observed),"visibility":"private_included",
            "cloud_connected":true,"sources":src,"fleet":workers,"online_workers":online,
            "active_jobs":active,"pending_jobs":pending,"recent_jobs":recent,"scientists":people,
            "scientists_source":"declared","scientists_scope":"signed_job_declarations",
            "newest_runs":newest,"newest_runs_partial":runs_partial,"degraded":alerts});
        if src["queue"] != "ready" {
            for key in [
                "fleet",
                "active_jobs",
                "pending_jobs",
                "recent_jobs",
                "scientists",
            ] {
                out[key] = Value::Null;
            }
        }
        if src["claims"] != "ready" {
            out["active_jobs"] = Value::Null;
            out["scientists"] = Value::Null;
        }
        if src["fleet"] != "ready" {
            out["fleet"] = Value::Null;
        }
        out["sources"]["zoo_agents"] = json!("unavailable");
        out["zoo_agents"] = Value::Null;
        if let Some(reports) = self.zoo_reports {
            reports.attach(&mut out, now);
        }
        Ok(out)
    }
}
fn show(row: &Value, key: &str) -> String {
    field(row, key).unwrap_or("unknown").to_owned()
}
fn autonomy(value: &Value) -> &'static str {
    match value.as_bool() {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}
fn scope_note(scope: &Value) -> &'static str {
    match scope.as_str() {
        Some("own_reports") => "Only your controller reports are visible\n",
        Some("project") => "Controller scope covers this IAM project\n",
        _ => "Controller scope is unknown. Coverage may be partial\n",
    }
}

pub(crate) fn zoo_who(
    response: hanzo_client::zoo::research::ScientistRoster,
    as_json: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let report = presence::zoo_controllers(response, Utc::now())?;
    if as_json {
        writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        writeln!(
            out,
            "Zoo • IAM project {}/{} • {}",
            show(&report, "org"),
            show(&report, "project"),
            show(&report, "generated_at")
        )?;
        write!(out, "{}", scope_note(&report["scientist_scope"]))?;
        writeln!(
            out,
            "Self-reported controllers. Use hanzo science who for signed worker assignments."
        )?;
        let rows = report["scientists"]
            .as_array()
            .context("Missing controllers")?;
        if rows.is_empty() {
            writeln!(out, "No current controller reports in this view")?;
        }
        for row in rows {
            writeln!(out, "{}", controller_line(row))?;
        }
    }
    Ok(())
}

fn controller_line(agent: &Value) -> String {
    format!(
        "{}   controller {}   {}   harness {}   model {}   autonomous {}   expires {}",
        show(agent, "agent_id"),
        show(agent, "controller_host"),
        show(agent, "status"),
        show(agent, "harness"),
        show(agent, "controller_model"),
        autonomy(&agent["autonomous"]),
        show(agent, "expires_at")
    )
}

fn render_report(report: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "Science • IAM workspace • {}\n",
        show(report, "generated_at")
    );
    for warning in report["degraded"].as_array().into_iter().flatten() {
        if let Some(text) = warning.as_str() {
            let _ = writeln!(out, "  {text}");
        }
    }
    if let Some(agents) = report["controllers"].as_array() {
        let _ = writeln!(
            out,
            "Research controllers • {}/{} • {} • self-reported",
            show(report, "controller_org"),
            show(report, "controller_project"),
            show(report, "controllers_as_of")
        );
        out.push_str(scope_note(&report["controller_scope"]));
        if agents.is_empty() {
            out.push_str("No current Research controller reports in this view\n");
        }
        for agent in agents {
            let _ = writeln!(out, "{}", controller_line(agent));
        }
        for row in report["stale_controllers"].as_array().into_iter().flatten() {
            let _ = writeln!(
                out,
                "Inactive report {}   controller {}   last seen {}",
                show(row, "agent_id"),
                show(row, "controller_host"),
                show(row, "last_seen")
            );
        }
        if report["stale_controllers_partial"] == true {
            out.push_str("Earlier controller reports omitted\n");
        }
    }
    for agent in report["zoo_agents"].as_array().into_iter().flatten() {
        let _=writeln!(out,"Zoo declaration {}   reported machine {}   phase {}   agent model {}   target {}   autonomous {}",
            show(agent,"agent_id"),show(agent,"reported_machine"),show(agent,"phase"),show(agent,"agent_model"),
            show(agent,"target_model"),autonomy(&agent["declared_autonomous"]));
    }
    if report["sources"]["scope"] == "registered_models" {
        out.push_str("Scope limited to registered models\n");
    }
    for worker in report["fleet"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "Registered worker {} ({})  {}  busy {}",
            show(worker, "id"),
            show(worker, "host"),
            show(worker, "status"),
            autonomy(&worker["busy"])
        );
    }
    let jobs = report["active_jobs"].as_array().into_iter().flatten();
    if report["sources"]["queue"] == "ready" {
        out.push_str("Signed executions • investigator and target models are declarations\n");
    }
    if report["active_jobs"].as_array().is_some_and(Vec::is_empty) {
        out.push_str("No current signed assignment in this view\n");
    }
    for job in jobs {
        let _=writeln!(out,"{} / {}   signed worker {} ({})   declared agent {}   harness {}   agent model {}   target model {}   trigger {}",
            show(job,"namespace"),show(job,"id"),show(job,"worker"),show(job,"worker_name"),show(job,"agent_id"),show(job,"harness"),
            show(job,"agent_model"),show(job,"target_model"),show(job,"trigger"));
        attribution::render(&mut out, job);
    }
    for key in ["pending_jobs", "recent_jobs"] {
        for job in report[key].as_array().into_iter().flatten() {
            let _ = writeln!(
                out,
                "{} / {}   {}   requested {}   subject {}",
                show(job, "namespace"),
                show(job, "id"),
                show(job, "status"),
                show(job, "target"),
                show(job, "target_model")
            );
            attribution::render(&mut out, job);
        }
    }
    for row in report["newest_runs"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "Ledger {}   {}   agent model {}   subject {}",
            show(row, "id"),
            show(row, "completion"),
            show(row, "agent_model"),
            show(row, "reader")
        );
    }
    out
}

use crate::commands::{
    product::{HttpStatusError, Seam, SIGNED_OUT_HINT},
    science::{ledger_runs, RunListArgs},
    zoo::build_client,
};
use crate::{config::Config, iam::paths::DEFAULT_BRAND};

async fn read_controllers(seam: &Seam, org: Option<&str>, all: bool) -> Result<Presence> {
    let mut query = vec!["recent_limit=1".to_string()];
    if all {
        query.push("include_stale=true".to_string());
    }
    match seam
        .send_json(
            hanzo_client::Method::GET,
            "/v1/research/scientists/live",
            &query,
            None,
            "read private controller reports",
        )
        .await
    {
        Ok(body) => Presence::read(body, org, Utc::now()),
        Err(e) => match e.downcast_ref::<HttpStatusError>().map(|v| v.status) {
            Some(404 | 405 | 501) => Ok(Presence::unavailable("unsupported")),
            Some(429 | 500..=599) => Ok(Presence::unavailable("unavailable")),
            None if e.to_string().ends_with(SIGNED_OUT_HINT) => anyhow::bail!(SIGNED_OUT_HINT),
            None => Ok(Presence::unavailable("unavailable")),
            _ => anyhow::bail!("Hanzo IAM denied access to Science controller reports"),
        },
    }
}

async fn managed(seam: &Seam, org: Option<&str>, presence: &Presence, all: bool) -> Result<Pages> {
    // Compute does not yet attest named project bindings. Never replace
    // a scoped request with the organization's full queue.
    if presence.workspace().is_some_and(|(_, p)| p != "default") {
        return Ok(Pages::unavailable("scope_unavailable"));
    }
    let client = build_client(seam, None, org)?;
    let scope = ScopeQuery::default().include_private(true);
    let mut pages = Pages::default();
    let mut query = FleetQuery {
        limit: Some(200),
        history: all,
        ..Default::default()
    };
    for _ in 0..100 {
        let page = match client.fleet_page(&query, &scope).await {
            Ok(page) => page,
            Err(hanzo_client::Error::Api {
                status: 401 | 403, ..
            }) => anyhow::bail!("Hanzo IAM denied access to the private Zoo fleet"),
            Err(_) if presence.workspace().is_some() => {
                return Ok(Pages::unavailable("unavailable"))
            }
            Err(_) => anyhow::bail!("Both managed fleet and controller reports are unavailable"),
        };
        query.cursor = pages.append(page, presence, org)?;
        if query.cursor.is_none() {
            return Ok(pages);
        }
    }
    anyhow::bail!("Managed fleet exceeds the page budget. Filter with hanzo zoo fleet")
}

pub async fn run(cfg: &mut Config, args: WhoArgs, default_json: bool) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let org = cfg.org.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let presence = read_controllers(&seam, org, args.all).await?;
    let pages = managed(&seam, org, &presence, args.all).await?;
    let runs = if let Some(project) = presence.ledger_project() {
        let opts = RunListArgs {
            project: Some(project.into()),
            view: Some("attribution".into()),
            limit: Some(args.limit as usize),
            ..Default::default()
        };
        match ledger_runs::list(&seam, &opts).await {
            Ok(data) => Some(data),
            Err(e)
                if e.downcast_ref::<HttpStatusError>()
                    .is_some_and(|v| matches!(v.status, 401 | 403))
                    || e.to_string().ends_with(SIGNED_OUT_HINT) =>
            {
                anyhow::bail!("Hanzo IAM authorization changed while reading the ledger")
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let now = Utc::now();
    let mut report = pages.report(&args, runs, now)?;
    presence.attach(&mut report, args.all, args.limit as usize, now)?;
    ensure!(
        report["sources"]["controllers"] == "ready" || report["sources"]["queue"] == "ready",
        "No current authorized controller or managed queue data"
    );
    if args.json || default_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_report(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::FromArgMatches;
    #[test]
    fn who_flags_have_finite_limits() {
        let cmd = WhoArgs::augment_args(clap::Command::new("who"));
        cmd.clone().debug_assert();
        let args = WhoArgs::from_arg_matches(
            &cmd.clone()
                .try_get_matches_from(["who", "--all", "--json", "--limit", "17"])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args.limit, 17);
        assert!(args.all && args.json);
        for n in ["0", "10001"] {
            assert!(cmd
                .clone()
                .try_get_matches_from(["who", "--limit", n])
                .is_err());
        }
    }
    #[test]
    fn unavailable_claims_or_stale_queue_have_unknown_counts() {
        let now = Utc::now();
        for age in [0, 91] {
            let pages = Pages {
                source: Some(json!({"queue":"ready","claims":"unavailable","fleet":"unavailable"})),
                observed: (now - chrono::Duration::seconds(age)).to_rfc3339(),
                ..Default::default()
            };
            let out = pages.report(&WhoArgs::default(), None, now).unwrap();
            assert!(out["active_jobs"].is_null());
            assert!(out["scientists"].is_null());
            assert!(out["online_workers"].is_null() && out["fleet"].is_null());
            if age == 91 {
                assert_eq!(out["sources"]["queue"], "stale");
            }
        }
    }
    #[test]
    fn no_machine_inference_from_task_or_target() {
        for raw in [
            Value::Null,
            json!({"status":"running","job":{"target":"requested"}}),
            json!({"status":"running","job":{"state":"running","agent":"agent","claimed_worker":"worker"}}),
        ] {
            assert!(!live(&raw, Utc::now()));
        }
        assert!(Pages::default()
            .report(&WhoArgs::default(), None, Utc::now())
            .is_err());
    }

    #[test]
    fn signed_assignment_is_bound_to_the_actual_start_time() {
        let now = DateTime::from_timestamp(1_800_000_005, 0).unwrap();
        let start = DateTime::from_timestamp(now.timestamp() - 2, 500_000_000).unwrap();
        let stamp = DateTime::from_timestamp(start.timestamp(), 0).unwrap();
        let row = json!({
            "kind":"job","source":"compute","status":"running",
            "job":{"namespace":"gpu-jobs","job_id":"job","run_id":"execution","attempt":2,
                "state":"running","started":start,"heartbeat":start,"heartbeat_state":"fresh",
                "lease_expiry":now+chrono::Duration::seconds(40),"worker_observed_at":stamp,
                "claim":"signed_device","claimed_worker":"slot","target":"requested"}
        });
        let projected = |value: Value| {
            let mut page: EvidencePage = serde_json::from_value(json!({
                "observed_at":now,"visibility":"private_included","total":1,
                "sources":{"queue":"ready","claims":"ready"},"data":[value]
            }))
            .unwrap();
            project_workers(&mut page, now).unwrap();
            page.data.pop().unwrap()
        };
        assert!(live(&row, now));
        assert_eq!(projected(row.clone())["job"]["claimed_worker"], "slot");
        for (key, value) in [
            ("started", Value::Null),
            ("heartbeat", json!(start - chrono::Duration::nanoseconds(1))),
            (
                "worker_observed_at",
                json!(stamp - chrono::Duration::nanoseconds(1)),
            ),
            (
                "worker_observed_at",
                json!(now + chrono::Duration::nanoseconds(1)),
            ),
            ("lease_expiry", json!(now)),
            ("closed", json!(now)),
        ] {
            let mut invalid = row.clone();
            invalid["job"][key] = value;
            assert!(!live(&invalid, now));
            let hidden = projected(invalid);
            assert_eq!(hidden["status"], "unknown");
            assert_eq!(hidden["job"]["target"], "requested");
            assert!(hidden["job"].get("claimed_worker").is_none());
        }
    }

    #[test]
    fn managed_capacity_requires_a_current_heartbeat_and_explicit_busy_observation() {
        let now = Utc::now();
        for (age, known, busy, expected) in [
            (90, json!(true), json!(false), json!(false)),
            (0, json!(true), json!(true), json!(true)),
            (0, json!(false), json!(true), Value::Null),
            (0, Value::Null, json!(false), Value::Null),
            (0, json!(true), json!("true"), Value::Null),
            (91, json!(true), json!(false), Value::Null),
            (-1, json!(true), json!(false), Value::Null),
            (999, json!(true), json!(true), Value::Null),
        ] {
            let mut row = json!({"source":"compute","id":"slot","kind":"worker","status":"online",
                "worker":{"id":"slot","state":"online","busy":busy,"busy_known":known}});
            if age != 999 {
                row["worker"]["heartbeat"] =
                    json!((now - chrono::Duration::seconds(age)).to_rfc3339());
            }
            if age == 0 && known.is_null() {
                row["worker"].as_object_mut().unwrap().remove("busy_known");
            }
            let mut page: EvidencePage = serde_json::from_value(json!({
                "observed_at":now.to_rfc3339(),"visibility":"private_included","total":1,
                "sources":{"fleet":"ready","queue":"ready","claims":"ready"},"data":[row]
            }))
            .unwrap();
            project_workers(&mut page, now).unwrap();
            let w = &page.data[0]["worker"];
            assert_eq!(w["busy"], expected);
            assert_eq!(w["busy_known"], expected.is_boolean());
            let valid = (0..=90).contains(&age);
            assert_eq!(w["state"] == "online", valid);
            let pages = Pages {
                source: Some(json!({"fleet":"ready","queue":"ready","claims":"ready"})),
                observed: now.to_rfc3339(),
                rows: vec![row],
                ..Default::default()
            };
            let report = pages.report(&WhoArgs::default(), None, now).unwrap();
            assert_eq!(report["fleet"][0]["busy"], expected);
            assert_eq!(report["online_workers"].as_u64(), valid.then_some(1));
            if expected.is_null() {
                assert!(render_report(&report).contains("busy unknown"));
            }
        }
    }

    #[test]
    fn scientist_roster_scope_is_explicit_and_has_no_execution_claim() {
        let now = Utc::now();
        let base = json!({
            "org":"catalog","project":"alpha","visibility":"private_included",
            "generated_at":now.to_rfc3339(),"scientist_source":"ready",
            "scientists":[{"project":"alpha","source":"declared","agent_id":"observer","host":"controller",
                "model":"org/model","autonomous":false,"status":"active","last_seen":now.to_rfc3339(),
                "expires_at":(now+chrono::Duration::seconds(60)).to_rfc3339()}]
        });
        let read = |v: Value| presence::zoo_controllers(serde_json::from_value(v).unwrap(), now);
        for scope in ["unknown", "own_reports", "project"] {
            let mut page = base.clone();
            if scope != "unknown" {
                page["scientist_scope"] = json!(scope);
            }
            let out = read(page).unwrap();
            assert_eq!(out["scientist_scope"], scope);
            let row = &out["scientists"][0];
            assert_eq!(row["controller_host"], "controller");
            assert_eq!(row["controller_model"], "org/model");
            assert_eq!(row["autonomous"], false);
            assert!(row.get("worker").is_none());
            assert!(!scope_note(&out["scientist_scope"]).is_empty());
        }
        for (field, value) in [
            ("scientist_scope", "all"),
            ("visibility", "public"),
            ("scientist_source", "omitted"),
            ("project", "other"),
        ] {
            let mut page = base.clone();
            page[field] = json!(value);
            assert!(read(page).is_err());
        }
        let mut page = base.clone();
        page["scientists"] = json!([]);
        assert_eq!(read(page.clone()).unwrap()["scientists"], json!([]));
        page["generated_at"] = json!((now - chrono::Duration::seconds(91)).to_rfc3339());
        assert!(read(page).is_err());
        let mut page = base.clone();
        page["scientists"][0]["source"] = json!("history");
        assert!(read(page).is_err());
        let mut page = base.clone();
        page["scientists"] = json!([base["scientists"][0], base["scientists"][0]]);
        assert!(read(page).is_err());
    }
}
