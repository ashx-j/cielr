//! Sends a request whose body is written while it goes out, so it is never whole in memory.

use std::future::poll_fn;
use std::io::{self, IoSlice};

use tokio::task::yield_now;
use tokio::time::{Instant, timeout_at};

use super::body::Arriving;
use super::connection::Connection;
use super::head::Head;
use super::socket::{Frames, Skips};
use crate::limits::MODEL_REFUSAL_PAUSE;

/// The body bytes that fill 1 TLS record, with a chunk's size line and line ends around them.
pub const PIECE: usize = 16 * 1024 - 8;

/// Pieces that go to the socket in 1 write, as 1 chunk. Fewer, larger writes cost less, and the
/// queued ones are all that a request holds of its body.
pub const PIECES_AT_ONCE: usize = 4;

/// Ends the body after its last chunk.
const END: &[u8] = b"0\r\n\r\n";

/// A source of body bytes.
pub trait Body {
    type Error: From<Halted>;

    async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Self::Error>;
}

/// Nobody takes the rest of the body: the server answered already, or the connection broke. The
/// sender of the request knows which, so a `Body` only stops.
#[derive(Debug)]
pub struct Halted;

/// Takes a request's body and sends it in chunks.
pub struct Upload<'a> {
    connection: &'a mut Connection,
    /// The request's head, until it is queued in front of the first chunk.
    head: Vec<u8>,
    /// Bytes of the body queued since the last write.
    queued: usize,
    /// Whether the end of the body is queued.
    ended: bool,
    /// The head of an answer that came before the body was whole, or why the connection broke.
    came: Option<io::Result<Head>>,
    /// The body of an early answer that the rest of the request may still matter for.
    answer: Option<Arriving>,
    /// How much of a refusal's words was here before the last pause for more.
    heard: Option<usize>,
    /// When a refused request stops going out.
    refused_until: Instant,
    /// Whether the source was told to stop.
    halted: bool,
    /// The body is a message on a WebSocket.
    frames: Option<Frames>,
}

impl<'a> Upload<'a> {
    /// `head` is the text of the request's head.
    pub(super) fn new(
        connection: &'a mut Connection,
        head: Vec<u8>,
        refused_until: Instant,
    ) -> Upload<'a> {
        Upload {
            connection,
            head,
            queued: 0,
            ended: false,
            came: None,
            answer: None,
            heard: None,
            refused_until,
            halted: false,
            frames: None,
        }
    }

    /// Sends the body as 1 message on the WebSocket of `connection`.
    pub(super) fn of_frames(connection: &'a mut Connection, skips: Skips) -> Upload<'a> {
        Upload {
            frames: Some(Frames::new(skips)),
            ..Upload::new(connection, Vec::new(), Instant::now())
        }
    }

    /// Sends `bytes` in chunks. Give it whole pieces, except at the end of the body.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Halted> {
        self.write_chunks(bytes, false).await
    }

    /// Sends the last `bytes` of the body. Its end shares their TLS record.
    pub async fn write_last(&mut self, bytes: &[u8]) -> Result<(), Halted> {
        self.write_chunks(bytes, true).await
    }

    async fn write_chunks(&mut self, mut bytes: &[u8], last: bool) -> Result<(), Halted> {
        while !bytes.is_empty() {
            let room = PIECES_AT_ONCE * PIECE - self.queued;
            let (chunk, later) = bytes.split_at(room.min(bytes.len()));
            bytes = later;
            self.ended = last && later.is_empty();
            self.halted = !self.goes_on(chunk).await;
            if self.halted {
                return Err(Halted);
            }
        }
        Ok(())
    }

    /// Queues `chunk`. With enough queued it waits until the socket took all. A server that starts
    /// its answer may want the whole request before it goes on, so an early head does not end the
    /// body. `false` when it is no use to go on.
    async fn goes_on(&mut self, chunk: &[u8]) -> bool {
        if let Some(frames) = &mut self.frames {
            let sent = frames.queue(self.connection, chunk, self.ended);
            if sent.is_ok() && (self.ended || !chunk.len().is_multiple_of(PIECE)) {
                return true;
            }
            yield_now().await;
            let connection = &mut *self.connection;
            let sent = match sent {
                Ok(()) => poll_fn(|cx| connection.poll_flushed(cx)).await,
                broken => broken,
            };
            // Before the server has the whole message, it can only refuse it.
            let refused = sent.is_ok() && frames.are_refused(connection.unread());
            self.came = sent.err().map(Err);
            return self.came.is_none() && !refused;
        }
        let mut front = std::mem::take(&mut self.head);
        front.extend_from_slice(format!("{:X}\r\n", chunk.len()).as_bytes());
        let end = if self.ended { END } else { b"" };
        // In 1 call, because each one starts a TLS record.
        let parts = [&front, chunk, b"\r\n", end].map(IoSlice::new);
        if let Err(error) = self.connection.link.queue(&parts) {
            self.came = Some(Err(error));
            return false;
        }
        self.queued += chunk.len();
        if self.ended || self.queued < PIECES_AT_ONCE * PIECE {
            return true;
        }
        self.queued = 0;
        // Lets the runtime see an answer first, which Windows drops when a write fails.
        yield_now().await;
        let connection = &mut *self.connection;
        if self.came.is_none() {
            self.came = poll_fn(|cx| connection.poll_send(cx)).await;
            self.answer = match &self.came {
                None => return true,
                Some(Ok(head)) => head.framing(false).ok().map(Arriving::new),
                Some(Err(_)) => None,
            };
        }
        let Some(answer) = &mut self.answer else {
            return false;
        };
        if !is_refusal(&self.came) {
            return poll_fn(|cx| connection.poll_send_on(cx, answer)).await;
        }
        // Whoever refuses a request often closes the connection right after the words, and a write
        // to a closed one would lose those that nobody read yet.
        while self.heard != Some(connection.unread().len()) {
            self.heard = Some(connection.unread().len());
            let pause = self.refused_until.min(Instant::now() + MODEL_REFUSAL_PAUSE);
            if let Ok(false) =
                timeout_at(pause, poll_fn(|cx| connection.poll_more(cx, answer))).await
            {
                return false;
            }
        }
        let sent = poll_fn(|cx| connection.poll_send_on(cx, answer));
        let goes_on = timeout_at(self.refused_until, sent).await;
        goes_on.unwrap_or(false) && Instant::now() < self.refused_until
    }

    #[cfg(test)]
    pub fn waiting_bytes(&self) -> usize {
        self.connection.link.waiting_bytes()
    }

    /// The answer, or why the connection broke, for a source that stopped. `None` if it failed by
    /// itself, unless the server refused the request before: a good answer to a request that never
    /// gets whole would hide the failure.
    pub(super) fn halt(self) -> Option<io::Result<Head>> {
        let counts = self.halted || is_refusal(&self.came);
        self.came.filter(|_| counts)
    }

    /// Queues the end of the message if the body is `whole`. Gives why the connection broke.
    pub(super) fn end_frames(mut self, whole: bool) -> Option<io::Error> {
        if let Some(Err(cause)) = self.came {
            return Some(cause);
        }
        if self.ended || !whole {
            return None;
        }
        self.frames
            .as_mut()?
            .queue(self.connection, b"", true)
            .err()
    }

    /// Queues the end of the body, which goes out while the answer is awaited or read. Gives the
    /// head of the answer if it came already.
    pub(super) fn end(self) -> io::Result<Option<Head>> {
        if !self.ended {
            let parts = [&self.head, END].map(IoSlice::new);
            self.connection.link.queue(&parts)?;
        }
        self.came.transpose()
    }
}

fn is_refusal(came: &Option<io::Result<Head>>) -> bool {
    matches!(came, Some(Ok(head)) if !head.is_success())
}
