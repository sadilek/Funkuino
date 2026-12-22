//! One at a time, across processes.
//!
//! A sync typed into a terminal, one the agent runs and one started in Studio
//! would all talk to the same box and write the same manifest. Each therefore
//! takes the box's lock first, and whoever comes second is told so. The system
//! releases a lock with its process, so a killed run leaves nothing to clean up.
//!
//! The files are in the config folder: the library may be on a network drive,
//! where locking is not dependable.

use std::fs::{self, File, TryLockError};

use anyhow::{bail, Context, Result};

use crate::paths;

pub struct RunLock {
    _file: File,
}

/// Take a lock, or fail with `busy` if another run holds it.
pub fn claim(name: &str, busy: &str) -> Result<RunLock> {
    let dir = paths::config_dir().join("locks");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.lock"));
    let file = File::create(&path).with_context(|| format!("cannot write {}", path.display()))?;
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => bail!("{busy}"),
        // Where the system cannot lock at all, go on without.
        Ok(()) | Err(TryLockError::Error(_)) => Ok(RunLock { _file: file }),
    }
}
