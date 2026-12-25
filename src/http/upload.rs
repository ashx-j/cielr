//! Sends a request whose body is written while it goes out, so it is never whole in memory.

use std::future::poll_fn;
use std::io::{self, IoSlice};

use tokio::task::yield_now;
use tokio::time::{Instant, timeout_at};

use super::body::Arriving;
use super::connection::Connection;
use super::head::Head;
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
            let mut sent = self.queue(chunk);
            if sent.is_ok() && !self.ended && self.queued == PIECES_AT_ONCE * PIECE {
                sent = self.send().await;
            }
            self.halted = sent.is_err();
            sent?;
        }
        Ok(())
    }

    fn queue(&mut self, chunk: &[u8]) -> Result<(), Halted> {
        let mut front = std::mem::take(&mut self.head);
        front.extend_from_slice(format!("{:X}\r\n", chunk.len()).as_bytes());
        let end = if self.ended { END } else { b"" };
        // In 1 call, because each one starts a TLS record.
        let parts = [&front, chunk, b"\r\n", end].map(IoSlice::new);
        self.queued += chunk.len();
        self.connection.link.queue(&parts).map_err(|error| {
            self.came = Some(Err(error));
            Halted
        })
    }

    /// Waits until the socket took all that is queued. A server that starts its answer may want the
    /// whole request before it goes on, so an early head does not end the body.
    async fn send(&mut self) -> Result<(), Halted> {
        self.queued = 0;
        // Lets the runtime see an answer first, which Windows drops when a write fails.
        yield_now().await;
        if self.came.is_none() {
            self.came = poll_fn(|cx| self.connection.poll_send(cx)).await;
            self.answer = match &self.came {
                None => return Ok(()),
                Some(Ok(head)) => head.framing(false).ok().map(Arriving::new),
                Some(Err(_)) => None,
            };
        }
        if is_refusal(&self.came) {
            return self.send_refused().await;
        }
        let answer = self.answer.as_mut().ok_or(Halted)?;
        poll_fn(|cx| self.connection.poll_send_on(cx, answer)).await
    }

    /// `send` after the server refused the request, until `refused_until`. Whoever refuses one often
    /// closes the connection right after the words, and a write to a closed one would lose those that
    /// nobody read yet. So it goes on only once a pause brought no more of them.
    async fn send_refused(&mut self) -> Result<(), Halted> {
        let answer = self.answer.as_mut().ok_or(Halted)?;
        let connection = &mut *self.connection;
        while self.heard != Some(connection.unread().len()) {
            self.heard = Some(connection.unread().len());
            let pause = self.refused_until.min(Instant::now() + MODEL_REFUSAL_PAUSE);
            let more = poll_fn(|cx| connection.poll_more(cx, answer));
            timeout_at(pause, more).await.unwrap_or(Ok(()))?;
        }
        let sent = poll_fn(|cx| connection.poll_send_on(cx, answer));
        (timeout_at(self.refused_until, sent).await).unwrap_or(Err(Halted))?;
        let in_time = Instant::now() < self.refused_until;
        in_time.then_some(()).ok_or(Halted)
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
