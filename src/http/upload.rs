//! Sends a request whose body is written while it goes out, so it is never whole in memory.

use std::future::poll_fn;
use std::io::{self, IoSlice};

use serde::Serialize;
use tokio::task::yield_now;

use super::body::Arriving;
use super::connection::Connection;
use super::head::Head;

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
    /// Body bytes that wait for more to fill a chunk.
    piece: Vec<u8>,
    /// Chunks queued since the last write.
    queued: usize,
    /// The head of an answer that came before the body was whole, or why the connection broke.
    came: Option<io::Result<Head>>,
    /// The body of an early answer that the rest of the request may still matter for.
    answer: Option<Arriving>,
    /// Whether the source was told to stop.
    halted: bool,
}

impl<'a> Upload<'a> {
    /// `head` is the text of the request's head.
    pub(super) fn new(connection: &'a mut Connection, head: Vec<u8>) -> Upload<'a> {
        Upload {
            connection,
            front: head,
            piece: Vec::with_capacity(PIECE),
            queued: 0,
            came: None,
            answer: None,
            halted: false,
        }
    }

    pub async fn write(&mut self, mut bytes: &[u8]) -> Result<(), Halted> {
        while self.piece.len() + bytes.len() >= PIECE {
            let (now, rest) = bytes.split_at(PIECE - self.piece.len());
            let piece = std::mem::take(&mut self.piece);
            self.send(&piece, now).await?;
            self.piece = piece;
            self.piece.clear();
            bytes = rest;
        }
        self.piece.extend_from_slice(bytes);
        Ok(())
    }

    /// Writes `value`, which has only string keys, as JSON.
    pub async fn write_json<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Halted> {
        serde_json::to_writer(&mut self.piece, value).expect("the value has only string keys");
        if self.piece.len() < PIECE {
            return Ok(());
        }
        let mut text = std::mem::take(&mut self.piece);
        let whole = text.len() - text.len() % PIECE;
        for piece in text[..whole].chunks(PIECE) {
            self.send(piece, b"").await?;
        }
        text.drain(..whole);
        text.shrink_to(PIECE);
        self.piece = text;
        Ok(())
    }

    /// Queues `start` and `rest` as 1 chunk. With enough of them it waits until the socket took
    /// all. A server that starts a good answer may want the whole request before it goes on, so an
    /// early head ends the body only when it says that the request failed.
    async fn send(&mut self, start: &[u8], rest: &[u8]) -> Result<(), Halted> {
        self.halted = !self.goes_on(start, rest).await;
        if self.halted { Err(Halted) } else { Ok(()) }
    }

    /// `send`, `false` when it is no use to go on.
    async fn goes_on(&mut self, start: &[u8], rest: &[u8]) -> bool {
        let size = format!("{:X}\r\n", start.len() + rest.len());
        self.front.extend_from_slice(size.as_bytes());
        let queued = (self.connection.link).queue(&[&self.front, start, rest].map(IoSlice::new));
        self.front.clear();
        self.front.extend_from_slice(b"\r\n");
        if let Err(error) = queued {
            self.came = Some(Err(error));
            return false;
        }
        self.queued += 1;
        if self.queued < PIECES_AT_ONCE {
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
                Some(Ok(head)) if head.is_success() => head.framing(false).ok().map(Arriving::new),
                Some(_) => None,
            };
        }
        match &mut self.answer {
            Some(answer) => poll_fn(|cx| connection.poll_send_on(cx, answer)).await,
            None => false,
        }
    }

    #[cfg(test)]
    pub fn waiting_bytes(&self) -> usize {
        self.connection.link.waiting_bytes()
    }

    /// What made the source stop, `None` if it failed by itself. An answer counts only in the
    /// first case, since a good one to a request that never gets whole would hide the failure.
    pub(super) fn halt(self) -> Option<io::Result<Head>> {
        self.came.filter(|_| self.halted)
    }

    /// Queues the end of the body, which goes out while the answer is awaited or read. Gives the
    /// head of the answer if it came already.
    pub(super) fn end(mut self) -> io::Result<Option<Head>> {
        if !self.piece.is_empty() {
            let size = format!("{:X}\r\n", self.piece.len());
            self.front.extend_from_slice(size.as_bytes());
            self.piece.extend_from_slice(b"\r\n");
        }
        let parts = [&self.front, &self.piece, b"0\r\n\r\n".as_slice()];
        self.connection.link.queue(&parts.map(IoSlice::new))?;
        self.came.transpose()
    }
}
