//! What this machine is, read rather than assumed (hanzoai/cli#109).
//!
//! The provisioner decides what it may do from these facts: which runtime can
//! run here, what it will download, whether a step would need privileges this
//! process does not have, and how to spell a variable for the shell the person
//! is actually in. Nothing here installs, escalates or writes.
//!
//! Every fact is computed by a pure function of a [`Probe`], so the macOS,
//! Windows and WSL branches are tested on any host; [`Platform::detect`] is
//! the only place that reads the real environment.

use serde::Serialize;
use std::path::Path;

use crate::commands::vm::{self, KvmState as Kvm};

/// The shell a person types into. `Unknown` is a real answer: a printed
/// instruction then names the variable and value in words instead of guessing
/// a syntax that may be wrong for them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    Posix(String),
    Fish,
    Nu,
    /// PowerShell (`pwsh` or Windows PowerShell).
    Pwsh,
    Cmd,
    Unknown,
}

impl Shell {
    /// From `$SHELL` (unix, and Git Bash/MSYS on Windows). Windows gives no
    /// reliable signal for PowerShell vs cmd — `PSModulePath` is set in both —
    /// so it stays `Unknown` there rather than being guessed.
    pub fn from_env(shell: Option<&str>) -> Shell {
        let Some(s) = shell.map(str::trim).filter(|s| !s.is_empty()) else {
            return Shell::Unknown;
        };
        // Both separators: `$SHELL` under Git Bash or MSYS can be a Windows path.
        let name = s
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(s)
            .trim_end_matches(".exe")
            .to_ascii_lowercase();
        match name.as_str() {
            "bash" | "zsh" | "sh" | "dash" | "ksh" | "mksh" | "ash" | "yash" => Shell::Posix(name),
            "fish" => Shell::Fish,
            "nu" => Shell::Nu,
            "pwsh" | "powershell" => Shell::Pwsh,
            "cmd" => Shell::Cmd,
            _ => Shell::Unknown,
        }
    }

    /// The shell this process was started from.
    pub fn here() -> Shell {
        Shell::from_env(std::env::var("SHELL").ok().as_deref())
    }

    pub fn name(&self) -> &str {
        match self {
            Shell::Posix(n) => n,
            Shell::Fish => "fish",
            Shell::Nu => "nu",
            Shell::Pwsh => "powershell",
            Shell::Cmd => "cmd",
            Shell::Unknown => "unknown",
        }
    }

    /// The one line that sets `name` to `value` for the rest of this shell
    /// session. Values are quoted for the shell they are written for.
    pub fn export_line(&self, name: &str, value: &str) -> String {
        match self {
            Shell::Posix(_) => format!("export {name}={}", posix_quote(value)),
            Shell::Fish => format!("set -gx {name} {}", posix_quote(value)),
            // Single quotes are literal in nu; a value holding one takes a raw string.
            Shell::Nu if !value.contains('\'') => format!("$env.{name} = '{value}'"),
            Shell::Nu => format!("$env.{name} = r#'{value}'#"),
            Shell::Pwsh => format!("$env:{name} = '{}'", value.replace('\'', "''")),
            Shell::Cmd => format!("set \"{name}={value}\""),
            Shell::Unknown => format!("set the environment variable {name} to {value}"),
        }
    }
}

fn posix_quote(v: &str) -> String {
    if !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%,=~".contains(c))
    {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}

/// How this machine can run the local runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Runtime {
    /// `hanzo-vm` on Apple's Virtualization.framework.
    MacosVm,
    /// `hanzo-vm` on KVM; `/dev/kvm` must be readable and writable by us.
    LinuxVm { kvm: Kvm },
    /// A host `k3s` already answering on 6443; adopted, never installed.
    NativeK3s,
    /// Windows: the local cloud host process, no microVM. Untested in CI.
    WindowsHost,
    /// No supported runtime for this OS/arch pair.
    Unsupported,
}

/// The raw readings [`Platform::of`] decides from.
#[derive(Debug, Clone)]
pub struct Probe {
    pub os: String,
    pub arch: String,
    pub shell: Option<String>,
    /// `/proc/sys/kernel/osrelease`, Linux only.
    pub kernel_release: Option<String>,
    pub wsl_distro: Option<String>,
    pub root: bool,
    pub kvm: Kvm,
    /// `cloud-hypervisor` found; only Linux x86-64 reads it.
    pub cloud_hypervisor: bool,
    pub native_k3s: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Platform {
    pub os: String,
    pub arch: String,
    pub shell: Shell,
    pub wsl: bool,
    pub root: bool,
    pub runtime: Runtime,
    #[serde(skip)]
    cloud_hypervisor: bool,
    #[serde(skip)]
    host_active: bool,
}

impl Platform {
    pub fn of(p: &Probe, prefer_native: bool) -> Platform {
        let wsl = p.os == "linux"
            && (p.wsl_distro.as_deref().is_some_and(|d| !d.is_empty())
                || p.kernel_release
                    .as_deref()
                    .is_some_and(|r| r.to_ascii_lowercase().contains("microsoft")));
        let runtime = match (p.os.as_str(), p.arch.as_str()) {
            ("linux", "x86_64" | "aarch64") if prefer_native => Runtime::NativeK3s,
            ("linux", "x86_64" | "aarch64") => Runtime::LinuxVm { kvm: p.kvm },
            ("macos", "aarch64") => Runtime::MacosVm,
            ("windows", _) => Runtime::WindowsHost,
            _ => Runtime::Unsupported,
        };
        Platform {
            os: p.os.clone(),
            arch: p.arch.clone(),
            shell: Shell::from_env(p.shell.as_deref()),
            wsl,
            root: p.root,
            runtime,
            cloud_hypervisor: p.cloud_hypervisor,
            host_active: p.native_k3s,
        }
    }

    /// Read this machine. Reads only: no file is written and nothing is run
    /// except the loopback check the runtime already uses.
    pub fn detect(prefer_native: bool) -> Platform {
        Platform::of(&Probe::here(), prefer_native)
    }

    /// Why the runtime cannot start here, in words a person can act on — the
    /// fix is printed for them to run, never run for them.
    pub fn blocker(&self) -> Option<String> {
        match &self.runtime {
            Runtime::LinuxVm { .. } if self.host_active => Some(super::runtime::HOST_BUSY.into()),
            // The same check `hanzo-vm` is preflighted with, read off the probe.
            Runtime::LinuxVm { kvm } if self.arch == "x86_64" => {
                let ch = self.cloud_hypervisor.then(|| Path::new("cloud-hypervisor"));
                vm::check_linux_x86_64_host(*kvm, ch)
                    .err()
                    .map(|e| e.to_string())
            }
            Runtime::LinuxVm { kvm } => vm::require_kvm(*kvm).err().map(|e| e.to_string()),
            Runtime::Unsupported => Some(format!(
                "no Hanzo runtime for {}-{}: it supports macOS arm64, Linux x86_64/aarch64 and Windows",
                self.os, self.arch
            )),
            _ => None,
        }
    }

    /// Platforms the release gate runs tests on. Everything else is built but
    /// says so when it reports.
    pub fn tested_in_ci(&self) -> bool {
        self.os == "linux" && !self.wsl
    }
}

impl Probe {
    pub fn here() -> Probe {
        Probe {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            shell: std::env::var("SHELL").ok(),
            kernel_release: std::fs::read_to_string("/proc/sys/kernel/osrelease").ok(),
            wsl_distro: std::env::var("WSL_DISTRO_NAME").ok(),
            root: is_root(),
            kvm: vm::probe_kvm(Path::new("/dev/kvm")),
            cloud_hypervisor: vm::cloud_hypervisor_present(),
            native_k3s: cfg!(target_os = "linux") && crate::commands::up::host_native_k3s_active(),
        }
    }
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

/// The line that points a shell at the runtime's kubeconfig, for the shell
/// this process was started from.
pub fn kubeconfig_line(kubeconfig: &Path) -> String {
    Shell::here().export_line("KUBECONFIG", &kubeconfig.display().to_string())
}
