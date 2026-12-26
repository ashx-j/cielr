//! A command's output: the file that holds it, and how its end is shown to the model. `bash`
//! keeps the end in memory while the command runs. A background command, which may run for
//! hours, keeps only what no longer fits in the file (`background`).

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use memchr::{memchr_iter, memrchr};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};

use super::truncate::{self, format_size};
use crate::limits::{COMMAND_OUTPUT_MAX_BYTES, TOOL_RESULT_MAX_BYTES, TOOL_RESULT_MAX_LINES};
use crate::{proc, session};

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
        let file = tokio::task::spawn_blocking(open)
            .await
            .map_err(|e| fail(e.into()))?
            .map_err(fail)?;
        Ok(OutputFile {
            file: file.into(),
            saved: 0,
            full: false,
        })
    }

    /// Writes what still fits of `bytes` and returns the rest. After a failed write, as on a full
    /// disk or when the system has no room for a thread, the file takes nothing more.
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

/// Which pipe gives the next bytes when both have some.
#[derive(Clone, Copy, PartialEq)]
pub enum Order {
    StdoutFirst,
    InTurns,
}

/// A command's output pipes, read with 1 buffer.
pub struct Pipes {
    stdout: Option<proc::Stdout>,
    stderr: Option<proc::Stderr>,
    order: Order,
    stderr_first: bool,
    buffer: Vec<u8>,
}

impl Pipes {
    /// The pipes of `child`, read up to `size` bytes at once.
    pub fn of(child: &mut proc::Child, size: usize, order: Order) -> Pipes {
        Pipes {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            order,
            stderr_first: false,
            buffer: vec![0; size],
        }
    }

    pub fn are_closed(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }

    /// The next bytes of either pipe. `None` once both are closed. Cancel-safe.
    pub async fn next(&mut self) -> Option<&[u8]> {
        let read = poll_fn(|cx| {
            let mut buffer = ReadBuf::new(&mut self.buffer);
            let found = (self.stderr_first && poll_pipe(&mut self.stderr, cx, &mut buffer))
                || poll_pipe(&mut self.stdout, cx, &mut buffer)
                || poll_pipe(&mut self.stderr, cx, &mut buffer);
            let read = buffer.filled().len();
            match found || self.are_closed() {
                true => Poll::Ready(read),
                false => Poll::Pending,
            }
        })
        .await;
        self.stderr_first = self.order == Order::InTurns && !self.stderr_first;
        (read > 0).then(|| &self.buffer[..read])
    }
}

/// Whether `pipe` gave bytes. Drops it at its end or on an error.
fn poll_pipe(
    pipe: &mut Option<impl AsyncRead + Unpin>,
    cx: &mut Context<'_>,
    buffer: &mut ReadBuf<'_>,
) -> bool {
    let Some(open) = pipe else {
        return false;
    };
    match Pin::new(open).poll_read(cx, buffer) {
        Poll::Ready(Ok(())) if !buffer.filled().is_empty() => true,
        Poll::Ready(_) => {
            *pipe = None;
            false
        }
        Poll::Pending => false,
    }
}

/// Adds `bytes` to the end of an output kept in memory, of which it keeps `TAIL_BYTES`.
pub fn push_tail(tail: &mut VecDeque<u8>, bytes: &[u8]) {
    let bytes = &bytes[bytes.len().saturating_sub(TAIL_BYTES)..];
    let over = (tail.len() + bytes.len()).saturating_sub(TAIL_BYTES);
    tail.drain(..over);
    tail.extend(bytes);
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
    /// anything was cut. A cut one names the file at `path`, or says that there is none.
    pub fn show(&self, tail: &[u8], path: Option<&Path>) -> (String, bool) {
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
        let rest = match path {
            Some(path) => format!("Full output: {}", path.display()),
            None => "The rest could not be saved.".to_owned(),
        };
        let first = total_lines + 1 - cut.output_lines as u64;
        let notice = if cut.last_line_partial {
            let line = if self.ends_with_newline {
                self.ended_line
            } else {
                self.open_line
            };
            format!(
                "[Showing last {} of line {total_lines} (line is {}). {rest}]",
                format_size(cut.text.len()),
                format_size(line as usize)
            )
        } else if cut.by_bytes || (lost_front && !cut.truncated) {
            format!(
                "[Showing lines {first}-{total_lines} of {total_lines} ({} limit). {rest}]",
                format_size(TOOL_RESULT_MAX_BYTES)
            )
        } else {
            format!("[Showing lines {first}-{total_lines} of {total_lines}. {rest}]")
        };
        text.push_str("\n\n");
        text.push_str(&notice);
        if path.is_some() && self.total > COMMAND_OUTPUT_MAX_BYTES {
            text.push_str(&format!(
                "\n[The file holds the first {} only.]",
                format_size(COMMAND_OUTPUT_MAX_BYTES as usize)
            ));
        }
        (text, true)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::{process::Stdio, time::Duration};

    use super::*;
    use crate::tools::test_support::Scratch;
    #[cfg(unix)]
    use crate::tools::test_support::run_test;

    #[test]
    fn a_write_that_gets_no_thread_keeps_the_output() {
        let scratch = Scratch::new();
        let file = std::fs::File::create(scratch.path("output")).unwrap();
        // No thread starts with a stack larger than the address space.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .thread_stack_size(1 << 60)
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut output = OutputFile {
                file: file.into(),
                saved: 0,
                full: false,
            };
            for bytes in [b"first", b"later"] {
                assert_eq!(output.save(bytes).await, bytes);
            }
            assert_eq!(output.saved, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn pipes_that_both_have_bytes_are_read_in_the_order_asked_for() {
        run_test(Duration::from_secs(10), async {
            let cases = [
                (
                    Order::StdoutFirst,
                    [(b'o', 16), (b'o', 16), (b'o', 8), (b'e', 1)],
                ),
                (
                    Order::InTurns,
                    [(b'o', 16), (b'e', 1), (b'o', 16), (b'o', 8)],
                ),
            ];
            for (order, expected) in cases {
                let mut command = tokio::process::Command::new("sh");
                let script =
                    "head -c 40960 /dev/zero | tr '\\0' o; head -c 1024 /dev/zero | tr '\\0' e >&2";
                command.args(["-c", script]);
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
                let mut child = proc::spawn(command).unwrap();
                child.exited().await.unwrap();
                let mut pipes = Pipes::of(&mut child, 16 * 1024, order);
                let mut read = Vec::new();
                while let Some(bytes) = pipes.next().await {
                    read.push((bytes[0], bytes.len() / 1024));
                }
                assert_eq!(read, expected);
            }
        });
    }

    #[test]
    fn a_tail_keeps_the_last_bytes() {
        let output: Vec<u8> = (0..3 * TAIL_BYTES).map(|at| at as u8).collect();
        for size in [1000, 64 * 1024, TAIL_BYTES, 2 * TAIL_BYTES] {
            let mut tail = VecDeque::new();
            for bytes in output.chunks(size) {
                push_tail(&mut tail, bytes);
            }
            assert_eq!(Vec::from(tail), output[2 * TAIL_BYTES..], "{size}");
        }
    }
}
