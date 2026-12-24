//! The interface over tokio. Feature `today` is cielR 0.1.0's setup, `tuned` the best settings found.
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::process::ExitStatus;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

pub fn block_on<T>(main: impl Future<Output = T>) -> T {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    builder.enable_all().max_blocking_threads(4);
    #[cfg(feature = "today")]
    {
        let runtime = builder.build().unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, main)
    }
    #[cfg(not(feature = "today"))]
    {
        builder
            .max_io_events_per_tick(32)
            .thread_stack_size(256 * 1024)
            .thread_keep_alive(Duration::from_millis(super::KEEP_MS));
        builder
            .build_local(Default::default())
            .unwrap()
            .block_on(main)
    }
}

pub fn spawn(task: impl Future<Output = ()> + 'static) {
    tokio::task::spawn_local(task);
}

pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap()
}

pub async fn timeout_at<T>(at: Instant, work: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout_at(at.into(), work).await.ok()
}

pub async fn sleep(wait: Duration) {
    tokio::time::sleep(wait).await
}

pub async fn yield_now() {
    tokio::task::yield_now().await
}

pub struct TcpStream(tokio::net::TcpStream);

impl TcpStream {
    pub async fn connect(to: SocketAddr) -> io::Result<TcpStream> {
        let stream = tokio::net::TcpStream::connect(to).await?;
        stream.set_nodelay(true)?;
        Ok(TcpStream(stream))
    }
    pub fn poll_read(&mut self, cx: &mut Context<'_>, into: &mut [u8]) -> Poll<io::Result<usize>> {
        let mut buf = ReadBuf::new(into);
        Pin::new(&mut self.0)
            .poll_read(cx, &mut buf)
            .map_ok(|()| buf.filled().len())
    }
    pub fn poll_write(&mut self, cx: &mut Context<'_>, from: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, from)
    }
}

/// A descriptor another process shares, read only when it is ready, so it needs no `O_NONBLOCK`.
pub struct Pipe(AsyncFd<i32>);

impl Pipe {
    pub fn new(fd: i32) -> io::Result<Pipe> {
        AsyncFd::with_interest(fd, tokio::io::Interest::READABLE).map(Pipe)
    }
    pub async fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.0.readable().await?;
            // Clears the readiness when the read would have waited.
            if let Ok(read) = ready.try_io(|fd| super::read_fd(*fd.get_ref(), into)) {
                return read;
            }
        }
    }
}

pub struct Signal(tokio::signal::unix::Signal);

pub fn signal(number: i32) -> io::Result<Signal> {
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(number)).map(Signal)
}

impl Signal {
    pub async fn recv(&mut self) {
        self.0.recv().await;
    }
}

/// Runs `command` to its end and returns what it wrote to stdout.
pub async fn output(command: std::process::Command) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut child = tokio::process::Command::from(command).spawn()?;
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).await?;
    Ok((child.wait().await?, out))
}
