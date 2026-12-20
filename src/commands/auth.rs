//! `hanzo auth` — identities and credentials, signed in through Hanzo IAM.
//!
//! The resource-noun entry point for the identity model. Every verb delegates to
//! the ONE identity seam (`iam`): sign-in is Hanzo IAM's OIDC PKCE flow (or a
//! provider key), the session is stored in the portable credential vault, and the
//! active identity changes ONLY by explicit `login`/`switch`. There is exactly one
//! implementation of each behavior — this module re-parents it, never re-writes.
//!
//! | verb     | does                                             |
//! |----------|--------------------------------------------------|
//! | `login`  | sign in through Hanzo IAM; store the session     |
//! | `logout` | sign out one identity (or `--all`)               |
//! | `whoami` | the active identity + its org (`--json`)         |
//! | `list`   | every identity, the active one marked (`--json`) |
//! | `switch` | make an identity the active one, everywhere      |
//! | `token`  | print the active (or `--as`) short-lived token   |
//!
//! `hanzo-mcp`'s `auth` tool answers `whoami`, `list` and `switch` with the same
//! names; `login`, `logout` and `token` stay here, because a
//! credential never reaches an agent.

use anyhow::{anyhow, bail, Result};

use crate::config::Config;
use crate::iam::{context_switch, login as iam, onboarding, store};

/// `hanzo auth login` — sign in through Hanzo IAM (OIDC) by default, or pass
/// `--provider <name>` to sign in with another provider (`claude`, `chatgpt`,
/// `agy`, `cursor`, `openai`, `anthropic`, or `pick` for the interactive menu).
/// `--token -` reads a token/key from stdin, and `--account` signs in to Hanzo
/// as that account (otherwise hanzo.ai asks which). The credential is filed in
/// the portable vault.
pub async fn login(
    cfg: &mut Config,
    brand: &str,
    provider: Option<String>,
    token: Option<String>,
    account: Option<String>,
) -> Result<()> {
    onboarding::run_login(cfg, brand, provider, token, account).await
}

/// `hanzo auth logout [IDENTITY] [--all]` — sign out one identity (default: the
/// active one) or all of them, removing the credential.
pub async fn logout(
    cfg: &mut Config,
    brand: &str,
    identity: Option<String>,
    all: bool,
) -> Result<()> {
    iam::logout(cfg, brand, identity, all).await
}

/// `hanzo auth whoami [--json]` — the active identity and org.
pub async fn whoami(cfg: &mut Config, brand: &str, json: bool) -> Result<()> {
    if json {
        let val = iam::whoami_json(cfg, brand).await?;
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }
    iam::whoami(cfg, brand, false).await
}

/// `hanzo auth list [--json]` — every identity, the active one marked (the ONE
/// listing). `--json` is the same list as data, for a tool that reads it.
pub async fn list(cfg: &mut Config, brand: &str, json: bool) -> Result<()> {
    if json {
        println!("{}", store::identities_json(cfg, brand)?);
        return Ok(());
    }
    iam::whoami(cfg, brand, true).await
}

/// `hanzo auth switch` — select the active identity and/or persist default
/// organization context (`Config::default_org`).
pub fn switch_context(
    cfg: &mut Config,
    brand: &str,
    target: Option<String>,
    org: Option<String>,
    clear_org: bool,
) -> Result<()> {
    context_switch::switch(cfg, brand, target, org, clear_org)
}

/// `hanzo auth token [--as owner|owner/name]` — print the active identity's
/// short-lived access token, so it can seed another tool (`Authorization: Bearer
/// …`). `--as` names another held identity (an org's active one, or exactly
/// `owner/name`) and speaks for it without making it active. Nothing else is
/// printed, so it pipes byte-exactly; it is never written to disk or the config.
pub async fn token(cfg: &mut Config, brand: &str) -> Result<()> {
    store::pin(cfg, brand)?;
    if !context_switch::is_saved_org_override(cfg, brand) {
        store::within(cfg, brand)?;
    }
    let (id, tok) = store::active_token(cfg, brand)
        .await?
        .ok_or_else(|| anyhow!("not signed in — run `hanzo auth login`"))?;
    // What prints here is forwarded by another program (Codex's `auth.command`,
    // Claude Code's `apiKeyHelper`, hanzo-mcp) to a server that refuses a spent
    // token with a 401 that program cannot explain. A session that could not be
    // refreshed ends here instead, saying how to sign in again.
    if store::spent(&tok.access_token) {
        bail!("{}", store::signed_out(brand, &id));
    }
    println!("{}", tok.access_token);
    Ok(())
}
