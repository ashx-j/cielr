//! A thread's history, read from its log, and the `LogWriter` that appends to it. Memory holds what
//! the engine looks at between requests. The request items of a native thread stay in the log.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::mem;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
#[cfg(windows)]
use std::time::{Duration, Instant};

use memchr::{memchr_iter, memrchr};
use serde_json::value::RawValue;

use super::lock::SessionLock;
use super::record::{
    Body, Entry, Header, IMAGE_KEY, Kind, LOG_VERSION, Line, Lines, LogItem, NewLines, Of, Peek,
    Record, ToolCall, ToolResult, ended_at, image_names, is_known_kind, start_kind,
};
use super::sum::Sum;
use super::{Error, Paths, private_dir, private_file, sync_dir};
use crate::auth::store::rename_retrying;
use crate::cached;
use crate::limits::{self, LOG_READ_BYTES};

/// Builds the provider's result item for a call the log holds no result for, with the text
/// `INTERRUPTED`. The engine passes it to `load`, which has to make that item in the
/// provider's shape.
pub type InterruptedResult = fn(&ToolCall) -> Box<RawValue>;

/// A thread's log, open to read any part of it from any thread, also while `LogWriter` writes. The
/// process with the session lock never changes the bytes its own `LogItem`s name: the log only grows,
/// and it cuts off only lines that its history does not hold. The history of another process may hold
/// them, so that one looks at the log again when it takes the lock.
#[derive(Debug)]
pub struct LogFile {
    path: PathBuf,
    file: File,
    /// Whether `cached::read` may read it.
    never_waits: bool,
}

impl LogFile {
    pub(super) fn open(path: PathBuf) -> io::Result<LogFile> {
        let file = File::open(&path)?;
        Ok(LogFile::new(path, file))
    }

    fn new(path: PathBuf, file: File) -> LogFile {
        LogFile {
            path,
            never_waits: cached::never_waits(&file),
            file,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `bytes` from `at` on.
    fn write_all_at(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::write_all_at(&self.file, bytes, at);
        #[cfg(windows)]
        {
            let (mut bytes, mut at) = (bytes, at);
            while !bytes.is_empty() {
                match std::os::windows::fs::FileExt::seek_write(&self.file, bytes, at) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(written) => {
                        bytes = &bytes[written..];
                        at += written as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }

    /// Fails unless `sum`, of an item as it came from the file, is the `known` one.
    pub fn check(&self, sum: u64, known: u64) -> io::Result<()> {
        match sum == known {
            true => Ok(()),
            false => Err(self.has_changed()),
        }
    }

    pub fn has_changed(&self) -> io::Error {
        let what = "something else changed it, resume the thread to read it again";
        io::Error::new(io::ErrorKind::InvalidData, what)
    }

    /// Reads from `at` on without ever waiting for a disk, and returns how many bytes. 0 leaves it to
    /// the blocking pool.
    pub fn read_cached(&self, buffer: &mut [u8], at: u64) -> usize {
        match self.never_waits {
            true => cached::read(&self.file, buffer, at),
            false => 0,
        }
    }

    /// `read_exact_at` for a request that goes on to read what follows. When the page cache lacks a
    /// part of `buffer`, Linux gets to load `ahead` bytes from `at` on at once, and the answer is
    /// `true`. Without cached reads nothing tells what is missing, and Linux loads them at the `first`
    /// read only.
    #[cfg(target_os = "linux")]
    pub fn read_ahead(
        &self,
        buffer: &mut [u8],
        at: u64,
        ahead: usize,
        first: bool,
    ) -> io::Result<bool> {
        let (read, missing) = match self.never_waits {
            true => {
                let read = cached::read_now(&self.file, buffer, at).unwrap_or(0);
                (read, read < buffer.len())
            }
            false => (0, first),
        };
        let at = at + read as u64;
        if missing {
            load_ahead(&self.file, at, ahead - read);
        }
        self.read_exact_at(&mut buffer[read..], at)?;
        Ok(missing)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn read_ahead(&self, buffer: &mut [u8], at: u64, _: usize, _: bool) -> io::Result<bool> {
        self.read_exact_at(buffer, at).map(|()| false)
    }

    /// Fills `buffer` with the log's bytes from `at` on. Fails when the log ends before. On Windows it
    /// waits while another program, such as a backup, has them locked.
    pub fn read_exact_at(&self, buffer: &mut [u8], at: u64) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::read_exact_at(&self.file, buffer, at).map_err(
            |error| match error.kind() {
                io::ErrorKind::UnexpectedEof => self.has_changed(),
                _ => error,
            },
        );
        #[cfg(windows)]
        {
            let mut read = 0;
            once_unlocked(|| {
                while read < buffer.len() {
                    let (rest, at) = (&mut buffer[read..], at + read as u64);
                    match std::os::windows::fs::FileExt::seek_read(&self.file, rest, at) {
                        Ok(0) => return Err(self.has_changed()),
                        Ok(more) => read += more,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })
        }
    }
}

/// Does `work` on a log. On Windows it does it again while another program, such as a backup, has
/// the log open for itself or its bytes locked.
fn once_unlocked<T>(mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(not(windows))]
    return work();
    #[cfg(windows)]
    {
        /// ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION, which std gives no kind.
        const LOCKED: [Option<i32>; 2] = [Some(32), Some(33)];
        let give_up = Instant::now() + limits::LOG_LOCKED_WAIT;
        loop {
            match work() {
                Err(error) if LOCKED.contains(&error.raw_os_error()) => {
                    if Instant::now() >= give_up {
                        return Err(io::Error::other("another program keeps it locked"));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                done => return done,
            }
        }
    }
}

/// Asks Linux to load `len` bytes of `file` from `at` on into the page cache, all at once. For the
/// blocking pool: the call may wait until the disk took the orders.
fn load_ahead(file: &File, at: u64, len: usize) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // 1 call loads no more than the read-ahead of the disk, which is 128 KiB by default.
        const PART: usize = 128 * 1024;
        for part in (0..len).step_by(PART) {
            let (file, at) = (file.as_raw_fd(), at + part as u64);
            let len = PART.min(len - part) as libc::off_t;
            // SAFETY: the call takes no pointer. A failure only means that nothing is loaded.
            unsafe { libc::posix_fadvise(file, at as libc::off_t, len, libc::POSIX_FADV_WILLNEED) };
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, at, len);
}

/// A request item for `model::responses`, which reads it as the request goes out. Whoever reads the
/// bytes checks them against `sum`.
#[derive(Debug, Clone)]
pub struct LogSlice {
    pub log: Arc<LogFile>,
    pub at: u64,
    pub len: usize,
    /// `Sum::of` the item.
    pub sum: u64,
}

impl LogSlice {
    fn new(log: Arc<LogFile>, item: &LogItem) -> LogSlice {
        LogSlice {
            log,
            at: item.at,
            len: item.len as usize,
            sum: item.sum,
        }
    }

    pub fn read(&self) -> io::Result<Box<RawValue>> {
        let mut bytes = vec![0; self.len];
        self.log.read_exact_at(&mut bytes, self.at)?;
        self.log.check(Sum::of(&bytes), self.sum)?;
        json(bytes)
    }
}

fn json(bytes: Vec<u8>) -> io::Result<Box<RawValue>> {
    let json = String::from_utf8(bytes).map_err(io::Error::other)?;
    Ok(RawValue::from_string(json)?)
}

/// The length and the modified time of a log. A copy that kept the time counts as the same log.
type Stamp = (u64, SystemTime);

fn stamp(file: &File) -> io::Result<Stamp> {
    stamp_of(&file.metadata()?)
}

fn stamp_of(log: &fs::Metadata) -> io::Result<Stamp> {
    Ok((log.len(), log.modified()?))
}

/// A thread's items since its last compaction. The engine makes requests from `entries`, and adds
/// an item with `LogWriter::append` once it is finished. `B` is what it keeps of each item. A clone
/// shares the entries, for a read that must not hold up whoever adds to them.
#[derive(Clone)]
pub struct History<B = Box<RawValue>> {
    paths: Paths,
    header: Header,
    /// `None` until `lock` worked, since Windows lets nobody replace a file that is open.
    log: Option<Arc<LogFile>>,
    /// The log when it was read. `None` makes the next `lock` read it again.
    seen: Option<Stamp>,
    entries: Arc<Vec<Entry<B>>>,
    next_seq: u64,
    /// Lines loading made that are not on disk yet: results for interrupted calls. `lock`
    /// writes them.
    unwritten: Vec<u8>,
    /// Bytes of whole lines when the log was read. Past them is a partial line.
    whole_len: u64,
    interrupted: InterruptedResult,
    parent_outputs: Vec<PathBuf>,
}

impl<B: Body> History<B> {
    /// Writes the log of a new session with only its header, through a temp file. For
    /// `session/new`. Takes no lock: the id is new.
    pub fn create(
        home: &Path,
        header: Header,
        interrupted: InterruptedResult,
    ) -> Result<Self, Error> {
        let paths = Paths::new(home, &header.session_id)?;
        let line = Line::header(&header);
        write_new_log(&paths, &line, |_| Ok(()))?;
        Ok(History {
            log: None,
            seen: File::open(paths.log()).and_then(|log| stamp(&log)).ok(),
            paths,
            header,
            entries: Arc::default(),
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
    pub fn load(home: &Path, id: &str, interrupted: InterruptedResult) -> Result<Self, Error> {
        let paths = Paths::new(home, id)?;
        let read = || Self::read_all(paths.clone(), LogReader::open(&paths)?, interrupted);
        // Another process may have cut a partial last line off between 2 reads of the first try.
        let mut history = read().or_else(|_| read())?;
        history.log = None;
        Ok(history)
    }

    /// Reads the log `reader` is at the start of. The history then reads its items through the same
    /// open file.
    fn read_all(
        paths: Paths,
        (mut reader, header): (LogReader, Header),
        interrupted: InterruptedResult,
    ) -> Result<Self, Error> {
        // To look for a later compaction reads the rest of the log once more. So a native thread looks
        // when it finds one, or once its history takes more memory than it may take in vain.
        let (mut look, mut looked) = (!B::IN_LOG, false);
        let mut entries = Vec::new();
        // A line before the last compaction may hold a record this version cannot read.
        let mut unreadable_record = None;
        loop {
            if !looked && (look || entries.len() >= limits::LOG_ENTRIES_IN_VAIN) {
                looked = true;
                if reader.skip_compacted()? {
                    (entries, unreadable_record) = (Vec::new(), None);
                }
            }
            let scanned = match reader.scanned() {
                None if !reader.read_line()? => break,
                // The line may be whole only now.
                None => B::scanned(reader.line(), reader.start.offset).map(|(entry, _)| entry),
                scanned => scanned,
            };
            if let Some(entry) = scanned {
                if entry.seq > reader.next.last_seq {
                    reader.next.last_seq = entry.seq;
                    entries.push(entry);
                }
                continue;
            }
            let line = &reader.buffer[reader.line.clone()];
            let at = reader.start.offset;
            if start_kind(line).is_none() {
                // `Entry` reads a kind with escapes, which `Peek` refuses.
                reader.peek()?;
            }
            let entry = serde_json::from_slice::<Entry<&RawValue>>(line).ok();
            let (seq, compacts) = match &entry {
                Some(entry) => (entry.seq, matches!(entry.record, Record::Compaction(_))),
                None => {
                    let peek = reader.peek()?;
                    (peek.seq, peek.kind == Kind::Compaction)
                }
            };
            if seq <= reader.next.last_seq {
                continue;
            }
            reader.next.last_seq = seq;
            if compacts {
                look = true;
                unreadable_record = None;
            }
            match entry {
                Some(entry) => {
                    let mut has_lines = true;
                    add(&mut entries, seq, entry.record, |record| {
                        has_lines &= has_readable_lines(&record);
                        B::loaded(record, line, at)
                    });
                    if !has_lines {
                        unreadable_record.get_or_insert(reader.bad_line());
                    }
                }
                None => {
                    let error = match is_known_kind(line) {
                        true => reader.bad_line(),
                        false => bad(&reader.path, "was written by a newer cielR"),
                    };
                    unreadable_record.get_or_insert(error);
                }
            }
        }
        if let Some(error) = unreadable_record {
            return Err(error);
        }
        drop_cut_reasoning(&mut entries);
        entries.shrink_to_fit();

        let mut history = History {
            parent_outputs: parent_outputs(&paths, &header),
            header,
            entries: Arc::new(entries),
            next_seq: reader.next.last_seq + 1,
            unwritten: Vec::new(),
            whole_len: reader.next.offset,
            log: Some(Arc::new(LogFile::new(paths.log(), reader.file))),
            seen: None,
            paths,
            interrupted,
        };
        let results = history.interrupted_results();
        let mut results = results.map_err(|error| unreadable(&history.paths.log(), &error))?;
        let lines = encode(history.next_seq, &mut results);
        history.push(results, &lines, history.whole_len);
        history.unwritten = lines;

        // Pruning reads the log's modified time as the session's last use. Best effort: a
        // failure only makes the session look older.
        if let Ok(file) = File::options().write(true).open(history.paths.log()) {
            let _ = file.set_modified(SystemTime::now());
            history.seen = stamp(&file).ok();
        }
        Ok(history)
    }

    /// Adds `records`, which `encode` made `lines` from. The lines start at `at` in the log.
    fn push(&mut self, records: Vec<Record>, lines: &[u8], at: u64) {
        // A long thread's vector is full after a resume. `push` would double it for the next record.
        // A short one doubles, because every size on the way may take a page of the heap.
        let spare = Some(self.entries.len() / 8).filter(|spare| *spare >= 8);
        // While a read of the log holds the entries, the copy gets its room at once.
        if Arc::get_mut(&mut self.entries).is_none() {
            let room = records.len() + spare.unwrap_or(0);
            let mut copy = Vec::with_capacity(self.entries.len() + room);
            copy.extend_from_slice(&self.entries);
            self.entries = Arc::new(copy);
        }
        let entries = Arc::make_mut(&mut self.entries);
        if let Some(spare) = spare
            && entries.capacity() - entries.len() < records.len()
        {
            entries.reserve_exact(records.len() + spare);
        }
        let mut lines = NewLines::new(lines, at);
        for record in records {
            let seq = self.next_seq;
            self.next_seq += 1;
            add(entries, seq, record, |record| {
                B::appended(record, &mut lines)
            });
        }
    }

    /// The sequence number of the next record.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn has_open_calls(&self) -> bool {
        !self.open_calls().is_empty()
    }

    /// The tool calls without a result.
    fn open_calls(&self) -> Vec<&ToolCall<B>> {
        let mut open: Vec<&ToolCall<B>> = Vec::new();
        for entry in self.entries.iter() {
            match &entry.record {
                Record::ToolCall(call) => open.push(call),
                Record::ToolResult(result) => open.retain(|call| call.call_id != result.call_id),
                _ => {}
            }
        }
        open
    }

    /// The result "interrupted" for each tool call that has none.
    pub fn interrupted_results(&self) -> io::Result<Vec<Record>> {
        let results = self.open_calls().into_iter().map(|call| {
            let call = ToolCall {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                item: self.read(&call.item)?,
            };
            Ok(Record::ToolResult(ToolResult {
                item: (self.interrupted)(&call),
                call_id: call.call_id,
                interrupted: true,
                failed: None,
                raw_output: None,
            }))
        });
        results.collect()
    }

    /// A request item's JSON.
    pub fn read(&self, item: &B) -> io::Result<Box<RawValue>> {
        item.json(|item| match item.at.checked_sub(self.whole_len) {
            // A result loading made, which `lock` has not written yet.
            Some(at) if !self.unwritten.is_empty() => {
                json(self.unwritten[at as usize..][..item.len as usize].to_vec())
            }
            _ => LogSlice::new(self.log()?, item).read(),
        })
    }

    fn log(&self) -> io::Result<Arc<LogFile>> {
        match &self.log {
            Some(log) => Ok(log.clone()),
            None => LogFile::open(self.paths.log()).map(Arc::new),
        }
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
    pub fn entries(&self) -> &[Entry<B>] {
        &self.entries
    }

    /// Drops from memory the reasoning items whose answer was cut off after them, as loading does.
    pub fn drop_cut_reasoning(&mut self) {
        drop_cut_reasoning(Arc::make_mut(&mut self.entries));
    }

    /// The latest `prefix`: the exact system prompt and tool list to send.
    pub fn prefix(&self) -> Option<&B> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.record {
                Record::Prefix(prefix) => Some(prefix),
                _ => None,
            })
    }

    /// The JSON of `prefix`, which a native thread reads from the log.
    pub fn read_prefix(&self) -> io::Result<Option<Box<RawValue>>> {
        self.prefix().map(|prefix| self.read(prefix)).transpose()
    }

    /// Takes the session lock for a thread's first prompt or settings change, waiting up to
    /// `limits::SESSION_LOCK_WAIT`, and returns the writer that holds it. Fails with `Busy`
    /// and leaves the log untouched when another process holds it.
    ///
    /// Under the lock it reads the log again if another process appended to it or replaced it since
    /// `load`, cuts off a partial last line, and writes the results loading made for interrupted
    /// calls. From here on the history reads the file it writes.
    pub fn lock(&mut self) -> Result<LogWriter, Error> {
        let lock = SessionLock::acquire(&self.paths.lock(), limits::SESSION_LOCK_WAIT)?;
        self.open(lock)
    }

    /// Reads the log again under the lock that `writer` holds. When something else wrote what is no
    /// record, but left alone what the history has, both stay as they are and `writer` cuts it off.
    /// They also stay when an older copy took the log's place, such as an editor's, and `writer` goes
    /// on in the file it has.
    ///
    /// A `writer` that refuses every `append` stays the same, since a failed sync may have lost lines.
    pub fn read_again(&mut self, writer: LogWriter) -> Result<LogWriter, Error> {
        if writer.broken {
            return Ok(writer);
        }
        let read = LogReader::open(&self.paths)
            .and_then(|reader| Self::read_all(self.paths.clone(), reader, self.interrupted));
        match read {
            Ok(history) if history.next_seq < self.next_seq && self.is_whole(&writer)? => {
                writer.cut();
                return Ok(writer);
            }
            Ok(history) => *self = history,
            Err(_) if self.is_whole(&writer)? => {
                writer.cut();
                return Ok(writer);
            }
            Err(error) => {
                (self.log, self.seen) = (None, None);
                return Err(error);
            }
        }
        self.open(writer.lock)
    }

    /// Whether the file of `writer` still has all it wrote.
    fn is_whole(&self, writer: &LogWriter) -> io::Result<bool> {
        let len = writer.log.file.metadata()?.len();
        Ok(writer.has_place(len)? && self.is_unchanged())
    }

    /// Whether something else deleted the log that `writer` writes to, or put another file in its
    /// place. What `writer` writes is gone then once cielR closes the file.
    pub fn is_replaced(&self, writer: &LogWriter) -> bool {
        let named = fs::metadata(self.paths.log());
        match named.and_then(|named| Ok((stamp_of(&named)?, stamp(&writer.log.file)?))) {
            Ok((named, written)) => named != written,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }

    /// Whether the log has the length it had when it was read, for a history without a writer.
    pub fn is_current(&self) -> bool {
        let named = fs::metadata(self.paths.log());
        named.is_ok_and(|log| self.seen.is_some_and(|(len, _)| len == log.len()))
    }

    /// Gives up the lock that `writer` holds. The next `lock` reads the log again only if something
    /// else wrote to it since.
    pub(super) fn unlock(&mut self, writer: LogWriter) {
        (self.seen, self.whole_len) = (stamp(&writer.log.file).ok(), writer.committed);
    }

    /// Whether the log still has every item of the history, and the lines of its changed files.
    fn is_unchanged(&self) -> bool {
        self.entries.iter().all(|entry| {
            let kept = match &entry.record {
                Record::Changed(changed) => changed.before(),
                Record::Prefix(prefix) => Some(prefix),
                record => record.item(),
            };
            kept.is_none_or(|kept| self.read(kept).is_ok())
        })
    }

    fn open(&mut self, lock: SessionLock) -> Result<LogWriter, Error> {
        let writer = self.open_locked(lock);
        if writer.is_err() {
            self.log = None;
        }
        writer
    }

    fn open_locked(&mut self, lock: SessionLock) -> Result<LogWriter, Error> {
        let open = || private_file().read(true).write(true).open(self.paths.log());
        let mut file = match once_unlocked(open) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(missing_log(&self.paths));
            }
            other => other?,
        };
        let path = self.paths.log();
        let replaced = self.seen != Some(stamp(&file)?);
        if replaced || once_unlocked(|| appended_since(&mut file, self.whole_len))? {
            file.rewind()?;
            let reader = LogReader::over(path, file)?;
            *self = Self::read_all(self.paths.clone(), reader, self.interrupted)?;
        } else {
            self.log = Some(Arc::new(LogFile::new(path, file)));
        }
        let log = self.log()?;
        let mut changed = false;
        if log.file.metadata()?.len() > self.whole_len {
            log.file.set_len(self.whole_len)?;
            changed = true;
        }
        if !self.unwritten.is_empty() {
            log.write_all_at(&self.unwritten, self.whole_len)?;
            changed = true;
        }
        if changed {
            log.file.sync_data()?;
        }
        self.whole_len += self.unwritten.len() as u64;
        self.unwritten = Vec::new();
        Ok(LogWriter {
            log,
            committed: self.whole_len,
            images: Arc::new(ImageStore {
                dir: self.paths.blobs(),
                sessions: self.paths.dir.clone(),
                next: Mutex::default(),
            }),
            broken: false,
            #[cfg(test)]
            fail_sync: false,
            #[cfg(test)]
            synced: 0,
            #[cfg(test)]
            appends_left: usize::MAX,
            lock,
        })
    }
}

impl History<LogItem> {
    fn locked(&self) -> &Arc<LogFile> {
        self.log.as_ref().expect("`lock` opened the log")
    }

    /// `item` for a request, which reads it as it goes out. Only once `lock` wrote what loading
    /// made.
    pub fn slice(&self, item: &LogItem) -> LogSlice {
        LogSlice::new(self.locked().clone(), item)
    }

    /// Reads the items of `entries`, entries of this history, one after the other.
    pub fn ahead(&self, entries: &[Entry<LogItem>]) -> Ahead<'_> {
        let items = entries.iter().filter_map(|entry| entry.record.item());
        let ends = items.map(|item| item.at + u64::from(item.len));
        Ahead {
            log: self.locked(),
            end: ends.max().unwrap_or(0),
            at: 0,
            bytes: Vec::new(),
        }
    }
}

/// Reads items in the order of the log, in pieces of `LOG_READ_AHEAD_BYTES`. Only once
/// `History::lock` wrote what loading made.
pub struct Ahead<'h> {
    log: &'h LogFile,
    /// Where the last item ends. Nothing past it is of use.
    end: u64,
    /// The place of `bytes` in the log.
    at: u64,
    bytes: Vec<u8>,
}

impl Ahead<'_> {
    pub fn item(&mut self, item: &LogItem) -> io::Result<Box<RawValue>> {
        let len = item.len as usize;
        if item.at < self.at || item.at + len as u64 > self.at + self.bytes.len() as u64 {
            let ahead = self.end.saturating_sub(item.at);
            let piece = ahead.min(limits::LOG_READ_AHEAD_BYTES) as usize;
            self.bytes.clear();
            self.bytes.resize(piece.max(len), 0);
            self.log.read_exact_at(&mut self.bytes, item.at)?;
            self.at = item.at;
        }
        let from = (item.at - self.at) as usize;
        let item_bytes = &self.bytes[from..][..len];
        self.log.check(Sum::of(item_bytes), item.sum)?;
        json(item_bytes.to_vec())
    }

    /// A record with the JSON of its request item.
    pub fn record(&mut self, entry: &Entry<LogItem>) -> io::Result<Record> {
        let record = entry.record.clone();
        record.try_map(&mut |_, item| self.item(&item))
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

/// The lines of `records`, numbered from `seq` on.
fn encode(seq: u64, records: &mut [Record]) -> Vec<u8> {
    let mut lines = Vec::new();
    for (seq, record) in (seq..).zip(records) {
        lines.append(&mut Line::encode(seq, record).0);
    }
    lines
}

/// Whether a `changed` record has line hashes, where it has any. A review needs them, and nothing
/// but the log has them.
fn has_readable_lines(record: &Record<&RawValue>) -> bool {
    match record {
        Record::Changed(changed) => (changed.before()).is_none_or(|l| Lines::from_json(l).is_ok()),
        _ => true,
    }
}

/// Adds a record to a history, as `keep` makes it. A compaction clears the history first, and the
/// records of its `start` follow it as entries of their own.
fn add<B, C>(
    entries: &mut Vec<Entry<C>>,
    seq: u64,
    mut record: Record<B>,
    mut keep: impl FnMut(Record<B>) -> Record<C>,
) {
    let start = match &mut record {
        Record::Compaction(compaction) => {
            *entries = Vec::with_capacity(1 + compaction.start.len());
            mem::take(&mut compaction.start)
        }
        _ => Vec::new(),
    };
    for record in [record].into_iter().chain(start) {
        entries.push(Entry {
            seq,
            record: keep(record),
        });
    }
}

/// Drops each run of reasoning items that no message or tool call follows, as a crash in the
/// middle of an answer leaves it. The Responses API refuses a request with such an item.
fn drop_cut_reasoning<B>(entries: &mut Vec<Entry<B>>) {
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
///
/// The buffer is small because there is nearly always nothing, and a thread keeps the pages of its stack.
fn appended_since(file: &mut File, whole_len: u64) -> io::Result<bool> {
    if file.metadata()?.len() < whole_len {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(whole_len))?;
    let mut buffer = [0; 512];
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
    /// The file its history reads.
    log: Arc<LogFile>,
    /// Bytes of whole lines written. A failed write is cut back to it.
    committed: u64,
    images: Arc<ImageStore>,
    /// A failed line could not be cut off. A later line would leave it in the middle of the
    /// log, where it fails every load, so every later `append_all` fails. As the last line,
    /// loading ignores it.
    broken: bool,
    /// Makes the next `sync` fail, the way a failing disk does.
    #[cfg(test)]
    fail_sync: bool,
    /// How much of the file the last `sync` put on the disk.
    #[cfg(test)]
    synced: u64,
    /// How many more times `append` works.
    #[cfg(test)]
    appends_left: usize,
    lock: SessionLock,
}

impl LogWriter {
    /// `append_all` for 1 item.
    #[cfg(test)]
    pub fn append<B: Body>(&mut self, history: &mut History<B>, record: Record) -> io::Result<()> {
        self.append_all(history, vec![record])
    }

    /// Writes finished items as the next lines of `history`'s log in 1 write, then adds them to
    /// `history`, which must be the one whose `lock` returned this writer. A `Compaction` drops
    /// every earlier item from memory.
    ///
    /// Not synced: the engine calls `sync` after a tool call that is not read-only and at turn
    /// end. A write that fails, such as on a full disk, is cut off the file and leaves
    /// `history` unchanged, so memory and the log hold the same items. Nothing is written when
    /// something else cut the log or made its lines longer: the new lines would follow a gap or half
    /// a line, and no process could read the log again.
    pub fn append_all<B: Body>(
        &mut self,
        history: &mut History<B>,
        records: Vec<Record>,
    ) -> io::Result<()> {
        self.append_with(history, records, LogFile::write_all_at)
    }

    /// `append_all` that writes only the first `keep` bytes of the lines and fails, the way a
    /// full disk does.
    #[cfg(test)]
    pub(super) fn append_torn<B: Body>(
        &mut self,
        history: &mut History<B>,
        records: Vec<Record>,
        keep: usize,
    ) -> io::Result<()> {
        self.append_with(history, records, |log, lines, at| {
            log.write_all_at(&lines[..keep.min(lines.len())], at)?;
            Err(io::Error::other("disk full"))
        })
    }

    /// Makes every `append_all` after the next `appends` fail, as after a failed line that could not
    /// be cut off.
    #[cfg(test)]
    pub fn break_after(&mut self, appends: usize) {
        self.appends_left = appends;
    }

    #[cfg(test)]
    pub fn fail_next_sync(&mut self) {
        self.fail_sync = true;
    }

    /// The bytes that a power cut would take.
    #[cfg(test)]
    pub fn unsynced(&self) -> u64 {
        self.committed - self.synced
    }

    fn append_with<B: Body>(
        &mut self,
        history: &mut History<B>,
        mut records: Vec<Record>,
        write: impl FnOnce(&LogFile, &[u8], u64) -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(test)]
        {
            self.broken |= self.appends_left == 0;
            self.appends_left = self.appends_left.saturating_sub(1);
        }
        self.refuse_broken()?;
        let len = self.log.file.metadata()?.len();
        if !self.has_place(len)? {
            return Err(self.log.has_changed());
        }
        let lines = encode(history.next_seq, &mut records);
        if lines.len() > limits::LOG_LINE_MAX_BYTES {
            return Err(io::Error::other("the new lines are too long"));
        }
        if let Err(error) = write(&self.log, &lines, self.committed) {
            self.broken = self.log.file.set_len(self.committed).is_err();
            return Err(error);
        }
        history.push(records, &lines, self.committed);
        self.committed += lines.len() as u64;
        if len > self.committed {
            self.cut();
        }
        Ok(())
    }

    /// Whether the next line can start at `committed` in the file, which has `len` bytes.
    fn has_place(&self, len: u64) -> io::Result<bool> {
        if len <= self.committed {
            return Ok(len == self.committed);
        }
        let mut before = [0];
        self.log.read_exact_at(&mut before, self.committed - 1)?;
        Ok(before == *b"\n")
    }

    fn refuse_broken(&self) -> io::Result<()> {
        match self.broken {
            true => Err(io::Error::other(
                "an earlier write or sync of the session log failed",
            )),
            false => Ok(()),
        }
    }

    /// Cuts off what something else wrote behind the lines of this writer. The next `append` tries
    /// again when that fails.
    fn cut(&self) {
        let _ = self.log.file.set_len(self.committed);
    }

    /// Syncs the log to disk. A failed sync refuses every later `append` and `sync`: Linux may drop
    /// the unsynced lines and tells it only once, and lines written after them would sit behind a hole.
    pub fn sync(&mut self) -> io::Result<()> {
        self.refuse_broken()?;
        let synced = self.log.file.sync_data();
        #[cfg(test)]
        let synced = match mem::take(&mut self.fail_sync) {
            true => Err(io::Error::other("the disk failed")),
            false => synced,
        };
        #[cfg(test)]
        if synced.is_ok() {
            self.synced = self.committed;
        }
        self.broken |= synced.is_err();
        synced
    }

    pub fn images(&self) -> &Arc<ImageStore> {
        &self.images
    }

    /// A killed turn can leave images behind before it writes a message. Older turns remain
    /// forkable, so check the compacted part of the log before removing any file.
    pub fn recover_images(&self, history: &History<LogItem>) -> Result<(), Error> {
        let dir = &self.images.dir;
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Ok(());
        }
        let mut unused = HashSet::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some((number, "png" | "jpeg" | "gif" | "webp")) = name.split_once('.')
                && !number.starts_with('0')
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && number.parse::<u64>().is_ok()
                && entry.file_type()?.is_file()
            {
                unused.insert(name);
            }
        }
        for item in history
            .entries()
            .iter()
            .filter_map(|entry| entry.record.item())
        {
            for name in item.image_files() {
                unused.remove(name);
            }
        }
        if !unused.is_empty()
            && let Some(first) = history.entries().first()
            && matches!(first.record, Record::Compaction(_))
        {
            let (mut reader, _) = LogReader::open(history.paths())?;
            while let Some(peek) = reader.next()? {
                if peek.seq >= first.seq {
                    break;
                }
                reader.visit_images(|name| {
                    unused.remove(&name);
                })?;
            }
        }
        // A torn append that resisted truncation may contain whole message lines.
        if !unused.is_empty()
            && self.log.file.metadata()?.len() == self.committed
            && !history.is_replaced(self)
        {
            for name in unused {
                let _ = fs::remove_file(dir.join(name));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn write_blob(&mut self, bytes: &[u8], extension: &str) -> io::Result<String> {
        let names = self.images.store([(bytes, extension)].into_iter())?;
        Ok(names.into_iter().next().expect("it stored 1 image"))
    }
}

/// A stored image must be a plain file in the thread's own folder.
pub fn open_image(folder: &Path, blob: &str) -> io::Result<File> {
    let refused = || io::Error::from(io::ErrorKind::InvalidInput);
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'.';
    if !blob.bytes().all(is_name) || !fs::symlink_metadata(folder)?.is_dir() {
        return Err(refused());
    }
    let mut options = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let file = options.read(true).open(folder.join(blob))?;
    if !file.metadata()?.is_file() {
        return Err(refused());
    }
    Ok(file)
}

impl Paths {
    pub fn image(&self, name: &str) -> Result<File, Error> {
        let folder = self.blobs();
        open_image(&folder, name).map_err(|error| {
            Error::Missing(format!(
                "cannot read image {}: {error}",
                folder.join(name).display()
            ))
        })
    }
}

/// The images of a session that a process has locked. Only while it has them may it store more.
pub struct ImageStore {
    dir: PathBuf,
    /// The folder of all sessions.
    sessions: PathBuf,
    /// Number of the next image file, found on the first `store`.
    next: Mutex<Option<u64>>,
}

impl ImageStore {
    /// Stores images in the session's folder, synced with their folder entries, and returns the
    /// names of their files, which a log item uses to name them. Each comes with its file type,
    /// such as `png`. A write that fails leaves none of them.
    pub fn store<'i>(
        &self,
        images: impl Iterator<Item = (&'i [u8], &'i str)>,
    ) -> io::Result<Vec<String>> {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        let mut names = Vec::new();
        let write = || {
            for (bytes, extension) in images {
                let number = match *next {
                    Some(number) => number,
                    None => {
                        private_dir(&self.dir)?;
                        // The images folder may be new.
                        sync_dir(&self.sessions)?;
                        last_image_number(&self.dir)? + 1
                    }
                };
                let name = format!("{number}.{extension}");
                let path = self.dir.join(&name);
                let mut file = private_file().write(true).create_new(true).open(path)?;
                // The number is used from here on, so a failed write doesn't block every later image.
                *next = Some(number + 1);
                names.push(name);
                file.write_all(bytes)?;
                file.sync_data()?;
                sync_dir(&self.dir)?;
            }
            Ok(())
        };
        match write() {
            Ok(()) => Ok(names),
            Err(error) => {
                self.remove(&names);
                Err(error)
            }
        }
    }

    /// Deletes images that no log item will name. One that stays only takes space.
    pub fn remove(&self, names: &[String]) {
        for name in names {
            let _ = fs::remove_file(self.dir.join(name));
        }
    }
}

/// The highest number among the image files, or 0.
fn last_image_number(dir: &Path) -> io::Result<u64> {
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

/// More than the start of a line that `start_kind` needs to tell a compaction.
const KIND_MAX: usize = 64;

/// A place in a log: a line start and the number of lines before it.
#[derive(Clone, Copy, Default)]
struct Position {
    offset: u64,
    lines: u64,
    /// The highest sequence number before it.
    last_seq: u64,
}

/// Reads a log one line at a time, for `load` and `fork`, which read it without the lock while
/// another process may append. Holds 1 piece of it, with the current line. Every failure is
/// `Missing` and names the file.
pub(super) struct LogReader {
    path: PathBuf,
    file: File,
    /// What was read from the file last, up to `filled`.
    buffer: Vec<u8>,
    filled: usize,
    /// Where the last line that is whole in `buffer` ends.
    whole: usize,
    /// Where the current line is in `buffer`, newline included. The next one follows it.
    line: Range<usize>,
    /// Where the current line starts.
    start: Position,
    /// Where the next line starts.
    next: Position,
    /// Where a partial last line starts, which stays unread for good.
    limit: u64,
}

impl LogReader {
    /// Opens the log and reads its header.
    pub(super) fn open(paths: &Paths) -> Result<(LogReader, Header), Error> {
        let path = paths.log();
        let file = match once_unlocked(|| File::open(&path)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(missing_log(paths));
            }
            other => other.map_err(|error| unreadable(&path, &error))?,
        };
        LogReader::over(path, file)
    }

    /// Reads the header of the log at `path`, which `file` is at the start of.
    fn over(path: PathBuf, file: File) -> Result<(LogReader, Header), Error> {
        let mut reader = LogReader {
            path,
            file,
            buffer: Vec::new(),
            filled: 0,
            whole: 0,
            line: 0..0,
            start: Position::default(),
            next: Position::default(),
            limit: u64::MAX,
        };
        let header = match reader.read_line()? {
            true => serde_json::from_slice::<Header>(reader.line()).ok(),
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
        loop {
            let peek = match self.peeked() {
                None if !self.read_line()? => return Ok(None),
                None => self.peek()?,
                Some(peek) => peek,
            };
            if peek.seq > self.next.last_seq {
                self.next.last_seq = peek.seq;
                return Ok(Some(peek));
            }
        }
    }

    /// Goes on at the last compaction after here, so loading holds the current history and not every
    /// line of the log. The lines before it only have to be valid. `false` when there is none, and
    /// the next line is the same as before.
    fn skip_compacted(&mut self) -> Result<bool, Error> {
        let first = self.next;
        let start = self
            .last_compaction(first.offset)
            .map_err(|error| unreadable(&self.path, &error))?;
        self.rewind(first)?;
        let Some(start) = start else {
            return Ok(false);
        };
        // The line at `start` counts only when it is whole and has a new number.
        let mut last = None;
        while self.next.offset <= start {
            let place = self.next;
            match self.next()? {
                Some(line) if line.kind == Kind::Compaction => last = Some(place),
                Some(_) => {}
                None => break,
            }
        }
        self.rewind(last.unwrap_or(first))?;
        Ok(last.is_some())
    }

    /// Where the last compaction line that starts at `first` or later does. Reads the end of the log
    /// first. Checks neither the line nor its number. Leaves the reader to `rewind`.
    pub(super) fn last_compaction(&mut self, first: u64) -> io::Result<Option<u64>> {
        let mut end = self.file.metadata()?.len();
        // The system reads ahead only for a reader that goes forward.
        load_ahead(&self.file, first, end.saturating_sub(first) as usize);
        let mut size = LOG_READ_BYTES as u64;
        while end > first {
            let start = end.saturating_sub(size).max(first);
            let found = self.last_compaction_in(start, end)?;
            if found.is_some() {
                return Ok(found);
            }
            end = start;
            size *= 2;
        }
        Ok(None)
    }

    /// `last_compaction` among the lines that start from `start` to before `end`.
    fn last_compaction_in(&mut self, start: u64, end: u64) -> io::Result<Option<u64>> {
        let mut found = None;
        // The byte before tells whether a line starts at `start`, and the kind of the last line may
        // be past `end`.
        let (mut at, stop) = (start - 1, end + KIND_MAX as u64);
        self.file.seek(SeekFrom::Start(at))?;
        self.buffer.clear();
        loop {
            let held = self.buffer.len();
            let more = (stop - at - held as u64).min((LOG_READ_BYTES - held) as u64);
            once_unlocked(|| {
                let left = more - (self.buffer.len() - held) as u64;
                (&self.file).take(left).read_to_end(&mut self.buffer)
            })?;
            let read = (self.buffer.len() - held) as u64;
            let last = read < more || at + self.buffer.len() as u64 == stop;
            // The kind of a line that this piece cuts off is whole in the next one.
            let len = match last {
                true => self.buffer.len(),
                false => LOG_READ_BYTES - KIND_MAX,
            };
            for newline in memchr_iter(b'\n', &self.buffer[..len]) {
                let line = at + newline as u64 + 1;
                if line < end && start_kind(&self.buffer[newline + 1..]) == Some(b"compaction") {
                    found = Some(line);
                }
            }
            if last {
                break;
            }
            self.buffer.drain(..len);
            at += len as u64;
        }
        Ok(found)
    }

    fn peek(&self) -> Result<Peek, Error> {
        if let Some((peek, _)) = Peek::scanned(self.line()) {
            return Ok(peek);
        }
        serde_json::from_slice(self.line()).map_err(|_| self.bad_line())
    }

    /// The line `next` returned, newline included.
    pub(super) fn line(&self) -> &[u8] {
        &self.buffer[self.line.clone()]
    }

    /// The line `next` returned, read whole.
    pub(super) fn entry(&self) -> Result<Entry<&RawValue>, Error> {
        serde_json::from_slice(self.line()).map_err(|_| self.bad_line())
    }

    pub(super) fn visit_images(&self, mut visit: impl FnMut(String)) -> Result<(), Error> {
        if memchr::memmem::find(self.line(), IMAGE_KEY.as_bytes()).is_some() {
            self.entry()?.record.map(|of, item| {
                if matches!(of, Of::Message | Of::Result(_)) {
                    image_names(item.get()).into_iter().for_each(&mut visit);
                }
            });
        }
        Ok(())
    }

    /// Goes back to `to`, as if no line had been read since. Frees a buffer that grew for a long
    /// line.
    fn rewind(&mut self, to: Position) -> Result<(), Error> {
        self.file
            .seek(SeekFrom::Start(to.offset))
            .map_err(|error| unreadable(&self.path, &error))?;
        self.buffer.clear();
        self.buffer.shrink_to(LOG_READ_BYTES);
        (self.start, self.next, self.limit) = (to, to, u64::MAX);
        (self.filled, self.whole, self.line) = (0, 0, 0..0);
        Ok(())
    }

    /// Reads one whole line into `line`. `false` at the end of the file and at a partial last line.
    fn read_line(&mut self) -> Result<bool, Error> {
        if self.next.offset >= self.limit {
            return Ok(false);
        }
        self.line.start = self.line.end;
        while self.line.end >= self.whole {
            self.line.end = self.filled;
            let read = self.fill();
            if read.map_err(|error| unreadable(&self.path, &error))? == 0 {
                self.limit = self.next.offset;
                return Ok(false);
            }
        }
        let mut unread = &self.buffer[self.line.end..self.whole];
        self.line.end += unread.skip_until(b'\n').expect("memory reads");
        if self.line.len() > limits::LOG_LINE_MAX_BYTES {
            return Err(bad(&self.path, "has a line that is too long"));
        }
        self.took_line();
        Ok(true)
    }

    /// `read_line` for a line that is in `buffer` whole and that `Body::scanned` reads.
    fn scanned<B: Body>(&mut self) -> Option<Entry<B>> {
        let unread = self.buffer.get(self.line.end..self.whole)?;
        let (entry, len) = B::scanned(unread, self.next.offset)?;
        self.line = self.line.end..self.line.end + len;
        self.took_line();
        Some(entry)
    }

    /// `read_line` and `peek` for a line that is in `buffer` whole and that `Peek::scanned` reads.
    fn peeked(&mut self) -> Option<Peek> {
        let unread = self.buffer.get(self.line.end..self.whole)?;
        let (peek, len) = Peek::scanned(unread)?;
        self.line = self.line.end..self.line.end + len;
        self.took_line();
        Some(peek)
    }

    /// `line` is a new one.
    fn took_line(&mut self) {
        self.start = self.next;
        self.next = Position {
            offset: self.next.offset + self.line.len() as u64,
            lines: self.next.lines + 1,
            last_seq: self.next.last_seq,
        };
    }

    /// Reads on in the file, behind the start of a line in `line`, which it moves to the front of
    /// `buffer`. Returns how many bytes, 0 at the end of the file.
    fn fill(&mut self) -> io::Result<usize> {
        // A move onto itself would copy a long line for every piece of it.
        if self.line.start > 0 {
            self.buffer.copy_within(self.line.clone(), 0);
            self.filled = self.line.len();
            self.line = 0..self.filled;
        }
        if self.filled == self.buffer.len() {
            // The capacity doubles, but only what a read fills takes memory.
            self.buffer.resize(self.filled + LOG_READ_BYTES, 0);
        }
        // The start of the next line moves to the front, so no more than a piece.
        let end = self.buffer.len().min(self.filled + LOG_READ_BYTES);
        let read = loop {
            match once_unlocked(|| self.file.read(&mut self.buffer[self.filled..end])) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read?,
            }
        };
        let last = memrchr(b'\n', &self.buffer[self.filled..][..read]);
        self.whole = self.filled + last.map_or(0, |newline| newline + 1);
        self.filled += read;
        Ok(read)
    }

    fn bad_line(&self) -> Error {
        let number = self.next.lines;
        bad(&self.path, &format!("line {number} is not a valid record"))
    }
}

/// Reads a whole log from its first record on, for `session/load`, also what lies before a compaction.
pub struct Records(LogReader);

impl Records {
    pub fn open(paths: &Paths) -> Result<Records, Error> {
        LogReader::open(paths).map(|(reader, _)| Records(reader))
    }

    /// How many turns the log has from a cielR that did not note in it what the user asked for and when
    /// a turn ended. `usize::MAX` when such a one wrote the whole log.
    pub fn old_turns(paths: &Paths) -> Result<usize, Error> {
        let (mut reader, _) = LogReader::open(paths)?;
        let mut turns = 0;
        while reader.read_line()? {
            match start_kind(reader.line()) {
                Some(b"asked") => return Ok(turns),
                Some(b"turn_end") if ended_at(reader.line()).is_some() => return Ok(turns),
                Some(b"turn_end") => turns += 1,
                _ => {}
            }
        }
        Ok(usize::MAX)
    }

    /// What `keep` keeps of the next entries, up to the first past `bytes` of the log. None at its
    /// end. Leaves out a record this version cannot read.
    pub fn read(
        &mut self,
        bytes: usize,
        keep: impl Fn(Record<&RawValue>) -> Option<Record>,
    ) -> Result<Vec<Entry>, Error> {
        let (mut entries, mut read) = (Vec::new(), 0);
        while read < bytes && self.0.next()?.is_some() {
            let entry = serde_json::from_slice::<Entry<&RawValue>>(self.0.line());
            let Ok(Entry { seq, record }) = entry else {
                continue;
            };
            if let Some(record) = keep(record) {
                entries.push(Entry { seq, record });
                read += self.0.line().len();
            }
        }
        Ok(entries)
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

pub fn unreadable(path: &Path, error: &io::Error) -> Error {
    Error::Missing(format!(
        "cannot read session log {}: {error}",
        path.display()
    ))
}

fn bad(path: &Path, what: &str) -> Error {
    Error::Missing(format!("session log {} {what}", path.display()))
}
