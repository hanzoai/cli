//! Short-lived IAM Bearer token acquisition for KMS remote signing.
//!
//! Resolution order (strictly fail-closed, never falls back to raw signing keys):
//! 1. GitHub Actions OIDC workload exchange (`ACTIONS_ID_TOKEN_REQUEST_URL` +
//!    `ACTIONS_ID_TOKEN_REQUEST_TOKEN`) -> `POST <iam>/v1/iam/oauth/token` with
//!    `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer` (`<= 300s` TTL).
//! 2. Explicit `HANZO_TOKEN` environment variable.
//! 3. Active `hanzo auth` session token from the local credential store.

use crate::commands::network;
use crate::config::Config;
use crate::iam::paths::{self, DEFAULT_BRAND};
use crate::iam::store;
use anyhow::{bail, Context, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use std::time::Duration;
use zeroize::Zeroizing;

/// RFC 7523 §2.1 workload JWT-bearer grant served by Hanzo IAM (`internal/oidc/workload.go`).
pub const GRANT_TYPE_JWT_BEARER: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// Hard TTL ceiling (seconds) for OIDC-exchanged signing tokens.
pub const MAX_SIGNING_TOKEN_TTL_SECS: u64 = 300;

/// Authenticated bearer token held in zeroizing memory.
pub struct AcquiredToken {
    pub token: Zeroizing<String>,
}

#[derive(Deserialize)]
struct GitHubOidcResponse {
    value: String,
}

#[derive(Deserialize)]
struct IamTokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Resolve the IAM issuer base URL for OIDC token exchange.
pub fn resolve_iam_url(config: &Config, explicit: Option<&str>) -> String {
    if let Some(u) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    if let Ok(u) = std::env::var("HANZO_IAM_URL") {
        let t = u.trim();
        if !t.is_empty() {
            return t.trim_end_matches('/').to_string();
        }
    }
    network::active(config)
        .iam
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://hanzo.ai".to_string())
}

/// Resolve the KMS API base URL (`https://api.hanzo.ai` by default).
pub fn resolve_kms_url(config: &Config, explicit: Option<&str>) -> String {
    if let Some(u) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    for env_key in ["HANZO_KMS_URL", "KMS_ENDPOINT"] {
        if let Ok(u) = std::env::var(env_key) {
            let t = u.trim();
            if !t.is_empty() {
                return t.trim_end_matches('/').to_string();
            }
        }
    }
    let api = network::active(config).api;
    if !api.trim().is_empty() {
        return api.trim_end_matches('/').to_string();
    }
    "https://api.hanzo.ai".to_string()
}

/// Acquire a short-lived IAM Bearer token using OIDC workload exchange (CI),
/// `HANZO_TOKEN`, or the active `hanzo auth` session. Fails closed if none
/// is available.
pub async fn acquire_bearer_token(
    http: &reqwest::Client,
    config: &Config,
    iam_url_override: Option<&str>,
    oidc_audience: Option<&str>,
) -> Result<AcquiredToken> {
    let oidc_url = std::env::var("ACTIONS_ID_TOKEN_REQUEST_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let oidc_req_tok = std::env::var("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
        .ok()
        .map(|s| Zeroizing::new(s.trim().to_string()))
        .filter(|s| !s.is_empty());

    if let (Some(req_url), Some(req_tok)) = (oidc_url, oidc_req_tok) {
        let iam_base = resolve_iam_url(config, iam_url_override);
        let audience = oidc_audience
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&iam_base);
        return exchange_github_oidc(http, &req_url, &req_tok, &iam_base, audience).await;
    }

    if let Ok(tok) = std::env::var("HANZO_TOKEN") {
        let trimmed = tok.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(AcquiredToken {
                token: Zeroizing::new(trimmed),
            });
        }
    }

    if let Some(id) = store::active(config, DEFAULT_BRAND) {
        if let Ok(Some(tokens)) = store::token_for(config, DEFAULT_BRAND, &id) {
            if !tokens.access_token.trim().is_empty() {
                return Ok(AcquiredToken {
                    token: Zeroizing::new(tokens.access_token),
                });
            }
        }
    }

    bail!(
        "KMS authentication required: enable GitHub Actions OIDC (`permissions: {{ id-token: write }}`), \
         set HANZO_TOKEN, or sign in with `hanzo auth login`"
    )
}

/// Exchange a GitHub Actions OIDC ID token for a short-lived (`<= 300s`) Hanzo IAM JWT.
pub async fn exchange_github_oidc(
    http: &reqwest::Client,
    request_url: &str,
    request_token: &Zeroizing<String>,
    iam_base_url: &str,
    audience: &str,
) -> Result<AcquiredToken> {
    let sep = if request_url.contains('?') { '&' } else { '?' };
    let encoded_aud = utf8_percent_encode(audience, NON_ALPHANUMERIC).to_string();
    let full_oidc_url = format!("{request_url}{sep}audience={encoded_aud}");

    let oidc_resp = http
        .get(&full_oidc_url)
        .bearer_auth(request_token.as_str())
        .header("Accept", "application/json; api-version=2.0")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("failed requesting GitHub Actions OIDC ID token")?;

    let status = oidc_resp.status();
    if !status.is_success() {
        bail!(
            "GitHub OIDC token request failed (HTTP {}); ensure `permissions: {{ id-token: write }}` is enabled",
            status.as_u16()
        );
    }

    let gh_body: GitHubOidcResponse = oidc_resp
        .json()
        .await
        .context("failed parsing GitHub OIDC response JSON")?;
    let assertion = Zeroizing::new(gh_body.value.trim().to_string());
    if assertion.is_empty() {
        bail!("GitHub OIDC provider returned an empty ID token");
    }

    let token_endpoint = format!("{}{}", iam_base_url.trim_end_matches('/'), paths::TOKEN);
    let iam_resp = http
        .post(&token_endpoint)
        .form(&[
            ("grant_type", GRANT_TYPE_JWT_BEARER),
            ("assertion", assertion.as_str()),
        ])
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .with_context(|| {
            format!("failed contacting Hanzo IAM OIDC exchange at {token_endpoint}")
        })?;

    let iam_status = iam_resp.status();
    if !iam_status.is_success() {
        let err_text = iam_resp.text().await.unwrap_or_default();
        let detail = sanitize_error_detail(&err_text);
        bail!(
            "Hanzo IAM OIDC token exchange failed (HTTP {}): {detail}",
            iam_status.as_u16()
        );
    }

    let iam_body: IamTokenResponse = iam_resp
        .json()
        .await
        .context("failed parsing Hanzo IAM token exchange response")?;
    let access_token = Zeroizing::new(iam_body.access_token.trim().to_string());
    if access_token.is_empty() {
        bail!("Hanzo IAM returned an empty access_token");
    }

    if let Some(ttl) = iam_body.expires_in {
        if ttl == 0 || ttl > MAX_SIGNING_TOKEN_TTL_SECS {
            bail!(
                "Hanzo IAM OIDC token TTL ({ttl}s) violates signing ceiling (must be 1..={MAX_SIGNING_TOKEN_TTL_SECS}s)"
            );
        }
    }

    Ok(AcquiredToken {
        token: access_token,
    })
}

/// Extract a concise error description from an HTTP error body without leaking tokens.
pub fn sanitize_error_detail(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        for key in ["error_description", "detail", "message", "error", "title"] {
            if let Some(s) = v.get(key).and_then(serde_json::Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return truncate_safe(t, 240);
                }
            }
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "empty response".to_string()
    } else {
        truncate_safe(trimmed, 240)
    }
}

fn truncate_safe(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}
