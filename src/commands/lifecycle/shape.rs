//! Bounds checking for the `--cpus` / `--memory` / `--disk` flags shared by
//! `hanzo start`, `hanzo restart`, and `hanzo up`, plus the host-capacity check
//! that keeps a shape from promising more vCPUs than the machine has.
//!
//! The runtime is a microVM with a k3s control plane and Cloud inside it, so a
//! shape that is too small does not fail at parse time: it boots, then the guest
//! dies of an OOM kill or a full root filesystem, which reads as an opaque
//! runtime crash. Checking the bounds on the host, before anything boots, and
//! naming both the flag and a value that works keeps the failure actionable.

use anyhow::{bail, Result};

/// The k3s control plane plus Cloud cannot schedule on a single vCPU.
pub(crate) const MIN_CPUS: u32 = 2;
/// Above this a microVM shape is a typo far more often than a real request.
pub(crate) const MAX_CPUS: u32 = 128;
/// Cloud's smallest workload set needs 2 GiB; below that the API server is
/// OOM-killed during startup.
pub(crate) const MIN_MEMORY_MB: u64 = 2048;
/// The image, the container runtime and one Cloud release need ~8 GiB.
pub(crate) const MIN_DISK_MB: u64 = 8192;
/// Suggested values used in the remediation text.
pub(crate) const SUGGESTED_CPUS: u32 = 4;
pub(crate) const SUGGESTED_MEMORY: &str = "4GiB";
pub(crate) const SUGGESTED_DISK: &str = "32GiB";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk_mb: u64,
}

impl Shape {
    pub(crate) fn new(cpus: u32, memory_mb: u64, disk_mb: u64) -> Self {
        Self {
            cpus,
            memory_mb,
            disk_mb,
        }
    }
}

/// Reject shapes that cannot boot, with the flag and a workable value named.
pub(crate) fn validate(shape: &Shape) -> Result<()> {
    if shape.cpus < MIN_CPUS {
        bail!(
            "`--cpus {}` is too small: the k3s control plane inside the runtime needs at \
             least {MIN_CPUS} vCPUs — run with `--cpus {SUGGESTED_CPUS}`",
            shape.cpus
        );
    }
    if shape.cpus > MAX_CPUS {
        bail!(
            "`--cpus {}` is above the supported maximum of {MAX_CPUS} — run with \
             `--cpus {SUGGESTED_CPUS}`, or fewer",
            shape.cpus
        );
    }
    if shape.memory_mb < MIN_MEMORY_MB {
        bail!(
            "`--memory {}` is below the {MIN_MEMORY_MB} MiB minimum Cloud needs to start \
             (the API server is OOM-killed below it) — run with `--memory {SUGGESTED_MEMORY}`",
            shape.memory_mb
        );
    }
    if shape.disk_mb < MIN_DISK_MB {
        bail!(
            "`--disk {}` is below the {MIN_DISK_MB} MiB minimum: the runtime image plus one \
             Cloud release need about {} GiB — run with `--disk {SUGGESTED_DISK}`",
            shape.disk_mb,
            MIN_DISK_MB / 1024
        );
    }
    Ok(())
}

/// A shape may not promise more vCPUs than the machine has. `host_cpus == 0`
/// means the probe is unavailable, in which case the check is skipped rather
/// than guessed.
pub(crate) fn validate_host(shape: &Shape, host_cpus: u32) -> Result<()> {
    if host_cpus > 0 && shape.cpus > host_cpus {
        bail!(
            "`--cpus {}` exceeds this host's {host_cpus} logical CPUs — lower it to \
             `--cpus {host_cpus}`, or run the cloud half remotely with `hanzo up --cloud-only`",
            shape.cpus
        );
    }
    Ok(())
}

/// Logical CPUs of this machine, or `0` when the platform cannot say.
pub(crate) fn host_cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(0)
}

/// Bounds plus host capacity — the check every VM-backed command runs.
pub(crate) fn check(shape: &Shape) -> Result<()> {
    validate(shape)?;
    validate_host(shape, host_cpus())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_default_shape() {
        assert!(validate(&Shape::new(SUGGESTED_CPUS, 4096, 32768)).is_ok());
    }

    #[test]
    fn rejects_zero_and_single_cpu_with_the_flag_named() {
        let zero = validate(&Shape::new(0, 4096, 32768)).unwrap_err().to_string();
        assert!(zero.contains("`--cpus 0`"), "{zero}");
        assert!(zero.contains("at least 2 vCPUs"), "{zero}");
        assert!(zero.contains("`--cpus 4`"), "{zero}");

        let one = validate(&Shape::new(1, 4096, 32768)).unwrap_err().to_string();
        assert!(one.contains("`--cpus 1`"), "{one}");
    }

    #[test]
    fn rejects_absurd_cpu_counts() {
        let err = validate(&Shape::new(MAX_CPUS + 1, 4096, 32768))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("maximum of {MAX_CPUS}")), "{err}");
    }

    #[test]
    fn rejects_memory_below_the_cloud_minimum() {
        let err = validate(&Shape::new(4, MIN_MEMORY_MB - 1, 32768))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`--memory 2047`"), "{err}");
        assert!(err.contains("OOM-killed"), "{err}");
        assert!(err.contains("`--memory 4GiB`"), "{err}");
    }

    #[test]
    fn rejects_disk_below_the_image_minimum() {
        let err = validate(&Shape::new(4, 4096, 1024)).unwrap_err().to_string();
        assert!(err.contains("`--disk 1024`"), "{err}");
        assert!(err.contains("`--disk 32GiB`"), "{err}");
    }

    #[test]
    fn host_check_rejects_oversubscription_and_skips_unknown_hosts() {
        let err = validate_host(&Shape::new(16, 4096, 32768), 8)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`--cpus 16`"), "{err}");
        assert!(err.contains("8 logical CPUs"), "{err}");
        assert!(err.contains("--cloud-only"), "{err}");

        assert!(validate_host(&Shape::new(16, 4096, 32768), 0).is_ok());
        assert!(validate_host(&Shape::new(8, 4096, 32768), 8).is_ok());
    }
}