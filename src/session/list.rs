//! The list of threads for `session/list`. It reads the start of a log, up to the first message, and
//! its end, for the time of the last turn.

use std::cmp::Reverse;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::value::RawValue;

use super::record::{Entry, Header, LOG_VERSION, Record, ended_at, milliseconds, start_kind};
use super::{Paths, sessions_dir};
use crate::limits::{SESSION_END_READ_BYTES, SESSION_TITLE_MAX_CHARS, SESSIONS_PAGE};

/// One thread that holds a message.
#[derive(Debug)]
pub struct Row {
    pub id: String,
    pub cwd: String,
    /// The start of the first message. `None` when the user typed no text in it.
    pub title: Option<String>,
    /// When its last turn ended, in milliseconds since 1970.
    pub changed: u64,
}

#[derive(Debug)]
pub struct Page {
    pub rows: Vec<Row>,
    /// The `Cursor` of the next page, if there is one.
    pub next: Option<String>,
}

/// A place in the list: right after this thread. The newest change comes first.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    changed: Reverse<u64>,
    id: String,
}

impl Cursor {
    /// Reads what `text` made. `None` for any other text.
    pub fn parse(text: &str) -> Option<Cursor> {
        let (changed, id) = text.split_once('-')?;
        Paths::new(Path::new(""), id).ok()?;
        Some(Cursor {
            changed: Reverse(changed.parse().ok()?),
            id: id.to_owned(),
        })
    }

    fn text(&self) -> String {
        format!("{}-{}", self.changed.0, self.id)
    }
}

/// A page of the threads of `route`, those in the folder `cwd` when it is given. Blocks.
pub fn list(
    home: &Path,
    route: &str,
    cwd: Option<&Path>,
    after: Option<&Cursor>,
) -> io::Result<Page> {
    let entries = match fs::read_dir(sessions_dir(home)) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Page {
                rows: Vec::new(),
                next: None,
            });
        }
        entries => entries?,
    };
    let mut threads = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".jsonl")) else {
            continue;
        };
        // Another process may delete it now.
        let Some((changed, header)) = Paths::new(home, id)
            .ok()
            .and_then(|paths| read_ends(&paths.log()).ok().flatten())
        else {
            continue;
        };
        let place = Cursor {
            changed: Reverse(changed),
            id: id.to_owned(),
        };
        let other_folder = cwd.is_some_and(|cwd| cwd != Path::new(&header.cwd));
        if header.route == route && !other_folder && after.is_none_or(|after| place > *after) {
            threads.push((place, header.cwd));
        }
    }
    threads.sort_unstable();
    let mut rows: Vec<Row> = Vec::new();
    let mut last = None;
    for (place, cwd) in threads {
        let log = Paths::new(home, &place.id).map(|paths| paths.log());
        let Some(title) = log.ok().and_then(|log| first_message(&log).ok().flatten()) else {
            continue;
        };
        if rows.len() == SESSIONS_PAGE {
            let next = last.as_ref().map(Cursor::text);
            return Ok(Page { rows, next });
        }
        rows.push(Row {
            id: place.id.clone(),
            cwd,
            title: title.0,
            changed: place.changed.0,
        });
        last = Some(place);
    }
    Ok(Page { rows, next: None })
}

/// When the thread in `log` last changed, and its header. `None` for a log this version cannot read.
fn read_ends(log: &Path) -> io::Result<Option<(u64, Header)>> {
    let file = File::open(log)?;
    let meta = file.metadata()?;
    let mut reader = BufReader::with_capacity(1024, file);
    let mut line = Vec::new();
    // Damage can leave a log without a newline.
    (reader.by_ref().take(SESSION_END_READ_BYTES)).read_until(b'\n', &mut line)?;
    let header = serde_json::from_slice::<Header>(&line).ok();
    let Some(header) = header.filter(|header| header.version == LOG_VERSION) else {
        return Ok(None);
    };
    let mut file = reader.into_inner();
    file.seek(SeekFrom::Start(
        meta.len().saturating_sub(SESSION_END_READ_BYTES),
    ))?;
    let mut end = Vec::new();
    file.take(SESSION_END_READ_BYTES).read_to_end(&mut end)?;
    let ended = (end.rsplit(|byte| *byte == b'\n'))
        .find(|line| start_kind(line) == Some(b"turn_end"))
        .and_then(ended_at);
    // An older cielR did not write it. Opening a thread changes this one.
    let changed = match ended {
        Some(ended) => ended,
        None => milliseconds(meta.modified()?),
    };
    Ok(Some((changed, header)))
}

struct Title(Option<String>);

/// What the user typed in the first message of the thread in `log`. `None` when it holds no message.
fn first_message(log: &Path) -> io::Result<Option<Title>> {
    let mut reader = BufReader::new(File::open(log)?);
    let mut line = Vec::new();
    let mut found = false;
    loop {
        line.clear();
        reader
            .by_ref()
            .take(LINE_START_BYTES)
            .read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(found.then_some(Title(None)));
        }
        match start_kind(&line) {
            // The environment too, which comes with the first message.
            Some(b"user" | b"held") => found = true,
            Some(b"asked") => {
                if !line.ends_with(b"\n") {
                    reader.read_until(b'\n', &mut line)?;
                }
                return Ok(Some(Title(title(&line))));
            }
            None | Some(b"prefix" | b"config" | b"tools_offered") => {}
            Some(_) if found => return Ok(Some(Title(None))),
            // A prompt that failed before the model answered leaves no message, but the end of its turn.
            Some(_) => {}
        }
        if !line.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
        }
    }
}

/// Enough of a line for its kind.
const LINE_START_BYTES: u64 = 64;

/// The first line of the text the user typed, in the `asked` record `line`, cut to
/// `SESSION_TITLE_MAX_CHARS`.
fn title(line: &[u8]) -> Option<String> {
    let entry: Entry<&RawValue> = serde_json::from_slice(line).ok()?;
    let Record::Asked(asked) = entry.record else {
        return None;
    };
    let text = asked.typed?;
    let text = text.trim().lines().next()?.trim_end();
    let mut title: String = text.chars().take(SESSION_TITLE_MAX_CHARS).collect();
    if title.len() < text.len() {
        title.push('…');
    }
    Some(title)
}
