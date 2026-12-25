//! Short-lived IAM Bearer token acquisition and target-org header resolution for KMS remote signing.
//!
//! Resolution order (strictly fail-closed, never falls back to raw signing keys):
//! 1. Explicit `--account <owner/name>`: resolves and refreshes that exact local
//!    IAM identity from the credential store (decoupled from `--as <ORG>` / `X-Org-Id`).
//! 2. GitHub Actions OIDC workload exchange (`ACTIONS_ID_TOKEN_REQUEST_URL` +
//!    `ACTIONS_ID_TOKEN_REQUEST_TOKEN`) -> `POST <iam>/v1/iam/oauth/token` with
//!    `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer` (`<= 300s` TTL).
//! 3. Explicit `HANZO_TOKEN` environment variable.
//! 4. Local `hanzo auth` session token from the credential store (preserving an
//!    active `admin/*` SuperAdmin principal when `--as <ORG>` targets another org).

use crate::commands::network;
use crate::config::Config;
use crate::iam::identity::{Identity, Selector};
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

/// Resolve the target organization slug sent as `X-Org-Id` on KMS API calls.
///
/// Reads `config.org` (`--as <ORG>`, `default_org`, or `HANZO_ORG`). When the
/// caller passes an `owner/name` selector via `--as`, extracts the `owner` org
/// segment so `X-Org-Id` always carries a clean org slug.
pub fn resolve_target_org(config: &Config) -> Option<String> {
    let raw = config.org.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let org = raw.split('/').next().unwrap_or(raw).trim();
    (!org.is_empty()).then(|| org.to_string())
}

/// Resolve which local IAM principal (`owner/name`) authenticates a KMS call,
/// cleanly decoupled from the target org (`X-Org-Id` from `--as <ORG>`).
///
/// Resolution order (fail-closed):
/// 1. Explicit `--account <owner/name>`: must parse as an exact `owner/name`
///    identity and exist in the local store. Never falls back to another account.
/// 2. Explicit `--as <owner/name>` pin when `--account` is omitted: must exist
///    in the local store.
/// 3. Active identity (`store::active`):
///    - If active is SuperAdmin (`owner == "admin"`), ALWAYS keep it even when
///      `--as <org>` targets another org (so `* admin/a` + `--as hanzo` sends
///      `Authorization: Bearer <admin/a>` + `X-Org-Id: hanzo` instead of
///      silently switching to `hanzo/a`).
///    - Otherwise, if `--as <org>` names a different org for which an org-active
///      identity is held (`store::active_in`), use that org's identity; else keep
///      the active identity (for multi-org membership via `X-Org-Id`).
/// 4. If no default active identity is set, fall back to `store::acting`.
pub fn resolve_local_principal(
    config: &Config,
    explicit_account: Option<&str>,
) -> Result<Option<Identity>> {
    let held = store::list(config, DEFAULT_BRAND);

    if let Some(raw) = explicit_account.map(str::trim).filter(|s| !s.is_empty()) {
        let sel = raw.parse::<Selector>().with_context(|| {
            format!("invalid --account `{raw}`: expected `owner/name` (e.g. `admin/a`)")
        })?;
        let Selector::Exact(id) = sel else {
            bail!(
                "invalid --account `{raw}`: expected exact `owner/name` identity (e.g. `admin/a`)"
            );
        };
        if !held.contains(&id) {
            bail!(
                "no {DEFAULT_BRAND} identity `{id}` is signed in on this machine; \
                 run `hanzo auth list` to inspect stored accounts or \
                 `hanzo --as {} auth login --account {id}` to sign in",
                id.owner
            );
        }
        return Ok(Some(id));
    }

    if let Some(raw_org) = config
        .org
        .as_deref()
        .map(str::trim)
        .filter(|s| s.contains('/'))
    {
        let Selector::Exact(id) = raw_org.parse::<Selector>()? else {
            bail!("invalid --as `{raw_org}`: expected `<org>` or `<owner/name>`");
        };
        if !held.contains(&id) {
            bail!("you hold no {DEFAULT_BRAND} identity `{id}`; `hanzo auth list` lists them");
        }
        return Ok(Some(id));
    }

    if let Some(active) = store::active(config, DEFAULT_BRAND) {
        if active.owner == "admin" {
            return Ok(Some(active));
        }
        if let Some(target_org) = resolve_target_org(config) {
            if active.owner != target_org {
                if let Some(org_id) = store::active_in(config, DEFAULT_BRAND, &target_org) {
                    return Ok(Some(org_id));
                }
            }
        }
        return Ok(Some(active));
    }

    Ok(store::acting(config, DEFAULT_BRAND))
}

async fn load_local_principal_token(config: &Config, id: &Identity) -> Result<AcquiredToken> {
    // Pin an in-memory clone to `id` (`owner/name`) so `store::active_token` loads
    // and (when expiring) refreshes THAT exact principal under the per-slot RFC 9700
    // lock without mutating `config.org` (`X-Org-Id`) or persisted active state.
    let mut pinned = config.clone();
    pinned.org = Some(id.to_string());
    pinned.org_from = None;
    store::pin(&mut pinned, DEFAULT_BRAND)?;

    let Some((resolved, tokens)) = store::active_token(&mut pinned, DEFAULT_BRAND).await? else {
        bail!(
            "credential for {DEFAULT_BRAND} identity `{id}` is missing from the local vault — \
             run `hanzo --as {} auth login --account {id}` to sign in",
            id.owner
        );
    };
    let access = tokens.access_token.trim().to_string();
    if access.is_empty() {
        bail!(
            "stored credential for {DEFAULT_BRAND} identity `{resolved}` has an empty access token — \
             run `hanzo --as {} auth login --account {resolved}`",
            resolved.owner
        );
    }
    Ok(AcquiredToken {
        token: Zeroizing::new(access),
    })
}

/// Acquire a short-lived IAM Bearer token using explicit `--account`, OIDC
/// workload exchange (CI), `HANZO_TOKEN`, or the local `hanzo auth` session.
/// Fails closed if none is available.
pub async fn acquire_bearer_token(
    http: &reqwest::Client,
    config: &Config,
    iam_url_override: Option<&str>,
    oidc_audience: Option<&str>,
    account: Option<&str>,
) -> Result<AcquiredToken> {
    if let Some(explicit) = account.map(str::trim).filter(|s| !s.is_empty()) {
        let id = resolve_local_principal(config, Some(explicit))?
            .expect("explicit --account resolves to an exact identity or fails closed");
        return load_local_principal_token(config, &id).await;
    }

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

    if let Some(id) = resolve_local_principal(config, None)? {
        return load_local_principal_token(config, &id).await;
    }

    bail!(
        "KMS authentication required: enable GitHub Actions OIDC (`permissions: {{ id-token: write }}`), \
         set HANZO_TOKEN, pass --account <owner/name>, or sign in with `hanzo auth login`"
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
