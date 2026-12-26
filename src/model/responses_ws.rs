//! Prototype: the Responses API over a WebSocket, where a request sends only what the provider does
//! not know yet. `CIELR_WEBSOCKET` switches it on. The protocol is OpenAI's
//! <https://developers.openai.com/api/docs/guides/websocket-mode>.
//!
//! The socket stays open between a thread's requests. The provider keeps the last response of a
//! socket, so the next request names it and adds what came since. Every other request goes out
//! whole: the first one on a socket, one that does not go on where the last one ended (a
//! compaction, another model, other tools), and one after a failure.

use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;

use memchr::memmem;
use tokio::task;

use super::super::live;
use super::*;
use crate::http::{Socket, Stop as StopTask, Upgraded};

const NOT_FOUND: &str = "previous_response_not_found";
const TOO_OLD: &str = "websocket_connection_limit_reached";

/// A thread's socket while no request is on it.
#[derive(Clone, Default)]
pub(super) struct Sockets(Arc<Mutex<Option<Held>>>);

struct Held {
    socket: Box<Socket>,
    /// `Sum::of` the token that opened it. Another token may be another account's.
    token: u64,
    last: Option<Last>,
    /// The task that answers pings and lets the socket go when the server closes it.
    _watch: StopTask,
}

/// What the provider holds: a request and its answer.
struct Last {
    response: String,
    prefix: u64,
    items: usize,
    sum: u64,
}

impl Sockets {
    fn held(&self) -> MutexGuard<'_, Option<Held>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn is_open(&self) -> bool {
        self.held().is_some()
    }

    fn take(&self, token: u64) -> Option<(Box<Socket>, Option<Last>)> {
        let mut held = self.held().take().filter(|held| held.token == token)?;
        held.socket.is_idle().then_some((held.socket, held.last))
    }

    fn keep(&self, socket: Box<Socket>, token: u64, last: Option<Last>) {
        let mut held = self.held();
        let watch = task::spawn(watch(Arc::downgrade(&self.0)));
        *held = Some(Held {
            socket,
            token,
            last,
            _watch: StopTask::new(watch.abort_handle()),
        });
    }
}

async fn watch(held: Weak<Mutex<Option<Held>>>) {
    poll_fn(|cx| {
        let Some(held) = held.upgrade() else {
            return Poll::Ready(());
        };
        let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(open) = &mut *held else {
            return Poll::Ready(());
        };
        open.socket.poll_unusable(cx).map(|()| *held = None)
    })
    .await;
}

impl Last {
    fn of(request: &Request<'_>, finished: &Finished, response: String) -> Last {
        let mut sum = Sum::default();
        add_items(&mut sum, request.items);
        for item in &finished.items {
            sum.add(&Sum::of(item.get().as_bytes()).to_ne_bytes());
        }
        Last {
            response,
            prefix: Sum::of(request.prefix),
            items: request.items.len() + finished.items.len(),
            sum: sum.finish(),
        }
    }

    /// Whether `request` is this one, its answer, and something new.
    fn goes_on_in(&self, request: &Request<'_>) -> bool {
        if request.items.len() <= self.items || Sum::of(request.prefix) != self.prefix {
            return false;
        }
        let mut sum = Sum::default();
        add_items(&mut sum, &request.items[..self.items]);
        sum.finish() == self.sum
    }
}

/// Adds a sum of each item's bytes, or of what its bytes are made from.
fn add_items(sum: &mut Sum, items: &[InputItem]) {
    for item in items {
        let one = match item {
            InputItem::Raw(raw) => Sum::of(raw.get().as_bytes()),
            InputItem::Logged { slice, .. } => slice.sum,
            InputItem::Message { role, content } => {
                let role = format!("message {}", *role as u8);
                sum_of_content(&role, content)
            }
            InputItem::ToolOutput {
                call_id, output, ..
            } => sum_of_content(call_id, output),
        };
        sum.add(&one.to_ne_bytes());
    }
}

fn sum_of_content(of: &str, content: &[Content]) -> u64 {
    let mut sum = Sum::default();
    sum.add(of.as_bytes());
    for part in content {
        let (kind, bytes) = match part {
            Content::Text(text) => ("\0text\0", text.as_bytes()),
            Content::Image { path, .. } => ("\0image\0", path.as_os_str().as_encoded_bytes()),
        };
        sum.add(kind.as_bytes());
        sum.add(bytes);
    }
    sum.finish()
}

/// The `response.create` event of `request`, without what the provider has of it as `last`.
struct Create<'a> {
    request: &'a Request<'a>,
    last: Option<&'a Last>,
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
        let settings = memmem::find(prefix, STREAM).expect("the prefix asks for a stream");
        writer.write(b"{\"type\":\"response.create\",").await?;
        writer.write(&prefix[1..settings]).await?;
        let rest = &prefix[settings + STREAM.len()..];
        let new = match self.last {
            None => {
                writer.write(rest).await?;
                items
            }
            Some(last) => {
                // Quotes inside the system prompt after it are escaped.
                let input = memmem::rfind(rest, INPUT).expect("the prefix has an input");
                writer.write(&rest[..input]).await?;
                writer.write(b",\"previous_response_id\":").await?;
                writer.write_json(&last.response).await?;
                writer.write(INPUT).await?;
                writer.first = true;
                &items[last.items..]
            }
        };
        writer.write_items(new).await?;
        writer.write(b"]}").await?;
        let Buffer { bytes, filled } = &writer.buffer;
        live::sends(*filled);
        writer.upload.write_last(&bytes[..*filled]).await?;
        self.whole.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl<C: Credentials> Client<C> {
    /// Sends requests of `send_signed` over a WebSocket.
    pub fn over_websocket(mut self) -> Self {
        self.sockets = Some(Sockets::default());
        self
    }

    /// Whether the next request finds an open socket.
    pub fn holds_socket(&self) -> bool {
        self.sockets.as_ref().is_some_and(Sockets::is_open)
    }

    /// `exchange` over the thread's socket.
    pub(super) async fn exchange_on_socket(
        &self,
        sockets: &Sockets,
        way: Way<'_>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
        stream: &mut Stream,
    ) -> Result<Finished, Failure> {
        stream.on_socket = true;
        let token = Sum::of(with.token.as_bytes());
        let mut held = sockets.take(token);
        loop {
            let was_open = held.is_some();
            let (mut socket, last) = match held.take() {
                Some(held) => held,
                None => {
                    stream.count()?;
                    let began = Instant::now();
                    let opened = self.open_socket(way, with, stream).await;
                    let ended = opened.as_ref().map(|_| None);
                    let ended = ended.map_err(|failure| &failure.error);
                    live::note("handshake", true, None, began.elapsed(), ended);
                    (opened?, None)
                }
            };
            let last = last.filter(|last| last.goes_on_in(request));
            let went_on = last.is_some();
            let began = Instant::now();
            let answered = self.answer_on(&mut socket, last, request, with, on_event, stream);
            let answered = answered.await;
            let first = stream.first_output.map(|at| at - began);
            let ended = answered
                .as_ref()
                .map(Some)
                .map_err(|failure| &failure.error);
            live::note("socket", !went_on, first, began.elapsed(), ended);
            let mut failure = match answered {
                Ok(finished) => {
                    let completed = finished.status == Status::Completed;
                    let response = stream.response_id.take().filter(|_| completed);
                    let last = response.map(|id| Last::of(request, &finished, id));
                    sockets.keep(socket, token, last);
                    if live::compares() {
                        self.compare(way, request, with).await?;
                    }
                    return Ok(finished);
                }
                Err(failure) => failure,
            };
            if stream.last_event.is_none() {
                failure.error.before_stream = true;
                // The provider did no work, and says how the same request works.
                match failure.error.code.as_deref() {
                    Some(NOT_FOUND) if went_on => {
                        held = Some((socket, None));
                        continue;
                    }
                    Some(TOO_OLD) if was_open => continue,
                    _ => {}
                }
            }
            return Err(failure);
        }
    }

    /// Sends `request` again as a whole one over HTTP, whose answer counts for nothing.
    async fn compare(
        &self,
        way: Way<'_>,
        request: &Request<'_>,
        with: With<'_>,
    ) -> Result<(), Failure> {
        let with = With {
            first_event: Instant::now() + self.timing.first_event,
            ..with
        };
        let mut stream = Stream::default();
        self.exchange_noted("compared", way, request, with, &mut |_| {}, &mut stream)
            .await
            .map(drop)
    }

    /// `exchange`, with a line for `live`.
    pub(super) async fn exchange_noted(
        &self,
        name: &str,
        way: Way<'_>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
        stream: &mut Stream,
    ) -> Result<Finished, Failure> {
        let began = Instant::now();
        let answered = self.exchange(way, request, with, on_event, stream).await;
        let first = stream.first_output.map(|at| at - began);
        let ended = answered
            .as_ref()
            .map(Some)
            .map_err(|failure| &failure.error);
        live::note(name, true, first, began.elapsed(), ended);
        answered
    }

    async fn open_socket(
        &self,
        way: Way<'_>,
        with: With<'_>,
        stream: &mut Stream,
    ) -> Result<Box<Socket>, Failure> {
        let opened = Box::pin(timeout(self.timing.connect, async {
            let url = Url::parse(&self.url)?;
            let get = (self.api).sign(http::Request::new("GET", url), with.token);
            let get = match way.session {
                Some(session) => get.header("session-id", session),
                None => get,
            };
            way.http.connect(get).await?.upgrade().await
        }));
        let failed = |why| self.unanswered(why, true, stream);
        let mut failure = match opened.await {
            Ok(Ok(Upgraded::Socket(socket))) => return Ok(socket),
            Ok(Ok(Upgraded::Refused(answer))) => {
                self.refused(answer, with.first_event, stream).await
            }
            Ok(Err(error)) => failed(NoAnswer::Http(error)),
            Err(_) => failed(NoAnswer::Deadline("connect")),
        };
        failure.error.before_stream = true;
        Err(failure)
    }

    async fn answer_on(
        &self,
        socket: &mut Socket,
        last: Option<Last>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
        stream: &mut Stream,
    ) -> Result<Finished, Failure> {
        stream.whole.store(false, Ordering::Relaxed);
        stream.count()?;
        let create = Create {
            request,
            last: last.as_ref(),
            whole: stream.whole.clone(),
            reading: with.reading,
        };
        let sent = timeout_at(with.first_event, Box::pin(socket.send(&create))).await;
        let why = match sent {
            Ok(Ok(())) => None,
            Ok(Err(Unanswered::Http(error))) => Some(NoAnswer::Http(error)),
            Ok(Err(Unanswered::Body(Stop::Io(path, error)))) => Some(NoAnswer::Body(path, error)),
            Ok(Err(Unanswered::Body(Stop::Closed))) => {
                unreachable!("only a broken connection takes no more")
            }
            Err(_) => Some(NoAnswer::Deadline("answer")),
        };
        if let Some(why) = why {
            let whole = stream.whole.load(Ordering::Relaxed);
            return Err(self.unanswered(why, !whole, stream));
        }
        loop {
            let deadline = stream
                .last_event
                .map_or(with.first_event, |at| at + self.timing.between_events);
            let event = match timeout_at(deadline, socket.message()).await {
                Ok(Ok(Some(event))) => event,
                Ok(Ok(None)) => {
                    let lead = "The provider closed the connection before the response finished";
                    return Err(stream.broken(lead, None));
                }
                Ok(Err(error)) => {
                    return Err(stream.broken("The stream broke off", Some(error.to_string())));
                }
                Err(_) => return Err(stream.silent()),
            };
            let event = String::from_utf8_lossy(event);
            let remedy = self.credentials.remedy();
            if let Some(finished) = stream.handle(&event, on_event, remedy)? {
                return Ok(finished);
            }
            stream.heard();
        }
    }

    /// The failure of a request that got no answer. `again` says that the provider did no work.
    pub(super) fn unanswered(&self, why: NoAnswer, again: bool, stream: &Stream) -> Failure {
        let broken = |lead: &str, detail| {
            let mut failure = Stream::default().broken(lead, detail);
            if again {
                failure.next = Next::Retry(None);
            }
            failure
        };
        match why {
            NoAnswer::Body(path, error) => stream.unreadable(&path, &error),
            // A bad URL or header: a retry would fail the same way.
            NoAnswer::Http(error @ http::Error::Unusable(..)) => {
                let lead = "The request to the provider could not be built";
                stream.fatal(lead, Some(error.to_string()))
            }
            NoAnswer::Http(error) => {
                let lead = "The connection to the provider failed";
                broken(lead, Some(error.to_string()))
            }
            NoAnswer::Deadline(what) => {
                broken(&format!("The provider did not {what} in time"), None)
            }
        }
    }
}
