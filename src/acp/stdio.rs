//! The 2 pipes of `cielr acp`. Each has a thread of its own, so a blocked read or write never
//! holds the runtime or one of its blocking threads, and an idle process sleeps in 2 system
//! calls.
//!
//! - `read_lines` reads stdin and hands the runtime every complete line one read returned, as
//!   one batch. A batch keeps lines the client wrote together together, so a `session/cancel`
//!   written right after a prompt is handled before that prompt's work starts.
//! - `Out` writes lines to stdout in the order they were given.

use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::limits::THREAD_STACK;

/// One line of stdin.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// Without its line break.
    Text(Vec<u8>),
    /// A line longer than the limit, which was skipped.
    TooLong,
}

/// Starts the thread that reads stdin. Each message holds the lines one read completed. The
/// receiver ends when stdin closes or fails.
pub fn read_lines(max: usize) -> UnboundedReceiver<Vec<Line>> {
    let (sender, receiver) = unbounded_channel();
    thread::Builder::new()
        .name("stdin".into())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = Lines::new(stdin.lock(), max);
            while let Ok(Some(lines)) = reader.next() {
                if sender.send(lines).is_err() {
                    return;
                }
            }
        })
        .expect("a thread starts");
    receiver
}

/// Splits a byte stream into lines of at most `max` bytes.
struct Lines<R> {
    reader: R,
    max: usize,
    /// The start of a line whose end has not arrived yet.
    partial: Vec<u8>,
    /// The current line passed `max`: its bytes are dropped until its end.
    skipping: bool,
}

impl<R: BufRead> Lines<R> {
    fn new(reader: R, max: usize) -> Lines<R> {
        Lines {
            reader,
            max,
            partial: Vec::new(),
            skipping: false,
        }
    }

    /// The lines one read completed, or `None` at the end of the stream. A line cut off by
    /// the end is dropped: a client that closes stdin sends nothing more.
    fn next(&mut self) -> io::Result<Option<Vec<Line>>> {
        loop {
            let buffer = self.reader.fill_buf()?;
            if buffer.is_empty() {
                return Ok(None);
            }
            let mut lines = Vec::new();
            let mut rest = buffer;
            while let Some(end) = rest.iter().position(|b| *b == b'\n') {
                let (line, after) = (&rest[..end], &rest[end + 1..]);
                if !self.skipping && self.partial.len() + line.len() <= self.max {
                    let mut whole = std::mem::take(&mut self.partial);
                    whole.extend_from_slice(line);
                    if whole.last() == Some(&b'\r') {
                        whole.pop();
                    }
                    if !whole.iter().all(u8::is_ascii_whitespace) {
                        lines.push(Line::Text(whole));
                    }
                } else {
                    lines.push(Line::TooLong);
                    self.partial.clear();
                }
                self.skipping = false;
                rest = after;
            }
            if self.partial.len() + rest.len() > self.max {
                self.partial.clear();
                self.skipping = true;
            } else if !self.skipping {
                self.partial.extend_from_slice(rest);
            }
            let read = buffer.len();
            self.reader.consume(read);
            if !lines.is_empty() {
                return Ok(Some(lines));
            }
        }
    }
}

/// Writes lines to stdout, in order, from a thread of its own.
pub struct Out {
    /// `None` once `finish` ran.
    sender: RefCell<Option<mpsc::Sender<Vec<u8>>>>,
    /// Signalled when the writer thread ended.
    done: mpsc::Receiver<()>,
}

impl Out {
    pub fn start() -> Out {
        let (sender, lines) = mpsc::channel::<Vec<u8>>();
        let (finished, done) = mpsc::channel();
        thread::Builder::new()
            .name("stdout".into())
            .stack_size(THREAD_STACK)
            .spawn(move || {
                let stdout = io::stdout();
                let mut stdout = stdout.lock();
                for line in lines {
                    // A closed stdout is a client that left. Its lines are dropped.
                    if stdout
                        .write_all(&line)
                        .and_then(|()| stdout.flush())
                        .is_err()
                    {
                        break;
                    }
                }
                let _ = finished.send(());
            })
            .expect("a thread starts");
        Out {
            sender: RefCell::new(Some(sender)),
            done,
        }
    }

    /// Sends the lines to a test.
    #[cfg(test)]
    pub fn to(sender: mpsc::Sender<Vec<u8>>) -> Out {
        Out {
            sender: RefCell::new(Some(sender)),
            done: mpsc::channel().1,
        }
    }

    /// Queues one line. `line` ends with its line break.
    pub fn send(&self, line: Vec<u8>) {
        if let Some(sender) = &*self.sender.borrow() {
            let _ = sender.send(line);
        }
    }

    /// Writes what is queued, waiting at most `wait`. Lines sent later are dropped.
    pub fn finish(&self, wait: Duration) {
        drop(self.sender.borrow_mut().take());
        let _ = self.done.recv_timeout(wait);
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::{Line, Lines};

    fn read_all(input: &[u8], max: usize, buffer: usize) -> Vec<Vec<Line>> {
        let mut lines = Lines::new(BufReader::with_capacity(buffer, input), max);
        let mut batches = Vec::new();
        while let Some(batch) = lines.next().unwrap() {
            batches.push(batch);
        }
        batches
    }

    fn text(line: &str) -> Line {
        Line::Text(line.as_bytes().to_vec())
    }

    #[test]
    fn a_line_past_the_limit_is_skipped_and_the_next_one_reads() {
        let input = b"{\"a\":1}\nxxxxxxxxxx\r\n{}\r\n";
        // A small buffer makes the long line arrive in pieces.
        let lines: Vec<Line> = read_all(input, 8, 4).into_iter().flatten().collect();
        assert_eq!(lines, [text("{\"a\":1}"), Line::TooLong, text("{}")]);
    }

    #[test]
    fn lines_of_one_read_arrive_together() {
        let batches = read_all(b"{\"a\":1}\n{\"b\":2}\n", 64, 64);
        assert_eq!(batches, [vec![text("{\"a\":1}"), text("{\"b\":2}")]]);
    }
}
