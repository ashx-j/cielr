//! Sends a request whose body is written while it goes out, so it is never whole in memory.

use std::future::poll_fn;
use std::io::{self, IoSlice};

use tokio::task::yield_now;
use tokio::time::{Instant, timeout_at};

use super::body::Arriving;
use super::connection::Connection;
use super::head::Head;
use crate::limits::MODEL_REFUSAL_PAUSE;

/// The body bytes in 1 chunk. With the chunk's size line and line ends they fill 1 TLS record.
pub const PIECE: usize = 16 * 1024 - 8;

/// Chunks that go to the socket in 1 write. Fewer, larger writes cost less, and the queued ones
/// are all that a request holds of its body.
pub const PIECES_AT_ONCE: usize = 4;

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
    /// What goes out before the next piece: the request's head at first, the end of the last
    /// chunk later.
    front: Vec<u8>,
    /// Chunks queued since the last write.
    queued: usize,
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
            front: head,
            queued: 0,
            came: None,
            answer: None,
            heard: None,
            refused_until,
            halted: false,
        }
    }

    /// Sends `bytes` in chunks of a `PIECE`. Give it whole ones, except at the end of the body.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Halted> {
        for piece in bytes.chunks(PIECE) {
            self.halted = !self.goes_on(piece).await;
            if self.halted {
                return Err(Halted);
            }
        }
        Ok(())
    }

    /// Queues `piece` as 1 chunk. With enough of them it waits until the socket took all. A server
    /// that starts its answer may want the whole request before it goes on, so an early head does not
    /// end the body. `false` when it is no use to go on.
    async fn goes_on(&mut self, piece: &[u8]) -> bool {
        let size = format!("{:X}\r\n", piece.len());
        self.front.extend_from_slice(size.as_bytes());
        let queued = (self.connection.link).queue(&[&self.front, piece].map(IoSlice::new));
        self.front.clear();
        self.front.extend_from_slice(b"\r\n");
        if let Err(error) = queued {
            self.came = Some(Err(error));
            return false;
        }
        self.queued += 1;
        // A shorter piece is the last one, and goes out together with the end.
        if self.queued < PIECES_AT_ONCE || piece.len() < PIECE {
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

    /// Queues the end of the body, which goes out while the answer is awaited or read. Gives the
    /// head of the answer if it came already.
    pub(super) fn end(self) -> io::Result<Option<Head>> {
        let parts = [self.front.as_slice(), b"0\r\n\r\n"];
        self.connection.link.queue(&parts.map(IoSlice::new))?;
        self.came.transpose()
    }
}

fn is_refusal(came: &Option<io::Result<Head>>) -> bool {
    matches!(came, Some(Ok(head)) if !head.is_success())
}
