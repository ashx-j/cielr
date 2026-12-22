//! A thread's session log as both engines keep it: the history and its writer behind a mutex,
//! and the file work on it, which runs on the blocking pool in the order it was asked for.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::Failure;
use crate::prompt::repeats::Latest;
use crate::session;
use crate::session::history::{History, LogWriter};
use crate::session::record::{Entry, Record};

/// The history and, from the first prompt on, the writer that holds the session lock.
pub(super) struct Log {
    pub(super) history: History,
    pub(super) writer: Option<LogWriter>,
}

impl Log {
    pub(super) fn writer(&mut self) -> io::Result<&mut LogWriter> {
        self.writer.as_mut().ok_or_else(not_locked)
    }

    /// Appends `records` in order, then syncs when `sync` is set.
    pub(super) fn append(&mut self, records: Vec<Record>, sync: bool) -> io::Result<()> {
        let writer = self.writer.as_mut().ok_or_else(not_locked)?;
        for record in records {
            writer.append(&mut self.history, record)?;
        }
        if sync {
            writer.sync()?;
        }
        Ok(())
    }
}

/// Runs `work` on the log on the blocking pool. The log stays in its mutex, so a caller that is
/// dropped while it waits loses nothing. `work` keeps its place in `order` until it ends, also
/// when its caller was dropped, so a later turn never reads the history while a dropped turn
/// still writes it.
pub(super) async fn ordered<R: Send + 'static>(
    log: &Arc<Mutex<Log>>,
    order: &Arc<tokio::sync::Mutex<()>>,
    work: impl FnOnce(&mut Log) -> R + Send + 'static,
) -> R {
    let order = order.clone().lock_owned().await;
    let log = log.clone();
    let work = move || {
        let _order = order;
        work(&mut lock(&log))
    };
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// The context size a history's last `turn_end` with one gives.
pub(super) struct LastUsed {
    /// The sequence number of the `turn_end`. Without one, of the compaction that starts the
    /// history, or 0.
    pub(super) at: u64,
    pub(super) used: u64,
    /// The last record `used` counts.
    pub(super) used_seq: u64,
}

impl LastUsed {
    pub(super) fn read(history: &History) -> LastUsed {
        let entries = history.entries();
        (entries.iter().rev())
            .find_map(|entry| match &entry.record {
                Record::TurnEnd(end) => end.used.map(|used| LastUsed {
                    at: entry.seq,
                    used,
                    used_seq: end.used_seq.unwrap_or(entry.seq),
                }),
                _ => None,
            })
            .unwrap_or(LastUsed {
                at: (entries.first())
                    .filter(|entry| matches!(entry.record, Record::Compaction(_)))
                    .map_or(0, |entry| entry.seq),
                used: 0,
                used_seq: 0,
            })
    }
}

/// The latest block of each name the `Held` records of `history` name.
pub(super) fn held_blocks(history: &History) -> Latest {
    blocks_in(history.entries())
}

pub(super) fn blocks_in(entries: &[Entry]) -> Latest {
    let mut latest = Latest::new();
    for entry in entries {
        if let Record::Held(held) = &entry.record {
            for block in &held.blocks {
                latest.insert(block.name.clone(), block.hash.clone());
            }
        }
    }
    latest
}

pub(super) fn lock(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn not_locked() -> io::Error {
    io::Error::other("the session log is not locked")
}

pub(super) fn log_failure(error: io::Error) -> Failure {
    Failure::internal(format!("cannot write the session log: {error}"))
}

/// Runs file work on the blocking pool.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, session::Error> + Send + 'static,
) -> Result<T, Failure> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.map_err(Failure::from),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
