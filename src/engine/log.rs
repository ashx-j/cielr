//! A thread's session log as both engines keep it: the history and its writer behind a mutex,
//! and the file work on it, which runs on the blocking pool in the order it was asked for.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::value::RawValue;

use super::Failure;
use crate::prompt::repeats::Latest;
use crate::session;
use crate::session::history::{History, LogSlice, LogWriter};
use crate::session::record::{Body, Entry, Record};

/// The history and, from the first prompt on, the writer that holds the session lock.
pub(super) struct Log<B = Box<RawValue>> {
    pub(super) history: History<B>,
    pub(super) writer: Option<LogWriter>,
    /// The highest `Asked::order` the log held when this process took its lock. What the client
    /// sent comes after it in the order it arrived.
    pub(super) order_base: u64,
    /// Another process added records before this one took its lock, and no turn has read this yet.
    pub(super) moved: bool,
}

impl<B: Body> Log<B> {
    /// Takes the session lock, unless this process holds it.
    pub(super) fn lock(&mut self) -> Result<(), session::Error> {
        if self.writer.is_some() {
            return Ok(());
        }
        let last = |history: &History<B>| history.entries().last().map(|entry| entry.seq);
        let before = last(&self.history);
        self.writer = Some(self.history.lock()?);
        self.moved = last(&self.history) != before;
        #[cfg(windows)]
        crate::tools::remove_command_files(&self.history.paths().out());
        let orders = (self.history.entries().iter()).filter_map(|entry| match &entry.record {
            Record::Asked(asked) => Some(asked.order),
            _ => None,
        });
        self.order_base = orders.max().unwrap_or(0);
        Ok(())
    }

    /// Makes the next `lock` read the log again, unless this process has used it and no read found
    /// it changed. For a thread that is resumed while it is open.
    pub(super) fn read_again(&mut self) {
        if self.writer.is_none() || self.history.found_changed() {
            self.writer = None;
            self.history.read_again();
        }
    }

    pub(super) fn writer(&mut self) -> io::Result<&mut LogWriter> {
        self.writer.as_mut().ok_or_else(not_locked)
    }

    /// Appends all of `records` in order or, when that fails, none, then syncs when `sync` is
    /// set. Gives each `Asked` its place in the thread.
    pub(super) fn append(&mut self, mut records: Vec<Record>, sync: bool) -> io::Result<()> {
        let writer = self.writer.as_mut().ok_or_else(not_locked)?;
        for record in &mut records {
            if let Record::Asked(asked) = record {
                asked.order += self.order_base;
            }
        }
        writer.append_all(&mut self.history, records)?;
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
pub(super) async fn ordered<B: Send + 'static, R: Send + 'static>(
    log: &Arc<Mutex<Log<B>>>,
    order: &Arc<tokio::sync::Mutex<()>>,
    work: impl FnOnce(&mut Log<B>) -> R + Send + 'static,
) -> R {
    let order = order.clone().lock_owned().await;
    let log = log.clone();
    let name = crate::lab::of(&work);
    let work = move || {
        let _order = order;
        work(&mut lock(&log))
    };
    crate::lab::name(name);
    match crate::lab::pool(work).await {
        Ok(result) => result,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// The latest block of each name the `Held` records of `history` name.
pub(super) fn held_blocks<B: Body>(history: &History<B>) -> Latest {
    blocks_in(history.entries())
}

pub(super) fn blocks_in<B>(entries: &[Entry<B>]) -> Latest {
    let mut latest = Latest::new();
    for entry in entries {
        hold(&mut latest, &entry.record);
    }
    latest
}

/// Makes the blocks of a `Held` record the latest of their names.
pub(super) fn hold<B>(latest: &mut Latest, record: &Record<B>) {
    if let Record::Held(held) = record {
        let blocks = held.blocks.iter();
        latest.extend(blocks.map(|block| (block.name.clone(), block.hash.clone())));
    }
}

pub(super) fn lock<B>(log: &Mutex<Log<B>>) -> MutexGuard<'_, Log<B>> {
    log.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn not_locked() -> io::Error {
    io::Error::other("the session log is not locked")
}

pub(super) fn log_failure(error: io::Error) -> Failure {
    Failure::internal(format!("cannot write the session log: {error}"))
}

pub(super) fn read_failure(error: io::Error) -> Failure {
    Failure::internal(format!("cannot read the session log: {error}"))
}

/// The JSON of items of a log. Those the page cache holds cost no trip to the blocking pool.
pub(super) async fn read_slices(slices: Vec<LogSlice>) -> io::Result<Vec<Box<RawValue>>> {
    let cached: Option<Vec<_>> = slices.iter().map(LogSlice::cached).collect();
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let read = move || slices.iter().map(LogSlice::read).collect();
    match crate::lab::pool(read).await {
        Ok(result) => result,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Runs file work on the blocking pool.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, session::Error> + Send + 'static,
) -> Result<T, Failure> {
    crate::lab::name(crate::lab::of(&work));
    match crate::lab::pool(work).await {
        Ok(result) => result.map_err(Failure::from),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
