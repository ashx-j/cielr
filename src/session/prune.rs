//! Removing sessions: old ones when `cielr acp` starts, and one by `cielr sessions delete`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::history::LogReader;
use super::lock::SessionLock;
use super::{Error, Paths, ignore_missing, private_dir, private_file, sessions_dir};
use crate::limits;

/// File in the sessions folder whose modified time is the last prune.
const STAMP: &str = ".last-prune";

// Keep this file across sweeps so every process locks the same file, even on the first run.
pub(super) fn retention_lock(dir: &Path) -> io::Result<File> {
    let file = private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".retention.lock"))?;
    file.lock()?;
    Ok(file)
}

/// What a prune did, by session id.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub deleted: Vec<String>,
    /// Idle sessions another process held, kept until a later prune.
    pub skipped: Vec<String>,
}

/// Runs `prune` when the last one was `limits::SESSION_PRUNE_EVERY` or longer before `now`,
/// and returns what it did. `cielr acp` calls it when it starts, after it answered
/// `initialize`: a prune walks every session, and `initialize` must be answered within 20 ms of
/// the spawn.
pub fn prune_if_due(home: &Path, now: SystemTime) -> io::Result<Option<Pruned>> {
    let dir = sessions_dir(home);
    private_dir(&dir)?;
    let guard = retention_lock(&dir)?;
    let stamp = dir.join(STAMP);
    match fs::metadata(&stamp).and_then(|meta| meta.modified()) {
        Ok(last) if now.duration_since(last).unwrap_or_default() < limits::SESSION_PRUNE_EVERY => {
            return Ok(None);
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&stamp)?
        .set_modified(now)?;
    drop(guard);
    prune(home, now).map(Some)
}

/// Deletes the files of every session not used for `limits::SESSION_MAX_IDLE` before `now`.
/// A session's last use is its log's modified time, which loading, forking and appending set. Takes
/// each session's lock first, without waiting, and skips the ones another process holds.
pub fn prune(home: &Path, now: SystemTime) -> io::Result<Pruned> {
    let mut pruned = Pruned::default();
    let mut failure = None;
    for (id, last_use) in last_uses(&sessions_dir(home), &mut failure)? {
        if !idle(last_use, now) {
            continue;
        }
        let Ok(paths) = Paths::new(home, &id) else {
            continue;
        };
        match prune_one(&paths, now) {
            Ok(true) => pruned.deleted.push(id),
            Err(Error::Busy) => pruned.skipped.push(id),
            Err(Error::Io(error)) => {
                failure
                    .get_or_insert_with(|| io::Error::new(error.kind(), format!("{id}: {error}")));
            }
            Ok(false) | Err(Error::Missing(_) | Error::NoTurn(_)) => {}
        }
    }
    failure.map_or(Ok(pruned), Err)
}

fn prune_one(paths: &Paths, now: SystemTime) -> Result<bool, Error> {
    let _lock = SessionLock::acquire(&paths.lock(), Duration::ZERO)?;
    // A resume or fork can mark the log used until this last check and unlink.
    let guard = retention_lock(&paths.dir)?;
    match fs::metadata(paths.log()) {
        Ok(log) if !idle(log.modified()?, now) => return Ok(false),
        Ok(_) => fs::remove_file(paths.log())?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    drop(guard);
    remove_rest(paths)?;
    Ok(true)
}

/// Another process may have used and closed the placeholder since Ciel created it.
pub fn delete_placeholder(home: &Path, id: &str) -> Result<(), Error> {
    let paths = Paths::new(home, id)?;
    let _lock = SessionLock::acquire(&paths.lock(), Duration::ZERO)?;
    let (reader, header) = LogReader::open(&paths)?;
    if header.session_id == id
        && header.parent.is_none()
        && fs::metadata(paths.log())?.len() == reader.line().len() as u64
    {
        drop(reader);
        remove_files(&paths)?;
    }
    Ok(())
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
fn last_uses(
    dir: &Path,
    failure: &mut Option<io::Error>,
) -> io::Result<BTreeMap<String, SystemTime>> {
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        other => other?,
    };
    let mut logs = BTreeMap::new();
    let mut others: BTreeMap<String, SystemTime> = BTreeMap::new();
    let mut unknown = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failure.get_or_insert(error);
                continue;
            }
        };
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
            Ok(modified) => modified,
            Err(error) => {
                failure.get_or_insert_with(|| {
                    io::Error::new(error.kind(), format!("{id}.{kind}: {error}"))
                });
                unknown.push(id);
                continue;
            }
        };
        if kind == "jsonl" {
            logs.insert(id, modified);
        } else {
            let newest = others.entry(id).or_insert(modified);
            *newest = (*newest).max(modified);
        }
    }
    others.extend(logs);
    for id in unknown {
        others.remove(&id);
    }
    Ok(others)
}

/// Removes a session's log, images, output and lock file. The caller holds the lock.
fn remove_files(paths: &Paths) -> io::Result<()> {
    ignore_missing(fs::remove_file(paths.log()))?;
    remove_rest(paths)
}

fn remove_rest(paths: &Paths) -> io::Result<()> {
    ignore_missing(fs::remove_file(paths.temp_log()))?;
    ignore_missing(fs::remove_dir_all(paths.blobs()))?;
    ignore_missing(fs::remove_dir_all(paths.out()))?;
    // Windows may refuse while the lock is open. A lock file left behind is empty and a
    // later prune removes it.
    let _ = fs::remove_file(paths.lock());
    Ok(())
}
