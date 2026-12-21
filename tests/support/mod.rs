//! A test that runs `hanzo` under a throwaway HOME owns every `hanzod` that
//! command starts there. The binary starts the daemon for some commands and
//! leaves it running, detached and in a process group of its own, so the end
//! of the test would leave it behind, listening on the machine's interfaces
//! under a HOME that is gone. `reap` is what ends it, and `LOOPBACK` is what
//! keeps it off every interface while it runs.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The one setting a test daemon is started with: its mesh listens on loopback
/// and nowhere else (`hanzod` binds every interface otherwise). Applied with
/// `cmd.env(LOOPBACK.0, LOOPBACK.1)` to each `hanzo` a test runs.
pub const LOOPBACK: (&str, &str) = ("HANZOD_MESH_BIND", "127.0.0.1");

/// How long a daemon has to drain on SIGTERM before it is killed.
const GRACE: Duration = Duration::from_secs(5);

/// Stops every process this test started under `home`: each `hanzod.pid` found
/// below it, and (where `/proc` says so) each process whose HOME is `home`. The
/// daemon is signalled as the leader of its process group, so what it started
/// goes with it. SIGTERM first, SIGKILL once `GRACE` has passed. Nothing outside
/// `home` is touched: a pid is signalled only if it is shown to belong to it.
pub fn reap(home: &Path) {
    let me = std::process::id() as i32;
    let mut pids: Vec<i32> = pidfiles(home)
        .into_iter()
        .filter(|&pid| belongs(home, pid))
        .chain(owned_by(home))
        .filter(|&pid| pid > 1 && pid != me)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    for &pid in &pids {
        signal(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + GRACE;
    while pids.iter().any(|&pid| alive(pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    for &pid in pids.iter().filter(|&&pid| alive(pid)) {
        signal(pid, libc::SIGKILL);
    }
}

/// Ends the daemons under a home when it goes out of scope, panic or not.
pub struct Reaper(pub PathBuf);

impl Drop for Reaper {
    fn drop(&mut self) {
        reap(&self.0);
    }
}

/// The pid in every `hanzod.pid` below `dir`, to a depth no data dir reaches past.
fn pidfiles(dir: &Path) -> Vec<i32> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<i32>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth < 6 {
                walk(&path, depth + 1, out);
            } else if kind.is_file() && entry.file_name() == "hanzod.pid" {
                out.extend(
                    std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse::<i32>().ok()),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, 0, &mut out);
    out
}

/// Whether `pid` is a process of `home`: its environment says so (Linux), else
/// it is a `hanzod`. A pid file can outlive its process and the number can be
/// anybody's by then.
fn belongs(home: &Path, pid: i32) -> bool {
    if let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) {
        return has_home(&env, home);
    }
    std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .ends_with("hanzod")
        })
}

/// Every process whose HOME is `home`, by `/proc` (nothing where there is none).
fn owned_by(home: &Path) -> Vec<i32> {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    procs
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| has_home(&env, home))
        })
        .collect()
}

fn has_home(environ: &[u8], home: &Path) -> bool {
    let want = format!("HOME={}", home.display());
    environ
        .split(|&b| b == 0)
        .any(|entry| entry == want.as_bytes())
}

/// Signals the process group when `pid` leads one (the daemon is started so),
/// else the process alone.
fn signal(pid: i32, sig: libc::c_int) {
    // SAFETY: plain syscalls on integers; a stale pid fails with ESRCH.
    unsafe {
        let target = if libc::getpgid(pid) == pid { -pid } else { pid };
        libc::kill(target, sig);
    }
}

/// Whether `pid` is still running. A zombie is not: it has exited and only its
/// parent has yet to read the status.
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}
