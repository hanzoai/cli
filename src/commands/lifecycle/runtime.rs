//! Runtime selection for this invocation. Never persist the acknowledgement:
//! saved state and the environment can choose a backend, but cannot authorize it.
use super::UpMode;
use crate::commands::up;
use anyhow::{bail, Result};

// Keep this text identical to HIP-1146 R5 and the admission warning.
pub const RUNC_WARNING: &str = "Enabling runc runs this workload on the host kernel. A container escape gives the workload control of the node and every tenant on it. Enable it only for system components that cannot run in a microVM, in a namespace approved by a SuperAdmin.";
pub const HOST_BUSY: &str = "Host k3s occupies 127.0.0.1:6443. Refusing to adopt it automatically. Use a free machine for the managed microVM.";
pub const VM_BUSY: &str = "A managed microVM already owns the local runtime. Refusing to select host k3s while it is running.";

#[derive(Debug, Clone, Copy)]
pub struct RuntimeChoice {
    pub native: bool,
    allow_runc: bool,
}

impl RuntimeChoice {
    pub fn from_flags(native: bool, allow_runc: bool) -> Self {
        Self::select(
            native,
            allow_runc,
            std::env::var("HANZO_RUNTIME").ok().as_deref(),
        )
    }

    fn select(native: bool, allow_runc: bool, env: Option<&str>) -> Self {
        let native = native
            || env.is_some_and(|s| {
                let s = s.trim();
                s.eq_ignore_ascii_case("native") || s.eq_ignore_ascii_case("native-linux")
            });
        Self { native, allow_runc }
    }

    /// Rollback must restore the exact target, never change it using the environment.
    pub fn saved(native: bool, allow_runc: bool) -> Self {
        Self { native, allow_runc }
    }

    pub fn blocker(self) -> Option<&'static str> {
        match (self.native, self.allow_runc) {
            (true, false) => Some("Host k3s requires explicit --allow-runc on this invocation. Namespace approval is still required."),
            (false, true) => Some("--allow-runc requires a native runtime request. Omit it to use the managed microVM."),
            (true, true) if !cfg!(target_os = "linux") => Some("Host k3s requires Linux."),
            _ => None,
        }
    }

    /// Before any lifecycle POST, desired-state write, drain, or system service start.
    pub fn authorize(self, mode: UpMode) -> Result<bool> {
        if self.native {
            eprintln!("{RUNC_WARNING}");
        }
        if let Some(why) = self.blocker() {
            bail!("{why}");
        }
        if self.native || mode != UpMode::AiOnly {
            check_owner(
                self.native,
                up::host_native_k3s_active(),
                up::managed_vm_active(),
            )?;
        }
        Ok(self.native)
    }
}

pub fn check_owner(native: bool, host_active: bool, vm_active: bool) -> Result<()> {
    if !native && host_active {
        bail!("{HOST_BUSY}");
    }
    if native && vm_active {
        bail!("{VM_BUSY}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_acknowledgement_authorizes_host_k3s() {
        for request in [
            RuntimeChoice::select(true, false, None),
            RuntimeChoice::select(false, false, Some("native")),
            RuntimeChoice::select(false, false, Some("  NATIVE-LINUX ")),
            RuntimeChoice::saved(true, false),
        ] {
            assert!(request.native);
            assert!(request.blocker().unwrap().contains("--allow-runc"));
        }
        assert!(RuntimeChoice::select(false, true, None).blocker().is_some());
        assert!(RuntimeChoice::select(false, false, None)
            .blocker()
            .is_none());
        #[cfg(target_os = "linux")]
        assert!(RuntimeChoice::select(true, true, None).blocker().is_none());
    }

    #[test]
    fn no_backend_switch_on_a_warm_machine() {
        assert!(check_owner(false, true, false).is_err());
        assert!(check_owner(true, false, true).is_err());
        assert!(check_owner(false, false, true).is_ok());
        assert!(check_owner(true, true, false).is_ok());
    }
}
