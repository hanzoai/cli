//! GPU inventory cache. Only the human table falls back after a transient failure.

use anyhow::{ensure, Result};
use serde_json::Value;

use crate::config::Config;
use crate::dx_cache::{self, DxCache, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL};
use crate::iam::paths::DEFAULT_BRAND;

use super::{decode_gpus, inventory, queue, Gpu};

pub(crate) struct GpuListResult {
    pub raw: Value,
    pub gpus: Vec<Gpu>,
    pub cached_age_secs: Option<u64>,
    pub fallback_reason: Option<String>,
}

pub(crate) fn gpu_list_cache_key(cfg: &Config, query: &[String]) -> Option<String> {
    // A run-scoped caller may not share the locally selected user's inventory.
    if [
        "HANZO_API_KEY_FILE",
        "HANZO_API_KEY",
        "HANZO_API_TOKEN",
        "HANZO_TOKEN_COMMAND",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    let id = crate::iam::store::acting(cfg, DEFAULT_BRAND)?;
    let org = cfg.org.as_deref().unwrap_or(&id.owner);
    let net = crate::commands::network::active(cfg).name;
    let scope = serde_json::to_string(&(net, org, &id.owner, &id.name)).ok()?;
    let filters = serde_json::to_string(query).ok()?;
    Some(DxCache::scope_key("gpu_list", &scope, &filters))
}

pub(crate) fn read_cached_gpus(
    cache: &DxCache,
    cache_key: Option<&str>,
    device: Option<&str>,
) -> Option<GpuListResult> {
    let (raw, age_secs) = cache.get::<Value>(cache_key?).into_any()?;
    if inventory::incomplete(&raw) {
        return None;
    }
    let gpus = decode_gpus(&raw).ok()?;
    queue::check_inventory_scope(&gpus, device).ok()?;
    Some(GpuListResult {
        raw,
        gpus,
        cached_age_secs: Some(age_secs),
        fallback_reason: None,
    })
}

pub(super) fn resolve_live(
    cache: &DxCache,
    cache_key: Option<&str>,
    device: Option<&str>,
    as_json: bool,
    live: Result<(Value, Vec<Gpu>)>,
) -> Result<GpuListResult> {
    match live {
        Ok((raw, gpus)) => {
            let partial = inventory::incomplete(&raw);
            ensure!(
                !partial || !gpus.is_empty(),
                "Cannot determine GPU availability from a partial inventory"
            );
            if let Some(key) = cache_key.filter(|_| !partial) {
                let _ = cache.put(key, &raw, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL);
            }
            Ok(GpuListResult {
                raw,
                gpus,
                cached_age_secs: None,
                fallback_reason: None,
            })
        }
        Err(err) if !as_json && dx_cache::is_transient_error(&err) => {
            if let Some(mut hit) = read_cached_gpus(cache, cache_key, device) {
                hit.fallback_reason = Some(dx_cache::transient_status_label(&err));
                return Ok(hit);
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::product::{http_status_error, HttpStatusError};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn outage_requires_explicit_cache_for_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = DxCache::at(dir.path().to_path_buf());
        let key = DxCache::scope_key("gpu_list", "test", "outage");
        let raw = json!({"data":{"gpus":[]}});
        let age = DEFAULT_FRESH_TTL.as_secs() + 1;
        let fetched = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() - age;
        cache.put_at(&key, &raw, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL, fetched)?;
        let failed = || {
            Err(HttpStatusError {
                path: "/v1/gpus".into(),
                status: 500,
                detail: String::new(),
                hint: None,
            }
            .into())
        };

        let Err(err) = resolve_live(&cache, Some(&key), None, true, failed()) else {
            panic!("JSON needs a live inventory by default");
        };
        assert_eq!(http_status_error(&err).unwrap().status, 500);
        let explicit = read_cached_gpus(&cache, Some(&key), None).unwrap();
        let table = resolve_live(&cache, Some(&key), None, false, failed())?;
        for (hit, reason) in [(explicit, None), (table, Some("500"))] {
            assert_eq!(hit.raw, raw);
            assert_eq!(hit.fallback_reason.as_deref(), reason);
            assert!(hit.cached_age_secs.is_some_and(|secs| secs >= age));
        }
        Ok(())
    }

    #[test]
    fn partial_empty_is_unknown_in_both_formats_and_never_replaces_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = DxCache::at(dir.path().to_path_buf());
        let key = DxCache::scope_key("gpu_list", "test", "partial");
        let complete = json!({"gpus":[]});
        let partial = json!({"data":{"gpus":[],"degraded":["devices"]}});
        for as_json in [true, false] {
            for raw in [&complete, &partial] {
                let live = Ok((raw.clone(), decode_gpus(raw)?));
                let result = resolve_live(&cache, Some(&key), None, as_json, live);
                if raw == &complete {
                    let list = result?;
                    assert!(list.gpus.is_empty());
                    assert!(list.cached_age_secs.is_none());
                } else {
                    assert!(result.is_err());
                }
                assert_eq!(
                    read_cached_gpus(&cache, Some(&key), None).unwrap().raw,
                    complete
                );
            }
        }
        Ok(())
    }

    #[test]
    fn cached_inventory_must_be_scoped_and_complete() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = DxCache::at(dir.path().to_path_buf());
        let key = DxCache::scope_key("gpu_list", "test", "one");
        let mut record = json!({"gpus":[{"id":"a:0","device_id":"a"}]});
        cache.put(&key, &record, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL)?;
        assert!(read_cached_gpus(&cache, Some(&key), Some("a")).is_some());
        assert!(read_cached_gpus(&cache, Some(&key), Some("b")).is_none());
        assert!(read_cached_gpus(&cache, None, None).is_none());
        record["degraded"] = json!([{"source":"devices"}]);
        cache.put(&key, &record, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL)?;
        assert!(read_cached_gpus(&cache, Some(&key), Some("a")).is_none());
        Ok(())
    }
}
