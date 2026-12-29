//! A command's output: the file that holds it, and how its end is shown to the model. `bash`
//! keeps the end in memory while the command runs. A background command, which may run for
//! hours, keeps only what no longer fits in the file (`background`).

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Poll};

use memchr::{memchr_iter, memrchr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::saved::{self, PendingFile};
use super::truncate::{self, format_size};
use crate::limits::{COMMAND_OUTPUT_MAX_BYTES, TOOL_RESULT_MAX_BYTES, TOOL_RESULT_MAX_LINES};
use crate::{proc, tasks};

/// The end of an output a result is made from.
pub const TAIL_BYTES: usize = 2 * TOOL_RESULT_MAX_BYTES;

/// The output file of one command, which takes `COMMAND_OUTPUT_MAX_BYTES`.
pub struct OutputFile {
    file: tokio::fs::File,
    pub path: PendingFile,
    pub saved: u64,
    pub failed: bool,
}

impl OutputFile {
    /// Makes the folder (mode 0700) and opens a new file (mode 0600).
    pub async fn open(path: &Path) -> Result<OutputFile, String> {
        let fail = |e: io::Error| format!("Could not create {}: {e}", path.display());
        let name = path.to_owned();
        let (file, path) = tasks::spawn_blocking(move || saved::create(&name))
            .await
            .map_err(|e| fail(e.into()))?
            .map_err(fail)?;
        Ok(Self::new(file, path))
    }

    pub fn new(file: std::fs::File, path: PendingFile) -> Self {
        OutputFile {
            file: file.into(),
            path,
            saved: 0,
            failed: false,
        }
    }

    /// Writes what still fits of `bytes` and returns the rest. After a failed write, as on a full
    /// disk or when the system has no room for a thread, the file takes nothing more.
    pub async fn save<'b>(&mut self, bytes: &'b [u8]) -> &'b [u8] {
        if self.failed || self.saved == COMMAND_OUTPUT_MAX_BYTES {
            return bytes;
        }
        let room = COMMAND_OUTPUT_MAX_BYTES - self.saved;
        let (keep, rest) = bytes.split_at(bytes.len().min(room as usize));
        let written = match self.file.write_all(keep).await {
            Ok(()) => self.file.flush().await,
            Err(error) => Err(error),
        };
        if written.is_err() {
            self.failed = true;
            return bytes;
        }
        self.saved += keep.len() as u64;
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
    stdout: Pipe<proc::Stdout>,
    stderr: Pipe<proc::Stderr>,
    order: Order,
    stderr_first: bool,
    buffer: Vec<u8>,
}

impl Pipes {
    /// The pipes of `child`, read up to `size` bytes at once.
    pub fn of(child: &mut proc::Child, size: usize, order: Order) -> Pipes {
        Pipes {
            stdout: Pipe::new(child.stdout.take()),
            stderr: Pipe::new(child.stderr.take()),
            order,
            stderr_first: false,
            buffer: Vec::with_capacity(size),
        }
    }

    pub fn are_closed(&self) -> bool {
        self.stdout.reader.is_none() && self.stderr.reader.is_none()
    }

    /// The next bytes of either pipe. `None` once both are closed. Cancel-safe.
    pub async fn next(&mut self) -> Option<&[u8]> {
        self.buffer.clear();
        poll_fn(|cx| {
            let buffer = &mut self.buffer;
            let found = (self.stderr_first && self.stderr.poll(cx, buffer))
                || self.stdout.poll(cx, buffer)
                || self.stderr.poll(cx, buffer);
            match found || self.are_closed() {
                true => Poll::Ready(()),
                false => Poll::Pending,
            }
        })
        .await;
        self.stderr_first = self.order == Order::InTurns && !self.stderr_first;
        (!self.buffer.is_empty()).then_some(&*self.buffer)
    }
}

/// Keep an unfinished UTF-8 character out of the other pipe's output.
struct Pipe<R> {
    reader: Option<R>,
    pending: [u8; 3],
    len: usize,
}

impl<R: AsyncRead + Unpin> Pipe<R> {
    fn new(reader: Option<R>) -> Self {
        Self {
            reader,
            pending: [0; 3],
            len: 0,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>, buffer: &mut Vec<u8>) -> bool {
        let Some(reader) = self.reader.as_mut() else {
            return false;
        };
        loop {
            buffer.extend_from_slice(&self.pending[..self.len]);
            match pin!(reader.read_buf(buffer)).poll(cx) {
                Poll::Pending => {
                    buffer.clear();
                    return false;
                }
                Poll::Ready(Ok(0) | Err(_)) => {
                    self.reader = None;
                    return !buffer.is_empty();
                }
                Poll::Ready(Ok(_)) => {}
            }
            self.len = incomplete_suffix(buffer);
            let end = buffer.len() - self.len;
            self.pending[..self.len].copy_from_slice(&buffer[end..]);
            buffer.truncate(end);
            if end != 0 {
                return true;
            }
        }
    }
}

fn incomplete_suffix(bytes: &[u8]) -> usize {
    for len in 1..=bytes.len().min(3) {
        let suffix = &bytes[bytes.len() - len..];
        if !matches!(suffix[0], 0x80..=0xbf) {
            return match std::str::from_utf8(suffix) {
                Err(error) if error.error_len().is_none() => len,
                _ => 0,
            };
        }
    }
    0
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

        let mut text = match cut.truncated {
            true => cut.text,
            false => cut.text.strip_suffix('\n').unwrap_or(cut.text),
        }
        .to_owned();
        if !cut.truncated && !lost_front {
            return (text, false);
        }
        let rest = match path {
            Some(path) if self.total > COMMAND_OUTPUT_MAX_BYTES => {
                format!("Saved output: {}", path.display())
            }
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
            let size = format_size(line as usize);
            if matches!(decoded, std::borrow::Cow::Owned(_)) {
                format!(
                    "[Showing the end of line {total_lines} ({size} before UTF-8 replacement). {rest}]"
                )
            } else {
                format!(
                    "[Showing last {} of line {total_lines} (line is {size}). {rest}]",
                    format_size(cut.text.len()),
                )
            }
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
            let mut output = OutputFile::new(file, PendingFile(scratch.path("output")));
            for bytes in [b"first", b"later"] {
                assert_eq!(output.save(bytes).await, bytes);
            }
            assert_eq!(output.saved, 0);
            assert!(output.failed);
        });
    }

    #[test]
    fn a_cut_tail_counts_blank_lines_and_distinguishes_lossy_text() {
        let bytes = format!("{}\n", "X\n".repeat(2000));
        let mut counts = Counts::default();
        counts.add(bytes.as_bytes());
        let (text, _) = counts.show(bytes.as_bytes(), None);
        assert_eq!(
            text,
            format!(
                "{}\n\n[Showing lines 2-2001 of 2001. The rest could not be saved.]",
                "X\n".repeat(1999)
            )
        );

        let bytes = vec![0xff; 18_000];
        let mut counts = Counts::default();
        counts.add(&bytes);
        let (text, _) = counts.show(&bytes, None);
        let (body, notice) = text.split_once("\n\n").unwrap();
        assert_eq!(body, "�".repeat(TOOL_RESULT_MAX_BYTES / 3));
        assert!(
            notice.contains("17.6KB before UTF-8 replacement"),
            "{notice}"
        );
    }

    #[test]
    fn interleaved_reads_keep_split_characters_and_incomplete_final_bytes() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for size in [16 * 1024, 32 * 1024, 64 * 1024] {
            for (ch, split) in [("é", 1), ("日", 2), ("🎉", 3)] {
                let prefix = "a".repeat(size - split);
                let stdout = format!("{prefix}{ch}");
                let mut out = Pipe::new(Some(stdout.as_bytes()));
                let mut err = Pipe::new(Some(&b"E\xf0\x9f"[..]));
                let mut buffer = Vec::with_capacity(size);
                let mut merged = Vec::new();
                for _ in 0..2 {
                    for pipe in [&mut out, &mut err] {
                        buffer.clear();
                        assert!(pipe.poll(&mut cx, &mut buffer));
                        merged.extend_from_slice(&buffer);
                    }
                }
                assert_eq!(
                    merged,
                    [prefix.as_bytes(), b"E", ch.as_bytes(), b"\xf0\x9f"].concat()
                );
            }
        }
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
                let mut command = std::process::Command::new("sh");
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
