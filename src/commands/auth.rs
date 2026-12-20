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

/// Resolve whether `auth show` should emit JSON from `--json` and `-o <format>`.
fn show_wants_json(output: Option<&str>, json: bool) -> Result<bool> {
    if json {
        return match output {
            None | Some("json") => Ok(true),
            Some(other) => bail!("--json conflicts with -o {other}"),
        };
    }
    match output {
        None | Some("text") | Some("table") => Ok(false),
        Some("json") => Ok(true),
        Some(other) => bail!("-o {other}: the formats are text and json"),
    }
}

/// Resolve whether `auth list` should emit JSON from `--json` and `-o <format>`.
fn list_wants_json(output: Option<&str>, json: bool) -> Result<bool> {
    if json {
        return match output {
            None | Some("json") => Ok(true),
            Some(other) => bail!("--json conflicts with -o {other}"),
        };
    }
    match output {
        None | Some("table") => Ok(false),
        Some("json") => Ok(true),
        Some(other) => bail!("-o {other}: the formats are table and json"),
    }
}

/// `hanzo auth show [--json | -o json]` (aliases: `whoami`, `status`) — the active identity and org.
pub async fn show(
    cfg: &mut Config,
    brand: &str,
    output: Option<String>,
    json: bool,
) -> Result<()> {
    if show_wants_json(output.as_deref(), json)? {
        iam::whoami_json(cfg, brand).await
    } else {
        iam::whoami(cfg, brand, false).await
    }
}

/// `hanzo auth list [--json | -o json]` — every identity, the active one marked (the ONE
/// listing). `--json` / `-o json` is the same list as data, for a tool that reads it.
pub async fn list(
    cfg: &mut Config,
    brand: &str,
    output: Option<String>,
    json: bool,
) -> Result<()> {
    if list_wants_json(output.as_deref(), json)? {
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
    use crate::iam::identity::{Identity, Selector};
    use crate::cli_subcommands::AuthCommands;
    use clap::{CommandFactory, Parser};

    #[derive(Parser)]
    struct TestAuthCli {
        #[command(subcommand)]
        command: AuthCommands,
    }

    #[test]
    fn auth_show_supports_whoami_and_status_aliases_and_json_flags() {
        for argv in [
            &["auth", "show"][..],
            &["auth", "whoami"][..],
            &["auth", "status"][..],
            &["auth", "show", "--json"][..],
            &["auth", "whoami", "--json"][..],
            &["auth", "status", "-o", "json"][..],
        ] {
            let parsed = TestAuthCli::try_parse_from(argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            match parsed.command {
                AuthCommands::Show { output, json, .. } => {
                    let expects_json = argv.contains(&"--json") || argv.contains(&"json");
                    assert_eq!(
                        show_wants_json(output.as_deref(), json).unwrap(),
                        expects_json,
                        "argv={argv:?}"
                    );
                }
                _ => panic!("expected AuthCommands::Show for {argv:?}"),
            }
        }
    }

    #[test]
    fn auth_list_supports_json_flag_and_output_option() {
        for (argv, expected) in [
            (&["auth", "list"][..], false),
            (&["auth", "ls"][..], false),
            (&["auth", "list", "--json"][..], true),
            (&["auth", "list", "-o", "json"][..], true),
            (&["auth", "list", "-o", "table"][..], false),
        ] {
            let parsed = TestAuthCli::try_parse_from(argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            match parsed.command {
                AuthCommands::List { output, json, .. } => {
                    assert_eq!(
                        list_wants_json(output.as_deref(), json).unwrap(),
                        expected,
                        "argv={argv:?}"
                    );
                }
                _ => panic!("expected AuthCommands::List for {argv:?}"),
            }
        }
        assert!(show_wants_json(Some("text"), true).is_err());
        assert!(show_wants_json(Some("yaml"), false).is_err());
        assert!(list_wants_json(Some("table"), true).is_err());
        assert!(list_wants_json(Some("yaml"), false).is_err());
    }

    #[test]
    fn auth_subcommands_expose_help_docstrings_and_visible_aliases() {
        let cmd = TestAuthCli::command();
        for name in ["login", "logout", "show", "list", "use", "token"] {
            let sub = cmd
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("missing auth subcommand {name}"));
            assert!(
                sub.get_about().is_some_and(|a| !a.to_string().trim().is_empty()),
                "auth {name} must have a non-empty --help docstring"
            );
        }
        let show = cmd.find_subcommand("show").unwrap();
        let aliases: Vec<&str> = show.get_visible_aliases().collect();
        assert!(aliases.contains(&"whoami"), "aliases={aliases:?}");
        assert!(aliases.contains(&"status"), "aliases={aliases:?}");
    }

    #[test]
    fn build_whoami_json_includes_identity_org_and_distinct_context_org() {
        let Selector::Exact(id) = "hanzo/z".parse::<Selector>().unwrap() else {
            unreachable!();
        };
        let same_org = iam::build_whoami_json(
            "hanzo",
            &id,
            Some("hanzo"),
            Some("sub-1"),
            Some("z@hanzo.ai"),
            Some("Z"),
        );
        assert_eq!(same_org["authenticated"], serde_json::json!(true));
        assert_eq!(same_org["identity"], serde_json::json!("hanzo/z"));
        assert_eq!(same_org["owner"], serde_json::json!("hanzo"));
        assert_eq!(same_org["org"], serde_json::json!("hanzo"));
        assert_eq!(same_org["email"], serde_json::json!("z@hanzo.ai"));
        assert!(same_org.get("context_org").is_none());

        let override_org =
            iam::build_whoami_json("hanzo", &id, Some("acme"), None, None, None);
        assert_eq!(override_org["context_org"], serde_json::json!("acme"));
        let _: Identity = id;
    }
}
