//! `hanzo auth` — identities and credentials, signed in through Hanzo IAM.
//!
//! The resource-noun entry point for the identity model. Every verb delegates to
//! the ONE identity seam (`iam`): sign-in is Hanzo IAM's OIDC PKCE flow (or a
//! provider key), the session is stored in the portable credential vault, and the
//! active identity changes ONLY by explicit `login`/`use`. There is exactly one
//! implementation of each behavior — this module re-parents it, never re-writes.
//!
//! | verb     | does                                             |
//! |----------|--------------------------------------------------|
//! | `login`  | sign in through Hanzo IAM; store the session     |
//! | `logout` | sign out one identity (or `--all`)               |
//! | `show`   | the active identity + its org                    |
//! | `list`   | every identity, the active one marked            |
//! | `use`    | select the active identity (also `switch`)       |
//! | `token`  | print the active (or `--as`) short-lived token   |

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

pub fn want_json_output(json: bool, output: Option<&str>) -> Result<bool> {
    match output.map(str::trim) {
        None => Ok(json),
        Some("json") => Ok(true),
        Some("text") | Some("table") if !json => Ok(false),
        Some(other @ ("text" | "table")) => {
            bail!("cannot combine --json with -o {other}")
        }
        Some(other) => bail!("-o {other}: expected `json` or `text`"),
    }
}

/// `hanzo auth show [--json | -o json|text]` — the active identity and org.
pub async fn show(
    cfg: &mut Config,
    brand: &str,
    output: Option<String>,
    json: bool,
) -> Result<()> {
    if want_json_output(json, output.as_deref())? {
        let val = iam::whoami_json(cfg, brand).await?;
        println!("{}", serde_json::to_string_pretty(&val)?);
        Ok(())
    } else {
        iam::whoami(cfg, brand, false).await
    }
}

/// `hanzo auth list [--json | -o json|text]` — every identity, the active one marked (the ONE
/// listing). `--json` / `-o json` is the same list as data, for a tool that reads it.
pub async fn list(
    cfg: &mut Config,
    brand: &str,
    output: Option<String>,
    json: bool,
) -> Result<()> {
    if want_json_output(json, output.as_deref())? {
        println!("{}", store::identities_json(cfg, brand)?);
        Ok(())
    } else {
        iam::whoami(cfg, brand, true).await
    }
}

/// `hanzo auth use` / `hanzo auth switch` / `hanzo switch` — select the active
/// identity and/or persist default organization context (`Config::default_org`).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_format_resolution_accepts_json_text_and_table() {
        assert!(!want_json_output(false, None).unwrap());
        assert!(want_json_output(true, None).unwrap());
        assert!(want_json_output(false, Some("json")).unwrap());
        assert!(want_json_output(true, Some("json")).unwrap());
        assert!(!want_json_output(false, Some("text")).unwrap());
        assert!(!want_json_output(false, Some("table")).unwrap());
        assert!(want_json_output(true, Some("text")).is_err());
        assert!(want_json_output(true, Some("table")).is_err());
        assert!(want_json_output(false, Some("yaml")).is_err());
    }
}
