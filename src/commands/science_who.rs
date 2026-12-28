//! IAM-scoped Science activity. Zoo reconciles signed compute claims and
//! Science records. The CLI never joins a local process to a remote job.
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use clap::Args;
use hanzo_client::zoo::research::{EvidencePage, FleetQuery};
use hanzo_client::zoo_types::ScopeQuery;
use serde_json::{json, Value};
use std::collections::HashSet;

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
    let j = &v["job"];
    v["status"] == "running"
        && j["state"] == "running"
        && j["heartbeat_state"] == "fresh"
        && j["claim"] == "signed_device"
        && field(j, "claimed_worker").is_some()
        && ["namespace", "job_id", "run_id"]
            .iter()
            .all(|k| field(j, k).is_some())
        && j["attempt"].as_u64().is_some_and(|n| n > 0)
        && j.get("closed").is_none()
        && time(j, "lease_expiry").is_some_and(|expiry| expiry > now)
        && time(j, "heartbeat").is_some_and(|beat| beat <= now)
        && time(j, "worker_observed_at")
            .is_some_and(|seen| seen <= now && now - seen <= chrono::Duration::seconds(90))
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
        page: EvidencePage,
        scope: &Presence,
        requested_org: Option<&str>,
    ) -> Result<Option<String>> {
        ensure!(
            page.visibility == "private_included"
                && page.sources.get("queue").and_then(Value::as_str) == Some("ready"),
            "Authorized managed queue evidence unavailable"
        );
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
        for row in &self.rows {
            if row["kind"] == "worker" {
                ensure!(
                    src["fleet"] == "ready" && row["worker"]["id"] == row["id"],
                    "Unconfirmed worker report"
                );
                if args.all || row["status"] == "online" {
                    let w = &row["worker"];
                    workers.push(json!({"id":w["id"],"host":w["hostname"],"status":w["state"],
                        "gpu":w["gpus"],"busy":w["busy"],"last_heartbeat":w["heartbeat"],"task_claim_mode":w["task_claim_mode"]}));
                }
                continue;
            }
            let j = &row["job"];
            let running = src["claims"] == "ready" && live(row, now);
            let mut state = field(row, "status").unwrap_or("unknown");
            if state == "running" && !running {
                state = "unknown";
            }
            let worker = if running {
                field(j, "claimed_worker")
            } else {
                None
            };
            let attribution = &row["attribution"];
            let conflict = attribution["conflict"] == true;
            let mut job = json!({"id":j["job_id"],"run_id":j["run_id"],"namespace":j["namespace"],
                "attempt":j["attempt"],"status":state,"type":j["type"],"target":j["target"],
                "worker":worker,"target_model":j["model"],"agent_id":j["agent"],
                "agent_model":j["agent_model"],"harness":j["harness"],"declared_trigger":j["declared_trigger"],
                "trigger":j["trigger"],"schedule_id":j["schedule_id"],"heartbeat":j["heartbeat"],
                "lease_expiry":j["lease_expiry"],"attribution_conflict":conflict,
                "science_run_id":row["run_id"],"receipt_sha256":row["receipt_sha256"]});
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
        let online = (src["fleet"] == "ready")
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
            "Research controllers • {} • {} • self-reported",
            show(report, "controller_project"),
            show(report, "controllers_as_of")
        );
        if report["controller_scope"] == "own_reports" {
            out.push_str("Only your controller reports are visible\n");
        }
        if agents.is_empty() {
            out.push_str("No current Research controller reports in this view\n");
        }
        for agent in agents {
            let _ = writeln!(
                out,
                "{}   controller {}   {}   harness {}   model {}   autonomous {}   expires {}",
                show(agent, "agent_id"),
                show(agent, "controller_host"),
                show(agent, "status"),
                show(agent, "harness"),
                show(agent, "controller_model"),
                autonomy(&agent["autonomous"]),
                show(agent, "expires_at")
            );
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
            "Worker {} ({})  {}",
            show(worker, "id"),
            show(worker, "host"),
            show(worker, "status")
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
        let _=writeln!(out,"{} / {}   worker {} ({})   agent {}   harness {}   agent model {}   target model {}   trigger {}",
            show(job,"namespace"),show(job,"id"),show(job,"worker"),show(job,"worker_name"),show(job,"agent_id"),show(job,"harness"),
            show(job,"agent_model"),show(job,"target_model"),show(job,"trigger"));
        if job["attribution_conflict"] == true {
            out.push_str("  Conflicting investigator declarations\n");
        }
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
}
