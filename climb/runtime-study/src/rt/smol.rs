//! The interface over smol's crates.
use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::process::ExitStatus;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use futures_lite::io::{AsyncRead, AsyncReadExt, AsyncWrite};

thread_local! {
    static TASKS: &'static async_executor::LocalExecutor<'static> = Box::leak(Box::default());
}

pub fn block_on<T>(main: impl Future<Output = T>) -> T {
    async_io::block_on(TASKS.with(|tasks| *tasks).run(main))
}

pub fn spawn(task: impl Future<Output = ()> + 'static) {
    TASKS.with(|tasks| tasks.spawn(task).detach());
}

pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    blocking::unblock(work).await
}

pub async fn timeout_at<T>(at: Instant, work: impl Future<Output = T>) -> Option<T> {
    let mut work = pin!(work);
    let mut timer = Timer::at(at);
    poll_fn(|cx| match work.as_mut().poll(cx) {
        Poll::Ready(value) => Poll::Ready(Some(value)),
        Poll::Pending => Pin::new(&mut timer).poll(cx).map(|_| None),
    })
    .await
}

pub async fn sleep(wait: Duration) {
    Timer::after(wait).await;
}

pub async fn yield_now() {
    futures_lite::future::yield_now().await
}

pub struct TcpStream(Async<std::net::TcpStream>);

impl TcpStream {
    pub async fn connect(to: SocketAddr) -> io::Result<TcpStream> {
        let stream = Async::<std::net::TcpStream>::connect(to).await?;
        stream.get_ref().set_nodelay(true)?;
        Ok(TcpStream(stream))
    }
    pub fn poll_read(&mut self, cx: &mut Context<'_>, into: &mut [u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_read(cx, into)
    }
    pub fn poll_write(&mut self, cx: &mut Context<'_>, from: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, from)
    }
}

pub struct Pipe(Async<std::os::fd::BorrowedFd<'static>>);

impl Pipe {
    pub fn new(fd: i32) -> io::Result<Pipe> {
        // SAFETY: the study only gives stdin, which stays open.
        Async::new_nonblocking(unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }).map(Pipe)
    }
    pub async fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.0
            .read_with(|fd| super::read_fd(std::os::fd::AsRawFd::as_raw_fd(fd), into))
            .await
    }
}

pub struct Signal(async_signal::Signals);

pub fn signal(number: i32) -> io::Result<Signal> {
    assert_eq!(number, libc::SIGTERM);
    async_signal::Signals::new([async_signal::Signal::Term]).map(Signal)
}

impl Signal {
    pub async fn recv(&mut self) {
        futures_lite::StreamExt::next(&mut self.0).await;
    }
}

/// Runs `command` to its end and returns what it wrote to stdout.
pub async fn output(command: std::process::Command) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut child = async_process::Command::from(command)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).await?;
    Ok((child.status().await?, out))
}
