//! Sends a request whose body is written while it goes out, so it is never whole in memory.

use std::future::poll_fn;
use std::io::{self, IoSlice};
use std::task::Poll;

use serde::Serialize;

use super::connection::Connection;
use super::head::Head;

/// The body bytes in 1 chunk. With the chunk's size line and line ends they fill 1 TLS record.
pub const PIECE: usize = 16 * 1024 - 8;

/// Chunks that go to the socket in 1 write. Fewer, larger writes cost less, and the queued ones
/// are all that a request holds of its body.
const PIECES_AT_ONCE: usize = 16;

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
    /// The answer that came before the body was whole, or why the connection broke.
    halted: Option<io::Result<Head>>,
}

impl<'a> Upload<'a> {
    /// `head` is the text of the request's head.
    pub(super) fn new(connection: &'a mut Connection, head: Vec<u8>) -> Upload<'a> {
        Upload {
            connection,
            front: head,
            piece: Vec::with_capacity(PIECE),
            queued: 0,
            halted: None,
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
    /// all.
    async fn send(&mut self, start: &[u8], rest: &[u8]) -> Result<(), Halted> {
        let size = format!("{:X}\r\n", start.len() + rest.len());
        self.front.extend_from_slice(size.as_bytes());
        let queued = (self.connection.link).queue(&[&self.front, start, rest].map(IoSlice::new));
        self.front.clear();
        self.front.extend_from_slice(b"\r\n");
        if let Err(error) = queued {
            self.halted = Some(Err(error));
            return Err(Halted);
        }
        self.queued += 1;
        if self.queued < PIECES_AT_ONCE {
            return Ok(());
        }
        self.queued = 0;
        let connection = &mut *self.connection;
        self.halted = poll_fn(|cx| {
            if let Poll::Ready(answer) = connection.poll_head(cx) {
                return Poll::Ready(Some(answer));
            }
            (connection.link.poll_flush(cx)).map(|sent| sent.err().map(Err))
        })
        .await;
        match self.halted {
            Some(_) => Err(Halted),
            None => Ok(()),
        }
    }

    pub(super) fn halted(self) -> Option<io::Result<Head>> {
        self.halted
    }

    /// Queues the end of the body, which the wait for the answer then sends.
    pub(super) fn end(mut self) -> io::Result<()> {
        if !self.piece.is_empty() {
            let size = format!("{:X}\r\n", self.piece.len());
            self.front.extend_from_slice(size.as_bytes());
            self.piece.extend_from_slice(b"\r\n");
        }
        let parts = [&self.front, &self.piece, b"0\r\n\r\n".as_slice()];
        self.connection.link.queue(&parts.map(IoSlice::new))
    }
}
