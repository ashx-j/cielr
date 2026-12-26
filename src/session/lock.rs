//! The session lock: `<id>.lock`, held by the one process that may append to the log.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::{Error, private_file};

/// How often a waiting `acquire` tries the lock again.
const RETRY_EVERY: Duration = Duration::from_millis(50);

/// An exclusive lock on a session's lock file, released when dropped. `History::lock` holds
/// one in its `LogWriter`; pruning and `delete` hold one while they remove the files.
pub struct SessionLock {
    _file: File,
}

/// Whether a process holds the lock at `path`, this one included.
pub fn is_held(path: &Path) -> bool {
    let file = File::options().read(true).write(true).open(path);
    file.is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

impl SessionLock {
    /// Takes the lock at `path`, trying again for up to `wait`. Fails with `Busy` when
    /// another holder kept it for the whole wait. Blocks the calling thread.
    pub fn acquire(path: &Path, wait: Duration) -> Result<SessionLock, Error> {
        if let Some(dir) = path.parent() {
            super::private_dir(dir)?;
        }
        let file = private_file()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(SessionLock { _file: file }),
                Err(TryLockError::Error(error)) => return Err(Error::Io(error)),
                Err(TryLockError::WouldBlock) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Error::Busy);
                    }
                    thread::sleep(left.min(RETRY_EVERY));
                }
            }
        }
    }
}
