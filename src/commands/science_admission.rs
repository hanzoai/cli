//! Resource limits for the single Tasks execution of a scored Science arm.
use super::{pages, GpuQueueDispatchOptions, Method, Seam};
use crate::runtime::{self, target::WorkerNode};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvalLease {
    pub id: String,
    pub peak_gib: u64,
}

const MAX_UTIL_PCT: u64 = 5;
const LIVE_WINDOW_SECS: i64 = 90;

// This joins two authorized reads. The observation never grants access.
fn fingerprint(id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(id.as_bytes()))
}

fn fresh(worker: &Value, now: chrono::DateTime<chrono::Utc>) -> bool {
    worker["lastHeartbeat"]
        .as_str()
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
        .is_some_and(|then| {
            let age = now.signed_duration_since(then);
            age >= chrono::TimeDelta::zero() && age <= chrono::TimeDelta::seconds(LIVE_WINDOW_SECS)
        })
}

// Match the linked registry identities hanzod accepts for a private GPU lane.
// A hostname, an indexed GPU identifier and the shared lane are not device IDs.
fn device_id(s: &str) -> bool {
    s.strip_prefix("dev_")
        .or_else(|| s.strip_prefix("src_"))
        .is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

impl EvalLease {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=u64::MAX >> 30).contains(&self.peak_gib),
            "expected a whole positive measured peak in GiB that fits the worker byte counter"
        );
        ensure!(
            self.id.strip_prefix("eval-").is_some_and(|id| {
                id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }),
            "invalid scoped evaluation activity"
        );
        Ok(())
    }

    pub(super) fn bind(&self, input: &mut Map<String, Value>, device: &str) -> Result<()> {
        self.validate()?;
        ensure!(device_id(device), "evaluation needs a linked device");
        // The capability filter reads min_memory_gb. The actual worker
        // reservation reads memory_gb. Both parse integer JSON numbers.
        input.insert("placement_device".into(), json!(device));
        input.insert("min_memory_gb".into(), json!(self.peak_gib));
        input.insert("memory_gb".into(), json!(self.peak_gib));
        input.insert("exclusive_gpu".into(), json!(true));
        input.insert("max_gpu_util_pct".into(), json!(MAX_UTIL_PCT));
        Ok(())
    }

    fn agrees(&self, input: &Value) -> bool {
        let Some(device) = input["target_machine"].as_str() else {
            return false;
        };
        let mut requested = Map::new();
        self.bind(&mut requested, device).is_ok()
            && requested
                .iter()
                .all(|(key, value)| input.get(key) == Some(value))
    }
}

// Check immutable placement again for the first read, replay and final SSE readback.
pub(super) fn verify(row: &Value, opts: &GpuQueueDispatchOptions, digest: &str) -> Result<()> {
    let lease = opts
        .eval_slot
        .as_ref()
        .context("missing evaluation lease")?;
    let input = &row["input"];
    let target = opts.target_model.as_deref();
    let device = input["target_machine"].as_str();
    let (job, run) = pages::execution(row)?;
    if job != lease.id
        || run != job
        || !lease.agrees(input)
        || target.is_none()
        || input["target_model"].as_str() != target
        || row["taskQueue"] != super::resolve_task_queue(device)
        || opts.target.as_deref().is_some_and(|t| Some(t) != device)
        || input["command"].as_str() != Some(opts.command.as_str())
        || input["_dedup_key"].as_str() != Some(digest)
        || input["when_idle_only"] != true
        || input["allow_when_busy"] != false
        || input["max_compute_seconds"].as_u64() != opts.max_compute_seconds
        || pages::job_kind(row) != Some(super::DEFAULT_ACTIVITY_TYPE)
        || row["maximumAttempts"] != 1
        || row["attempt"] != 1
    {
        bail!("the recorded Science arm has a different or incomplete lease. Reconcile it before retrying");
    }
    super::investigator::check_subject(row, target)
}

// Inventory reports device capacity as a unit-bearing string. Do not round
// up as the display registry does, or use host RAM for missing GPU data.
fn accelerator_gib(raw: &str) -> Option<u64> {
    let mut fields = raw.split_ascii_whitespace();
    let amount = fields.next()?;
    if !amount.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let scale = match fields.next()? {
        "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "kB" | "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => return None,
    };
    let whole = amount.parse::<u64>().ok()?.checked_mul(scale)? >> 30;
    (fields.next().is_none() && whole > 0).then_some(whole)
}

fn worker_capacity(gpus: &Value) -> Option<u64> {
    let [gpu] = gpus.as_array()?.as_slice() else {
        return None;
    };
    accelerator_gib(gpu["memoryTotal"].as_str()?)
}

// Join worker capabilities to a single authorized live registry entry.
// The worker rechecks load, ownership and reservation at the instant of claim.
fn eligible(worker: &Value, lease: &EvalLease) -> bool {
    let has = |cap: &str| {
        worker["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|v| v == cap))
    };
    worker["status"] == "online"
        && fresh(worker, chrono::Utc::now())
        && worker["gpuBusyKnown"] == true
        && worker["gpuBusy"] == false
        && worker["researchBenchIdle"] == true
        && worker["gpuUtil"]
            .as_f64()
            .is_some_and(|pct| (0.0..=MAX_UTIL_PCT as f64).contains(&pct))
        && worker["busyKnown"] == true
        && worker["busy"] == false
        && worker["memory"]
            .as_u64()
            .is_some_and(|n| n >> 30 >= lease.peak_gib)
        && worker_capacity(&worker["gpus"]).is_some_and(|n| n >= lease.peak_gib)
        && has(super::DEFAULT_ACTIVITY_TYPE)
}

fn select(
    devices: &[WorkerNode],
    workers: &[Value],
    requested: Option<&str>,
    lease: &EvalLease,
) -> Result<String> {
    lease.validate()?;
    let mut choices = Vec::new();
    for d in devices.iter().filter(|d| {
        d.online && d.authorized && !d.busy && d.gpu_count == 1 && d.vram_gib >= lease.peak_gib
    }) {
        let Some(id) = d.internal_id.as_deref().filter(|id| device_id(id)) else {
            continue;
        };
        if requested.is_some_and(|t| t != id)
            || devices
                .iter()
                .filter(|v| {
                    v.online
                        && (v.internal_id.as_deref() == Some(id)
                            || v.name.eq_ignore_ascii_case(&d.name))
                })
                .count()
                != 1
        {
            continue;
        }
        let expected = fingerprint(id);
        let mut matches = workers.iter().filter(|v| {
            v["status"] == "online" && v["researchDeviceSha256"].as_str() == Some(expected.as_str())
        });
        if let Some(worker) = matches.next() {
            if matches.next().is_none() && eligible(worker, lease) {
                choices.push((d.load_pct, id));
            }
        }
    }
    choices.sort_unstable();
    choices.first().map(|(_, id)| (*id).to_owned()).context(
        "no unique linked worker has current idle GPU measurements and enough reserved capacity",
    )
}

pub(super) async fn select_device(seam: &Seam, opts: &GpuQueueDispatchOptions) -> Result<String> {
    let lease = opts.eval_slot.as_ref().context("missing eval lease")?;
    let devices = runtime::fetch_fleet_workers(seam).await?;
    let fleet = seam
        .send_json(
            Method::GET,
            "/v1/compute/fleet/workers",
            &[],
            None,
            "check gate worker capabilities",
        )
        .await?;
    let workers = fleet["workers"]
        .as_array()
        .context("fleet did not return worker capabilities")?;
    select(&devices, workers, opts.target.as_deref(), lease)
}

// Reconcile the exact slot before consulting live capacity. A completed,
// failed or cancelled arm remains readable even if its worker is offline.
pub(super) async fn dispatch(
    seam: &Seam,
    opts: &GpuQueueDispatchOptions,
    lease: &EvalLease,
) -> Result<Value> {
    let ns = super::DEFAULT_JOBS_NAMESPACE;
    let kind = super::DEFAULT_ACTIVITY_TYPE;
    if let Some(mut prior) = super::probe_activity_if_exists(seam, ns, &lease.id, &lease.id).await?
    {
        let digest =
            super::compute_dedup_key(ns, ns, kind, &Map::new(), opts.idempotency_key.as_deref());
        verify(&prior, opts, &digest)?;
        prior["deduplicated"] = json!(true);
        super::annotate_budget(
            &mut prior,
            super::Budget::new(
                kind,
                opts.max_compute_seconds,
                opts.wait,
                opts.wait_timeout_seconds,
            ),
        );
        let queue = prior["taskQueue"]
            .as_str()
            .context("missing evaluation queue")?;
        runtime::jobs::record_activity(&prior, ns, pages::queue_target(queue), kind)?;
        return Ok(prior);
    }
    let device = select_device(seam, opts).await?;
    super::dispatch_single_gpu_activity(seam, opts, ns, kind, &device, "online").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerator_capacity_floors_bytes_and_preserves_units() {
        assert_eq!(accelerator_gib("122880 MiB"), Some(120));
        assert_eq!(accelerator_gib("122879 MiB"), Some(119));
        assert_eq!(accelerator_gib("128 GB"), Some(119));
        assert_eq!(accelerator_gib("128 GiB"), Some(128));
        assert_eq!(accelerator_gib("1073741824 B"), Some(1));
        for value in [
            "",
            "0 B",
            "1 GB",
            "128",
            "128 GiB GiB",
            "1.2 TiB",
            "N/A",
            "18446744073709551615 MiB",
        ] {
            assert_eq!(accelerator_gib(value), None);
        }
    }

    #[test]
    fn no_authority_from_host_memory_or_an_absent_device() {
        for gpus in [
            Value::Null,
            json!([]),
            json!([{}]),
            json!([{"unified":true}]),
            json!([{}, {}]),
            json!([{"memoryTotal":0}]),
        ] {
            assert_eq!(worker_capacity(&gpus), None);
        }
    }

    #[test]
    fn no_lease_for_an_unbounded_byte_count_or_unlinked_target() {
        // Use the digest of the actual client source as a parser test input.
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(include_bytes!("science_admission.rs"))
        );
        let mut lease = EvalLease {
            id: format!("eval-{digest}"),
            peak_gib: 0,
        };
        assert!(lease.validate().is_err());
        lease.peak_gib = (u64::MAX >> 30) + 1;
        assert!(lease.validate().is_err());
        lease.peak_gib = 1;
        for target in ["", "gpu", "any", "queue:any", "dev_", "gpu-jobs"] {
            assert!(lease.bind(&mut Map::new(), target).is_err());
        }
        assert!(select(&[], &[], None, &lease).is_err());
        assert!(!eligible(&Value::Null, &lease));
        assert!(!lease.agrees(&Value::Null));
    }

    #[test]
    fn require_explicit_fresh_time_at_selection() {
        let now = chrono::Utc::now();
        for (dt, valid) in [(0, true), (-90, true), (-91, false), (1, false)] {
            let at = now + chrono::TimeDelta::seconds(dt);
            assert_eq!(fresh(&json!({"lastHeartbeat":at.to_rfc3339()}), now), valid);
        }
        assert!(!fresh(&Value::Null, now));
        assert_ne!(fingerprint("dev_"), fingerprint("src_"));
    }

    #[test]
    fn memory_fields_survive_json_round_trip_as_worker_integers() {
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(include_bytes!("science_admission.rs"))
        );
        let device = format!("dev_{}", &digest[..32]);
        let mut lease = EvalLease {
            id: format!("eval-{digest}"),
            peak_gib: 1,
        };
        for peak in [1, 122, u64::MAX >> 30] {
            lease.peak_gib = peak;
            let mut input = Map::new();
            input.insert("target_machine".into(), json!(device));
            lease.bind(&mut input, &device).unwrap();
            let bytes = serde_json::to_vec(&input).unwrap();
            let wire: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(lease.agrees(&wire));
            for key in ["min_memory_gb", "memory_gb"] {
                assert_eq!(wire[key].as_u64(), Some(peak));
                let mut decimal = wire.clone();
                decimal[key] = json!(peak as f64);
                assert!(!lease.agrees(&decimal));
            }
            for key in input.keys() {
                let mut missing = wire.clone();
                missing.as_object_mut().unwrap().remove(key);
                assert!(!lease.agrees(&missing));
            }
        }
    }
}
