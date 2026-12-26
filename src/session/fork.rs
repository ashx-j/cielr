//! `session/fork`: a new session's log copied from another's, up to a finished turn.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use serde_json::value::RawValue;

use super::history::{History, InterruptedResult, LogReader, write_new_log};
use super::record::{Body, Header, Kind, Line, Record};
use super::{Error, Paths, ignore_missing, private_dir, prune, sync_dir};

/// Where a fork may start, and what becomes of the `config` lines after that turn.
pub enum ForkCopy<'a> {
    /// The native routes, where the log is the model's history: any turn. A fork from the last
    /// finished turn holds those lines, the settings the source has now.
    History,
    /// The Claude route: a turn since the last compaction, because Claude Code cannot go back past
    /// one. Nor can a fork of the fork. Those lines are about the Claude Code session the source
    /// went on in, so the engine gets their bodies here and the fork holds none.
    SinceCompaction(&'a mut Vec<Box<RawValue>>),
}

/// Writes the log of `header.session_id` as a fork of `source` and loads it. Reads the
/// source line by line without its lock, so the source may be open in another process
/// mid-turn.
///
/// The fork holds the source's lines up to the `turn_end` of `turn`, or of the source's last
/// finished turn when `turn` is `None`, so a half-written turn never enters it. The `changed`
/// lines after it follow, since the files stay as the later turns left them. `ForkCopy` says what
/// becomes of the `config` lines after it. The images the fork's lines name are hard-linked into its
/// folder, or copied where linking fails. The source's shell output (`<id>.out/`) is not: the fork inherits no command.
///
/// Fails with `NoTurn` when the source has no turn `turn`, or with `ForkCopy::SinceCompaction` when a
/// compaction follows the turn. Fails with `Missing` when the source has no readable log, or a
/// file cannot be read, linked or written. Both name the file. A failed fork leaves no files behind and the source
/// unchanged. The engine deletes the header-only log of the `session/new` the fork replaces,
/// with `prune::delete`.
pub fn fork<B: Body>(
    home: &Path,
    source: &str,
    header: Header,
    turn: Option<&str>,
    copy: ForkCopy<'_>,
    interrupted: InterruptedResult,
) -> Result<History<B>, Error> {
    let from = Paths::new(home, source)?;
    let to = Paths::new(home, &header.session_id)?;
    let (reader, _) = LogReader::open(&from)?;
    // A failed `write_new_log` leaves no log. A load can fail on a copied line that the
    // source's own load skipped, one before the source's last compaction.
    let forked = write_fork(reader, &from, &to, &header, turn, copy).and_then(|()| {
        History::load(home, &header.session_id, interrupted).inspect_err(|_| {
            let _ = fs::remove_file(to.log());
        })
    });
    forked.map_err(|error| {
        let _ = fs::remove_dir_all(to.blobs());
        unwritten(&to, error)
    })
}

/// Writes the log of `to` with what the fork holds of `from`'s, and its images.
fn write_fork(
    mut reader: LogReader,
    from: &Paths,
    to: &Paths,
    header: &Header,
    turn: Option<&str>,
    copy: ForkCopy<'_>,
) -> Result<(), Error> {
    let header_line = Line::header(header);
    write_new_log(to, &header_line, |file| {
        let mut images = HashSet::new();
        let (kept, after) = copy_lines(&mut reader, file, turn, copy, from, &mut images)?;
        file.set_len(header_line.0.len() as u64 + kept)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(&after)?;
        // Before the log is renamed into place, so a fork's log never names a missing image.
        link_blobs(from, to, &images)
    })
}

/// `error` of a fork that failed, with the name of its log.
fn unwritten(to: &Paths, error: Error) -> Error {
    match error {
        Error::Io(error) => Error::Missing(format!(
            "cannot write the fork's log {}: {error}",
            to.log().display()
        )),
        other => other,
    }
}

/// Appends the engine's own `records` to the fork `history`, which `fork` just made. When that
/// fails, or they already did, no file of the fork stays.
pub fn finish<B: Body>(
    home: &Path,
    mut history: History<B>,
    records: Result<Vec<Record>, Error>,
) -> Result<History<B>, Error> {
    let written = records.and_then(|records| {
        if records.is_empty() {
            return Ok(());
        }
        let mut writer = history.lock()?;
        writer.append_all(&mut history, records)?;
        writer.sync()?;
        history.unlock(writer);
        Ok(())
    });
    let Err(error) = written else {
        return Ok(history);
    };
    let paths = history.paths().clone();
    drop(history);
    undo(home, paths.id());
    Err(unwritten(&paths, error))
}

/// Deletes the files of a fork that failed. Nothing may have its log open.
pub fn undo(home: &Path, id: &str) {
    let _ = prune::delete(home, id);
}

/// Whether a thread that `history` was forked from was compacted after the last turn they share.
/// Also `true` when its log is gone, since nobody can tell then. Reads the logs without a lock.
pub fn source_compacted(home: &Path, history: &History) -> bool {
    let turns = history
        .entries()
        .iter()
        .filter_map(|entry| match &entry.record {
            Record::TurnEnd(end) => Some(end.turn_id.as_str()),
            _ => None,
        });
    let turns: Vec<&str> = turns.collect();
    let mut parent = history.header().parent.clone();
    while let Some(id) = parent {
        match compacted_since(home, &id, &turns) {
            Ok((false, next)) => parent = next,
            Ok((true, _)) | Err(_) => return true,
        }
    }
    false
}

/// Whether session `id` was compacted after the last of `turns` in its log, and its own parent.
fn compacted_since(home: &Path, id: &str, turns: &[&str]) -> Result<(bool, Option<String>), Error> {
    let (mut reader, header) = LogReader::open(&Paths::new(home, id)?)?;
    let (mut shared, mut compacted) = (false, false);
    while let Some(peek) = reader.next()? {
        match peek.kind {
            Kind::Compaction => compacted = shared,
            Kind::TurnEnd => {
                if let Record::TurnEnd(end) = reader.entry()?.record
                    && turns.contains(&end.turn_id.as_str())
                {
                    (shared, compacted) = (true, false);
                }
            }
            Kind::Config | Kind::Changed | Kind::Other => {}
        }
    }
    Ok((compacted, header.parent))
}

/// Appends the source's lines to `file` and returns how many bytes of them the fork keeps:
/// those up to the end of the turn it starts from. Then the lines it takes from after that turn.
/// `images` gets the image files the kept lines name.
fn copy_lines(
    reader: &mut LogReader,
    file: &mut File,
    turn: Option<&str>,
    copy: ForkCopy<'_>,
    from: &Paths,
    images: &mut HashSet<String>,
) -> Result<(u64, Vec<u8>), Error> {
    let mut later = match copy {
        ForkCopy::History => None,
        ForkCopy::SinceCompaction(later) => Some(later),
    };
    let mut out = BufWriter::new(file);
    let mut written = 0;
    let mut kept = None;
    // A compaction came after the kept turn's end.
    let mut compacted = false;
    // The named turn ended.
    let mut found = false;
    let mut after = Vec::new();
    let mut unfinished = Vec::new();
    while let Some(peek) = reader.next()? {
        if peek.kind == Kind::Changed {
            after.extend_from_slice(reader.line());
        }
        // Without a finished turn the fork has no history these could be about.
        if peek.kind == Kind::Config && kept.is_some() {
            match &mut later {
                Some(later) => later.extend(match reader.entry()?.record {
                    Record::Config(body) => Some(body),
                    _ => None,
                }),
                None if !found => after.extend_from_slice(reader.line()),
                None => {}
            }
        }
        if found {
            if peek.kind == Kind::Compaction && later.is_some() {
                compacted = true;
                break;
            }
            continue;
        }
        out.write_all(reader.line())?;
        written += reader.line().len() as u64;
        unfinished.extend(images_in(reader.line()));
        match peek.kind {
            Kind::Compaction => compacted = true,
            Kind::TurnEnd => {
                let Record::TurnEnd(end) = reader.entry()?.record else {
                    unreachable!("a turn_end line reads as a turn end");
                };
                if turn.is_none_or(|wanted| end.turn_id == wanted) {
                    kept = Some(written);
                    images.extend(unfinished.drain(..));
                    compacted = false;
                    found = turn.is_some();
                    after.clear();
                    if let Some(later) = &mut later {
                        later.clear();
                    }
                }
            }
            Kind::Config | Kind::Changed | Kind::Other => {}
        }
    }
    out.flush()?;
    let log = from.log();
    if let (false, Some(turn)) = (found, turn) {
        return Err(Error::NoTurn(format!(
            "turn {turn} is not in session log {}",
            log.display()
        )));
    }
    if later.is_some() && compacted {
        let turn = turn.map_or("the last finished turn".to_owned(), |turn| {
            format!("turn {turn}")
        });
        return Err(Error::NoTurn(format!(
            "{turn} is older than the last compaction in session log {}",
            log.display()
        )));
    }
    Ok((kept.unwrap_or(0), after))
}

/// The image files a line of a log names. A text that holds the same has its quotes escaped.
fn images_in(line: &[u8]) -> Vec<String> {
    let line = str::from_utf8(line).unwrap_or_default();
    let after = line.split("\"blob\":\"").skip(1);
    let names = after.filter_map(|rest| rest.split_once('"'));
    names.map(|(name, _)| name.to_owned()).collect()
}

/// Hard-links the `images` of `from` into the folder of `to`, or copies it where the file
/// system cannot link, then syncs the folder.
fn link_blobs(from: &Paths, to: &Paths, images: &HashSet<String>) -> Result<(), Error> {
    if images.is_empty() {
        return Ok(());
    }
    let source = from.blobs();
    let failed = |path: &Path, error: io::Error| {
        Error::Missing(format!("cannot link image {}: {error}", path.display()))
    };
    let entries = match fs::read_dir(&source) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other.map_err(|error| failed(&source, error))?,
    };
    private_dir(&to.blobs()).map_err(|error| failed(&to.blobs(), error))?;
    for entry in entries {
        let entry = entry.map_err(|error| failed(&source, error))?;
        if !(entry.file_name().to_str()).is_some_and(|name| images.contains(name)) {
            continue;
        }
        let path = entry.path();
        let target = to.blobs().join(entry.file_name());
        let linked = ignore_missing(fs::remove_file(&target)).and_then(|()| {
            if fs::hard_link(&path, &target).is_err() {
                fs::copy(&path, &target)?;
            }
            Ok(())
        });
        linked.map_err(|error| failed(&path, error))?;
    }
    sync_dir(&to.blobs()).map_err(|error| failed(&to.blobs(), error))
}
