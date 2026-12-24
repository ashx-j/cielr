//! A command's output: the file that holds it, and how its end is shown to the model. `bash`
//! keeps the end in memory while the command runs. A background command, which may run for
//! hours, keeps only what no longer fits in the file (`background`).

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use memchr::{memchr_iter, memrchr};
use tokio::io::AsyncWriteExt;

use super::truncate::{self, format_size};
use crate::limits::{COMMAND_OUTPUT_MAX_BYTES, TOOL_RESULT_MAX_BYTES, TOOL_RESULT_MAX_LINES};
use crate::session;
use crate::tasks;

/// The end of an output a result is made from.
pub const TAIL_BYTES: usize = 2 * TOOL_RESULT_MAX_BYTES;

/// The output file of one command, which takes `COMMAND_OUTPUT_MAX_BYTES`.
pub struct OutputFile {
    file: tokio::fs::File,
    pub saved: u64,
    full: bool,
}

impl OutputFile {
    /// Makes `dir` (mode 0700) and opens the file at `path` (mode 0600).
    pub async fn open(dir: &Path, path: &Path) -> Result<OutputFile, String> {
        let fail = |e: io::Error| format!("Could not create {}: {e}", path.display());
        let (dir, path) = (dir.to_owned(), path.to_owned());
        let open = move || {
            session::private_dir(&dir)?;
            let mut options = session::private_file();
            options.write(true).create(true).truncate(true).open(path)
        };
        let file = tasks::spawn_blocking(open)
            .await
            .map_err(|e| fail(e.into()))?
            .map_err(fail)?;
        Ok(OutputFile {
            file: file.into(),
            saved: 0,
            full: false,
        })
    }

    /// Writes what still fits of `bytes` and returns the rest. After a failed write, as on a
    /// full disk, the file takes nothing more.
    pub async fn save<'b>(&mut self, bytes: &'b [u8]) -> &'b [u8] {
        if self.full {
            return bytes;
        }
        let room = COMMAND_OUTPUT_MAX_BYTES - self.saved;
        let (keep, rest) = bytes.split_at(bytes.len().min(room as usize));
        let written = match self.file.write_all(keep).await {
            Ok(()) => self.file.flush().await,
            Err(error) => Err(error),
        };
        if written.is_err() {
            self.full = true;
            return bytes;
        }
        self.saved += keep.len() as u64;
        self.full = !rest.is_empty();
        rest
    }
}

/// Adds `bytes` to the end of an output kept in memory.
pub fn push_tail(tail: &mut VecDeque<u8>, bytes: &[u8]) {
    tail.extend(bytes);
    if tail.len() > TAIL_BYTES {
        tail.drain(..tail.len() - TAIL_BYTES);
    }
}

/// The last `max` bytes of an output whose first `saved` bytes are in the file at `path` and
/// whose later ones end in `unsaved`. Blocks. A file that cannot be read gives only the latter.
pub fn last_bytes(path: &Path, saved: u64, unsaved: &[u8], max: usize) -> Vec<u8> {
    let unsaved = &unsaved[unsaved.len().saturating_sub(max)..];
    let from_file = saved.min((max - unsaved.len()) as u64);
    let mut bytes = Vec::with_capacity(from_file as usize + unsaved.len());
    let read = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(saved - from_file))?;
        file.take(from_file).read_to_end(&mut bytes)
    });
    if read.is_err() {
        bytes.clear();
    }
    bytes.extend(unsaved);
    bytes
}

/// What the notices of a cut output say, counted as the output comes.
#[derive(Debug, Clone, Default)]
pub struct Counts {
    pub total: u64,
    newlines: u64,
    ends_with_newline: bool,
    /// Bytes of the line not yet ended by a newline.
    open_line: u64,
    /// Bytes of the line the last newline ended.
    ended_line: u64,
}

impl Counts {
    pub fn add(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.newlines += memchr_iter(b'\n', bytes).count() as u64;
        self.ends_with_newline = bytes.last() == Some(&b'\n');
        match memrchr(b'\n', bytes) {
            Some(last) => {
                self.ended_line = match memrchr(b'\n', &bytes[..last]) {
                    Some(before) => (last - before - 1) as u64,
                    None => self.open_line + last as u64,
                };
                self.open_line = (bytes.len() - last - 1) as u64;
            }
            None => self.open_line += bytes.len() as u64,
        }
    }

    /// The end of the output from its last `TAIL_BYTES`, without its final newline, and whether
    /// anything was cut. A cut one names the file at `path`.
    pub fn show(&self, tail: &[u8], path: &Path) -> (String, bool) {
        // When older output fell out of `tail`, start at the first whole line kept. When the
        // last line alone fills it, only its final newline (if any) is in the tail, and the
        // whole tail is kept: the result shows only its last `TOOL_RESULT_MAX_BYTES`.
        let lost_front = self.total > tail.len() as u64;
        let start = if lost_front {
            let body = &tail[..tail.len().saturating_sub(self.ends_with_newline.into())];
            body.iter()
                .position(|&b| b == b'\n')
                .map_or(0, |newline| newline + 1)
        } else {
            0
        };
        let decoded = String::from_utf8_lossy(&tail[start..]);
        let cut = truncate::tail(&decoded, TOOL_RESULT_MAX_LINES, TOOL_RESULT_MAX_BYTES);
        let total_lines = self.newlines + u64::from(self.total > 0 && !self.ends_with_newline);

        let mut text = cut.text.strip_suffix('\n').unwrap_or(cut.text).to_owned();
        if !cut.truncated && !lost_front {
            return (text, false);
        }
        let shown = path.display();
        let first = total_lines + 1 - cut.output_lines as u64;
        let notice = if cut.last_line_partial {
            let line = if self.ends_with_newline {
                self.ended_line
            } else {
                self.open_line
            };
            format!(
                "[Showing last {} of line {total_lines} (line is {}). Full output: {shown}]",
                format_size(cut.text.len()),
                format_size(line as usize)
            )
        } else if cut.by_bytes || (lost_front && !cut.truncated) {
            format!(
                "[Showing lines {first}-{total_lines} of {total_lines} ({} limit). Full output: {shown}]",
                format_size(TOOL_RESULT_MAX_BYTES)
            )
        } else {
            format!("[Showing lines {first}-{total_lines} of {total_lines}. Full output: {shown}]")
        };
        text.push_str("\n\n");
        text.push_str(&notice);
        if self.total > COMMAND_OUTPUT_MAX_BYTES {
            text.push_str(&format!(
                "\n[The file holds the first {} only.]",
                format_size(COMMAND_OUTPUT_MAX_BYTES as usize)
            ));
        }
        (text, true)
    }
}
