//! A thread's requests over a WebSocket, where each sends only what the provider does not have yet.
//! The protocol is OpenAI's <https://developers.openai.com/api/docs/guides/websocket-mode>, and
//! "WebSocket" in `reference/native-routes.md` says what happens when it breaks.
//!
//! The socket opens in the background while an answer comes over HTTP, so no request waits for it. It
//! stays open between requests. The provider keeps the last response of a socket, so the next request
//! names that one (`Chain`) and adds what came since. A request that does not go on where that one
//! ended goes out whole, and one that finds no socket or fails on it goes out over HTTP.

use std::future::poll_fn;
use std::mem;
use std::sync::{Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::SystemTime;

use memchr::memmem;
use tokio::task;

use super::super::sse::to_text;
use super::*;
use crate::http::{Socket, Stop as StopTask, Upgraded};
use crate::limits::{
    SOCKET_AGE_MAX, SOCKET_ANSWERS, SOCKET_BREAKS_MAX, SOCKET_HANDSHAKE, SOCKET_IDLE, SOCKET_PAUSE,
    SOCKET_PAUSE_MAX,
};
use crate::mcp::warn;

/// The code of a request that names a response the provider no longer has.
const NOT_FOUND: &str = "previous_response_not_found";

/// When no thread of the process opens a WebSocket, because only HTTP gets through.
#[derive(Clone, Default)]
pub struct Pause(Arc<Mutex<Paused>>);

#[derive(Default)]
struct Paused {
    until: Option<Instant>,
    /// Pauses since a socket last gave a whole answer.
    times: u32,
    /// Sockets in a row that broke before they gave a whole answer.
    breaks: u32,
}

/// A thread's WebSocket. It has 1 at most.
pub(super) struct Sockets {
    slot: Arc<Mutex<Slot>>,
    pause: Pause,
}

enum Slot {
    Free,
    /// This task opens it.
    Opening {
        _task: StopTask,
    },
    Idle(Held),
    /// A request uses it.
    Busy,
}

/// An open socket without a request.
struct Held {
    socket: Box<Socket>,
    /// `Sum::of` the token that opened it. Another token may be another account's.
    token: u64,
    opened: SystemTime,
    /// When its last request ended.
    used: SystemTime,
    /// It gave a whole answer.
    worked: bool,
    chain: Option<Chain>,
    /// The task that answers pings, and lets the socket go when the server closes it or no request
    /// came for `SOCKET_IDLE`.
    watch: Option<StopTask>,
}

/// The last response of a socket, and what the provider holds with it: the request and its answer.
struct Chain {
    response: String,
    prefix: u64,
    items: usize,
    sum: u64,
}

/// A request's right to the socket. Dropping it leaves the thread without one.
struct Lease<'a>(&'a Mutex<Slot>);

/// The socket that a request may go out on.
#[derive(Clone, Copy)]
pub(super) struct OnSocket<'a> {
    pub(super) sockets: &'a Sockets,
    /// How many of the request's items the provider must have for the rest to go out alone.
    pub(super) settled: usize,
}

/// What came of a request on a socket.
pub(super) enum Tried {
    Finished(Finished),
    /// The answer had begun, or HTTP would fail the same way.
    Failed(Failure),
    /// The request has to go out over HTTP.
    OverHttp {
        /// The provider may have the whole request.
        sent: bool,
    },
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pause {
    /// Whether a socket may open, now that HTTP got through.
    fn allows(&self) -> bool {
        let mut paused = lock(&self.0);
        if paused.breaks >= SOCKET_BREAKS_MAX {
            paused.start("the last ones broke at once");
        }
        paused.until.is_none_or(|until| Instant::now() >= until)
    }

    fn worked(&self) {
        *lock(&self.0) = Paused::default();
    }

    /// A socket broke before its first whole answer.
    fn broke(&self) {
        lock(&self.0).breaks += 1;
    }
}

impl Paused {
    fn start(&mut self, why: &str) {
        self.breaks = 0;
        // Several threads may find out at once.
        if self.until.is_some_and(|until| Instant::now() < until) {
            return;
        }
        let pause = (SOCKET_PAUSE * 2u32.saturating_pow(self.times)).min(SOCKET_PAUSE_MAX);
        self.times += 1;
        self.until = Some(Instant::now() + pause);
        let secs = pause.as_secs();
        warn(&format!(
            "WebSocket: none for {secs} s, since only HTTP works: {why}"
        ));
    }
}

impl Sockets {
    /// Has the next request go out whole.
    pub(super) fn forget(&self) {
        if let Slot::Idle(held) = &mut *lock(&self.slot) {
            held.chain = None;
        }
    }

    /// The open socket, unless it is too old or of another sign-in.
    fn take(&self, token: &str) -> Option<(Lease<'_>, Held)> {
        let mut slot = lock(&self.slot);
        match mem::replace(&mut *slot, Slot::Busy) {
            Slot::Idle(mut held) => {
                let lease = Lease(&self.slot);
                held.watch = None;
                drop(slot);
                let is_young = (held.opened.elapsed()).is_ok_and(|age| age < SOCKET_AGE_MAX);
                let fits = is_young && held.token == Sum::of(token.as_bytes());
                fits.then_some((lease, held))
            }
            other => {
                *slot = other;
                None
            }
        }
    }
}

/// Puts `held` into its thread's `place`, where it waits for the next request.
fn keep(slot: &Arc<Mutex<Slot>>, place: &mut Slot, mut held: Held) {
    held.used = SystemTime::now();
    let watch = task::spawn(watch(Arc::downgrade(slot)));
    held.watch = Some(StopTask::new(watch.abort_handle()));
    *place = Slot::Idle(held);
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut slot = lock(self.0);
        if matches!(*slot, Slot::Busy) {
            *slot = Slot::Free;
        }
    }
}

async fn watch(slot: Weak<Mutex<Slot>>) {
    poll_fn(|cx| {
        let Some(slot) = slot.upgrade() else {
            return Poll::Ready(());
        };
        let mut slot = lock(&slot);
        let Slot::Idle(held) = &mut *slot else {
            return Poll::Ready(());
        };
        // The server pings every 20 s, so this needs no timer.
        let ended = held.socket.poll_unusable(cx).is_ready()
            || held.used.elapsed().is_ok_and(|idle| idle > SOCKET_IDLE);
        if ended {
            *slot = Slot::Free;
            return Poll::Ready(());
        }
        Poll::Pending
    })
    .await;
}

impl Chain {
    fn of(request: &Request<'_>, finished: &Finished, response: String) -> Chain {
        let sent = request.items.iter().map(sum_of);
        let received = (finished.items.iter()).map(|item| Sum::of(item.get().as_bytes()));
        Chain {
            response,
            prefix: Sum::of(request.prefix),
            items: request.items.len() + finished.items.len(),
            sum: sum_of_all(sent.chain(received)),
        }
    }

    /// Whether `request` is the one of this chain, its answer, and something new.
    fn goes_on_in(&self, request: &Request<'_>, settled: usize) -> bool {
        (settled..request.items.len()).contains(&self.items)
            && Sum::of(request.prefix) == self.prefix
            && sum_of_all(request.items[..self.items].iter().map(sum_of)) == self.sum
    }
}

fn sum_of_all(items: impl Iterator<Item = u64>) -> u64 {
    let mut sum = Sum::default();
    items.for_each(|item| sum.add(&item.to_ne_bytes()));
    sum.finish()
}

/// The sum of an item, which is the same before and after it went into the log. An image counts by
/// the name of its file, which cielR writes once.
fn sum_of(item: &InputItem) -> u64 {
    let (kind, call_id, content) = match item {
        InputItem::Raw(raw) => return Sum::of(raw.get().as_bytes()),
        InputItem::Logged { slice, .. } => return slice.sum,
        InputItem::Message { role, content } => (*role as u8, "", content),
        InputItem::ToolOutput {
            call_id, output, ..
        } => (u8::MAX, &**call_id, output),
    };
    let mut sum = Sum::default();
    let mut add = |bytes: &[u8]| {
        sum.add(&bytes.len().to_ne_bytes());
        sum.add(bytes);
    };
    add(&[kind]);
    add(call_id.as_bytes());
    for part in content {
        match part {
            Content::Text(text) => add(text.as_bytes()),
            Content::Image { path, mime } => {
                add(mime.as_bytes());
                add(path.as_os_str().as_encoded_bytes());
            }
        }
    }
    sum.finish()
}

/// The `response.create` event of `request`, without what the provider has as `chain`.
struct Create<'a> {
    request: &'a Request<'a>,
    chain: Option<&'a Chain>,
    /// As `RequestBody::whole`.
    whole: Arc<AtomicBool>,
    reading: &'a Reading,
}

impl http::Body for Create<'_> {
    type Error = Stop;

    async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Stop> {
        const STREAM: &[u8] = b"\"stream\":true,";
        const INPUT: &[u8] = b",\"input\":[";
        let mut writer = BodyWriter {
            upload,
            buffer: Buffer::default(),
            piece: BODY_PIECE,
            reading: self.reading,
            first: false,
        };
        let Request { prefix, items } = self.request;
        let stream = memmem::find(prefix, STREAM).expect("the prefix asks for a stream");
        writer.write(b"{\"type\":\"response.create\",").await?;
        writer.write(&prefix[1..stream]).await?;
        let rest = &prefix[stream + STREAM.len()..];
        let new = match self.chain {
            None => {
                writer.write(rest).await?;
                items
            }
            Some(chain) => {
                // The last one, since the quotes inside the system prompt after it are escaped.
                let input = memmem::rfind(rest, INPUT).expect("the prefix has an input");
                writer.write(&rest[..input]).await?;
                writer.write(b",\"previous_response_id\":").await?;
                writer.write_json(&chain.response).await?;
                writer.write(INPUT).await?;
                writer.first = true;
                &items[chain.items..]
            }
        };
        writer.write_items(new).await?;
        writer.write(b"]}").await?;
        let Buffer { bytes, filled } = &writer.buffer;
        writer.upload.write_last(&bytes[..*filled]).await?;
        self.whole.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// Whether an event is about the account, the connection or its speed, and not about an answer.
/// OpenAI's server sends such events also before `response.created`, and they name no response.
fn is_notice(event: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Kind<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
    }
    // Nearly every event begins like this, and is read once only.
    if let Some(kind) = event.strip_prefix(b"{\"type\":\"response.") {
        return kind.starts_with(b"metadata\"");
    }
    serde_json::from_slice(event).is_ok_and(|Kind { kind }| {
        kind == "response.metadata" || !(kind == "error" || kind.starts_with("response."))
    })
}

/// The request for a WebSocket at `url`.
fn handshake(api: Api, url: Url, session: Option<&str>, token: &str) -> http::Request {
    let get = api.sign(http::Request::new("GET", url), token);
    match session {
        Some(session) => get.header("session-id", session),
        None => get,
    }
}

/// Opens a WebSocket, or says why not.
async fn open(
    http: &http::Client,
    handshake: http::Request,
    connect: Duration,
) -> Result<Box<Socket>, String> {
    let connected = match timeout(connect, http.connect(handshake)).await {
        Ok(connected) => connected.map_err(|error| error.cause())?,
        Err(_) => return Err("no connection in time".to_owned()),
    };
    let mut socket = match timeout(SOCKET_HANDSHAKE, connected.upgrade(is_notice)).await {
        Ok(Ok(Upgraded::Socket(socket))) => socket,
        Ok(Ok(Upgraded::Refused(status))) => return Err(format!("HTTP {status}")),
        Ok(Err(error)) => return Err(error.cause()),
        Err(_) => return Err("no answer to the handshake".to_owned()),
    };
    // Some proxies answer the handshake and then let nothing through.
    match timeout(SOCKET_ANSWERS, socket.answers()).await {
        Ok(Ok(())) => Ok(socket),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("no answer to a ping".to_owned()),
    }
}

/// Why a request failed, without a word of the provider's.
fn reason(failure: &Failure, refused: bool) -> String {
    let ModelError {
        class,
        message,
        code,
        ..
    } = &failure.error;
    if !refused {
        return message.clone();
    }
    let code = code.as_deref().filter(|code| is_name(code));
    let code = code.unwrap_or("none");
    format!("The provider refused it (class {class:?}, code {code}).")
}

impl<C: Credentials> Client<C> {
    /// Sends the requests of `send_signed` over a WebSocket, unless `pause` runs.
    pub fn over_websocket(mut self, pause: Pause) -> Self {
        self.sockets = Some(Sockets {
            slot: Arc::new(Mutex::new(Slot::Free)),
            pause,
        });
        self
    }

    pub fn uses_socket(&self) -> bool {
        self.sockets.is_some()
    }

    /// Whether the thread has an open socket. If that was quiet for a while it gets a ping, so the
    /// request that is about to come waits less for the answer.
    pub fn asks_socket(&self) -> bool {
        let Some(sockets) = &self.sockets else {
            return false;
        };
        match &mut *lock(&sockets.slot) {
            Slot::Idle(held) => {
                // The request finds out what became of it.
                let _ = held.socket.ask();
                true
            }
            _ => false,
        }
    }

    /// Opens a socket for the next request, unless the thread has one. Runs when the provider begins
    /// to answer over HTTP, so a socket that fails now shows that only HTTP works.
    pub(super) fn open_socket(&self, sockets: &Sockets, session: Option<&str>, token: &str) {
        let mut place = lock(&sockets.slot);
        if !matches!(*place, Slot::Free) || !sockets.pause.allows() {
            return;
        }
        let Ok(url) = &self.url else {
            return;
        };
        let handshake = handshake(self.api, url.clone(), session, token);
        let (http, connect) = (self.http.clone(), self.timing.connect);
        let (slot, pause) = (Arc::downgrade(&sockets.slot), sockets.pause.clone());
        let token = Sum::of(token.as_bytes());
        let opening = task::spawn(async move {
            let opened = open(&http, handshake, connect).await;
            let Some(slot) = slot.upgrade() else {
                return;
            };
            let mut place = lock(&slot);
            match opened {
                Ok(socket) => {
                    let now = SystemTime::now();
                    let held = Held {
                        socket,
                        token,
                        opened: now,
                        used: now,
                        worked: false,
                        chain: None,
                        watch: None,
                    };
                    keep(&slot, &mut place, held);
                }
                Err(why) => {
                    *place = Slot::Free;
                    lock(&pause.0).start(&why);
                }
            }
        });
        *place = Slot::Opening {
            _task: StopTask::new(opening.abort_handle()),
        };
    }

    /// Sends the request over the thread's open socket, or says that it has to go out over HTTP. It does
    /// that for each failure before the answer began, and what HTTP answers then counts.
    pub(super) async fn try_socket(
        &self,
        on: OnSocket<'_>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
    ) -> Tried {
        let Sockets { slot, pause } = on.sockets;
        let Some((_lease, mut held)) = on.sockets.take(with.token) else {
            return Tried::OverHttp { sent: false };
        };
        match timeout(SOCKET_ANSWERS, held.socket.answers()).await {
            Ok(Ok(())) => {}
            // The server closed it, which it may do between 2 requests.
            Ok(Err(_)) => return Tried::OverHttp { sent: false },
            Err(_) => {
                warn(&"WebSocket: no answer to a ping, so the request goes over HTTP");
                return Tried::OverHttp { sent: false };
            }
        }
        let chain = held.chain.take();
        let mut chain = chain.filter(|chain| chain.goes_on_in(request, on.settled));
        loop {
            let mut stream = Stream {
                on_socket: true,
                ..Stream::default()
            };
            let socket = &mut held.socket;
            let answer =
                self.answer_on(socket, chain.as_ref(), request, with, on_event, &mut stream);
            let mut failure = match answer.await {
                Ok(finished) => {
                    pause.worked();
                    held.worked = true;
                    if finished.status == Status::Completed
                        && !stream.ends_unnamed
                        && let Some(response) = stream.response_id
                    {
                        held.chain = Some(Chain::of(request, &finished, response));
                        keep(slot, &mut lock(slot), held);
                    }
                    return Tried::Finished(finished);
                }
                Err(failure) => failure,
            };
            stream.pass_piece(on_event);
            let whole = stream.whole.load(Ordering::Relaxed);
            let why = reason(&failure, stream.refused);
            let began = stream.response_id.is_some();
            let lost = failure.error.code.as_deref() == Some(NOT_FOUND);
            if lost && !began && whole && chain.take().is_some() {
                warn(&"WebSocket: the provider lost the last response, so all goes out");
                continue;
            }
            if stream.sourceless {
                failure.error.before_stream = true;
                failure.error.unsent = Some(Unsent::Content);
                return Tried::Failed(failure);
            }
            if !held.worked {
                pause.broke();
            }
            if began {
                warn(&format!("WebSocket: it failed during an answer: {why}"));
                return Tried::Failed(failure);
            }
            warn(&format!(
                "WebSocket: it failed, so the request goes over HTTP: {why}"
            ));
            return Tried::OverHttp {
                sent: whole && !stream.refused,
            };
        }
    }

    async fn answer_on(
        &self,
        socket: &mut Socket,
        chain: Option<&Chain>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
        stream: &mut Stream,
    ) -> Result<Finished, Failure> {
        let create = Create {
            request,
            chain,
            whole: stream.whole.clone(),
            reading: with.reading,
        };
        // On the heap, and only while it is sent.
        let sent = Box::pin(async {
            unread::CLIENT.before_request().await;
            socket.send(&create).await
        });
        match timeout_at(with.first_event, sent).await {
            Ok(Ok(())) => {}
            Ok(Err(Unanswered::Http(error))) => {
                return Err(stream.broken("The connection broke", Some(error.cause())));
            }
            Ok(Err(Unanswered::Body(Stop::Io(path, error)))) => {
                stream.sourceless = true;
                return Err(stream.unreadable(&path, &error));
            }
            Ok(Err(Unanswered::Body(Stop::Closed))) => {
                unreachable!("only a refused or broken upload is closed")
            }
            Err(_) => return Err(stream.silent()),
        }
        loop {
            let deadline = stream
                .last_event
                .map_or(with.first_event, |at| at + self.timing.between_events);
            let next = stream.passes_piece(on_event, socket.message());
            let event = match timeout_at(deadline, next).await {
                Ok(Ok(Some(event))) => to_text(event),
                Ok(Ok(None)) => {
                    let lead = "The stream ended before the response finished";
                    return Err(stream.broken(lead, None));
                }
                Ok(Err(error)) => {
                    let cause = http::Error::Body(error).cause();
                    return Err(stream.broken("The stream broke off", Some(cause)));
                }
                Err(_) => return Err(stream.silent()),
            };
            let remedy = self.credentials.remedy();
            if let Some(finished) = stream.handle(&event, on_event, remedy)? {
                return Ok(finished);
            }
            stream.last_event = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests;
