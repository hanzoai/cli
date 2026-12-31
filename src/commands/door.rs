//! `hanzo <svc> <verb>`: list, describe and call over `GET /v1` and `GET /v1/<svc>`.
//!
//! A capability that reads its own root has no index there, so it is described
//! from `GET /v1/openapi.json?capability=<svc>`.

use anyhow::{anyhow, bail, Context, Result};
use hanzo_client::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use crate::commands::product::{self, Output, Seam};
use crate::config::Config;
use crate::iam::{paths, secret, store};

/// An argv that may name a published capability.
pub struct Claim {
    pub config: Option<PathBuf>,
    pub org: Option<String>,
    pub svc: String,
    /// `svc` is published, or is `list`.
    pub listed: bool,
    verbose: u8,
    words: Vec<String>,
    /// A local command owns `svc`; only the verbs it lacks are dispatched.
    local: bool,
}

/// One operation as the index and `?verb=` answer it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Op {
    verb: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    does: String,
    method: String,
    href: String,
    #[serde(default, rename = "in", skip_serializing_if = "Value::is_null")]
    input: Value,
    #[serde(default, rename = "out", skip_serializing_if = "Value::is_null")]
    output: Value,
}

fn named(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_lowercase())
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Split the global flags before the verb out of `argv` and decide whether the rest
/// can be a capability call. A local command keeps every subcommand and positional it has.
pub fn claim(tree: &clap::Command, argv: &[String]) -> Option<Claim> {
    let (mut config, mut org, mut words) = (None, None, Vec::new());
    let mut verbose = 0u8;
    let mut it = argv.iter().skip(1);
    while let Some(word) = it.next() {
        // Past the verb every word is the operation's.
        if words.len() > 1 {
            words.push(word.clone());
            continue;
        }
        match word.as_str() {
            "--config" | "-c" => config = it.next().map(PathBuf::from),
            "--as" => org = it.next().cloned(),
            "--verbose" | "-v" => verbose = verbose.saturating_add(1),
            "-vv" => verbose = verbose.saturating_add(2),
            "-vvv" => verbose = verbose.saturating_add(3),
            other => {
                if let Some(v) = other.strip_prefix("--as=") {
                    org = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--config=") {
                    config = Some(PathBuf::from(v));
                } else if words.is_empty() && other.starts_with('-') {
                    return None;
                } else {
                    words.push(other.to_string());
                }
            }
        }
    }
    if words.is_empty() {
        return None;
    }
    let svc = words.remove(0);
    if !named(&svc) || svc == "help" || hanzo_gen::backend::BackendKind::names(&svc) {
        return None;
    }
    let local = match tree.find_subcommand(&svc) {
        None => false,
        Some(own) => {
            let verb = words.first()?;
            if !own.has_subcommands()
                || own.get_positionals().next().is_some()
                || own.is_allow_external_subcommands_set()
                || !named(verb)
                || verb == "help"
                || own.find_subcommand(verb).is_some()
            {
                return None;
            }
            true
        }
    };
    Some(Claim {
        config,
        org,
        svc,
        listed: false,
        verbose,
        words,
        local,
    })
}

/// The caller's own connection; anonymous once IAM has ended the identity.
async fn open(cfg: &mut Config) -> Result<Seam> {
    match Seam::open(cfg, paths::DEFAULT_BRAND).await {
        Err(e) if e.is::<store::Ended>() => Seam::anonymous(cfg).await,
        other => other,
    }
}

async fn get(cloud: &Seam, path: &str, query: &[String]) -> Result<Value> {
    let reply = cloud.send(Method::GET, path, query, None).await?;
    if !(200..300).contains(&reply.status) {
        bail!("{path} answered {}", reply.status);
    }
    Ok(reply.body)
}

fn printable(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn line(name: &str, kind: &str, does: &str) -> String {
    let does = printable(does).replace('\n', " ");
    format!("{:<32} {:<7} {does}", printable(name), printable(kind))
}

/// Answers `false` when the argv names no published capability.
pub async fn run(cfg: &mut Config, claim: &mut Claim) -> Result<bool> {
    let Claim {
        svc,
        words,
        local,
        listed,
        verbose,
        ..
    } = claim;
    let lone = words.is_empty();
    // Only a call, never a task: `list`, or a flag after the verb.
    let call_only = (svc == "list" && lone) || words.iter().skip(1).any(|w| w.starts_with("--"));
    let root = async {
        let cloud = open(cfg).await?;
        let root = get(&cloud, "/v1", &[]).await?;
        let all = root["capabilities"]
            .as_array()
            .cloned()
            .ok_or_else(|| anyhow!("GET /v1 answered no capability list"))?;
        anyhow::Ok((cloud, all))
    }
    .await;
    let (cloud, all) = match root {
        Ok(found) => found,
        Err(e) if call_only && !*local => return Err(e.context("listing capabilities")),
        // A local command reports its own unknown verb; anything else may be a task.
        Err(e) => {
            if !*local && !lone {
                eprintln!("warning: listing capabilities: {e:#}");
            }
            return Ok(false);
        }
    };
    let list = svc == "list" && lone;
    if !list && !all.iter().any(|c| c["name"].as_str() == Some(svc.as_str())) {
        return Ok(false);
    }
    *listed = true;
    crate::start(*verbose);
    crate::commands::host::retire_shared();
    if list {
        for c in &all {
            let text = |k: &str| c[k].as_str().unwrap_or_default();
            println!("{}", line(text("name"), "", text("description")));
        }
        return Ok(true);
    }

    let base = format!("/v1/{svc}");
    let reply = cloud.send(Method::GET, &base, &[], None).await?;
    let indexed = match reply.status {
        200..=299 => Some(reply.body)
            .filter(|v| v["name"].as_str() == Some(svc.as_str()))
            .and_then(|v| Vec::<Op>::deserialize(&v["operations"]).ok()),
        // The root is the capability's own resource read, and refuses as one.
        400 | 401 | 403 | 404 | 405 => None,
        status => bail!("{base} answered {status}"),
    };
    let sliced = indexed.is_none();
    let ops = match indexed {
        Some(ops) => ops,
        None => {
            let query = [format!("capability={svc}")];
            of_document(svc, &get(&cloud, "/v1/openapi.json", &query).await?)
        }
    };

    let help = |w: &String| w == "--help" || w == "-h";
    let Some(verb) = words.first().filter(|w| !w.starts_with('-')) else {
        for op in &ops {
            println!("{}", line(&op.verb, &op.kind, &op.does));
        }
        return Ok(true);
    };
    let Some(op) = ops.into_iter().find(|op| &op.verb == verb) else {
        if *local {
            return Ok(false);
        }
        bail!(
            "hanzo {svc}: no verb `{verb}`. Verbs: `hanzo {svc}`. A coding task: `hanzo dev \"<task>\"`"
        );
    };
    let op = if sliced {
        op
    } else {
        let query = [format!("verb={verb}")];
        serde_json::from_value(get(&cloud, &base, &query).await?)
            .with_context(|| format!("describing {svc} {verb}"))?
    };
    let rest = &words[1..];
    if rest.iter().any(help) {
        println!("{}", serde_json::to_string_pretty(&op)?);
        return Ok(true);
    }
    call(cfg, &op, rest).await?;
    Ok(true)
}

/// The capability's operations as its slice of the OpenAPI document states them.
fn of_document(svc: &str, doc: &Value) -> Vec<Op> {
    let mut ops = Vec::new();
    let Some(paths) = doc["paths"].as_object() else {
        return ops;
    };
    for (href, item) in paths {
        for method in ["get", "post", "put", "patch", "delete", "head"] {
            let op = &item[method];
            let Some(id) = op["operationId"].as_str() else {
                continue;
            };
            let replies = op["responses"].as_object();
            let has = |code: &str| replies.is_some_and(|r| r.contains_key(code));
            let events = replies.is_some_and(|r| {
                r.values()
                    .any(|v| !v["content"]["text/event-stream"].is_null())
            });
            let kind = if events || has("101") {
                "stream"
            } else if has("202") {
                "job"
            } else {
                "unary"
            };
            let (mut props, mut required) = (Map::new(), Vec::new());
            for p in op["parameters"].as_array().into_iter().flatten() {
                let p = deref(doc, p);
                if matches!(p["in"].as_str(), Some("header" | "cookie")) {
                    continue;
                }
                if let Some(name) = p["name"].as_str() {
                    props.insert(name.to_string(), p["schema"].clone());
                    if p["required"].as_bool() == Some(true) {
                        required.push(name.to_string());
                    }
                }
            }
            let body = &deref(doc, &op["requestBody"])["content"]["application/json"]["schema"];
            let params = json!({ "type": "object", "properties": props, "required": required });
            let mut input = if body.is_null() {
                params
            } else {
                json!({ "allOf": [params, body] })
            };
            if let Some(map) = input.as_object_mut() {
                map.insert("components".into(), doc["components"].clone());
            }
            ops.push(Op {
                verb: id
                    .strip_prefix(&format!("{svc}."))
                    .unwrap_or(id)
                    .to_string(),
                kind: kind.into(),
                does: op["summary"].as_str().unwrap_or_default().to_string(),
                method: method.to_ascii_uppercase(),
                href: href.clone(),
                input,
                output: Value::Null,
            });
        }
    }
    ops
}

/// Follow a local `$ref` within `root`.
fn deref<'a>(root: &'a Value, v: &'a Value) -> &'a Value {
    v["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|p| root.pointer(p))
        .unwrap_or(v)
}

/// The properties and required names of `schema`, its composed members included.
/// A name is required by `oneOf`/`anyOf` only when every member requires it.
fn shape(root: &Value, schema: &Value, depth: u8) -> (Map<String, Value>, BTreeSet<String>) {
    let schema = deref(root, schema);
    let mut props = schema["properties"].as_object().cloned().unwrap_or_default();
    let mut required: BTreeSet<String> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if depth == 0 {
        return (props, required);
    }
    for key in ["allOf", "oneOf", "anyOf"] {
        let mut common: Option<BTreeSet<String>> = None;
        for member in schema[key].as_array().into_iter().flatten() {
            let (more, needs) = shape(root, member, depth - 1);
            for (name, field) in more {
                if deref(root, &field)["format"] == "password" || !props.contains_key(&name) {
                    props.insert(name, field);
                }
            }
            if key == "allOf" {
                required.extend(needs);
            } else {
                common = Some(match common {
                    None => needs,
                    Some(have) => have.intersection(&needs).cloned().collect(),
                });
            }
        }
        required.extend(common.unwrap_or_default());
    }
    (props, required)
}

/// Names that describe a credential without carrying one.
const DESCRIBES: &[&str] = &[
    "file", "path", "hash", "salt", "ref", "id", "name", "type", "format", "method", "url", "uri",
    "days", "options", "ttl", "count", "enabled", "attributes", "fields", "prefix", "algorithm",
    "scheme", "kind", "mode", "expiry", "expires", "at", "by",
];

/// Pagination cursors, which end like credentials.
const CURSORS: &[&str] = &["pagetoken", "nexttoken", "continuationtoken"];

const CARRIES: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "apikey",
    "privatekey",
    "credential",
    "token",
    "accesskey",
    "secretkey",
];

/// An argument whose value must never pass through argv. `format: password`
/// decides; otherwise the name of a string does, and a `value` written to a
/// `secrets` or `credentials` route.
fn is_secret(href: &str, name: &str, schema: &Value) -> bool {
    if schema["format"] == "password" {
        return true;
    }
    if schema["type"].as_str().is_some_and(|t| t != "string") {
        return false;
    }
    if name == "value"
        && href
            .split('/')
            .any(|s| matches!(s, "secrets" | "credentials"))
    {
        return true;
    }
    let n: String = name
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    !DESCRIBES.iter().chain(CURSORS).any(|w| n.ends_with(w))
        && CARRIES.iter().any(|w| n.ends_with(w))
}

/// The first key under which argv carried a secret string, at any depth.
fn exposed(href: &str, v: &Value) -> Option<String> {
    match v {
        Value::Object(map) => map.iter().find_map(|(k, v)| {
            if v.as_str().is_some_and(|s| !s.is_empty()) && is_secret(href, k, &Value::Null) {
                Some(k.clone())
            } else {
                exposed(href, v)
            }
        }),
        Value::Array(items) => items.iter().find_map(|v| exposed(href, v)),
        _ => None,
    }
}

fn refused(key: &str) -> anyhow::Error {
    anyhow!("`{key}` is a secret and never goes in argv: pass `--{key} -`, pipe it, or use `--args -`")
}

/// The words after a verb.
#[derive(Debug, Default)]
struct Words {
    flags: Vec<(String, Option<String>)>,
    positional: Vec<String>,
    args: Option<String>,
    json: bool,
}

fn words(rest: &[String]) -> Result<Words> {
    let mut out = Words::default();
    let mut it = rest.iter().peekable();
    while let Some(word) = it.next() {
        let Some(flag) = word.strip_prefix("--").filter(|f| !f.is_empty()) else {
            if word
                .strip_prefix('-')
                .is_some_and(|f| f.starts_with(char::is_alphabetic))
            {
                bail!("short flags are global and go before the verb");
            }
            out.positional.push(word.clone());
            continue;
        };
        if flag == "json" {
            out.json = true;
            continue;
        }
        let (key, value) = match flag.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (
                flag.to_string(),
                it.next_if(|v| !v.starts_with("--")).cloned(),
            ),
        };
        if key == "args" {
            out.args = Some(value.ok_or_else(|| anyhow!("--args needs JSON or `-`"))?);
        } else {
            out.flags.push((key, value));
        }
    }
    Ok(out)
}

fn typed(key: &str, schema: &Value, value: Option<String>) -> Result<Value> {
    let kind = schema["type"].as_str();
    let Some(value) = value else {
        if matches!(kind, Some("boolean") | None) {
            return Ok(Value::Bool(true));
        }
        bail!("--{key} needs a value");
    };
    let parsed = || serde_json::from_str::<Value>(&value).ok();
    match kind {
        Some("string") => Ok(Value::String(value)),
        Some("integer" | "number" | "boolean" | "object") => {
            parsed().ok_or_else(|| anyhow!("--{key} takes a {}", kind.unwrap_or_default()))
        }
        Some("array") => match parsed() {
            Some(list @ Value::Array(_)) => Ok(list),
            _ => Ok(Value::Array(vec![typed(key, &schema["items"], Some(value))?])),
        },
        _ => Ok(parsed()
            .filter(|v| v.is_object() || v.is_array())
            .unwrap_or(Value::String(value))),
    }
}

/// One request, fully resolved.
#[derive(Debug)]
struct Plan {
    path: String,
    query: Vec<String>,
    body: Option<Value>,
}

/// Replace each `{param}` of `href`. A value can never re-address another route.
fn fill(
    href: &str,
    owner: Option<&str>,
    mut value: impl FnMut(&str, bool) -> Option<String>,
) -> Result<String> {
    if !href.starts_with("/v1/") || href.contains(['?', '#', '\\', ' ']) || href.contains("..") {
        bail!("refusing address {href:?}");
    }
    let mut out: Vec<String> = Vec::new();
    for seg in href.split('/') {
        let Some((head, tail)) = seg.split_once('{') else {
            out.push(seg.to_string());
            continue;
        };
        let (name, tail) = tail
            .split_once('}')
            .ok_or_else(|| anyhow!("refusing address {href:?}"))?;
        let org = out.last().is_some_and(|p| p == "orgs");
        let given = match value(name, org) {
            Some(v) => v,
            None if org => owner
                .ok_or_else(|| anyhow!("not signed in — run `hanzo login`"))?
                .to_string(),
            None => bail!("missing value for {{{name}}}"),
        };
        let encoded = if name.starts_with("wildcard") {
            product::enc_path(&given)?
        } else {
            if matches!(given.as_str(), "" | "." | "..") {
                bail!("invalid value for {{{name}}}");
            }
            product::enc(&given)
        };
        out.push(format!("{head}{encoded}{tail}"));
    }
    Ok(out.join("/"))
}

/// Place every word: path, then query, then body. `secret` supplies a value from
/// stdin or a prompt.
fn plan(
    op: &Op,
    words: Words,
    args: Option<Value>,
    mut piped: bool,
    owner: Option<&str>,
    mut secret: impl FnMut(&str) -> Result<String>,
) -> Result<Plan> {
    let root = &op.input;
    let read = matches!(op.method.as_str(), "GET" | "HEAD" | "DELETE");
    let (params, schema) = match root["allOf"].as_array().map(Vec::as_slice) {
        Some([params, body]) => (params, body),
        _ => (&Value::Null, root),
    };
    let empty = Map::new();
    let in_query = params["properties"].as_object().unwrap_or(&empty);
    let (declared, required) = shape(root, schema, 8);
    let spec = |key: &str| {
        deref(
            root,
            in_query
                .get(key)
                .or_else(|| declared.get(key))
                .unwrap_or(&Value::Null),
        )
    };
    let body_field = |key: &str| !read && !in_query.contains_key(key);
    let path_param = |key: &str| op.href.contains(&format!("{{{key}}}"));

    if !piped {
        if let Some(given) = args.as_ref() {
            // `format: password` is known only from the schema, at the top level.
            let declared_secret = given.as_object().and_then(|m| {
                m.iter()
                    .find(|(k, v)| {
                        v.as_str().is_some_and(|s| !s.is_empty())
                            && !path_param(k)
                            && is_secret(&op.href, k, spec(k))
                    })
                    .map(|(k, _)| k.clone())
            });
            if let Some(key) = declared_secret.or_else(|| exposed(&op.href, given)) {
                return Err(refused(&key));
            }
        }
    }

    let mut map = Map::new();
    let mut whole = None;
    match args {
        Some(Value::Object(m)) => map = m,
        Some(other) if !read && words.flags.is_empty() => whole = Some(other),
        Some(_) => bail!("--args takes a JSON object"),
        None => {}
    }
    for (flag, value) in words.flags {
        let under = flag.replace('-', "_");
        let known = |k: &str| in_query.contains_key(k) || declared.contains_key(k) || path_param(k);
        if matches!(flag.as_str(), "as" | "config" | "verbose") && !known(&flag) {
            bail!("`--{flag}` goes before the verb");
        }
        let key = if known(&flag) {
            flag
        } else if known(&under) {
            under
        } else if in_query.is_empty() && declared.is_empty() {
            flag
        } else {
            bail!("no argument `--{flag}`: `hanzo <svc> {} --help`", op.verb);
        };
        let schema = spec(&key);
        let value = if !path_param(&key) && is_secret(&op.href, &key, schema) {
            match value.as_deref() {
                None | Some("-") => {}
                Some(_) => return Err(refused(&key)),
            }
            piped = true;
            Value::String(secret(&key)?)
        } else {
            let value = typed(&key, schema, value)?;
            if let Some(inner) = exposed(&op.href, &value) {
                return Err(refused(&inner));
            }
            value
        };
        match (map.get_mut(&key), value) {
            (Some(Value::Array(have)), Value::Array(more)) => have.extend(more),
            (_, value) => {
                map.insert(key, value);
            }
        }
    }

    let mut positional = words.positional.into_iter();
    // An org segment is named by flag or is the caller's own, never a positional.
    let path = fill(&op.href, owner, |name, org| match map.remove(name) {
        Some(Value::String(s)) => Some(s),
        Some(v) => Some(v.to_string()),
        None if org => None,
        None => positional.next(),
    })?;
    // The word is not echoed: it may be a secret typed in the wrong place.
    if positional.next().is_some() {
        bail!("too many arguments: `hanzo <svc> {} --help`", op.verb);
    }

    let mut query = Vec::new();
    let mut body = Map::new();
    for (key, value) in map {
        if body_field(&key) {
            body.insert(key, value);
            continue;
        }
        let items = match value {
            Value::Array(items) => items,
            one => vec![one],
        };
        for item in items {
            match item {
                Value::String(s) => query.push(format!("{key}={s}")),
                v => query.push(format!("{key}={v}")),
            }
        }
    }

    // Only a required secret is asked for; an optional one comes by `--k -`.
    if !read && !piped && whole.is_none() {
        let needed: Vec<&String> = required
            .iter()
            .filter(|k| !path_param(k) && !in_query.contains_key(k.as_str()))
            .filter(|k| !body.contains_key(k.as_str()) && is_secret(&op.href, k, spec(k)))
            .collect();
        match needed.as_slice() {
            [] => {}
            [key] => {
                body.insert((*key).clone(), Value::String(secret(key)?));
            }
            _ => bail!("more than one secret is required: pass `--args -`"),
        }
    }
    if declared.contains_key("requestId") && !read {
        body.entry("requestId")
            .or_insert_with(|| json!(product::request_id()));
    }
    let sends = !read && (!body.is_empty() || !declared.is_empty());
    let body = whole.or_else(|| sends.then(|| Value::Object(body)));
    Ok(Plan { path, query, body })
}

/// The org that fills `{org}`: `--as` when given, else the caller's own.
fn org(cfg: &mut Config) -> Result<Option<String>> {
    store::pin(cfg, paths::DEFAULT_BRAND)?;
    Ok(cfg
        .org
        .clone()
        .or_else(|| store::acting(cfg, paths::DEFAULT_BRAND).map(|i| i.owner)))
}

async fn call(cfg: &mut Config, op: &Op, rest: &[String]) -> Result<()> {
    let mut words = words(rest)?;
    let piped = words.args.as_deref() == Some("-");
    let args = match words.args.take() {
        None => None,
        Some(a) => {
            let raw = if piped {
                secret::read_secret(std::io::stdin().lock())?
            } else {
                a
            };
            Some(serde_json::from_str(raw.trim()).context("--args must be JSON")?)
        }
    };
    let output = words.json.then_some(Output::Json);
    let owner = org(cfg)?;
    let verb = op.verb.clone();
    let plan = plan(op, words, args, piped, owner.as_deref(), |key| {
        match secret::secret_source(None, secret::stdin_is_tty()) {
            secret::SecretSource::Prompt => secret::prompt(&format!("{key} for {verb}")),
            _ => secret::read_secret(std::io::stdin().lock()),
        }
    })?;
    let method = product::parse_method(&op.method)?;
    if op.kind == "stream" && method == Method::GET {
        let cloud = Seam::open(cfg, paths::DEFAULT_BRAND).await?;
        let mut reply = cloud
            .open_sse(&plan.path, &plan.query, Duration::from_secs(30))
            .await?;
        let tty = std::io::stdout().is_terminal();
        let mut out = std::io::stdout();
        while let Some(chunk) = reply.chunk().await? {
            if tty {
                out.write_all(printable(&String::from_utf8_lossy(&chunk)).as_bytes())?;
            } else {
                out.write_all(&chunk)?;
            }
            out.flush()?;
        }
        return Ok(());
    }
    product::call(cfg, method, plan.path, plan.body, plan.query, output).await
}

#[cfg(test)]
#[path = "door_tests.rs"]
mod tests;
