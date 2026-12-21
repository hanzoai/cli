//! `hanzo config` — manage LOCAL CLI settings (`~/.config/hanzo/config.toml`).
//!
//! `list` prints the whole document; `get KEY` reads one dotted key
//! (`network.active`, `code.link`); `set KEY VALUE` writes one. A `set` goes
//! through the ONE atomic writer (`Config::update`: lock, re-read, tmp+rename) so
//! it never races another `hanzo` process, and it REFUSES a value that would make
//! the document unparseable — a settings editor must never corrupt the file the
//! rest of the CLI reads. Non-secret settings only: tokens and wallet keys live
//! in the credential vault, never here (`config list` can never leak one).

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::commands::product::{emit, OperationRegistry};
use crate::config::Config;

/// Output surface format for `hanzo config schema`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaFormat {
    #[value(name = "mcp")]
    Mcp,
    #[value(name = "json-schema")]
    JsonSchema,
    #[value(name = "openapi")]
    Openapi,
    #[value(name = "python-sdk")]
    PythonSdk,
    #[value(name = "desktop")]
    Desktop,
    #[value(name = "docs")]
    Docs,
}

/// `hanzo config schema [--format ...] [--capabilities ...]` — emit schemas
/// deterministically from the single unified `OperationRegistry`.
pub fn schema(format: SchemaFormat, capabilities: &[String]) -> Result<()> {
    let registry = if capabilities.is_empty() {
        OperationRegistry::canonical()
    } else {
        OperationRegistry::surface_for_capabilities(capabilities)
    };
    match format {
        SchemaFormat::Mcp => {
            println!("{}", serde_json::to_string_pretty(&emit::emit_mcp_tools(&registry))?);
        }
        SchemaFormat::JsonSchema => {
            println!(
                "{}",
                serde_json::to_string_pretty(&emit::emit_json_schema(&registry))?
            );
        }
        SchemaFormat::Openapi => {
            println!("{}", serde_json::to_string_pretty(&emit::emit_openapi(&registry))?);
        }
        SchemaFormat::PythonSdk => {
            println!(
                "{}",
                serde_json::to_string_pretty(&emit::emit_python_sdk_manifest(&registry))?
            );
        }
        SchemaFormat::Desktop => {
            println!(
                "{}",
                serde_json::to_string_pretty(&emit::emit_desktop_actions(&registry))?
            );
        }
        SchemaFormat::Docs => {
            print!("{}", emit::emit_docs_markdown(&registry));
        }
    }
    Ok(())
}

/// `hanzo config list` — the whole config as pretty TOML.
pub fn list(cfg: &Config) -> Result<()> {
    print!(
        "{}",
        toml::to_string_pretty(cfg).context("serializing config")?
    );
    Ok(())
}

/// `hanzo config get KEY` — one dotted key.
pub fn get(cfg: &Config, key: &str) -> Result<()> {
    let v = tree(cfg)?;
    let found = walk(&v, key).ok_or_else(|| anyhow!("no such key: {key}"))?;
    println!("{}", render(found));
    Ok(())
}

/// `hanzo config set KEY VALUE` — set one dotted key, verified.
pub fn set(cfg: &mut Config, key: &str, value: &str) -> Result<()> {
    let stored = if key == "code.effort" {
        hanzo_gen::reasoning::parse_cli_effort(value)
            .map_err(|e| anyhow!(e))?
            .as_str()
            .to_string()
    } else {
        value.to_string()
    };
    cfg.update(|fresh| {
        let mut v = tree(fresh)?;
        place(&mut v, key, scalar(&stored))?;
        // Round-trip: the mutated document MUST still deserialize to a valid
        // Config, or we refuse — never write a file `Config::load` would reject.
        // `path` is `#[serde(skip)]`, so it is absent here and defaulted back on
        // load; `update` writes with its own captured path regardless.
        *fresh = serde_json::from_value(v)
            .with_context(|| format!("`{key} = {stored}` would make the config invalid"))?;
        // AND IT MUST HAVE SURVIVED THE ROUND TRIP. serde drops a field the type
        // does not declare rather than refusing it, so a key this Config has no
        // home for is silently discarded here — the write then succeeds, the file
        // is unchanged, and `set` prints the assignment it did not make. That is
        // how `network.local.api` reported success and `get` answered "no such
        // key" a moment later. Read it back off the value actually being written.
        let back = tree(fresh)?;
        if walk(&back, key).is_none() {
            bail!("`{key}` is not a setting this config holds — nothing was written");
        }
        Ok(())
    })?;
    println!("{key} = {stored}");
    Ok(())
}

/// The config as a navigable JSON tree (its Serialize mirror; `path` is skipped).
fn tree(cfg: &Config) -> Result<Value> {
    serde_json::to_value(cfg).context("reading config")
}

/// Follow a dotted path through nested objects.
fn walk<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.').try_fold(v, |cur, seg| cur.get(seg))
}

/// Set a dotted path, creating intermediate objects. REFUSES to traverse through
/// an existing non-object (e.g. `code.link.x` when `code.link` is a bool) — it
/// never clobbers a scalar to make room for a deeper key.
fn place(v: &mut Value, key: &str, val: Value) -> Result<()> {
    let segs: Vec<&str> = key.split('.').collect();
    if segs.iter().any(|s| s.is_empty()) {
        bail!("invalid key: {key:?}");
    }
    let mut cur = v;
    for (i, seg) in segs.iter().enumerate() {
        let obj = cur
            .as_object_mut()
            .ok_or_else(|| anyhow!("cannot set `{key}`: `{seg}` is not a table"))?;
        if i + 1 == segs.len() {
            obj.insert(seg.to_string(), val);
            return Ok(());
        }
        match obj.get(*seg) {
            Some(existing) if !existing.is_object() => {
                bail!("cannot set `{key}`: `{seg}` is not a table")
            }
            Some(_) => {}
            None => {
                obj.insert(seg.to_string(), Value::Object(Default::default()));
            }
        }
        cur = obj.get_mut(*seg).unwrap();
    }
    Ok(())
}

/// Interpret a CLI value at its natural JSON type: `true`/`false` → bool, an
/// integer or float → number, everything else → string. So `config set code.link
/// false` stores a real bool the typed Config expects, not the string "false".
fn scalar(s: &str) -> Value {
    match s {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(i) = s.parse::<i64>() {
        return Value::from(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        return Value::from(f);
    }
    Value::String(s.to_string())
}

/// Render a found value for `get`: a bare string prints its inner text (pipes
/// clean); a structure prints compact JSON.
fn render(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_types_are_natural() {
        assert_eq!(scalar("true"), Value::Bool(true));
        assert_eq!(scalar("false"), Value::Bool(false));
        assert_eq!(scalar("42"), Value::from(42i64));
        assert_eq!(scalar("enso"), Value::String("enso".into()));
    }

    #[test]
    fn walk_reads_a_dotted_key() {
        let v = serde_json::json!({"code": {"link": true, "theme": "dracula"}});
        assert_eq!(
            walk(&v, "code.theme"),
            Some(&Value::String("dracula".into()))
        );
        assert_eq!(walk(&v, "code.link"), Some(&Value::Bool(true)));
        assert_eq!(walk(&v, "code.missing"), None);
    }

    #[test]
    fn place_sets_and_creates_intermediate_tables() {
        let mut v = serde_json::json!({"code": {"link": true}});
        place(&mut v, "code.theme", Value::String("nord".into())).unwrap();
        assert_eq!(walk(&v, "code.theme"), Some(&Value::String("nord".into())));
        place(&mut v, "a.b.c", Value::from(1i64)).unwrap();
        assert_eq!(walk(&v, "a.b.c"), Some(&Value::from(1i64)));
        // Setting THROUGH a scalar is refused, not silently reshaped.
        assert!(place(&mut v, "code.link.x", Value::from(1i64)).is_err());
    }

    #[test]
    fn code_effort_validates_and_normalizes_full_reasoning_ladder() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.set_path_for_test(dir.path().join("config.toml"));

        for (raw, canonical) in [
            ("auto", "auto"),
            ("off", "off"),
            ("none", "off"),
            ("minimal", "minimal"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "xhigh"),
            ("max", "max"),
        ] {
            set(&mut cfg, "code.effort", raw).expect(raw);
            assert_eq!(cfg.code.effort.as_deref(), Some(canonical), "{raw}");
        }
        assert!(set(&mut cfg, "code.effort", "extreme").is_err());
    }
}
