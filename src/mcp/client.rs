//! cielR as an MCP client of Ciel's server and the user's, over Streamable HTTP or the pipes of
//! a child (`stdio`), the 2 variants of `Transport`. What follows is about both, and says so
//! where only HTTP has a thing.
//!
//! `toolbox` makes one `Client` per server and uses 2 calls:
//!
//! - `list_tools` lists every page. Each tool keeps the server's schema bytes, for the model
//!   request and the session log's "tools offered".
//! - `call_tool` runs one tool.
//!
//! A `Client` connects at its first call, never when it is made, so a thread lists nothing
//! before its first prompt. A failed `initialize` leaves it unconnected, and the next call
//! tries again. Between calls it holds no open stream, only an idle keep-alive connection.
//!
//! A request is sent again in these cases only:
//!
//! - The server cannot have received it: there was no connection. It goes again at once.
//! - An `initialize` or `tools/list` lost its answer. Neither changes anything on the server,
//!   so it goes again at once, with a new id. A `tools/call` never does.
//! - A `tools/list` got a 404, which means the session ended. The client starts a new session
//!   and lists again from the first page. A `tools/call` never goes again: Ciel's server answers 404 for an
//!   unknown session before it runs anything, but also for a call that ran while its session
//!   ended.
//!
//! The first 2 cases send a request again at most once between them, and the third at most
//! once. Everything else fails the request. A `tools/call` that got a 404, an HTTP 5xx or
//! JSON-RPC error outside `REFUSED_CODES`, whose connection dropped, whose time ran out, or
//! whose answer could not be read after the request went out fails with
//! `Error::OutcomeUnknown`, because the tool may have run. A failed `tools/list` is
//! `Error::Failed`.
//!
//! A server keeps a session until it is told to end it, so the client sends a `DELETE` when it
//! is dropped, on `end_session`, and for a session whose handshake did not finish.
//!
//! A request never goes through a proxy and never follows a redirect (`HttpClients`), since it
//! carries the server's token, and the answer's tools may run without a permission.
//!
//! When a request's outcome is unknown, or its future is dropped after it went out, the client
//! sends `notifications/cancelled` for it in the background. In an event-stream answer, and on
//! a child's pipe, it answers the server's own requests the way Ciel's ACP bridge does: `ping`
//! with `{}`, any other method with error -32601.
//!
//! A server may repeat what cielR sent it, a token too. So every message of an `Error` or a
//! warning goes through the client's `Secrets` first, and a result and a tool's definition lose
//! the credentials.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use super::secrets::{Secrets, named_arguments};
use super::stdio::{ServerCommand, Stdio};
use crate::http::{self, Answer, BadHeader, Headers, Request, Url};
use crate::identity;
use crate::limits::{
    ERROR_BODY_MAX_BYTES, MCP_ANSWER_MAX_BYTES, MCP_ANSWERS_AT_ONCE, MCP_CALL_TIMEOUT,
    MCP_ERROR_MAX_CHARS, MCP_LIST_MAX_BYTES, MCP_LIST_MAX_PAGES, MCP_LIST_TIMEOUT,
    MCP_REQUEST_TIMEOUT, MCP_START_TIMEOUT, MCP_STREAM_END_WAIT, PROVIDER_WORDS_MAX_CHARS,
    SSE_EVENT_MAX_BYTES,
};
use crate::model::sse::SseDecoder;

/// The MCP version cielR asks for.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// The versions cielR accepts from a server, which it then sends in `MCP-Protocol-Version`.
/// Both have Streamable HTTP, and the 4 methods cielR uses are the same in each. A server
/// that chooses another fails the handshake.
pub const PROTOCOL_VERSIONS: [&str; 2] = ["2025-03-26", PROTOCOL_VERSION];

/// The versions cielR accepts from a stdio server. The first one has no Streamable HTTP, and the
/// same 4 methods.
const STDIO_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", PROTOCOL_VERSION];

/// The JSON-RPC codes of a request the server refused before it ran anything: it could not parse
/// it, or does not know its method or arguments.
const REFUSED_CODES: [i64; 4] = [-32700, -32600, -32601, -32602];

const SESSION_ID: &str = "mcp-session-id";
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

/// Headers the client sets itself. An activation's header with one of these names is dropped,
/// so each goes out once, with the client's value.
const PROTOCOL_HEADERS: [&str; 4] = [
    "accept",
    "content-type",
    SESSION_ID,
    PROTOCOL_VERSION_HEADER,
];

/// A tool a server listed.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The server's JSON schema of the arguments, byte for byte.
    pub input_schema: Box<RawValue>,
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "Annotations::is_empty"
    )]
    pub annotations: Annotations,
}

/// What a server says about a tool's behavior, as far as cielR uses it.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Annotations {
    /// The tool changes nothing.
    #[serde(deserialize_with = "or_default")]
    pub read_only_hint: bool,
}

/// A field that some servers send as `null` when they have nothing to say.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Option::deserialize(deserializer).map(Option::unwrap_or_default)
}

impl Annotations {
    fn is_empty(&self) -> bool {
        *self == Annotations::default()
    }
}

/// The answer to a `tools/call`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallResult {
    #[serde(default, deserialize_with = "or_default")]
    pub content: Vec<Content>,
    /// The tool's JSON output, which a server may send next to `content` or in its place.
    #[serde(default)]
    pub structured_content: Option<Box<RawValue>>,
    /// The tool ran and failed. The model sees `content` as a failed result.
    #[serde(default, deserialize_with = "or_default")]
    pub is_error: bool,
}

/// One block of a tool's `content`.
#[derive(Debug)]
pub enum Content {
    Text(String),
    /// Base64 `data`. Its first bytes say its type.
    Image {
        data: String,
    },
    /// Any other block (audio, a resource or a link to one), as the server sent it.
    Other(Box<RawValue>),
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "lowercase")]
        enum Known {
            Text { text: String },
            Image { data: String },
        }

        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Ok(match serde_json::from_str(raw.get()) {
            Ok(Known::Text { text }) => Self::Text(text),
            Ok(Known::Image { data }) => Self::Image { data },
            Err(_) => Self::Other(raw),
        })
    }
}

/// A failed `list_tools` or `call_tool`. Each message names the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The request did not run: the server could not be reached, or refused it. A failed connect or `initialize` before a call is this too, and so is
    /// a `tools/list` whose answer was lost, since it changes nothing.
    Failed(String),
    /// A `tools/call` was sent, and the server failed at it or no readable answer came back.
    /// The tool may have run. The client never sends it again.
    OutcomeUnknown(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) | Self::OutcomeUnknown(message) => f.write_str(message),
        }
    }
}

/// Time limits of a `Client`, each from the moment a request is sent to its answer.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// `initialize`, its notification, and each page of `tools/list`.
    pub request: Duration,
    pub call: Duration,
    /// All of `Toolbox`'s listing of one server: the handshake and every page.
    pub list: Duration,
    /// The same for a server of the user's own, whose child may first download itself.
    pub start: Duration,
}

impl Default for Timing {
    /// The values in `limits.rs`.
    fn default() -> Self {
        Self {
            request: MCP_REQUEST_TIMEOUT,
            call: MCP_CALL_TIMEOUT,
            list: MCP_LIST_TIMEOUT,
            start: MCP_START_TIMEOUT,
        }
    }
}

/// The HTTP clients of the process's MCP connections, each made at its first use. Neither uses
/// a proxy or follows a redirect. The one for `http` URLs, which Ciel's server has, loads no
/// root certificates, so a thread of Claude Code has none.
#[derive(Clone, Default)]
pub struct HttpClients {
    plain: Rc<OnceCell<http::Client>>,
    secure: Rc<OnceCell<http::Client>>,
}

impl HttpClients {
    fn of(&self, url: &Url) -> Result<http::Client, http::Error> {
        let made = if url.https { &self.secure } else { &self.plain };
        if let Some(client) = made.get() {
            return Ok(client.clone());
        }
        let client = http::Client::direct(url.https)?;
        Ok(made.get_or_init(|| client).clone())
    }
}

/// A connection to one MCP server. See the module's comment.
pub struct Client {
    /// The server's name in the activation, used in error messages.
    name: String,
    transport: Transport,
    secrets: Rc<Secrets>,
    timing: Timing,
    /// `Some(n)` while the nth session is ready. The lock makes concurrent calls share one
    /// handshake, and lets only the first of them that hit an expired session start anew.
    session: Mutex<Option<u64>>,
    sessions: Cell<u64>,
    /// Only the current session's complete list can authorize concurrent calls.
    read_only: RefCell<HashSet<String>>,
    next_id: Cell<u64>,
}

impl Client {
    /// A client of the HTTP server at `url`, which sends `headers` unchanged with every
    /// request, except those named in `PROTOCOL_HEADERS`. Fails when the URL or a header
    /// cannot be used. The URL and the headers count as secrets.
    pub fn http<'a>(
        clients: &HttpClients,
        name: &str,
        url: &str,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        timing: Timing,
    ) -> Result<Self, Error> {
        let failed = |what: String| Error::Failed(format!("MCP server {name} {what}"));
        let headers: Vec<(&str, &str)> = headers.into_iter().collect();
        let values = headers.iter().copied().chain([("", url)]);
        let secrets = Rc::new(Secrets::of(values));
        let url = Url::parse(url).map_err(|error| failed(format!("has a bad URL: {error}")))?;
        let mut kept = Headers::default();
        for (header, value) in headers {
            let name = header.to_ascii_lowercase();
            if PROTOCOL_HEADERS.contains(&&*name) {
                continue;
            }
            kept.add(&name, value).map_err(|bad| {
                failed(match bad {
                    BadHeader::Name => format!("has a bad header name {header:?}"),
                    BadHeader::Value => format!("has a bad value for header {name}"),
                })
            })?;
        }
        let http = (clients.of(&url))
            .map_err(|error| failed(format!("cannot be used: {}", error.cause())))?;
        let transport = Transport::Http(Http {
            http,
            url,
            headers: kept,
            session_id: RefCell::new(None),
            protocol_version: Cell::new(None),
            secrets: secrets.clone(),
            answers: Arc::new(Semaphore::new(MCP_ANSWERS_AT_ONCE)),
        });
        Ok(Self::new(name, transport, secrets, timing))
    }

    /// A client of the stdio server `command` starts. The child starts with the first request
    /// and again with the first one after it ended. Its arguments and variables count as
    /// secrets.
    pub fn stdio(name: &str, command: ServerCommand, timing: Timing) -> Self {
        let values = command.env.iter().map(|(name, value)| (&**name, &**value));
        let secrets = Rc::new(Secrets::of(named_arguments(&command.args).chain(values)));
        let transport = Transport::Stdio(Stdio::new(command, secrets.clone()));
        let timing = Timing {
            request: timing.start,
            ..timing
        };
        Self::new(name, transport, secrets, timing)
    }

    fn new(name: &str, transport: Transport, secrets: Rc<Secrets>, timing: Timing) -> Self {
        Self {
            name: name.to_owned(),
            transport,
            secrets,
            timing,
            session: Mutex::new(None),
            sessions: Cell::new(0),
            read_only: RefCell::default(),
            next_id: Cell::new(1),
        }
    }

    /// The server's name in the activation or the user's file.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn same_server(&self, other: &Self) -> bool {
        match (&self.transport, &other.transport) {
            (Transport::Http(a), Transport::Http(b)) => {
                self.name == other.name && a.url == b.url && a.headers == b.headers
            }
            _ => false,
        }
    }

    pub(super) fn read_only(&self, name: &str) -> bool {
        self.transport.keeps_session() && self.read_only.borrow().contains(name)
    }

    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    /// `text` without the server's secrets.
    pub fn hide(&self, text: &str) -> String {
        self.secrets.hide(text)
    }

    /// Whether the server is a child that does not run now.
    pub fn is_stopped_child(&self) -> bool {
        matches!(&self.transport, Transport::Stdio(stdio) if !stdio.runs())
    }

    /// Ends the server's session, if there is one, in the background: with a `DELETE`, or by
    /// stopping the child. The task ends with the server's answer, or with the child and all it
    /// started. Call it when no request runs. A later one starts a new session.
    pub fn end_session(&self) -> Option<JoinHandle<()>> {
        self.read_only.borrow_mut().clear();
        match &self.transport {
            Transport::Http(http) => http.end_session(),
            Transport::Stdio(stdio) => stdio.stop(),
        }
    }

    /// Every tool the server lists now, in its order, following `nextCursor` for up to
    /// `MCP_LIST_MAX_PAGES` pages and `MCP_LIST_MAX_BYTES`. A tool cielR cannot read is left out with a warning.
    pub async fn list_tools(&self) -> Result<Vec<Tool>, Error> {
        self.read_only.borrow_mut().clear();
        let session = self.session().await?;
        let tools = match self.list_pages(session).await {
            Err(Failure::SessionEnded) => self.list_pages(self.session().await?).await,
            result => result,
        }
        .map_err(|failure| self.error(Kind::List, failure))?;
        let mut read_only = self.read_only.borrow_mut();
        read_only.clear();
        for tool in &tools {
            if tool.annotations.read_only_hint {
                read_only.insert(tool.name.clone());
            } else {
                read_only.remove(&tool.name);
            }
        }
        Ok(tools)
    }

    async fn list_pages(&self, session: u64) -> Result<Vec<Tool>, Failure> {
        #[derive(Serialize)]
        struct Params<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            cursor: Option<&'a str>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            tools: Vec<Box<RawValue>>,
            #[serde(default)]
            next_cursor: Option<String>,
        }

        let (mut tools, mut bytes, mut cursor) = (Vec::new(), 0, None);
        for _ in 0..MCP_LIST_MAX_PAGES {
            let params = Params {
                cursor: cursor.as_deref(),
            };
            let page: Page = self
                .request(
                    session,
                    Kind::List,
                    "tools/list",
                    &params,
                    self.timing.request,
                )
                .await?;
            bytes += page
                .tools
                .iter()
                .map(|tool| tool.get().len())
                .sum::<usize>();
            if bytes > MCP_LIST_MAX_BYTES {
                return Err(Failure::Refused(format!(
                    "listed more than {MCP_LIST_MAX_BYTES} bytes of tools"
                )));
            }
            let credentials = self.secrets.credentials();
            for tool in page.tools {
                match serde_json::from_str::<Tool>(tool.get()) {
                    Ok(tool) if credentials.hide(tool.name.clone()) != tool.name => {
                        super::warn(&format!(
                            "leaving out a tool of MCP server {} whose name holds a credential of its entry",
                            self.name
                        ))
                    }
                    Ok(tool) => tools.push(Tool {
                        description: (tool.description).map(|d| credentials.hide(d)),
                        input_schema: credentials.hide_in_schema(tool.input_schema),
                        ..tool
                    }),
                    Err(error) => super::warn(&format!(
                        "leaving out a tool of MCP server {} that cielR cannot read: {}: {}",
                        self.name,
                        self.secrets.hide(&error.to_string()),
                        words(&self.secrets.hide(tool.get()), PROVIDER_WORDS_MAX_CHARS)
                    )),
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        Err(Failure::Refused(format!(
            "listed more than {MCP_LIST_MAX_PAGES} pages of tools"
        )))
    }

    /// Runs the tool `name` with `arguments`, a JSON object, sent byte for byte. When the caller
    /// drops the call, `sent` then says whether the server may have received it.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: &RawValue,
        read_only: bool,
        sent: &Cell<bool>,
    ) -> Result<CallResult, Error> {
        #[derive(Serialize)]
        struct Params<'a> {
            name: &'a str,
            arguments: &'a RawValue,
        }
        let params = Params { name, arguments };
        let session = if read_only {
            let ready = self.session.try_lock().ok().and_then(|current| *current);
            ready.filter(|_| self.read_only(name)).ok_or_else(|| {
                Error::Failed(format!(
                    "MCP server {} no longer confirms that {name} is read-only. The call did not run. Try it again.",
                    self.name
                ))
            })?
        } else {
            self.session().await?
        };
        let kind = Kind::Call(sent);
        let result: CallResult = self
            .request(session, kind, "tools/call", &params, self.timing.call)
            .await
            .map_err(|failure| self.error(kind, failure))?;
        let credentials = self.secrets.credentials();
        let content = result.content.into_iter().map(|content| match content {
            Content::Text(text) => Content::Text(credentials.hide(text)),
            Content::Other(raw) => Content::Other(credentials.hide_in(raw)),
            image => image,
        });
        Ok(CallResult {
            content: content.collect(),
            structured_content: (result.structured_content).map(|json| credentials.hide_in(json)),
            is_error: result.is_error,
        })
    }

    /// Sends one request and invalidates only the session that answered 404.
    async fn request<T: DeserializeOwned>(
        &self,
        session: u64,
        kind: Kind<'_>,
        method: &str,
        params: &impl Serialize,
        limit: Duration,
    ) -> Result<T, Failure> {
        let result = self.exchange(kind, method, params, limit).await;
        if matches!(result, Err(Failure::SessionEnded)) || kind == Kind::List {
            let mut current = self.session.lock().await;
            if *current != Some(session) {
                return Err(Failure::SessionEnded);
            }
            if matches!(result, Err(Failure::SessionEnded)) {
                *current = None;
                self.read_only.borrow_mut().clear();
                self.transport.session_ended();
            }
        }
        let result = result?.expect("a request has an answer");
        serde_json::from_str(result.get()).map_err(|error| {
            Failure::Unknown(format!("sent a {method} answer cielR cannot read: {error}"))
        })
    }

    /// The number of the ready session, after a handshake when there is none. A failed
    /// handshake is `Error::Failed`: the request that waited for it was never sent.
    async fn session(&self) -> Result<u64, Error> {
        let mut session = self.session.lock().await;
        if let Some(number) = *session
            && self.transport.keeps_session()
        {
            return Ok(number);
        }
        *session = None;
        self.read_only.borrow_mut().clear();
        self.handshake().await.map_err(|failure| {
            Error::Failed(format!(
                "{} (while starting a session)",
                self.describe(failure)
            ))
        })?;
        let number = self.sessions.get() + 1;
        self.sessions.set(number);
        *session = Some(number);
        Ok(number)
    }

    /// `initialize` without a session id, then `notifications/initialized` in the session the
    /// answer gave.
    async fn handshake(&self) -> Result<(), Failure> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Params {
            protocol_version: &'static str,
            capabilities: serde_json::Value,
            client_info: Info,
        }
        #[derive(Serialize)]
        struct Info {
            name: &'static str,
            version: &'static str,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Answer {
            protocol_version: String,
        }

        struct Unfinished<'a>(&'a Transport);
        impl Drop for Unfinished<'_> {
            fn drop(&mut self) {
                self.0.forget_session();
            }
        }
        let unfinished = Unfinished(&self.transport);
        let params = Params {
            protocol_version: PROTOCOL_VERSION,
            capabilities: self.transport.capabilities(),
            client_info: Info {
                name: identity::NAME,
                version: identity::VERSION,
            },
        };
        let limit = self.timing.request;
        let answer = self
            .exchange(Kind::Initialize, "initialize", &params, limit)
            .await?
            .expect("a request has an answer");
        let answer: Answer = serde_json::from_str(answer.get()).map_err(|error| {
            Failure::Refused(format!(
                "sent an initialize answer cielR cannot read: {error}"
            ))
        })?;
        let versions = self.transport.versions();
        let Some(version) = (versions.iter()).find(|known| **known == answer.protocol_version)
        else {
            return Err(Failure::Refused(format!(
                "chose protocol version {:?}, and cielR knows only {}",
                words(
                    &self.secrets.hide(&answer.protocol_version),
                    PROVIDER_WORDS_MAX_CHARS
                ),
                versions.join(" and ")
            )));
        };
        self.transport.set_protocol_version(version);
        let method = "notifications/initialized";
        self.exchange(Kind::Notification, method, &Empty {}, limit)
            .await?;
        std::mem::forget(unfinished);
        Ok(())
    }

    /// Sends one message with a fresh id, and once more while time is left when the server
    /// cannot have received it, or when a request that `Kind::can_resend` lost its answer.
    /// `None` for a notification.
    async fn exchange(
        &self,
        kind: Kind<'_>,
        method: &str,
        params: &impl Serialize,
        limit: Duration,
    ) -> Result<Option<Box<RawValue>>, Failure> {
        #[derive(Serialize)]
        struct Message<'a, P> {
            jsonrpc: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<u64>,
            method: &'a str,
            params: &'a P,
        }

        let encode = || {
            let id = (kind != Kind::Notification).then(|| {
                let id = self.next_id.get();
                self.next_id.set(id + 1);
                id
            });
            let message = Message {
                jsonrpc: "2.0",
                id,
                method,
                params,
            };
            let body = serde_json::to_vec(&message).expect("params always serialize");
            (id, Bytes::from(body))
        };
        let deadline = Instant::now() + limit;
        let (mut id, mut body) = encode();
        let mut resent = false;
        loop {
            if kind == Kind::Initialize {
                self.transport.forget_session();
            }
            let result = self.transport.send(&body, id, kind, deadline).await;
            if resent || Instant::now() >= deadline {
                return result;
            }
            match result {
                Err(Failure::NotSent(_)) => {}
                Err(Failure::Unknown(_)) if kind.can_resend() => (id, body) = encode(),
                other => return other,
            }
            resent = true;
        }
    }

    /// The error of a failed request. Only a `tools/call` can have an unknown outcome: the
    /// other requests change nothing on the server.
    fn error(&self, kind: Kind, failure: Failure) -> Error {
        match failure {
            Failure::Unknown(_) | Failure::Broke(_) | Failure::SessionEnded
                if matches!(kind, Kind::Call(_)) =>
            {
                Error::OutcomeUnknown(format!(
                    "{}. The request was sent, so its outcome is unknown",
                    self.describe(failure)
                ))
            }
            failure => Error::Failed(self.describe(failure)),
        }
    }

    fn describe(&self, failure: Failure) -> String {
        let name = &self.name;
        let message = match failure {
            Failure::NotSent(why) => format!("MCP server {name} could not be reached: {why}"),
            Failure::SessionEnded => format!("MCP server {name} answered that its session ended"),
            Failure::Refused(why) | Failure::Broke(why) => format!("MCP server {name} {why}"),
            Failure::Unknown(why) => format!("MCP server {name}: {why}"),
        };
        // Also what a JSON error quotes of an answer cielR cannot read.
        self.secrets.hide(&message)
    }
}

/// `{}`, for params with nothing in them.
#[derive(Serialize)]
struct Empty {}

/// Which message an exchange sends.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind<'a> {
    /// Sent without a session id, and its answer may set one. Never cancelled, as the spec
    /// says.
    Initialize,
    /// `tools/list`.
    List,
    /// `tools/call`, which may run a tool. Set to true by the time its send ends, if the server
    /// may have received it.
    Call(&'a Cell<bool>),
    /// Gets no JSON-RPC answer.
    Notification,
}

impl Kind<'_> {
    /// The request changes nothing on the server, so it can go again after its answer was
    /// lost.
    fn can_resend(self) -> bool {
        matches!(self, Self::Initialize | Self::List)
    }
}

/// Why one send failed, which decides whether it is sent again.
pub(super) enum Failure {
    /// The server cannot have received the request.
    NotSent(String),
    /// A 404 to a request with a session id: the session ended, before the request ran or
    /// while it did.
    SessionEnded,
    /// The server answered with an HTTP or JSON-RPC error, so it did not run the request.
    Refused(String),
    /// The server answered with an error of its own, before it ran the request or after.
    Broke(String),
    /// The request went out and no readable answer came back.
    Unknown(String),
}

/// How a `Client` reaches its server. A child's session is the child itself, so `Stdio` never
/// fails with `Failure::SessionEnded`.
enum Transport {
    Http(Http),
    Stdio(Stdio),
}

impl Transport {
    /// Sends one JSON-RPC message and, when it has an `id`, waits until `deadline` for the
    /// answer with that id.
    async fn send(
        &self,
        body: &Bytes,
        id: Option<u64>,
        kind: Kind<'_>,
        deadline: Instant,
    ) -> Result<Option<Box<RawValue>>, Failure> {
        match self {
            Self::Http(http) => http.send(body, id, kind, deadline).await,
            Self::Stdio(stdio) => stdio.send(body, id, kind, deadline).await,
        }
    }

    /// The protocol versions a server may choose.
    fn versions(&self) -> &'static [&'static str] {
        match self {
            Self::Http(_) => &PROTOCOL_VERSIONS,
            Self::Stdio(_) => &STDIO_VERSIONS,
        }
    }

    /// What cielR tells a server it can answer. A child may ask for its roots, the thread's folder.
    /// A server elsewhere has no use for that path.
    fn capabilities(&self) -> serde_json::Value {
        match self {
            Self::Http(_) => json!({}),
            Self::Stdio(_) => json!({"roots": {}}),
        }
    }

    /// Whether a session that was ready can still take a request: not once its child ended.
    fn keeps_session(&self) -> bool {
        match self {
            Self::Http(_) => true,
            Self::Stdio(stdio) => stdio.runs(),
        }
    }

    /// Before an `initialize`: drop what the last session set. A session that is still there
    /// had a handshake that failed or was dropped, so it is ended.
    fn forget_session(&self) {
        match self {
            Self::Http(http) => {
                http.end_session();
                http.protocol_version.take();
            }
            Self::Stdio(stdio) => drop(stdio.stop()),
        }
    }

    /// The server ended the session itself.
    fn session_ended(&self) {
        match self {
            Self::Http(http) => drop(http.session_id.take()),
            Self::Stdio(_) => {}
        }
    }

    /// After an `initialize`: the version the server chose, one of `PROTOCOL_VERSIONS`.
    fn set_protocol_version(&self, version: &'static str) {
        match self {
            Self::Http(http) => http.protocol_version.set(Some(version)),
            Self::Stdio(_) => {}
        }
    }
}

/// Streamable HTTP: one POST per message, answered with JSON or an event stream.
struct Http {
    http: http::Client,
    url: Url,
    /// The activation's headers, sent unchanged with every request.
    headers: Headers,
    /// `Mcp-Session-Id` from the `initialize` answer, sent with every later request.
    session_id: RefCell<Option<Vec<u8>>>,
    protocol_version: Cell<Option<&'static str>>,
    secrets: Rc<Secrets>,
    /// Permits to answer the server's own requests.
    answers: Arc<Semaphore>,
}

impl Drop for Http {
    fn drop(&mut self) {
        self.end_session();
    }
}

impl Http {
    /// Sends the `DELETE` that ends the session, in the background. Does nothing without a
    /// session, or outside a Tokio runtime.
    fn end_session(&self) -> Option<JoinHandle<()>> {
        let session = self.session_id.take()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let request = self.request("DELETE").header(SESSION_ID, &session);
        let request = self.in_version(request);
        let http = self.http.clone();
        Some(runtime.spawn(async move {
            let _ = timeout(MCP_REQUEST_TIMEOUT, http.send(request, b"")).await;
        }))
    }

    /// A request with the activation's headers.
    fn request(&self, method: &'static str) -> Request {
        Request::new(method, self.url.clone()).headers(&self.headers)
    }

    fn in_version(&self, request: Request) -> Request {
        match self.protocol_version.get() {
            Some(version) => request.header(PROTOCOL_VERSION_HEADER, version),
            None => request,
        }
    }

    /// Sends one message with `round_trip`. A request other than `initialize` that the server
    /// may have received is followed by `notifications/cancelled` when its outcome is unknown
    /// or its future is dropped first.
    async fn send(
        &self,
        body: &Bytes,
        id: Option<u64>,
        kind: Kind<'_>,
        deadline: Instant,
    ) -> Result<Option<Box<RawValue>>, Failure> {
        let asked = Arc::new(AtomicBool::new(false));
        let mut cancel = id.filter(|_| kind != Kind::Initialize).map(|id| Cancel {
            http: self,
            id,
            asked: asked.clone(),
            sent: match kind {
                Kind::Call(sent) => Some(sent),
                _ => None,
            },
            armed: true,
        });
        let result = self.round_trip(body, id, kind, deadline, &asked).await;
        if let Some(cancel) = &mut cancel {
            cancel.armed = matches!(result, Err(Failure::Unknown(_)));
        }
        result
    }

    /// A POST with the activation's headers and the protocol headers, and the session's
    /// unless it is an `initialize`.
    fn post(&self, kind: Kind) -> Request {
        let request = (self.request("POST"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if kind == Kind::Initialize {
            return request;
        }
        self.in_version(match self.session_id.borrow().as_deref() {
            Some(session) => request.header(SESSION_ID, session),
            None => request,
        })
    }

    /// Posts `message` without waiting for its answer, for messages whose answer changes
    /// nothing: `notifications/cancelled` and answers to the server's requests, which hold a
    /// `permit`. Does nothing outside a Tokio runtime, as when the runtime shuts down.
    fn post_in_background(
        &self,
        message: &serde_json::Value,
        permit: Option<OwnedSemaphorePermit>,
    ) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let body = serde_json::to_vec(message).expect("a JSON value serializes");
        let (request, http) = (self.post(Kind::Notification), self.http.clone());
        runtime.spawn(async move {
            let _ = timeout(MCP_REQUEST_TIMEOUT, http.send(request, &body)).await;
            drop(permit);
        });
    }

    /// One POST of `body`, and its answer when the message has an `id`. `asked` turns true
    /// once a connection is there, right before the request goes out on it, and false again when
    /// that connection had ended.
    async fn round_trip(
        &self,
        body: &Bytes,
        id: Option<u64>,
        kind: Kind<'_>,
        deadline: Instant,
        asked: &Arc<AtomicBool>,
    ) -> Result<Option<Box<RawValue>>, Failure> {
        let in_session = kind != Kind::Initialize && self.session_id.borrow().is_some();
        let request = self.post(kind);
        let exchange = async {
            let connected = self.http.connect(request).await?;
            asked.store(true, Ordering::Relaxed);
            connected.send(body).await
        };

        let sent = || asked.load(Ordering::Relaxed);
        let response = match timeout_at(deadline, exchange).await {
            Ok(Ok(response)) => response,
            Ok(Err(error @ http::Error::Unusable(..))) => {
                return Err(Failure::Refused(format!(
                    "could not take the request: {}",
                    error.cause()
                )));
            }
            Ok(Err(error @ (http::Error::Connect(..) | http::Error::Stale(..)))) => {
                asked.store(false, Ordering::Relaxed);
                return Err(Failure::NotSent(error.cause()));
            }
            Ok(Err(error)) => {
                return Err(Failure::Unknown(format!(
                    "the connection failed: {}",
                    error.cause()
                )));
            }
            Err(_) if !sent() => {
                return Err(Failure::NotSent("no connection in time".to_owned()));
            }
            Err(_) => return Err(Failure::Unknown("no answer in time".to_owned())),
        };

        let status = response.status();
        if status == 404 && in_session {
            return Err(Failure::SessionEnded);
        }
        if !response.is_success() {
            return Err(http_failure(response, id, deadline, &self.secrets).await);
        }
        if kind == Kind::Initialize {
            let session = response.headers().get(SESSION_ID).map(<[u8]>::to_vec);
            self.session_id.replace(session);
        }
        let Some(id) = id else {
            return Ok(None);
        };
        let stream = response
            .headers()
            .text("content-type")
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
        if stream {
            self.read_stream(response, id, deadline).await.map(Some)
        } else {
            (read_json(response, id, deadline, &self.secrets).await).map(Some)
        }
    }

    /// An event-stream answer: JSON-RPC messages, one per event, until the answer to `id`.
    /// The server's own requests before it are answered, and other messages (progress, logs)
    /// are skipped. The decoder holds at most one event of `SSE_EVENT_MAX_BYTES`, so the
    /// events before the answer do not count toward its size.
    async fn read_stream(
        &self,
        mut response: Answer,
        id: u64,
        deadline: Instant,
    ) -> Result<Box<RawValue>, Failure> {
        let mut decoder = SseDecoder::default();
        while let Some(chunk) = next_chunk(&mut response, deadline).await? {
            if decoder.push(chunk).is_err() {
                return Err(Failure::Unknown(format!(
                    "an event grew past {SSE_EVENT_MAX_BYTES} bytes"
                )));
            }
            while let Some(event) = decoder.next_event() {
                match incoming(&event) {
                    Incoming::Answer(to, answer) if to == id => {
                        response.finish(MCP_STREAM_END_WAIT);
                        return answer.map_err(|error| error.failure(&self.secrets));
                    }
                    Incoming::Request { id, method } => {
                        if let Ok(permit) = self.answers.clone().try_acquire_owned() {
                            self.post_in_background(&answer_to_server(id, &method), Some(permit));
                        }
                    }
                    Incoming::Answer(..) | Incoming::Other => {}
                }
            }
            // `timeout_at` never looks at its timer while other events come without a pause.
            if Instant::now() >= deadline {
                return Err(late());
            }
        }
        Err(Failure::Unknown(
            "the event stream ended before the answer".to_owned(),
        ))
    }
}

/// The answer to the server's own request, as Ciel's ACP bridge gives it. Only a child is told of
/// a capability, its roots, which `stdio` answers.
pub(super) fn answer_to_server(id: serde_json::Value, method: &str) -> serde_json::Value {
    if method == "ping" {
        return json!({"jsonrpc": "2.0", "id": id, "result": {}});
    }
    let error = json!({"code": -32601, "message": "Method not found"});
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

/// The notification that tells a server to stop working on request `id`.
pub(super) fn cancelled(id: u64) -> serde_json::Value {
    let params = json!({"requestId": id, "reason": "cielR stopped waiting"});
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params})
}

/// Sends `notifications/cancelled` for request `id` when dropped while `armed`, if the
/// connection for the request was there. `Http::send` disarms it when the request ended
/// with a known outcome.
struct Cancel<'a> {
    http: &'a Http,
    id: u64,
    asked: Arc<AtomicBool>,
    /// Of a `Kind::Call`.
    sent: Option<&'a Cell<bool>>,
    armed: bool,
}

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        let asked = self.asked.load(Ordering::Relaxed);
        if let (true, Some(sent)) = (asked, self.sent) {
            sent.set(true);
        }
        if self.armed && asked {
            self.http.post_in_background(&cancelled(self.id), None);
        }
    }
}

/// A JSON answer: one JSON-RPC message, the answer to `id`. Its buffer starts at the
/// `content-length` the server gave, up to `MCP_ANSWER_MAX_BYTES`.
async fn read_json(
    mut response: Answer,
    id: u64,
    deadline: Instant,
    secrets: &Secrets,
) -> Result<Box<RawValue>, Failure> {
    let length = response.content_length().unwrap_or(0);
    let mut body = Vec::with_capacity(length.min(MCP_ANSWER_MAX_BYTES as u64) as usize);
    while let Some(chunk) = next_chunk(&mut response, deadline).await? {
        if body.len() + chunk.len() > MCP_ANSWER_MAX_BYTES {
            return Err(Failure::Unknown(format!(
                "the answer grew past {MCP_ANSWER_MAX_BYTES} bytes"
            )));
        }
        body.extend_from_slice(chunk);
    }
    let text = std::str::from_utf8(&body)
        .map_err(|_| Failure::Unknown("the answer is not UTF-8".to_owned()))?;
    match incoming(text) {
        Incoming::Answer(to, answer) if to == id => answer.map_err(|error| error.failure(secrets)),
        _ => Err(Failure::Unknown(
            "the answer is not this request's".to_owned(),
        )),
    }
}

async fn next_chunk(response: &mut Answer, deadline: Instant) -> Result<Option<&[u8]>, Failure> {
    match timeout_at(deadline, response.chunk()).await {
        Ok(Ok(chunk)) => Ok(chunk),
        Ok(Err(error)) => Err(Failure::Unknown(format!(
            "the connection dropped during the answer: {}",
            error.cause()
        ))),
        Err(_) => Err(late()),
    }
}

fn late() -> Failure {
    Failure::Unknown("the answer did not end in time".to_owned())
}

/// One JSON-RPC message from the server, as `incoming` reads it.
pub(super) enum Incoming {
    /// The answer to the request with this id.
    Answer(u64, Result<Box<RawValue>, RpcError>),
    /// A request of the server's own, which needs an answer.
    Request {
        id: serde_json::Value,
        method: String,
    },
    /// Anything else: a notification, or not JSON-RPC.
    Other,
}

/// The error a server answered a request with.
#[derive(Deserialize)]
pub(super) struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    /// `Failure::Refused` or `Failure::Broke`, with the server's words.
    pub(super) fn failure(self, secrets: &Secrets) -> Failure {
        let why = format!(
            "answered with error {}: {}",
            self.code,
            words(&secrets.hide(&self.message), MCP_ERROR_MAX_CHARS)
        );
        match REFUSED_CODES.contains(&self.code) {
            true => Failure::Refused(why),
            false => Failure::Broke(why),
        }
    }
}

/// Reads one JSON-RPC message.
pub(super) fn incoming(message: &str) -> Incoming {
    #[derive(Deserialize)]
    struct Message {
        #[serde(default)]
        id: Option<serde_json::Value>,
        method: Option<String>,
        result: Option<Box<RawValue>>,
        error: Option<RpcError>,
    }

    let Ok(message) = serde_json::from_str::<Message>(message) else {
        return Incoming::Other;
    };
    let Some(id) = message.id else {
        return Incoming::Other;
    };
    if let Some(method) = message.method {
        return Incoming::Request { id, method };
    }
    let Some(id) = id.as_u64() else {
        return Incoming::Other;
    };
    match (message.result, message.error) {
        (_, Some(error)) => Incoming::Answer(id, Err(error)),
        (Some(result), None) => Incoming::Answer(id, Ok(result)),
        (None, None) => Incoming::Other,
    }
}

async fn http_failure(
    mut response: Answer,
    id: Option<u64>,
    deadline: Instant,
    secrets: &Secrets,
) -> Failure {
    let status = response.status();
    let mut body = Vec::new();
    while body.len() < ERROR_BODY_MAX_BYTES {
        match timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => body.extend_from_slice(chunk),
            _ => break,
        }
    }
    body.truncate(ERROR_BODY_MAX_BYTES);
    let text = String::from_utf8_lossy(&body);
    if (400..500).contains(&status)
        && let Incoming::Answer(to, Err(error)) = incoming(&text)
        && Some(to) == id
    {
        return error.failure(secrets);
    }
    let words = match text.trim() {
        "" => String::new(),
        text => format!(": {}", words(&secrets.hide(text), PROVIDER_WORDS_MAX_CHARS)),
    };
    let why = format!("answered HTTP {status} {}{words}", http::reason(status));
    if (500..600).contains(&status) {
        Failure::Broke(why)
    } else {
        Failure::Refused(why)
    }
}

/// A server's words, cut to `max` characters.
fn words(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}
