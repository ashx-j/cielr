//! A thread's skeleton: commands on stdin, answers on stdout, 1 kept TLS connection to a model that streams.
//! The same source runs over each runtime. Commands: `turn`, `cancel`, `tool`, `jobs <n>`, `micro`.
mod rt;

use std::cell::RefCell;
use std::future::poll_fn;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use serde::Deserialize;
use tokio::sync::Notify;

/// How long the stream may be silent, as `limits::MODEL_BETWEEN_EVENTS`.
const BETWEEN_EVENTS: Duration = Duration::from_secs(120);

struct App {
    model: std::net::SocketAddr,
    tls: Arc<rustls::ClientConfig>,
    kept: RefCell<Option<Connection>>,
    cancel: Notify,
    log: RefCell<std::fs::File>,
}

fn main() {
    let [_, model, ca, log] = <[String; 4]>::try_from(std::env::args().collect::<Vec<_>>())
        .expect("usage: <model ip:port> <ca.pem> <log>");
    rustls::crypto::ring::default_provider()
        .install_default()
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(ca).unwrap())
        .unwrap();
    let tls = Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let app = Rc::new(App {
        model: model.parse().unwrap(),
        tls,
        kept: RefCell::default(),
        cancel: Notify::new(),
        log: RefCell::new(
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(log)
                .unwrap(),
        ),
    });
    rt::block_on(serve(app)).unwrap();
}

async fn serve(app: Rc<App>) -> io::Result<()> {
    let mut stop = rt::signal(libc::SIGTERM)?;
    let mut stdin = rt::Pipe::new(0)?;
    say("ready");
    let (mut lines, mut buf) = (Vec::new(), [0; 4096]);
    loop {
        let read = tokio::select! {
            biased;
            () = stop.recv() => { say("stopped"); return Ok(()) }
            read = stdin.read(&mut buf) => read?,
        };
        if read == 0 {
            return Ok(());
        }
        lines.extend_from_slice(&buf[..read]);
        while let Some(end) = lines.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = lines.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line).trim().to_owned();
            if line == "cancel" {
                app.cancel.notify_waiters();
                continue;
            }
            let app = app.clone();
            rt::spawn(async move {
                let done = match line.as_str() {
                    "turn" => turn(&app).await,
                    "tool" => tool().await,
                    "micro" => micro().await,
                    other => jobs(other.trim_start_matches("jobs ").parse().unwrap()).await,
                };
                say(&done.unwrap_or_else(|error| format!("error {error}")));
            });
        }
    }
}

fn say(line: &str) {
    let mut line = line.as_bytes().to_vec();
    line.push(b'\n');
    io::stdout().lock().write_all(&line).unwrap();
}

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default)]
    delta: &'a str,
}

/// 1 request and its streamed answer. Each delta becomes 1 line on stdout.
async fn turn(app: &App) -> io::Result<String> {
    let kept = app.kept.take();
    let mut connection = match kept {
        Some(connection) => connection,
        None => Connection::open(app).await?,
    };
    connection
        .send(b"POST /v1/responses HTTP/1.1\r\nhost: api.openai.com\r\ncontent-length: 2\r\n\r\n{}")
        .await?;
    let mut last = Instant::now();
    let (mut seen, mut text) = (0, 0);
    let mut line = Vec::new();
    'stream: loop {
        // As the engine's turn: a cancel first, then the stream with its deadline.
        let more = tokio::select! {
            biased;
            () = app.cancel.notified() => return Ok("cancelled".into()),
            more = rt::timeout_at(last + BETWEEN_EVENTS, connection.fill()) => more,
        };
        more.ok_or(io::ErrorKind::TimedOut)??;
        while let Some(end) = connection.plain[seen..]
            .windows(2)
            .position(|two| two == b"\n\n")
        {
            let event = &connection.plain[seen..seen + end];
            seen += end + 2;
            let Some(data) = event
                .split(|b| *b == b'\n')
                .find_map(|line| line.strip_prefix(b"data: "))
            else {
                continue;
            };
            let event: Event = serde_json::from_slice(data)?;
            match event.kind {
                "delta" => {
                    text += event.delta.len();
                    line.clear();
                    line.extend_from_slice(
                        b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"text\":",
                    );
                    serde_json::to_writer(&mut line, event.delta)?;
                    line.extend_from_slice(b"}}");
                    line.push(b'\n');
                    io::stdout().lock().write_all(&line)?;
                }
                "done" => break 'stream,
                _ => {}
            }
        }
        last = Instant::now();
        connection.plain.drain(..seen);
        seen = 0;
    }
    connection.plain.clear();
    app.log.borrow_mut().write_all(b"{\"turn\":1}\n")?;
    let log = app.log.borrow().try_clone()?;
    rt::blocking(move || log.sync_data()).await?;
    app.kept.replace(Some(connection));
    Ok(format!("turn {text}"))
}

/// A tool call that runs a command.
async fn tool() -> io::Result<String> {
    let mut command = std::process::Command::new("/bin/echo");
    command
        .arg("hello")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
    let (status, out) = rt::output(command).await?;
    Ok(format!(
        "tool {} {}",
        status.code().unwrap_or(-1),
        out.len()
    ))
}

/// `count` file jobs, 4 at once, as a step with parallel reads.
async fn jobs(count: usize) -> io::Result<String> {
    let begun = Instant::now();
    let job = || async {
        for _ in 0..count.div_ceil(4) {
            rt::blocking(|| std::fs::read("/proc/self/comm"))
                .await
                .unwrap();
        }
    };
    tokio::join!(job(), job(), job(), job());
    Ok(format!(
        "jobs {:.1} us each",
        begun.elapsed().as_secs_f64() * 1e6 / count as f64
    ))
}

/// Costs of single steps, in ns.
async fn micro() -> io::Result<String> {
    const N: u32 = 200_000;
    let mut said = String::from("micro");
    let mut note = |name: &str, begun: Instant, n: u32| {
        said += &format!(" {name}={}", begun.elapsed().as_nanos() / u128::from(n))
    };
    let begun = Instant::now();
    for _ in 0..N {
        // A deadline set, waited on once and dropped, as for each streamed event.
        let mut waited = false;
        let work = poll_fn(|cx| {
            cx.waker().wake_by_ref();
            if std::mem::replace(&mut waited, true) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        rt::timeout_at(begun + BETWEEN_EVENTS, work).await;
    }
    note("deadline_and_wake", begun, N);
    let begun = Instant::now();
    for _ in 0..N {
        rt::yield_now().await;
    }
    note("yield", begun, N);
    let begun = Instant::now();
    for _ in 0..N / 10 {
        rt::blocking(|| ()).await;
    }
    note("blocking", begun, N / 10);
    let begun = Instant::now();
    for _ in 0..200 {
        rt::sleep(Duration::from_millis(1)).await;
    }
    note("sleep_1ms", begun, 200);
    let begun = Instant::now();
    for _ in 0..N {
        let (sender, answer) = tokio::sync::oneshot::channel();
        rt::spawn(async move {
            let _: Result<(), ()> = sender.send(());
        });
        answer.await.unwrap();
    }
    note("spawn_and_answer", begun, N);
    Ok(said)
}

// ----- TLS over the runtime's socket -----

struct Connection {
    socket: rt::TcpStream,
    tls: rustls::ClientConnection,
    /// Decrypted and not used yet.
    plain: Vec<u8>,
}

struct Io<'a, 'b>(&'a mut rt::TcpStream, &'a mut Context<'b>);

fn now(polled: Poll<io::Result<usize>>) -> io::Result<usize> {
    match polled {
        Poll::Ready(done) => done,
        Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
    }
}

impl Read for Io<'_, '_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        now(self.0.poll_read(self.1, into))
    }
}

impl Write for Io<'_, '_> {
    fn write(&mut self, from: &[u8]) -> io::Result<usize> {
        now(self.0.poll_write(self.1, from))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn later<T>(done: io::Result<T>) -> Poll<io::Result<T>> {
    match done {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
        done => Poll::Ready(done),
    }
}

impl Connection {
    async fn open(app: &App) -> io::Result<Connection> {
        let socket = rt::TcpStream::connect(app.model).await?;
        let name = ServerName::try_from("api.openai.com").unwrap();
        let tls = rustls::ClientConnection::new(app.tls.clone(), name).map_err(io::Error::other)?;
        Ok(Connection {
            socket,
            tls,
            plain: Vec::new(),
        })
    }

    async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.tls.writer().write_all(bytes)?;
        // The handshake too: `complete_io` reads and writes until the bytes are out.
        poll_fn(|cx| {
            while self.tls.is_handshaking() || self.tls.wants_write() {
                match later(self.tls.complete_io(&mut Io(&mut self.socket, cx))) {
                    Poll::Ready(done) => drop(done?),
                    Poll::Pending => return Poll::Pending,
                }
            }
            Poll::Ready(Ok(()))
        })
        .await
    }

    /// Waits for more of the answer and adds it to `plain`.
    async fn fill(&mut self) -> io::Result<()> {
        poll_fn(|cx| {
            loop {
                let before = self.plain.len();
                match self.tls.reader().read_to_end(&mut self.plain) {
                    Err(error) if error.kind() != io::ErrorKind::WouldBlock => {
                        return Poll::Ready(Err(error));
                    }
                    _ => {}
                }
                if self.plain.len() > before {
                    return Poll::Ready(Ok(()));
                }
                match later(self.tls.read_tls(&mut Io(&mut self.socket, cx))) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                    }
                    Poll::Ready(done) => drop(done?),
                    Poll::Pending => return Poll::Pending,
                }
                self.tls.process_new_packets().map_err(io::Error::other)?;
            }
        })
        .await
    }
}
