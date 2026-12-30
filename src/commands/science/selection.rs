//! A machine snapshot is a hint for automatic placement. Only a worker can
//! admit the lease after checking current load and acquiring the reservation.

use super::{extract_rows, machine_memory_gb};
use serde_json::Value;
use std::collections::HashMap;

fn within_limit(gpus: Option<&Value>, limit: f64) -> bool {
    // The queue selects a host, not a GPU ordinal. A single missing or
    // over-limit reading leaves that host unsuitable for an idle preference.
    (0.0..=100.0).contains(&limit)
        && gpus.and_then(Value::as_array).is_some_and(|rows| {
            !rows.is_empty()
                && rows.iter().all(|gpu| {
                    gpu.get("utilization_pct")
                        .and_then(Value::as_f64)
                        .is_some_and(|pct| (0.0..=limit).contains(&pct))
                })
        })
}

pub(super) fn retain_reported(machines: &mut Vec<Value>, fleet: Option<&Value>, cap: Option<f64>) {
    let Some(cap) = cap else { return };
    // Check the original linked device, before agent targets are joined by
    // display aliases. Their optional metrics.gpuUtil is a host fraction.
    let mut linked = HashMap::new();
    for device in fleet
        .into_iter()
        .flat_map(|raw| extract_rows(raw, &["devices", "machines", "workers", "data"]))
    {
        let Some(id) = device
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        linked
            .entry(id.to_ascii_lowercase())
            .and_modify(|reported| *reported = false)
            .or_insert_with(|| within_limit(device.get("gpus"), cap));
    }
    // Empty preserves the existing shared queue for a future lease.
    machines.retain(|row| {
        row.get("busy").and_then(Value::as_bool) != Some(true)
            && row
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| linked.get(&id.to_ascii_lowercase()) == Some(&true))
    });
}

pub(super) fn rank(machines: &mut [Value], capped: bool) {
    fn machine_sort_key(m: &Value, capped: bool) -> (u8, bool, u64, u64, &str) {
        // Keep uncapped scheduling unchanged. Only with a ceiling do we
        // distinguish an explicit not-busy report from unknown host load.
        let preference = match m.get("busy").and_then(Value::as_bool) {
            Some(true) => 0,
            None if capped => 1,
            _ => 2,
        };
        let has_gpu = m
            .get("gpus")
            .and_then(Value::as_array)
            .is_some_and(|g| !g.is_empty());
        let mem_centi = (machine_memory_gb(m) * 100.0).round() as u64;
        let cpus = m.get("cpus").and_then(Value::as_u64).unwrap_or(0);
        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
        (preference, has_gpu, mem_centi, cpus, id)
    }
    machines.sort_by(|a, b| machine_sort_key(b, capped).cmp(&machine_sort_key(a, capped)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::science::{extract_busy, normalize_machines};
    use serde_json::json;

    #[test]
    fn online_and_zero_sessions_are_not_idle_observations() {
        for raw in [
            json!({"state":"online"}),
            json!({"status":"online","running":0}),
            json!({"busy":null}),
            json!({"busy":"false"}),
            json!({"busy":false,"busyKnown":false}),
            json!({"busy":false,"busy_known":false}),
        ] {
            assert_eq!(extract_busy(raw.as_object().unwrap()).0, None);
        }
        for flag in [true, false] {
            let raw = json!({"busy":flag});
            assert_eq!(extract_busy(raw.as_object().unwrap()).0, Some(flag));
        }
        let running = json!({"running":1});
        assert_eq!(extract_busy(running.as_object().unwrap()).0, Some(true));
    }

    #[test]
    fn percent_requires_every_reading_and_allows_an_actual_zero() {
        assert!(!within_limit(None, 100.0));
        for bad in [
            json!([]),
            json!([{}]),
            json!([{"utilization_pct":null}]),
            json!([{"utilization_pct":"0"}]),
            json!([{"utilization_pct":-1}]),
            json!([{"utilization_pct":101}]),
            json!([{"utilization_pct":0},{}]),
        ] {
            assert!(!within_limit(Some(&bad), 100.0));
        }
        let zero = json!([{"utilization_pct":0}]);
        assert!(within_limit(Some(&zero), 0.0));
        let readings = json!([{"utilization_pct":0},{"utilization_pct":38.5}]);
        assert!(within_limit(Some(&readings), 38.5));
        assert!(!within_limit(Some(&readings), 38.49));
    }

    #[test]
    fn known_load_breaks_ties_only_under_an_explicit_ceiling() {
        let mut rows = [
            json!({"busy":null,"cpus":2}),
            json!({"busy":false,"cpus":1}),
        ];
        rank(&mut rows, true);
        assert_eq!(rows[0]["busy"], false);
        rank(&mut rows, false);
        assert!(rows[0]["busy"].is_null());
    }

    #[test]
    fn duplicate_or_above_limit_does_not_pick_a_host() {
        let first = json!({"id":"device","state":"online","gpus":[{"utilization_pct":0}]});
        let second = json!({"id":"device","state":"online","gpus":[{"utilization_pct":100}]});
        for devices in [
            vec![second.clone()],
            vec![first.clone(), second.clone()],
            vec![second, first],
        ] {
            let fleet = json!({"devices":devices});
            let mut rows = normalize_machines(Some(&fleet), None, true, false, None, None, None);
            assert_eq!(rows.len(), 1);
            retain_reported(&mut rows, Some(&fleet), Some(0.0));
            assert!(rows.is_empty());
        }
    }

    #[test]
    fn agent_alias_cannot_supply_missing_device_usage() {
        let fleet = json!({"devices":[{"id":"device","name":"host","state":"online"}]});
        let targets = json!({"targets":[{"label":"host","status":"online","running":0,
            "metrics":{"gpuUtil":0.0},"spec":{"gpus":[{"utilization_pct":0}]}}]});
        let mut rows =
            normalize_machines(Some(&fleet), Some(&targets), true, false, None, None, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("busy"), Some(&Value::Null));
        let original = rows.clone();
        retain_reported(&mut rows, Some(&fleet), None);
        assert_eq!(rows, original);
        retain_reported(&mut rows, Some(&fleet), Some(100.));
        assert!(rows.is_empty());
        let mut rows = normalize_machines(None, Some(&targets), true, false, None, None, None);
        assert_eq!(rows.len(), 1);
        retain_reported(&mut rows, None, Some(100.));
        assert!(rows.is_empty());
    }
}
