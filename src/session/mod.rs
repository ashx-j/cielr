//! One thread: state, session log, turn control, steering queue and lock.
//!
//! The session log follows "Session log" in `PLAN.md`. A thread's files live in
//! `<cielR home>/sessions/`: `<id>.jsonl` (the log), `<id>.blobs/` (its images),
//! `<id>.out/` (shell output) and `<id>.lock`.
//!
//! - `history::History::create` writes a new log, `History::load` reads one for a resume,
//!   and `fork::fork` copies one. None of them takes the lock, so `session/new`,
//!   `session/resume` and `session/fork` cannot fail with `session_busy`. `load` and `fork`
//!   fail only with `Missing`, and `fork` also with `NoTurn`. `history::read_header` reads a
//!   source's header before a fork.
//! - `History::lock` takes the lock at a thread's first prompt, or when a setting changes on a
//!   thread that has one, and returns the `LogWriter`.
//!   The engine then calls `LogWriter::append` for each finished item, which writes its line
//!   and only then adds it to the `History`. A native thread's `History` holds the item's place in
//!   the log and its checksum (`record::LogItem`) and not the item. A request reads it as a
//!   `history::LogSlice`, and a compaction through `history::Ahead`. Both fail when the checksum
//!   says that something else changed the item.
//! - `prune::prune_if_due` runs when `cielr acp` starts, after it answered `initialize`, so
//!   the answer stays within its 20 ms budget. `prune::delete` serves `cielr sessions delete`,
//!   and the ACP layer uses it to delete the header-only log of a `session/new` that a fork
//!   replaced.
//!
//! Every function here does blocking file work, and `History::lock` sleeps while it waits.
//! Callers on the runtime run them with `spawn_blocking`. The image budget of the history
//! (`limits::HISTORY_IMAGES_MAX_BYTES`) belongs to the engine, which builds the requests; this
//! layer only stores the image files.
#![expect(
    dead_code,
    reason = "the engine and the ACP layer use the log from phase 1 item 4 on"
)]

pub mod fork;
pub mod history;
mod lock;
pub mod prune;
pub mod record;
#[cfg(target_arch = "x86_64")]
mod scan;
pub mod sum;
#[cfg(test)]
pub mod tests;

use std::fmt;
use std::fs::{DirBuilder, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Why a session function failed. The ACP layer maps each variant to its error class.
#[derive(Debug)]
pub enum Error {
    /// Class `session_missing`: no readable thread for the id. The message names the file.
    Missing(String),
    /// Class `session_missing`: the thread has no finished turn to fork from with the id, or
    /// (`ForkCopy::SinceCompaction`) a compaction follows it. The message names the file.
    NoTurn(String),
    /// Class `session_busy`: another process held the lock for the whole wait.
    Busy,
    /// Class `internal`.
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Missing(message) | Error::NoTurn(message) => f.write_str(message),
            Error::Busy => f.write_str("another cielr process holds the session"),
            Error::Io(error) => error.fmt(f),
        }
    }
}

/// The file names of one session. Made from an id, which `new` checks so it cannot leave
/// the sessions folder.
#[derive(Clone, Debug)]
pub struct Paths {
    dir: PathBuf,
    id: String,
    /// `false` for a thread that is deleted when its process ends, so a crash can lose it.
    synced: bool,
}

impl Paths {
    /// Fails with `Missing` for an id that is not a plain name, since no thread can have it.
    pub fn new(home: &Path, id: &str) -> Result<Paths, Error> {
        let plain = !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !plain {
            return Err(Error::Missing(format!("{id:?} is not a session id")));
        }
        Ok(Paths {
            dir: sessions_dir(home),
            id: id.to_owned(),
            synced: true,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn log(&self) -> PathBuf {
        self.file("jsonl")
    }

    /// The thread's images. Log items name a file here by the name `LogWriter::write_blob`
    /// returned, which stays valid in a fork.
    pub fn blobs(&self) -> PathBuf {
        self.file("blobs")
    }

    /// The folder for the thread's shell output, made by whoever writes into it first.
    pub fn out(&self) -> PathBuf {
        self.file("out")
    }

    pub fn lock(&self) -> PathBuf {
        self.file("lock")
    }

    /// The temp file a new log is written to before it is renamed into place.
    fn temp_log(&self) -> PathBuf {
        self.file("jsonl.tmp")
    }

    fn file(&self, extension: &str) -> PathBuf {
        self.dir.join(format!("{}.{extension}", self.id))
    }
}

/// `<cielR home>/sessions`, which holds every session's files.
pub fn sessions_dir(home: &Path) -> PathBuf {
    home.join("sessions")
}

/// Options for every file a session writes: mode 0600 on Unix. On Windows the file takes the
/// access rules of the user's own folder it is in.
#[cfg(unix)]
pub(crate) fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

#[cfg(not(unix))]
pub(crate) fn private_file() -> OpenOptions {
    OpenOptions::new()
}

/// Makes `dir` and its parents, mode 0700 on Unix.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Syncs a folder, so a file just made, linked or renamed in it is still there after a crash.
/// Windows cannot open a folder for this, and its file systems need no such sync.
#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// `Ok(())` for a file or folder that was already gone.
pub(crate) fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}
