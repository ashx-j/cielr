//! A thread's session log as both engines keep it: the history and its writer behind a mutex,
//! and the file work on it, which runs on the blocking pool in the order it was asked for.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::value::RawValue;

use super::Failure;
use crate::prompt::repeats::Latest;
use crate::session;
use crate::session::history::{History, LogWriter};
use crate::session::record::{Body, Entry, Record};
use crate::tasks;

/// The history and, from the first prompt on, the writer that holds the session lock.
pub(super) struct Log<B = Box<RawValue>> {
    pub(super) history: History<B>,
    pub(super) writer: Option<LogWriter>,
    /// The highest `Asked::order` the log held when this process took its lock. What the client
    /// sent comes after it in the order it arrived.
    pub(super) order_base: u64,
    /// Another process added records before this one took its lock, and no turn has read this yet.
    pub(super) moved: bool,
    /// Changes whenever the writer can have replaced the history, even at the same length.
    pub(super) generation: u64,
    /// Accepted answers must precede every later append, even after a recoverable write error.
    pub(super) answers: Vec<Record>,
    /// The result of `close`, for a second one.
    pub(super) closed: Result<(), Failure>,
}

impl<B: Body> Log<B> {
    /// Takes the session lock, unless this process holds it.
    pub(super) fn lock(&mut self) -> Result<(), session::Error> {
        match self.writer {
            Some(_) => Ok(self.flush_answers()?),
            None => {
                self.lock_with(History::lock)?;
                // Later a command of this process may run from its file.
                #[cfg(windows)]
                crate::tools::remove_command_files(&self.history.paths().out());
                Ok(())
            }
        }
    }

    /// Reads the log again and keeps the session lock meanwhile, for a thread that is resumed while it
    /// is open. Without the lock there is nothing to do, `lock` sees by itself when it has to read.
    pub(super) fn read_again(&mut self) -> Result<(), session::Error> {
        self.flush_answers()?;
        match self.writer.take() {
            Some(writer) => self.lock_with(|history| history.read_again(writer)),
            None => Ok(()),
        }
    }

    fn lock_with(
        &mut self,
        lock: impl FnOnce(&mut History<B>) -> Result<LogWriter, session::Error>,
    ) -> Result<(), session::Error> {
        let last = |history: &History<B>| history.entries().last().map(|entry| entry.seq);
        let before = last(&self.history);
        self.writer = Some(lock(&mut self.history)?);
        self.generation += 1;
        self.moved = last(&self.history) != before;
        let orders = (self.history.entries().iter()).filter_map(|entry| match &entry.record {
            Record::Asked(asked) => Some(asked.order),
            _ => None,
        });
        self.order_base = orders.max().unwrap_or(0);
        Ok(())
    }

    /// Syncs the log and releases its lock. A second call gives the result of the first one too.
    pub(super) fn close(&mut self) -> Result<(), Failure> {
        let answers = self.flush_answers().map_err(log_failure);
        if let Some(mut writer) = self.writer.take() {
            let synced = writer.sync().map_err(log_failure);
            self.closed = self.closed.clone().and(answers).and(synced);
        }
        self.closed.clone()
    }

    /// Whether the history has all of the log, as far as the log's length tells.
    pub(super) fn is_current(&self) -> bool {
        self.writer.is_some() || self.history.is_current()
    }

    pub(super) fn writer(&mut self) -> io::Result<&mut LogWriter> {
        self.writer.as_mut().ok_or_else(not_locked)
    }

    pub(super) fn answer(&mut self, mut answer: Record) -> io::Result<()> {
        if let Record::Asked(asked) = &mut answer {
            asked.order += self.order_base;
        }
        self.answers.push(answer);
        self.flush_answers()
    }

    fn flush_answers(&mut self) -> io::Result<()> {
        if !self.answers.is_empty() {
            let writer = self.writer.as_mut().ok_or_else(not_locked)?;
            writer.append_all(&mut self.history, self.answers.clone())?;
            self.answers.clear();
        }
        Ok(())
    }

    /// Appends all of `records` in order or, when that fails, none, then syncs when `sync` is
    /// set. Gives each `Asked` its place in the thread.
    pub(super) fn append(&mut self, mut records: Vec<Record>, sync: bool) -> io::Result<()> {
        self.flush_answers()?;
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
pub(super) async fn ordered<B: Send + Sync + 'static, R: Send + 'static>(
    log: &Arc<Mutex<Log<B>>>,
    order: &Arc<tokio::sync::Mutex<()>>,
    work: impl FnOnce(&mut Log<B>) -> R + Send + 'static,
) -> R {
    let order = order.clone().lock_owned().await;
    let log = log.clone();
    let work = move || {
        let _order = order;
        work(&mut lock(&log))
    };
    tasks::blocking(work).await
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

/// For a close that has to be answered before its log's last sync ended.
pub(super) fn not_synced() -> Failure {
    log_failure(io::Error::other("it may not be on the disk yet"))
}

pub(super) fn read_failure(error: io::Error) -> Failure {
    Failure::internal(format!("cannot read the session log: {error}"))
}

/// Reads from a session log on the blocking pool.
pub(super) async fn reading<T: Send + 'static>(
    read: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    tasks::blocking(read).await.map_err(read_failure)
}

/// Runs file work on the blocking pool.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, session::Error> + Send + 'static,
) -> Result<T, Failure> {
    tasks::blocking(work).await.map_err(Failure::from)
}
