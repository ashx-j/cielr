//! A WebSocket (RFC 6455) over a connection that began as HTTP.

use std::future::poll_fn;
use std::io::{self, IoSlice};
use std::ops::Range;
use std::pin::pin;
use std::task::{Context, Poll, Waker, ready};
use std::time::SystemTime;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::task::unconstrained;

use super::connection::Connection;
use super::upload::{Body, Upload};
use super::{Connected, Error, Length, Unanswered};
use crate::limits::{HTTP_IDLE_READS_MAX, SOCKET_QUIET, SSE_EVENT_MAX_BYTES};

const CONTINUED: u8 = 0;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

/// Whether nobody waits for a message, so that it is as if it never came.
pub type Skips = fn(&[u8]) -> bool;

/// The last frame of a message has this bit next to its kind.
const LAST: u8 = 0x80;

/// What every server adds to the key of the handshake before it hashes it.
const ACCEPT_SUFFIX: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// An open WebSocket. Dropping it closes the connection.
pub struct Socket {
    connection: Connection,
    /// A message that came in several frames, as far as it is here.
    parts: Vec<u8>,
    /// `parts` was handed out whole, so the next message starts it again.
    taken: bool,
    /// When the server last said something, by the clock on the wall: the others stand still while
    /// a laptop sleeps. The handshake does not count, since a proxy may answer it alone.
    heard: SystemTime,
    /// The server has a ping to answer.
    asked: bool,
    skips: Skips,
}

/// How a server answered `Connected::upgrade`.
pub enum Upgraded {
    Socket(Box<Socket>),
    /// With this status.
    Refused(u16),
}

impl Connected {
    /// Sends the request as the handshake of a WebSocket.
    pub async fn upgrade(mut self, skips: Skips) -> Result<Upgraded, Error> {
        let key = STANDARD.encode(random::<16>());
        let mut head = self.head(Length::NoBody);
        head.truncate(head.len() - b"\r\n".len());
        let lines = format!(
            "connection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\n\
             sec-websocket-key: {key}\r\n\r\n"
        );
        head.extend_from_slice(lines.as_bytes());
        let sent = self.connection.link.queue(&[IoSlice::new(&head)]);
        sent.map_err(|cause| self.failed(cause))?;
        let head = poll_fn(|cx| self.connection.poll_head(cx)).await;
        let head = head.map_err(|cause| self.failed(cause))?;
        if head.status != 101 {
            return Ok(Upgraded::Refused(head.status));
        }
        if head.headers.text("sec-websocket-accept") != Some(accept(&key).as_str()) {
            let cause = io::Error::other("the server accepted another WebSocket");
            return Err(self.failed(cause));
        }
        Ok(Upgraded::Socket(Box::new(Socket {
            connection: self.connection,
            parts: Vec::new(),
            taken: false,
            heard: SystemTime::UNIX_EPOCH,
            asked: false,
            skips,
        })))
    }
}

pub fn accept(key: &str) -> String {
    let text = format!("{key}{ACCEPT_SUFFIX}");
    STANDARD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, text.as_bytes()))
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    (SystemRandom::new().fill(&mut bytes)).expect("the system gives random bytes");
    bytes
}

/// The frames of 1 message that goes out while it is written.
pub(super) struct Frames {
    begun: bool,
    masked: Vec<u8>,
    skips: Skips,
}

impl Frames {
    pub(super) fn new(skips: Skips) -> Frames {
        Frames {
            begun: false,
            masked: Vec::new(),
            skips,
        }
    }

    /// Whether the server ended the message that goes out, by what of its own nobody read yet.
    pub(super) fn are_refused(&self, unread: &[u8]) -> bool {
        has_message(unread, self.skips)
    }

    /// Queues `bytes` as the next frame, which is the `last` one or not.
    pub(super) fn queue(
        &mut self,
        connection: &mut Connection,
        bytes: &[u8],
        last: bool,
    ) -> io::Result<()> {
        let kind = if self.begun { CONTINUED } else { TEXT };
        self.begun = true;
        let first = if last { kind | LAST } else { kind };
        queue_frame(connection, &mut self.masked, first, bytes)
    }
}

/// Queues 1 frame, masked as a client has to.
fn queue_frame(
    connection: &mut Connection,
    masked: &mut Vec<u8>,
    first: u8,
    bytes: &[u8],
) -> io::Result<()> {
    let mut head = vec![first];
    match bytes.len() {
        len @ 0..126 => head.push(0x80 | len as u8),
        len @ 126..0x1_0000 => {
            head.push(0x80 | 126);
            head.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            head.push(0x80 | 127);
            head.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    let mask = random::<4>();
    head.extend_from_slice(&mask);
    masked.clear();
    masked.extend_from_slice(bytes);
    // 4 bytes at a time, since a whole request can have several MB.
    let (groups, rest) = masked.as_chunks_mut();
    for group in groups {
        *group = (u32::from_ne_bytes(*group) ^ u32::from_ne_bytes(mask)).to_ne_bytes();
    }
    (rest.iter_mut().zip(mask)).for_each(|(byte, key)| *byte ^= key);
    connection
        .link
        .queue(&[&head[..], masked].map(IoSlice::new))
}

/// The start of a frame the server sent.
struct Frame {
    first: u8,
    /// The bytes in front of its content.
    head: usize,
    len: usize,
}

/// Reads the start of a frame, `None` while it is not whole.
fn parse(bytes: &[u8]) -> Result<Option<Frame>, &'static str> {
    let [first, second, rest @ ..] = bytes else {
        return Ok(None);
    };
    if first & 0x70 != 0 || second & 0x80 != 0 {
        return Err("the server sent a frame that no WebSocket has");
    }
    let (head, len) = match second {
        126 => match rest.first_chunk() {
            Some(len) => (4, u64::from(u16::from_be_bytes(*len))),
            None => return Ok(None),
        },
        127 => match rest.first_chunk() {
            Some(len) => (10, u64::from_be_bytes(*len)),
            None => return Ok(None),
        },
        len => (2, u64::from(*len)),
    };
    if len > SSE_EVENT_MAX_BYTES as u64 {
        return Err("the server sent a frame past the size limit");
    }
    Ok(Some(Frame {
        first: *first,
        head,
        len: len as usize,
    }))
}

/// Whether `bytes` hold the end of the WebSocket or a whole message that is not skipped. One in
/// several frames does not count.
fn has_message(mut bytes: &[u8], skips: Skips) -> bool {
    loop {
        let frame = match parse(bytes) {
            Ok(Some(frame)) => frame,
            Ok(None) => return false,
            Err(_) => return true,
        };
        let Some(after) = bytes.get(frame.head + frame.len..) else {
            return false;
        };
        let content = &bytes[frame.head..][..frame.len];
        match (frame.first & !LAST, frame.first & LAST != 0) {
            (PING | PONG | CONTINUED, _) | (TEXT | BINARY, false) => {}
            (TEXT | BINARY, true) if skips(content) => {}
            _ => return true,
        }
        bytes = after;
    }
}

/// Where a message is.
enum Place {
    Buffer(Range<usize>),
    Parts,
}

impl Socket {
    /// Sends 1 message, which `body` writes. What the server says before it has all of it is a
    /// refusal, which ends the message. `message` then gives it.
    pub async fn send<B: Body>(&mut self, body: &B) -> Result<(), Unanswered<B::Error>> {
        let mut upload = Upload::of_frames(&mut self.connection, self.skips);
        let written = body.write_to(&mut upload).await;
        let broken = upload.end_frames(written.is_ok());
        if has_message(self.connection.unread(), self.skips) {
            return Ok(());
        }
        match broken {
            Some(cause) => Err(Unanswered::Http(Error::Body(cause))),
            None => written.map_err(Unanswered::Body),
        }
    }

    /// The next message, `None` when the server closed the WebSocket.
    pub async fn message(&mut self) -> io::Result<Option<&[u8]>> {
        Ok(match poll_fn(|cx| self.poll_message(cx)).await? {
            Some(Place::Buffer(range)) => Some(self.connection.taken(range)),
            Some(Place::Parts) => Some(&self.parts),
            None => None,
        })
    }

    fn poll_message(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Place>>> {
        if std::mem::take(&mut self.taken) {
            self.parts = Vec::new();
        }
        loop {
            let unread = self.connection.unread();
            let frame = parse(unread).map_err(io::Error::other)?;
            let Some(frame) = frame.filter(|frame| unread.len() >= frame.head + frame.len) else {
                match ready!(self.connection.poll_fill(cx))? {
                    0 => return Poll::Ready(Ok(None)),
                    _ => continue,
                }
            };
            let content = self.connection.take(frame.head, frame.len);
            self.heard = SystemTime::now();
            match (frame.first & !LAST, frame.first & LAST != 0) {
                (PING, _) => {
                    let said = self.connection.taken(content).to_vec();
                    let (connection, kind) = (&mut self.connection, PONG | LAST);
                    queue_frame(connection, &mut Vec::new(), kind, &said)?;
                }
                (PONG, _) => self.asked = false,
                (CLOSE, _) => {
                    let _ = queue_frame(&mut self.connection, &mut Vec::new(), CLOSE | LAST, &[]);
                    let _ = self.connection.link.poll_flush(cx);
                    return Poll::Ready(Ok(None));
                }
                (TEXT | BINARY, true) => {
                    if !(self.skips)(self.connection.taken(content.clone())) {
                        return Poll::Ready(Ok(Some(Place::Buffer(content))));
                    }
                }
                (TEXT | BINARY | CONTINUED, last) => {
                    if self.parts.len() + content.len() > SSE_EVENT_MAX_BYTES {
                        let why = "the server sent a message past the size limit";
                        return Poll::Ready(Err(io::Error::other(why)));
                    }
                    (self.parts).extend_from_slice(self.connection.taken(content));
                    if last && (self.skips)(&self.parts) {
                        self.parts = Vec::new();
                    } else if last {
                        self.taken = true;
                        return Poll::Ready(Ok(Some(Place::Parts)));
                    }
                }
                _ => {
                    let why = "the server sent a frame of an unknown kind";
                    return Poll::Ready(Err(io::Error::other(why)));
                }
            }
        }
    }

    /// Asks the server whether it is still there, unless it said something a moment ago or was asked
    /// already.
    pub fn ask(&mut self) -> io::Result<()> {
        if self.asked || !self.is_quiet() {
            return Ok(());
        }
        self.asked = true;
        queue_frame(&mut self.connection, &mut Vec::new(), PING | LAST, &[])?;
        // What the system does not take now goes out with the next read.
        match (self.connection.link).poll_flush(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(sent) => sent,
            Poll::Pending => Ok(()),
        }
    }

    fn is_quiet(&self) -> bool {
        // A clock that was set back says nothing.
        (self.heard.elapsed()).map_or(true, |since| since > SOCKET_QUIET)
    }

    /// Has the server be quiet for longer than `SOCKET_QUIET`.
    #[cfg(test)]
    pub fn be_quiet(&mut self) {
        self.heard = SystemTime::UNIX_EPOCH;
    }

    /// Asks the server like `ask`, and waits until it says something. Fails when no message can go
    /// out on it.
    pub async fn answers(&mut self) -> io::Result<()> {
        self.ask()?;
        poll_fn(|cx| match self.poll_unusable(cx) {
            Poll::Ready(()) => {
                Poll::Ready(Err(io::Error::other("the server closed the WebSocket")))
            }
            Poll::Pending if self.is_quiet() => Poll::Pending,
            Poll::Pending => Poll::Ready(Ok(())),
        })
        .await
    }

    /// Answers the server's pings until no other message can go out. Between 2 requests a server
    /// says nothing else, so a message, a close or an error ends it.
    pub fn poll_unusable(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.connection.link.bound_reads(HTTP_IDLE_READS_MAX);
        let said = pin!(unconstrained(poll_fn(|cx| self.poll_message(cx).map(drop)))).poll(cx);
        self.connection.link.bound_reads(usize::MAX);
        said
    }
}

#[cfg(test)]
mod tests {
    use super::{accept, has_message, parse};

    /// The example of RFC 6455, section 1.3.
    #[test]
    fn a_key_is_accepted_as_the_standard_says() {
        let accepted = accept("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(accepted, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn the_start_of_a_frame_says_how_long_it_is() {
        let head = |bytes: &[u8]| parse(bytes).map(|f| f.map(|f| (f.first, f.head, f.len)));
        assert_eq!(head(&[0x81, 5]), Ok(Some((0x81, 2, 5))));
        assert_eq!(head(&[0x01, 126, 1, 0]), Ok(Some((1, 4, 256))));
        assert_eq!(
            head(&[0x81, 127, 0, 0, 0, 0, 0, 1, 0, 0]),
            Ok(Some((0x81, 10, 65536)))
        );
        for short in [
            &[0x81][..],
            &[0x81, 126, 1],
            &[0x81, 127, 0, 0, 0, 0, 0, 1, 0],
        ] {
            assert_eq!(head(short), Ok(None));
        }
        assert!(head(&[0xc1, 5]).is_err(), "compressed");
        assert!(head(&[0x81, 0x85]).is_err(), "masked");
        assert!(
            head(&[0x81, 127, 1, 0, 0, 0, 0, 0, 0, 0]).is_err(),
            "too long"
        );
    }
    #[test]
    fn only_a_message_or_the_end_ends_an_upload() {
        const PONG: &[u8] = &[0x8a, 2, b'h', b'i'];
        const NEWS: &[u8] = &[0x81, 4, b'n', b'e', b'w', b's'];
        const NO: &[u8] = &[0x81, 2, b'n', b'o'];
        for (bytes, ends) in [
            (vec![], false),
            (PONG.to_vec(), false),
            ([PONG, PONG].concat(), false),
            (PONG[..3].to_vec(), false),
            ([NEWS, PONG, NEWS].concat(), false),
            (NO[..3].to_vec(), false),
            ([PONG, NO].concat(), true),
            ([NEWS, NO].concat(), true),
            ([&[1, 1, b'n'], PONG, &[0x80, 1, b'o'], NO].concat(), true),
            ([PONG, &[0x88, 0]].concat(), true),
        ] {
            assert_eq!(
                has_message(&bytes, |said| said == b"news"),
                ends,
                "{bytes:?}"
            );
        }
    }
}
