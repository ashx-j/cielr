//! Removing sessions: old ones when `cielr acp` starts, and one by `cielr sessions delete`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::lock::SessionLock;
use super::{Error, Paths, ignore_missing, private_dir, private_file, sessions_dir};
use crate::limits;

/// File in the sessions folder whose modified time is the last prune.
const STAMP: &str = ".last-prune";

/// What a prune did, by session id.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub deleted: Vec<String>,
    /// Idle sessions another process held, kept until a later prune.
    pub skipped: Vec<String>,
}

/// Whether the last prune was `limits::SESSION_PRUNE_EVERY` or longer before `now`. Looks at 1
/// file.
pub fn is_due(home: &Path, now: SystemTime) -> bool {
    let stamp = sessions_dir(home).join(STAMP);
    let last = fs::metadata(stamp).and_then(|meta| meta.modified()).ok();
    last.is_none_or(|last| {
        now.duration_since(last).unwrap_or_default() >= limits::SESSION_PRUNE_EVERY
    })
}

/// Runs `prune` when it `is_due`, and returns what it did. `cielr acp` calls it when it starts,
/// after it answered `initialize`: a prune walks every session, and `initialize` must be answered
/// within 20 ms of the spawn.
pub fn prune_if_due(home: &Path, now: SystemTime) -> io::Result<Option<Pruned>> {
    if !is_due(home, now) {
        return Ok(None);
    }
    let dir = sessions_dir(home);
    private_dir(&dir)?;
    private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join(STAMP))?
        .set_modified(now)?;
    prune(home, now).map(Some)
}

/// Deletes the files of every session not used for `limits::SESSION_MAX_IDLE` before `now`.
/// A session's last use is its log's modified time, which loading and appending set. Takes
/// each session's lock first, without waiting, and skips the ones another process holds.
pub fn prune(home: &Path, now: SystemTime) -> io::Result<Pruned> {
    let mut pruned = Pruned::default();
    for (id, last_use) in last_uses(&sessions_dir(home))? {
        if !idle(last_use, now) {
            continue;
        }
        let Ok(paths) = Paths::new(home, &id) else {
            continue;
        };
        let _lock = match SessionLock::acquire(&paths.lock(), Duration::ZERO) {
            Ok(lock) => lock,
            Err(Error::Busy) => {
                pruned.skipped.push(id);
                continue;
            }
            Err(Error::Io(error)) => return Err(error),
            Err(Error::Missing(_) | Error::NoTurn(_)) => continue,
        };
        // A resume may have used it between the listing and the lock.
        let used_since = fs::metadata(paths.log())
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| !idle(modified, now));
        if used_since {
            continue;
        }
        remove_files(&paths)?;
        pruned.deleted.push(id);
    }
    Ok(pruned)
}

/// Deletes one session's files now, for `cielr sessions delete <id>`. Waits up to
/// `limits::SESSION_LOCK_WAIT` for the lock, then fails with `Busy`. Fails with `Missing`
/// when the session has no files.
pub fn delete(home: &Path, id: &str) -> Result<(), Error> {
    let paths = Paths::new(home, id)?;
    let exists = [paths.log(), paths.blobs(), paths.out()]
        .iter()
        .any(|path| path.exists());
    if !exists {
        return Err(Error::Missing(format!(
            "no session {id} in {}",
            paths.dir.display()
        )));
    }
    let _lock = SessionLock::acquire(&paths.lock(), limits::SESSION_LOCK_WAIT)?;
    remove_files(&paths)?;
    Ok(())
}

fn idle(last_use: SystemTime, now: SystemTime) -> bool {
    now.duration_since(last_use).unwrap_or_default() >= limits::SESSION_MAX_IDLE
}

/// Each session id in `dir` with its last use: its log's modified time, or the newest of its
/// other files when it has no log.
fn last_uses(dir: &Path) -> io::Result<BTreeMap<String, SystemTime>> {
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        other => other?,
    };
    let mut logs = BTreeMap::new();
    let mut others: BTreeMap<String, SystemTime> = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let Some((id, kind)) = entry.file_name().to_str().and_then(|name| {
            let (id, kind) = name.split_once('.')?;
            Some((id.to_owned(), kind.to_owned()))
        }) else {
            continue;
        };
        if id.is_empty()
            || !matches!(
                kind.as_str(),
                "jsonl" | "jsonl.tmp" | "blobs" | "out" | "lock"
            )
        {
            continue;
        }
        // A file can vanish after the listing, such as a fork's temp log renamed into place.
        let modified = match entry.metadata().and_then(|meta| meta.modified()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        if kind == "jsonl" {
            logs.insert(id, modified);
        } else {
            let newest = others.entry(id).or_insert(modified);
            *newest = (*newest).max(modified);
        }
    }
    others.extend(logs);
    Ok(others)
}

/// Removes a session's log, images, output and lock file. The caller holds the lock.
fn remove_files(paths: &Paths) -> io::Result<()> {
    ignore_missing(fs::remove_file(paths.log()))?;
    ignore_missing(fs::remove_file(paths.temp_log()))?;
    ignore_missing(fs::remove_dir_all(paths.blobs()))?;
    ignore_missing(fs::remove_dir_all(paths.out()))?;
    // Windows may refuse while the lock is open. A lock file left behind is empty and a
    // later prune removes it.
    let _ = fs::remove_file(paths.lock());
    Ok(())
}
