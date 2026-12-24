//! A link and the bytes that arrived on it.

use std::io;
use std::ops::Range;
use std::task::{Context, Poll, Waker, ready};

use tokio::io::ReadBuf;

use super::head::{self, Head};
use super::link::Link;
use crate::limits::HTTP_HEAD_MAX_BYTES;

/// What a connection reads at once. A longer head makes its buffer grow.
const READ_BYTES: usize = 8 * 1024;

pub struct Connection {
    pub link: Link,
    buffer: Vec<u8>,
    /// The bytes of `buffer` that arrived and nobody took yet.
    unread: Range<usize>,
}

impl Connection {
    pub fn new(link: Link) -> Connection {
        Connection {
            link,
            buffer: vec![0; READ_BYTES],
            unread: 0..0,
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
    /// queued, so a server that answers before it read a whole request goes on getting it. It
    /// reads first, since a server may close right after an early answer, and sending then fails.
    pub fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.unread.is_empty() {
            self.unread = 0..0;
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
        match self.link.poll_flush(cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            _ => Poll::Pending,
        }
    }

    /// The head of the answer, after any interim ones.
    pub fn poll_head(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Head>> {
        loop {
            if let Some(head) = head::parse(self.unread()).map_err(io::Error::other)? {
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
                let error = "connection closed before message completed";
                return Poll::Ready(Err(io::Error::other(error)));
            }
        }
    }

    /// Whether another request can go out on it. Between 2 requests a server has nothing to say,
    /// so any byte, a close or an error means that it cannot.
    pub fn is_idle(&mut self) -> bool {
        self.unread.is_empty()
            && self.link.is_flushed()
            && self
                .poll_fill(&mut Context::from_waker(Waker::noop()))
                .is_pending()
    }
}
