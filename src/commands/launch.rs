//! Resolve an existing Hanzo binary and exec it — the ONE way the launcher
//! commands (`model serve`, `serve`, `runner`, `run`) find and run a binary,
//! linking long-running and user-launched processes into Hanzo Cloud so every
//! process streams logs and obeys remote `/control` (`pause`, `resume`, `stop`,
//! `message`).

use anyhow::{Context, Result};
use std::future::Future;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use crate::config::Config;

/// A transparently launched child binary exited non-zero (`kubectl`, `helm`,
/// `hanzo-vm`, `buildctl`, …). The non-zero exit belongs to the child tool, not
/// a `hanzo` CLI crash, so error telemetry skips filing it as `CommandError`.
#[derive(Debug)]
pub struct ChildExited {
    pub bin: PathBuf,
    pub status: ExitStatus,
}

impl std::fmt::Display for ChildExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} exited with {}", self.bin.display(), self.status)
    }
}

impl std::error::Error for ChildExited {}

/// Resolve a binary: `$env` (when it points at a real file), then each PATH
/// candidate in order. `None` when nothing resolves — the caller crafts the
/// honest, binary-specific error (engine and cloud differ).
pub fn resolve(env: &str, candidates: &[&str]) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(env) {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    candidates.iter().find_map(|c| which::which(c).ok())
}

/// Exec `bin args…` in the FOREGROUND, inheriting stdio, and map its exit status
/// to our result.
pub fn exec(bin: &Path, args: &[String]) -> Result<()> {
    exec_with_env(bin, args, &[])
}

fn exec_with_env(bin: &Path, args: &[String], envs: &[(String, String)]) -> Result<()> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .with_context(|| format!("running {}", bin.display()))?;
    if !status.success() {
        return Err(ChildExited {
            bin: bin.to_path_buf(),
            status,
        }
        .into());
    }
    Ok(())
}

fn exit_status_from_code(code: i32) -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatusExt::from_raw((code & 0xff) << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(code as u32)
    }
}

/// Execute `bin args…` under the universal Cloud process supervisor (`hanzo_gen::proc`).
///
/// When signed in (and not in `HANZO_HERMETIC_TEST`), registers the process on
/// `/v1/agents/sessions` + `/v1/agent/targets`, streams redacted stdout/stderr
/// chunks, and drains `/control` (`pause`, `resume`, `stop`, `message` -> stdin).
/// Degrades transparently to local execution when signed out or offline.
pub async fn exec_linked(
    cfg: &Config,
    agent: &str,
    title: &str,
    bin: &Path,
    args: &[String],
    envs: Vec<(String, String)>,
) -> Result<()> {
    if crate::commands::lifecycle::client::hermetic_test_mode() {
        return exec_with_env(bin, args, &envs);
    }
    let Ok(root) = hanzo_gen::Root::need() else {
        return exec_with_env(bin, args, &envs);
    };
    let host = crate::commands::dev::Store::host(cfg.clone());
    let code = hanzo_gen::proc::run_command(
        host,
        hanzo_gen::proc::ProcOpts {
            brand: crate::iam::paths::DEFAULT_BRAND.to_string(),
            root,
            agent: agent.to_string(),
            title: title.to_string(),
            program: bin.to_path_buf(),
            args: args.to_vec(),
            envs,
            cwd: None,
            link: false,
            no_link: false,
            forward_local_stdin: std::io::stdin().is_terminal(),
        },
    )
    .await?;

    if code != 0 {
        return Err(ChildExited {
            bin: bin.to_path_buf(),
            status: exit_status_from_code(code),
        }
        .into());
    }
    Ok(())
}

/// Link an in-process async server (`hanzo serve`) into Hanzo Cloud so it appears
/// in the live process list and stops cleanly when a remote `Stop` arrives.
pub async fn with_session_link<F>(
    cfg: &Config,
    agent: &str,
    title: &str,
    cwd: Option<&Path>,
    fut: F,
) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    if crate::commands::lifecycle::client::hermetic_test_mode() {
        return fut.await;
    }
    let resolved_cwd = cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let link = match hanzo_gen::Root::need() {
        Ok(root) => {
            hanzo_gen::proc::SessionLink::start(
                crate::commands::dev::Store::host(cfg.clone()),
                &root,
                crate::iam::paths::DEFAULT_BRAND,
                agent,
                title,
                &resolved_cwd,
                false,
                false,
            )
            .await
        }
        Err(_) => None,
    };

    let Some(mut link) = link else {
        return fut.await;
    };

    let res = tokio::select! {
        r = fut => r,
        _ = link.wait_stop() => {
            eprintln!("stopped from Hanzo Cloud");
            Ok(())
        }
    };
    let err_msg = res.as_ref().err().map(|e| format!("{e:#}"));
    link.close(res.is_ok(), err_msg.as_deref()).await;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exec_linked_runs_local_command_and_maps_exit_code() {
        let cfg = Config::default();
        let sh = Path::new("/bin/sh");
        if !sh.exists() {
            return;
        }
        exec_linked(
            &cfg,
            "process",
            "test ok",
            sh,
            &["-c".into(), "exit 0".into()],
            vec![],
        )
        .await
        .expect("zero exit succeeds");

        let err = exec_linked(
            &cfg,
            "process",
            "test fail",
            sh,
            &["-c".into(), "exit 7".into()],
            vec![],
        )
        .await
        .expect_err("non-zero exit fails");
        let child = err.downcast_ref::<ChildExited>().expect("ChildExited");
        assert_eq!(child.status.code(), Some(7));
    }
}
