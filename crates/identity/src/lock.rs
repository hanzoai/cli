//! The one cross-process exclusive lock the identity store and the config share.
//!
//! The lock lives on a SEPARATE `<name>.lock` file beside what it guards, never
//! on the guarded file itself: an atomic write replaces that file's inode, so a
//! lock held on the old inode would guard nothing once the rename lands.

use anyhow::{Context, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The lock file beside `path`: `…/credentials.lock`, `…/config.toml.lock`.
pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    path.with_file_name(name)
}

/// An advisory OS lock (`flock` on unix, `LockFileEx` on Windows) held until
/// dropped. BLOCKING: on an async executor, acquire this via `spawn_blocking`
/// whenever the critical section may contend across an `.await`.
pub struct Lock(std::fs::File);

impl Lock {
    pub fn acquire(path: &Path) -> Result<Self> {
        let lock = lock_path(path);
        // On a brand-new machine the directory does not exist yet; the first
        // sign-in is what creates it.
        if let Some(dir) = lock.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating directory {}", dir.display()))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts
            .open(&lock)
            .with_context(|| format!("opening lock {}", lock.display()))?;
        f.lock()
            .with_context(|| format!("locking {}", lock.display()))?;
        Ok(Self(f))
    }

    /// Read non-secret coordination metadata stored in the lock file while the
    /// exclusive lock is held.
    pub fn read_payload(&mut self) -> Result<String> {
        self.0.seek(SeekFrom::Start(0))?;
        let mut buf = String::new();
        self.0.read_to_string(&mut buf)?;
        Ok(buf)
    }

    /// Replace the non-secret coordination metadata stored in the lock file
    /// while the exclusive lock is held.
    pub fn write_payload(&mut self, bytes: &[u8]) -> Result<()> {
        self.0.seek(SeekFrom::Start(0))?;
        self.0.set_len(0)?;
        if !bytes.is_empty() {
            self.0.write_all(bytes)?;
        }
        self.0.flush()?;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
