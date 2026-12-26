//! A scripted HTTP/1.1 server, fake credentials and a test runner, for tests of the model
//! clients and of the engine that drives them.
//!
//! A test looks like this:
//!
//! ```ignore
//! run(Duration::from_secs(10), async {
//!     let server = FakeServer::start(vec![Reply::sse(&[r#"{"type":"response.created"}"#, ...])]).await;
//!     let client = responses::Client::new(http_client()?, server.url(), FakeCredentials::new("old"), timing);
//!     // send requests, then check what the server read:
//!     assert_eq!(server.seen()[0].header("authorization"), Some("Bearer old"));
//! });
//! ```
//!
//! Each request the server reads, on any connection, takes the next `Reply` of the script,
//! except a `HEAD`, which is answered 200 with no body. Connections are kept alive, so a
//! client can reuse one. When the script runs out, the server answers 418. A test that has to
//! decide each answer from its request uses `FakeServer::answering`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::{Credentials, ErrorClass, ModelError, ReadStored, Stored};

mod socket;

pub use socket::{Came, Shake, a_moment};

/// Answers with an event stream of `start` and then comments, until the client goes away. Windows
/// has the next ones ready at each read. On Linux a client finds short pauses.
pub fn send_comments(mut stream: std::net::TcpStream, start: &str) {
    use std::io::Write;
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
    let _ = write!(stream, "{head}{start}");
    let comments = ":\n".repeat(50_000);
    while stream.write_all(comments.as_bytes()).is_ok() {}
}

/// What the server answers to one request.
pub enum Reply {
    /// 200 with an event stream, sent as these parts, then the end of the body.
    Sse(Vec<Part>),
    /// An answer with this status, extra headers and JSON body.
    Status {
        code: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// Close the connection without answering, as a server that dropped an idle connection.
    Close,
    /// Never answer, not even the head.
    Hang,
    /// These texts as they are, on a WebSocket. The others get the ids of their response there.
    Texts(Vec<String>),
}

/// A part of a `Reply::Sse` body.
pub enum Part {
    /// Bytes sent as one chunk. The last part goes out in the same write as the body's end.
    Bytes(Vec<u8>),
    /// Wait this long before the next part.
    Delay(Duration),
    /// Never send anything more.
    Hang,
    /// Close the connection in the middle of the body.
    Cut,
    /// On a WebSocket, send a ping and wait for its answer.
    Ping,
}

impl Reply {
    /// A whole event stream: each JSON text is one event's data.
    pub fn sse(events: &[&str]) -> Self {
        Self::Sse(vec![Part::Bytes(sse_body(events))])
    }

    /// A whole answer of Anthropic's Messages API with these content blocks, the texts streamed
    /// in deltas. A call's `input` may be given as JSON text. It read 10 tokens, wrote 50 to the
    /// cache and found 40 there.
    pub fn blocks(blocks: &[Value], stop_reason: &str) -> Self {
        let mut events = vec![json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 10, "cache_creation_input_tokens": 50,
                "cache_read_input_tokens": 40, "output_tokens": 1}}})];
        for (index, block) in blocks.iter().enumerate() {
            let mut start = block.clone();
            let mut deltas = Vec::new();
            let mut cut = |field: &str, empty: Value, delta: &str| {
                if let Some(whole) = start.get_mut(field) {
                    let text = whole.as_str().map_or(whole.to_string(), str::to_owned);
                    *whole = empty;
                    let mut half = text.len() / 2;
                    while !text.is_char_boundary(half) {
                        half += 1;
                    }
                    let (one, two) = text.split_at(half);
                    deltas.extend([one, two].map(|text| json!({"type": delta, (field): text})));
                }
            };
            match block["type"].as_str().unwrap() {
                "text" => cut("text", json!(""), "text_delta"),
                "thinking" => {
                    cut("thinking", json!(""), "thinking_delta");
                    cut("signature", json!(""), "signature_delta");
                }
                "tool_use" | "server_tool_use" => cut("input", json!({}), "input_json_delta"),
                _ => {}
            }
            events.push(json!({"type": "content_block_start", "index": index,
                "content_block": start}));
            for mut delta in deltas {
                if let Some(input) = delta.as_object_mut().unwrap().remove("input") {
                    delta["partial_json"] = input;
                }
                events.push(json!({"type": "content_block_delta", "index": index,
                    "delta": delta}));
            }
            events.push(json!({"type": "content_block_stop", "index": index}));
        }
        events.push(
            json!({"type": "message_delta", "delta": {"stop_reason": stop_reason},
            "usage": {"output_tokens": 7, "output_tokens_details": {"thinking_tokens": 3}}}),
        );
        events.push(json!({"type": "message_stop"}));
        let events: Vec<String> = events.iter().map(Value::to_string).collect();
        Self::sse(&events.iter().map(String::as_str).collect::<Vec<_>>())
    }

    pub fn status(code: u16, headers: &[(&str, &str)], body: &str) -> Self {
        Self::Status {
            code,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.to_owned(),
        }
    }
}

/// Each JSON text as an SSE event.
pub fn sse_body(events: &[&str]) -> Vec<u8> {
    events
        .iter()
        .flat_map(|event| format!("data: {event}\n\n").into_bytes())
        .collect()
}

/// A request the server read.
#[derive(Clone, Debug)]
pub struct Seen {
    /// Which connection it came on, counted from 0 in the order they were accepted.
    pub connection: usize,
    pub method: String,
    pub path: String,
    /// In the order sent, names in lowercase.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub came: Came,
}

impl Seen {
    /// The first value of the header `name`, given in lowercase.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(seen, _)| seen == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The input items that OpenAI's refusal of another one lists for the ChatGPT plan. The names are
/// those of the Responses API.
const PLAN_ITEMS: [&str; 11] = [
    "message",
    "item_reference",
    "additional_tools",
    "compaction_trigger",
    "compaction",
    "reasoning",
    "web_search_call",
    "function_call",
    "function_call_output",
    "custom_tool_call",
    "custom_tool_call_output",
];

/// The plan's answer to a request with an item it does not take, as the live run of 2026-12-27 got it.
fn plan_refuses(seen: &Seen) -> Option<Reply> {
    if seen.header("anthropic-version").is_some() {
        return None;
    }
    let body: Value = serde_json::from_slice(&seen.body).ok()?;
    let is_taken = |item: &Value| {
        let kind = item["type"].as_str().unwrap_or("message");
        PLAN_ITEMS.contains(&kind) && item["role"] != "system"
    };
    let is_refused = !body["input"].as_array()?.iter().all(is_taken);
    is_refused.then(|| {
        let error = json!({"type": "invalid_request_error", "param": "input",
            "code": "subscription_sharing_unsupported_capability",
            "message": "User subscription sharing currently supports only some items."});
        Reply::status(400, &[], &json!({ "error": error }).to_string())
    })
}

struct Shared {
    /// It answers as OpenAI does to a key, not to a ChatGPT plan.
    takes_key: bool,
    connections: usize,
    answer: Answer,
    seen: Vec<Seen>,
    first: Option<Box<First>>,
    shakes: VecDeque<Shake>,
    handshakes: usize,
    forgets: bool,
    /// WebSockets that are open now.
    open: usize,
    /// See `FakeServer::compares`.
    compares: bool,
    refused: Option<Reply>,
}

/// See `FakeServer::answer_first`.
type First = dyn Fn(&[Seen]) -> Option<Reply> + Send;

type Answer = Box<dyn FnMut(&Seen) -> Reply + Send>;

/// Answers with `replies` in order, then says that they ran out.
fn scripted(replies: Vec<Reply>) -> Answer {
    let mut replies = VecDeque::from(replies);
    let ran_out = || Reply::status(418, &[], r#"{"detail":"the script ran out"}"#);
    Box::new(move |_| replies.pop_front().unwrap_or_else(ran_out))
}

/// Runs the test `name` again in a process of its own, which gets a folder from here and trusts the
/// roots in its file `bundle.pem` and its folder `certs`. The process that started it gets `None`.
/// The new process ends after a minute, also when a thread of it hangs.
#[cfg(target_os = "linux")]
pub fn with_own_roots(name: &str) -> Option<std::path::PathBuf> {
    const FOLDER: &str = "CIELR_TEST_ROOTS";
    if let Some(folder) = std::env::var_os(FOLDER) {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(60));
            eprintln!("the test ran past its time limit");
            std::process::exit(1);
        });
        return Some(folder.into());
    }
    let scratch = crate::tools::test_support::Scratch::new();
    std::fs::create_dir(scratch.0.join("certs")).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", name])
        .env(FOLDER, &scratch.0)
        .env("SSL_CERT_FILE", scratch.0.join("bundle.pem"))
        .env("SSL_CERT_DIR", scratch.0.join("certs"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("1 passed"), "{child:?}");
    None
}

/// The scripted server. It runs on the test's runtime until the runtime ends.
pub struct FakeServer {
    addr: SocketAddr,
    shared: Arc<Mutex<Shared>>,
}

impl FakeServer {
    /// Listens on a free local port.
    pub async fn start(replies: Vec<Reply>) -> Self {
        Self::start_on(SocketAddr::from(([127, 0, 0, 1], 0)), replies).await
    }

    /// Listens on `addr`, for a test that needs the port known before the server exists.
    pub async fn start_on(addr: SocketAddr, replies: Vec<Reply>) -> Self {
        Self::listen(addr, scripted(replies)).await
    }

    /// Listens on a free local port and answers each request with what `answer` makes of it.
    pub async fn answering(answer: impl FnMut(&Seen) -> Reply + Send + 'static) -> Self {
        Self::listen(SocketAddr::from(([127, 0, 0, 1], 0)), Box::new(answer)).await
    }

    async fn listen(addr: SocketAddr, answer: Answer) -> Self {
        let listener = TcpListener::bind(addr).await.expect("the port is free");
        let addr = listener
            .local_addr()
            .expect("a bound listener has an address");
        let shared = Arc::new(Mutex::new(Shared {
            takes_key: false,
            connections: 0,
            answer,
            seen: Vec::new(),
            first: None,
            shakes: VecDeque::new(),
            handshakes: 0,
            forgets: false,
            open: 0,
            compares: crate::identity::uses_websocket(),
            refused: None,
        }));
        let accepting = shared.clone();
        tokio::spawn(async move {
            for connection in 0.. {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                accepting.lock().expect("no test panicked").connections += 1;
                tokio::spawn(serve(stream, connection, accepting.clone()));
            }
        });
        Self { addr, shared }
    }

    /// The Responses URL on this server.
    pub fn url(&self) -> String {
        format!("http://{}/v1/responses", self.addr)
    }

    /// The server's own address, for a client that adds the path itself.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Replaces the replies not sent yet.
    pub fn script(&self, replies: Vec<Reply>) {
        self.shared.lock().expect("no test panicked").answer = scripted(replies);
    }

    /// Lets `answer` reply to a request in place of the script. It gets the requests read so far,
    /// the last of which is the one to answer.
    pub fn answer_first(&self, answer: impl Fn(&[Seen]) -> Option<Reply> + Send + 'static) {
        self.shared.lock().expect("no test panicked").first = Some(Box::new(answer));
    }

    /// Takes the input items that OpenAI takes with a key. Without it, those of a ChatGPT plan.
    pub fn take_key(&self) {
        self.shared.lock().expect("no test panicked").takes_key = true;
    }

    /// How many connections came so far.
    pub fn connections(&self) -> usize {
        self.shared.lock().expect("no test panicked").connections
    }

    /// Every request read so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.shared.lock().expect("no test panicked").seen.clone()
    }
}

/// Notes `seen` and gives its number and what it gets.
fn next_reply(shared: &Mutex<Shared>, seen: Seen) -> (usize, Reply) {
    let mut shared = shared.lock().expect("no test panicked");
    if let Some(refused) = shared.refused.take() {
        let last = shared.seen.len() - 1;
        if seen.body == shared.seen[last].body {
            shared.seen[last] = seen;
            return (last + 1, refused);
        }
    }
    shared.seen.push(seen);
    let Shared {
        takes_key,
        answer,
        seen,
        first,
        ..
    } = &mut *shared;
    let refused = (seen.last()).filter(|_| !*takes_key).and_then(plan_refuses);
    if let Some(refused) = refused {
        return (seen.len(), refused);
    }
    let reply = first.as_ref().and_then(|first| first(seen));
    let reply = reply.unwrap_or_else(|| answer(&seen[seen.len() - 1]));
    (seen.len(), reply)
}

async fn serve(stream: TcpStream, connection: usize, shared: Arc<Mutex<Shared>>) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    while let Some((method, path, headers, body)) = read_request(&mut read).await {
        let seen = Seen {
            connection,
            method,
            path,
            headers,
            body,
            came: Came::OverHttp,
        };
        if seen.header("upgrade").is_some() {
            let _ = socket::serve(read, write, seen, &shared).await;
            return;
        }
        if seen.method == "HEAD" {
            shared.lock().expect("no test panicked").seen.push(seen);
            if write
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .is_err()
            {
                return;
            }
            continue;
        }
        let is_openai = seen.path.ends_with("/responses");
        let (_, reply) = next_reply(&shared, seen);
        match reply {
            Reply::Texts(_) => unreachable!("a reply for a WebSocket"),
            Reply::Close => return,
            Reply::Hang => std::future::pending::<()>().await,
            Reply::Status {
                code,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {code} Scripted\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                head.push_str(&body);
                if write.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
            }
            Reply::Sse(parts) => {
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nx-request-id: req_{}\r\n\r\n",
                    connection
                );
                if write.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let count = parts.len();
                let mut ended = false;
                for (index, part) in parts.into_iter().enumerate() {
                    if is_openai && index + 1 == count {
                        socket::opened(&shared).await;
                    }
                    match part {
                        Part::Bytes(bytes) => {
                            let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
                            chunk.extend_from_slice(&bytes);
                            chunk.extend_from_slice(b"\r\n");
                            if index + 1 == count {
                                chunk.extend_from_slice(b"0\r\n\r\n");
                                ended = true;
                            }
                            if write.write_all(&chunk).await.is_err() {
                                return;
                            }
                        }
                        Part::Delay(wait) => tokio::time::sleep(wait).await,
                        Part::Hang => std::future::pending::<()>().await,
                        Part::Cut => return,
                        Part::Ping => unreachable!("a part for a WebSocket"),
                    }
                }
                if !ended && write.write_all(b"0\r\n\r\n").await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Reads one request: its method, its path, its headers and its body, sent with a length or
/// chunked. `None` when the connection closed.
pub async fn read_request(
    read: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut line = String::new();
    if read.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let mut words = line.split(' ');
    let (method, path) = (words.next()?.to_owned(), words.next()?.to_owned());
    let (mut headers, mut length, mut chunked) = (Vec::new(), 0, false);
    loop {
        line.clear();
        if read.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let (name, value) = (name.to_ascii_lowercase(), value.trim());
            match name.as_str() {
                "content-length" => length = value.parse().ok()?,
                "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
                _ => {}
            }
            headers.push((name, value.to_owned()));
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            read.read_line(&mut line).await.ok()?;
            let size = usize::from_str_radix(line.trim_end(), 16).ok()?;
            let start = body.len();
            body.resize(start + size, 0);
            read.read_exact(&mut body[start..]).await.ok()?;
            line.clear();
            read.read_line(&mut line).await.ok()?;
            if size == 0 {
                break;
            }
        }
    } else {
        body.resize(length, 0);
        read.read_exact(&mut body).await.ok()?;
    }
    Some((method, path, headers, body))
}

/// Credentials that hand out a token and count refreshes. A refresh takes 50 ms, so requests
/// that got a 401 together are still waiting when it ends, and names its token `token-<n>`.
pub struct FakeCredentials {
    token: RefCell<String>,
    refreshes: Cell<u32>,
    /// Which calls fail with class `auth`, as a signed-out route does.
    signed_out: SignedOut,
}

#[derive(PartialEq)]
enum SignedOut {
    No,
    AtRefresh,
    Always,
}

impl FakeCredentials {
    pub fn new(token: &str) -> Self {
        Self {
            token: RefCell::new(token.to_owned()),
            refreshes: Cell::new(0),
            signed_out: SignedOut::No,
        }
    }

    /// Credentials whose `token` fails with class `auth`.
    pub fn signed_out() -> Self {
        Self {
            signed_out: SignedOut::Always,
            ..Self::new("old")
        }
    }

    /// Credentials that hand out `token` once and fail with class `auth` at refresh.
    pub fn signed_out_at_refresh(token: &str) -> Self {
        Self {
            signed_out: SignedOut::AtRefresh,
            ..Self::new(token)
        }
    }

    fn signed_out_error() -> ModelError {
        ModelError::new(ErrorClass::Auth, false, "The route is signed out.")
    }

    pub fn refreshes(&self) -> u32 {
        self.refreshes.get()
    }
}

impl Credentials for FakeCredentials {
    async fn token(&self) -> Result<String, ModelError> {
        if self.signed_out == SignedOut::Always {
            return Err(Self::signed_out_error());
        }
        Ok(self.token.borrow().clone())
    }

    fn stored(&self) -> ReadStored {
        let signed_in = self.signed_out != SignedOut::Always;
        let token = signed_in.then(|| self.token.borrow().clone());
        Box::new(move || token.map(Stored::new))
    }

    async fn refresh(&self, _failed: &str) -> Result<String, ModelError> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if self.signed_out == SignedOut::AtRefresh {
            return Err(Self::signed_out_error());
        }
        let count = self.refreshes.get() + 1;
        self.refreshes.set(count);
        let token = format!("token-{count}");
        self.token.replace(token.clone());
        Ok(token)
    }

    fn remedy(&self) -> &str {
        "run `cielr login chatgpt`"
    }
}

/// Runs a test on a current-thread runtime, as cielR runs, and fails it after `limit`.
pub fn run<F: Future>(limit: Duration, test: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the runtime builds")
        .block_on(async {
            tokio::time::timeout(limit, test)
                .await
                .expect("the test ran past its time limit")
        })
}

/// Runs 2 futures at once on the current task and returns both outputs.
pub async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut a_out, mut b_out) = (None, None);
    poll_fn(|cx| {
        if a_out.is_none()
            && let Poll::Ready(out) = a.as_mut().poll(cx)
        {
            a_out = Some(out);
        }
        if b_out.is_none()
            && let Poll::Ready(out) = b.as_mut().poll(cx)
        {
            b_out = Some(out);
        }
        if a_out.is_some() && b_out.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (a_out.expect("a finished"), b_out.expect("b finished"))
}
