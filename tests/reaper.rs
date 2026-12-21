//! The test support that ends a `hanzod` a test started: the daemon and what it
//! started go, and nothing outside the throwaway HOME does.

#![cfg(target_os = "linux")]

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

mod support;

/// Starts a stand-in daemon the way the binary starts `hanzod`: a process-group
/// leader whose HOME is `home`, with a child of its own, its pid in the data dir.
fn daemon(home: &Path) -> (Child, i32) {
    let data = home.join(".local/share/hanzo");
    std::fs::create_dir_all(&data).unwrap();
    let child_pid = home.join("child.pid");
    let daemon = Command::new("sh")
        .args(["-c", "sleep 600 & echo $! > \"$1\"; wait", "sh"])
        .arg(&child_pid)
        .env("HOME", home)
        .process_group(0)
        .spawn()
        .unwrap();
    std::fs::write(data.join("hanzod.pid"), daemon.id().to_string()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let child = loop {
        if let Some(pid) = std::fs::read_to_string(&child_pid)
            .ok()
            .and_then(|t| t.trim().parse().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon never started its child"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    (daemon, child)
}

#[test]
fn a_daemon_and_the_children_it_started_end_with_the_test() {
    let home = tempfile::tempdir().unwrap();
    let (mut daemon, child) = daemon(home.path());
    assert!(support::alive(daemon.id() as i32) && support::alive(child));
    {
        let _owns = support::Reaper(home.path().to_path_buf());
    }
    assert!(!support::alive(child), "the daemon's child outlived it");
    assert!(
        daemon.try_wait().unwrap().is_some(),
        "the daemon outlived its test"
    );
}

#[test]
fn a_pid_file_that_names_another_homes_process_signals_nothing() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let (mut stranger, child) = daemon(elsewhere.path());
    // The pid file under `home` names a process that belongs to `elsewhere`.
    let data = home.path().join(".local/share/hanzo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("hanzod.pid"), stranger.id().to_string()).unwrap();

    support::reap(home.path());

    assert!(support::alive(stranger.id() as i32) && support::alive(child));
    support::reap(elsewhere.path());
    assert!(stranger.try_wait().unwrap().is_some());
}
