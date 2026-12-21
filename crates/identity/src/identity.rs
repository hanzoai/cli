//! `Identity` — WHO a token authenticates as.
//!
//! One value, derived from one place: the token's own claims. Everything that
//! needs to know which principal a stored credential belongs to reads this.

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use std::fmt;
use std::str::FromStr;

// `owner` and `name` are held to the ONE check of a claimed part: the slot
// `{brand}/{owner}/{name}` this store files under is the same `owner/name` the
// harness labels its records with.
use hanzo_gen::host::claim;

/// Who a token authenticates as. Derived from the token's OWN claims, so a
/// stored credential can never be mislabeled into another principal's slot.
/// IAM names a principal `owner/name`; `owner` is ALSO the org the gateway
/// bills AND the SuperAdmin predicate — one value, three uses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub owner: String,
    pub name: String,
}

/// The claims we read off an access token. IAM issues `owner` (the org) and
/// `name` (the username) on every access token it mints, and `email` for a
/// human identity.
#[derive(Debug, Deserialize)]
struct Claims {
    owner: String,
    name: String,
    #[serde(default)]
    email: String,
    /// The human-facing name, when the token carries one. Profile data, never
    /// the principal: `name` stays the username.
    #[serde(default, rename = "displayName")]
    display: String,
}

/// The address a token claims, or `None`.
///
/// The SAME unverified decode as [`Identity::from_access_token`], for the same
/// kind of use: a label, never a decision. `hanzo link` hands this to the
/// share's frontend as the one address that may open the published shell, and
/// the frontend then asks hanzo.ai who the visitor actually is — so a wrong
/// value here can only lock the publisher out of their own terminal, never let
/// anybody else in.
pub fn email(access_token: &str) -> Option<String> {
    let claims: Claims = serde_json::from_slice(&payload(access_token)?).ok()?;
    (!claims.email.trim().is_empty()).then_some(claims.email)
}

/// The display name a token claims, or `None`. Same unverified decode as
/// [`email`]: a label for the signed-in page, never an authorization decision.
pub fn display(access_token: &str) -> Option<String> {
    let claims: Claims = serde_json::from_slice(&payload(access_token)?).ok()?;
    (!claims.display.trim().is_empty()).then_some(claims.display)
}

/// The subject (`sub`) a token claims, or `None` — what the zero-trust fabric
/// knows the caller's identity by. A label for matching, never a decision.
pub fn subject(access_token: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Sub {
        #[serde(default)]
        sub: String,
    }
    let claims: Sub = serde_json::from_slice(&payload(access_token)?).ok()?;
    (!claims.sub.trim().is_empty()).then_some(claims.sub)
}

/// The issuer (`iss`) a token claims, or `None`. A label for matching a
/// credential to the realm it is filed under, never a decision about the token.
pub fn issuer(access_token: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Iss {
        #[serde(default)]
        iss: String,
    }
    let claims: Iss = serde_json::from_slice(&payload(access_token)?).ok()?;
    (!claims.iss.trim().is_empty()).then_some(claims.iss)
}

/// Organization slugs the token's `orgs` claim lists, validated and deduplicated.
///
/// Same unverified decode as [`email`] and [`Identity::from_access_token`]: used
/// only to populate local UI suggestions (`hanzo auth switch`), never as an
/// authorization check (the gateway verifies `orgs` server-side).
pub fn orgs(access_token: &str) -> Vec<String> {
    #[derive(Deserialize)]
    struct Orgs {
        #[serde(default)]
        orgs: Vec<String>,
    }
    let Some(raw) = payload(access_token) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_slice::<Orgs>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for org in parsed.orgs {
        if claim("org", &org).is_ok() && !out.contains(&org) {
            out.push(org);
        }
    }
    out
}

/// The client a token was issued to: its `azp`, else its one `aud`, or `None`.
/// Which client to present when refreshing or revoking it; IAM checks it.
pub fn party(access_token: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Aud {
        One(String),
        Many(Vec<String>),
    }
    #[derive(Deserialize)]
    struct Party {
        #[serde(default)]
        azp: String,
        aud: Option<Aud>,
    }
    let claims: Party = serde_json::from_slice(&payload(access_token)?).ok()?;
    let one = match claims.aud {
        Some(Aud::One(aud)) => Some(aud),
        Some(Aud::Many(auds)) if auds.len() == 1 => auds.into_iter().next(),
        _ => None,
    };
    Some(claims.azp)
        .filter(|azp| !azp.trim().is_empty())
        .or(one)
        .filter(|client| !client.trim().is_empty())
}

/// Whether `access_token`'s `aud` claim already includes `audience`.
///
/// Same unverified local decode as [`party`]: used only to decide whether an
/// RFC 8693 token exchange can be skipped; the target resource server verifies
/// the signature and `aud` claim authoritatively.
pub fn has_audience(access_token: &str, audience: &str) -> bool {
    let audience = audience.trim();
    if audience.is_empty() {
        return false;
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Aud {
        One(String),
        Many(Vec<String>),
    }
    #[derive(Deserialize)]
    struct AudClaim {
        aud: Option<Aud>,
    }
    let Some(raw) = payload(access_token) else {
        return false;
    };
    let Ok(claims) = serde_json::from_slice::<AudClaim>(&raw) else {
        return false;
    };
    match claims.aud {
        Some(Aud::One(aud)) => aud == audience,
        Some(Aud::Many(auds)) => auds.iter().any(|a| a == audience),
        None => false,
    }
}

/// A JWT's claims segment, decoded. `None` for anything that is not one.
///
/// JWT payloads are base64url WITHOUT padding (RFC 7515 §2); a padded encoder is
/// tolerated rather than failed on a cosmetic difference.
fn payload(access_token: &str) -> Option<Vec<u8>> {
    let mut parts = access_token.split('.');
    let p = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(p), Some(s), None) if !h.is_empty() && !p.is_empty() && !s.is_empty() => p,
        _ => return None,
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(p.trim_end_matches('='))
        .ok()
}

impl Identity {
    /// Build an identity from already-trusted components, validating both.
    ///
    /// Private on purpose: an `Identity` may only enter the system from
    /// [`Identity::from_access_token`] (a token's own claims) or
    /// [`Identity::from_str`] (a user SELECTING among identities that already
    /// exist). Neither can file a credential under a name of the caller's
    /// choosing — see `iam::store::add`, which takes no identity argument.
    fn new(owner: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        let (owner, name) = (owner.into(), name.into());
        claim("owner", &owner)?;
        claim("name", &name)?;
        Ok(Self { owner, name })
    }

    /// Derive the identity from an access token's OWN claims, offline.
    ///
    /// THIS LABELS OUR OWN STORAGE ONLY. It is NEVER an authorization decision.
    /// The decode is deliberately unverified — we hold no signing key, and
    /// filing a credential must not need a network round-trip. SuperAdmin
    /// (`owner == "admin"`) and billing are decided SERVER-SIDE from the
    /// token the server itself verifies; forging `owner` here only mislabels
    /// the forger's own keychain slot and grants nothing. Do not let this
    /// decode gate anything.
    pub fn from_access_token(access_token: &str) -> Result<Self> {
        let raw = match payload(access_token) {
            Some(raw) => raw,
            // A key is not an identity. An `hk-` gateway key has no derivable
            // principal, so filing it in an identity-keyed store would mean
            // FABRICATING one — worse than refusing. Name the alternative rather
            // than dead-ending: "not a token" tells a CI user nothing about why.
            //
            // If a real machine-to-machine caller ever needs `hk-`, the answer is
            // an env read at the point of use (`HANZO_API_KEY` → the gateway),
            // NOT an identity in this store. Do not re-litigate this into a
            // synthetic principal.
            _ => bail!(
                "not a hanzo.ai access token: the CLI files a credential under the `owner`/`name` \
                 claims the token itself carries, and this value has none.\n\
                 An `hk-` gateway API key identifies no principal, so it is not an identity and \
                 cannot be stored as one.\n\
                 Run `hanzo auth login` to sign in as a human identity (it obtains an IAM access token)."
            ),
        };
        let claims: Claims = serde_json::from_slice(&raw)
            .context("parsing access-token claims (no `owner`/`name`?)")?;
        Self::new(claims.owner, claims.name)
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// A user-supplied selector naming an identity that ALREADY exists: the exact
/// `owner/name`, or a bare `owner` to be resolved when it is unambiguous.
/// Selecting is not labeling — resolution only ever returns a stored identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    Exact(Identity),
    Owner(String),
}

impl FromStr for Selector {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.split_once('/') {
            Some((owner, name)) => Ok(Selector::Exact(Identity::new(owner, name)?)),
            None => {
                claim("owner", s)?;
                Ok(Selector::Owner(s.to_string()))
            }
        }
    }
}

/// Unsigned JWTs for tests in this crate and its dependents.
pub mod testjwt {
    use base64::Engine;

    /// Mint an unsigned-but-well-formed JWT carrying `owner`/`name`. The CLI
    /// never verifies the signature (that is the server's job), so a fixed
    /// placeholder is faithful to what the decode path actually sees.
    pub fn jwt(owner: &str, name: &str) -> String {
        claims_jwt(&format!(
            r#"{{"owner":"{owner}","name":"{name}","sub":"u-1"}}"#
        ))
    }

    pub fn claims_jwt(claims_json: &str) -> String {
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        format!(
            "{}.{}.{}",
            b64(br#"{"alg":"RS256","typ":"JWT"}"#),
            b64(claims_json.as_bytes()),
            "c2ln" // signature bytes are irrelevant to a labeling decode
        )
    }
}

#[cfg(test)]
mod tests {
    use super::testjwt::{claims_jwt, jwt};
    use super::*;

    // `hanzo link` publishes a shell FOR an address, so an address that is not
    // there has to be absent rather than empty: the frontend reads it as a glob,
    // and an empty glob matches nothing — a terminal its own publisher cannot
    // open. Refusing to publish says so; publishing an unopenable one does not.
    #[test]
    fn an_address_is_read_off_the_token_or_reported_missing() {
        assert_eq!(
            email(&claims_jwt(
                r#"{"owner":"hanzo","name":"a","email":"a@hanzo.ai"}"#
            ))
            .as_deref(),
            Some("a@hanzo.ai")
        );
        assert_eq!(
            display(&claims_jwt(
                r#"{"owner":"hanzo","name":"z","displayName":"Zach Kelling"}"#
            ))
            .as_deref(),
            Some("Zach Kelling")
        );
        assert_eq!(display(&jwt("hanzo", "z")), None);
        for without in [
            r#"{"owner":"hanzo","name":"a"}"#,
            r#"{"owner":"hanzo","name":"a","email":""}"#,
            r#"{"owner":"hanzo","name":"a","email":"   "}"#,
        ] {
            assert_eq!(email(&claims_jwt(without)), None, "{without}");
        }
        // A gateway key is not a token and claims nothing.
        assert_eq!(email("hk-abc123"), None);
        assert_eq!(email(""), None);
    }

    #[test]
    fn the_issuing_client_is_azp_else_the_one_aud() {
        let party = |claims: &str| party(&claims_jwt(claims));
        let azp = r#"{"owner":"admin","name":"z","azp":"admin-cli","aud":["hanzo-cli"]}"#;
        assert_eq!(party(azp).as_deref(), Some("admin-cli"));
        assert_eq!(party(r#"{"aud":["lux-cli"]}"#).as_deref(), Some("lux-cli"));
        assert_eq!(party(r#"{"aud":"lux-cli"}"#).as_deref(), Some("lux-cli"));
        assert_eq!(
            party(r#"{"azp":"","aud":"lux-cli"}"#).as_deref(),
            Some("lux-cli")
        );
        for none in [
            r#"{"aud":["a","b"]}"#,
            r#"{"aud":[]}"#,
            r#"{"azp":" "}"#,
            r#"{"owner":"hanzo"}"#,
        ] {
            assert_eq!(party(none), None, "{none}");
        }
        assert_eq!(super::party("hk-abc"), None);
    }

    #[test]
    fn identity_is_derived_from_the_tokens_own_claims() {
        let id = Identity::from_access_token(&jwt("admin", "z")).unwrap();
        assert_eq!(id.owner, "admin");
        assert_eq!(id.name, "z");
        assert_eq!(id.to_string(), "admin/z");

        let id = Identity::from_access_token(&jwt("hanzo", "z")).unwrap();
        assert_eq!(id.to_string(), "hanzo/z");
    }

    /// IAM mints human usernames — an interior space or a non-ASCII letter is a
    /// legal claim, and rejecting it turns a successful browser sign-in into a
    /// dead end (v1.9.9 did exactly this to "Grace Hopper").
    #[test]
    fn human_usernames_are_legal_claims() {
        let id = Identity::from_access_token(&jwt("hanzo", "Grace Hopper")).unwrap();
        assert_eq!(id.to_string(), "hanzo/Grace Hopper");
        let id = Identity::from_access_token(&jwt("hanzo", "José")).unwrap();
        assert_eq!(id.name, "José");
        // And the selector round-trips it, quoted at the shell like any name.
        assert_eq!(
            "hanzo/Grace Hopper".parse::<Selector>().unwrap(),
            Selector::Exact(Identity::new("hanzo", "Grace Hopper").unwrap())
        );
    }

    /// The billing key IS `owner` — one value, no separate selector anywhere.
    #[test]
    fn owner_is_the_billing_org() {
        let su = Identity::from_access_token(&jwt("admin", "z")).unwrap();
        let org = Identity::from_access_token(&jwt("hanzo", "z")).unwrap();
        // Same human, same username — the ONLY thing that distinguishes the
        // billing org (and the SuperAdmin predicate) is `owner`.
        assert_eq!(su.name, org.name);
        assert_ne!(su.owner, org.owner);
    }

    #[test]
    fn a_non_jwt_token_has_no_derivable_identity() {
        // An `hk-` gateway key carries no identity claims; it cannot be filed.
        for bad in ["hk-abcdef", "", "a.b", "a.b.c.d", "...", "not a token"] {
            assert!(
                Identity::from_access_token(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn claims_without_owner_or_name_are_rejected() {
        assert!(Identity::from_access_token(&claims_jwt(r#"{"name":"z"}"#)).is_err());
        assert!(Identity::from_access_token(&claims_jwt(r#"{"owner":"admin"}"#)).is_err());
        assert!(Identity::from_access_token(&claims_jwt(r#"{"owner":"","name":"z"}"#)).is_err());
    }

    /// A claim is attacker-influenced. A separator in `owner`/`name` would let a
    /// forged token address another identity's keychain slot — reject it at the
    /// value boundary so no slot can ever be spoofed.
    #[test]
    fn claims_cannot_inject_the_key_separator_or_traverse() {
        for (owner, name) in [
            ("hanzo/admin", "z"),
            ("admin", "z/../hanzo"),
            ("..", "z"),
            (".hidden", "z"),
            ("admin", ""),
            ("admin", "z\u{0}"),
            ("admin\\z", "z"),
            ("admin", "z\tk"),
            ("admin", "z "),
        ] {
            let token = claims_jwt(&format!(r#"{{"owner":"{owner}","name":"{name}"}}"#));
            assert!(
                Identity::from_access_token(&token).is_err(),
                "expected {owner:?}/{name:?} to be rejected"
            );
        }
    }

    #[test]
    fn selector_parses_exact_and_bare_owner() {
        assert_eq!(
            "admin/z".parse::<Selector>().unwrap(),
            Selector::Exact(Identity::new("admin", "z").unwrap())
        );
        assert_eq!(
            "admin".parse::<Selector>().unwrap(),
            Selector::Owner("admin".to_string())
        );
        assert!("admin/".parse::<Selector>().is_err());
        assert!("/z".parse::<Selector>().is_err());
        assert!("a/b/c".parse::<Selector>().is_err());
    }

    #[test]
    fn orgs_decodes_valid_unique_org_claims() {
        let tok = claims_jwt(
            r#"{"owner":"hanzo","name":"james","orgs":["hanzo","carbon-district","hanzo","","../bad","lux"]}"#,
        );
        assert_eq!(orgs(&tok), vec!["hanzo", "carbon-district", "lux"]);
        assert!(orgs(&jwt("hanzo", "james")).is_empty());
        assert!(orgs("hk-not-a-jwt").is_empty());
    }

    #[test]
    fn has_audience_matches_string_and_array_claims() {
        let single = claims_jwt(r#"{"owner":"hanzo","name":"z","aud":"hanzo-git"}"#);
        assert!(has_audience(&single, "hanzo-git"));
        assert!(!has_audience(&single, "hanzo-cli"));
        assert!(!has_audience(&single, ""));

        let multi = claims_jwt(r#"{"owner":"hanzo","name":"z","aud":["hanzo-cli","hanzo-git"]}"#);
        assert!(has_audience(&multi, "hanzo-git"));
        assert!(has_audience(&multi, "hanzo-cli"));
        assert!(!has_audience(&multi, "other"));

        assert!(!has_audience(&jwt("hanzo", "z"), "hanzo-git"));
        assert!(!has_audience("not-a-jwt", "hanzo-git"));
    }
}
