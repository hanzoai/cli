//! `hanzo inbox` — Hanzo inbox, execution requests, and approval
//! workflows (`GET /v1/inbox/overview`, `POST /v1/inbox/requests`,
//! `POST /v1/inbox/approvals/{id}/decide`).

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use colored::*;
use hanzo_client::Method;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::commands::product::{enc, Seam};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

#[derive(Args, Debug, Clone)]
#[command(args_conflicts_with_subcommands = true)]
pub struct InboxArgs {
    #[command(subcommand)]
    pub command: Option<InboxCommand>,

    /// Emit raw JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum InboxCommand {
    /// List Hanzo inbox items, counts, and pending approvals (`GET /v1/inbox/overview`)
    #[command(visible_alias = "ls")]
    List {
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Approve a pending Hanzo inbox approval (`POST /v1/inbox/approvals/{id}/decide`)
    Approve {
        /// Approval ID
        id: String,
        /// Optional approval note
        #[arg(long, alias = "reason")]
        note: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Approve and continue a paused or waiting Hanzo inbox approval (`POST /v1/inbox/approvals/{id}/decide`)
    Continue {
        /// Approval ID
        id: String,
        /// Optional continuation note
        #[arg(long, alias = "reason")]
        note: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Deny a pending Hanzo inbox approval (`POST /v1/inbox/approvals/{id}/decide`)
    Deny {
        /// Approval ID
        id: String,
        /// Optional denial reason
        #[arg(long, alias = "note")]
        reason: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a Hanzo execution / device request (`POST /v1/inbox/requests`)
    Request {
        /// Request title
        #[arg(long)]
        title: String,
        /// Required execution class
        #[arg(long = "class", value_parser = ["cuda", "rocm", "metal", "cpu", "vulkan", "inference", "train"])]
        execution_class: String,
        /// Target device ID
        #[arg(long)]
        device: Option<String>,
        /// Required CPU architecture
        #[arg(long, value_parser = ["arm64", "amd64"])]
        arch: Option<String>,
        /// Scheduled execution timestamp (RFC 3339)
        #[arg(long)]
        schedule: Option<String>,
        /// Command to execute
        #[arg(long)]
        command: Option<String>,
        /// Request summary
        #[arg(long)]
        summary: Option<String>,
        /// Request priority
        #[arg(long, value_parser = ["low", "normal", "high", "urgent"])]
        priority: Option<String>,
        /// Optional thread ID
        #[arg(long = "thread")]
        thread_id: Option<String>,
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
}

fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxCounts {
    #[serde(default, deserialize_with = "null_as_default")]
    pub open_items: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub unread_items: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub pending_approvals: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub pending_device_requests: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InboxItem {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub title: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub status: String,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub unread: bool,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub required_execution_class: Option<String>,
    #[serde(default)]
    pub required_arch: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InboxApproval {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub status: String,
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub required_execution_class: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InboxOverviewResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    pub counts: InboxCounts,
    #[serde(default, deserialize_with = "null_as_default")]
    pub items: Vec<InboxItem>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub approvals: Vec<InboxApproval>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateInboxRequest {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_device_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_arch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_execution_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalDecision {
    Approved,
    Denied,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecideApprovalRequest {
    pub decision: ApprovalDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub async fn run(cfg: &mut Config, args: InboxArgs) -> Result<()> {
    match args.command {
        None => list(cfg, args.json).await,
        Some(InboxCommand::List { json }) => list(cfg, json).await,
        Some(InboxCommand::Approve { id, note, json }) => {
            decide(
                cfg,
                &id,
                ApprovalDecision::Approved,
                note.as_deref(),
                false,
                json,
            )
            .await
        }
        Some(InboxCommand::Continue { id, note, json }) => {
            decide(
                cfg,
                &id,
                ApprovalDecision::Approved,
                note.as_deref(),
                true,
                json,
            )
            .await
        }
        Some(InboxCommand::Deny { id, reason, json }) => {
            decide(
                cfg,
                &id,
                ApprovalDecision::Denied,
                reason.as_deref(),
                false,
                json,
            )
            .await
        }
        Some(InboxCommand::Request {
            title,
            execution_class,
            device,
            arch,
            schedule,
            command,
            summary,
            priority,
            thread_id,
            json,
        }) => {
            let req = build_create_request(
                &title,
                &execution_class,
                device.as_deref(),
                arch.as_deref(),
                schedule.as_deref(),
                command.as_deref(),
                summary.as_deref(),
                priority.as_deref(),
                thread_id.as_deref(),
            )?;
            create_request(cfg, req, json).await
        }
    }
}

fn clean_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_create_request(
    title: &str,
    execution_class: &str,
    device: Option<&str>,
    arch: Option<&str>,
    schedule: Option<&str>,
    command: Option<&str>,
    summary: Option<&str>,
    priority: Option<&str>,
    thread_id: Option<&str>,
) -> Result<CreateInboxRequest> {
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        bail!("request title cannot be empty");
    }
    let trimmed_class = execution_class.trim();
    if trimmed_class.is_empty() {
        bail!("execution class cannot be empty");
    }
    let schedule_at = match schedule.map(str::trim) {
        Some("") => bail!("--schedule cannot be empty"),
        Some(ts) => {
            chrono::DateTime::parse_from_rfc3339(ts)
                .with_context(|| format!("invalid --schedule RFC 3339 timestamp: {ts}"))?;
            Some(ts.to_string())
        }
        None => None,
    };
    Ok(CreateInboxRequest {
        title: trimmed_title.to_string(),
        summary: clean_opt(summary),
        source_device_id: None,
        source_device_name: None,
        target_device_id: clean_opt(device),
        required_arch: clean_opt(arch),
        required_execution_class: Some(trimmed_class.to_string()),
        command: clean_opt(command),
        schedule_at,
        priority: clean_opt(priority),
        thread_id: clean_opt(thread_id),
    })
}

pub(crate) fn build_decide_request(
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> DecideApprovalRequest {
    DecideApprovalRequest {
        decision,
        reason: clean_opt(reason),
    }
}

pub(crate) fn approval_decide_path(id: &str) -> Result<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("approval ID cannot be empty");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('/') {
        bail!("invalid approval ID {trimmed:?}");
    }
    Ok(format!("/v1/inbox/approvals/{}/decide", enc(trimmed)))
}

pub(crate) fn format_json(val: &Value) -> Result<String> {
    serde_json::to_string_pretty(val).context("serializing JSON output")
}

pub(crate) fn decode_inbox_overview(val: &Value) -> Result<InboxOverviewResponse> {
    let target = val.get("data").filter(|d| d.is_object()).unwrap_or(val);
    serde_json::from_value(target.clone()).context("decoding Hanzo inbox overview response")
}

async fn fetch_inbox_overview(seam: &Seam) -> Result<(Value, InboxOverviewResponse)> {
    let val = seam
        .send_json(
            Method::GET,
            "/v1/inbox/overview",
            &[],
            None,
            "fetch Hanzo inbox overview",
        )
        .await?;
    let overview = decode_inbox_overview(&val)?;
    Ok((val, overview))
}

async fn post_decide(seam: &Seam, id: &str, req: &DecideApprovalRequest) -> Result<Value> {
    let path = approval_decide_path(id)?;
    let body = serde_json::to_value(req).context("serializing approval decision")?;
    seam.send_json(
        Method::POST,
        &path,
        &[],
        Some(body),
        &format!("{} approval {id}", req.decision.as_str()),
    )
    .await
}

async fn post_request(seam: &Seam, req: &CreateInboxRequest) -> Result<Value> {
    let body = serde_json::to_value(req).context("serializing Hanzo inbox request")?;
    seam.send_json(
        Method::POST,
        "/v1/inbox/requests",
        &[],
        Some(body),
        "create Hanzo inbox request",
    )
    .await
}

async fn list(cfg: &mut Config, as_json: bool) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let (val, overview) = fetch_inbox_overview(&seam).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!("{}", render_inbox_overview(&overview));
    Ok(())
}

pub(crate) fn render_inbox_overview(overview: &InboxOverviewResponse) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{}  open: {}  unread: {}  pending approvals: {}  device requests: {}\n",
        "Inbox".bold(),
        overview.counts.open_items,
        overview.counts.unread_items,
        overview.counts.pending_approvals,
        overview.counts.pending_device_requests
    ));

    if !overview.approvals.is_empty() {
        out.push_str(&format!("\n{}\n", "Approvals:".bold()));
        for a in &overview.approvals {
            let status = if a.status.is_empty() {
                a.decision.as_deref().unwrap_or("pending")
            } else {
                a.status.as_str()
            };
            let title = a.title.as_deref().unwrap_or("-");
            let class = a.required_execution_class.as_deref().unwrap_or("-");
            let dev = a.target_device_id.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "  {}  {:<10}  {:<24}  class={}  device={}\n",
                a.id.cyan(),
                status,
                title,
                class,
                dev
            ));
        }
    }

    if !overview.items.is_empty() {
        out.push_str(&format!("\n{}\n", "Items:".bold()));
        for it in &overview.items {
            let mark = if it.unread {
                "●".yellow()
            } else {
                "○".dimmed()
            };
            let prio = it.priority.as_deref().unwrap_or("normal");
            let class = it.required_execution_class.as_deref().unwrap_or("-");
            let dev = it.target_device_id.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "  {mark} {}  {:<10}  {:<8}  {:<28}  class={}  device={}\n",
                it.id, it.status, prio, it.title, class, dev
            ));
        }
    }

    if overview.approvals.is_empty() && overview.items.is_empty() {
        out.push_str("  inbox is clear\n");
    }
    out
}

async fn decide(
    cfg: &mut Config,
    id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
    is_continue: bool,
    as_json: bool,
) -> Result<()> {
    let trimmed_id = id.trim();
    let req = build_decide_request(decision, reason);
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let val = post_decide(&seam, trimmed_id, &req).await?;
    if as_json {
        let out = if val.is_null() {
            json!({
                "id": trimmed_id,
                "decision": req.decision,
                "continued": is_continue,
                "reason": req.reason,
            })
        } else {
            val
        };
        println!("{}", format_json(&out)?);
        return Ok(());
    }
    print!("{}", render_decision(trimmed_id, &req, is_continue, &val));
    Ok(())
}

pub(crate) fn render_decision(
    id: &str,
    req: &DecideApprovalRequest,
    is_continue: bool,
    resp: &Value,
) -> String {
    let icon = match req.decision {
        ApprovalDecision::Approved => "✓".green().to_string(),
        ApprovalDecision::Denied => "✗".red().to_string(),
    };
    let verb = if is_continue {
        "continued"
    } else {
        req.decision.as_str()
    };
    let status = resp
        .get("status")
        .or_else(|| resp.get("approval").and_then(|a| a.get("status")))
        .or_else(|| resp.get("item").and_then(|i| i.get("status")))
        .and_then(Value::as_str);
    let mut out = if is_continue {
        let st = status.unwrap_or("approved");
        format!(
            "{icon} {verb} approval {id} (decision: {}, status: {st})\n",
            req.decision.as_str()
        )
    } else if let Some(st) = status {
        format!("{icon} {verb} approval {id} (status: {st})\n")
    } else {
        format!("{icon} {verb} approval {id}\n")
    };
    if let Some(ref r) = req.reason {
        out.push_str(&format!("  note: {r}\n"));
    }
    if let Some(next_id) = resp
        .get("session_id")
        .or_else(|| resp.get("next"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("  continuation: {next_id}\n"));
    }
    out
}

async fn create_request(cfg: &mut Config, req: CreateInboxRequest, as_json: bool) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    let val = post_request(&seam, &req).await?;
    if as_json {
        println!("{}", format_json(&val)?);
        return Ok(());
    }
    print!("{}", render_created_request(&req, &val));
    Ok(())
}

pub(crate) fn render_created_request(req: &CreateInboxRequest, resp: &Value) -> String {
    let item_id = resp
        .get("item")
        .and_then(|i| i.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let approval_id = resp
        .get("approval")
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let class = req.required_execution_class.as_deref().unwrap_or("-");
    let mut out = format!(
        "{} created Hanzo request {:?} (class: {class})\n",
        "✓".green(),
        req.title
    );
    if !item_id.is_empty() {
        out.push_str(&format!("  item:     {item_id}\n"));
    }
    if !approval_id.is_empty() {
        out.push_str(&format!("  approval: {approval_id}\n"));
        out.push_str(&format!("  decide:   hanzo inbox approve {approval_id}\n"));
    }
    if let Some(ref dev) = req.target_device_id {
        out.push_str(&format!("  device:   {dev}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server(
        expected_method: &'static str,
        expected_path: &'static str,
        status_line: &'static str,
        response_body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first = req.lines().next().unwrap_or("");
            assert!(
                first.starts_with(&format!("{expected_method} {expected_path} ")),
                "unexpected request line: {first} (expected {expected_method} {expected_path})"
            );
            let lower = req.to_ascii_lowercase();
            assert!(
                lower.contains("authorization: bearer test-jwt-123"),
                "missing bearer auth: {req}"
            );
            assert!(
                lower.contains("x-org-id: hanzo"),
                "missing x-org-id header: {req}"
            );
            let reply = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
            req
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn create_request_serializes_exact_contract_fields() {
        let req = build_create_request(
            "Run fine-tune on DGX",
            "cuda",
            Some("dev_dgx01"),
            Some("arm64"),
            Some("2026-12-16T12:00:00Z"),
            Some("python train.py"),
            Some("LoRA pass"),
            Some("high"),
            Some("thr_99"),
        )
        .unwrap();

        let val = serde_json::to_value(&req).unwrap();
        assert_eq!(
            val,
            json!({
                "title": "Run fine-tune on DGX",
                "summary": "LoRA pass",
                "target_device_id": "dev_dgx01",
                "required_arch": "arm64",
                "required_execution_class": "cuda",
                "command": "python train.py",
                "schedule_at": "2026-12-16T12:00:00Z",
                "priority": "high",
                "thread_id": "thr_99"
            })
        );

        let minimal = build_create_request(
            "CPU check",
            "cpu",
            None,
            None,
            None,
            None,
            Some("   "),
            None,
            None,
        )
        .unwrap();
        let min_val = serde_json::to_value(&minimal).unwrap();
        assert_eq!(
            min_val,
            json!({
                "title": "CPU check",
                "required_execution_class": "cpu"
            })
        );
    }

    #[test]
    fn create_request_validates_title_and_schedule() {
        assert!(
            build_create_request("   ", "cuda", None, None, None, None, None, None, None).is_err()
        );

        assert!(build_create_request(
            "Bad schedule",
            "cuda",
            None,
            None,
            Some("not-a-timestamp"),
            None,
            None,
            None,
            None
        )
        .is_err());
    }

    #[test]
    fn decide_payloads_match_approve_continue_and_deny_contracts() {
        let approve = build_decide_request(ApprovalDecision::Approved, Some("ship it"));
        assert_eq!(
            serde_json::to_value(&approve).unwrap(),
            json!({ "decision": "approved", "reason": "ship it" })
        );

        let cont = build_decide_request(ApprovalDecision::Approved, None);
        assert_eq!(
            serde_json::to_value(&cont).unwrap(),
            json!({ "decision": "approved" })
        );
        let cont_rendered = render_decision(
            "apr_1",
            &cont,
            true,
            &json!({"status": "running", "session_id": "sess_7"}),
        );
        assert!(cont_rendered.contains("continued approval apr_1"));
        assert!(cont_rendered.contains("decision: approved"));
        assert!(cont_rendered.contains("status: running"));
        assert!(cont_rendered.contains("continuation: sess_7"));

        let deny = build_decide_request(ApprovalDecision::Denied, Some("wrong GPU"));
        assert_eq!(
            serde_json::to_value(&deny).unwrap(),
            json!({ "decision": "denied", "reason": "wrong GPU" })
        );
    }

    #[test]
    fn approval_decide_path_validates_and_encodes_id() {
        assert!(approval_decide_path("").is_err());
        assert!(approval_decide_path("..").is_err());
        assert!(approval_decide_path("a/b").is_err());
        assert_eq!(
            approval_decide_path("apr_123").unwrap(),
            "/v1/inbox/approvals/apr_123/decide"
        );
        assert_eq!(
            approval_decide_path("apr?foo=bar").unwrap(),
            "/v1/inbox/approvals/apr%3Ffoo%3Dbar/decide"
        );
    }

    #[test]
    fn inbox_overview_deserializes_and_renders_json_and_human() {
        let raw = json!({
            "counts": {
                "open_items": 3,
                "unread_items": 2,
                "pending_approvals": 1,
                "pending_device_requests": 1
            },
            "items": [
                {
                    "id": "itm_1",
                    "title": "Train Zen7 LoRA",
                    "status": "pending",
                    "priority": "high",
                    "unread": true,
                    "target_device_id": "dev_dgx01",
                    "required_execution_class": "cuda"
                }
            ],
            "approvals": [
                {
                    "id": "apr_1",
                    "item_id": "itm_1",
                    "title": "Train Zen7 LoRA",
                    "status": "pending",
                    "target_device_id": "dev_dgx01",
                    "required_execution_class": "cuda"
                }
            ]
        });

        let overview = decode_inbox_overview(&raw).unwrap();
        assert_eq!(overview.counts.open_items, 3);
        assert_eq!(overview.counts.unread_items, 2);
        assert_eq!(overview.counts.pending_approvals, 1);
        assert_eq!(overview.counts.pending_device_requests, 1);
        assert_eq!(overview.items.len(), 1);
        assert_eq!(overview.approvals.len(), 1);

        let rendered = render_inbox_overview(&overview);
        assert!(rendered.contains("Inbox"));
        assert!(rendered.contains("apr_1"));
        assert!(rendered.contains("itm_1"));

        let json_out = format_json(&raw).unwrap();
        let roundtrip: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(roundtrip, raw);
    }

    #[tokio::test]
    async fn inbox_client_hits_overview_requests_and_decide_endpoints() {
        let overview_body = r#"{"counts":{"open_items":1,"unread_items":1,"pending_approvals":1,"pending_device_requests":1},"items":[{"id":"itm_1","title":"Build","status":"pending","unread":true}],"approvals":[{"id":"apr_1","status":"pending","title":"Build"}]}"#;
        let (base, srv) =
            spawn_mock_server("GET", "/v1/inbox/overview", "200 OK", overview_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let (_, overview) = fetch_inbox_overview(&seam).await.unwrap();
        assert_eq!(overview.counts.pending_approvals, 1);
        assert_eq!(overview.approvals[0].id, "apr_1");
        srv.await.unwrap();

        let created_body = r#"{"item":{"id":"itm_2","title":"Eval"},"approval":{"id":"apr_2","status":"pending"}}"#;
        let (base, srv) =
            spawn_mock_server("POST", "/v1/inbox/requests", "201 Created", created_body).await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let req = build_create_request(
            "Eval",
            "metal",
            Some("dev_mac"),
            Some("arm64"),
            None,
            Some("cargo test"),
            None,
            Some("normal"),
            None,
        )
        .unwrap();
        let created = post_request(&seam, &req).await.unwrap();
        assert_eq!(created["item"]["id"], "itm_2");
        assert_eq!(created["approval"]["id"], "apr_2");
        let raw_req = srv.await.unwrap();
        assert!(
            raw_req.contains(r#""required_execution_class":"metal""#),
            "{raw_req}"
        );
        assert!(
            raw_req.contains(r#""target_device_id":"dev_mac""#),
            "{raw_req}"
        );

        let decide_body = r#"{"status":"approved","decision":"approved"}"#;
        let (base, srv) = spawn_mock_server(
            "POST",
            "/v1/inbox/approvals/apr_2/decide",
            "200 OK",
            decide_body,
        )
        .await;
        let seam = Seam::for_http_test(&base, "test-jwt-123", Some("hanzo".into()));
        let dec_req = build_decide_request(ApprovalDecision::Approved, Some("go ahead"));
        let decided = post_decide(&seam, "apr_2", &dec_req).await.unwrap();
        assert_eq!(decided["decision"], "approved");
        let raw_dec = srv.await.unwrap();
        assert!(raw_dec.contains(r#""decision":"approved""#), "{raw_dec}");
        assert!(raw_dec.contains(r#""reason":"go ahead""#), "{raw_dec}");
    }
}
