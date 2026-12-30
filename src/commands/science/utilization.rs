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

fn check(limit: f64, busy: bool, backend: Option<&str>, kind: Option<&str>) -> Result<()> {
    ensure!((0.0..=100.0).contains(&limit), INVALID);
    ensure!(!busy, "--max-gpu-util-pct conflicts with --allow-when-busy");
    ensure!(
        !backend.is_some_and(|s| s.trim().eq_ignore_ascii_case("cpu")),
        "--max-gpu-util-pct requires GPU work"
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
        "--max-gpu-util-pct requires a worker command activity"
    );
    Ok(())
}

pub(super) fn check_args(args: &DispatchJobArgs) -> Result<()> {
    let Some(limit) = args.max_gpu_util_pct else {
        return Ok(());
    };
    ensure!(
        args.exec.gpu != Some(0),
        "--max-gpu-util-pct requires GPU work"
    );
    ensure!(
        args.kind.is_none() && args.repo.is_none() && args.git_ref.is_none(),
        "--max-gpu-util-pct is unavailable for repository dispatch"
    );
    ensure!(
        args.exec.budget.is_none() && args.budget_micro_usd.is_none(),
        "GPU queue dispatch cannot enforce a monetary budget"
    );
    ensure!(
        !matches!(args.exec.on, Some(ExecTarget::Local)),
        "--max-gpu-util-pct requires a managed worker"
    );
    check(
        limit,
        args.allow_when_busy,
        args.backend.as_deref(),
        args.activity_type.as_deref(),
    )
}

pub(super) fn check_options(opts: &GpuQueueDispatchOptions) -> Result<()> {
    let Some(limit) = opts.max_gpu_util_pct else {
        return Ok(());
    };
    check(
        limit,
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
pub(super) fn verify(limit: Option<f64>, input: Option<&Value>) -> Result<()> {
    let Some(limit) = limit else { return Ok(()) };
    let input = input.context("GPU admission policy missing, reconcile the original activity")?;
    ensure!(
        input["max_gpu_util_pct"].as_f64() == Some(limit)
            && input["when_idle_only"] == true
            && input["allow_when_busy"] == false
            && input["cpu_only"] != true
            && input["gpu_count"].as_u64() != Some(0)
            && !input["required_backend"]
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("cpu")),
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
        ensure!(job.uses_gpu_queue(), "expected a worker command");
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
            verify(Some(pct), Some(&Value::Object(input)))?;
        }
        Ok(())
    }

    #[test]
    fn invalid_combinations_are_rejected_before_dispatch() {
        for raw in ["NaN", "inf", "-1", "100.01", "", "5%"] {
            assert!(options(&["--max-gpu-util-pct", raw]).is_err());
        }
        for arg in [
            &["--allow-when-busy"][..],
            &["--gpu", "0"],
            &["--backend", "cpu"],
            &["--type", "eval.run"],
            &["--kind", "bench"],
            &["--budget", "1"],
            &["--on", "local"],
        ] {
            let mut args = vec!["--max-gpu-util-pct", "5"];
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
        declare(&options(&["--max-gpu-util-pct", "5"])?, &mut capped)?;
        let digest = |input, key| compute_dedup_key("gpu-jobs", "runs", "hanzod.run", input, key);
        assert_ne!(digest(&ordinary, None), digest(&capped, None));
        assert_eq!(
            digest(&ordinary, Some("same")),
            digest(&capped, Some("same"))
        );
        assert!(verify(Some(5.), None).is_err());
        assert!(verify(Some(5.), Some(&Value::Object(ordinary))).is_err());
        let mut original = Value::Object(capped);
        verify(Some(5.), Some(&original))?;
        assert!(verify(Some(4.), Some(&original)).is_err());
        original["when_idle_only"] = false.into();
        assert!(verify(Some(5.), Some(&original)).is_err());
        original["when_idle_only"] = true.into();
        original["allow_when_busy"] = true.into();
        assert!(verify(Some(5.), Some(&original)).is_err());
        verify(None, None)
    }
}
