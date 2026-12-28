//! IAM-scoped controller declarations from Research. These reports are
//! independent of signed worker assignments and never establish execution.
use crate::commands::science::target::{label, zoo_agent_id};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

const FRESH_SECONDS: i64 = 90;

#[derive(Deserialize)]
struct Sources {
    reports: String,
    presence: Option<String>,
    research: Option<String>,
}

#[derive(Deserialize)]
struct Snapshot {
    visibility: String,
    org: String,
    project: String,
    as_of: DateTime<Utc>,
    sources: Sources,
    scientists: Vec<Report>,
    total_scientists: usize,
    #[serde(default)]
    stale_scientists: Vec<Report>,
}

// Do not deserialize raw actor details, paths, job hints, tasks, worker
// inventory or historical runs. The server owns the IAM authorization.
#[derive(Deserialize)]
struct Report {
    source: String,
    project: String,
    agent_id: String,
    host: String,
    model: Option<String>,
    model_revision: Option<String>,
    harness: Option<String>,
    status: String,
    autonomous: Option<bool>,
    live: bool,
    last_seen: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    ttl_seconds: i64,
}

fn id(value: &str) -> bool {
    !value.contains('/') && label(value).as_deref() == Some(value)
}

fn optional(value: &Option<String>, namespaced: bool) -> Option<&str> {
    value.as_deref().filter(|s| {
        if namespaced {
            label(s).as_deref() == Some(*s)
        } else {
            id(s)
        }
    })
}

impl Report {
    fn validate(&self, project: &str, at: DateTime<Utc>, current: bool) -> Result<()> {
        ensure!(
            self.source == "declared"
                && self.project == project
                && id(&self.agent_id)
                && id(&self.host)
                && !self.host.contains('.')
                && matches!(
                    self.status.as_str(),
                    "active" | "busy" | "running" | "blocked" | "idle" | "offline"
                )
                && (10..=3600).contains(&self.ttl_seconds)
                && self.last_seen <= at
                && self
                    .last_seen
                    .checked_add_signed(Duration::seconds(self.ttl_seconds))
                    == Some(self.expires_at)
                && self.live == current
                && current == (self.status != "offline" && self.expires_at > at),
            "Invalid or unscoped Science controller report"
        );
        Ok(())
    }

    fn project(&self, now: DateTime<Utc>) -> Value {
        let model = optional(&self.model, true);
        let revision = model.and_then(|_| optional(&self.model_revision, false));
        json!({
            "source":"declared", "agent_id":self.agent_id, "controller_host":self.host,
            "controller_model":model, "model_revision":revision, "harness":optional(&self.harness,false),
            "status":self.status, "live":self.live && self.expires_at > now,
            "autonomous":self.autonomous, "last_seen":self.last_seen.to_rfc3339(),
            "expires_at":self.expires_at.to_rfc3339()
        })
    }
}

pub(super) struct Presence {
    reports: Option<Snapshot>,
    status: &'static str,
}

impl Presence {
    pub(super) fn unavailable(status: &'static str) -> Self {
        Self {
            reports: None,
            status,
        }
    }

    pub(super) fn read(body: Value, org: Option<&str>, now: DateTime<Utc>) -> Result<Self> {
        ensure!(
            body["visibility"] == "private_included",
            "Private Science visibility required"
        );
        // Older responses did not identify the IAM organization. Never
        // consume their fields or assume they represent an empty project.
        if body.get("org").is_none() {
            return Ok(Self::unavailable("unsupported"));
        }
        let s: Snapshot = serde_json::from_value(body)
            .map_err(|_| anyhow::anyhow!("Invalid Science controller response"))?;
        ensure!(
            s.visibility == "private_included"
                && id(&s.org)
                && id(&s.project)
                && org.is_none_or(|o| o == s.org),
            "Science workspace mismatch"
        );
        ensure!(
            s.sources.reports == "ready"
                && matches!(
                    s.sources.presence.as_deref(),
                    None | Some("own_reports" | "project")
                )
                && s.total_scientists == s.scientists.len(),
            "Incomplete Science controller response"
        );
        ensure!(
            s.as_of <= now,
            "Science controller snapshot is from the future"
        );
        if now - s.as_of > Duration::seconds(FRESH_SECONDS) {
            return Ok(Self::unavailable("stale"));
        }
        let mut keys = HashSet::new();
        for (rows, current) in [(&s.scientists, true), (&s.stale_scientists, false)] {
            for r in rows {
                r.validate(&s.project, s.as_of, current)?;
                ensure!(
                    keys.insert((r.host.to_ascii_lowercase(), r.agent_id.to_ascii_lowercase())),
                    "Duplicate Science controller report"
                );
            }
        }
        Ok(Self {
            reports: Some(s),
            status: "ready",
        })
    }

    pub(super) fn workspace(&self) -> Option<(&str, &str)> {
        self.reports
            .as_ref()
            .map(|r| (r.org.as_str(), r.project.as_str()))
    }

    pub(super) fn ledger_project(&self) -> Option<&str> {
        self.reports
            .as_ref()
            .filter(|s| {
                s.sources.presence.as_deref() != Some("own_reports")
                    && s.sources.research.as_deref() == Some("ready")
            })
            .map(|s| s.project.as_str())
    }

    pub(super) fn attach(
        self,
        out: &mut Value,
        all: bool,
        limit: usize,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let Some(s) = self
            .reports
            .filter(|r| now >= r.as_of && now - r.as_of <= Duration::seconds(FRESH_SECONDS))
        else {
            let reason = if self.status == "ready" {
                "stale"
            } else {
                self.status
            };
            out["sources"]["controllers"] = json!(reason);
            out["controllers"] = Value::Null;
            out["degraded"]
                .as_array_mut()
                .context("Invalid Science report")?
                .push(json!(format!("Science controller reports {reason}")));
            return Ok(());
        };
        let scope = match s.sources.presence.as_deref() {
            Some("own_reports") => "own_reports",
            Some("project") => "project",
            _ => "unknown",
        };
        let mut live = Vec::new();
        let mut stale = Vec::new();
        for r in s.scientists.iter().chain(&s.stale_scientists) {
            if r.live && r.expires_at > now {
                live.push(r.project(now));
            } else if all {
                stale.push(r.project(now));
            }
        }
        out["sources"]["controllers"] = json!("ready");
        out["controller_scope"] = json!(scope);
        out["controller_org"] = json!(s.org);
        out["controller_project"] = json!(s.project);
        out["controllers_as_of"] = json!(s.as_of.to_rfc3339());
        out["controllers"] = Value::Array(live);
        if all {
            out["stale_controllers_partial"] = json!(stale.len() > limit);
            stale.truncate(limit);
            out["stale_controllers"] = Value::Array(stale);
        }
        Ok(())
    }
}

// GET /v1/zoo/fleet?include_scientists=true is separate from managed queue
// access. A signed device observation is never derived from a controller.
pub(super) fn zoo_controllers(
    response: hanzo_client::zoo::research::ScientistRoster,
    now: DateTime<Utc>,
) -> Result<Value> {
    ensure!(
        response.visibility == "private_included" && id(&response.org) && id(&response.project),
        "Private IAM organization and project required"
    );
    match response.scientist_source.as_deref() {
        Some("ready") => (),
        None | Some("unsupported") => {
            anyhow::bail!("Controller reports unsupported by this Zoo API")
        }
        _ => anyhow::bail!("Zoo controller reports unavailable"),
    }
    let scope = match response.scientist_scope.as_deref() {
        Some("own_reports") => "own_reports",
        Some("project") => "project",
        None => "unknown",
        _ => anyhow::bail!("Unexpected scientist visibility"),
    };
    let at = DateTime::parse_from_rfc3339(&response.generated_at)?.to_utc();
    ensure!(
        at <= now && now - at <= Duration::seconds(FRESH_SECONDS),
        "Zoo controller snapshot expired or from the future"
    );
    let mut seen = HashSet::new();
    let mut declarations = Vec::new();
    for row in response
        .scientists
        .context("Missing Zoo scientist reports")?
    {
        let last = DateTime::parse_from_rfc3339(&row.last_seen)?.to_utc();
        let until = DateTime::parse_from_rfc3339(&row.expires_at)?.to_utc();
        let r = Report {
            source: row.source,
            project: row.project,
            agent_id: row.agent_id,
            host: row.host,
            model: row.model,
            model_revision: row.model_revision,
            harness: row.harness,
            status: row.status,
            autonomous: row.autonomous,
            last_seen: last,
            expires_at: until,
            ttl_seconds: (until - last).num_seconds(),
            live: until > at,
        };
        r.validate(&response.project, at, true)?;
        ensure!(
            seen.insert((r.host.to_ascii_lowercase(), r.agent_id.to_ascii_lowercase())),
            "Duplicate Zoo controller report"
        );
        if until > now {
            declarations.push(r.project(now));
        }
    }
    Ok(json!({
        "org":response.org,"project":response.project,"visibility":response.visibility,
        "generated_at":response.generated_at,"scientist_source":"ready","scientist_scope":scope,
        "scientists":declarations
    }))
}
// The optional Zoo array is a separate registry. A machine label could be
// the intended target. A job ID, actor, session name or similar label cannot
// establish a join to a Research controller or a signed worker.
#[derive(Deserialize)]
struct ZooAgent {
    agent_id: String,
    source: String,
    last_heartbeat_at: DateTime<Utc>,
    ttl_seconds: i64,
    status: String,
    phase: Option<String>,
    machine_id: Option<String>,
    agent_harness: Option<String>,
    agent_llm: Option<String>,
    target_model: Option<String>,
    declared_autonomous: Option<bool>,
}

pub(super) struct ZooAgents {
    at: DateTime<Utc>,
    agents: Vec<ZooAgent>,
    partial: bool,
}

impl ZooAgents {
    pub(super) fn read(details: &mut Value) -> Option<Self> {
        let at = serde_json::from_value(details.get_mut("generated_at")?.take()).ok()?;
        let raw = details.get_mut("agents")?.as_array_mut()?;
        let mut agents = Vec::new();
        let mut seen = HashSet::new();
        let mut duplicates = HashSet::new();
        let mut partial = false;
        for row in raw {
            // Discard every occurrence of an ambiguous ID, even if one of
            // its reports cannot be decoded. Keep unrelated declarations.
            if let Some(name) = row.get("agent_id").and_then(Value::as_str) {
                if !seen.insert(name.to_owned()) {
                    duplicates.insert(name.to_owned());
                    partial = true;
                    continue;
                }
            }
            let Ok(a) = serde_json::from_value::<ZooAgent>(row.take()) else {
                partial = true;
                continue;
            };
            if a.source != "declared"
                || !zoo_agent_id(&a.agent_id)
                || !(1..=3600).contains(&a.ttl_seconds)
                || a.last_heartbeat_at > at
                || !matches!(
                    a.status.as_str(),
                    "active" | "stale" | "expired" | "completed" | "failed"
                )
            {
                partial = true;
                continue;
            }
            agents.push(a);
        }
        agents.retain(|a| !duplicates.contains(&a.agent_id));
        Some(Self {
            at,
            agents,
            partial,
        })
    }

    pub(super) fn attach(self, out: &mut Value, now: DateTime<Utc>) {
        if self.at > now || now - self.at > Duration::seconds(FRESH_SECONDS) {
            out["sources"]["zoo_agents"] = json!("stale");
            return;
        }
        let mut partial = self.partial;
        let mut rows = Vec::new();
        for a in self.agents {
            if a.status != "active" {
                continue;
            }
            let Some(until) = a
                .last_heartbeat_at
                .checked_add_signed(Duration::seconds(a.ttl_seconds))
            else {
                partial = true;
                continue;
            };
            if until <= now {
                continue;
            }
            let machine = optional(&a.machine_id, false).filter(|s| !s.contains('.'));
            let agent_model = optional(&a.agent_llm, true);
            let target_model = optional(&a.target_model, true);
            let incomplete = machine.is_none() || agent_model.is_none() || target_model.is_none();
            partial |= incomplete;
            rows.push(json!({
                "source": "declared", "agent_id": a.agent_id,
                "reported_machine": machine, "agent_model": agent_model, "target_model": target_model,
                "attribution_partial": incomplete,
                "harness": optional(&a.agent_harness, false), "phase": optional(&a.phase, false),
                "declared_autonomous": a.declared_autonomous,
                "last_heartbeat_at": a.last_heartbeat_at.to_rfc3339(), "expires_at": until.to_rfc3339()
            }));
        }
        if partial {
            if let Some(alerts) = out["degraded"].as_array_mut() {
                alerts.push(json!(
                    "Zoo attribution is partial. Some reports or labels are unavailable"
                ));
            }
        }
        out["sources"]["zoo_agents"] = json!(if partial { "partial" } else { "ready" });
        out["zoo_agents_as_of"] = json!(self.at.to_rfc3339());
        out["zoo_agents"] = if partial && rows.is_empty() {
            Value::Null
        } else {
            Value::Array(rows)
        };
    }
}

impl Presence {
    pub(super) fn read_zoo_reports(&self) -> bool {
        self.reports.as_ref().is_some_and(|s| {
            s.sources.presence.as_deref() == Some("project")
                || (s.sources.presence.is_none() && s.sources.research.as_deref() == Some("ready"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn time() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn declaration(agent: &str) -> Value {
        json!({
            "source": "declared", "agent_id": agent, "status": "active",
            "phase": "gate", "machine_id": "controller", "agent_llm": "org/model",
            "target_model": "zen7", "last_heartbeat_at": time(), "ttl_seconds": 60
        })
    }

    fn project_zoo(rows: Value, age: i64) -> Value {
        let mut details = json!({"generated_at": time(), "agents": rows});
        let mut out = json!({"sources": {}, "zoo_agents": null, "degraded": []});
        ZooAgents::read(&mut details)
            .unwrap()
            .attach(&mut out, time() + Duration::seconds(age));
        out
    }

    #[test]
    fn zoo_agent_ids_follow_fleet_grammar_and_privacy() {
        let at_limit = format!("agent:{}", "a".repeat(122));
        let out = project_zoo(json!([declaration(&at_limit)]), 0);
        assert_eq!(out["sources"]["zoo_agents"], "ready");
        assert_eq!(out["zoo_agents"][0]["agent_id"], at_limit);
        assert_eq!(out["zoo_agents"][0]["attribution_partial"], false);
        assert!(!zoo_agent_id(&"a".repeat(129)));
        for name in [
            "a/b",
            " agent",
            "unknown",
            "note:secret-text",
            "node.local:task",
            "lab:127.0.0.1",
        ] {
            assert!(!zoo_agent_id(name));
        }
    }

    #[test]
    fn zoo_roster_rejects_ambiguous_rows_independently() {
        let mut future = declaration("future");
        future["last_heartbeat_at"] = json!(time() + Duration::seconds(1));
        let out = project_zoo(
            json!([
                declaration("collides"), {"agent_id": "collides"},
                declaration("hidden.local"), null, declaration("agent:valid"), future
            ]),
            0,
        );
        assert_eq!(out["sources"]["zoo_agents"], "partial");
        assert_eq!(out["degraded"].as_array().unwrap().len(), 1);
        assert_eq!(out["zoo_agents"].as_array().unwrap().len(), 1);
        assert_eq!(out["zoo_agents"][0]["agent_id"], "agent:valid");
        assert!(!out.to_string().contains("hidden.local"));
        assert!(!out.to_string().contains("collides"));
    }

    #[test]
    fn zoo_roster_marks_partial_identity_and_preserves_expiry() {
        let mut declaration = declaration("agent:gate");
        declaration["machine_id"] = Value::Null;
        declaration.as_object_mut().unwrap().remove("target_model");
        declaration["declared_autonomous"] = json!(false);
        let out = project_zoo(json!([declaration]), 59);
        let row = &out["zoo_agents"][0];
        assert_eq!(out["sources"]["zoo_agents"], "partial");
        assert_eq!(row["attribution_partial"], true);
        assert!(row["target_model"].is_null() && row["reported_machine"].is_null());
        assert_eq!(row["agent_model"], "org/model");
        assert_eq!(row["declared_autonomous"], false);
        assert!(row.get("worker").is_none());
        let expired = project_zoo(json!([declaration]), 60);
        assert_eq!(expired["zoo_agents"], json!([]));
        let stale = project_zoo(json!([declaration]), 91);
        assert_eq!(stale["sources"]["zoo_agents"], "stale");
        assert!(stale["zoo_agents"].is_null());
    }

    #[test]
    fn zoo_roster_distinguishes_no_reports_from_invalid_reports() {
        let empty = project_zoo(json!([]), 0);
        assert_eq!(empty["sources"]["zoo_agents"], "ready");
        assert_eq!(empty["zoo_agents"], json!([]));
        let invalid = project_zoo(json!([{}]), 0);
        assert_eq!(invalid["sources"]["zoo_agents"], "partial");
        assert!(invalid["zoo_agents"].is_null());
    }

    fn report() -> Report {
        Report {
            source: "declared".into(),
            project: "scope".into(),
            agent_id: "investigator".into(),
            host: "controller".into(),
            model: None,
            model_revision: None,
            harness: None,
            status: "active".into(),
            autonomous: None,
            live: true,
            last_seen: time(),
            expires_at: time() + Duration::seconds(60),
            ttl_seconds: 60,
        }
    }
    #[test]
    fn reports_require_current_scoped_declarations() {
        let mut r = report();
        assert!(r.validate("scope", time(), true).is_ok());
        assert!(r.validate("other", time(), true).is_err());
        assert!(r.validate("scope", r.expires_at, true).is_err());
        assert!(r
            .validate("scope", r.last_seen - Duration::seconds(1), true)
            .is_err());
        r.ttl_seconds += 1;
        assert!(r.validate("scope", time(), true).is_err());
        r.ttl_seconds -= 1;
        r.source = "history".into();
        assert!(r.validate("scope", time(), true).is_err());
    }

    #[test]
    fn controller_projection_never_infers_autonomy_model_or_worker() {
        let mut r = report();
        r.model_revision = Some("revision".into());
        r.harness = Some("harness".into());
        for flag in [None, Some(false), Some(true)] {
            r.autonomous = flag;
            let out = r.project(time());
            assert_eq!(out["autonomous"], json!(flag));
            assert!(out["controller_model"].is_null() && out["model_revision"].is_null());
            assert!(out.get("worker").is_none() && out.get("target_model").is_none());
            assert_eq!(r.project(r.expires_at)["live"], false);
        }
    }

    #[test]
    fn unavailable_sources_cannot_imply_zero_controllers() {
        for reason in ["stale", "unavailable", "unsupported"] {
            let mut out = json!({"sources":{},"degraded":[]});
            Presence::unavailable(reason)
                .attach(&mut out, false, 1, time())
                .unwrap();
            assert!(out["controllers"].is_null());
            assert_eq!(out["sources"]["controllers"], reason);
            assert_eq!(out["degraded"].as_array().unwrap().len(), 1);
        }
    }
}
