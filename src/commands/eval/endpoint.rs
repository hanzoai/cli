//! The only door to the local engine: loopback literal, no redirects, no credentials.
//!
//! Validation and client construction live in the same function that sends, so no
//! caller can reach the network with an unchecked endpoint.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::redirect::Policy;
use reqwest::Url;
use serde_json::json;

const MAX_RECEIPT_BYTES: usize = 64 * 1024 * 1024;

/// Accept only `http://<127.0.0.0/8 | ::1 literal>[:port]` — no names, userinfo, query or fragment.
fn loopback(raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).with_context(|| format!("invalid engine URL {raw:?}"))?;
    ensure!(
        url.scheme() == "http",
        "engine URL must use http on loopback"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "engine URL must not carry credentials"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "engine URL must not carry a query or fragment"
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("engine URL has no host"))?;
    let ip: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .map_err(|_| anyhow!("engine host {host:?} must be a literal loopback IP (127.0.0.0/8 or ::1), not a name"))?;
    ensure!(ip.is_loopback(), "engine host {ip} is not loopback");
    Ok(url)
}

/// `POST {engine}/v1/models/verify`; returns the raw receipt body.
pub async fn verify(
    engine_url: &str,
    model: &str,
    max_tokens: Option<u64>,
    include_outputs: bool,
) -> Result<Vec<u8>> {
    let base = loopback(engine_url)?;
    let url = base
        .join("/v1/models/verify")
        .context("building verify URL")?;
    let mut body =
        json!({"model": model, "suite": "quick-perf", "include_outputs": include_outputs});
    if let Some(n) = max_tokens {
        body["max_tokens"] = json!(n);
    }
    // No default headers, no cookie store, no proxy; a redirect is an error.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30 * 60))
        .build()
        .context("failed to initialize local HTTP client")?;
    let resp = client
        .post(url.clone())
        .json(&body)
        .send()
        .await
        .with_context(|| format!("local engine unreachable at {base}"))?;
    let status = resp.status();
    ensure!(
        !status.is_redirection(),
        "local engine answered with a redirect ({status}); refusing to follow"
    );
    ensure!(
        status.is_success(),
        "local engine {url} returned HTTP {status}"
    );
    let bytes = resp.bytes().await.context("reading receipt")?;
    ensure!(
        bytes.len() <= MAX_RECEIPT_BYTES,
        "receipt exceeds {MAX_RECEIPT_BYTES} bytes"
    );
    Ok(bytes.to_vec())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone, Debug)]
    pub struct Seen {
        pub path: String,
        pub head: String,
        pub body: String,
    }

    /// Loopback server answering every request with `respond(seen) -> raw HTTP response`.
    pub async fn serve(
        respond: impl Fn(&Seen) -> String + Send + Sync + 'static,
    ) -> (u16, Arc<Mutex<Vec<Seen>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (log2, respond) = (log.clone(), Arc::new(respond));
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (log, respond) = (log2.clone(), respond.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let (head_end, len) = loop {
                        let n = match s.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                            let len = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0usize);
                            break (p + 4, len);
                        }
                    };
                    while buf.len() < head_end + len {
                        match s.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let seen = Seen {
                        path: head.split_whitespace().nth(1).unwrap_or("").to_string(),
                        head,
                        body: String::from_utf8_lossy(&buf[head_end..]).to_string(),
                    };
                    let out = respond(&seen);
                    log.lock().unwrap().push(seen);
                    let _ = s.write_all(out.as_bytes()).await;
                });
            }
        });
        (port, log)
    }

    pub fn ok_json(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn only_literal_loopback_is_accepted() {
        for ok in [
            "http://127.0.0.1:36900",
            "http://127.9.9.9",
            "http://[::1]:3690",
        ] {
            assert!(loopback(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://localhost:36900",
            "http://10.0.0.5:36900",
            "http://192.0.2.1",
            "http://0.0.0.0:1",
            "http://[2001:db8::1]:1",
            "https://127.0.0.1:1",
            "http://user:pw@127.0.0.1:1",
            "http://user@127.0.0.1:1",
            "http://127.0.0.1:1/?x=1",
            "http://example.com",
            "file:///etc/passwd",
            "",
        ] {
            assert!(loopback(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn non_loopback_endpoints_produce_zero_outbound_traffic() {
        let (port, log) = serve(|_| ok_json("{}")).await;
        // A name for this very server, and userinfo on it: both must be refused unsent.
        for url in [
            format!("http://localhost:{port}"),
            format!("http://user:pw@127.0.0.1:{port}"),
            format!("http://127.0.0.1:{port}/?redirect=1"),
        ] {
            assert!(verify(&url, "zen7", None, false).await.is_err(), "{url}");
        }
        assert!(
            log.lock().unwrap().is_empty(),
            "no request may reach the host"
        );
    }

    #[tokio::test]
    async fn redirects_are_not_followed_and_the_target_sees_nothing() {
        let (target_port, target_log) = serve(|_| ok_json("{}")).await;
        let (port, log) = serve(move |_| {
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{target_port}/v1/models/verify\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        })
        .await;
        let err = verify(&format!("http://127.0.0.1:{port}"), "zen7", None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("redirect"), "{err:#}");
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(
            target_log.lock().unwrap().is_empty(),
            "redirect target was contacted"
        );
    }

    #[tokio::test]
    async fn request_carries_no_credentials_and_follows_the_contract() {
        let (port, log) = serve(|_| ok_json("{}")).await;
        verify(&format!("http://127.0.0.1:{port}"), "zen7", Some(64), false)
            .await
            .unwrap();
        let seen = log.lock().unwrap()[0].clone();
        assert_eq!(seen.path, "/v1/models/verify");
        let head = seen.head.to_lowercase();
        for h in [
            "authorization:",
            "cookie:",
            "proxy-authorization:",
            "x-api-key:",
        ] {
            assert!(!head.contains(h), "{h} must not be sent");
        }
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(
            body,
            json!({"model": "zen7", "suite": "quick-perf", "max_tokens": 64, "include_outputs": false})
        );
    }
}
