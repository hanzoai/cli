//! Optional diagnostics. Local process flags and engine listings do not establish Cloud activity.

#[cfg(any(unix, test))]
use super::{format_age_secs, is_sentinel};
use super::{sanitize_host, LiveScientistView};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(any(unix, test))]
use std::collections::HashSet;
use std::time::Duration;

const DEFAULT_ENGINE_PORT: u16 = 36900;
#[cfg(any(unix, test))]
const MAX_LOCAL_AGENTS: usize = 64;

fn detect_local_hostname() -> String {
    #[cfg(unix)]
    {
        if let Ok(out) = std::process::Command::new("hostname").arg("-s").output() {
            if out.status.success() {
                let s = sanitize_host(&String::from_utf8_lossy(&out.stdout));
                if s != "local" {
                    return s;
                }
            }
        }
    }
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(key) {
            let s = sanitize_host(&v);
            if s != "local" {
                return s;
            }
        }
    }
    "local".to_string()
}

#[cfg(any(unix, test))]
fn canonicalize_model(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if is_sentinel(s) {
        return None;
    }
    if let Some(rest) = s
        .strip_prefix("models/")
        .or_else(|| s.strip_prefix("MODELS/"))
    {
        s = rest.trim();
    }
    if let Some((head, _)) = s.split_once('[') {
        s = head.trim();
    }
    let lowered = s.to_ascii_lowercase();
    super::is_model_label(&lowered).then_some(lowered)
}

#[cfg(any(unix, test))]
fn parse_etime_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (days, rest) = match trimmed.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0u64, trimmed),
    };
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let hms = match parts.as_slice() {
        [m, s] => m.checked_mul(60)?.checked_add(*s)?,
        [h, m, s] => h
            .checked_mul(3600)?
            .checked_add(m.checked_mul(60)?)?
            .checked_add(*s)?,
        _ => return None,
    };
    days.checked_mul(86_400)?.checked_add(hms)
}

#[cfg(any(unix, test))]
fn path_basename(raw: &str) -> &str {
    let s = raw.trim().trim_matches('"').trim_matches('\'');
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

#[cfg(any(unix, test))]
fn extract_safe_model_flag(tokens: &[&str]) -> Option<String> {
    let mut i = 1usize;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "--" {
            break;
        }
        if let Some(val) = tok.strip_prefix("--model=") {
            return canonicalize_model(val);
        }
        if matches!(tok, "--model" | "-m") {
            if let Some(next) = tokens.get(i + 1) {
                if !next.starts_with('-') {
                    return canonicalize_model(next);
                }
            }
        }
        i += 1;
    }
    None
}

#[cfg(any(unix, test))]
fn classify_local_process(comm: &str, args: &str) -> Option<(&'static str, Option<String>)> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let comm_base = path_basename(comm).to_ascii_lowercase();
    let arg0_base = tokens
        .first()
        .map(|s| path_basename(s).to_ascii_lowercase())
        .unwrap_or_default();

    let match_exact = |bin: &str| -> Option<&'static str> {
        match bin {
            "claude" | "claude-code" => Some("claude-code"),
            "codex" | "codex-cli" => Some("codex"),
            "agy" | "antigravity" => Some("antigravity"),
            "hanzo-dev" | "hanzo-gen" => Some("hanzo-dev"),
            _ => None,
        }
    };

    let harness = match_exact(&comm_base)
        .or_else(|| match_exact(&arg0_base))
        .or_else(|| {
            if (comm_base == "hanzo" || arg0_base == "hanzo")
                && tokens.get(1).is_some_and(|t| *t == "dev")
            {
                return Some("hanzo-dev");
            }
            if matches!(comm_base.as_str(), "node" | "bun")
                || matches!(arg0_base.as_str(), "node" | "bun")
            {
                if let Some(script) = tokens.get(1) {
                    let lower = script.to_ascii_lowercase();
                    if let Some(h) = match_exact(path_basename(&lower)) {
                        return Some(h);
                    }
                    if lower.contains("@anthropic-ai/claude-code") {
                        return Some("claude-code");
                    }
                    if lower.contains("@openai/codex") {
                        return Some("codex");
                    }
                }
            }
            None
        })?;

    Some((harness, extract_safe_model_flag(&tokens)))
}

#[cfg(any(unix, test))]
pub(super) fn parse_local_ps_agents(
    stdout: &str,
    host: &str,
    self_pid: u32,
) -> Vec<LiveScientistView> {
    let mut out = Vec::new();
    let mut seen_pids = HashSet::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == self_pid || !seen_pids.insert(pid) {
            continue;
        }
        let Some(etime_str) = parts.next() else {
            continue;
        };
        let age_s = parse_etime_secs(etime_str);
        let Some(comm) = parts.next() else {
            continue;
        };
        let args = parts.collect::<Vec<_>>().join(" ");
        let Some((harness, flag_model)) = classify_local_process(comm, &args) else {
            continue;
        };
        out.push(LiveScientistView {
            host: host.to_string(),
            harness: harness.to_string(),
            model: flag_model,
            pid: Some(pid),
            age_s,
            last_seen: age_s.map(|seconds| format!("up {}", format_age_secs(seconds))),
            source: "local".to_string(),
        });
        if out.len() >= MAX_LOCAL_AGENTS {
            break;
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalView {
    pub host: String,
    pub processes: Option<Vec<LiveScientistView>>,
    pub engine_models: Option<Vec<String>>,
}

// Only inspect the invoking user's processes. No config defaults, working
// directories or command text are attached to the report.
fn scan(host: &str) -> Option<Vec<LiveScientistView>> {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-x", "-o", "pid=,etime=,comm=,args="])
            .output()
            .ok()?;
        out.status.success().then(|| {
            parse_local_ps_agents(
                &String::from_utf8_lossy(&out.stdout),
                host,
                std::process::id(),
            )
        })
    }
    #[cfg(not(unix))]
    {
        let _ = host;
        None
    }
}

async fn engine_models() -> Option<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(750))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client
        .get(format!("http://127.0.0.1:{DEFAULT_ENGINE_PORT}/v1/models"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value = response.json::<Value>().await.ok()?;
    Some(
        value
            .get("data")?
            .as_array()?
            .iter()
            .filter_map(|m| m.get("id")?.as_str())
            .filter(|s| super::is_model_label(s))
            .map(str::to_owned)
            .collect(),
    )
}

pub(super) async fn inspect() -> LocalView {
    let (result, engine_models) = tokio::join!(
        tokio::task::spawn_blocking(|| {
            let host = detect_local_hostname();
            let processes = scan(&host);
            (host, processes)
        }),
        engine_models(),
    );
    let (host, processes) = result.unwrap_or_else(|_| ("unknown".to_owned(), None));
    LocalView {
        host,
        processes,
        engine_models,
    }
}
