//! Stdin and stdout of `cielr acp`. On Linux the runtime's thread reads and writes a socket
//! itself, and never waits for data or for room (`nonblocking`). What stdout has no room for, every
//! other kind of stream and Windows use a thread per stream, so a client that does not read or
//! write never holds the runtime or one of its blocking threads. An idle process sleeps in 1
//! system call per thread.
//!
//! - `Input` reads stdin and hands on every complete line one read returned, as one batch. A
//!   batch keeps lines the client wrote together together, so a `session/cancel` written right
//!   after a prompt is handled before that prompt's work starts.
//! - `Out` writes lines to stdout in the order they were given.

use std::cell::RefCell;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, Thread};
use std::time::Duration;

use memchr::memchr;
#[cfg(target_os = "linux")]
use tokio::io::{Interest, unix::AsyncFd};
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

#[cfg(target_os = "linux")]
use super::nonblocking::Socket;
use crate::limits::{ACP_LONG_LINE_START_BYTES, THREAD_STACK};
use crate::unread::UnreadLine;

/// One line of stdin.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// Without its line break.
    Text(Vec<u8>),
    /// The start of a line longer than the limit, whose rest was skipped.
    TooLong(Vec<u8>),
}

/// Stdin, as batches of the lines one read completed.
pub enum Input {
    #[cfg(target_os = "linux")]
    Polled(AsyncFd<Lines<Socket>>),
    Thread(UnboundedReceiver<Vec<Line>>),
}

impl Input {
    /// Reads stdin in lines of at most `max` bytes. Call it in the runtime.
    pub fn start(max: usize) -> Input {
        #[cfg(target_os = "linux")]
        {
            let stdin = standard(libc::STDIN_FILENO);
            if let Some(input) = Input::polled(stdin, max) {
                return input;
            }
            if let Ok(stdin) = stdin.try_clone_to_owned() {
                return Input::Thread(read_lines(File::from(stdin), max));
            }
        }
        Input::Thread(read_lines(io::stdin(), max))
    }

    /// `None` when the runtime cannot wait for `fd`.
    #[cfg(target_os = "linux")]
    fn polled(fd: BorrowedFd<'_>, max: usize) -> Option<Input> {
        let lines = Lines::new(Socket::of(fd)?, max);
        // SAFETY: `lines` owns its descriptor and keeps the same one until it is dropped.
        let polled = unsafe { AsyncFd::register_with_interest(lines, Interest::READABLE) };
        polled.ok().map(Input::Polled)
    }

    /// The next batch, or `None` when stdin closed or failed. Dropping the future loses nothing.
    pub async fn next(&mut self) -> Option<Vec<Line>> {
        match self {
            #[cfg(target_os = "linux")]
            Input::Polled(polled) => loop {
                // 1 read at a time, so a client that writes without end does not hold the runtime.
                let read = polled.async_io_mut(Interest::READABLE, Lines::read).await;
                match read {
                    Ok(Some(lines)) if lines.is_empty() => {}
                    Ok(Some(lines)) => return Some(lines),
                    Ok(None) | Err(_) => return None,
                }
            },
            Input::Thread(lines) => lines.recv().await,
        }
    }
}

/// Stdin or stdout without std's handle, which makes a buffer that stays.
#[cfg(target_os = "linux")]
fn standard(fd: RawFd) -> BorrowedFd<'static> {
    // SAFETY: std opens the 3 standard streams at the start if they are closed, and cielR never
    // closes them.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// Starts the thread that reads `stdin`. Each message holds the lines one read completed. The
/// receiver ends when stdin closes or fails.
fn read_lines(stdin: impl Read + Send + 'static, max: usize) -> UnboundedReceiver<Vec<Line>> {
    let (sender, receiver) = unbounded_channel();
    thread::Builder::new()
        .name("stdin".into())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            let mut reader = Lines::new(stdin, max);
            while let Ok(Some(lines)) = reader.read() {
                if !lines.is_empty() && sender.send(lines).is_err() {
                    return;
                }
            }
        })
        .expect("a thread starts");
    receiver
}

/// The most bytes one read of stdin takes.
const READ_MAX: usize = 8 * 1024;

/// Splits a byte stream into lines of at most `max` bytes.
pub struct Lines<R> {
    reader: R,
    max: usize,
    /// The start of a line whose end has not arrived yet.
    partial: Vec<u8>,
    /// The current line passed `max`: only its start is kept.
    skipping: bool,
}

impl<R: Read> Lines<R> {
    fn new(reader: R, max: usize) -> Lines<R> {
        Lines {
            reader,
            max,
            partial: Vec::new(),
            skipping: false,
        }
    }

    /// Reads once. Returns the lines that read completed, which may be none, or `None` at the
    /// end of the stream. A line cut off by the end is dropped: a client that closes stdin sends
    /// nothing more.
    ///
    /// Its buffer is on the stack, so waiting for the client holds none. Inlined, it would lie under
    /// everything the caller's future calls.
    #[inline(never)]
    fn read(&mut self) -> io::Result<Option<Vec<Line>>> {
        let mut buffer = [0; READ_MAX];
        let read = self.reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(None);
        }
        let mut lines = Vec::new();
        let mut rest = &buffer[..read];
        while let Some(end) = memchr(b'\n', rest) {
            let (line, after) = (&rest[..end], &rest[end + 1..]);
            if !self.skipping && self.partial.len() + line.len() <= self.max {
                let mut whole = std::mem::take(&mut self.partial);
                whole.extend_from_slice(line);
                if whole.last() == Some(&b'\r') {
                    whole.pop();
                }
                if !whole.iter().all(u8::is_ascii_whitespace) {
                    lines.push(Line::Text(whole));
                }
            } else {
                self.skip(line);
                lines.push(Line::TooLong(std::mem::take(&mut self.partial)));
            }
            self.skipping = false;
            rest = after;
        }
        if self.skipping || self.partial.len() + rest.len() > self.max {
            self.skip(rest);
        } else {
            self.partial.extend_from_slice(rest);
        }
        Ok(Some(lines))
    }

    /// Takes the next bytes of a line that is too long.
    fn skip(&mut self, bytes: &[u8]) {
        self.skipping = true;
        self.partial.truncate(ACP_LONG_LINE_START_BYTES);
        self.partial.shrink_to_fit();
        let room = ACP_LONG_LINE_START_BYTES - self.partial.len();
        self.partial
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
    }
}

#[cfg(target_os = "linux")]
impl AsRawFd for Lines<Socket> {
    fn as_raw_fd(&self) -> RawFd {
        self.reader.as_raw_fd()
    }
}

/// Writes lines to stdout, in order. A line that has no room, or whose stream cannot say so, goes
/// to a thread of its own, and so does every line after it until that thread wrote them all.
pub struct Out {
    /// Stdout, where a write returns at once when there is no room. `None` when only the thread
    /// writes.
    direct: RefCell<Option<Box<dyn Write>>>,
    queue: Arc<Queue>,
    /// The writer thread, which parks while `queue` is empty.
    writer: Thread,
    /// Disconnected once the writer thread ended.
    done: mpsc::Receiver<()>,
}

impl Out {
    pub fn start() -> Out {
        #[cfg(target_os = "linux")]
        if let Ok(stdout) = standard(libc::STDOUT_FILENO).try_clone_to_owned() {
            let direct =
                Socket::of(stdout.as_fd()).map(|stdout| Box::new(stdout) as Box<dyn Write>);
            return Out::new(direct, Box::new(File::from(stdout)));
        }
        Out::new(None, Box::new(io::stdout()))
    }

    /// Starts the writer thread now, since a process limit may allow no new thread later, in the
    /// middle of a turn.
    fn new(direct: Option<Box<dyn Write>>, waiting: Box<dyn Write + Send>) -> Out {
        let (running, done) = mpsc::channel();
        let queue = Arc::new(Queue::default());
        let writer = Writer {
            stdout: waiting,
            queue: queue.clone(),
            _running: running,
        };
        let started = thread::Builder::new()
            .name("stdout".into())
            .stack_size(THREAD_STACK)
            .spawn(move || writer.run())
            .expect("a thread starts");
        Out {
            direct: RefCell::new(direct),
            queue,
            writer: started.thread().clone(),
            done,
        }
    }

    /// Sends the lines to a test.
    #[cfg(test)]
    pub fn to(sender: mpsc::Sender<Vec<u8>>) -> Out {
        struct Test(mpsc::Sender<Vec<u8>>);
        impl Write for Test {
            fn write(&mut self, line: &[u8]) -> io::Result<usize> {
                let _ = self.0.send(line.to_vec());
                Ok(line.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        Out::new(Some(Box::new(Test(sender))), Box::new(io::sink()))
    }

    /// Writes one line, or queues what stdout has no room for. `line` ends with its line break.
    pub fn send(&self, mut line: Vec<u8>) {
        let mut waiting = self.queue.waiting();
        if waiting.closed {
            return;
        }
        if let Some(stdout) = &mut *self.direct.borrow_mut()
            && self.queue.unwritten.load(Ordering::Acquire) == 0
        {
            // The thread writes the rest, or meets the error again and ends.
            let written = stdout.write(&line).unwrap_or(0);
            if written == line.len() {
                return;
            }
            line.drain(..written);
        }
        self.queue.unwritten.fetch_add(1, Ordering::Relaxed);
        waiting.lines.push(UnreadLine::new(line));
        drop(waiting);
        self.writer.unpark();
    }

    /// Completes once a write failed, because the client closed stdout.
    pub async fn broken(&self) {
        self.queue.ended.notified().await;
    }

    /// Writes what is queued, waiting at most `wait`. Lines sent later are dropped.
    pub fn finish(&self, wait: Duration) {
        self.queue.waiting().closed = true;
        self.writer.unpark();
        let _ = self.done.recv_timeout(wait);
    }
}

/// The lines on their way to the writer thread. `std::sync::mpsc` wakes its receiver while it holds
/// a lock that the receiver takes next, so on 1 CPU every line would put the thread to sleep twice.
#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    /// Lines the writer thread was given and has not written.
    unwritten: AtomicUsize,
    /// Signalled when the writer thread ends.
    ended: Notify,
}

#[derive(Default)]
struct Waiting {
    lines: Vec<UnreadLine>,
    /// `finish` ran or the writer thread ended, so later lines are dropped.
    closed: bool,
}

impl Queue {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Writes queued lines on a thread of its own, and waits for the client where it must.
struct Writer {
    stdout: Box<dyn Write + Send>,
    queue: Arc<Queue>,
    /// Dropped with the writer, which `Out::done` notices.
    _running: mpsc::Sender<()>,
}

impl Writer {
    fn run(mut self) {
        loop {
            let (lines, closed) = {
                let mut waiting = self.queue.waiting();
                (std::mem::take(&mut waiting.lines), waiting.closed)
            };
            if lines.is_empty() {
                if closed {
                    return;
                }
                thread::park();
            }
            for line in lines {
                let written = self.stdout.write_all(&line);
                // A closed stdout is a client that left.
                if written.and_then(|()| self.stdout.flush()).is_err() {
                    return;
                }
                self.queue.unwritten.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let mut waiting = self.queue.waiting();
        waiting.closed = true;
        waiting.lines = Vec::new();
        drop(waiting);
        self.queue.ended.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};

    use super::{Line, Lines};

    /// Gives at most so many bytes with each read.
    struct Pieces<'a>(&'a [u8], usize);

    impl Read for Pieces<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let most = buffer.len().min(self.1);
            self.0.read(&mut buffer[..most])
        }
    }

    fn read_all(input: &[u8], max: usize, buffer: usize) -> Vec<Vec<Line>> {
        let mut lines = Lines::new(Pieces(input, buffer), max);
        let mut batches = Vec::new();
        while let Some(batch) = lines.read().unwrap() {
            batches.push(batch);
        }
        batches.retain(|batch| !batch.is_empty());
        batches
    }

    fn text(line: &str) -> Line {
        Line::Text(line.as_bytes().to_vec())
    }

    #[test]
    fn a_line_past_the_limit_is_skipped_and_the_next_one_reads() {
        let input = b"{\"a\":1}\nxxxxxxxxxx\r\n{}\r\n";
        // A small buffer makes the long line arrive in pieces.
        let lines: Vec<Line> = read_all(input, 8, 4).into_iter().flatten().collect();
        let long = Line::TooLong(b"xxxxxxxxxx\r".to_vec());
        assert_eq!(lines, [text("{\"a\":1}"), long, text("{}")]);
    }

    #[test]
    fn a_line_past_the_limit_keeps_its_first_256_bytes() {
        let long: Vec<u8> = (0..1000).map(|at| b'a' + (at % 26) as u8).collect();
        let input = [&long[..], b"\n{}\n"].concat();
        for piece in [7, 100, 256, 300, 5000] {
            let lines: Vec<Line> = (read_all(&input, 300, piece).into_iter().flatten()).collect();
            let start = Line::TooLong(long[..256].to_vec());
            assert_eq!(lines, [start, text("{}")], "{piece}");
        }
    }

    #[test]
    fn lines_of_one_read_arrive_together() {
        let batches = read_all(b"{\"a\":1}\n{\"b\":2}\n", 64, 64);
        assert_eq!(batches, [vec![text("{\"a\":1}"), text("{\"b\":2}")]]);
    }

    #[cfg(target_os = "linux")]
    mod polled {
        use std::fs::File;
        use std::io::{self, Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::os::fd::{AsFd, AsRawFd, OwnedFd};
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        use super::super::{Input, Line, Out, Socket};
        use super::text;

        const LIMIT: Duration = Duration::from_secs(30);
        const MIB: usize = 1 << 20;

        /// The reading and the writing end of a pipe, and of a pair of sockets.
        fn streams() -> [(OwnedFd, OwnedFd); 2] {
            let pipe = io::pipe().unwrap();
            let sockets = UnixStream::pair().unwrap();
            [
                (pipe.0.into(), pipe.1.into()),
                (sockets.0.into(), sockets.1.into()),
            ]
        }

        fn out(stdout: &OwnedFd) -> Out {
            let direct =
                Socket::of(stdout.as_fd()).map(|stdout| Box::new(stdout) as Box<dyn Write>);
            Out::new(direct, Box::new(File::from(stdout.try_clone().unwrap())))
        }

        fn wait_until_written(out: &Out) {
            let start = Instant::now();
            while out.queue.unwritten.load(Ordering::Acquire) > 0 {
                assert!(start.elapsed() < LIMIT, "the queued lines are written");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// Lines of up to 5 MiB, each unlike the others.
        fn lines() -> Vec<Vec<u8>> {
            let lengths = [10, 4096, 5 * MIB, 1, 70_000, 4097, 3 * MIB];
            (0..300)
                .map(|n| {
                    let length = lengths.get(n).copied().unwrap_or(n * 7);
                    let mut line = format!("{n}:").into_bytes();
                    line.extend((0..length).map(|at| b'a' + ((at / 1000 + n) % 26) as u8));
                    line.push(b'\n');
                    line
                })
                .collect()
        }

        fn blocks(stream: &OwnedFd) -> bool {
            // SAFETY: `F_GETFL` only reads the flags of an open descriptor.
            let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
            flags & libc::O_NONBLOCK == 0
        }

        #[test]
        fn a_line_with_room_is_written_at_once() {
            let [_, (reader, stdout)] = streams();
            let out = out(&stdout);
            out.send(b"{}\n".to_vec());
            let mut read = [0; 8];
            let mut reader = Socket::of(reader.as_fd()).unwrap();
            assert_eq!(reader.read(&mut read).unwrap(), 3);
            assert_eq!(out.queue.unwritten.load(Ordering::Acquire), 0);
            assert!(blocks(&stdout), "the client's flags are untouched");
        }

        #[test]
        fn a_client_that_does_not_read_blocks_nothing_and_gets_every_line_in_order() {
            for (reader, stdout) in streams() {
                let out = out(&stdout);
                // No one reads yet, so this ends only if no line waits.
                for line in lines() {
                    out.send(line);
                }
                assert!(out.queue.unwritten.load(Ordering::Acquire) > 0);
                let mut reader = File::from(reader);
                let expected = lines().concat();
                let mut read = vec![0; expected.len()];
                reader.read_exact(&mut read).unwrap();
                assert!(read == expected);

                wait_until_written(&out);
                out.send(b"{}\n".to_vec());
                if out.direct.borrow().is_some() {
                    // With room again, the runtime's thread writes itself.
                    assert_eq!(out.queue.unwritten.load(Ordering::Acquire), 0);
                }
                let mut last = [0; 3];
                reader.read_exact(&mut last).unwrap();
                assert_eq!(&last, b"{}\n");
            }
        }

        #[test]
        #[ignore = "the test below runs it in a process of its own"]
        fn stalled_client_without_new_threads() {
            let [(reader, stdout), _] = streams();
            let out = out(&stdout);
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `none` is a valid limit, and it holds for this process alone.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &none) }, 0);
            if std::thread::Builder::new().spawn(|| ()).is_ok() {
                println!("The limit does not hold for root, so there is nothing to test.");
                return;
            }
            for line in lines() {
                out.send(line);
            }
            let expected = lines().concat();
            let mut read = vec![0; expected.len()];
            File::from(reader).read_exact(&mut read).unwrap();
            assert!(read == expected);
        }

        #[test]
        fn a_client_that_does_not_read_costs_no_line_when_no_thread_can_start() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("acp::stdio::tests::polled::stalled_client_without_new_threads")
                .args(["--exact", "--ignored", "--nocapture"])
                .output()
                .unwrap();
            let shown = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success(), "{shown}");
            assert!(shown.contains("1 passed"), "{shown}");
        }

        #[test]
        fn a_slow_client_gets_every_line_in_order_until_the_end() {
            for (reader, stdout) in streams() {
                let out = out(&stdout);
                let client = std::thread::spawn(move || {
                    let (mut reader, mut all) = (File::from(reader), Vec::new());
                    let mut piece = vec![0; 50_000];
                    loop {
                        match reader.read(&mut piece).unwrap() {
                            0 => return all,
                            read => all.extend_from_slice(&piece[..read]),
                        }
                        std::thread::sleep(Duration::from_micros(200));
                    }
                });
                for line in lines() {
                    out.send(line);
                }
                out.finish(LIMIT);
                out.send(b"too late\n".to_vec());
                drop((out, stdout));
                assert!(client.join().unwrap() == lines().concat());
            }
        }

        #[test]
        fn a_client_that_left_costs_no_wait() {
            for (reader, stdout) in streams() {
                let out = out(&stdout);
                drop(reader);
                let start = Instant::now();
                for line in lines() {
                    out.send(line);
                }
                out.finish(LIMIT);
                assert!(start.elapsed() < LIMIT);
            }
        }

        #[test]
        fn finish_gives_up_on_a_client_that_does_not_read() {
            for (_reader, stdout) in streams() {
                let out = out(&stdout);
                out.send(vec![b'a'; MIB]);
                let start = Instant::now();
                out.finish(Duration::from_millis(50));
                assert!(start.elapsed() < LIMIT);
            }
        }

        /// Copies `from` to `to` in the kernel until `from` ends.
        fn relay(from: OwnedFd, to: OwnedFd) {
            let (from, to, null) = (from.as_raw_fd(), to.as_raw_fd(), std::ptr::null_mut());
            // SAFETY: both descriptors are open, and the kernel uses their own offsets.
            while unsafe { libc::splice(from, null, to, null, MIB, 0) } > 0 {}
        }

        #[test]
        fn a_client_that_relays_with_splice_into_a_full_stream_holds_no_line() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let far = listener.accept().unwrap().0;
            near.set_nonblocking(true).unwrap();
            while (&near).write(&[0; 65_536]).is_ok() {}
            near.set_nonblocking(false).unwrap();
            let (pipe_end, mut pipe) = io::pipe().unwrap();
            pipe.write_all(&[0; 65_536]).unwrap();

            // `splice` needs a pipe at 1 of its 2 ends.
            let targets: [(OwnedFd, OwnedFd); 2] =
                [(far.into(), near.into()), (pipe_end.into(), pipe.into())];
            for ((reader, stdout), (target, full)) in streams().into_iter().zip(targets) {
                let out = out(&stdout);
                let relay = std::thread::spawn(move || relay(reader, full));
                out.send(b"first\n".to_vec());
                std::thread::sleep(Duration::from_millis(200));
                let read = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    let mut all = Vec::new();
                    File::from(target).read_to_end(&mut all).unwrap();
                    all
                });
                for _ in 0..100 {
                    let start = Instant::now();
                    out.send(b"second\n".to_vec());
                    let took = start.elapsed();
                    assert!(took < Duration::from_millis(50), "{took:?}");
                }
                out.finish(LIMIT);
                drop((out, stdout));
                relay.join().unwrap();
                let expected = [b"first\n".to_vec(), b"second\n".repeat(100)].concat();
                assert!(read.join().unwrap().ends_with(&expected));
            }
        }

        #[test]
        fn a_file_and_a_pipe_are_left_to_the_threads() {
            let path = std::env::temp_dir().join(format!("cielr-stdio-{}", std::process::id()));
            let file = File::create(&path).unwrap();
            let [(reader, stdout), _] = streams();
            for stream in [file.as_fd(), reader.as_fd(), stdout.as_fd()] {
                assert!(Socket::of(stream).is_none());
            }
            let out = Out::new(None, Box::new(file));
            for line in lines() {
                out.send(line);
            }
            out.finish(LIMIT);
            let written = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert!(written == lines().concat());
        }

        #[tokio::test]
        async fn stdin_arrives_in_batches_of_1_read_and_ends_with_the_client() {
            let [_, (stdin, client)] = streams();
            let mut input = Input::polled(stdin.as_fd(), 4 * MIB).unwrap();
            assert!(blocks(&stdin), "the client's flags are untouched");
            let mut client = File::from(client);
            client.write_all(b"{\"a\":1}\n{\"b\":2}\n{\"c\"").unwrap();
            let batch = input.next().await;
            assert_eq!(batch, Some(vec![text("{\"a\":1}"), text("{\"b\":2}")]));
            let nothing = tokio::time::timeout(Duration::from_millis(20), input.next());
            assert!(nothing.await.is_err(), "half a line is no batch");

            let long = vec![b'x'; 3 * MIB];
            let rest = [b":3}\n", &long[..], b"\n", &[b'y'; 5 * MIB], b"\ncut off"].concat();
            let writes = std::thread::spawn(move || client.write_all(&rest).unwrap());
            let mut lines = Vec::new();
            while let Some(batch) = input.next().await {
                assert!(!batch.is_empty());
                lines.extend(batch);
            }
            writes.join().unwrap();
            let skipped = Line::TooLong(vec![b'y'; 256]);
            assert!(lines == [text("{\"c\":3}"), Line::Text(long), skipped]);
        }

        #[tokio::test]
        async fn a_client_that_writes_without_end_does_not_hold_the_runtime() {
            let [_, (stdin, client)] = streams();
            let mut input = Input::polled(stdin.as_fd(), MIB).unwrap();
            let writes = std::thread::spawn(move || {
                let mut client = File::from(client);
                while client.write_all(&[b'x'; 65_536]).is_ok() {}
            });
            let start = Instant::now();
            let endless = tokio::time::timeout(Duration::from_millis(50), input.next());
            assert!(endless.await.is_err());
            assert!(start.elapsed() < LIMIT);
            drop((input, stdin));
            writes.join().unwrap();
        }
    }
}
