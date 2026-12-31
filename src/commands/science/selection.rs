//! Cloud owns placement. Resolve pins against the linked device registry and
//! keep each job on one queue. Only a worker can accept a lease.

use super::{extract_rows, machine_memory_gb, shared_target, GpuQueueDispatchOptions, Seam};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::HashMap;

pub(super) async fn registry(seam: &Seam) -> Result<Value> {
    seam.send_json(
        super::Method::GET,
        super::MACHINES_PATH,
        &[],
        None,
        "resolve linked GPU targets",
    )
    .await
}

pub(super) fn device_id(id: &str) -> bool {
    id.strip_prefix("dev_")
        .or_else(|| id.strip_prefix("src_"))
        .is_some_and(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

fn linked_id(row: &Value) -> Option<&str> {
    row["id"].as_str().filter(|id| device_id(id))
}

fn resolve<'a>(rows: &[&'a Value], name: &str) -> Result<&'a Value> {
    let name = name.strip_prefix("gpu:").unwrap_or(name);
    ensure!(
        !shared_target(name),
        "a shared target cannot be combined with device pins"
    );
    let literal = device_id(&name.to_ascii_lowercase());
    let mut matches = rows.iter().copied().filter(|row| {
        if literal {
            return linked_id(row) == Some(name);
        }
        ["id", "hostname", "name"].iter().any(|key| {
            row[*key].as_str().is_some_and(|value| {
                value.eq_ignore_ascii_case(name)
                    || value
                        .strip_suffix("-hanzod")
                        .is_some_and(|v| v.eq_ignore_ascii_case(name))
            })
        })
    });
    let row = matches
        .next()
        .context("GPU target is not a visible linked device")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous GPU target. Use its linked device ID"
    );
    linked_id(row).context("GPU target lacks a registered device ID")?;
    Ok(row)
}

pub(super) struct Target {
    pub(super) id: String,
    pub(super) status: &'static str,
    pub(super) prior_names: Vec<String>,
}

// Old clients used the operator's spelling in both gpu:<name> and
// input.target_machine. These names can block a duplicate, never select work.
fn target(row: &Value, requested: Option<&str>, status: &'static str) -> Result<Target> {
    let id = linked_id(row).context("missing linked device ID")?;
    let mut prior_names = Vec::<String>::new();
    let supplied = requested.map(|s| s.strip_prefix("gpu:").unwrap_or(s));
    for name in [
        supplied,
        row["hostname"].as_str(),
        row["name"].as_str(),
        Some(id),
    ]
    .into_iter()
    .flatten()
    {
        for prior in [Some(name), name.strip_suffix("-hanzod")]
            .into_iter()
            .flatten()
        {
            if prior != id && !shared_target(prior) && !prior_names.iter().any(|v| v == prior) {
                prior_names.push(prior.to_owned());
            }
        }
    }
    Ok(Target {
        id: id.to_owned(),
        status,
        prior_names,
    })
}

// Resolve the entire selection before sending any work. Agent display names
// cannot turn an unknown device into a new queue or an unpinned job.
pub(super) fn targets(
    devices: &Value,
    requested: &[String],
    opts: &GpuQueueDispatchOptions,
) -> Result<Vec<Target>> {
    let rows = extract_rows(devices, &["devices", "machines", "workers", "data"]);
    let expand = requested.is_empty() || (requested.len() == 1 && shared_target(&requested[0]));
    let mut targets = Vec::new();
    if expand {
        ensure!(
            opts.fanout && opts.idempotency_key.is_none(),
            "keyed fanout requires a fixed --target list so retries select the same jobs"
        );
        let mut machines = super::normalize_machines(
            Some(devices),
            None,
            !opts.allow_when_busy,
            false,
            None,
            opts.backend.as_deref(),
            None,
        );
        retain_reported(&mut machines, Some(devices), opts.max_gpu_util_pct);
        if let Some(min_gb) = super::utilization::min_capacity(opts)? {
            machines.retain(|m| machine_memory_gb(m) >= min_gb);
        }
        rank(&mut machines, opts.max_gpu_util_pct.is_some());
        for machine in &machines {
            let id = linked_id(machine).context("eligible worker has no device ID")?;
            let mut matches = rows
                .iter()
                .copied()
                .filter(|row| linked_id(row) == Some(id));
            let row = matches
                .next()
                .context("missing registry entry for eligible worker")?;
            ensure!(
                matches.next().is_none(),
                "ambiguous registry entry for eligible worker"
            );
            targets.push(target(row, None, "online")?);
        }
        ensure!(!targets.is_empty(), "no eligible workers for fanout");
    } else {
        for name in requested {
            let row = resolve(&rows, name)?;
            let state = row["status"]
                .as_str()
                .or_else(|| row["state"].as_str())
                .unwrap_or("");
            let label =
                if super::ONLINE_MACHINE_STATES.contains(&state.to_ascii_lowercase().as_str()) {
                    "online"
                } else {
                    "queued_until_online"
                };
            let selected = target(row, Some(name), label)?;
            ensure!(
                !targets.iter().any(|known| known.id == selected.id),
                "duplicate GPU target"
            );
            targets.push(selected);
        }
    }
    Ok(targets)
}

fn shared_filter(target: &str) -> bool {
    !target.is_empty() && !target.eq_ignore_ascii_case("any") && shared_target(target)
}

/// The GPU command and Science use the same IAM-filtered queue snapshot.
/// Match the target device separately from the last reported worker.
pub(super) async fn queue_listing(
    seam: &super::Seam,
    args: &super::JobsListArgs,
    cap: usize,
) -> anyhow::Result<Value> {
    let target = args.target.as_deref().map(str::trim).unwrap_or("");
    let filter = if shared_target(target) {
        None
    } else {
        let devices = registry(seam).await?;
        let rows = extract_rows(&devices, &["devices", "machines", "workers", "data"]);
        Some(
            linked_id(resolve(&rows, target)?)
                .context("missing linked device ID")?
                .to_owned(),
        )
    };
    // Only Cloud can distinguish a shared queue from an unknown historical
    // target. Both have empty device fields in a listing without a filter.
    let lane = shared_filter(target).then_some("shared");
    let (_, jobs) = crate::commands::gpu::fetch_queue(seam, lane, None, None).await?;
    queue_rows(jobs, args, cap, filter.as_deref())
}

fn queue_rows(
    jobs: Vec<crate::commands::gpu::GpuJob>,
    args: &super::JobsListArgs,
    cap: usize,
    filter: Option<&str>,
) -> Result<Value> {
    use crate::commands::gpu::{classify, State};
    use crate::runtime::jobs::{workflow_namespace, workflow_read_namespaces};
    let target = args.target.as_deref().map(str::trim).unwrap_or("");
    let mut results = Vec::new();
    let mut truncated = false;
    for job in jobs {
        if !workflow_read_namespaces(&args.namespace).any(|source| job.namespace == source) {
            continue;
        }
        if let Some(id) = filter {
            if job.gpu != id && job.device != id {
                continue;
            }
        } else if shared_filter(target)
            && (!job.gpu.is_empty() || !job.device.is_empty() || !job.worker.is_empty())
        {
            continue;
        }
        let state = classify(&job.status.trim().to_ascii_lowercase());
        if args.active {
            match state {
                State::Terminal => continue,
                State::Unknown => anyhow::bail!("cannot determine whether a GPU job is active"),
                _ => {}
            }
        }
        if results.len() == cap {
            truncated = true;
            break;
        }
        results.push(job);
    }
    Ok(serde_json::json!({
        "namespace": workflow_namespace(&args.namespace),
        "scope": if args.active { "active" } else { "active_and_recent" },
        "count": results.len(), "data": results, "truncated": truncated
    }))
}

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
    fn only_explicit_shared_targets_request_unclaimed_work() {
        use crate::commands::gpu::GpuJob;
        use crate::commands::science::JobsListArgs;
        for target in ["shared", "gpu", "gpu-jobs", "", "any", "ANY"] {
            let shared = matches!(target, "shared" | "gpu" | "gpu-jobs");
            assert_eq!(shared_filter(target), shared);
            let args = JobsListArgs {
                namespace: "gpu".into(),
                target: Some(target.into()),
                ..Default::default()
            };
            let jobs = ["", "assigned"]
                .into_iter()
                .map(|worker| GpuJob {
                    namespace: "gpu".into(),
                    worker: worker.into(),
                    ..Default::default()
                })
                .collect();
            let value = queue_rows(jobs, &args, 10, None).unwrap();
            assert_eq!(value["count"], if shared { 1 } else { 2 });
        }
    }

    #[test]
    fn queue_listing_preserves_explicit_history_and_read_scope() {
        use crate::commands::gpu::GpuJob;
        use crate::commands::science::JobsListArgs;
        for (requested, origin, expected) in [
            ("runs", "gpu", vec!["gpu", "gpu-jobs"]),
            ("gpu", "gpu", vec!["gpu"]),
            (" gpu-jobs ", "gpu-jobs", vec!["gpu-jobs"]),
        ] {
            let args = JobsListArgs {
                namespace: requested.into(),
                ..Default::default()
            };
            let jobs = ["gpu", "gpu-jobs"]
                .into_iter()
                .map(|ns| GpuJob {
                    namespace: ns.into(),
                    ..Default::default()
                })
                .collect();
            let result = queue_rows(jobs, &args, 10, None).unwrap();
            assert_eq!(result["namespace"], origin);
            assert_eq!(result["count"], expected.len());
            for (i, ns) in expected.iter().enumerate() {
                assert_eq!(result["data"][i]["namespace"], *ns);
            }
            let empty = queue_rows(Vec::new(), &args, 10, None).unwrap();
            assert_eq!(empty["namespace"], origin);
            assert_eq!(empty["count"], 0);
        }
    }

    #[test]
    fn pins_require_a_unique_registered_identity_before_dispatch() {
        let first = json!({"id":"dev_11111111111111111111111111111111","hostname":"worker-hanzod","status":"online"});
        let second = json!({"id":"dev_22222222222222222222222222222222","hostname":"worker"});
        let devices = json!({"devices":[first]});
        let opts = GpuQueueDispatchOptions::default();
        let names = ["worker".into()];
        let resolved = targets(&devices, &names, &opts).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, first["id"].as_str().unwrap());
        assert_eq!(resolved[0].status, "online");
        assert_eq!(resolved[0].prior_names, ["worker", "worker-hanzod"]);
        assert!(targets(&devices, &["worker".into(), resolved[0].id.clone()], &opts).is_err());
        assert!(targets(&devices, &["worker".into(), "any".into()], &opts).is_err());
        assert!(targets(&json!({"devices":[first, second]}), &names, &opts).is_err());
        assert!(targets(&json!({"devices":[{"hostname":"worker"}]}), &names, &opts).is_err());
        assert!(targets(&json!({"devices":[]}), &names, &opts).is_err());
    }

    #[test]
    fn a_display_name_cannot_impersonate_a_linked_device() {
        let opts = GpuQueueDispatchOptions::default();
        let name = "dev_1234567890abcdef1234567890abcdef";
        for id in ["worker", "dev_one", "DEV_1234567890abcdef1234567890abcdef"] {
            let devices = json!({"devices":[{"id":id, "hostname":"worker"}]});
            assert!(targets(&devices, &["worker".into()], &opts).is_err());
        }
        let devices = json!({"devices":[{
            "id":"src_33333333333333333333333333333333", "hostname":name
        }]});
        assert!(targets(&devices, &[name.into()], &opts).is_err());
        assert!(targets(&devices, &[name.to_uppercase()], &opts).is_err());
        assert!(targets(
            &devices,
            &["src_33333333333333333333333333333333".into()],
            &opts
        )
        .is_ok());
    }

    #[test]
    fn legacy_spellings_never_become_dispatch_targets() {
        let devices = json!({"devices":[
            {"id":"dev_11111111111111111111111111111111", "name":"station", "hostname":"worker-hanzod"},
            {"id":"src_22222222222222222222222222222222", "name":"other", "hostname":"station"}
        ]});
        let opts = GpuQueueDispatchOptions::default();
        let selected = targets(&devices, &["gpu:WoRkEr".into()], &opts).unwrap();
        assert_eq!(selected[0].id, "dev_11111111111111111111111111111111");
        assert_eq!(
            selected[0].prior_names,
            ["WoRkEr", "worker-hanzod", "worker", "station"]
        );
        assert!(targets(&devices, &["station".into()], &opts).is_err());
        let exact = targets(
            &devices,
            &["dev_11111111111111111111111111111111".into()],
            &opts,
        )
        .unwrap();
        assert_eq!(exact[0].prior_names, ["worker-hanzod", "worker", "station"]);
    }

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
