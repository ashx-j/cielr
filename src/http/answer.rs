//! An answer whose body arrives while the caller reads it.

use std::future::poll_fn;
use std::io;
use std::ops::Range;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::body::{Framing, Step};
use super::connection::Connection;
use super::head::{Head, Headers};
use super::{Error, Home};

pub struct Answer {
    head: Head,
    framing: Framing,
    /// `None` once the body ended or broke off.
    connection: Option<Connection>,
    /// Where the connection goes after the body, unless it has to close.
    home: Option<Home>,
    /// How many more bytes of the body come at least before one matters.
    quiet: usize,
    low_mark: i32,
}

impl Answer {
    pub(super) fn new(
        head: Head,
        asked_for_head: bool,
        connection: Connection,
        home: Option<Home>,
    ) -> io::Result<Answer> {
        let framing = head.framing(asked_for_head).map_err(io::Error::other)?;
        Ok(Answer {
            framing,
            connection: Some(connection),
            home: home.filter(|_| head.keeps_the_connection()),
            head,
            quiet: 0,
            low_mark: 1,
        })
    }

    pub fn status(&self) -> u16 {
        self.head.status
    }

    pub fn is_success(&self) -> bool {
        matches!(self.head.status, 200..=299)
    }

    pub fn headers(&self) -> &Headers {
        &self.head.headers
    }

    /// The bytes still to come, where the server said how many.
    pub fn content_length(&self) -> Option<u64> {
        match self.framing {
            Framing::Length(length) => Some(length),
            _ => None,
        }
    }

    /// Promises that nothing in the next `bytes` of the body matters before they are all here.
    pub fn expect(&mut self, bytes: usize) {
        self.quiet = bytes;
    }

    fn rest(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(connection) = &self.connection {
            let quiet = self.quiet.saturating_sub(connection.unread().len());
            let mark = quiet.clamp(1, 16 * 1024) as i32;
            if mark != self.low_mark {
                connection.link.set_low_mark(mark);
                self.low_mark = mark;
            }
        }
    }

    /// The next bytes of the body, `None` after the last ones.
    pub async fn chunk(&mut self) -> Result<Option<&[u8]>, Error> {
        let next = match self.quiet {
            0 => poll_fn(|cx| self.poll_next(cx)).await,
            _ => {
                let most = Duration::from_millis(quiet_ms());
                let next = tokio::time::timeout(most, poll_fn(|cx| self.poll_next(cx)));
                match next.await {
                    Ok(next) => next,
                    Err(_) => {
                        self.quiet = 0;
                        poll_fn(|cx| self.poll_next(cx)).await
                    }
                }
            }
        };
        let Some(range) = next.map_err(Error::Body)? else {
            return Ok(None);
        };
        Ok(self
            .connection
            .as_ref()
            .map(|connection| connection.taken(range)))
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Range<usize>>>> {
        let Some(connection) = &mut self.connection else {
            return Poll::Ready(Ok(None));
        };
        let end = loop {
            match self.framing.step(connection.unread()) {
                Ok(Step::Data { skip, len }) => {
                    return Poll::Ready(Ok(Some(connection.take(skip, len))));
                }
                Ok(Step::More { skip }) => {
                    connection.take(skip, 0);
                    let Poll::Ready(filled) = connection.poll_fill(cx) else {
                        self.rest();
                        return Poll::Pending;
                    };
                    match filled {
                        Ok(0) => break self.framing.at_close().map_err(io::Error::other),
                        Ok(_) => {}
                        Err(error) => break Err(error),
                    }
                }
                Ok(Step::End { skip }) => {
                    connection.take(skip, 0);
                    // The next answer may be short.
                    self.quiet = 0;
                    self.rest();
                    match (self.connection.take(), self.home.take()) {
                        (Some(connection), Some(home)) => home.keep(connection),
                        (Some(connection), None) => connection.link.end(),
                        (None, _) => {}
                    }
                    return Poll::Ready(Ok(None));
                }
                Err(why) => break Err(io::Error::other(why)),
            }
        };
        self.connection = None;
        Poll::Ready(end.map(|()| None))
    }

    /// Reads the rest of a body whose content no longer matters, so the next request can have the
    /// connection. Usually only the end is left and has arrived. Otherwise a task waits for it,
    /// up to `limit`.
    pub fn finish(mut self, limit: Duration) {
        self.read_what_arrived();
        if self.connection.is_some() && self.home.is_some() {
            tokio::spawn(tokio::time::timeout(limit, async move {
                while let Ok(Some(_)) = self.chunk().await {}
            }));
        }
    }

    fn read_what_arrived(&mut self) {
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..MOST_READS_AT_DROP {
            if !matches!(self.poll_next(&mut cx), Poll::Ready(Ok(Some(_)))) {
                return;
            }
        }
    }
}

/// A server that sends without a pause must not hold up whoever drops its answer.
const MOST_READS_AT_DROP: usize = 4;

/// Keeps the connection if the rest of the body is already here, and closes it otherwise.
impl Drop for Answer {
    fn drop(&mut self) {
        if self.home.is_some() {
            self.read_what_arrived();
        }
    }
}

/// Prototype only.
fn quiet_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| std::env::var("QUIET_MS").map_or(50, |ms| ms.parse().unwrap()))
}
