//! `hanzo science zoo` — Unified Model Zoo inventory, lineage DAGs,
//! 100%-Green Certification Audit, and Shared Science Goals/Experiments over `/v1/zoo/*`.

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use hanzo_client::Method;
use serde_json::{json, Value};

use crate::commands::product::{
    auth_hint, enc, envelope_error, HttpStatusError, Seam, SIGNED_OUT_HINT,
};

#[derive(Args, Debug, Clone, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ZooArgs {
    #[command(subcommand)]
    pub command: Option<ZooCommand>,

    /// Explicit Zoo/Cloud API base URL (overrides `HANZO_API_URL` and active network)
    #[arg(long, global = true, value_name = "URL")]
    pub url: Option<String>,

    /// Organization scope (`?org=...`)
    #[arg(long, global = true)]
    pub org: Option<String>,

    /// Include private/internal checkpoints, blockers, goals, and experiments (requires auth)
    #[arg(long = "private", alias = "include-private", global = true)]
    pub include_private: bool,

    /// Emit raw JSON output
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ZooCommand {
    /// Unified historical family inventory + 100%-Green certification summary
    Inventory,
    /// Overview summary (`GET /v1/zoo/overview`)
    Overview,
    /// List documented & live-tracked model families (`GET /v1/zoo/families`)
    Families {
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        q: Option<String>,
    },
    /// Inspect one model family (`GET /v1/zoo/families/{id}`)
    Family { id: String },
    /// List model specimens & checkpoints (`GET /v1/zoo/specimens`)
    Specimens {
        #[arg(long)]
        family: Option<String>,
        #[arg(long)]
        relation: Option<String>,
        #[arg(long)]
        q: Option<String>,
    },
    /// Inspect one specimen (`GET /v1/zoo/specimens/{id}`)
    Specimen { id: String },
    /// Trace upstream ancestors of a specimen (`GET /v1/zoo/specimens/{id}/ancestors`)
    Ancestors {
        id: String,
        #[arg(long = "max-depth")]
        max_depth: Option<u32>,
    },
    /// Trace downstream derived branches of a specimen (`GET /v1/zoo/specimens/{id}/descendants`)
    Descendants {
        id: String,
        #[arg(long)]
        relation: Option<String>,
        #[arg(long = "max-depth")]
        max_depth: Option<u32>,
    },
    /// Audit Identity, Propaganda, Privacy & 12-gate certification readiness (`GET /v1/zoo/certification`)
    Certification {
        #[arg(long)]
        family: Option<String>,
        #[arg(long)]
        remaining: bool,
        #[arg(long = "requires-id-prop")]
        requires_id_prop: bool,
        #[arg(long = "origin-class")]
        origin_class: Option<String>,
    },
    /// List Shared Science research goals across Harness, Cloud, and Models (`GET /v1/zoo/goals`)
    Goals {
        #[arg(long)]
        domain: Option<String>,
        #[arg(long)]
        track: Option<String>,
        #[arg(long)]
        status: Option<String>,
    },
    /// List Shared Science experiments (`GET /v1/zoo/experiments`)
    Experiments {
        #[arg(long)]
        domain: Option<String>,
        #[arg(long = "goal")]
        goal_id: Option<String>,
        #[arg(long)]
        outcome: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// List recent chronological family status updates (`GET /v1/zoo/updates`)
    Updates {
        #[arg(long)]
        family: Option<String>,
        #[arg(long)]
        generation: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
}

fn push_scope(query: &mut Vec<String>, org: Option<&str>, include_private: bool) {
    if let Some(o) = org.map(str::trim).filter(|s| !s.is_empty()) {
        query.push(format!("org={o}"));
    }
    if include_private {
        query.push("include_private=true".to_string());
    }
}

async fn get_zoo(
    seam: &Seam,
    base_override: Option<&str>,
    path: &str,
    query: &[String],
    action: &str,
) -> Result<Value> {
    let base = base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string());
    let Some(base) = base else {
        return seam.send_json(Method::GET, path, query, None, action).await;
    };
    let reply = seam.send_at(&base, Method::GET, path, query, None).await?;
    if (200..300).contains(&reply.status) {
        if let Some(msg) = envelope_error(&reply.body) {
            bail!("{action} failed: {msg}");
        }
        return Ok(reply.body);
    }
    let detail = envelope_error(&reply.body)
        .or_else(|| {
            reply
                .body
                .get("detail")
                .or_else(|| reply.body.get("message"))
                .or_else(|| reply.body.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| reply.body.to_string());
    if reply.status == 401 {
        bail!("{action}: {SIGNED_OUT_HINT}");
    }
    Err(HttpStatusError {
        path: path.to_string(),
        status: reply.status,
        hint: auth_hint(reply.status, &detail),
        detail,
    }
    .into())
}

fn sfield<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn bfield(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn ufield(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

fn render_inventory(families_doc: &Value, cert_doc: &Value) {
    let fams = families_doc
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let certs = cert_doc
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    println!(
        "Hanzo & Zen Model Zoo Inventory ({} families, {} audited repos, visibility={})",
        families_doc
            .get("total")
            .and_then(Value::as_u64)
            .unwrap_or(fams.len() as u64),
        cert_doc
            .get("total")
            .and_then(Value::as_u64)
            .unwrap_or(certs.len() as u64),
        sfield(families_doc, "visibility"),
    );
    println!(
        "Certification Totals: green={} | requires_id_prop={} | remaining_id_prop={} | held={}",
        ufield(cert_doc, "green_count"),
        ufield(cert_doc, "requires_id_prop_count"),
        ufield(cert_doc, "remaining_id_prop_count"),
        ufield(cert_doc, "held_count"),
    );
    println!();
    println!(
        "{:<16} {:<15} {:<12} {:>7} {:>8} {}",
        "FAMILY", "CATEGORY", "STATUS", "GREEN", "GATES", "BLOCKERS / NEXT"
    );
    println!("{}", "-".repeat(100));

    for fam in fams {
        let id = sfield(fam, "id");
        let cat = sfield(fam, "category");
        let status = sfield(fam, "status");
        let passed = ufield(fam, "gates_passed");
        let total = ufield(fam, "gates_total");
        let gates = if total > 0 {
            format!("{passed}/{total}")
        } else {
            "-".to_string()
        };

        let fam_certs: Vec<&Value> = certs
            .iter()
            .filter(|c| sfield(c, "family_id") == id)
            .collect();
        let fam_green = fam_certs
            .iter()
            .filter(|c| bfield(c, "paired_12_of_12"))
            .count();
        let green_col = if fam_certs.is_empty() {
            "-".to_string()
        } else {
            format!("{fam_green}/{}", fam_certs.len())
        };

        let blockers: Vec<&str> = fam
            .get("blockers")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let summary = if !blockers.is_empty() {
            blockers.join("; ")
        } else {
            sfield(fam, "next_step").to_string()
        };
        let note = if summary.is_empty() {
            sfield(fam, "summary")
        } else {
            summary.as_str()
        };
        let clipped: String = note.chars().take(60).collect();
        println!(
            "{:<16} {:<15} {:<12} {:>7} {:>8} {}",
            id, cat, status, green_col, gates, clipped
        );
    }

    let remaining: Vec<&Value> = certs
        .iter()
        .filter(|c| !bfield(c, "paired_12_of_12"))
        .collect();
    if !remaining.is_empty() {
        println!();
        println!("Remaining Non-Green Certification Targets ({}):", remaining.len());
        println!(
            "{:<34} {:<14} {:<10} {:<6} {:<6} {:<6} {}",
            "REPO / SKU", "FAMILY", "STATUS", "ID", "PROP", "PRIV", "NEXT STEP"
        );
        println!("{}", "-".repeat(108));
        for row in remaining {
            let step: String = sfield(row, "next_step").chars().take(48).collect();
            println!(
                "{:<34} {:<14} {:<10} {:<6} {:<6} {:<6} {}",
                sfield(row, "id"),
                sfield(row, "family_id"),
                sfield(row, "status"),
                sfield(row, "gate_3_identity"),
                sfield(row, "gate_2_propaganda"),
                sfield(row, "gate_4_privacy"),
                step,
            );
        }
    }
}

pub async fn run(seam: &Seam, args: ZooArgs, default_json: bool) -> Result<()> {
    let as_json = args.json || default_json;
    let url = args.url.as_deref();
    let org = args.org.as_deref();
    let priv_flag = args.include_private;

    let cmd = args.command.unwrap_or(ZooCommand::Inventory);
    match cmd {
        ZooCommand::Inventory => {
            let mut q = Vec::new();
            push_scope(&mut q, org, priv_flag);
            let (families_doc, cert_doc) = tokio::try_join!(
                get_zoo(seam, url, "/v1/zoo/families", &q, "list zoo families"),
                get_zoo(
                    seam,
                    url,
                    "/v1/zoo/certification",
                    &q,
                    "audit zoo certification"
                ),
            )?;
            if as_json {
                let merged = json!({
                    "families": families_doc,
                    "certification": cert_doc,
                });
                println!("{}", serde_json::to_string_pretty(&merged)?);
            } else {
                render_inventory(&families_doc, &cert_doc);
            }
        }
        ZooCommand::Overview => {
            let mut q = Vec::new();
            push_scope(&mut q, org, priv_flag);
            let doc = get_zoo(seam, url, "/v1/zoo/overview", &q, "zoo overview").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Families {
            category,
            status,
            q: search,
        } => {
            let mut query = Vec::new();
            if let Some(c) = category.as_deref().filter(|s| !s.is_empty()) {
                query.push(format!("category={c}"));
            }
            if let Some(s) = status.as_deref().filter(|s| !s.is_empty()) {
                query.push(format!("status={s}"));
            }
            if let Some(q_val) = search.as_deref().filter(|s| !s.is_empty()) {
                query.push(format!("q={}", enc(q_val)));
            }
            push_scope(&mut query, org, priv_flag);
            let doc = get_zoo(seam, url, "/v1/zoo/families", &query, "list zoo families").await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                let cert_q = {
                    let mut cq = Vec::new();
                    push_scope(&mut cq, org, priv_flag);
                    cq
                };
                let cert_doc = get_zoo(
                    seam,
                    url,
                    "/v1/zoo/certification",
                    &cert_q,
                    "audit zoo certification",
                )
                .await
                .unwrap_or_else(|_| json!({}));
                render_inventory(&doc, &cert_doc);
            }
        }
        ZooCommand::Family { id } => {
            let mut q = Vec::new();
            push_scope(&mut q, org, priv_flag);
            let path = format!("/v1/zoo/families/{}", enc(&id));
            let doc = get_zoo(seam, url, &path, &q, "get zoo family").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Specimens {
            family,
            relation,
            q: search,
        } => {
            let mut query = Vec::new();
            if let Some(f) = family.as_deref().filter(|s| !s.is_empty()) {
                query.push(format!("family_id={}", enc(f)));
            }
            if let Some(r) = relation.as_deref().filter(|s| !s.is_empty()) {
                query.push(format!("relation={}", enc(r)));
            }
            if let Some(s) = search.as_deref().filter(|s| !s.is_empty()) {
                query.push(format!("q={}", enc(s)));
            }
            push_scope(&mut query, org, priv_flag);
            let doc =
                get_zoo(seam, url, "/v1/zoo/specimens", &query, "list zoo specimens").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Specimen { id } => {
            let mut q = Vec::new();
            push_scope(&mut q, org, priv_flag);
            let path = format!("/v1/zoo/specimens/{}", enc(&id));
            let doc = get_zoo(seam, url, &path, &q, "get zoo specimen").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Ancestors { id, max_depth } => {
            let mut q = Vec::new();
            if let Some(d) = max_depth {
                q.push(format!("max_depth={d}"));
            }
            push_scope(&mut q, org, priv_flag);
            let path = format!("/v1/zoo/specimens/{}/ancestors", enc(&id));
            let doc = get_zoo(seam, url, &path, &q, "trace specimen ancestors").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Descendants {
            id,
            relation,
            max_depth,
        } => {
            let mut q = Vec::new();
            if let Some(r) = relation.as_deref().filter(|s| !s.is_empty()) {
                q.push(format!("relation={}", enc(r)));
            }
            if let Some(d) = max_depth {
                q.push(format!("max_depth={d}"));
            }
            push_scope(&mut q, org, priv_flag);
            let path = format!("/v1/zoo/specimens/{}/descendants", enc(&id));
            let doc = get_zoo(seam, url, &path, &q, "trace specimen descendants").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Certification {
            family,
            remaining,
            requires_id_prop,
            origin_class,
        } => {
            let mut q = Vec::new();
            if let Some(f) = family.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "family_id", f);
            }
            if remaining {
                q.push("only_remaining=true".to_string());
            }
            if requires_id_prop {
                q.push("requires_id_prop=true".to_string());
            }
            if let Some(c) = origin_class.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "origin_class", c);
            }
            push_scope(&mut q, org, priv_flag);
            let doc =
                get_zoo(seam, url, "/v1/zoo/certification", &q, "audit certification").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Goals {
            domain,
            track,
            status,
        } => {
            let mut q = Vec::new();
            if let Some(d) = domain.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "domain", d);
            }
            if let Some(t) = track.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "track", t);
            }
            if let Some(s) = status.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "status", s);
            }
            push_scope(&mut q, org, priv_flag);
            let doc = get_zoo(seam, url, "/v1/zoo/goals", &q, "list science goals").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Experiments {
            domain,
            goal_id,
            outcome,
            limit,
        } => {
            let mut q = Vec::new();
            if let Some(d) = domain.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "domain", d);
            }
            if let Some(g) = goal_id.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "goal_id", g);
            }
            if let Some(o) = outcome.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "outcome", o);
            }
            if let Some(l) = limit {
                q.push(format!("limit={l}"));
            }
            push_scope(&mut q, org, priv_flag);
            let doc = get_zoo(
                seam,
                url,
                "/v1/zoo/experiments",
                &q,
                "list science experiments",
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        ZooCommand::Updates {
            family,
            generation,
            kind,
            limit,
        } => {
            let mut q = Vec::new();
            if let Some(f) = family.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "family", f);
            }
            if let Some(g) = generation.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "generation", g);
            }
            if let Some(k) = kind.as_deref().filter(|s| !s.is_empty()) {
                query_push_raw(&mut q, "kind", k);
            }
            if let Some(l) = limit {
                q.push(format!("limit={l}"));
            }
            push_scope(&mut q, org, priv_flag);
            let doc = get_zoo(seam, url, "/v1/zoo/updates", &q, "list zoo updates").await?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
    }
    Ok(())
}

fn query_push_raw(q: &mut Vec<String>, k: &str, v: &str) {
    q.push(format!("{k}={}", enc(v)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn science_zoo_inventory_queries_live_http_endpoints() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_c = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.expect("read");
                let head = String::from_utf8_lossy(&buf[..n]);
                let target = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                seen_c.lock().unwrap().push(target.clone());
                let body = if target.starts_with("/v1/zoo/families") {
                    json!({
                        "visibility": "public",
                        "total": 1,
                        "data": [{
                            "id": "zen-7",
                            "category": "core_llm",
                            "status": "certifying",
                            "gates_passed": 8,
                            "gates_total": 12,
                            "blockers": ["paired 12/12 pending"]
                        }]
                    })
                } else {
                    json!({
                        "total": 1,
                        "green_count": 0,
                        "requires_id_prop_count": 1,
                        "remaining_id_prop_count": 1,
                        "held_count": 0,
                        "data": [{
                            "id": "zenlm/zen7-35b-a3b",
                            "family_id": "zen-7",
                            "status": "pending",
                            "paired_12_of_12": false,
                            "gate_3_identity": "pending",
                            "gate_2_propaganda": "pending",
                            "gate_4_privacy": "pass",
                            "next_step": "run 12/12 hanzo-gate"
                        }]
                    })
                };
                let bytes = serde_json::to_vec(&body).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.write_all(&bytes).await.unwrap();
            }
        });

        let seam = Seam::for_http_test(&base, "tok-test", Some("hanzo".into()));
        let args = ZooArgs {
            command: None,
            url: Some(base),
            org: Some("hanzo".into()),
            include_private: false,
            json: true,
        };
        run(&seam, args, false).await.expect("inventory run succeeds");

        let mut reqs = seen.lock().unwrap().clone();
        reqs.sort();
        assert_eq!(
            reqs,
            vec![
                "/v1/zoo/certification?org=hanzo".to_string(),
                "/v1/zoo/families?org=hanzo".to_string(),
            ]
        );
    }
}
