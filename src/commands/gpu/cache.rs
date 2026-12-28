//! Read-through & transient-5xx fallback disk caching for `hanzo gpu list`.

use anyhow::Result;
use serde_json::Value;

use crate::config::Config;
use crate::dx_cache::{self, DxCache, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL};
use crate::iam::paths::DEFAULT_BRAND;

use super::{decode_gpus, Gpu};

pub(crate) struct GpuListResult {
    pub raw: Value,
    pub gpus: Vec<Gpu>,
    pub cached_age_secs: Option<u64>,
    pub fallback_reason: Option<String>,
}

pub(crate) fn gpu_list_cache_key(cfg: &Config, query: &[String]) -> String {
    let org = cfg
        .org
        .clone()
        .or_else(|| crate::iam::store::acting(cfg, DEFAULT_BRAND).map(|id| id.owner))
        .unwrap_or_else(|| "default".to_string());
    let net = crate::commands::network::active(cfg).name;
    DxCache::scope_key("gpu_list", &format!("{net}:{org}"), &query.join("&"))
}

pub(crate) fn read_cached_gpus(cache: &DxCache, cache_key: &str) -> Option<GpuListResult> {
    let (raw, age_secs) = cache.get::<Value>(cache_key).into_any()?;
    let gpus = decode_gpus(&raw).ok()?;
    Some(GpuListResult {
        raw,
        gpus,
        cached_age_secs: Some(age_secs),
        fallback_reason: None,
    })
}

pub(super) fn resolve_inventory(
    cache: &DxCache,
    cache_key: &str,
    prefer_cached: bool,
    as_json: bool,
    live: Result<(Value, Vec<Gpu>)>,
) -> Result<GpuListResult> {
    // Raw JSON carries no freshness metadata. Only an explicit --cached may
    // substitute a disk snapshot for a failed request in machine-readable output.
    let allow_fallback = prefer_cached || !as_json;
    match live {
        Ok((raw, gpus)) => {
            let _ = cache.put(cache_key, &raw, DEFAULT_FRESH_TTL, DEFAULT_STALE_TTL);
            Ok(GpuListResult {
                raw,
                gpus,
                cached_age_secs: None,
                fallback_reason: None,
            })
        }
        Err(err) if allow_fallback && dx_cache::is_transient_error(&err) => {
            if let Some(mut hit) = read_cached_gpus(cache, cache_key) {
                hit.fallback_reason = Some(dx_cache::transient_status_label(&err));
                return Ok(hit);
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}
