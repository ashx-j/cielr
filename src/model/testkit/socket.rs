//! The fake server's side of OpenAI's WebSocket mode. It refuses what a strict server would: a frame
//! that is not masked, a response that is not the socket's last one, and a `stream` field.
//!
//! A request on a socket takes the next `Reply`, like one over HTTP, and is `Seen` with the body
//! that HTTP would have had. So a test of requests works for both.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use memchr::memmem;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{Part, Reply, Seen, Shared, next_reply};
use crate::http::accept_key;

const PREVIOUS: &[u8] = b",\"previous_response_id\":\"";
const INPUT: &[u8] = b",\"input\":[";
const CREATE: &[u8] = b"{\"type\":\"response.create\",";

/// What OpenAI's server says before `response.created`, and before the end of an answer: the last 3 as
/// the live run of 2026-12-27 got them, and the limits as public recordings of the Codex CLI have them.
const LIMITS: &str = r#"{"type":"codex.rate_limits","plan_type":"plus","rate_limits":{"allowed":true,"limit_reached":false,"primary":{"used_percent":3,"window_minutes":10080,"reset_after_seconds":604739,"reset_at":1787329759},"secondary":null},"credits":null}"#;
const METADATA: &str =
    r#"{"type":"codex.response.metadata","headers":{"x-models-etag":"W/\"1\""}}"#;
const LATE_METADATA: &str =
    r#"{"type":"response.metadata","sequence_number":7,"response_id":"resp_9","metadata":{}}"#;
const TIMING: &str =
    r#"{"type":"responsesapi.websocket_timing","timing_metrics":{"response_id":"resp_9"}}"#;

/// What the server does with the handshake of a WebSocket.
#[derive(Clone, Copy, Debug)]
pub enum Shake {
    Open,
    /// Answers with this status.
    Refuse(u16),
    /// Closes the connection.
    Close,
    /// Never answers.
    Hang,
    /// Opens it, and then says nothing, as a proxy that lets nothing through.
    Mute,
}

/// How a request came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Came {
    OverHttp,
    /// All of it, over a WebSocket.
    Whole,
    /// Only what came after the response before it.
    New,
}

/// What a socket has of its last response.
struct Held {
    id: String,
    items: Vec<u8>,
}

/// The open WebSocket of 1 client.
struct Socket<R, W> {
    read: R,
    write: W,
    /// Frames that go out together at the next `flush`.
    queued: Vec<u8>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Socket<R, W> {
    /// The kind, whether it is the last of its message, and the content of the next frame.
    async fn frame(&mut self) -> io::Result<(u8, bool, Vec<u8>)> {
        let mut head = [0; 2];
        self.read.read_exact(&mut head).await?;
        let [first, second] = head;
        assert_eq!(first & 0x70, 0, "a frame with an extension");
        assert_ne!(second & 0x80, 0, "a frame of a client without a mask");
        let len = match second & 0x7f {
            126 => usize::from(self.read.read_u16().await?),
            127 => self.read.read_u64().await? as usize,
            len => usize::from(len),
        };
        let mut mask = [0; 4];
        self.read.read_exact(&mut mask).await?;
        let mut content = vec![0; len];
        self.read.read_exact(&mut content).await?;
        for (byte, key) in content.iter_mut().zip(mask.into_iter().cycle()) {
            *byte ^= key;
        }
        Ok((first & 0xf, first & 0x80 != 0, content))
    }

    fn queue(&mut self, kind: u8, content: &[u8]) {
        let frame = &mut self.queued;
        frame.push(0x80 | kind);
        match content.len() {
            len @ 0..126 => frame.push(len as u8),
            len @ 126..0x1_0000 => {
                frame.push(126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(content);
    }

    async fn flush(&mut self) -> io::Result<()> {
        self.write
            .write_all(&std::mem::take(&mut self.queued))
            .await
    }

    async fn send(&mut self, kind: u8, content: &[u8]) -> io::Result<()> {
        self.queue(kind, content);
        self.flush().await
    }

    async fn say(&mut self, event: &Value) -> io::Result<()> {
        self.send(1, event.to_string().as_bytes()).await
    }

    /// The next message, after the pings before it. Fails when the client closes the socket.
    async fn message(&mut self) -> io::Result<Vec<u8>> {
        let mut message = Vec::new();
        loop {
            match self.frame().await? {
                (0 | 1, last, part) => {
                    message.extend_from_slice(&part);
                    if last {
                        return Ok(message);
                    }
                }
                (9, _, said) => self.send(10, &said).await?,
                (10, ..) => {}
                (8, ..) => return Err(io::ErrorKind::ConnectionAborted.into()),
                (kind, ..) => panic!("a frame of kind {kind}"),
            }
        }
    }

    /// Asks the client whether it is there, and waits for the right answer.
    async fn ask(&mut self) -> io::Result<()> {
        self.send(9, b"ask?").await?;
        match self.frame().await? {
            (10, true, said) if said == b"ask?" => Ok(()),
            other => panic!("{other:?} is no answer to a ping"),
        }
    }
}

/// Counts a WebSocket as open.
struct Open<'a>(&'a Mutex<Shared>);

impl<'a> Open<'a> {
    fn new(shared: &'a Mutex<Shared>) -> Self {
        shared.lock().expect("no test panicked").open += 1;
        Self(shared)
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        if let Ok(mut shared) = self.0.lock() {
            shared.open -= 1;
        }
    }
}

/// Waits a moment for a WebSocket, if `FakeServer::compares`.
pub(super) async fn opened(shared: &Mutex<Shared>) {
    let (asked, waits) = {
        let shared = shared.lock().expect("no test panicked");
        // A test whose first requests open none is none of turns.
        let opens = shared.handshakes > 0 || shared.seen.len() < 4;
        (
            shared.handshakes,
            shared.compares && opens && shared.open == 0,
        )
    };
    if !waits {
        return;
    }
    for turn in 0..30 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let (open, handshakes) = {
            let shared = shared.lock().expect("no test panicked");
            (shared.open, shared.handshakes)
        };
        if turn == 5 && handshakes == asked {
            return;
        }
        if open > 0 {
            // The client waits for a first ping to be answered.
            return a_moment().await;
        }
    }
}

/// Runs the WebSocket of a client that asked for one with `handshake`. Ends when it closes.
pub(super) async fn serve(
    read: impl AsyncRead + Unpin,
    mut write: impl AsyncWrite + Unpin,
    handshake: Seen,
    shared: &Mutex<Shared>,
) -> io::Result<()> {
    let shake = {
        let mut shared = shared.lock().expect("no test panicked");
        shared.handshakes += 1;
        shared.shakes.pop_front().unwrap_or(Shake::Open)
    };
    match shake {
        Shake::Open | Shake::Mute => {}
        Shake::Refuse(code) => {
            let head = format!("HTTP/1.1 {code} Refused\r\ncontent-length: 0\r\n\r\n");
            return write.write_all(head.as_bytes()).await;
        }
        Shake::Close => return Ok(()),
        Shake::Hang => std::future::pending().await,
    }
    let key = handshake.header("sec-websocket-key").expect("the key");
    assert_eq!(handshake.header("sec-websocket-version"), Some("13"));
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\
         sec-websocket-accept: {}\r\n\r\n",
        accept_key(key)
    );
    write.write_all(head.as_bytes()).await?;
    if matches!(shake, Shake::Mute) {
        std::future::pending::<()>().await;
    }
    let mut socket = Socket {
        read,
        write,
        queued: Vec::new(),
    };
    let _open = Open::new(shared);
    let mut held: Option<Held> = None;
    loop {
        let message = socket.message().await?;
        let (settings, previous, new) = parts_of(&message);
        let came = match previous {
            None => Came::Whole,
            Some(_) => Came::New,
        };
        let before = held
            .take()
            .filter(|held| Some(&held.id) == previous.as_ref());
        let forgets = {
            let mut shared = shared.lock().expect("no test panicked");
            std::mem::take(&mut shared.forgets)
        };
        let items = match (came, before) {
            (Came::New, Some(before)) if !forgets => [&before.items, &b","[..], new].concat(),
            (Came::New, _) => {
                let code = "previous_response_not_found";
                let error =
                    json!({"type": "invalid_request_error", "code": code, "message": "Gone."});
                socket
                    .say(&json!({"type": "error", "status": 400, "error": error}))
                    .await?;
                continue;
            }
            _ => new.to_vec(),
        };
        let settings = String::from_utf8(settings).expect("settings are UTF-8");
        let settings = settings.replacen("\"store\":false,", "\"store\":false,\"stream\":true,", 1);
        let body = [b"{", settings.as_bytes(), INPUT, &items, b"]}"].concat();
        let seen = Seen {
            method: "POST".to_owned(),
            body,
            came,
            ..handshake.clone()
        };
        let (number, reply) = next_reply(shared, seen);
        if let Reply::Status {
            code,
            headers,
            body,
        } = &reply
        {
            let mut shared = shared.lock().expect("no test panicked");
            let (code, headers, body) = (*code, headers.clone(), body.clone());
            shared.refused = shared.compares.then_some(Reply::Status {
                code,
                headers,
                body,
            });
        }
        held = answer(&mut socket, reply, format!("resp_{number}"), items).await?;
    }
}

/// The settings, the response that it names, and the items of a `response.create` event.
fn parts_of(message: &[u8]) -> (Vec<u8>, Option<String>, &[u8]) {
    serde_json::from_slice::<Value>(message).expect("a request is JSON");
    let rest = message
        .strip_prefix(CREATE)
        .expect("an event that creates a response");
    // The first one, since a quote inside a tool's text before it is escaped.
    let input = memmem::find(rest, INPUT).expect("a request has an input");
    let (settings, items) = (&rest[..input], &rest[input + INPUT.len()..]);
    let items = items
        .strip_suffix(b"]}")
        .expect("the input ends the request");
    assert!(
        memmem::find(settings, b"\"stream\"").is_none(),
        "a `stream` field"
    );
    match memmem::find(settings, PREVIOUS) {
        None => (settings.to_vec(), None, items),
        Some(at) => {
            let id = settings[at + PREVIOUS.len()..]
                .strip_suffix(b"\"")
                .expect("an id");
            let id = String::from_utf8(id.to_vec()).expect("an id is UTF-8");
            (settings[..at].to_vec(), Some(id), items)
        }
    }
}

/// Sends `reply` as the response `id` to a request with `items`. Gives what the socket then holds.
async fn answer<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    socket: &mut Socket<R, W>,
    reply: Reply,
    id: String,
    mut items: Vec<u8>,
) -> io::Result<Option<Held>> {
    let closed = || io::Error::from(io::ErrorKind::ConnectionAborted);
    let parts = match reply {
        Reply::Close => return Err(closed()),
        Reply::Hang => std::future::pending().await,
        Reply::Status { code, body, .. } => {
            socket.queue(1, LIMITS.as_bytes());
            let mut event = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
            event["type"] = "error".into();
            event["status"] = code.into();
            socket.say(&event).await?;
            return Ok(None);
        }
        Reply::Sse(parts) => parts,
        Reply::Texts(texts) => {
            for text in texts {
                socket.send(1, text.as_bytes()).await?;
            }
            return Ok(None);
        }
    };
    #[derive(Deserialize)]
    struct Event<'a> {
        r#type: &'a str,
        #[serde(borrow)]
        item: Option<&'a RawValue>,
    }
    let (mut began, mut completed, mut waiting) = (false, false, String::new());
    for part in parts {
        match part {
            Part::Bytes(bytes) => waiting += &String::from_utf8_lossy(&bytes),
            Part::Delay(wait) => tokio::time::sleep(wait).await,
            Part::Hang => std::future::pending::<()>().await,
            Part::Cut => return Err(closed()),
            Part::Ping => socket.ask().await?,
        }
        while let Some((event, later)) = waiting.split_once("\n\n") {
            let event = event.trim_start_matches("data: ").to_owned();
            waiting = later.to_owned();
            if !began {
                began = true;
                socket.queue(1, LIMITS.as_bytes());
                socket.queue(1, METADATA.as_bytes());
                let response = json!({"id": id, "status": "in_progress"});
                let event = json!({"type": "response.created", "response": response});
                socket.queue(1, event.to_string().as_bytes());
            }
            let Ok(known) = serde_json::from_str::<Event<'_>>(&event) else {
                socket.queue(1, event.as_bytes());
                continue;
            };
            if let ("response.output_item.done", Some(item)) = (known.r#type, known.item) {
                items.push(b',');
                items.extend_from_slice(item.get().as_bytes());
            }
            match known.r#type {
                "response.created" => {}
                "response.completed"
                | "response.done"
                | "response.incomplete"
                | "response.failed" => {
                    completed = known.r#type == "response.completed";
                    socket.queue(1, LATE_METADATA.as_bytes());
                    socket.queue(1, TIMING.as_bytes());
                    let mut event: Value = serde_json::from_str(&event).expect("it was JSON");
                    event["response"]["id"] = id.clone().into();
                    socket.queue(1, event.to_string().as_bytes());
                }
                _ => socket.queue(1, event.as_bytes()),
            }
        }
        socket.flush().await?;
    }
    if !completed {
        // Over HTTP the body ends here without its last event.
        return Err(closed());
    }
    Ok(Some(Held { id, items }))
}

/// Lets the server's tasks run.
pub async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

impl super::FakeServer {
    /// What the next handshakes of a WebSocket get, in order. Further ones open it.
    pub fn shakes(&self, shakes: impl IntoIterator<Item = Shake>) {
        self.shared().shakes = shakes.into_iter().collect();
    }

    /// Has the next request that names a response hear that it is gone.
    pub fn forget(&self) {
        self.shared().forgets = true;
    }

    /// Whether a test of HTTP runs the same over a WebSocket: a request that got a `Reply::Status` on
    /// one gets it over HTTP too, and is `Seen` once. An answer over HTTP ends once the client has
    /// its WebSocket open. So it is while `CIELR_WEBSOCKET` is `on`.
    pub fn compares(&self, compares: bool) {
        self.shared().compares = compares;
    }

    /// How many WebSockets were asked for.
    pub fn handshakes(&self) -> usize {
        self.shared().handshakes
    }

    /// How each request came, in order.
    pub fn came(&self) -> Vec<Came> {
        self.seen().iter().map(|seen| seen.came).collect()
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        let shared: &Arc<Mutex<Shared>> = &self.shared;
        shared.lock().expect("no test panicked")
    }
}
