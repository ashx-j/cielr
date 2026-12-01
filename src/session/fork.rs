//! `session/fork`: a new session's log copied from another's, up to a finished turn.

use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use super::history::{History, InterruptedResult, Scanned, write_new_log};
use super::record::{Header, Line, Record};
use super::{Error, Paths, ignore_missing, private_dir};

/// Which of the source's lines a fork copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkCopy {
    /// Every line: native routes, where the log is the model's history.
    History,
    /// Only `turn_end` lines: the Claude route, where Claude Code keeps the history and a
    /// `turn_end` says where in it a turn ended.
    TurnEnds,
}

/// Writes the log of `header.session_id` as a fork of `source` and loads it. Reads the
/// source without its lock, so the source may be open in another process mid-turn.
///
/// The fork holds the source's lines up to the `turn_end` of `turn`, or of the source's last
/// finished turn when `turn` is `None`, so a half-written turn never enters it. The source's
/// images are hard-linked into the fork's folder, or copied where linking fails. Fails with
/// `Missing` when the source has no readable log or no turn `turn`. A failed fork leaves no
/// files behind and the source unchanged.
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
    let scanned = Scanned::read(&from)?;

    let mut lines: Vec<&[u8]> = Vec::new();
    // How many of `lines` end with the turn the fork starts from.
    let mut end = None;
    scanned.for_each(|line, entry| {
        let turn_end = match &entry.record {
            Record::TurnEnd(turn_end) => Some(turn_end),
            _ => None,
        };
        if copy == ForkCopy::History || turn_end.is_some() {
            lines.push(line);
        }
        match (turn_end, turn) {
            (Some(found), Some(wanted)) if found.turn_id == wanted => {
                end = Some(lines.len());
                ControlFlow::Break(())
            }
            (Some(_), None) => {
                end = Some(lines.len());
                ControlFlow::Continue(())
            }
            _ => ControlFlow::Continue(()),
        }
    })?;
    if let (None, Some(turn)) = (end, turn) {
        return Err(Error::Missing(format!(
            "turn {turn} is not in session log {}",
            from.log().display()
        )));
    }
    lines.truncate(end.unwrap_or(0));

    let written =
        link_blobs(&from, &to).and_then(|()| write_new_log(&to, &Line::header(&header), &lines));
    if let Err(error) = written {
        let _ = fs::remove_dir_all(to.blobs());
        return Err(Error::Io(error));
    }
    History::load(home, &header.session_id, interrupted)
}

/// Hard-links every image of `from` into the folder of `to`, or copies it where the file
/// system cannot link.
fn link_blobs(from: &Paths, to: &Paths) -> io::Result<()> {
    let entries = match fs::read_dir(from.blobs()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    private_dir(&to.blobs())?;
    for entry in entries {
        let entry = entry?;
        let target = to.blobs().join(entry.file_name());
        ignore_missing(fs::remove_file(&target))?;
        if fs::hard_link(entry.path(), &target).is_err() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
