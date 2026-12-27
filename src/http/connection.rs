//! A link and the bytes that arrived on it.

use std::future::{Future, poll_fn};
use std::io;
use std::ops::Range;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker, ready};

use tokio::io::ReadBuf;
use tokio::task::{unconstrained, yield_now};

use super::body::Arriving;
use super::head::{self, Head};
use super::link::Link;
use crate::limits::{HTTP_EARLY_ANSWER_MAX_BYTES, HTTP_HEAD_MAX_BYTES, HTTP_IDLE_READS_MAX};

/// What a connection reads at once. A longer head makes its buffer grow.
const READ_BYTES: usize = 8 * 1024;

pub struct Connection {
    pub link: Link,
    buffer: Vec<u8>,
    /// The bytes of `buffer` that arrived and nobody took yet.
    unread: Range<usize>,
    /// How many of the unread bytes hold no whole head, as a look at them showed.
    headless: usize,
    failed: Option<FailedSend>,
    /// Why the connection broke, for the next read.
    broken: Option<io::Error>,
}

/// Why sending failed. A server may answer and close while a request still goes out. The answer
/// is then on this machine already, but tokio notices only after it looked at its sockets again.
struct FailedSend {
    error: io::Error,
    look: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Connection {
    pub fn new(link: Link) -> Connection {
        Connection {
            link,
            buffer: vec![0; READ_BYTES],
            unread: 0..0,
            headless: 0,
            failed: None,
            broken: None,
        }
    }

    pub fn unread(&self) -> &[u8] {
        &self.buffer[self.unread.clone()]
    }

    /// Takes `len` unread bytes after the next `skip`. `taken` gives them until the next read.
    pub fn take(&mut self, skip: usize, len: usize) -> Range<usize> {
        let from = self.unread.start + skip;
        self.unread.start = from + len;
        from..from + len
    }

    pub fn taken(&self, range: Range<usize>) -> &[u8] {
        &self.buffer[range]
    }

    /// Reads once, 0 bytes at the end of the connection. While nothing arrives it sends what is
    /// queued, so a server that answers before it read a whole request goes on getting it. When
    /// sending fails, what arrived before still counts.
    pub fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if let Some(error) = self.broken.take() {
            return Poll::Ready(Err(error));
        }
        if self.unread.is_empty() {
            self.unread = 0..0;
            if self.buffer.len() > READ_BYTES {
                self.buffer = vec![0; READ_BYTES];
            }
        } else if self.unread.end == self.buffer.len() {
            match self.unread.start {
                0 => self.buffer.resize(2 * self.buffer.len(), 0),
                start => {
                    self.buffer.copy_within(self.unread.clone(), 0);
                    self.unread = 0..self.unread.end - start;
                }
            }
        }
        let mut free = ReadBuf::new(&mut self.buffer[self.unread.end..]);
        if let Poll::Ready(read) = self.link.poll_read(cx, &mut free) {
            let read = read?;
            self.unread.end += read;
            return Poll::Ready(Ok(read));
        }
        if self.failed.is_none() {
            match self.link.poll_flush(cx) {
                Poll::Ready(Err(error)) => {
                    let look = Box::pin(yield_now());
                    self.failed = Some(FailedSend { error, look });
                }
                _ => return Poll::Pending,
            }
        }
        if let Some(failed) = &mut self.failed {
            ready!(failed.look.as_mut().poll(cx));
        }
        match self.failed.take() {
            Some(failed) => Poll::Ready(Err(failed.error)),
            None => Poll::Pending,
        }
    }

    /// Sends what is queued. Gives the head of an answer that comes first, or why the connection
    /// broke.
    pub fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<Head>>> {
        match self.poll_head(cx) {
            Poll::Ready(answer) => Poll::Ready(Some(answer)),
            Poll::Pending if self.link.is_flushed() && self.failed.is_none() => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Waits for more of `answer`, whose head came, and keeps it. `false` when the rest of the
    /// request is no use: the answer is over, or the connection, or the server says more than cielR
    /// keeps.
    pub fn poll_more(&mut self, cx: &mut Context<'_>, answer: &mut Arriving) -> Poll<bool> {
        if answer.is_over(self.unread()) || self.unread.len() >= HTTP_EARLY_ANSWER_MAX_BYTES {
            return Poll::Ready(false);
        }
        let end = match ready!(self.poll_fill(cx)) {
            Ok(1..) => return Poll::Ready(true),
            end => end,
        };
        self.broken = end.err();
        Poll::Ready(false)
    }

    /// Sends what is queued after the head of `answer` came, and keeps what arrives of it. `false`
    /// as for `poll_more`.
    pub fn poll_send_on(&mut self, cx: &mut Context<'_>, answer: &mut Arriving) -> Poll<bool> {
        loop {
            match self.poll_more(cx, answer) {
                Poll::Ready(true) => {}
                Poll::Ready(false) => return Poll::Ready(false),
                Poll::Pending if self.link.is_flushed() && self.failed.is_none() => {
                    return Poll::Ready(true);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// Sends what is queued, and keeps what arrives meanwhile.
    pub fn poll_flushed(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            match self.poll_fill(cx) {
                Poll::Ready(Ok(0)) => {
                    let why = "the server closed the connection";
                    return Poll::Ready(Err(self.ended_early(why)));
                }
                Poll::Ready(Ok(_)) if self.unread.len() > HTTP_EARLY_ANSWER_MAX_BYTES => {
                    return Poll::Ready(Err(io::Error::other("too much to read")));
                }
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending if self.link.is_flushed() && self.failed.is_none() => {
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// The head of the answer, after any interim ones.
    pub fn poll_head(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Head>> {
        loop {
            // Parsing a long head again after each small read would take many seconds of CPU.
            let headless = std::mem::replace(&mut self.headless, self.unread.len());
            let new = &self.unread()[headless.saturating_sub(2)..];
            if (headless == 0 || head::has_empty_line(new))
                && let Some(head) = head::parse(self.unread()).map_err(io::Error::other)?
            {
                self.headless = 0;
                self.take(head.bytes, 0);
                if head.is_interim() {
                    continue;
                }
                return Poll::Ready(Ok(head));
            }
            if self.unread.len() >= HTTP_HEAD_MAX_BYTES {
                return Poll::Ready(Err(io::Error::other(head::TOO_LARGE)));
            }
            if ready!(self.poll_fill(cx))? == 0 {
                let why = "connection closed before message completed";
                return Poll::Ready(Err(self.ended_early(why)));
            }
        }
    }

    /// The error for an end that came too early, `why` unless sending failed before. The system says
    /// only once that the connection broke, and a read after that finds a plain end.
    pub fn ended_early(&mut self, why: &'static str) -> io::Error {
        match self.failed.take() {
            Some(failed) => failed.error,
            None => io::Error::other(why),
        }
    }

    /// Whether another request can go out on it.
    pub fn is_idle(&mut self) -> bool {
        (self.poll_unusable(&mut Context::from_waker(Waker::noop()))).is_pending()
    }

    /// Waits until no other request can go out on it. Between 2 requests a server has nothing to
    /// say, so any byte, a close or an error ends it.
    pub fn poll_unusable(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if !self.unread.is_empty() || !self.link.is_flushed() {
            return Poll::Ready(());
        }
        self.link.bound_reads(HTTP_IDLE_READS_MAX);
        // tokio has a task that did much work see nothing for a while. That is no silence.
        let read = unconstrained(poll_fn(|cx| self.poll_fill(cx).map(drop)));
        let said = pin!(read).poll(cx);
        self.link.bound_reads(usize::MAX);
        said
    }
}
