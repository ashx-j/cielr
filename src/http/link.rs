//! The bytes of 1 connection: a TCP stream, and the layers of TLS over it.
//!
//! Whoever asks a link for bytes polls the socket itself. No task stands between them, so a piece
//! of an answer costs 1 wake and 1 read.

use std::future::poll_fn;
use std::io::{self, IoSlice, Read, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker, ready};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, IoState};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::spawn_blocking;
use tokio::time::error::Elapsed;
use tokio::time::timeout_at;

use super::url::bare;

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
    /// How many bytes the system took.
    sent: u64,
}

pub struct Tls {
    /// What carries the encrypted bytes. TLS itself on the way to an `https` proxy.
    under: Link,
    session: ClientConnection,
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
            sent: 0,
        })
    }

    /// Fails the reads of the socket after the next `count`.
    pub fn bound_reads(&mut self, count: usize) {
        match self {
            Link::Tcp(tcp) => tcp.reads_left = count,
            Link::Tls(tls) => tls.under.bound_reads(count),
        }
    }

    /// Does the TLS handshake of `session` over this link. The last flight of it may still be
    /// queued afterwards, and goes out with the first bytes sent.
    pub async fn secured(self, session: ClientConnection) -> io::Result<Link> {
        let mut tls = Box::new(Tls {
            under: self,
            session,
        });
        while tls.session.is_handshaking() {
            poll_fn(|cx| tls.poll_flight(cx)).await?;
            let processed;
            (tls, processed) = processed_flight(tls).await?;
            poll_fn(|cx| {
                tls.after_records(cx, false, &processed);
                Poll::Ready(())
            })
            .await;
            processed.map_err(invalid)?;
        }
        Ok(Link::Tls(tls))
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

    /// How many bytes left cielR on this connection, the ones of TLS among them.
    pub fn sent(&self) -> u64 {
        match self {
            Link::Tcp(tcp) => tcp.sent,
            Link::Tls(tls) => tls.under.sent(),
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
            Link::Tcp(tcp) => {
                let sent = ready!(Pin::new(&mut tcp.stream).poll_write_vectored(cx, parts))?;
                tcp.sent += sent as u64;
                Poll::Ready(Ok(sent))
            }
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
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.written < self.queue.len() {
            let rest = &self.queue[self.written..];
            match ready!(Pin::new(&mut self.stream).poll_write(cx, rest))? {
                0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                sent => {
                    self.written += sent;
                    self.sent += sent as u64;
                }
            }
        }
        // A large body leaves nothing behind on an idle connection.
        self.queue = Vec::new();
        self.written = 0;
        Poll::Ready(Ok(()))
    }
}

impl Tls {
    /// Reads the next bytes of the handshake once.
    fn poll_flight(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // It reads even while the socket takes no more, so 2 full sockets cannot wait for each
        // other.
        if let Poll::Ready(Err(error)) = self.poll_flush(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(match ready!(self.poll_records(cx))? {
            0 => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "tls handshake eof",
            )),
            _ => Ok(()),
        })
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
                    // A request that still waits would go out with the end.
                    if !self.session.wants_write() {
                        self.end(cx);
                    }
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
        let read = ready!(self.poll_records(cx))?;
        let processed = self.session.process_new_packets();
        self.after_records(cx, read == 0, &processed);
        processed.map_err(invalid)?;
        Poll::Ready(Ok(read))
    }

    /// Reads encrypted bytes from below once.
    fn poll_records(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let mut under = Blocking {
            link: &mut self.under,
            cx,
        };
        match self.session.read_tls(&mut under) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            read => Poll::Ready(read),
        }
    }

    /// Sends what rustls has to say about the records it `processed`, unless the connection ended with
    /// them, or without a word of TLS (`is_cut`). A request that still waits has not gone out then.
    fn after_records(
        &mut self,
        cx: &mut Context<'_>,
        is_cut: bool,
        processed: &Result<IoState, rustls::Error>,
    ) {
        let ended = is_cut || (processed.as_ref()).is_ok_and(|state| state.peer_has_closed());
        let answers = self.session.wants_write() && !self.session.is_handshaking() && !ended;
        if answers || processed.is_err() {
            // The answer to a key update, or the alert that says why the connection ends. It goes
            // out if the socket takes it now, and an error of it shows at the next read.
            let _ = self.poll_flush(cx);
        }
    }

    /// Takes all of `parts` or fails, since nobody would send the rest of a part.
    fn queue(&mut self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
        let whole = parts.iter().map(|part| part.len()).sum();
        match self.session.writer().write_vectored(parts)? {
            taken if taken == whole => Ok(whole),
            _ => Err(io::ErrorKind::WriteZero.into()),
        }
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.session.wants_write() {
            let mut under = Blocking {
                link: &mut self.under,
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

fn invalid(error: rustls::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// The checks of servers' certificates that Windows makes itself. One may ask the network for up to
/// 10 s, so it runs on the blocking pool. Only 1 runs at a time, since it goes on when its request is
/// cancelled, and many would fill the pool.
pub struct Checks {
    turn: Semaphore,
    /// How long the checks before took, and when the one that runs began.
    took: Mutex<(Duration, Option<Instant>)>,
}

pub static CHECKS: Checks = Checks::new();

/// A check that runs.
struct Check {
    checks: &'static Checks,
    _turn: SemaphorePermit<'static>,
}

impl Checks {
    const fn new() -> Checks {
        Checks {
            turn: Semaphore::const_new(1),
            took: Mutex::new((Duration::ZERO, None)),
        }
    }

    pub async fn run<T: Send + 'static>(
        &'static self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let turn = self.turn.acquire().await.map_err(io::Error::other)?;
        let check = self.begin(turn);
        let done = spawn_blocking(move || {
            let _check = check;
            work()
        });
        Ok(done.await?)
    }

    fn begin(&'static self, turn: SemaphorePermit<'static>) -> Check {
        self.took().1 = Some(Instant::now());
        Check {
            checks: self,
            _turn: turn,
        }
    }

    /// `timeout` for a connection that is made. The time in which a check runs, its own or another
    /// one's, does not count.
    pub async fn timeout<T>(
        &self,
        limit: Duration,
        mut connected: impl Future<Output = T> + Unpin,
    ) -> Result<T, Elapsed> {
        let (start, before) = (tokio::time::Instant::now(), all(&self.took()));
        let mut checked = Duration::ZERO;
        loop {
            let done = timeout_at(start + limit + checked, &mut connected).await;
            let now = all(&self.took()).saturating_sub(before);
            if done.is_ok() || now <= checked {
                return done;
            }
            checked = now;
        }
    }

    fn took(&self) -> MutexGuard<'_, (Duration, Option<Instant>)> {
        self.took.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Check {
    fn drop(&mut self) {
        let mut took = self.checks.took();
        *took = (all(&took), None);
    }
}

/// How long all checks took. The lock is held meanwhile, or a check that ends would turn it back.
fn all((before, since): &(Duration, Option<Instant>)) -> Duration {
    *before + since.map_or(Duration::ZERO, |since| since.elapsed())
}

/// Lets rustls process what was read of a handshake, the server's certificate among it.
async fn processed_flight(
    mut tls: Box<Tls>,
) -> io::Result<(Box<Tls>, Result<IoState, rustls::Error>)> {
    if !cfg!(windows) {
        let processed = tls.session.process_new_packets();
        return Ok((tls, processed));
    }
    let process = move || {
        let processed = tls.session.process_new_packets();
        (tls, processed)
    };
    CHECKS.run(process).await
}

/// A link as rustls reads and writes it. `WouldBlock` stands for a wait, whose waker is set.
struct Blocking<'a, 'b> {
    link: &'a mut Link,
    cx: &'a mut Context<'b>,
}

impl Read for Blocking<'_, '_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        match self.link.poll_read(self.cx, &mut ReadBuf::new(into)) {
            Poll::Ready(read) => read,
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

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, IoSlice};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio::net::TcpStream;

    use super::{Checks, Link, Tls, all, tls_session};
    use crate::model::testkit::run;
    use crate::tls;

    #[test]
    fn a_slow_check_of_a_certificate_takes_no_time_from_a_connection() {
        static CHECKS: Checks = Checks::new();
        const LIMIT: Duration = Duration::from_millis(200);
        const CHECK: Duration = Duration::from_millis(300);
        run(Duration::from_secs(10), async {
            let check = || CHECKS.run(|| std::thread::sleep(CHECK));
            // The check of another server comes first.
            let other = tokio::spawn(check());
            tokio::task::yield_now().await;
            let connected = CHECKS.timeout(LIMIT, Box::pin(check())).await;
            assert!(connected.is_ok());
            other.await.unwrap().unwrap();

            let started = Instant::now();
            tokio::spawn(check());
            let silent = CHECKS.timeout(LIMIT, std::future::pending::<()>()).await;
            assert!(silent.is_err());
            assert!(started.elapsed() >= LIMIT + CHECK);
        });
    }

    /// A connection that begins right when a check ends would else count less than none.
    #[test]
    fn the_time_of_the_checks_never_goes_back() {
        static CHECKS: Checks = Checks::new();
        let end = Instant::now() + Duration::from_millis(300);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while Instant::now() < end {
                    drop(CHECKS.begin(CHECKS.turn.try_acquire().unwrap()));
                }
            });
            let mut before = Duration::ZERO;
            while Instant::now() < end {
                let now = all(&CHECKS.took());
                assert!(now >= before, "{before:?}, then {now:?}");
                before = now;
            }
        });
    }

    #[test]
    fn bytes_that_tls_does_not_take_fail_the_request() {
        run(Duration::from_secs(10), async {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let stream = TcpStream::connect(server.local_addr().unwrap()).await;
            let config = Arc::new(tls::client_config().unwrap().0);
            let mut session = tls_session(&config, "localhost").unwrap();
            session.set_buffer_limit(Some(4));
            let under = Link::tcp(stream.unwrap());
            let mut link = Link::Tls(Box::new(Tls { under, session }));
            let parts = [b"abc", b"def"].map(|part| IoSlice::new(part));
            let failed = link.queue(&parts).unwrap_err();
            assert_eq!(failed.kind(), ErrorKind::WriteZero);
        });
    }
}
