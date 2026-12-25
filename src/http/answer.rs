//! An answer whose body arrives while the caller reads it.

use std::future::{Future, poll_fn};
use std::io;
use std::ops::Range;
use std::pin::pin;
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use tokio::time::sleep;

use super::body::{Framing, Step};
use super::connection::Connection;
use super::head::{Head, Headers};
use super::{Error, Home};
use crate::limits::HTTP_READS_AT_DROP_MAX;

pub struct Answer {
    head: Head,
    /// The answer came early, and the rest of the request does not go out.
    is_request_cut: bool,
    framing: Framing,
    /// `None` once the body ended or broke off.
    connection: Option<Connection>,
    /// Where the connection goes after the body, unless it has to close.
    home: Option<Home>,
    napped_in_vain: bool,
}

/// How cielR sleeps while an answer arrives. The end of the connection wakes it at once.
pub struct Nap {
    /// The caller has no use for less than this many bytes more of the body.
    pub bytes: usize,
    pub at_most: Duration,
}

impl Answer {
    pub(super) fn new(
        head: Head,
        asked_for_head: bool,
        connection: Connection,
        home: Option<Home>,
        is_request_cut: bool,
    ) -> io::Result<Answer> {
        let framing = head.framing(asked_for_head).map_err(io::Error::other)?;
        Ok(Answer {
            is_request_cut,
            framing,
            connection: Some(connection),
            home: home.filter(|_| head.keeps_the_connection()),
            head,
            napped_in_vain: false,
        })
    }

    pub fn status(&self) -> u16 {
        self.head.status
    }

    pub fn is_success(&self) -> bool {
        self.head.is_success()
    }

    /// Whether the server never gets the whole request, so it may keep the rest of its answer back.
    pub fn is_request_cut(&self) -> bool {
        self.is_request_cut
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

    /// The next bytes of the body, `None` after the last ones.
    pub async fn chunk(&mut self) -> Result<Option<&[u8]>, Error> {
        self.chunk_after(|| None).await
    }

    /// As `chunk`. When nothing is here, `plan` says whether cielR sleeps while small pieces arrive.
    pub async fn chunk_after(
        &mut self,
        plan: impl FnOnce() -> Option<Nap>,
    ) -> Result<Option<&[u8]>, Error> {
        let mut plan = Some(plan);
        let mut wanted = 1;
        let mut timer = pin!(None);
        let next = poll_fn(|cx| {
            loop {
                let next = self.poll_next(cx);
                if next.is_ready() {
                    return next;
                }
                if let Some(plan) = plan.take() {
                    self.napped_in_vain = false;
                    if let Some(nap) = plan() {
                        wanted = nap.bytes;
                        timer.set(Some(sleep(nap.at_most)));
                    }
                }
                if self.wake_after(wanted) {
                    continue;
                }
                match timer.as_mut().as_pin_mut().map(|nap| nap.poll(cx)) {
                    Some(Poll::Ready(())) => timer.set(None),
                    _ => return Poll::Pending,
                }
                // What came is less than `wanted`, so the system did not report it.
                if let Some(connection) = &mut self.connection {
                    connection.link.look();
                }
                let next = self.poll_next(cx);
                if next.is_ready() {
                    return next;
                }
                self.napped_in_vain = true;
                wanted = 1;
            }
        })
        .await;
        self.taken(next)
    }

    /// Whether nothing at all came during the last nap.
    pub fn napped_in_vain(&self) -> bool {
        self.napped_in_vain
    }

    /// Whether the system may now have something to read that it did not report.
    fn wake_after(&mut self, bytes: usize) -> bool {
        self.connection.as_mut().is_some_and(|connection| {
            let more = bytes.saturating_sub(connection.unread().len());
            connection.link.wake_after(more)
        })
    }

    fn taken(&self, next: io::Result<Option<Range<usize>>>) -> Result<Option<&[u8]>, Error> {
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
                    match ready!(connection.poll_fill(cx)) {
                        Ok(0) => {
                            let end = self.framing.at_close();
                            break end.map_err(|why| connection.ended_early(why));
                        }
                        Ok(_) => {}
                        Err(error) => break Err(error),
                    }
                }
                Ok(Step::End { skip }) => {
                    connection.take(skip, 0);
                    connection.link.wake_after(1);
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
        self.wake_after(1);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..HTTP_READS_AT_DROP_MAX {
            if !matches!(self.poll_next(&mut cx), Poll::Ready(Ok(Some(_)))) {
                return;
            }
        }
    }
}

/// Keeps the connection if the rest of the body is already here, and closes it otherwise.
impl Drop for Answer {
    fn drop(&mut self) {
        if self.home.is_some() {
            self.read_what_arrived();
        }
    }
}
