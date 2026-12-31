//! Explicit admission limits for managed command activities. A stored declaration
//! does not establish that a worker observed or enforced it.
use super::{DispatchJobArgs, ExecTarget, GpuQueueDispatchOptions, DEFAULT_ACTIVITY_TYPE};
use anyhow::{ensure, Context, Result};
use serde_json::{Map, Value};

const INVALID: &str = "--max-gpu-util-pct must be a finite percentage from 0 to 100";

pub(super) fn parse(raw: &str) -> Result<f64, &'static str> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|n| (0.0..=100.0).contains(n))
        .ok_or(INVALID)
}

// The worker converts whole GiB to bytes before acquiring the lease.
const MAX_GIB: u64 = u64::MAX >> 30;

pub(crate) fn capacity(gb: f64) -> Result<u64> {
    ensure!(
        gb > 0.0 && gb <= MAX_GIB as f64,
        "invalid minimum GPU host capacity"
    );
    Ok(gb.ceil() as u64)
}

// A host must accommodate the job. The host floor never stands in for its peak.
pub(super) fn min_capacity(opts: &GpuQueueDispatchOptions) -> Result<Option<f64>> {
    let Some(peak) = opts.peak_memory_gb else {
        return Ok(opts.min_memory_gb);
    };
    let floor = opts.min_memory_gb.map(capacity).transpose()?.unwrap_or(0);
    Ok(Some(peak.max(floor) as f64))
}

fn check(
    limit: Option<f64>,
    peak: Option<u64>,
    busy: bool,
    backend: Option<&str>,
    kind: Option<&str>,
) -> Result<()> {
    if let Some(limit) = limit {
        ensure!((0.0..=100.0).contains(&limit), INVALID);
        ensure!(!busy, "--max-gpu-util-pct conflicts with --allow-when-busy");
    }
    ensure!(
        matches!(peak, Some(1..=MAX_GIB)),
        "declare the job's full peak with --peak-memory-gb in whole GiB"
    );
    ensure!(
        !backend.is_some_and(|s| s.trim().eq_ignore_ascii_case("cpu")),
        "GPU admission options require a single GPU"
    );
    let kind = kind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ACTIVITY_TYPE);
    ensure!(
        matches!(
            kind,
            "hanzod.run" | "research.bench" | "research.tick" | "fn.run"
        ),
        "GPU admission options require a worker command activity"
    );
    Ok(())
}

pub(super) fn check_args(args: &DispatchJobArgs) -> Result<()> {
    ensure!(
        matches!(args.exec.gpu, None | Some(1)),
        "managed commands support one GPU per worker"
    );
    if args.max_gpu_util_pct.is_none() && args.peak_memory_gb.is_none() {
        return Ok(());
    }
    ensure!(
        args.kind.is_none() && args.repo.is_none() && args.git_ref.is_none(),
        "GPU admission options are unavailable for repository dispatch"
    );
    ensure!(
        args.exec.budget.is_none() && args.budget_micro_usd.is_none(),
        "GPU queue dispatch cannot enforce a monetary budget"
    );
    ensure!(
        !matches!(args.exec.on, Some(ExecTarget::Local)),
        "GPU admission options require a managed worker"
    );
    check(
        args.max_gpu_util_pct,
        args.peak_memory_gb,
        args.allow_when_busy,
        args.backend.as_deref(),
        args.activity_type.as_deref(),
    )
}

pub(super) fn check_options(opts: &GpuQueueDispatchOptions) -> Result<()> {
    if opts.max_gpu_util_pct.is_none() && opts.peak_memory_gb.is_none() {
        return Ok(());
    }
    min_capacity(opts)?;
    check(
        opts.max_gpu_util_pct,
        opts.peak_memory_gb,
        opts.allow_when_busy,
        opts.backend.as_deref(),
        opts.activity_type.as_deref(),
    )
}

pub(super) fn declare(
    opts: &GpuQueueDispatchOptions,
    input: &mut Map<String, Value>,
) -> Result<()> {
    check_options(opts)?;
    input.insert("when_idle_only".into(), (!opts.allow_when_busy).into());
    input.insert("allow_when_busy".into(), opts.allow_when_busy.into());
    if let Some(peak) = opts.peak_memory_gb {
        input.insert("memory_gb".into(), peak.into());
        input.insert("gpu_count".into(), 1.into());
    }
    if let Some(floor) = min_capacity(opts)? {
        // The worker accepts only whole numbers. Keep old payloads unchanged.
        let value = if opts.peak_memory_gb.is_some() {
            Value::from(capacity(floor)?)
        } else {
            Value::from(floor)
        };
        input.insert("min_memory_gb".into(), value);
    }
    if let Some(limit) = opts.max_gpu_util_pct {
        let value = if limit.fract() == 0.0 {
            Value::from(limit as u8)
        } else {
            Value::from(limit)
        };
        input.insert("max_gpu_util_pct".into(), value);
    }
    Ok(())
}

// An explicit idempotency key identifies the original slot independently of its
// payload. Never attach a stricter declaration to an earlier, less restricted job.
pub(super) fn verify(opts: &GpuQueueDispatchOptions, input: Option<&Value>) -> Result<()> {
    check_options(opts)?;
    let Some(peak) = opts.peak_memory_gb else {
        return Ok(());
    };
    let input = input.context("GPU admission policy missing, reconcile the original activity")?;
    let managed = input["kind"] == "command";
    let timeout = opts.max_compute_seconds.or(managed.then_some(1800));
    let actual_backend = input
        .get("required_backend")
        .and_then(Value::as_str)
        .map(str::to_ascii_uppercase);
    let requested_backend = opts
        .backend
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_ascii_uppercase);
    let assigned = managed
        && requested_backend.is_none()
        && matches!(
            actual_backend.as_deref(),
            Some("CUDA" | "NVFP4" | "METAL" | "ROCM" | "VULKAN")
        );
    ensure!(
        input["memory_gb"].as_u64() == Some(peak)
            && input["min_memory_gb"].as_u64() == min_capacity(opts)?.map(|n| n as u64)
            && input["gpu_count"].as_u64() == Some(1)
            && input["when_idle_only"] == !opts.allow_when_busy
            && input["allow_when_busy"] == opts.allow_when_busy
            && input.get("cpu_only").is_none_or(|v| v == false)
            && input.get("max_gpu_util_pct").map(Value::as_f64) == opts.max_gpu_util_pct.map(Some)
            && input.get("max_compute_seconds").map(Value::as_u64) == timeout.map(Some)
            && (assigned || actual_backend == requested_backend),
        "GPU admission policy differs, reconcile the original activity"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::science::compute_dedup_key;
    use clap::Parser;
    use serde_json::json;

    #[derive(Parser)]
    struct Dispatch {
        #[command(flatten)]
        job: DispatchJobArgs,
    }

    fn options(extra: &[&str]) -> Result<GpuQueueDispatchOptions> {
        let args = ["dispatch", "--command", "cargo test", "--dry-run"]
            .into_iter()
            .chain(extra.iter().copied());
        let job = Dispatch::try_parse_from(args)?.job;
        job.into_gpu_queue_options()
    }

    #[test]
    fn roundtrips_percent_inclusive_of_zero_and_preserves_uncapped_requests() -> Result<()> {
        let mut original = Map::new();
        declare(&options(&[])?, &mut original)?;
        assert_eq!(
            Value::Object(original),
            json!({"when_idle_only":true,"allow_when_busy":false})
        );
        for (arg, pct) in [("0", 0.), ("0.25", 0.25), ("5", 5.), ("100", 100.)] {
            let opts = options(&[
                "--max-gpu-util-pct",
                arg,
                "--peak-memory-gb",
                "24",
                "--gpu",
                "1",
                "--type",
                "hanzod.run",
            ])?;
            assert!(opts.dry_run);
            assert_eq!(opts.max_gpu_util_pct, Some(pct));
            let mut input = Map::new();
            declare(&opts, &mut input)?;
            assert_eq!(input["max_gpu_util_pct"].as_f64(), Some(pct));
            verify(&opts, Some(&Value::Object(input)))?;
        }
        Ok(())
    }

    #[test]
    fn invalid_combinations_are_rejected_before_dispatch() {
        for raw in ["NaN", "inf", "-1", "100.01", "", "5%"] {
            assert!(options(&["--max-gpu-util-pct", raw, "--peak-memory-gb", "24"]).is_err());
        }
        for arg in [
            &["--allow-when-busy"][..],
            &["--gpu", "0"],
            &["--gpu", "2"],
            &["--backend", "cpu"],
            &["--type", "eval.run"],
            &["--kind", "bench"],
            &["--budget", "1"],
            &["--on", "local"],
        ] {
            let mut args = vec!["--max-gpu-util-pct", "5", "--peak-memory-gb", "24"];
            args.extend(arg);
            assert!(options(&args).is_err(), "{arg:?}");
        }
        let mut direct = DispatchJobArgs {
            max_gpu_util_pct: Some(5.),
            ..Default::default()
        };
        direct.exec.gpu = Some(0);
        assert!(check_args(&direct).is_err());
        let mut opts = GpuQueueDispatchOptions {
            max_gpu_util_pct: Some(f64::NAN),
            peak_memory_gb: Some(24),
            ..Default::default()
        };
        assert!(check_options(&opts).is_err());
        opts.max_gpu_util_pct = Some(5.);
        opts.allow_when_busy = true;
        assert!(check_options(&opts).is_err());
    }

    #[test]
    fn a_reused_slot_must_have_the_same_idle_policy() -> Result<()> {
        let mut ordinary = Map::new();
        let mut capped = Map::new();
        declare(&options(&[])?, &mut ordinary)?;
        let opts = options(&["--max-gpu-util-pct", "5", "--peak-memory-gb", "24"])?;
        declare(&opts, &mut capped)?;
        let digest = |input, key| compute_dedup_key("gpu-jobs", "runs", "hanzod.run", input, key);
        assert_ne!(digest(&ordinary, None), digest(&capped, None));
        assert_eq!(
            digest(&ordinary, Some("same")),
            digest(&capped, Some("same"))
        );
        assert!(verify(&opts, None).is_err());
        assert!(verify(&opts, Some(&Value::Object(ordinary))).is_err());
        let mut original = Value::Object(capped);
        verify(&opts, Some(&original))?;
        let mut changed = opts.clone();
        changed.max_gpu_util_pct = Some(4.);
        assert!(verify(&changed, Some(&original)).is_err());
        original["when_idle_only"] = false.into();
        assert!(verify(&opts, Some(&original)).is_err());
        original["when_idle_only"] = true.into();
        original["allow_when_busy"] = true.into();
        assert!(verify(&opts, Some(&original)).is_err());
        verify(&options(&[])?, None)
    }

    #[test]
    fn capacity_cannot_replace_or_lower_a_peak() -> Result<()> {
        assert!(options(&["--max-gpu-util-pct", "5", "--min-memory-gb", "60"]).is_err());
        assert!(options(&["--max-gpu-util-pct", "5", "--vram", "64"]).is_err());
        for bad in ["0", "9.5", "-1", "18446744073709551615"] {
            assert!(options(&["--peak-memory-gb", bad]).is_err());
        }
        let opts = options(&[
            "--max-gpu-util-pct",
            "5",
            "--peak-memory-gb",
            "22",
            "--min-memory-gb",
            "28.2",
            "--vram",
            "24",
            "--backend",
            "ROCM",
            "--max-compute-seconds",
            "120",
        ])?;
        let mut input = Map::new();
        declare(&opts, &mut input)?;
        assert_eq!(input["memory_gb"].as_u64(), Some(22));
        assert_eq!(input["min_memory_gb"].as_u64(), Some(29));
        input.insert("required_backend".into(), "ROCM".into());
        input.insert("max_compute_seconds".into(), 120.into());
        let row = Value::Object(input);
        verify(&opts, Some(&row))?;
        for key in [
            "memory_gb",
            "gpu_count",
            "min_memory_gb",
            "max_compute_seconds",
            "required_backend",
        ] {
            let mut damaged = row.clone();
            damaged[key] = Value::Null;
            assert!(verify(&opts, Some(&damaged)).is_err(), "{key}");
        }
        let opts = options(&["--peak-memory-gb", "22", "--min-memory-gb", "3"])?;
        let mut input = Map::new();
        declare(&opts, &mut input)?;
        assert_eq!(input["min_memory_gb"].as_u64(), Some(22));
        verify(&opts, Some(&Value::Object(input)))?;
        Ok(())
    }
}
