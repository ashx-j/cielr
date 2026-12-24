//! A thread's history in memory, read from its log, and the `LogWriter` that appends to it.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::value::RawValue;

use super::lock::SessionLock;
use super::record::{Entry, Header, Kind, LOG_VERSION, Line, Peek, Record, ToolCall, ToolResult};
use super::{Error, Paths, private_dir, private_file, sync_dir};
use crate::auth::store::rename_retrying;
use crate::limits;

/// Builds the provider's result item for a call the log holds no result for, with the text
/// `INTERRUPTED`. The engine passes it to `load`, which has to make that item in the
/// provider's shape.
pub type InterruptedResult = fn(&ToolCall) -> Box<RawValue>;

/// A thread's items since its last compaction, kept once, as the raw JSON the log holds.
/// The engine writes requests from `entries`, and adds an item with `LogWriter::append` once
/// it is finished.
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
    interrupted: InterruptedResult,
    parent_outputs: Vec<PathBuf>,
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
        write_new_log(&paths, &line, |_| Ok(()))?;
        Ok(History {
            paths,
            header,
            entries: Vec::new(),
            next_seq: 1,
            unwritten: Vec::new(),
            whole_len: line.0.len() as u64,
            interrupted,
            parent_outputs: Vec::new(),
        })
    }

    /// Reads a session's log for `session/resume`, without the lock. Keeps the items from the
    /// last compaction on. Marks the session as used now, for pruning. Fails only with
    /// `Missing`, naming the file, as the contract wants of an activation.
    ///
    /// Reasoning items whose answer was cut off after them are left out.
    ///
    /// A tool call without a result gets one made by `interrupted`, which `lock` writes to
    /// the log. These results go at the end of the history, after any items that followed the
    /// call. The Responses API pairs a result with its call by id, and the
    /// Anthropic key route moves it right after its call when it writes the request.
    pub fn load(home: &Path, id: &str, interrupted: InterruptedResult) -> Result<History, Error> {
        History::load_paths(Paths::new(home, id)?, interrupted)
    }

    fn load_paths(paths: Paths, interrupted: InterruptedResult) -> Result<History, Error> {
        let (mut reader, header) = LogReader::open(&paths)?;
        let mut entries = reader.entries()?;
        let whole_len = reader.position().offset;
        let mut next_seq = reader.last_seq + 1;
        drop_cut_reasoning(&mut entries);

        let mut open: Vec<&ToolCall> = Vec::new();
        for entry in &entries {
            match &entry.record {
                Record::ToolCall(call) => open.push(call),
                Record::ToolResult(result) => open.retain(|call| call.call_id != result.call_id),
                _ => {}
            }
        }
        let made: Vec<Record> = open
            .into_iter()
            .map(|call| {
                Record::ToolResult(ToolResult {
                    call_id: call.call_id.clone(),
                    item: interrupted(call),
                    interrupted: true,
                })
            })
            .collect();
        let mut unwritten = Vec::new();
        for mut record in made {
            unwritten.extend_from_slice(&Line::encode(next_seq, &mut record).0);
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
            parent_outputs: parent_outputs(&paths, &header),
            header,
            entries,
            next_seq,
            unwritten,
            whole_len,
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

    /// The output folders of the threads this one was forked from, as far back as their logs are
    /// still there, the nearest first.
    pub fn parent_outputs(&self) -> &[PathBuf] {
        &self.parent_outputs
    }

    /// The items since the last compaction, in log order, the compaction first. The records of
    /// the compaction's `start` follow it as entries of their own, with its sequence number.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The entries, for the engine to lend their raw bodies to a model request. It puts every
    /// body back before the next `LogWriter::append`, so memory and the log hold the same items.
    pub fn entries_mut(&mut self) -> &mut [Entry] {
        &mut self.entries
    }

    /// Drops from memory the reasoning items whose answer was cut off after them, as loading does.
    pub fn drop_cut_reasoning(&mut self) {
        drop_cut_reasoning(&mut self.entries);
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

    /// Takes the session lock for a thread's first prompt or settings change, waiting up to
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
        if appended_since(&mut file, self.whole_len)? {
            *self = History::load_paths(self.paths.clone(), self.interrupted)?;
        }
        let mut changed = false;
        if file.metadata()?.len() > self.whole_len {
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
        self.whole_len += self.unwritten.len() as u64;
        self.unwritten = Vec::new();
        Ok(LogWriter {
            file,
            committed: self.whole_len,
            blobs: self.paths.blobs(),
            sessions: self.paths.dir.clone(),
            next_blob: None,
            broken: false,
            #[cfg(test)]
            fail_sync: false,
            _lock: lock,
        })
    }
}

/// The header of session `id`'s log, read without the lock. Fails only with `Missing`, naming
/// the file.
pub fn read_header(home: &Path, id: &str) -> Result<Header, Error> {
    LogReader::open(&Paths::new(home, id)?).map(|(_, header)| header)
}

fn parent_outputs(paths: &Paths, header: &Header) -> Vec<PathBuf> {
    let mut outputs = Vec::new();
    let home = paths.dir.parent().expect("sessions are in cielR's folder");
    let mut parent = header.parent.clone();
    while let Some(id) = parent {
        let Ok(paths) = Paths::new(home, &id) else {
            break;
        };
        // A log that names a thread twice would never end.
        if outputs.contains(&paths.out()) {
            break;
        }
        outputs.push(paths.out());
        parent = LogReader::open(&paths)
            .ok()
            .and_then(|(_, header)| header.parent);
    }
    outputs
}

/// Adds an entry to a history in memory. A compaction clears it first, and the records of its
/// `start` follow it as entries of their own.
fn add(entries: &mut Vec<Entry>, entry: Entry) {
    let Entry { seq, mut record } = entry;
    let start = match &mut record {
        Record::Compaction(compaction) => {
            entries.clear();
            mem::take(&mut compaction.start)
        }
        _ => Vec::new(),
    };
    entries.push(Entry { seq, record });
    entries.extend(start.into_iter().map(|record| Entry { seq, record }));
}

/// Drops each run of reasoning items that no message or tool call follows, as a crash in the
/// middle of an answer leaves it. The Responses API refuses a request with such an item.
fn drop_cut_reasoning(entries: &mut Vec<Entry>) {
    let mut led = false;
    let mut keep: Vec<bool> = (entries.iter().rev())
        .map(|entry| match entry.record {
            Record::Thinking(_) => led,
            _ => {
                led = matches!(entry.record, Record::Assistant(_) | Record::ToolCall(_));
                true
            }
        })
        .collect();
    entries.retain(|_| keep.pop().expect("one per entry"));
}

/// Whether another process wrote whole lines past `whole_len` since the log was read. A whole
/// line ends in a newline and a partial one has none. A length alone cannot tell: a cut
/// partial line and a new whole line can have the same length.
fn appended_since(file: &mut File, whole_len: u64) -> io::Result<bool> {
    if file.metadata()?.len() < whole_len {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(whole_len))?;
    let mut buffer = [0; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(false);
        }
        if buffer[..read].contains(&b'\n') {
            return Ok(true);
        }
    }
}

/// Appends to a locked log. Dropping it releases the lock, which `session/close` does.
pub struct LogWriter {
    file: File,
    /// Bytes of whole lines written. A failed write is cut back to it.
    committed: u64,
    blobs: PathBuf,
    sessions: PathBuf,
    /// Number of the next image file, found on the first `write_blob`.
    next_blob: Option<u64>,
    /// A failed line could not be cut off. A later line would leave it in the middle of the
    /// log, where it fails every load, so every later `append` fails. As the last line,
    /// loading ignores it.
    broken: bool,
    /// Makes the next `sync` fail, the way a failing disk does.
    #[cfg(test)]
    fail_sync: bool,
    _lock: SessionLock,
}

impl LogWriter {
    /// Writes a finished item as the next line of `history`'s log, then adds it to `history`,
    /// which must be the one whose `lock` returned this writer. A `Compaction` drops every
    /// earlier item from memory.
    ///
    /// Not synced: the engine calls `sync` after a tool call that is not read-only and at turn
    /// end. A write that fails, such as on a full disk, is cut off the file and leaves
    /// `history` unchanged, so memory and the log hold the same items.
    pub fn append(&mut self, history: &mut History, record: Record) -> io::Result<()> {
        self.append_all(history, vec![record])
    }

    /// `append` for several items in one write: a write that fails leaves out all of them.
    pub fn append_all(&mut self, history: &mut History, records: Vec<Record>) -> io::Result<()> {
        self.append_with(history, records, |file, lines| file.write_all(lines))
    }

    /// `append_all` that writes only the first `keep` bytes of the lines and fails, the way a
    /// full disk does.
    #[cfg(test)]
    pub(super) fn append_torn(
        &mut self,
        history: &mut History,
        records: Vec<Record>,
        keep: usize,
    ) -> io::Result<()> {
        self.append_with(history, records, |file, lines| {
            file.write_all(&lines[..keep.min(lines.len())])?;
            Err(io::Error::other("disk full"))
        })
    }

    /// Makes every later `append` fail, as after a failed line that could not be cut off.
    #[cfg(test)]
    pub fn break_now(&mut self) {
        self.broken = true;
    }

    #[cfg(test)]
    pub fn fail_next_sync(&mut self) {
        self.fail_sync = true;
    }

    fn append_with(
        &mut self,
        history: &mut History,
        mut records: Vec<Record>,
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other(
                "an earlier write or sync of the session log failed",
            ));
        }
        let mut lines = Vec::new();
        for (seq, record) in (history.next_seq..).zip(&mut records) {
            lines.append(&mut Line::encode(seq, record).0);
        }
        if let Err(error) = write(&mut self.file, &lines) {
            let cut = self.file.set_len(self.committed);
            let cut = cut.and_then(|()| self.file.seek(SeekFrom::Start(self.committed)));
            self.broken = cut.is_err();
            return Err(error);
        }
        self.committed += lines.len() as u64;
        for record in records {
            let seq = history.next_seq;
            history.next_seq += 1;
            add(&mut history.entries, Entry { seq, record });
        }
        Ok(())
    }

    /// Syncs the log to disk. A failed sync refuses every later `append`: Linux may drop the
    /// unsynced lines, and lines written after them would sit behind a hole.
    pub fn sync(&mut self) -> io::Result<()> {
        let synced = self.file.sync_data();
        #[cfg(test)]
        let synced = match mem::take(&mut self.fail_sync) {
            true => Err(io::Error::other("the disk failed")),
            false => synced,
        };
        self.broken |= synced.is_err();
        synced
    }

    /// Stores an image in the session's folder, synced with its folder entry, and returns its
    /// file name, which a log item uses to name it. `extension` is the file type, such as
    /// `png`.
    pub fn write_blob(&mut self, bytes: &[u8], extension: &str) -> io::Result<String> {
        let number = match self.next_blob {
            Some(number) => number,
            None => {
                private_dir(&self.blobs)?;
                // The images folder may be new.
                sync_dir(&self.sessions)?;
                last_blob_number(&self.blobs)? + 1
            }
        };
        let name = format!("{number}.{extension}");
        let path = self.blobs.join(&name);
        let mut file = private_file().write(true).create_new(true).open(&path)?;
        // The number is used from here on, so a failed write doesn't block every later image.
        self.next_blob = Some(number + 1);
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_data())
            .and_then(|()| sync_dir(&self.blobs));
        if written.is_err() {
            let _ = fs::remove_file(&path);
        }
        written.map(|()| name)
    }

    /// Deletes images that no log item will name. One that stays only takes space.
    pub fn remove_blobs(&self, names: &[String]) {
        for name in names {
            let _ = fs::remove_file(self.blobs.join(name));
        }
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

/// How much of a log's end `last_compaction` reads first. Each earlier piece is twice as long.
const FIRST_PIECE: u64 = 64 * 1024;

/// More than the start of a line that `Peek::of_start` needs to tell a compaction.
const PEEK_MAX: u64 = 64;

/// A place in a log: a line start and the number of lines before it.
#[derive(Clone, Copy)]
pub(super) struct Position {
    offset: u64,
    lines: u64,
}

/// Reads a log one line at a time, for `load` and `fork`, which read it without the lock while
/// another process may append. Holds only the current line. Every failure is `Missing` and
/// names the file.
pub(super) struct LogReader {
    path: PathBuf,
    reader: BufReader<File>,
    /// The current line, newline included.
    line: Vec<u8>,
    /// Where the current line starts.
    start: Position,
    /// Where the next line starts.
    next: Position,
    /// `next` returns no line that ends past this.
    limit: u64,
    /// The highest sequence number read.
    pub(super) last_seq: u64,
}

impl LogReader {
    /// Opens the log and reads its header.
    pub(super) fn open(paths: &Paths) -> Result<(LogReader, Header), Error> {
        let path = paths.log();
        let file = match File::open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(missing_log(paths));
            }
            other => other.map_err(|error| unreadable(&path, &error))?,
        };
        let mut reader = LogReader {
            path,
            reader: BufReader::new(file),
            line: Vec::new(),
            start: Position {
                offset: 0,
                lines: 0,
            },
            next: Position {
                offset: 0,
                lines: 0,
            },
            limit: u64::MAX,
            last_seq: 0,
        };
        let header = match reader.read_line()? {
            true => serde_json::from_slice::<Header>(&reader.line).ok(),
            false => None,
        };
        let Some(header) = header else {
            return Err(bad(&reader.path, "has no valid header"));
        };
        if header.version != LOG_VERSION {
            return Err(bad(
                &reader.path,
                &format!("has log format version {}", header.version),
            ));
        }
        Ok((reader, header))
    }

    /// Reads the next whole line whose sequence number is higher than every earlier one, and
    /// says what it is. Drops a line whose number is not higher than every earlier one. `None`
    /// at the end of the whole lines: a partial last line is never read. Fails on a line that
    /// does not read.
    pub(super) fn next(&mut self) -> Result<Option<Peek>, Error> {
        while self.read_line()? {
            let peek = self.peek()?;
            if peek.seq > self.last_seq {
                self.last_seq = peek.seq;
                return Ok(Some(peek));
            }
        }
        Ok(None)
    }

    /// `next` and `entry` in one, which parses the line only once.
    fn next_entry(&mut self) -> Result<Option<Entry>, Error> {
        while self.read_line()? {
            let seq = self.start_of_line()?.seq;
            if seq > self.last_seq {
                self.last_seq = seq;
                return self.entry().map(Some);
            }
            // A line it drops has to be valid too.
            self.peek()?;
        }
        Ok(None)
    }

    /// Where the last compaction line starts, or `first`, where the line after the header does.
    /// Reads the end of the log first, so the lines before the compaction are read only once, by
    /// `entries`. Checks neither the line nor its number.
    fn last_compaction(&mut self, first: u64) -> Result<u64, Error> {
        let mut end = self.file_len()?;
        let mut size = FIRST_PIECE;
        while end > first {
            let start = end.saturating_sub(size).max(first);
            let found = self
                .last_compaction_in(start, end)
                .map_err(|error| unreadable(&self.path, &error))?;
            if let Some(found) = found {
                return Ok(found);
            }
            end = start;
            size *= 2;
        }
        Ok(first)
    }

    /// `last_compaction` among the lines that start from `start` to before `end`.
    fn last_compaction_in(&mut self, start: u64, end: u64) -> io::Result<Option<u64>> {
        let mut found = None;
        // The byte before tells whether a line starts at `start`.
        let mut at = start - 1;
        self.reader.seek(SeekFrom::Start(at))?;
        self.line.clear();
        while at < end {
            if self.line.last() != Some(&b'\n') {
                // Never past `end`, so a line longer than a piece is not read once per piece.
                let mut rest = self.reader.by_ref().take(end - at);
                at += rest.skip_until(b'\n')? as u64;
                if at >= end {
                    break;
                }
            }
            self.line.clear();
            let mut line = self.reader.by_ref().take(PEEK_MAX);
            let read = line.read_until(b'\n', &mut self.line)?;
            if read == 0 {
                break;
            }
            if Peek::of_start(&self.line).is_some_and(|line| line.kind == Kind::Compaction) {
                found = Some(at);
            }
            at += read as u64;
        }
        Ok(found)
    }

    /// The entries since the last compaction. The lines before it only have to be valid, so
    /// loading holds the current history and not every line of the log.
    fn entries(&mut self) -> Result<Vec<Entry>, Error> {
        let first = self.position();
        let start = self.last_compaction(first.offset)?;
        self.rewind(first, start)?;
        let mut earlier = first;
        while let Some(line) = self.next()? {
            if line.kind == Kind::Compaction {
                earlier = self.start;
            }
        }
        let entries = self.rest()?;
        let compacted =
            (entries.first()).is_some_and(|entry| matches!(entry.record, Record::Compaction(_)));
        if compacted || start == first.offset {
            return Ok(entries);
        }
        // The line at `start` does not count: its number is not new, or it is a partial last one.
        drop(entries);
        self.rewind(earlier, u64::MAX)?;
        self.rest()
    }

    /// The entries of the lines from here to the log's end.
    fn rest(&mut self) -> Result<Vec<Entry>, Error> {
        // The buffer kept the size of the longest line before.
        (self.line, self.limit) = (Vec::new(), u64::MAX);
        let mut entries = Vec::new();
        while let Some(entry) = self.next_entry()? {
            add(&mut entries, entry);
        }
        Ok(entries)
    }

    /// What the current line is, from its start alone where `Line::encode` wrote it.
    fn start_of_line(&self) -> Result<Peek, Error> {
        Peek::of_start(&self.line).map_or_else(|| self.peek(), Ok)
    }

    fn peek(&self) -> Result<Peek, Error> {
        serde_json::from_slice(&self.line).map_err(|_| self.bad_line())
    }

    /// The line `next` returned, newline included.
    pub(super) fn line(&self) -> &[u8] {
        &self.line
    }

    /// The line `next` returned, read whole.
    pub(super) fn entry(&self) -> Result<Entry, Error> {
        serde_json::from_slice(&self.line).map_err(|_| self.bad_line())
    }

    /// Where the next line starts: after the whole lines read so far.
    pub(super) fn position(&self) -> Position {
        self.next
    }

    fn file_len(&self) -> Result<u64, Error> {
        let file = self.reader.get_ref().metadata();
        file.map(|file| file.len())
            .map_err(|error| unreadable(&self.path, &error))
    }

    /// Goes back to `to` and reads on up to `limit`, as if no line had been read since `to`.
    fn rewind(&mut self, to: Position, limit: u64) -> Result<(), Error> {
        self.reader
            .seek(SeekFrom::Start(to.offset))
            .map_err(|error| unreadable(&self.path, &error))?;
        (self.start, self.next, self.limit, self.last_seq) = (to, to, limit, 0);
        Ok(())
    }

    /// Reads one whole line into `line`. `false` at the end of the file, at a partial last
    /// line, and at `limit`.
    fn read_line(&mut self) -> Result<bool, Error> {
        if self.next.offset >= self.limit {
            return Ok(false);
        }
        self.line.clear();
        let read = self
            .reader
            .read_until(b'\n', &mut self.line)
            .map_err(|error| unreadable(&self.path, &error))?;
        if self.line.last() != Some(&b'\n') {
            // A partial line stays unread for good: `limit` stops a later call before it.
            self.limit = self.next.offset;
            return Ok(false);
        }
        self.start = self.next;
        self.next = Position {
            offset: self.next.offset + read as u64,
            lines: self.next.lines + 1,
        };
        Ok(true)
    }

    fn bad_line(&self) -> Error {
        let number = self.next.lines;
        bad(&self.path, &format!("line {number} is not a valid record"))
    }
}

/// Writes a log with `header` through a temp file renamed into place, then syncs the folder so
/// the new name survives a crash. `body` may append more to the temp file first. On failure it
/// leaves neither the temp file nor the log.
pub(super) fn write_new_log(
    paths: &Paths,
    header: &Line,
    body: impl FnOnce(&mut File) -> Result<(), Error>,
) -> Result<(), Error> {
    private_dir(&paths.dir)?;
    let temp = paths.temp_log();
    let written = (|| -> Result<(), Error> {
        let mut file = private_file()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)?;
        file.write_all(&header.0)?;
        body(&mut file)?;
        file.sync_all()?;
        rename_retrying(&temp, &paths.log())?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written?;
    if let Err(error) = sync_dir(&paths.dir) {
        let _ = fs::remove_file(paths.log());
        return Err(error.into());
    }
    Ok(())
}

fn missing_log(paths: &Paths) -> Error {
    Error::Missing(format!("no session log at {}", paths.log().display()))
}

fn unreadable(path: &Path, error: &io::Error) -> Error {
    Error::Missing(format!(
        "cannot read session log {}: {error}",
        path.display()
    ))
}

fn bad(path: &Path, what: &str) -> Error {
    Error::Missing(format!("session log {} {what}", path.display()))
}
