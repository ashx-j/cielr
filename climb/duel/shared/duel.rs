//! What both clients of the duel share: the steps to play, and the record of what came back.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Step {
    /// Milliseconds of rest before the step.
    pub sleep: u64,
    /// Milliseconds of work after it, during which the runtime looks at no socket.
    pub busy: u64,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// `none`, `whole` (with a length, as MCP and the sign-in send) or `stream` (as model requests).
    pub body: String,
    pub size: usize,
    /// Milliseconds between 2 pieces of 64 KiB of a streamed body.
    pub pause: u64,
    /// Bytes of the answer to read before it is dropped. All without it.
    pub read: Option<usize>,
    /// Seconds for the whole request, and for a streamed one until a connection is there.
    pub limit: f64,
    pub connect: f64,
    /// `model` uses the proxies of the environment, `mcp` none.
    pub client: String,
    /// Starts together with the steps before it that say so too.
    pub together: bool,
    /// How often the step runs, one after the other.
    pub times: usize,
}

impl Default for Step {
    fn default() -> Step {
        Step {
            sleep: 0,
            busy: 0,
            method: "GET".into(),
            url: String::new(),
            headers: Vec::new(),
            body: "none".into(),
            size: 0,
            pause: 0,
            read: None,
            limit: 30.0,
            connect: 10.0,
            client: "model".into(),
            together: false,
            times: 1,
        }
    }
}

pub const PIECE: usize = 64 * 1024;

impl Step {
    /// The body. Its bytes show where in it they stand.
    pub fn bytes(&self) -> &'static [u8] {
        match self.body.as_str() {
            "none" => &[],
            _ => &BODY.get().unwrap()[..self.size],
        }
    }
}

/// The longest body of the steps, made before the first request so that it takes none of their time.
static BODY: OnceLock<Vec<u8>> = OnceLock::new();

pub struct Record {
    start: Instant,
    last: Instant,
    pub connected: Option<Duration>,
    head: Option<Duration>,
    first: Option<Duration>,
    gap: Duration,
    chunks: usize,
    length: usize,
    hash: ring::digest::Context,
    text: Vec<u8>,
    status: u16,
    headers: Vec<(String, String)>,
    pub error: Option<Value>,
}

impl Record {
    pub fn new() -> Record {
        Record {
            start: Instant::now(),
            last: Instant::now(),
            connected: None,
            head: None,
            first: None,
            gap: Duration::ZERO,
            chunks: 0,
            length: 0,
            hash: ring::digest::Context::new(&ring::digest::SHA256),
            text: Vec::new(),
            status: 0,
            headers: Vec::new(),
            error: None,
        }
    }

    pub fn connected(&mut self) {
        self.connected = Some(self.start.elapsed());
    }

    pub fn head<'a>(&mut self, status: u16, headers: impl Iterator<Item = (&'a str, &'a [u8])>) {
        self.head = Some(self.start.elapsed());
        self.last = Instant::now();
        self.status = status;
        let text = |bytes: &[u8]| bytes.iter().map(|&b| b as char).collect();
        self.headers = headers.map(|(name, value)| (name.into(), text(value))).collect();
    }

    pub fn chunk(&mut self, bytes: &[u8]) {
        self.first.get_or_insert(self.start.elapsed());
        self.gap = self.gap.max(self.last.elapsed());
        self.last = Instant::now();
        self.chunks += 1;
        self.length += bytes.len();
        self.hash.update(bytes);
        let room = 400usize.saturating_sub(self.text.len());
        self.text.extend_from_slice(&bytes[..room.min(bytes.len())]);
    }

    pub fn is_enough(&self, step: &Step) -> bool {
        step.read.is_some_and(|enough| self.length >= enough)
    }

    pub fn json(self) -> Value {
        let ms = |time: Option<Duration>| time.map(|time| (time.as_secs_f64() * 1e4).round() / 10.0);
        let hash: String = self.hash.finish().as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect();
        json!({
            "status": self.status,
            "headers": self.headers,
            "length": self.length,
            "sha": hash,
            "text": String::from_utf8_lossy(&self.text),
            "error": self.error,
            "ms": {
                "connected": ms(self.connected),
                "head": ms(self.head),
                "first": ms(self.first),
                "end": ms(Some(self.start.elapsed())),
                "gap": ms(Some(self.gap)),
            },
            "chunks": self.chunks,
            "log": std::mem::take(&mut *LOG.lock().unwrap()),
        })
    }
}

/// What rustls says about its handshakes: the only view of them that both clients have.
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let text = record.args().to_string();
        let wanted = ["ciphersuite", "ALPN protocol", "Resum", "resum", "alert", "Alert"];
        if record.target().starts_with("rustls") && wanted.iter().any(|word| text.contains(word)) {
            LOG.lock().unwrap().push(text.chars().take(120).collect());
        }
    }

    fn flush(&self) {}
}

/// Plays the steps in the first argument with `ask`, and prints 1 line of JSON for each.
pub async fn play<F: Future<Output = Value> + 'static>(ask: impl Fn(Step) -> F) {
    let _ = log::set_logger(&Logger);
    log::set_max_level(log::LevelFilter::Debug);
    let steps = std::env::args().nth(1).expect("the steps as JSON");
    let steps: Vec<Step> = serde_json::from_str(&steps).expect("steps");
    let longest = steps.iter().map(|step| step.size).max().unwrap_or(0);
    let lines = (0..longest.div_ceil(8)).flat_map(|at| format!("{at:07x}\n").into_bytes());
    BODY.set(lines.collect()).unwrap();
    let mut together = Vec::new();
    for step in steps {
        tokio::time::sleep(Duration::from_millis(step.sleep)).await;
        std::thread::sleep(Duration::from_millis(step.busy));
        if step.together {
            together.push(tokio::task::spawn_local(ask(step)));
            continue;
        }
        for task in together.drain(..) {
            println!("{}", task.await.unwrap());
        }
        for _ in 0..step.times {
            println!("{}", ask(step.clone()).await);
        }
    }
    for task in together {
        println!("{}", task.await.unwrap());
    }
}

pub fn run(play: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, play);
    runtime.shutdown_background();
}
