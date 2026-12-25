//! The bytes of 1 connection: a TCP stream, and the layers of TLS over it.
//!
//! Whoever asks a link for bytes polls the socket itself. No task stands between them, so a piece
//! of an answer costs 1 wake and 1 read.

use std::io::{self, IoSlice, Read, Write};
use std::mem::{self, MaybeUninit};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker, ready};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection};
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use super::url::bare;
use crate::limits::HTTP_NAP_MAX_BYTES;

pub enum Link {
    Tcp(Tcp),
    Tls(Box<Tls>),
}

pub struct Tcp {
    stream: TcpStream,
    /// Queued bytes. Those before `written` are out.
    queue: Vec<u8>,
    written: usize,
    /// How often it may still be read.
    reads_left: usize,
    /// The system reports the socket as readable once this many bytes are here.
    wake_after: usize,
    /// More may be here than the system reported.
    is_unreported: bool,
}

pub struct Tls {
    /// What carries the encrypted bytes. TLS itself on the way to an `https` proxy.
    under: Link,
    session: ClientConnection,
    records: Records,
}

/// Follows where TLS records end, because rustls does not say what it holds of one that is not whole.
#[derive(Default)]
struct Records {
    head: [u8; RECORD_HEAD_BYTES],
    /// The bytes that came of the record that is not whole, its head included.
    held: usize,
}

/// A kind, a version, and the length of what follows in the last 2 bytes.
const RECORD_HEAD_BYTES: usize = 5;

impl Records {
    fn pass(&mut self, mut bytes: &[u8]) {
        while let Some(first) = bytes.first() {
            if self.held < RECORD_HEAD_BYTES {
                self.head[self.held] = *first;
                self.held += 1;
                bytes = &bytes[1..];
            }
            if self.held >= RECORD_HEAD_BYTES {
                let length = u16::from_be_bytes([self.head[3], self.head[4]]);
                let left = RECORD_HEAD_BYTES + usize::from(length) - self.held;
                let more = left.min(bytes.len());
                self.held += more;
                bytes = &bytes[more..];
                if more == left {
                    self.held = 0;
                }
            }
        }
    }
}

/// Makes the keys and the first message of a TLS connection to `host`. `Link::secured` sends it.
pub fn tls_session(config: &Arc<ClientConfig>, host: &str) -> io::Result<ClientConnection> {
    let name = ServerName::try_from(bare(host).to_owned()).map_err(io::Error::other)?;
    let mut session = ClientConnection::new(config.clone(), name).map_err(io::Error::other)?;
    // The writer of a request bounds what it queues.
    session.set_buffer_limit(None);
    Ok(session)
}

impl Link {
    pub fn tcp(stream: TcpStream) -> Link {
        Link::Tcp(Tcp {
            stream,
            queue: Vec::new(),
            written: 0,
            reads_left: usize::MAX,
            wake_after: 1,
            is_unreported: false,
        })
    }

    /// Fails the reads of the socket after the next `count`.
    pub fn bound_reads(&mut self, count: usize) {
        match self {
            Link::Tcp(tcp) => tcp.reads_left = count,
            Link::Tls(tls) => tls.under.bound_reads(count),
        }
    }

    /// Has the system wake nobody for the socket before `bytes` more arrived, what this link holds of
    /// them included. The end of the connection still wakes at once. Only Linux can do it.
    ///
    /// Whether it now takes less than before, so that something unreported may be here.
    pub fn wake_after(&mut self, bytes: usize) -> bool {
        match self {
            Link::Tcp(tcp) => tcp.set_wake_after(bytes.clamp(1, HTTP_NAP_MAX_BYTES)),
            Link::Tls(tls) => tls.under.wake_after(bytes.saturating_sub(tls.records.held)),
        }
    }

    /// Has the next read take what came without a report.
    pub fn look(&mut self) {
        match self {
            Link::Tcp(tcp) => tcp.is_unreported = true,
            Link::Tls(tls) => tls.under.look(),
        }
    }

    /// Does the TLS handshake of `session` over this link. The last flight of it may still be
    /// queued afterwards, and goes out with the first bytes sent.
    pub async fn secured(self, session: ClientConnection) -> io::Result<Link> {
        let mut tls = Tls {
            under: self,
            session,
            records: Records::default(),
        };
        std::future::poll_fn(|cx| tls.poll_handshake(cx)).await?;
        Ok(Link::Tls(Box::new(tls)))
    }

    /// Reads into `into`. 0 bytes mean that the peer ended the connection in order.
    pub fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<usize>> {
        match self {
            Link::Tcp(tcp) => {
                let left = tcp.reads_left.checked_sub(1);
                tcp.reads_left = left.ok_or_else(|| io::Error::other("too much to read"))?;
                if mem::take(&mut tcp.is_unreported)
                    && let Some(read) = tcp.read_unreported(into)
                {
                    return Poll::Ready(read);
                }
                let before = into.filled().len();
                ready!(Pin::new(&mut tcp.stream).poll_read(cx, into))?;
                Poll::Ready(Ok(into.filled().len() - before))
            }
            Link::Tls(tls) => tls.poll_read(cx, into),
        }
    }

    /// Queues `parts` as if they were 1 text. `poll_flush` sends what is queued.
    pub fn queue(&mut self, parts: &[IoSlice<'_>]) -> io::Result<()> {
        match self {
            Link::Tcp(tcp) => {
                parts
                    .iter()
                    .for_each(|part| tcp.queue.extend_from_slice(part));
                Ok(())
            }
            Link::Tls(tls) => tls.queue(parts).map(drop),
        }
    }

    pub fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Link::Tcp(tcp) => tcp.poll_flush(cx),
            Link::Tls(tls) => tls.poll_flush(cx),
        }
    }

    /// Ends a connection that no other request goes out on.
    pub fn end(mut self) {
        if let Link::Tls(tls) = &mut self
            && !tls.session.wants_write()
        {
            tls.end(&mut Context::from_waker(Waker::noop()));
        }
    }

    pub fn is_flushed(&self) -> bool {
        match self {
            Link::Tcp(tcp) => tcp.queue.is_empty(),
            Link::Tls(tls) => !tls.session.wants_write() && tls.under.is_flushed(),
        }
    }

    #[cfg(test)]
    pub fn waiting_bytes(&self) -> usize {
        match self {
            Link::Tcp(tcp) => tcp.queue.len() - tcp.written,
            Link::Tls(_) => unimplemented!("rustls does not say"),
        }
    }

    /// Sends the encrypted `parts` of a layer above, or some of them.
    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        parts: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_flush(cx))?;
        match self {
            Link::Tcp(tcp) => Pin::new(&mut tcp.stream).poll_write_vectored(cx, parts),
            Link::Tls(tls) => {
                let queued = tls.queue(parts)?;
                match tls.poll_flush(cx) {
                    Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                    _ => Poll::Ready(Ok(queued)),
                }
            }
        }
    }
}

impl Tcp {
    fn set_wake_after(&mut self, bytes: usize) -> bool {
        // A mark that is too low only wakes sooner, so it need not follow each small step up.
        if bytes >= self.wake_after && bytes < 2 * self.wake_after {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let mark = bytes as libc::c_int;
            // SAFETY: the pointer and the size are those of `mark`.
            let set = unsafe {
                libc::setsockopt(
                    self.stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_RCVLOWAT,
                    (&raw const mark).cast(),
                    size_of_val(&mark) as libc::socklen_t,
                )
            };
            if set != 0 {
                return false;
            }
        }
        // Linux before 4.17 does not report what is already here.
        let is_less = bytes < self.wake_after;
        self.is_unreported |= is_less;
        self.wake_after = bytes;
        is_less
    }

    /// Reads past tokio, which only reads a socket that the system reported. `None` when nothing is here.
    fn read_unreported(&mut self, into: &mut ReadBuf<'_>) -> Option<io::Result<usize>> {
        let free = into.initialize_unfilled();
        // SAFETY: `recv` only writes initialized bytes.
        let raw = unsafe { &mut *(&raw mut *free as *mut [MaybeUninit<u8>]) };
        match SockRef::from(&self.stream).recv(raw) {
            Ok(read) => {
                self.is_unreported = read == free.len();
                into.advance(read);
                Some(Ok(read))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
            Err(error) => Some(Err(error)),
        }
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.written < self.queue.len() {
            let rest = &self.queue[self.written..];
            match ready!(Pin::new(&mut self.stream).poll_write(cx, rest))? {
                0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                sent => self.written += sent,
            }
        }
        // A large body leaves nothing behind on an idle connection.
        self.queue = Vec::new();
        self.written = 0;
        Poll::Ready(Ok(()))
    }
}

impl Tls {
    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.session.is_handshaking() {
            // It reads even while the socket takes no more, so 2 full sockets cannot wait for
            // each other.
            if let Poll::Ready(Err(error)) = self.poll_flush(cx) {
                return Poll::Ready(Err(error));
            }
            if ready!(self.poll_receive(cx))? == 0 {
                let error = io::Error::new(io::ErrorKind::UnexpectedEof, "tls handshake eof");
                return Poll::Ready(Err(error));
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<usize>> {
        loop {
            match self.session.reader().read(into.initialize_unfilled()) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(error)),
                Ok(0) => {
                    self.end(cx);
                    return Poll::Ready(Ok(0));
                }
                Ok(read) => {
                    into.advance(read);
                    return Poll::Ready(Ok(read));
                }
            }
            ready!(self.poll_receive(cx))?;
        }
    }

    /// Tells the peer that TLS ends here in order.
    fn end(&mut self, cx: &mut Context<'_>) {
        self.session.send_close_notify();
        // Nobody waits for it, so a socket that takes no more gets the plain end only.
        let _ = self.poll_flush(cx);
    }

    /// Reads encrypted bytes from below once, and decrypts the records they complete. rustls
    /// takes care of session tickets, key updates and alerts among them.
    fn poll_receive(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let mut under = Blocking {
            link: &mut self.under,
            records: Some(&mut self.records),
            cx,
        };
        let read = match self.session.read_tls(&mut under) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
            read => read?,
        };
        let processed = self.session.process_new_packets();
        if self.session.wants_write() && !self.session.is_handshaking() || processed.is_err() {
            // The answer to a key update, or the alert that says why the connection ends. It goes
            // out if the socket takes it now, and an error of it shows at the next read.
            let _ = self.poll_flush(cx);
        }
        processed.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Poll::Ready(Ok(read))
    }

    fn queue(&mut self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
        self.session.writer().write_vectored(parts)
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.session.wants_write() {
            let mut under = Blocking {
                link: &mut self.under,
                records: None,
                cx,
            };
            match self.session.write_tls(&mut under) {
                Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
                sent => sent?,
            };
        }
        self.under.poll_flush(cx)
    }
}

/// A link as rustls reads and writes it. `WouldBlock` stands for a wait, whose waker is set.
struct Blocking<'a, 'b> {
    link: &'a mut Link,
    records: Option<&'a mut Records>,
    cx: &'a mut Context<'b>,
}

impl Read for Blocking<'_, '_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        match self.link.poll_read(self.cx, &mut ReadBuf::new(into)) {
            Poll::Ready(read) => {
                if let (Ok(read), Some(records)) = (&read, &mut self.records) {
                    records.pass(&into[..*read]);
                }
                read
            }
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }
}

impl Write for Blocking<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(bytes)])
    }

    fn write_vectored(&mut self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
        match self.link.poll_write(self.cx, parts) {
            Poll::Ready(written) => written,
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
