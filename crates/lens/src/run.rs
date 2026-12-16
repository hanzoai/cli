//! Helper programs (ffmpeg, a headless Chromium). No shell: the program and its
//! arguments are passed as an argv. The child gets an empty environment, a
//! scratch directory as its home and working directory, no stdin, a deadline,
//! and its whole process group is killed when it is done or late.

use crate::error::{Error, Result};
use crate::{limit, text};
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Run `program` to completion inside `dir`. Its outputs are files in `dir`.
pub fn run(program: &str, args: &[OsString], dir: &Path) -> Result<()> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::Missing(program.to_string()),
        _ => Error::Io(e),
    })?;
    let stderr = child.stderr.take();
    let reader = thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = io::copy(&mut (&mut pipe).take(4096), &mut kept);
            let _ = io::copy(&mut pipe, &mut io::sink());
        }
        kept
    });

    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if start.elapsed() >= limit::HELPER {
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    reap(&mut child);
    let said = reader.join().unwrap_or_default();

    match status {
        None => Err(Error::Timeout(program.to_string())),
        Some(s) if s.success() => Ok(()),
        Some(_) => {
            let said = text::clean(&String::from_utf8_lossy(&said));
            let said = said.lines().last().unwrap_or("no output");
            Err(Error::Corrupt(format!("{program}: {said}")))
        }
    }
}

/// Kill whatever the child left running, so its pipes close.
fn reap(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::Kill);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Read a file a helper left behind, refusing one over the output cap.
pub fn take(path: &Path) -> Result<Vec<u8>> {
    let len = std::fs::metadata(path)?.len();
    if len > limit::OUTPUT {
        return Err(Error::Limit(format!("helper output of {len} bytes")));
    }
    Ok(std::fs::read(path)?)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_missing_program_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("lens-no-such-program", &[], dir.path());
        assert!(matches!(out, Err(Error::Missing(_))));
    }

    #[test]
    fn a_failing_program_is_an_error_with_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let args = ["-c".into(), "echo bad input >&2; exit 3".into()];
        match run("sh", &args, dir.path()) {
            Err(Error::Corrupt(m)) => assert!(m.contains("bad input"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn home_is_the_scratch_directory() {
        let dir = tempfile::tempdir().unwrap();
        let args = [
            "-c".into(),
            "test \"$HOME\" = \"$0\"".into(),
            dir.path().into(),
        ];
        run("sh", &args, dir.path()).unwrap();
    }
}
