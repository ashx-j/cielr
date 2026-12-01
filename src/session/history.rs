//! A thread's history in memory, read from its log, and the `LogWriter` that appends to it.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::SystemTime;

use serde_json::value::RawValue;

use super::lock::SessionLock;
use super::record::{Entry, Header, LOG_VERSION, Line, Record, ToolCall, ToolResult};
use super::{Error, Paths, private_dir, private_file};
use crate::limits;

/// Builds the provider's result item for a call the log holds no result for, with the text
/// `INTERRUPTED`. The engine passes it to `load`, which has to make that item in the
/// provider's shape.
pub type InterruptedResult = fn(&ToolCall) -> Box<RawValue>;

/// A thread's items since its last compaction, kept once, as the raw JSON the log holds.
/// The engine writes requests from `entries`, and adds an item with `push` once it is
/// finished.
pub struct History {
    paths: Paths,
    header: Header,
    entries: Vec<Entry>,
    next_seq: u64,
    /// Lines loading made that are not on disk yet: results for interrupted calls. `lock`
    /// writes them.
    unwritten: Vec<u8>,
    /// Bytes of whole lines when the log was read. Past them is a partial line.
    whole_len: u64,
    /// The file's length when it was read. Another length at `lock` means another process
    /// appended since.
    file_len: u64,
    interrupted: InterruptedResult,
}

impl History {
    /// Writes the log of a new session with only its header, through a temp file. For
    /// `session/new`. Takes no lock: the id is new.
    pub fn create(
        home: &Path,
        header: Header,
        interrupted: InterruptedResult,
    ) -> Result<History, Error> {
        let paths = Paths::new(home, &header.session_id)?;
        let line = Line::header(&header);
        write_new_log(&paths, &line, &[])?;
        let len = line.0.len() as u64;
        Ok(History {
            paths,
            header,
            entries: Vec::new(),
            next_seq: 1,
            unwritten: Vec::new(),
            whole_len: len,
            file_len: len,
            interrupted,
        })
    }

    /// Reads a session's log for `session/resume`, without the lock. Keeps the items from the
    /// last compaction on. A tool call without a result gets one made by `interrupted`, which
    /// `lock` writes to the log. Marks the session as used now, for pruning.
    pub fn load(home: &Path, id: &str, interrupted: InterruptedResult) -> Result<History, Error> {
        History::load_paths(Paths::new(home, id)?, interrupted)
    }

    fn load_paths(paths: Paths, interrupted: InterruptedResult) -> Result<History, Error> {
        let scanned = Scanned::read(&paths)?;
        let mut entries: Vec<Entry> = Vec::new();
        // Indexes in `entries` of calls that have no result yet.
        let mut open: Vec<usize> = Vec::new();
        let last_seq = scanned.for_each(|_, entry| {
            match &entry.record {
                Record::Compaction(_) => {
                    entries.clear();
                    open.clear();
                }
                Record::ToolCall(_) => open.push(entries.len()),
                Record::ToolResult(result) => {
                    open.retain(|&i| call_id(&entries[i]) != Some(&result.call_id));
                }
                _ => {}
            }
            entries.push(entry);
            ControlFlow::Continue(())
        })?;

        let mut next_seq = last_seq + 1;
        let mut unwritten = Vec::new();
        for i in open {
            let Record::ToolCall(call) = &entries[i].record else {
                unreachable!("`open` holds only tool calls");
            };
            let record = Record::ToolResult(ToolResult {
                call_id: call.call_id.clone(),
                item: interrupted(call),
                interrupted: true,
            });
            unwritten.extend_from_slice(&Line::encode(next_seq, &record).0);
            entries.push(Entry {
                seq: next_seq,
                record,
            });
            next_seq += 1;
        }

        // Pruning reads the log's modified time as the session's last use. Best effort: a
        // failure only makes the session look older.
        if let Ok(file) = File::options().write(true).open(paths.log()) {
            let _ = file.set_modified(SystemTime::now());
        }

        Ok(History {
            header: scanned.header,
            entries,
            next_seq,
            unwritten,
            whole_len: scanned.whole_len as u64,
            file_len: scanned.bytes.len() as u64,
            paths,
            interrupted,
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// The items since the last compaction, in log order, the compaction line first.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The latest `prefix`: the exact system prompt and tool list to send.
    pub fn prefix(&self) -> Option<&RawValue> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.record {
                Record::Prefix(prefix) => Some(&**prefix),
                _ => None,
            })
    }

    /// Adds a finished item and returns its line for `LogWriter::write`. A `Compaction`
    /// drops every earlier item from memory. The engine writes the line before it relies on
    /// the item being on disk: before a tool runs, before the next request, at turn end.
    pub fn push(&mut self, record: Record) -> Line {
        let line = Line::encode(self.next_seq, &record);
        if matches!(record, Record::Compaction(_)) {
            self.entries.clear();
        }
        self.entries.push(Entry {
            seq: self.next_seq,
            record,
        });
        self.next_seq += 1;
        line
    }

    /// Takes the session lock for a thread's first prompt, waiting up to
    /// `limits::SESSION_LOCK_WAIT`, and returns the writer that holds it. Fails with `Busy`
    /// and leaves the log untouched when another process holds it.
    ///
    /// Under the lock it reads the log again if another process appended since `load`, cuts
    /// off a partial last line, and writes the results loading made for interrupted calls.
    pub fn lock(&mut self) -> Result<LogWriter, Error> {
        let lock = SessionLock::acquire(&self.paths.lock(), limits::SESSION_LOCK_WAIT)?;
        let mut file = match private_file().read(true).write(true).open(self.paths.log()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(missing_log(&self.paths));
            }
            other => other?,
        };
        if file.metadata()?.len() != self.file_len {
            *self = History::load_paths(self.paths.clone(), self.interrupted)?;
        }
        let mut changed = false;
        if self.file_len > self.whole_len {
            file.set_len(self.whole_len)?;
            changed = true;
        }
        file.seek(SeekFrom::Start(self.whole_len))?;
        if !self.unwritten.is_empty() {
            file.write_all(&self.unwritten)?;
            changed = true;
        }
        if changed {
            file.sync_data()?;
        }
        let len = self.whole_len + self.unwritten.len() as u64;
        self.unwritten = Vec::new();
        (self.whole_len, self.file_len) = (len, len);
        Ok(LogWriter {
            file,
            blobs: self.paths.blobs(),
            next_blob: None,
            _lock: lock,
        })
    }
}

/// Appends to a locked log. Dropping it releases the lock, which `session/close` does.
pub struct LogWriter {
    file: File,
    blobs: std::path::PathBuf,
    /// Number of the next image file, found on the first `write_blob`.
    next_blob: Option<u64>,
    _lock: SessionLock,
}

impl LogWriter {
    /// Appends a line from `History::push`. Not synced: call `sync` after a tool call that is
    /// not read-only and at turn end.
    pub fn write(&mut self, line: &Line) -> io::Result<()> {
        self.file.write_all(&line.0)
    }

    /// Syncs the log to disk.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Stores an image in the session's folder, synced, and returns its file name, which a
    /// log item uses to name it. `extension` is the file type, such as `png`.
    pub fn write_blob(&mut self, bytes: &[u8], extension: &str) -> io::Result<String> {
        private_dir(&self.blobs)?;
        let number = match self.next_blob {
            Some(number) => number,
            None => last_blob_number(&self.blobs)? + 1,
        };
        let name = format!("{number}.{extension}");
        let mut file = private_file()
            .write(true)
            .create_new(true)
            .open(self.blobs.join(&name))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        self.next_blob = Some(number + 1);
        Ok(name)
    }
}

/// The highest number among the image files, or 0.
fn last_blob_number(dir: &Path) -> io::Result<u64> {
    let mut last = 0;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.split('.').next())
            .and_then(|stem| stem.parse().ok());
        last = last.max(number.unwrap_or(0));
    }
    Ok(last)
}

fn call_id(entry: &Entry) -> Option<&String> {
    match &entry.record {
        Record::ToolCall(call) => Some(&call.call_id),
        _ => None,
    }
}

/// A log read whole, for `load` and `fork`, which read it without the lock.
pub(super) struct Scanned {
    path: std::path::PathBuf,
    pub(super) header: Header,
    pub(super) bytes: Vec<u8>,
    /// Where the line after the header starts.
    body: usize,
    /// Bytes of whole lines. A partial last line is past them and is ignored.
    pub(super) whole_len: usize,
}

impl Scanned {
    /// Reads the log and its header. Fails with `Missing` when there is no log or no valid
    /// header.
    pub(super) fn read(paths: &Paths) -> Result<Scanned, Error> {
        let path = paths.log();
        let bytes = match fs::read(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(missing_log(paths));
            }
            other => other?,
        };
        let whole_len = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let body = bytes[..whole_len]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        let header: Header = serde_json::from_slice(&bytes[..body])
            .map_err(|_| bad(&path, "has no valid header"))?;
        if header.version != LOG_VERSION {
            return Err(bad(
                &path,
                &format!("has log format version {}", header.version),
            ));
        }
        Ok(Scanned {
            path,
            header,
            bytes,
            body,
            whole_len,
        })
    }

    /// Calls `each` with every whole line after the header and its entry, in order, until it
    /// breaks. Drops a line whose sequence number repeats an earlier one. Fails with
    /// `Missing` on a line that does not read. Returns the highest sequence number seen.
    pub(super) fn for_each<'a>(
        &'a self,
        mut each: impl FnMut(&'a [u8], Entry) -> ControlFlow<()>,
    ) -> Result<u64, Error> {
        let mut last_seq = 0;
        let lines = self.bytes[self.body..self.whole_len].split_inclusive(|&b| b == b'\n');
        for (number, line) in (2..).zip(lines) {
            let entry: Entry = serde_json::from_slice(line)
                .map_err(|_| bad(&self.path, &format!("line {number} is not a valid record")))?;
            if entry.seq <= last_seq {
                continue;
            }
            last_seq = entry.seq;
            if each(line, entry).is_break() {
                break;
            }
        }
        Ok(last_seq)
    }
}

/// Writes a log with `header` and `body` through a temp file renamed into place.
pub(super) fn write_new_log(paths: &Paths, header: &Line, body: &[&[u8]]) -> io::Result<()> {
    private_dir(&paths.dir)?;
    let temp = paths.temp_log();
    let written = (|| {
        let mut file = private_file()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)?;
        file.write_all(&header.0)?;
        for line in body {
            file.write_all(line)?;
        }
        file.sync_all()?;
        fs::rename(&temp, paths.log())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

fn missing_log(paths: &Paths) -> Error {
    Error::Missing(format!("no session log at {}", paths.log().display()))
}

fn bad(path: &Path, what: &str) -> Error {
    Error::Missing(format!("session log {} {what}", path.display()))
}
