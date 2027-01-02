//! Local AI provider discovery for device heartbeats (metadata/state only —
//! never credentials, tokens, or emails).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::iam::provider;

/// One provider instance's state on a device, as the heartbeat sends it and
/// `/v1/machines` returns it (cloud `SourceProvider`): `kind` is `login`, `key` or
/// `local_ai` (a local inference engine), `models` the model ids it exposes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MachineProvider {
    pub provider: String,
    pub instance: String,
    pub kind: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// hanzod's engine model list, answered on loopback without a bearer.
const HANZOD_MODELS_URL: &str = "http://127.0.0.1:3690/v1/ai/models";
/// What cloud accepts of one provider's `models` (`SourceProvider`).
const MAX_MODELS: usize = 128;
const MAX_MODEL_ID: usize = 128;

/// Standard binary locations missed by minimal launchd/systemd `PATH`.
fn standard_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local").join("bin"));
    }
    dirs
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn binary_in_dirs(bin: &str, dirs: &[PathBuf]) -> bool {
    #[cfg(windows)]
    let names: Vec<String> = std::iter::once(bin.to_string())
        .chain(["exe", "cmd", "bat"].map(|ext| format!("{bin}.{ext}")))
        .collect();
    #[cfg(not(windows))]
    let names = [bin.to_string()];
    dirs.iter()
        .any(|dir| names.iter().any(|n| is_executable_file(&dir.join(n))))
}

fn binary_installed(bin: &str) -> bool {
    which::which(bin).is_ok() || binary_in_dirs(bin, &standard_bin_dirs())
}

/// The local `hanzod` engine as a `local_ai` provider, with the ids of the
/// models it lists (`GET /v1/ai/models`, OpenAI list shape) less its drafters,
/// which serve no requests of their own. `None` when hanzod does not answer.
async fn probe_hanzod_engine(url: &str, shared: bool) -> Option<MachineProvider> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(400))
        .build()
        .ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let mut models: Vec<String> = Vec::new();
    for m in body
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if m.get("is_drafter").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let id = m.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if !id.is_empty() && id.chars().count() <= MAX_MODEL_ID && !models.iter().any(|k| k == id) {
            models.push(id.to_string());
        }
    }
    models.truncate(MAX_MODELS);
    let plan = if models.is_empty() {
        String::new()
    } else {
        format!("{} models", models.len())
    };
    Some(MachineProvider {
        provider: "hanzod".into(),
        instance: "hanzod-engine".into(),
        kind: "local_ai".into(),
        state: "ready".into(),
        plan,
        shared,
        models,
    })
}

/// Discover local AI provider state on this machine (metadata/state only —
/// never credentials, tokens, or emails).
pub(super) async fn discover_local_providers(shared: bool) -> Vec<MachineProvider> {
    let mut out = vec![MachineProvider {
        provider: "hanzo".into(),
        instance: "hanzo-gateway".into(),
        kind: "login".into(),
        state: "ready".into(),
        plan: "unified".into(),
        shared,
        models: Vec::new(),
    }];

    // Local provider API keys stored in the CLI's portable Vault.
    for (prov, name) in [
        (provider::Provider::Anthropic, "anthropic"),
        (provider::Provider::OpenAI, "openai"),
    ] {
        if provider::key(prov).ok().flatten().is_some() {
            out.push(MachineProvider {
                provider: name.into(),
                instance: format!("{name}-vault"),
                kind: "key".into(),
                state: "ready".into(),
                plan: String::new(),
                shared,
                models: Vec::new(),
            });
        }
    }

    // Local coding-agent CLIs installed on this machine, checking PATH plus
    // standard Homebrew/local paths so launchd/systemd finds them too.
    for (bin, prov) in [
        ("claude", "claude"),
        ("codex", "codex"),
        ("agy", "agy"),
        ("cursor", "cursor"),
        ("copilot", "copilot"),
        ("gemini", "gemini"),
        ("opencode", "opencode"),
    ] {
        if binary_installed(bin) {
            out.push(MachineProvider {
                provider: prov.into(),
                instance: prov.into(),
                kind: "login".into(),
                state: "ready".into(),
                plan: String::new(),
                shared,
                models: Vec::new(),
            });
        }
    }

    // The local `hanzod` engine and its models, if running.
    if !crate::commands::lifecycle::client::hermetic_test_mode() {
        if let Some(engine) = probe_hanzod_engine(HANZOD_MODELS_URL, shared).await {
            out.push(engine);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_in_dirs_discovers_executables_outside_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_path = tmp.path().join("agy");
        std::fs::write(&bin_path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Non-executable file should not match on Unix.
            std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!binary_in_dirs("agy", &[tmp.path().to_path_buf()]));
            std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(binary_in_dirs("agy", &[tmp.path().to_path_buf()]));
        assert!(!binary_in_dirs(
            "does-not-exist",
            &[tmp.path().to_path_buf()]
        ));
    }

    /// A loopback server that answers one request with `body` as JSON; its
    /// `/v1/ai/models` URL and the thread to join.
    fn serve_once(body: String) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}/v1/ai/models"), handle)
    }

    #[tokio::test]
    async fn probe_hanzod_engine_reports_a_local_ai_provider_with_its_models() {
        use std::net::TcpListener;

        let long = "m".repeat(MAX_MODEL_ID + 1);
        let (url, handle) = serve_once(format!(
            r#"{{"object":"list","data":[{{"id":"zen-nano","loaded":true}},{{"id":"zen-pro","loaded":false}},{{"id":"zen-pro-draft","is_drafter":true}},{{"id":"zen-nano"}},{{"id":" "}},{{"id":"{long}"}}]}}"#
        ));
        let prov = probe_hanzod_engine(&url, true).await.unwrap();
        handle.join().unwrap();

        assert_eq!(prov.provider, "hanzod");
        assert_eq!(prov.instance, "hanzod-engine");
        assert_eq!(
            prov.kind, "local_ai",
            "the engine column reads local_ai providers"
        );
        assert_eq!(prov.state, "ready");
        assert_eq!(
            prov.models,
            ["zen-nano", "zen-pro"],
            "deduped; no drafter, blank or over-long id"
        );
        assert_eq!(prov.plan, "2 models");
        assert!(prov.shared);

        // Unreachable endpoint cleanly returns None without error.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = closed.local_addr().unwrap();
        drop(closed);
        assert!(
            probe_hanzod_engine(&format!("http://{dead_addr}/v1/ai/models"), false)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn probe_hanzod_engine_plans_the_models_it_sends() {
        let data: Vec<String> = (0..MAX_MODELS + 2)
            .map(|i| format!(r#"{{"id":"m{i}"}}"#))
            .collect();
        let (url, handle) = serve_once(format!(
            r#"{{"object":"list","data":[{}]}}"#,
            data.join(",")
        ));
        let prov = probe_hanzod_engine(&url, false).await.unwrap();
        handle.join().unwrap();
        assert_eq!(prov.models.len(), MAX_MODELS);
        assert_eq!(
            prov.plan,
            format!("{MAX_MODELS} models"),
            "the plan counts what the heartbeat carries"
        );
    }
}
