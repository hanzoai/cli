//! `hanzo dao` — governance proposals, voting, and delegation for Hanzo Network.

use anyhow::{bail, Result};
use colored::*;
use hanzo_client::Method;
use serde_json::{json, Value};
use std::time::Duration;

use crate::commands::network::{self, probe_rpc};
use crate::commands::product::Seam;
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

/// Normalize a governance vote choice (`for`, `against`, `abstain`).
pub fn normalize_vote_choice(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "for" | "yes" | "yay" | "approve" => Ok("for"),
        "against" | "no" | "nay" | "reject" => Ok("against"),
        "abstain" => Ok("abstain"),
        other => bail!(
            "invalid vote choice {other:?}; expected `for`, `against`, or `abstain`"
        ),
    }
}

/// Validate a 20-byte hex EVM address (`0x` + 40 hex chars).
pub fn validate_delegate_address(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .ok_or_else(|| anyhow::anyhow!("delegate address must start with `0x`: {raw:?}"))?;
    if hex.len() != 40 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("delegate address must be `0x` followed by 40 hex characters: {raw:?}");
    }
    Ok(format!("0x{hex}"))
}

/// `hanzo dao proposals [--json]`
pub async fn proposals(cfg: &mut Config, json_out: bool) -> Result<()> {
    let net = network::active(cfg);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let rpc = probe_rpc(&http, &net.rpc).await;

    let mut api_status: Option<u16> = None;
    let mut items: Vec<Value> = Vec::new();
    let mut api_note: Option<String> = None;

    match Seam::open(cfg, DEFAULT_BRAND).await {
        Ok(seam) => match seam.send(Method::GET, "/v1/dao/proposals", &[], None).await {
            Ok(reply) => {
                api_status = Some(reply.status);
                if (200..300).contains(&reply.status) {
                    let payload = reply.body.get("data").unwrap_or(&reply.body);
                    if let Some(arr) = payload
                        .get("proposals")
                        .or_else(|| payload.get("items"))
                        .and_then(Value::as_array)
                        .or_else(|| payload.as_array())
                    {
                        items = arr.clone();
                    }
                } else {
                    api_note = reply
                        .body
                        .get("error")
                        .or_else(|| reply.body.get("message"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| Some(format!("HTTP {}", reply.status)));
                }
            }
            Err(e) => api_note = Some(format!("{e:#}")),
        },
        Err(e) => api_note = Some(format!("{e:#}")),
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "network": net.name,
                "chain_id": net.chain_id,
                "rpc": net.rpc,
                "rpc_probe": rpc,
                "api_status": api_status,
                "api_note": api_note,
                "proposals": items,
            }))?
        );
        return Ok(());
    }

    println!(
        "{} ({}, chain {})",
        "Hanzo DAO Governance".bold(),
        net.name.cyan(),
        net.chain_id
    );
    println!("  RPC: {} — {}", net.rpc.dimmed(), rpc.summary());
    if let Some(st) = api_status {
        if (200..300).contains(&st) {
            if items.is_empty() {
                println!("  No active DAO proposals on {}.", net.name);
            } else {
                for p in &items {
                    let id = p.get("id").and_then(Value::as_str).unwrap_or("?");
                    let title = p.get("title").and_then(Value::as_str).unwrap_or("untitled");
                    let state = p.get("state").and_then(Value::as_str).unwrap_or("unknown");
                    println!("  - [{id}] {title} ({state})");
                }
            }
        } else {
            println!(
                "  API: {} /v1/dao/proposals returned HTTP {st}{}",
                net.api.dimmed(),
                api_note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            );
            println!(
                "  Note: Governance contracts (`Governor.sol` / `Timelock.sol`) are not yet live on {} / {}.",
                net.name, net.api
            );
        }
    } else if let Some(note) = api_note {
        println!("  API: unavailable ({note})");
    }
    Ok(())
}

/// `hanzo dao vote <PROPOSAL_ID> <CHOICE> [--reason <TEXT>] [--json]`
pub async fn vote(
    cfg: &mut Config,
    proposal_id: String,
    choice: String,
    reason: Option<String>,
    json_out: bool,
) -> Result<()> {
    let normalized = normalize_vote_choice(&choice)?;
    let net = network::active(cfg);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let rpc = probe_rpc(&http, &net.rpc).await;
    if rpc.relaunching {
        bail!(
            "cannot submit DAO vote while {} (chain {}) is relaunching: {}",
            net.name,
            net.chain_id,
            rpc.message.as_deref().unwrap_or("HTTP 503")
        );
    }

    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    if seam.token.is_empty() {
        bail!("authentication required to vote; run `hanzo auth login` first");
    }

    let payload = json!({
        "choice": normalized,
        "reason": reason,
        "chain_id": net.chain_id,
        "rpc": net.rpc,
    });
    let path = format!("/v1/dao/proposals/{proposal_id}/vote");
    let reply = seam.send(Method::POST, &path, &[], Some(payload)).await?;
    if !(200..300).contains(&reply.status) {
        let msg = reply
            .body
            .get("error")
            .or_else(|| reply.body.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("DAO vote endpoint not active on this network yet");
        bail!("{path} -> HTTP {}: {msg}", reply.status);
    }

    if json_out {
        println!("{}", serde_json::to_string_pretty(&reply.body)?);
    } else {
        println!(
            "{} recorded vote `{}` on proposal {} ({})",
            "✓".green(),
            normalized,
            proposal_id.cyan(),
            net.name
        );
    }
    Ok(())
}

/// `hanzo dao delegate <ADDRESS> [--json]`
pub async fn delegate(cfg: &mut Config, address: String, json_out: bool) -> Result<()> {
    let valid_addr = validate_delegate_address(&address)?;
    let net = network::active(cfg);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let rpc = probe_rpc(&http, &net.rpc).await;
    if rpc.relaunching {
        bail!(
            "cannot delegate voting power while {} (chain {}) is relaunching: {}",
            net.name,
            net.chain_id,
            rpc.message.as_deref().unwrap_or("HTTP 503")
        );
    }

    let seam = Seam::open(cfg, DEFAULT_BRAND).await?;
    if seam.token.is_empty() {
        bail!("authentication required to delegate; run `hanzo auth login` first");
    }

    let payload = json!({
        "delegate": valid_addr,
        "chain_id": net.chain_id,
        "rpc": net.rpc,
    });
    let reply = seam
        .send(Method::POST, "/v1/dao/delegate", &[], Some(payload))
        .await?;
    if !(200..300).contains(&reply.status) {
        let msg = reply
            .body
            .get("error")
            .or_else(|| reply.body.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("DAO delegation endpoint not active on this network yet");
        bail!("/v1/dao/delegate -> HTTP {}: {msg}", reply.status);
    }

    if json_out {
        println!("{}", serde_json::to_string_pretty(&reply.body)?);
    } else {
        println!(
            "{} delegated voting power to {} on {}",
            "✓".green(),
            valid_addr.cyan(),
            net.name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vote_choice_normalizes_and_rejects_unknown() {
        assert_eq!(normalize_vote_choice("for").unwrap(), "for");
        assert_eq!(normalize_vote_choice(" YES ").unwrap(), "for");
        assert_eq!(normalize_vote_choice("against").unwrap(), "against");
        assert_eq!(normalize_vote_choice("Abstain").unwrap(), "abstain");
        assert!(normalize_vote_choice("maybe").is_err());
    }

    #[test]
    fn delegate_address_requires_40_hex_bytes() {
        assert_eq!(
            validate_delegate_address("0x1111111111111111111111111111111111111111").unwrap(),
            "0x1111111111111111111111111111111111111111"
        );
        assert!(validate_delegate_address("1111111111111111111111111111111111111111").is_err());
        assert!(validate_delegate_address("0x1234").is_err());
        assert!(validate_delegate_address("0xzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
    }
}
