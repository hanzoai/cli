//! The engine behind `hanzo eval run --model M`.
//!
//! A model hanzod already serves is called on hanzod, not through an alias. Weights named by
//! a path, or by `org/repo@rev` of the shared model cache, are loaded into hanzod for the run
//! and unloaded after it, and only when nothing else is loaded: hanzod serves one model per
//! machine and this never evicts one. Every other name goes to the provider as before. Every
//! response says who served it; nothing here checks that.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use hanzo_client::Method;
use serde_json::{json, Value};

use crate::commands::{daemon, engine, host};

const MODELS: &str = "/v1/engine/models";

/// Where the model of a run is served.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Not served here: the provider answers, as it always did.
    Provider,
    /// hanzod already serves it under this id.
    Serving(String),
    /// hanzod loads exactly these weights first.
    Load(PathBuf),
}

/// What this command put into hanzod, to take out again.
#[derive(Debug, Default)]
pub struct Lease {
    loaded: bool,
}

impl Lease {
    /// Unload what this command loaded and let hanzod resume its own model.
    pub async fn release(self) -> Result<()> {
        if !self.loaded {
            return Ok(());
        }
        daemon::node(
            Method::POST,
            "/v1/engine/unload",
            Some(&json!({ "resume_autostart": true })),
        )
        .await
        .context("unloading the weights this run loaded")?;
        Ok(())
    }
}

/// Point the `--model` and `--api` of a `hanzo eval run` at the engine that serves the model.
pub async fn lease(args: &mut Vec<String>) -> Result<Lease> {
    let Some(model) = get(args, "--model") else {
        return Ok(Lease::default());
    };
    let weights = weights(&model, &engine::hf_hub_dir())?;
    if get(args, "--api").is_some() {
        if weights.is_some() {
            bail!("--api names an engine and these weights are loaded into hanzod: drop --api");
        }
        return Ok(Lease::default());
    }
    let addr = host::http_addr();
    let loaded = if weights.is_some() {
        host::ensure(&addr).await?;
        Some(loaded(&daemon::node(Method::GET, MODELS, None).await?))
    } else {
        daemon::probe_no_spawn(&Method::GET, MODELS)
            .await
            .filter(|r| (200..300).contains(&r.status))
            .map(|r| loaded(&r.body))
    };
    let (id, lease) = match plan(&model, weights, loaded.as_deref())? {
        Plan::Provider => return Ok(Lease::default()),
        Plan::Serving(id) => (id, Lease::default()),
        Plan::Load(path) => {
            let said = daemon::node(
                Method::POST,
                "/v1/engine/load",
                Some(&json!({ "model": path })),
            )
            .await
            .with_context(|| format!("loading {} into hanzod", path.display()))?;
            let lease = Lease { loaded: true };
            match said.get("model").and_then(Value::as_str) {
                Some(id) => (id.to_string(), lease),
                None => {
                    lease.release().await?;
                    bail!("hanzod loaded {} and named no model", path.display());
                }
            }
        }
    };
    set(args, "--model", &id);
    set(args, "--api", &format!("http://{addr}"));
    Ok(lease)
}

fn plan(model: &str, weights: Option<PathBuf>, loaded: Option<&[String]>) -> Result<Plan> {
    let Some(path) = weights else {
        return Ok(match loaded {
            Some(l) if l.iter().any(|m| m == model) => Plan::Serving(model.to_string()),
            _ => Plan::Provider,
        });
    };
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{} names no weights", path.display()))?;
    match loaded.unwrap_or_default() {
        l if l.iter().any(|m| m == id) => Ok(Plan::Serving(id.to_string())),
        [] => Ok(Plan::Load(path)),
        l => bail!(
            "hanzod serves {} and holds one model per machine; these weights wait for it, or run on another machine (`hanzo-research dispatch`)",
            l.join(", ")
        ),
    }
}

/// The weights a `--model` names: a path, or `org/repo@rev` in the shared model cache. Nothing
/// is downloaded; weights that are not there are an error.
fn weights(model: &str, hub: &Path) -> Result<Option<PathBuf>> {
    if let Some(rest) = model.strip_prefix("~/") {
        let home = dirs::home_dir().context("no home directory for ~")?;
        return exists(&home.join(rest), model).map(Some);
    }
    if model.starts_with('/') || model.starts_with("./") || model.starts_with("../") {
        return exists(Path::new(model), model).map(Some);
    }
    let Some((repo, rev)) = model.split_once('@') else {
        return Ok(None);
    };
    let dir = engine::repo_cache_dir(hub, repo);
    let rev = std::fs::read_to_string(dir.join("refs").join(rev))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| rev.to_string());
    let snap = dir.join("snapshots").join(&rev);
    if !snap.is_dir() {
        bail!(
            "{repo}@{rev} is not in the shared model cache ({}); `hanzo model pull {repo}` first",
            hub.display()
        );
    }
    Ok(Some(snap))
}

fn exists(path: &Path, said: &str) -> Result<PathBuf> {
    path.canonicalize()
        .with_context(|| format!("weights `{said}` do not exist"))
}

/// The ids hanzod reports loaded.
fn loaded(models: &Value) -> Vec<String> {
    models
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| m.get("loaded").and_then(Value::as_bool) == Some(true))
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn get(args: &[String], name: &str) -> Option<String> {
    let eq = format!("{name}=");
    args.iter().enumerate().find_map(|(i, a)| {
        a.strip_prefix(&eq)
            .map(str::to_string)
            .or_else(|| (a == name).then(|| args.get(i + 1).cloned()).flatten())
    })
}

fn set(args: &mut Vec<String>, name: &str, value: &str) {
    let eq = format!("{name}=");
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            args.drain(i..(i + 2).min(args.len()));
        } else if args[i].starts_with(&eq) {
            args.remove(i);
        } else {
            i += 1;
        }
    }
    args.push(name.to_string());
    args.push(value.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_flag_is_read_and_replaced_in_both_spellings() {
        let mut a = argv(&["run", "--model", "zen7", "--suite", "core"]);
        assert_eq!(get(&a, "--model").as_deref(), Some("zen7"));
        set(&mut a, "--model", "abc");
        assert_eq!(a, argv(&["run", "--suite", "core", "--model", "abc"]));
        let mut b = argv(&["--model=zen7", "--json"]);
        assert_eq!(get(&b, "--model").as_deref(), Some("zen7"));
        set(&mut b, "--model", "abc");
        assert_eq!(b, argv(&["--json", "--model", "abc"]));
        assert_eq!(get(&b, "--api"), None);
        assert_eq!(get(&argv(&["--model"]), "--model"), None);
    }

    #[test]
    fn a_name_is_not_weights_and_a_path_must_exist() {
        let hub = tempfile::tempdir().unwrap();
        assert_eq!(weights("zen7", hub.path()).unwrap(), None);
        assert_eq!(weights("openai/gpt-oss", hub.path()).unwrap(), None);
        assert!(weights("/nowhere/at/all", hub.path()).is_err());
        let dir = tempfile::tempdir().unwrap();
        let got = weights(dir.path().to_str().unwrap(), hub.path()).unwrap();
        assert_eq!(got, Some(dir.path().canonicalize().unwrap()));
    }

    #[test]
    fn a_repo_at_a_revision_is_the_cached_snapshot_never_a_download() {
        let hub = tempfile::tempdir().unwrap();
        let repo = engine::repo_cache_dir(hub.path(), "zenlm/zen7");
        let sha = "a".repeat(40);
        std::fs::create_dir_all(repo.join("snapshots").join(&sha)).unwrap();
        std::fs::create_dir_all(repo.join("refs")).unwrap();
        std::fs::write(repo.join("refs").join("main"), format!("{sha}\n")).unwrap();
        let snap = repo.join("snapshots").join(&sha);
        assert_eq!(weights("zenlm/zen7@main", hub.path()).unwrap(), Some(snap.clone()));
        assert_eq!(weights(&format!("zenlm/zen7@{sha}"), hub.path()).unwrap(), Some(snap));
        let err = weights("zenlm/zen7@nope", hub.path()).unwrap_err().to_string();
        assert!(err.contains("not in the shared model cache"), "{err}");
        assert!(weights("zenlm/other@main", hub.path()).is_err());
    }

    #[test]
    fn hanzod_reports_what_is_loaded() {
        let body = json!({"data": [
            {"id": "a", "loaded": true}, {"id": "b", "loaded": false}, {"id": "c"}, {"loaded": true}
        ]});
        assert_eq!(loaded(&body), vec!["a".to_string()]);
        assert!(loaded(&json!({})).is_empty());
    }

    #[test]
    fn a_name_is_served_by_hanzod_only_when_hanzod_has_it_loaded() {
        let on = ["zen7".to_string()];
        assert_eq!(plan("zen7", None, Some(&on)).unwrap(), Plan::Serving("zen7".into()));
        assert_eq!(plan("zen7", None, Some(&[])).unwrap(), Plan::Provider);
        assert_eq!(plan("zen7", None, None).unwrap(), Plan::Provider);
        assert_eq!(plan("gpt-5", None, Some(&on)).unwrap(), Plan::Provider);
    }

    #[test]
    fn weights_load_into_an_empty_hanzod_and_never_evict_another_model() {
        let path = PathBuf::from("/data/models/hf/hub/models--z--q/snapshots/abc");
        assert_eq!(
            plan("m", Some(path.clone()), Some(&[])).unwrap(),
            Plan::Load(path.clone())
        );
        assert_eq!(plan("m", Some(path.clone()), None).unwrap(), Plan::Load(path.clone()));
        let same = ["abc".to_string()];
        assert_eq!(plan("m", Some(path.clone()), Some(&same)).unwrap(), Plan::Serving("abc".into()));
        let other = ["zen7-35b".to_string()];
        let err = plan("m", Some(path), Some(&other)).unwrap_err().to_string();
        assert!(err.contains("zen7-35b") && err.contains("one model per machine"), "{err}");
    }

    #[tokio::test]
    async fn without_a_model_or_with_an_explicit_engine_nothing_moves() {
        let mut a = argv(&["run", "--suite", "core"]);
        assert!(!lease(&mut a).await.unwrap().loaded);
        assert_eq!(a, argv(&["run", "--suite", "core"]));
        let mut b = argv(&["run", "--model", "zen7", "--api", "http://x"]);
        assert!(!lease(&mut b).await.unwrap().loaded);
        assert_eq!(b, argv(&["run", "--model", "zen7", "--api", "http://x"]));
        let mut c = argv(&["run", "--model", "/", "--api", "http://x"]);
        assert!(lease(&mut c).await.unwrap_err().to_string().contains("drop --api"));
    }
}
