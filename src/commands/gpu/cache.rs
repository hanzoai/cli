//! Read-through & transient-5xx fallback disk caching for `hanzo gpu list`.

use anyhow::Result;
use serde_json::Value;

use crate::commands::product::Seam;
use crate::config::Config;
use crate::dx_cache::{self, DxCache, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL};
use crate::iam::paths::DEFAULT_BRAND;

use super::{decode_gpus, fetch_gpus, inventory, queue, Gpu, GpuBackend};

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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_gpus_cached(
    seam: &Seam,
    cache: &DxCache,
    cache_key: Option<&str>,
    device: Option<&str>,
    backend: Option<GpuBackend>,
    idle: bool,
    min_memory_gb: Option<f64>,
    prefer_cached: bool,
) -> Result<GpuListResult> {
    if prefer_cached {
        if let Some(hit) = read_cached_gpus(cache, cache_key, device) {
            return Ok(hit);
        }
    }
    match fetch_gpus(seam, device, backend, idle, min_memory_gb).await {
        Ok((raw, gpus)) => {
            if let Some(key) = cache_key.filter(|_| !inventory::incomplete(&raw)) {
                let _ = cache.put(key, &raw, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL);
            }
            Ok(GpuListResult {
                raw,
                gpus,
                cached_age_secs: None,
                fallback_reason: None,
            })
        }
        Err(err) if dx_cache::is_transient_error(&err) => {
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
    use serde_json::json;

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
