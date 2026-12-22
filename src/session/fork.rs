//! `session/fork`: a new session's log copied from another's, up to a finished turn.

use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use super::history::{History, InterruptedResult, LogReader, write_new_log};
use super::record::{Header, Kind, Line, Record};
use super::{Error, Paths, ignore_missing, private_dir, sync_dir};

/// Which of the source's lines a fork copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkCopy {
    /// Every line: native routes, where the log is the model's history.
    History,
    /// Only `turn_end` and `compaction` lines: the Claude route, where Claude Code keeps the
    /// history and a `turn_end` says where in it a turn ended. Claude Code cannot fork from a
    /// turn older than its last compaction, so neither can this copy, nor a fork of it.
    TurnEnds,
}

/// Writes the log of `header.session_id` as a fork of `source` and loads it. Reads the
/// source line by line without its lock, so the source may be open in another process
/// mid-turn.
///
/// The fork holds the source's lines up to the `turn_end` of `turn`, or of the source's last
/// finished turn when `turn` is `None`, so a half-written turn never enters it. The `changed`
/// lines after it follow, since the files stay as the later turns left them. A fork from the last
/// finished turn also holds the `config` lines after it, the settings the source has now. The
/// source's images are hard-linked into the fork's folder, or copied where linking fails. Its
/// shell output (`<id>.out/`) is not: the fork inherits no command.
///
/// Fails with `NoTurn` when the source has no turn `turn`, or with `ForkCopy::TurnEnds` when a
/// compaction follows the turn. Fails with `Missing` when the source has no readable log, or a
/// file cannot be read, linked or written. Both name the file. A failed fork leaves no files behind and the source
/// unchanged. The engine deletes the header-only log of the `session/new` the fork replaces,
/// with `prune::delete`.
pub fn fork(
    home: &Path,
    source: &str,
    header: Header,
    turn: Option<&str>,
    copy: ForkCopy,
    interrupted: InterruptedResult,
) -> Result<History, Error> {
    let from = Paths::new(home, source)?;
    let to = Paths::new(home, &header.session_id)?;
    let (mut reader, _) = LogReader::open(&from)?;
    let header_line = Line::header(&header);
    let written = write_new_log(&to, &header_line, |file| {
        let (kept, after) = copy_lines(&mut reader, file, turn, copy, &from)?;
        file.set_len(header_line.0.len() as u64 + kept)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(&after)?;
        // Before the log is renamed into place, so a fork's log never names a missing image.
        link_blobs(&from, &to)
    });
    // A failed `write_new_log` leaves no log. A load can fail on a copied line that the
    // source's own load skipped, one before the source's last compaction.
    let forked = written.and_then(|()| {
        History::load(home, &header.session_id, interrupted).inspect_err(|_| {
            let _ = fs::remove_file(to.log());
        })
    });
    forked.map_err(|error| {
        let _ = fs::remove_dir_all(to.blobs());
        match error {
            Error::Io(error) => Error::Missing(format!(
                "cannot write the fork's log {}: {error}",
                to.log().display()
            )),
            other => other,
        }
    })
}

/// Appends the lines the fork copies to `file` and returns how many bytes of them it keeps:
/// those up to the end of the turn it starts from. Then the `changed` and `config`
/// lines it takes from after that turn.
fn copy_lines(
    reader: &mut LogReader,
    file: &mut File,
    turn: Option<&str>,
    copy: ForkCopy,
    from: &Paths,
) -> Result<(u64, Vec<u8>), Error> {
    let mut out = BufWriter::new(file);
    let mut written = 0;
    let mut kept = None;
    // A compaction came after the kept turn's end.
    let mut compacted = false;
    // The named turn ended. Of later lines only a compaction and `changed` lines count.
    let mut found = false;
    let mut after = Vec::new();
    while let Some(peek) = reader.next()? {
        if copy == ForkCopy::History && peek.kind == Kind::Changed {
            after.extend_from_slice(reader.line());
        }
        if found {
            if peek.kind == Kind::Compaction && copy == ForkCopy::TurnEnds {
                compacted = true;
                break;
            }
            continue;
        }
        if copy == ForkCopy::TurnEnds
            && matches!(peek.kind, Kind::Config | Kind::Changed | Kind::Other)
        {
            continue;
        }
        out.write_all(reader.line())?;
        written += reader.line().len() as u64;
        match peek.kind {
            Kind::Compaction => compacted = true,
            Kind::TurnEnd => {
                let Record::TurnEnd(end) = reader.entry()?.record else {
                    unreachable!("a turn_end line reads as a turn end");
                };
                if turn.is_none_or(|wanted| end.turn_id == wanted) {
                    kept = Some(written);
                    compacted = false;
                    found = turn.is_some();
                    after.clear();
                }
            }
            // Without a finished turn the fork has no history these could be about.
            Kind::Config if kept.is_some() => after.extend_from_slice(reader.line()),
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
    if copy == ForkCopy::TurnEnds && compacted {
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

/// Hard-links every image of `from` into the folder of `to`, or copies it where the file
/// system cannot link, then syncs the folder.
fn link_blobs(from: &Paths, to: &Paths) -> Result<(), Error> {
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
