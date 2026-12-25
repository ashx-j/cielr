//! OpenAI Responses API over HTTP with SSE (routes `chatgpt`, `openai`), and the client of every
//! route. On route `anthropic` the client writes requests and reads streams with `anthropic`.
//!
//! How the engine uses it:
//!
//! 1. At a thread's start (and after a compaction) it encodes the front of every request once
//!    with `encode_prefix`: settings, tools in namespaces, and the system prompt as the first
//!    input item, with role `developer`. It keeps those bytes and reuses them on resume.
//! 2. It keeps the thread's history in the session log: the provider's finished items as raw JSON,
//!    and its own messages and tool results, whose images stay in files of their own.
//! 3. For each model request it calls `Client::send` with the prefix and the items. The body is
//!    written to the connection as it is built, log and images read in pieces. Stream
//!    events come back through a callback, and `send` returns the finished items and the usage.
//!
//! The request and stream rules are "Request and stream rules for every Responses route" in
//! `reference/native-routes.md`: retries before the first output event, deadlines per request,
//! usage limits never retried, and 1 token refresh after a 401.

use std::borrow::Cow;
use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body::Frame;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use super::anthropic::{self, Heard};
use super::sse::SseDecoder;
use super::{Api, Credentials, ErrorClass, ModelError, ReadStored, Stored, Usage};
use crate::identity;
use crate::image::{self, ImageFile};
use crate::limits::{
    ERROR_BODY_MAX_BYTES, MODEL_BACKOFF, MODEL_BETWEEN_EVENTS, MODEL_CONNECT, MODEL_FIRST_EVENT,
    MODEL_REFUSAL_PAUSE, MODEL_RETRIES, PROVIDER_WORDS_MAX_CHARS, RETRY_AFTER_MAX,
};
use crate::session::history::{LogFile, LogSlice};
use crate::session::sum::Sum;

/// The documented ChatGPT plan route, and the OpenAI key route.
pub const URL: &str = "https://api.openai.com/v1/responses";

pub use crate::endpoints::api_url as url;

/// Where a ChatGPT plan's usage is shown. Named in its usage-limit message, and the status
/// document's `externalUsage` link.
pub(crate) const USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// Error codes and types that mean the plan's limit, or a key's credit or spend limit, is
/// reached. Never retried.
const USAGE_LIMIT_CODES: [&str; 11] = [
    "usage_limit_reached",
    "usage_not_included",
    "insufficient_quota",
    PLAN_LIMIT_CODE,
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "api_key_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "billing_error",
    "enforced_spend_limit_reached",
];
const PLAN_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

/// The 403 code of an account the plan route does not serve. The engine asks Ash about it, and
/// `cielr status` reports the route `unavailable`.
pub(crate) const NOT_ELIGIBLE_CODE: &str = "subscription_sharing_user_not_eligible";

/// Error codes the plan route sends when it is briefly unavailable. Retried.
const UNAVAILABLE_CODES: [&str; 2] = [
    "subscription_sharing_usage_unavailable",
    "subscription_sharing_user_unavailable",
];

/// The codes and types of a failure inside the stream that is retried like a 5xx.
const SERVER_ERROR_CODES: [&str; 6] = [
    "server_error",
    "server_is_overloaded",
    "service_unavailable_error",
    "api_error",
    "overloaded_error",
    "timeout_error",
];

/// The codes and types of a failure inside the stream that is retried like a plain 429.
const RATE_LIMIT_CODES: [&str; 3] = ["rate_limit_exceeded", "slow_down", "rate_limit_error"];

/// Bytes of request body handed to the connection at a time. With the 8 bytes that frame a chunk they
/// fill 4 TLS records, which hyper and rustls send in 1 write today. That is no promise of theirs. With
/// more writes per piece, more refusals would come between 2 of them and lose their words.
const BODY_PIECE: usize = 4 * 16 * 1024 - 8;

/// How much is read at a time once the body needed a file read on the blocking pool, since each such
/// read costs a trip to another thread. The connection still gets a `BODY_PIECE` at a time.
const POOLED_PIECE: usize = 4 * BODY_PIECE;

/// A log read into less free space than this waits for the next piece.
const LOG_READ_MIN: usize = 4 * 1024;

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

/// A group of function tools, sent as one `namespace` tool. cielR uses `cielr` for its own
/// tools and `ciel` for Ciel's. The model's call names its namespace next to the tool's name.
#[derive(Serialize)]
#[serde(tag = "type", rename = "namespace")]
pub struct Namespace<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub tools: &'a [Function<'a>],
}

/// A function tool inside a `Namespace`. `parameters` is its JSON schema. Sent with
/// `strict: false`, as lunR does, so schemas need not follow strict mode.
pub struct Function<'a> {
    /// Matches `^[a-zA-Z0-9_-]+$`, at most 128 characters.
    pub name: &'a str,
    pub description: &'a str,
    pub parameters: &'a RawValue,
}

impl Serialize for Function<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut tool = serializer.serialize_struct("Function", 5)?;
        tool.serialize_field("type", "function")?;
        tool.serialize_field("name", self.name)?;
        tool.serialize_field("description", self.description)?;
        tool.serialize_field("parameters", self.parameters)?;
        tool.serialize_field("strict", &false)?;
        tool.end()
    }
}

/// What the front of a thread's requests is built from. See `encode_prefix`.
pub struct Prefix<'a> {
    pub model: &'a str,
    /// The thread's first thinking level, or `None` for a model without levels. A later change
    /// is a `configuration_update` item, so this stays as it was.
    pub effort: Option<&'a str>,
    /// The session id on models before GPT-5.6. `None` from 5.6 on, where routing is automatic.
    pub prompt_cache_key: Option<&'a str>,
    pub system_prompt: &'a str,
    /// In a fixed order. Empty sends no `tools`.
    pub tools: &'a [Namespace<'a>],
    /// Asks the provider not to store this request in its prompt cache (`Client::can_skip_cache`).
    pub uncached: bool,
}

#[derive(Serialize)]
struct Head<'a> {
    model: &'a str,
    store: bool,
    stream: bool,
    text: TextSettings,
    include: [&'static str; 1],
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<CacheOptions>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [Namespace<'a>],
}

/// With mode `explicit` and no breakpoint in the input, OpenAI writes nothing to its cache.
#[derive(Serialize)]
struct CacheOptions {
    mode: &'static str,
}

#[derive(Serialize)]
struct TextSettings {
    verbosity: &'static str,
}

#[derive(Serialize)]
struct Reasoning<'a> {
    effort: &'a str,
    summary: &'static str,
}

/// Encodes the front of every request of a thread: the request's settings and tools, then
/// `"input":[` and the system prompt as a `developer` message. The body of a request is these
/// bytes, then `,` and each item, then `]}`, so a new item changes no earlier byte.
///
/// The engine encodes it once per thread and after each compaction, and reuses the bytes for
/// every request, also after a resume. No `instructions` field is sent: newer models bill it
/// uncached on every request.
///
/// Route `anthropic` has a front of its own (`anthropic::encode_prefix`).
pub fn encode_prefix(api: Api, prefix: &Prefix<'_>) -> Vec<u8> {
    if api == Api::Anthropic {
        return anthropic::encode_prefix(prefix);
    }
    let head = Head {
        model: prefix.model,
        store: false,
        stream: true,
        text: TextSettings { verbosity: "low" },
        include: ["reasoning.encrypted_content"],
        tool_choice: "auto",
        parallel_tool_calls: true,
        reasoning: prefix.effort.map(|effort| Reasoning {
            effort,
            summary: "auto",
        }),
        prompt_cache_key: prefix.prompt_cache_key,
        prompt_cache_options: prefix.uncached.then_some(CacheOptions { mode: "explicit" }),
        tools: prefix.tools,
    };
    let mut out = to_json(&head);
    out.pop(); // the closing brace
    out.extend_from_slice(b",\"input\":[{\"role\":\"developer\",\"content\":");
    out.extend_from_slice(&to_json(prefix.system_prompt));
    out.push(b'}');
    out
}

/// Whether requests on `model` are routed by `prompt_cache_key`: on GPT models before 5.6. From
/// 5.6 on OpenAI routes by the prompt itself and takes `prompt_cache_options`. Any other name
/// counts as newer.
pub fn takes_cache_key(model: &str) -> bool {
    let Some(version) = model.strip_prefix("gpt-") else {
        return false;
    };
    let number = |text: &str| -> Option<u32> {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    let Some(major) = number(version) else {
        return false;
    };
    let rest = &version[major.to_string().len()..];
    let minor = rest.strip_prefix('.').and_then(number).unwrap_or(0);
    (major, minor) < (5, 6)
}

/// The item that changes the thinking level from where it is appended on. The engine appends
/// it where the change happened and keeps the prefix's level, so the cached front survives.
pub fn configuration_update(effort: &str) -> Box<RawValue> {
    #[derive(Serialize)]
    struct Update<'a> {
        r#type: &'static str,
        reasoning: Effort<'a>,
    }
    #[derive(Serialize)]
    struct Effort<'a> {
        effort: &'a str,
    }
    raw(&Update {
        r#type: "configuration_update",
        reasoning: Effort { effort },
    })
}

/// The item that offers tools found during a thread (after Ciel's `tool_search`), appended
/// where they were found. The prefix's `tools` never change during a thread.
pub fn additional_tools(tools: &[Namespace<'_>]) -> Box<RawValue> {
    #[derive(Serialize)]
    struct Additional<'a> {
        r#type: &'static str,
        role: &'static str,
        tools: &'a [Namespace<'a>],
    }
    raw(&Additional {
        r#type: "additional_tools",
        role: "developer",
        tools,
    })
}

/// One item of a thread's history after the system prompt, as a request sends it.
pub enum InputItem {
    /// Sent byte for byte: a finished item from `Finished::items` (reasoning items replay whole
    /// this way), or one made by `configuration_update` or `additional_tools`.
    Raw(Box<RawValue>),
    /// The same in the session log, read when the request is sent. Route `anthropic` sends an item
    /// by its `kind`, and reads one without a `kind` twice to find it.
    Logged {
        slice: LogSlice,
        kind: Option<anthropic::Kind>,
    },
    /// A user message, or a developer one such as the environment item.
    Message { role: Role, content: Vec<Content> },
    /// A tool's result. It carries the call's `call_id`, `namespace` and `name`.
    ToolOutput {
        call_id: Box<str>,
        namespace: Option<Box<str>>,
        name: Box<str>,
        output: Vec<Content>,
    },
}

/// The role of an `InputItem::Message`.
#[derive(Clone, Copy)]
pub enum Role {
    User,
    Developer,
}

/// A part of a message or tool result.
pub enum Content {
    Text(Box<str>),
    /// An image file next to the session log, read when the request is sent. `mime` is one of
    /// a fixed set (`image/png` and so on), written into the data URL as it is.
    Image {
        path: PathBuf,
        mime: &'static str,
    },
}

/// One model request: a thread's encoded prefix and the items after it, in order.
pub struct Request<'a> {
    pub prefix: &'a [u8],
    pub items: &'a [InputItem],
}

/// Serializes a value that cannot fail to serialize: no map in it has non-string keys.
pub(super) fn to_json<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("the value has only string keys")
}

pub(super) fn raw<T: Serialize>(value: &T) -> Box<RawValue> {
    let json = String::from_utf8(to_json(value)).expect("serde_json writes UTF-8");
    RawValue::from_string(json).expect("serde_json writes valid JSON")
}

/// Why writing a body stopped early.
pub(super) enum Stop {
    /// The connection stopped reading. `send` reports why.
    Closed,
    /// The session log or an image file could not be read. The request fails.
    Io(PathBuf, io::Error),
}

/// Held by the file read of a request that runs on the blocking pool, until the read ends. Nothing
/// can stop a read that an attempt left, so the next attempt waits for it instead of hanging 1 more
/// thread on the same disk.
#[derive(Default)]
struct Reading(Arc<Mutex<()>>);

impl Reading {
    /// Runs `work` on the file at `path` on the blocking pool.
    async fn pooled<T: Send + 'static>(
        &self,
        path: &Path,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> Result<T, Stop> {
        let done = self.run(work).await;
        done.map_err(|error| Stop::Io(path.to_owned(), error))
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let running = self.0.clone().lock_owned().await;
        let done = tokio::task::spawn_blocking(move || {
            let _running = running;
            work()
        });
        done.await
            .unwrap_or_else(|join| Err(io::Error::other(join)))
    }
}

/// A part of the session log that a request goes on with.
struct Wanted<'l> {
    log: &'l Arc<LogFile>,
    at: u64,
    need: usize,
    /// How many bytes the request takes from the log before anything else, `need` included.
    ahead: usize,
}

/// Reads `wanted` into the free part of `buffer`: at least what it needs, and what is ahead up to
/// the end of a `piece`. Returns how many bytes. What the page cache holds is read right here, and
/// the rest on the blocking pool, where `piece` grows.
///
/// `loaded` is where Linux last got to load what is ahead, all of it the first time. A request then
/// waits about once for a slow disk each time the log leaves the page cache, and not once per piece.
/// Later it loads twice as much as the request took since, so that a log which the page cache cannot
/// keep is not loaded over and over.
async fn read_log(
    wanted: Wanted<'_>,
    buffer: &mut Buffer,
    piece: &mut usize,
    loaded: &mut Option<u64>,
    reading: &Reading,
) -> Result<usize, Stop> {
    let Wanted {
        log,
        at,
        need,
        ahead,
    } = wanted;
    let most = |piece: usize, filled: usize| (piece - filled).min(ahead).max(need);
    let len = most(*piece, buffer.filled);
    let cached = log.read_cached(buffer.free(len), at);
    if cached >= need {
        return Ok(cached);
    }
    *piece = POOLED_PIECE;
    let len = most(*piece, buffer.filled);
    let first = loaded.is_none();
    let load = loaded.map_or(ahead, |last| {
        (2 * at.saturating_sub(last) as usize).clamp(len, ahead)
    });
    let (from, mut taken) = (log.clone(), std::mem::take(buffer));
    let read = reading.pooled(log.path(), move || {
        let missing = from.read_ahead(taken.free(len), at, load, first)?;
        Ok((taken, missing))
    });
    let missing;
    (*buffer, missing) = read.await?;
    if missing {
        *loaded = Some(at);
    }
    Ok(len)
}

/// Fails unless `sum`, of the bytes that came from the log, is the item's. A log that something else
/// changed must not go out.
fn check(slice: &LogSlice, sum: u64) -> Result<(), Stop> {
    let checked = slice.log.check(sum, slice.sum);
    checked.map_err(|error| Stop::Io(slice.log.path().to_owned(), error))
}

/// The part of the session log the `anthropic` route read last. Items mostly follow each other in
/// the log, so a read brings the next ones along.
pub(super) struct LogWindow<'r> {
    start: u64,
    /// How many bytes of `buffer` are the log's from `start` on.
    len: usize,
    buffer: Buffer,
    piece: usize,
    loaded: Option<u64>,
    /// Where the request's last item ends. Nothing past it is read ahead.
    end: u64,
    reading: &'r Reading,
}

impl<'r> LogWindow<'r> {
    fn over(items: &[InputItem], reading: &'r Reading) -> LogWindow<'r> {
        let ends = items.iter().filter_map(|item| match item {
            InputItem::Logged { slice, .. } => Some(slice.at + slice.len as u64),
            _ => None,
        });
        LogWindow {
            start: 0,
            len: 0,
            buffer: Buffer::default(),
            piece: BODY_PIECE,
            loaded: None,
            end: ends.max().unwrap_or(0),
            reading,
        }
    }

    /// The JSON of a stored item, `None` for one with `Content`.
    pub(super) async fn json<'w>(
        &'w mut self,
        item: &'w InputItem,
    ) -> Result<Option<&'w [u8]>, Stop> {
        let slice = match item {
            InputItem::Raw(raw) => return Ok(Some(raw.get().as_bytes())),
            InputItem::Logged { slice, .. } => slice,
            InputItem::Message { .. } | InputItem::ToolOutput { .. } => return Ok(None),
        };
        if slice.at < self.start || slice.at + slice.len as u64 > self.start + self.len as u64 {
            let wanted = Wanted {
                log: &slice.log,
                at: slice.at,
                need: slice.len,
                ahead: (self.end - slice.at) as usize,
            };
            let (buffer, piece) = (&mut self.buffer, &mut self.piece);
            let read = read_log(wanted, buffer, piece, &mut self.loaded, self.reading);
            self.len = read.await?;
            self.start = slice.at;
        }
        let from = (slice.at - self.start) as usize;
        let json = &self.buffer.bytes[from..from + slice.len];
        check(slice, Sum::of(json))?;
        Ok(Some(json))
    }
}

/// What still writes the body of a request.
type Upload<'r> = Pin<Box<dyn Future<Output = Result<(), Stop>> + 'r>>;

/// What `write_body` hands the HTTP body.
enum Piece {
    Data(Bytes),
    /// The body is whole. A channel that closes without it aborts the request, so a body cut
    /// short is never sent as if it were complete.
    End,
}

/// Bytes on their way out. Those past `filled` are free, and hold what an earlier piece left there,
/// so nothing clears them again.
#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    filled: usize,
}

impl Buffer {
    /// The next `len` free bytes.
    fn free(&mut self, len: usize) -> &mut [u8] {
        let end = self.filled + len;
        if self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
        &mut self.bytes[self.filled..end]
    }
}

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.free(bytes.len()).copy_from_slice(bytes);
        self.filled += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A buffer the connection has, to send `part` of it. It goes back to the writer once the connection
/// is done with it.
struct Sent {
    buffer: Buffer,
    part: Range<usize>,
    back: Option<oneshot::Sender<Buffer>>,
}

impl AsRef<[u8]> for Sent {
    fn as_ref(&self) -> &[u8] {
        &self.buffer.bytes[self.part.clone()]
    }
}

impl Drop for Sent {
    fn drop(&mut self) {
        if let Some(back) = self.back.take() {
            let _ = back.send(std::mem::take(&mut self.buffer));
        }
    }
}

/// Writes a request body into a channel the HTTP body reads from, in pieces of about `piece` bytes,
/// so the body is never whole in memory. All pieces go out in one buffer, one after the other.
pub(super) struct BodyWriter<'r> {
    tx: mpsc::Sender<Piece>,
    buffer: Buffer,
    /// Brings the buffer back while the connection has it.
    sent: Option<oneshot::Receiver<Buffer>>,
    piece: usize,
    /// Whether the connection got a piece.
    begun: bool,
    reading: &'r Reading,
}

impl<'r> BodyWriter<'r> {
    fn new(tx: mpsc::Sender<Piece>, reading: &'r Reading) -> BodyWriter<'r> {
        BodyWriter {
            tx,
            buffer: Buffer {
                bytes: Vec::with_capacity(BODY_PIECE),
                filled: 0,
            },
            sent: None,
            piece: BODY_PIECE,
            begun: false,
            reading,
        }
    }

    /// The buffer, which has less than `piece` bytes, once the connection is done with it.
    async fn buffer(&mut self) -> Result<&mut Buffer, Stop> {
        if let Some(sent) = &mut self.sent {
            self.buffer = sent.await.map_err(|_| Stop::Closed)?;
            self.buffer.filled = 0;
            self.sent = None;
        }
        Ok(&mut self.buffer)
    }

    pub(super) async fn write(&mut self, mut bytes: &[u8]) -> Result<(), Stop> {
        while !bytes.is_empty() {
            let piece = self.piece;
            let buffer = self.buffer().await?;
            let (now, later) = bytes.split_at(bytes.len().min(piece - buffer.filled));
            buffer.write_all(now).expect("memory takes it");
            bytes = later;
            self.flush_full().await?;
        }
        Ok(())
    }

    pub(super) async fn write_json<T: Serialize + ?Sized>(
        &mut self,
        value: &T,
    ) -> Result<(), Stop> {
        let buffer = self.buffer().await?;
        serde_json::to_writer(buffer, value).expect("the value has only string keys");
        if self.buffer.filled <= self.piece {
            return self.flush_full().await;
        }
        let mut later = self.buffer.bytes.split_off(self.piece);
        later.truncate(self.buffer.filled - self.piece);
        self.buffer.bytes.shrink_to_fit();
        self.buffer.filled = self.piece;
        self.flush().await?;
        self.write(&later).await
    }

    async fn flush_full(&mut self) -> Result<(), Stop> {
        match self.buffer.filled >= self.piece {
            true => self.flush().await,
            false => Ok(()),
        }
    }

    /// Hands the connection what `buffer` holds, a `BODY_PIECE` at a time. The next one follows only
    /// once the memory is back.
    /// hyper drops an answer it has read when it then fails to write a piece it still holds, as it
    /// does when a provider refuses the request and closes the connection.
    ///
    /// The runtime looks at the socket right before, except for the first piece: the provider
    /// cannot refuse what it has no part of, and the look would send the request's head on its own.
    async fn flush(&mut self) -> Result<(), Stop> {
        let filled = self.buffer.filled;
        for start in (0..filled).step_by(BODY_PIECE) {
            if let Some(sent) = self.sent.take() {
                self.buffer = sent.await.map_err(|_| Stop::Closed)?;
            }
            if std::mem::replace(&mut self.begun, true) {
                // Today tokio looks at the sockets in the first one. It then polls this before the
                // connection's task, which reads the answer in the second one. tokio does not promise
                // that order, and in another one more refusals would lose their words.
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
            }
            let (back, sent) = oneshot::channel();
            self.sent = Some(sent);
            let piece = Bytes::from_owner(Sent {
                buffer: std::mem::take(&mut self.buffer),
                part: start..filled.min(start + BODY_PIECE),
                back: Some(back),
            });
            let sent = self.tx.send(Piece::Data(piece)).await;
            sent.map_err(|_| Stop::Closed)?;
        }
        Ok(())
    }

    /// Sends what is left together with the end, so both go out in 1 write.
    async fn end(mut self) -> Result<(), Stop> {
        self.flush().await?;
        self.tx.send(Piece::End).await.map_err(|_| Stop::Closed)?;
        if let Some(sent) = self.sent.take() {
            let _ = sent.await;
        }
        Ok(())
    }

    async fn write_content(&mut self, content: &[Content]) -> Result<(), Stop> {
        self.write(b"[").await?;
        for (index, part) in content.iter().enumerate() {
            if index > 0 {
                self.write(b",").await?;
            }
            match part {
                Content::Text(text) => {
                    self.write(b"{\"type\":\"input_text\",\"text\":").await?;
                    self.write_json(&**text).await?;
                    self.write(b"}").await?;
                }
                Content::Image { path, mime } => {
                    self.write(
                        b"{\"type\":\"input_image\",\"detail\":\"auto\",\"image_url\":\"data:",
                    )
                    .await?;
                    self.write(mime.as_bytes()).await?;
                    self.write(b";base64,").await?;
                    self.write_image(path).await?;
                    self.write(b"\"}").await?;
                }
            }
        }
        self.write(b"]").await
    }

    /// Writes an image file as base64, read in pieces, so a large image never sits in memory whole.
    /// What the page cache lacks comes from the blocking pool, but no piece waits there for the
    /// connection to take it, so a slow upload holds no thread of the pool. The file is opened
    /// before what comes in front of the image goes out, so a missing image fails also when the
    /// connection takes nothing.
    pub(super) async fn write_image(&mut self, path: &Path) -> Result<(), Stop> {
        let mut open: Option<ImageFile> = None;
        let mut ended = false;
        while !ended {
            // Room for a whole number of base64's groups, which are 4 characters for 3 bytes.
            if self.piece - self.buffer().await?.filled < 4 {
                self.flush().await?;
                self.buffer().await?;
            }
            let room = (self.piece - self.buffer.filled) / 4 * 4;
            let mut len = 0;
            if let Some(image) = &mut open {
                len = image.read_cached(image::raw(self.buffer.free(room)));
                // Without a cached read the size may have to come from a server, as with NFS.
                let at_end = if len > 0 { image.at_end() } else { Ok(false) };
                ended = at_end.map_err(|error| Stop::Io(path.to_owned(), error))?;
                if !ended && len < room / 4 * 3 {
                    self.piece = POOLED_PIECE;
                }
            }
            if !ended && len < room / 4 * 3 {
                let (from, image) = (path.to_owned(), open.take());
                let mut taken = std::mem::take(&mut self.buffer);
                let read = self.reading.pooled(path, move || {
                    let mut image = image.map_or_else(|| ImageFile::open(&from), Ok)?;
                    let bytes = &mut image::raw(taken.free(room))[len..];
                    let read = image.fill(bytes)?;
                    let ended = read < bytes.len() || image.at_end()?;
                    Ok((image, taken, len + read, ended))
                });
                let image;
                (image, self.buffer, len, ended) = read.await?;
                open = Some(image);
            }
            self.buffer.filled += image::encode(self.buffer.free(room), len);
            self.flush_full().await?;
        }
        Ok(())
    }

    /// Writes `,` and an item for each of `slices`, which are in the order of the log. A read fills
    /// the rest of the buffer with the log as it is, and the items then move together over what the
    /// log has between them.
    async fn write_logged(&mut self, slices: &[&LogSlice]) -> Result<(), Stop> {
        let Some(end) = slices.last().map(|last| last.at + last.len as u64) else {
            return Ok(());
        };
        // The item to write next, how many of its bytes are written, and their sum.
        let (mut index, mut written, mut sum) = (0, 0, Sum::default());
        let mut loaded = None;
        while let Some(slice) = slices.get(index) {
            if written == 0 {
                self.write(b",").await?;
            }
            let at = slice.at + written as u64;
            let ahead = (end - at) as usize;
            if self.piece - self.buffer().await?.filled < LOG_READ_MIN.min(ahead) {
                self.flush().await?;
                self.buffer().await?;
            }
            let wanted = Wanted {
                log: &slice.log,
                at,
                need: 1,
                ahead,
            };
            let (buffer, piece) = (&mut self.buffer, &mut self.piece);
            let read = read_log(wanted, buffer, piece, &mut loaded, self.reading).await?;

            let Buffer { bytes, filled } = &mut self.buffer;
            let (start, end) = (*filled, *filled + read);
            while let Some(slice) = slices.get(index) {
                let place = slice.at + written as u64;
                if place >= at + read as u64 {
                    break;
                }
                let from = start + (place - at) as usize;
                let len = (slice.len - written).min(end - from);
                sum.add(&bytes[from..from + len]);
                if from > start {
                    // The log has more than this 1 byte between two items.
                    bytes[*filled] = b',';
                    *filled += 1;
                }
                bytes.copy_within(from..from + len, *filled);
                *filled += len;
                written += len;
                if written < slice.len {
                    break;
                }
                check(slice, std::mem::take(&mut sum).finish())?;
                (index, written) = (index + 1, 0);
            }
            self.flush_full().await?;
        }
        Ok(())
    }

    /// Writes `,` and an item for each of `items`.
    async fn write_items(&mut self, items: &[InputItem]) -> Result<(), Stop> {
        let mut logged = Vec::new();
        for item in items {
            if let InputItem::Logged { slice, .. } = item {
                logged.push(slice);
                continue;
            }
            self.write_logged(&logged).await?;
            logged.clear();
            self.write(b",").await?;
            self.write_item(item).await?;
        }
        self.write_logged(&logged).await
    }

    async fn write_item(&mut self, item: &InputItem) -> Result<(), Stop> {
        match item {
            InputItem::Logged { .. } => unreachable!("`write_items` writes them"),
            InputItem::Raw(raw) => self.write(raw.get().as_bytes()).await,
            InputItem::Message { role, content } => {
                self.write(match role {
                    Role::User => b"{\"role\":\"user\",\"content\":".as_slice(),
                    Role::Developer => b"{\"role\":\"developer\",\"content\":",
                })
                .await?;
                self.write_content(content).await?;
                self.write(b"}").await
            }
            InputItem::ToolOutput {
                call_id,
                namespace,
                name,
                output,
            } => {
                self.write(b"{\"type\":\"function_call_output\",\"call_id\":")
                    .await?;
                self.write_json(&**call_id).await?;
                if let Some(namespace) = namespace {
                    self.write(b",\"namespace\":").await?;
                    self.write_json(&**namespace).await?;
                }
                self.write(b",\"name\":").await?;
                self.write_json(&**name).await?;
                self.write(b",\"output\":").await?;
                // A text-only or empty result is a plain string, as lunR sends it.
                match output.as_slice() {
                    [] => self.write(b"\"\"").await?,
                    [Content::Text(text)] => self.write_json(&**text).await?,
                    parts => self.write_content(parts).await?,
                }
                self.write(b"}").await
            }
        }
    }
}

/// The first image of a request that cannot be read.
async fn unreadable_image(items: &[InputItem], reading: &Reading) -> Option<(PathBuf, io::Error)> {
    let contents = items.iter().flat_map(|item| match item {
        InputItem::Raw(_) | InputItem::Logged { .. } => &[],
        InputItem::Message { content, .. } => content.as_slice(),
        InputItem::ToolOutput { output, .. } => output,
    });
    let images = contents.filter_map(|content| match content {
        Content::Text(_) => None,
        Content::Image { path, .. } => Some(path.clone()),
    });
    let images: Vec<PathBuf> = images.collect();
    if images.is_empty() {
        return None;
    }
    let look = move || {
        Ok(images.into_iter().find_map(|path| {
            let read = std::fs::File::open(&path).and_then(|mut file| file.read(&mut [0]));
            Some((path, read.err()?))
        }))
    };
    reading.run(look).await.ok()?
}

/// Writes the body of `request` into `tx`: the prefix, `,` and each item (or on route `anthropic`
/// its messages), then `]}`, then `Piece::End`. Stops with `Stop::Closed` when the receiver is gone.
/// Boxed, because a review holds the futures of several sends inside each other.
fn write_body(
    tx: mpsc::Sender<Piece>,
    api: Api,
    request: &Request<'_>,
    reading: &Reading,
) -> Pin<Box<impl Future<Output = Result<(), Stop>>>> {
    Box::pin(async move {
        let mut writer = BodyWriter::new(tx, reading);
        writer.write(request.prefix).await?;
        if api == Api::Anthropic {
            let mut log = LogWindow::over(request.items, reading);
            anthropic::write_messages(&mut writer, &mut log, request.prefix, request.items).await?;
        } else {
            writer.write_items(request.items).await?;
        }
        writer.write(b"]}").await?;
        writer.end().await
    })
}

/// The HTTP body of a request: the pieces `write_body` sends. `polled` turns true when the
/// connection first asks for body bytes, which is how `send` knows it connected. `whole` turns true
/// when it takes the end.
struct ChannelBody {
    rx: mpsc::Receiver<Piece>,
    polled: Arc<AtomicBool>,
    whole: Arc<AtomicBool>,
}

impl http_body::Body for ChannelBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.polled.store(true, Ordering::Relaxed);
        self.rx.poll_recv(cx).map(|piece| match piece {
            Some(Piece::Data(bytes)) => Some(Ok(Frame::data(bytes))),
            Some(Piece::End) => {
                self.whole.store(true, Ordering::Relaxed);
                None
            }
            None => Some(Err(io::Error::other("the request body was cut short"))),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// What the engine hears while a response streams, borrowed from the stream: copy what you
/// keep. Only output events are reported, and `send` retries only before the first one, so no
/// event is reported twice. A function call seen here runs only if `send` returns it in
/// `Finished::items`: a stream that breaks off fails the request.
#[derive(Debug)]
pub enum StreamEvent<'a> {
    TextDelta(&'a str),
    RefusalDelta(&'a str),
    /// Reasoning summary or reasoning text. A summary part ends with `"\n\n"`, as in lunR.
    ReasoningDelta(&'a str),
    /// An output item began, such as a function call whose arguments are still streaming.
    ItemAdded(&'a RawValue),
    /// An output item finished. The same bytes are in `Finished::items`.
    ItemDone(&'a RawValue),
}

/// A response that streamed to its end.
#[derive(Debug)]
pub struct Finished {
    /// The output items, each the provider's JSON byte for byte. The engine logs them and
    /// sends them back as `InputItem::Raw`. Read one with `view`.
    pub items: Vec<Box<RawValue>>,
    pub usage: Usage,
    pub status: Status,
}

/// How a response ended.
#[derive(Debug, PartialEq)]
pub enum Status {
    Completed,
    /// It stopped early. `reason` is the provider's `incomplete_details.reason`, such as
    /// `max_output_tokens`, when it gave one.
    Incomplete {
        reason: Option<String>,
    },
    /// The model, or a filter over it, refused to go on.
    Refused,
    /// The provider paused a long answer. The next request, with these items sent back, has the
    /// rest of it.
    Paused,
    /// The model wrote no call that fits its strict tool. Nothing of the answer counts.
    Mismatched,
}

/// What the engine reads from a finished item, borrowed from its JSON.
#[derive(Debug, PartialEq)]
pub enum ItemView<'a> {
    /// Assistant text, its parts joined. A refusal's text counts as text, and sets `refused`.
    Message { text: String, refused: bool },
    /// A tool call. Dispatch on `namespace` and `name`, and answer with the same `call_id`.
    FunctionCall {
        call_id: Cow<'a, str>,
        namespace: Option<Cow<'a, str>>,
        name: Cow<'a, str>,
        /// A JSON string, as the model wrote it.
        arguments: Cow<'a, str>,
    },
    /// The model's thinking. `summary` is empty when the provider gave none to read.
    Reasoning { summary: String },
    /// Any other item, such as `web_search_call`. Kept and replayed, never acted on.
    Other,
}

/// Reads the parts of a finished item the engine acts on, whichever route's API it came from.
pub fn view(item: &RawValue) -> Result<ItemView<'_>, ModelError> {
    #[derive(Deserialize)]
    struct Fields<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
        #[serde(default, borrow)]
        call_id: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        namespace: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        name: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        arguments: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        content: Option<&'a RawValue>,
        #[serde(default, borrow)]
        summary: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Part<'a> {
        #[serde(default, borrow)]
        text: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        refusal: Option<Cow<'a, str>>,
    }
    fn parts(list: Option<&RawValue>) -> serde_json::Result<Vec<Part<'_>>> {
        list.map_or(Ok(Vec::new()), |list| serde_json::from_str(list.get()))
    }
    let malformed = |error: serde_json::Error| {
        internal(sentence(
            "A finished item is malformed",
            [error.to_string()],
            None,
        ))
    };
    let fields: Fields<'_> = serde_json::from_str(item.get()).map_err(malformed)?;
    Ok(match &*fields.kind {
        "message" => {
            let content = parts(fields.content).map_err(malformed)?;
            ItemView::Message {
                refused: content.iter().any(|part| part.refusal.is_some()),
                text: content
                    .iter()
                    .filter_map(|part| part.text.as_deref().or(part.refusal.as_deref()))
                    .collect(),
            }
        }
        "function_call" => ItemView::FunctionCall {
            call_id: fields.call_id.unwrap_or_default(),
            namespace: fields.namespace,
            name: fields.name.unwrap_or_default(),
            arguments: fields.arguments.unwrap_or_default(),
        },
        "reasoning" => {
            let summary = parts(fields.summary).map_err(malformed)?;
            let texts: Vec<&str> = (summary.iter())
                .filter_map(|part| part.text.as_deref())
                .collect();
            ItemView::Reasoning {
                summary: texts.join("\n"),
            }
        }
        "text" | "thinking" | "redacted_thinking" | "tool_use" => {
            return anthropic::view(item).map_err(malformed);
        }
        _ => ItemView::Other,
    })
}

#[derive(Deserialize)]
struct WireEvent<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    delta: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    item: Option<&'a RawValue>,
    #[serde(default, borrow)]
    response: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct WireResponse<'a> {
    #[serde(default, borrow)]
    status: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default, borrow)]
    incomplete_details: Option<WireIncomplete<'a>>,
}

#[derive(Deserialize)]
struct WireIncomplete<'a> {
    #[serde(default, borrow)]
    reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    input_tokens_details: Option<CachedTokens>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    output_tokens_details: Option<ReasoningTokens>,
}

#[derive(Deserialize)]
struct CachedTokens {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ReasoningTokens {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

impl From<WireUsage> for Usage {
    fn from(wire: WireUsage) -> Self {
        let input = wire.input_tokens.unwrap_or(0);
        let cached = wire
            .input_tokens_details
            .and_then(|details| details.cached_tokens)
            .unwrap_or(0);
        Usage {
            uncached_input: input.saturating_sub(cached),
            cached_input: cached,
            output: wire.output_tokens.unwrap_or(0),
            reasoning: wire
                .output_tokens_details
                .and_then(|details| details.reasoning_tokens)
                .unwrap_or(0),
        }
    }
}

/// The state of one attempt's stream.
#[derive(Default)]
struct Stream {
    /// The connection took the whole request, as `ChannelBody::whole` says.
    whole: Arc<AtomicBool>,
    items: Vec<Box<RawValue>>,
    /// An output event arrived, so the attempt can no longer be retried.
    output: bool,
    /// When the last event arrived. Once set, the deadline is the one between events. Comment
    /// lines, which carry no event, do not move it.
    last_event: Option<Instant>,
    request_id: Option<String>,
    /// The answer so far on route `anthropic`, whose events are of another kind.
    message: Option<anthropic::Message>,
}

impl Stream {
    /// Handles one event's data. Returns the finished response at a terminal event.
    fn handle(
        &mut self,
        data: &str,
        on_event: &mut impl FnMut(StreamEvent<'_>),
        remedy: &str,
    ) -> Result<Option<Finished>, Failure> {
        if let Some(message) = &mut self.message {
            let heard = message.handle(data, &mut self.items, on_event);
            return match heard.map_err(|error| self.malformed_event(&error))? {
                Heard::Nothing => Ok(None),
                Heard::Output => {
                    self.output = true;
                    Ok(None)
                }
                Heard::Finished(finished) => Ok(Some(finished)),
                Heard::Failed => Err(self.provider_failure(data, remedy)),
            };
        }
        let event: WireEvent<'_> =
            serde_json::from_str(data).map_err(|error| self.malformed_event(&error))?;
        let delta = event.delta.as_deref().unwrap_or("");
        match &*event.kind {
            "response.output_text.delta" => self.emit(on_event, StreamEvent::TextDelta(delta)),
            "response.refusal.delta" => self.emit(on_event, StreamEvent::RefusalDelta(delta)),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.emit(on_event, StreamEvent::ReasoningDelta(delta));
            }
            "response.reasoning_summary_part.done" => {
                self.emit(on_event, StreamEvent::ReasoningDelta("\n\n"));
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                self.output = true;
            }
            "response.output_item.added" => {
                if let Some(item) = event.item {
                    self.emit(on_event, StreamEvent::ItemAdded(item));
                }
            }
            "response.output_item.done" => {
                let item = event
                    .item
                    .ok_or_else(|| self.fatal("An output item ended without the item", None))?;
                self.output = true;
                self.items.push(item.to_owned());
                on_event(StreamEvent::ItemDone(
                    self.items.last().expect("just pushed"),
                ));
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                let raw = event.response.map_or("{}", RawValue::get);
                let response: WireResponse<'_> = serde_json::from_str(raw).map_err(|error| {
                    self.fatal(
                        "The provider sent a malformed response",
                        Some(error.to_string()),
                    )
                })?;
                let status = response.status.as_deref().unwrap_or("completed");
                if status == "failed" {
                    return Err(self.provider_failure(raw, remedy));
                }
                return Ok(Some(Finished {
                    items: std::mem::take(&mut self.items),
                    usage: response.usage.map(Usage::from).unwrap_or_default(),
                    status: if status == "incomplete" || event.kind == "response.incomplete" {
                        Status::Incomplete {
                            reason: response
                                .incomplete_details
                                .and_then(|details| details.reason)
                                .map(Cow::into_owned),
                        }
                    } else {
                        Status::Completed
                    },
                }));
            }
            "response.failed" => {
                return Err(
                    self.provider_failure(event.response.map_or("{}", RawValue::get), remedy)
                );
            }
            "error" => return Err(self.provider_failure(data, remedy)),
            _ => {}
        }
        Ok(None)
    }

    fn emit(&mut self, on_event: &mut impl FnMut(StreamEvent<'_>), event: StreamEvent<'_>) {
        self.output = true;
        on_event(event);
    }

    /// A failure the provider reported inside the stream. Retried only before any output.
    fn provider_failure(&self, json: &str, remedy: &str) -> Failure {
        let body = serde_json::from_str(json).unwrap_or(Value::Null);
        let mut failure = classify(None, &body, None, self.request_id.as_deref(), remedy);
        if self.output {
            failure.next = Next::Stop;
        } else if matches!(failure.next, Next::Retry(_)) {
            failure.next = Next::Resend;
        }
        failure
    }

    /// The connection broke off or went silent after the provider had the request. Retried only
    /// before any output.
    fn broken(&self, lead: &str, detail: Option<String>) -> Failure {
        Failure {
            error: ModelError::new(
                ErrorClass::Internal,
                true,
                sentence(lead, detail, self.request_id.as_deref()),
            ),
            next: if self.output {
                Next::Stop
            } else {
                Next::Resend
            },
        }
    }

    fn malformed_event(&self, error: &serde_json::Error) -> Failure {
        let lead = "The provider sent a malformed event";
        self.fatal(lead, Some(error.to_string()))
    }

    fn fatal(&self, lead: &str, detail: Option<String>) -> Failure {
        Failure {
            error: internal(sentence(lead, detail, self.request_id.as_deref())),
            next: Next::Stop,
        }
    }

    /// A request whose image file or part of the session log cannot be read. It never gets whole, also
    /// when an answer started, and a retry would fail the same way.
    fn unreadable(&self, path: &Path, error: &io::Error) -> Failure {
        let lead = format!("Could not read {}", path.display());
        self.fatal(&lead, Some(error.to_string()))
    }
}

// ---------------------------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------------------------

/// What `send` does after a failed attempt.
enum Next {
    /// Retry after the backoff, or after the wait the provider asked for.
    Retry(Option<Duration>),
    /// Retry after the backoff, though the provider may have worked on this attempt. At most
    /// `Api::resends` times.
    Resend,
    /// Refresh the token and retry, once per request. A second time it is `Stop`.
    Refresh,
    Stop,
}

pub(super) struct Failure {
    pub(super) error: ModelError,
    next: Next,
}

fn internal(message: String) -> ModelError {
    ModelError::new(ErrorClass::Internal, false, message)
}

/// A `ModelError` message, one sentence as the contract asks: `lead`, then the details and the
/// request id in parentheses, then a period. A provider's own words go in as a quoted detail, so
/// their periods and line breaks do not end the sentence.
fn sentence(
    lead: &str,
    details: impl IntoIterator<Item = String>,
    request_id: Option<&str>,
) -> String {
    let details: Vec<String> = details
        .into_iter()
        .chain(request_id.map(|id| format!("request id {id}")))
        .collect();
    if details.is_empty() {
        format!("{lead}.")
    } else {
        format!("{lead} ({}).", details.join(", "))
    }
}

/// Classifies a failure the provider reported: an HTTP error answer (`status` set) or a
/// `response.failed` or `error` event. `body` is the answer's JSON, or the failed response, or
/// `Null` when the answer was not JSON. `model::catalog` classifies the model list's answers
/// with it too.
pub(super) fn classify(
    status: Option<u16>,
    body: &Value,
    retry_after: Option<Duration>,
    request_id: Option<&str>,
    remedy: &str,
) -> Failure {
    let error = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    let field = |key: &str| error.get(key).and_then(Value::as_str);
    let details = error.get("details");
    let detail_code = details.and_then(|details| details.get("error_code"));
    let code = field("code").or_else(|| detail_code.and_then(Value::as_str));
    let kind = field("type");
    let said = field("message")
        .or_else(|| body.get("detail").and_then(Value::as_str))
        .filter(|said| !said.trim().is_empty());
    let named = |list: &[&str]| {
        code.is_some_and(|c| list.contains(&c)) || kind.is_some_and(|k| list.contains(&k))
    };
    let resets_at = find_key(body, "resets_at", 4);

    let spent = said.is_some_and(anthropic::is_spend_limit);
    let (class, next, lead) = if named(&USAGE_LIMIT_CODES) || resets_at.is_some() || spent {
        let lead = if code == Some(PLAN_LIMIT_CODE) || kind == Some(PLAN_LIMIT_CODE) {
            format!("The ChatGPT plan's usage limit is reached, see {USAGE_URL}")
        } else {
            "The usage limit is reached".to_owned()
        };
        (ErrorClass::UsageLimit, Next::Stop, lead)
    } else if code == Some("context_length_exceeded")
        || kind == Some("request_too_large")
        || said.is_some_and(anthropic::is_overflow)
    {
        let lead = "The request does not fit the model's context window".to_owned();
        (ErrorClass::ContextOverflow, Next::Stop, lead)
    } else if status == Some(401) {
        let lead = format!("The provider refused the sign-in, so {remedy}");
        (ErrorClass::Auth, Next::Refresh, lead)
    } else if code.is_some_and(|c| c == NOT_ELIGIBLE_CODE || c.starts_with("chatpass_v2_")) {
        let lead = format!("The provider refused access, so {remedy}");
        (ErrorClass::Auth, Next::Stop, lead)
    } else if status == Some(403) {
        // Signing in again does not help here, such as a region the provider does not serve.
        let lead = "The provider refused access".to_owned();
        (ErrorClass::Internal, Next::Stop, lead)
    } else if named(&UNAVAILABLE_CODES) {
        let lead = "The provider is unavailable".to_owned();
        (ErrorClass::Overloaded, Next::Retry(retry_after), lead)
    } else if status == Some(429) || named(&RATE_LIMIT_CODES) {
        let lead = "The provider's rate limit was hit".to_owned();
        (ErrorClass::RateLimit, Next::Retry(retry_after), lead)
    } else if matches!(status, Some(500 | 502 | 503 | 504 | 529)) || named(&SERVER_ERROR_CODES) {
        let lead = "The provider failed".to_owned();
        (ErrorClass::Overloaded, Next::Retry(retry_after), lead)
    } else {
        let lead = "The provider refused the request".to_owned();
        (ErrorClass::Internal, Next::Stop, lead)
    };
    let details = status
        .map(|status| format!("HTTP {status}"))
        .into_iter()
        .chain(said.map(|said| {
            let said = without_keys(said);
            format!("{:?}", cut(&said, PROVIDER_WORDS_MAX_CHARS))
        }));
    Failure {
        error: ModelError {
            class,
            message: sentence(&lead, details, request_id),
            retryable: matches!(next, Next::Retry(_)),
            reset_at: resets_at.and_then(reset_time),
            code: code.map(str::to_owned),
            param: field("param").map(str::to_owned),
            before_stream: false,
        },
        next,
    }
}

/// `text` with each word that holds an API key replaced. A provider's message about a wrong key
/// repeats parts of it.
fn without_keys(text: &str) -> Cow<'_, str> {
    // "task-based" and "risk-free" are no keys.
    let holds_key = |word: &str| {
        (word.match_indices("sk-"))
            .any(|(at, _)| !word[..at].ends_with(|c: char| c.is_ascii_alphanumeric()))
    };
    if !holds_key(text) {
        return text.into();
    }
    text.split_inclusive(char::is_whitespace)
        .map(|word| match holds_key(word) {
            true => Cow::Owned(word.replace(word.trim_end(), "[key]")),
            false => Cow::Borrowed(word),
        })
        .collect::<String>()
        .into()
}

/// `text` cut to its first `max` characters, with `…` at the cut.
fn cut(text: &str, max: usize) -> Cow<'_, str> {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]).into(),
        None => text.into(),
    }
}

/// The value of `key` anywhere in `value`, at most `depth` objects down. A `null` counts as
/// missing.
fn find_key<'a>(value: &'a Value, key: &str, depth: u8) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key).filter(|v| !v.is_null()).or_else(|| {
            (depth > 0)
                .then(|| map.values().find_map(|v| find_key(v, key, depth - 1)))
                .flatten()
        }),
        _ => None,
    }
}

/// `resets_at` as ISO 8601: Unix seconds are converted, a text that is not a number is kept.
fn reset_time(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .map(iso_8601),
        Value::String(text) => Some(text.parse().map_or_else(|_| text.clone(), iso_8601)),
        _ => None,
    }
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant's `civil_from_days`).
pub(crate) fn iso_8601(unix: i64) -> String {
    let (days, secs) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Marks an error as coming before any request reached the provider: `reached` says whether an
/// earlier attempt of the same request got a stream, so the provider already had the prompt.
fn before_stream(mut error: ModelError, reached: bool) -> ModelError {
    error.before_stream = !reached;
    error
}

/// The id the provider gave a request, for its support.
pub(super) fn request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let id = headers
        .get("x-request-id")
        .or_else(|| headers.get("request-id"))?;
    id.to_str().ok().map(str::to_owned)
}

/// The wait an answer asks for in `retry-after-ms` or `retry-after` (seconds), at most
/// `RETRY_AFTER_MAX`. The cap applies to the number before it becomes a `Duration`, which a
/// huge number would overflow.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let number = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    let secs = number("retry-after-ms")
        .map(|ms| ms / 1000.0)
        .or_else(|| number("retry-after"))?;
    Some(Duration::from_secs_f64(
        secs.min(RETRY_AFTER_MAX.as_secs_f64()),
    ))
}

// ---------------------------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------------------------

/// The process's one HTTP client, for every model request and the model list. It is made as
/// the process starts and kept. It has no idle timer (`pool_idle_timeout(None)`), so an idle
/// process never wakes, and the next request reuses the open connection. HTTP/1.1 only. Every
/// request carries `User-Agent: cielr/<version>`.
pub fn http_client() -> reqwest::Result<reqwest::Client> {
    // No route answers with a redirect. A followed one would take another host's words as the
    // model's, and reqwest drops only `authorization` on the way, not a header like `x-api-key`.
    let builder = http_builder().redirect(reqwest::redirect::Policy::none());
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    let builder = match crate::roots::client_config() {
        Some(tls) => builder.tls_backend_preconfigured(tls),
        None => builder,
    };
    builder.build()
}

/// What `http_client` and MCP's clients (`mcp::client::HttpClients`) have in common.
pub fn http_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .pool_idle_timeout(None)
        .user_agent(format!("{}/{}", identity::NAME, identity::VERSION))
}

/// Deadlines and retry pacing of a `Client`. Each deadline belongs to one attempt; the client
/// itself has no timer.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// From the moment an attempt has the first piece of its body until the connection asks for it.
    pub connect: Duration,
    /// From the start of an attempt until its first event. It covers the answer's head, and
    /// reading the body of an error answer.
    pub first_event: Duration,
    /// From one event until the next. Comment lines (keep-alives) do not count as events.
    pub between_events: Duration,
    /// The first retry waits this long, each later one twice the one before, plus up to this
    /// long at random.
    pub backoff: Duration,
    pub max_retries: u32,
}

impl Default for Timing {
    /// The values of `reference/native-routes.md`, kept in `limits.rs`.
    fn default() -> Self {
        Self {
            connect: MODEL_CONNECT,
            first_event: MODEL_FIRST_EVENT,
            between_events: MODEL_BETWEEN_EVENTS,
            backoff: MODEL_BACKOFF,
            max_retries: MODEL_RETRIES,
        }
    }
}

impl Timing {
    fn delay(&self, retry: u32, asked: Option<Duration>) -> Duration {
        if let Some(asked) = asked {
            return asked;
        }
        let jitter = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let jitter = self.backoff.mul_f64((jitter % 1024) as f64 / 1024.0);
        self.backoff * 2u32.saturating_pow(retry) + jitter
    }
}

/// Sends model requests. The engine makes one per thread, from the process's one
/// `http_client()`, the route's URL and the `Credentials` of the thread's sign-in registration.
pub struct Client<C> {
    http: reqwest::Client,
    url: String,
    credentials: C,
    /// Held during a token refresh, so 401s that arrive together cause 1 refresh.
    refreshing: Mutex<()>,
    timing: Timing,
    /// Sent with each request, so the provider routes a thread's requests to the machine that
    /// holds its cached prompt. Without it 1 of 17 requests found its thread's history cached.
    session: Option<String>,
    api: Api,
}

/// What an attempt of a request goes out on.
#[derive(Clone, Copy)]
struct Way<'a> {
    http: &'a reqwest::Client,
    /// `Client::session`.
    session: Option<&'a str>,
    /// Another request may use the connection after this one.
    kept: bool,
    /// Set when the provider's rate limit was hit or it asked for a wait before the next attempt.
    limited: Option<&'a Cell<bool>>,
}

/// What 1 attempt of a request has besides its way.
#[derive(Clone, Copy)]
struct With<'a> {
    token: &'a str,
    /// The deadline of its first event.
    first_event: Instant,
    reading: &'a Reading,
}

/// How `Client::attempt` got no answer from `send`.
enum NoAnswer {
    /// The session log or an image file could not be read.
    Body(PathBuf, io::Error),
    Http(reqwest::Error),
    Deadline(&'static str),
}

/// Why an answer that started ends early.
enum BrokeOff {
    /// The session log or an image file could not be read, though the request still went out.
    Body(PathBuf, io::Error),
    Http(reqwest::Error),
}

impl<C: Credentials> Client<C> {
    pub fn new(
        http: reqwest::Client,
        url: impl Into<String>,
        credentials: C,
        timing: Timing,
    ) -> Self {
        Self {
            http,
            url: url.into(),
            credentials,
            refreshing: Mutex::new(()),
            timing,
            session: None,
            api: Api::ChatGpt,
        }
    }

    /// Sends requests as the route of `api` takes them. Without it they are the plan route's.
    pub fn on(mut self, api: Api) -> Self {
        self.api = api;
        self
    }

    /// `encode_prefix` for this client's route.
    pub fn encode_prefix(&self, prefix: &Prefix<'_>) -> Vec<u8> {
        encode_prefix(self.api, prefix)
    }

    /// Whether a request no later one starts with can stay out of the prompt cache, where a key
    /// pays for each write. The plan route refuses the field.
    pub fn can_skip_cache(&self, model: &str) -> bool {
        match self.api {
            Api::ChatGpt => false,
            Api::OpenAi => !takes_cache_key(model),
            Api::Anthropic => true,
        }
    }

    pub fn for_session(mut self, id: &str) -> Self {
        self.session = Some(id.to_owned());
        self
    }

    /// Sends one model request and streams its answer. `on_event` hears each output event as
    /// it arrives. Returns the finished items and the usage, or the contract's error class.
    ///
    /// Before the first output event, a refused, reset or silent connection, a 429 without a
    /// usage limit, a 5xx, and a `server_error` or `rate_limit_exceeded` inside the stream are
    /// retried, up to `Timing::max_retries` times, `Api::resends` of them after the provider had
    /// the whole request. A 401 refreshes the token once and retries, where a token renews.
    /// Dropping the future stops the request, also during a wait.
    pub async fn send(
        &self,
        request: &Request<'_>,
        on_event: impl FnMut(StreamEvent<'_>),
    ) -> Result<Finished, ModelError> {
        self.send_signed(None, request, on_event).await
    }

    /// Like `send`, with the sign-in that `Credentials::stored` read, unless that is too old.
    pub async fn send_signed(
        &self,
        stored: Option<Stored>,
        request: &Request<'_>,
        on_event: impl FnMut(StreamEvent<'_>),
    ) -> Result<Finished, ModelError> {
        self.send_on(self.way(), stored, request, on_event).await
    }

    /// What `read` gives, which a request needs before it goes out. It gets as long as all tries of a
    /// request have for their answers, and then fails like the last of them.
    pub async fn in_time<T>(&self, read: impl Future<Output = T>) -> Result<T, ModelError> {
        let tries = self.timing.max_retries + 1;
        let read = timeout(self.timing.first_event * tries, read).await;
        read.map_err(|_| {
            let late = Stream::default().broken("The provider did not answer in time", None);
            before_stream(late.error, false)
        })
    }

    /// `Credentials::stored`.
    pub fn stored_sign_in(&self) -> Option<ReadStored> {
        self.credentials.stored()
    }

    /// Like `send`. Sets `limited` when the provider's rate limit was hit or it asked for a wait,
    /// so the caller does not send another request meanwhile.
    pub async fn send_limited(
        &self,
        request: &Request<'_>,
        limited: &Cell<bool>,
        on_event: impl FnMut(StreamEvent<'_>),
    ) -> Result<Finished, ModelError> {
        let way = Way {
            limited: Some(limited),
            ..self.way()
        };
        self.send_on(way, None, request, on_event).await
    }

    fn way(&self) -> Way<'_> {
        Way {
            http: &self.http,
            session: self.session.as_deref(),
            kept: true,
            limited: None,
        }
    }

    /// Like `send`, on a connection of its own and without the thread's session, for a second try
    /// next to one that hangs: another connection, and most likely another machine of the
    /// provider.
    pub async fn send_apart(
        &self,
        request: &Request<'_>,
        on_event: impl FnMut(StreamEvent<'_>),
    ) -> Result<Finished, ModelError> {
        let http = http_client().map_err(|error| internal(error.to_string()))?;
        let way = Way {
            http: &http,
            session: None,
            kept: false,
            limited: None,
        };
        self.send_on(way, None, request, on_event).await
    }

    async fn send_on(
        &self,
        way: Way<'_>,
        stored: Option<Stored>,
        request: &Request<'_>,
        mut on_event: impl FnMut(StreamEvent<'_>),
    ) -> Result<Finished, ModelError> {
        let token = match stored.filter(Stored::is_fresh) {
            Some(stored) => self.credentials.token_of(stored).await,
            None => self.credentials.token().await,
        };
        let mut token = token.map_err(|error| before_stream(error, false))?;
        let (mut retries, mut resends, mut reached) = (0, 0, false);
        let mut renewable = self.credentials.renews();
        let reading = Reading::default();
        loop {
            let first_event = Instant::now() + self.timing.first_event;
            let with = With {
                token: &token,
                first_event,
                reading: &reading,
            };
            let attempt = self.attempt(way, request, with, &mut on_event);
            let mut failure = match attempt.await {
                Ok(finished) => return Ok(finished),
                Err(failure) => failure,
            };
            reached |= !failure.error.before_stream;
            failure.error.before_stream = !reached;
            match failure.next {
                Next::Refresh if renewable => {
                    renewable = false;
                    token = self
                        .refresh(&token)
                        .await
                        .map_err(|error| before_stream(error, reached))?;
                }
                Next::Retry(asked) if retries < self.timing.max_retries => {
                    let asks = asked.is_some() || failure.error.class == ErrorClass::RateLimit;
                    if let Some(limited) = way.limited.filter(|_| asks) {
                        limited.set(true);
                    }
                    sleep(self.timing.delay(retries, asked)).await;
                    retries += 1;
                }
                Next::Resend
                    if retries < self.timing.max_retries && resends < self.api.resends() =>
                {
                    sleep(self.timing.delay(retries, None)).await;
                    retries += 1;
                    resends += 1;
                }
                _ => return Err(failure.error),
            }
        }
    }

    /// A new token after `failed` got a 401. One refresh runs at a time in the process, and a
    /// request that waited for it uses the token it made.
    async fn refresh(&self, failed: &str) -> Result<String, ModelError> {
        let _one_at_a_time = self.refreshing.lock().await;
        let current = self.credentials.token().await?;
        if current != failed {
            return Ok(current);
        }
        self.credentials.refresh(failed).await
    }

    /// Sends the request once. When that fails before the whole request went out, an image that was
    /// not reached yet may be the true reason, so it looks for one that cannot be read. A final
    /// refusal counts more, so that is only when the request would go out again.
    async fn attempt(
        &self,
        way: Way<'_>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
    ) -> Result<Finished, Failure> {
        let mut stream = Stream {
            message: (self.api == Api::Anthropic).then(anthropic::Message::default),
            ..Stream::default()
        };
        let answer = self.exchange(way, request, with, on_event, &mut stream);
        let mut failure = match answer.await {
            Ok(finished) => return Ok(finished),
            Err(failure) => failure,
        };
        let again = match failure.next {
            Next::Retry(_) | Next::Resend => true,
            Next::Refresh => self.credentials.renews(),
            Next::Stop => false,
        };
        if again
            && !stream.whole.load(Ordering::Relaxed)
            && let look = timeout_at(
                with.first_event,
                unreadable_image(request.items, with.reading),
            )
            && let Ok(Some((path, error))) = look.await
        {
            let before_stream = failure.error.before_stream;
            failure = stream.unreadable(&path, &error);
            failure.error.before_stream = before_stream;
        }
        Err(failure)
    }

    async fn exchange(
        &self,
        way: Way<'_>,
        request: &Request<'_>,
        with: With<'_>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
        stream: &mut Stream,
    ) -> Result<Finished, Failure> {
        let (mut response, mut upload) =
            self.open(way, request, with, stream)
                .await
                .map_err(|mut failure| {
                    failure.error.before_stream = true;
                    failure
                })?;

        let mut decoder = SseDecoder::default();
        loop {
            let deadline = stream
                .last_event
                .map_or(with.first_event, |at| at + self.timing.between_events);
            let chunk = next_chunk(&mut response, &mut upload);
            let chunk = match timeout_at(deadline, chunk).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => {
                    let lead = "The stream ended before the response finished";
                    return Err(stream.broken(lead, None));
                }
                Ok(Err(BrokeOff::Body(path, error))) => {
                    return Err(stream.unreadable(&path, &error));
                }
                Ok(Err(BrokeOff::Http(error))) => {
                    return Err(stream.broken("The stream broke off", Some(error.to_string())));
                }
                Err(_) if stream.last_event.is_some() => {
                    return Err(stream.broken("The provider went silent mid-stream", None));
                }
                Err(_) => return Err(stream.broken("The provider sent no event in time", None)),
            };
            if decoder.push(&chunk).is_err() {
                let lead = "The provider sent an event past the size limit";
                return Err(stream.fatal(lead, None));
            }
            let mut got_event = false;
            while let Some(data) = decoder.next_event() {
                got_event = true;
                let remedy = self.credentials.remedy();
                if let Some(finished) = stream.handle(&data, on_event, remedy)? {
                    if way.kept {
                        drain(response, self.timing.between_events);
                    }
                    return Ok(finished);
                }
            }
            if got_event {
                stream.last_event = Some(Instant::now());
            }
        }
    }

    /// Sends the request and waits for a successful answer's head, which starts the stream.
    /// Every failure here comes before the stream started. Also returns what still writes the
    /// request, for `next_chunk`, when the answer came before its end.
    async fn open<'r>(
        &self,
        way: Way<'_>,
        request: &'r Request<'_>,
        with: With<'r>,
        stream: &mut Stream,
    ) -> Result<(reqwest::Response, Option<Upload<'r>>), Failure> {
        let With {
            token,
            first_event,
            reading,
        } = with;
        // This attempt's connect and answer deadlines live only until the answer arrives, so no
        // timer of theirs fires while the stream runs.
        let mut upload: Option<Upload<'r>> = None;
        let polled = Arc::new(AtomicBool::new(false));
        let answer = async {
            // Room for the end next to the last piece, so that both go out in 1 write.
            let (tx, rx) = mpsc::channel(2);
            let mut writing = write_body(tx, self.api, request, reading);
            // The head would go out on its own while the first piece still waits for the disk.
            let begun = poll_fn(|cx| match writing.as_mut().poll(cx) {
                Poll::Pending if rx.is_empty() => Poll::Pending,
                Poll::Pending => Poll::Ready(Ok(())),
                stopped => stopped,
            });
            match timeout_at(first_event, begun).await {
                Ok(Err(Stop::Io(path, error))) => return Err(NoAnswer::Body(path, error)),
                Ok(_) => upload = Some(writing),
                Err(_) => return Err(NoAnswer::Deadline("answer")),
            }
            let body = ChannelBody {
                rx,
                polled: polled.clone(),
                whole: stream.whole.clone(),
            };
            let mut post = (self.api)
                .sign(way.http.post(&self.url), token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "text/event-stream");
            if self.api == Api::Anthropic {
                post = post.header("anthropic-beta", anthropic::BETAS);
            } else if let Some(session) = way.session {
                post = post.header("session-id", session);
            }
            let mut send = pin!(post.body(reqwest::Body::wrap(body)).send());
            let mut connect = pin!(sleep(self.timing.connect));
            let mut first = pin!(sleep_until(first_event));
            // The answer comes first: a further piece could fail and take the answer with it.
            poll_fn(|cx| {
                let answer = send.as_mut().poll(cx).map_err(NoAnswer::Http);
                if let Poll::Ready(Ok(_)) = answer {
                    return answer;
                }
                if let Some(rest) = &mut upload {
                    match rest.as_mut().poll(cx) {
                        Poll::Ready(Err(Stop::Io(path, error))) => {
                            return Poll::Ready(Err(NoAnswer::Body(path, error)));
                        }
                        Poll::Ready(_) => upload = None,
                        Poll::Pending => {}
                    }
                }
                if answer.is_ready() {
                    return answer;
                }
                if !polled.load(Ordering::Relaxed) && connect.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(NoAnswer::Deadline("connect")));
                }
                if first.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(NoAnswer::Deadline("answer")));
                }
                Poll::Pending
            })
            .await
        }
        .await;

        // Without the whole request the provider did no work, so sending it again costs nothing.
        let whole = stream.whole.load(Ordering::Relaxed);
        let unanswered = |lead: &str, detail| {
            let mut failure = Stream::default().broken(lead, detail);
            if !whole {
                failure.next = Next::Retry(None);
            }
            failure
        };
        let mut response = match answer {
            Ok(response) => response,
            Err(NoAnswer::Body(path, error)) => return Err(stream.unreadable(&path, &error)),
            // A bad URL or header: a retry would fail the same way.
            Err(NoAnswer::Http(error)) if error.is_builder() => {
                let lead = "The request to the provider could not be built";
                return Err(stream.fatal(lead, Some(error.to_string())));
            }
            Err(NoAnswer::Http(error)) => {
                let lead = "The connection to the provider failed";
                return Err(unanswered(lead, Some(error.to_string())));
            }
            Err(NoAnswer::Deadline(what)) => {
                let lead = format!("The provider did not {what} in time");
                return Err(unanswered(&lead, None));
            }
        };
        stream.request_id = request_id(response.headers());

        let status = response.status();
        if !status.is_success() {
            let asked = retry_after(response.headers());
            let final_answer = (response.headers().get("x-should-retry"))
                .is_some_and(|value| value.as_bytes() == b"false");
            let mut body = Vec::new();
            let read = async {
                while body.len() < ERROR_BODY_MAX_BYTES {
                    // A write to a connection the provider closed would lose the words not read yet.
                    let chunk = match timeout(MODEL_REFUSAL_PAUSE, response.chunk()).await {
                        Ok(chunk) => chunk.map_err(BrokeOff::Http),
                        Err(_) => next_chunk(&mut response, &mut upload).await,
                    };
                    match chunk {
                        Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                        _ => break,
                    }
                }
            };
            // A body that stops coming is classified with what arrived.
            let _ = timeout_at(first_event, read).await;
            // A body that is not JSON, such as a proxy's HTML page, gives no words.
            let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let mut failure = classify(
                Some(status.as_u16()),
                &json,
                asked,
                stream.request_id.as_deref(),
                self.credentials.remedy(),
            );
            if final_answer && matches!(failure.next, Next::Retry(_)) {
                failure.next = Next::Stop;
            }
            return Err(failure);
        }
        Ok((response, upload))
    }
}

/// The next bytes of an answer. `upload` goes on meanwhile: a provider can answer before it has read
/// the whole request, and to stop there would close the connection before the answer is here.
async fn next_chunk(
    response: &mut reqwest::Response,
    upload: &mut Option<Upload<'_>>,
) -> Result<Option<Bytes>, BrokeOff> {
    let mut chunk = pin!(response.chunk());
    poll_fn(|cx| {
        let next = chunk.as_mut().poll(cx).map_err(BrokeOff::Http);
        if next.is_pending()
            && let Some(rest) = upload
            && let Poll::Ready(ended) = rest.as_mut().poll(cx)
        {
            *upload = None;
            if let Err(Stop::Io(path, error)) = ended {
                return Poll::Ready(Err(BrokeOff::Body(path, error)));
            }
        }
        next
    })
    .await
}

/// Reads what is left of a finished stream, so its connection goes back to the pool. It is
/// usually only the body's end, already received; otherwise a task reads it, up to `limit`.
fn drain(mut response: reqwest::Response, limit: Duration) {
    let done = {
        let mut next = pin!(response.chunk());
        let waker = std::task::Waker::noop();
        matches!(
            next.as_mut().poll(&mut Context::from_waker(waker)),
            Poll::Ready(Ok(None) | Err(_))
        )
    };
    if !done {
        tokio::spawn(timeout(limit, async move {
            while let Ok(Some(_)) = response.chunk().await {}
        }));
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::model::testkit::{FakeCredentials, FakeServer, Part, Reply, join2, run, sse_body};
    use crate::session::record::Record;
    use crate::session::tests::history_of;

    const LIMIT: Duration = Duration::from_secs(10);

    const CREATED: &str =
        r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#;
    const MESSAGE_ADDED: &str = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","status":"in_progress","content":[]}}"#;
    const MESSAGE_DONE: &str = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Hello","annotations":[]}]}}"#;
    const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":2},"total_tokens":105}}}"#;

    fn delta(text: &str) -> String {
        format!(
            r#"{{"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"{text}"}}"#
        )
    }

    /// A whole text answer, "Hello".
    fn hello() -> Reply {
        Reply::sse(&[
            CREATED,
            MESSAGE_ADDED,
            &delta("Hel"),
            &delta("lo"),
            MESSAGE_DONE,
            COMPLETED,
        ])
    }

    fn fast() -> Timing {
        Timing {
            connect: Duration::from_secs(2),
            first_event: Duration::from_secs(2),
            between_events: Duration::from_secs(2),
            backoff: Duration::from_millis(20),
            max_retries: 3,
        }
    }

    fn client(url: String, timing: Timing) -> Client<FakeCredentials> {
        let http = http_client().expect("the client builds");
        Client::new(http, url, FakeCredentials::new("old"), timing)
    }

    fn params() -> &'static RawValue {
        serde_json::from_str(r#"{"type":"object","properties":{"path":{"type":"string"}}}"#)
            .expect("the schema is JSON")
    }

    fn prefix() -> Vec<u8> {
        let tools = [Function {
            name: "read",
            description: "Read a file.",
            parameters: params(),
        }];
        encode_prefix(
            Api::ChatGpt,
            &Prefix {
                model: "gpt-6.2",
                effort: Some("medium"),
                prompt_cache_key: None,
                system_prompt: "You are cielR.",
                tools: &[Namespace {
                    name: "cielr",
                    description: "cielR's tools.",
                    tools: &tools,
                }],
                uncached: false,
            },
        )
    }

    fn user(text: &str) -> InputItem {
        InputItem::Message {
            role: Role::User,
            content: vec![Content::Text(text.into())],
        }
    }

    /// Sends `items` after the test prefix and collects the text deltas.
    async fn send_text(
        client: &Client<FakeCredentials>,
        items: &[InputItem],
    ) -> (Result<Finished, ModelError>, String) {
        let prefix = prefix();
        let mut text = String::new();
        let result = client
            .send(
                &Request {
                    prefix: &prefix,
                    items,
                },
                |event| {
                    if let StreamEvent::TextDelta(delta) = event {
                        text.push_str(delta);
                    }
                },
            )
            .await;
        (result, text)
    }

    /// The body `write_body` writes for `request`, collected from its channel.
    async fn collect_body(request: &Request<'_>) -> Vec<u8> {
        let (tx, mut rx) = mpsc::channel(1);
        let collect = async {
            let mut body = Vec::new();
            while let Some(Piece::Data(piece)) = rx.recv().await {
                body.extend_from_slice(&piece);
            }
            body
        };
        let (written, body) = join2(
            write_body(tx, Api::ChatGpt, request, &Reading::default()),
            collect,
        )
        .await;
        assert!(written.is_ok(), "the body was written");
        body
    }

    fn missing_image() -> InputItem {
        let name = format!("cielr-gone-{}.png", std::process::id());
        InputItem::Message {
            role: Role::User,
            content: vec![Content::Image {
                path: std::env::temp_dir().join(name),
                mime: "image/png",
            }],
        }
    }

    #[test]
    fn a_long_text_goes_over_in_pieces() {
        run(LIMIT, async {
            let text = "a \"line\"\n".repeat(50_000);
            let (tx, mut rx) = mpsc::channel(1);
            let write = async {
                let reading = Reading::default();
                let mut writer = BodyWriter::new(tx, &reading);
                writer.write(b"[").await?;
                writer.write_json(&*text).await?;
                writer.write(b"]").await?;
                writer.end().await
            };
            let read = async {
                let mut body = Vec::new();
                while let Some(Piece::Data(piece)) = rx.recv().await {
                    assert!(piece.len() <= BODY_PIECE, "{} bytes", piece.len());
                    body.extend_from_slice(&piece);
                }
                body
            };
            let (written, body) = join2(write, read).await;
            assert!(written.is_ok(), "the body was written");
            assert_eq!(
                serde_json::from_slice::<[String; 1]>(&body).unwrap(),
                [text]
            );
        });
    }

    #[test]
    fn an_image_that_waits_for_the_connection_holds_no_blocking_thread() {
        let path =
            std::env::temp_dir().join(format!("cielr-image-waiting-{}.png", std::process::id()));
        std::fs::write(&path, vec![1; 4 * POOLED_PIECE]).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let ran = runtime.block_on(async {
            let mime = "image/png";
            let content = vec![Content::Image {
                path: path.clone(),
                mime,
            }];
            let items = [InputItem::Message {
                role: Role::User,
                content,
            }];
            let request = Request {
                prefix: b"{",
                items: &items,
            };
            // The connection takes what is in front of the image, and nothing of it until the other
            // work ran.
            let (tx, mut rx) = mpsc::channel(1);
            let other = async {
                drop(rx.recv().await);
                while rx.len() < rx.max_capacity() {
                    tokio::task::yield_now().await;
                }
                let work = tokio::task::spawn_blocking(|| ());
                let ran = timeout(Duration::from_secs(2), work).await;
                while rx.recv().await.is_some() {}
                ran
            };
            join2(
                write_body(tx, Api::ChatGpt, &request, &Reading::default()),
                other,
            )
            .await
            .1
        });
        std::fs::remove_file(&path).unwrap();
        assert!(ran.is_ok(), "the image held the only blocking thread");
    }

    #[test]
    fn a_missing_image_fails_though_the_connection_takes_nothing() {
        run(LIMIT, async {
            let items = [missing_image()];
            let request = Request {
                prefix: b"{",
                items: &items,
            };
            let (tx, _rx) = mpsc::channel(1);
            let written = write_body(tx, Api::ChatGpt, &request, &Reading::default()).await;
            assert!(matches!(written, Err(Stop::Io(..))));
        });
    }

    /// The writer never gets to this image, because the connection takes no part of the text.
    #[test]
    fn a_missing_image_behind_a_long_text_is_the_reason_of_a_stalled_connection() {
        run(LIMIT, async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            // The TLS handshake gets no answer.
            let url = format!("https://{}/", listener.local_addr().unwrap());
            let timing = Timing {
                connect: Duration::from_millis(200),
                ..fast()
            };
            let items = [user(&"a".repeat(80_000)), missing_image()];
            for api in [Api::ChatGpt, Api::Anthropic] {
                let client = client(url.clone(), timing).on(api);
                let error = send_text(&client, &items).await.0.expect_err("it fails");
                assert!(
                    error.message.starts_with("Could not read"),
                    "{}",
                    error.message
                );
                assert!(!error.retryable && error.before_stream);
                listener.accept().await.unwrap();
                let again = timeout(Duration::from_millis(100), listener.accept()).await;
                assert!(again.is_err(), "it was sent again");
            }
        });
    }

    /// A file on a mount that hangs, for which a named pipe without a writer stands in.
    #[cfg(unix)]
    #[test]
    fn a_look_at_an_image_that_hangs_ends_at_the_deadline() {
        use std::os::unix::fs::OpenOptionsExt;

        let path = std::env::temp_dir().join(format!("cielr-hangs-{}.png", std::process::id()));
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        run(LIMIT, async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("https://{}/", listener.local_addr().unwrap());
            let timing = Timing {
                connect: Duration::from_millis(100),
                first_event: Duration::from_millis(500),
                max_retries: 0,
                ..fast()
            };
            let image = InputItem::Message {
                role: Role::User,
                content: vec![Content::Image {
                    path: path.clone(),
                    mime: "image/png",
                }],
            };
            let items = [user(&"a".repeat(80_000)), image];
            let started = Instant::now();
            let (sent, _) = send_text(&client(url, timing), &items).await;
            let elapsed = started.elapsed();
            // Lets the thread go that still opens the pipe. The runtime would wait for it.
            let mut writer = std::fs::OpenOptions::new();
            let writer = writer
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path);
            assert!(writer.is_ok(), "the image was looked at");
            let error = sent.expect_err("the connection stalls");
            assert!(
                error.message.contains("did not connect"),
                "{}",
                error.message
            );
            assert!(within(elapsed, 500, 1500), "{elapsed:?}");
        });
        std::fs::remove_file(&path).unwrap();
    }

    /// Whatever arrived until a piece was made is read before the connection writes the piece. The
    /// first one goes out at once, together with the request's head.
    #[cfg(unix)]
    #[test]
    fn the_runtime_looks_at_its_sockets_between_making_a_piece_and_writing_it() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;

        run(LIMIT, async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let mut signal = std::net::TcpStream::connect(address).unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let seen = Arc::new(AtomicUsize::new(0));
            let counted = seen.clone();
            tokio::spawn(async move {
                while let Ok(1..) = socket.read(&mut [0]).await {
                    counted.fetch_add(1, Ordering::Relaxed);
                }
            });
            let (tx, mut rx) = mpsc::channel(1);
            let reading = Reading::default();
            let mut writer = BodyWriter::new(tx, &reading);
            let first = poll_fn(|cx| {
                let first = pin!(async {
                    assert!(writer.write(b"a piece").await.is_ok());
                    assert!(writer.flush().await.is_ok());
                });
                Poll::Ready(first.poll(cx).is_ready())
            });
            assert!(first.await, "the first piece waits for nothing");
            let write = async {
                for _ in 0..20 {
                    // The connection wrote the piece before.
                    assert!(writer.buffer().await.is_ok());
                    signal.write_all(b"1").unwrap();
                    assert!(writer.write(b"a piece").await.is_ok());
                    assert!(writer.flush().await.is_ok());
                }
            };
            // The connection is a task of its own, which the piece wakes.
            let take = tokio::spawn(async move {
                let mut pieces = 0;
                rx.recv().await;
                while rx.recv().await.is_some() {
                    pieces += 1;
                    assert_eq!(seen.load(Ordering::Relaxed), pieces);
                }
                pieces
            });
            write.await;
            drop(writer);
            assert_eq!(take.await.unwrap(), 20);
        });
    }

    /// A provider may refuse a large request, or start its answer, before it has read the end, and
    /// the words after the answer's head may come later, also right before the connection closes or
    /// only after the whole request.
    #[test]
    fn an_answer_before_the_end_of_the_request_is_read_whole() {
        let refusal = r#"{"error":{"type":"usage_limit_reached","message":"limit"}}"#;
        let stream =
            String::from_utf8(sse_body(&[CREATED, MESSAGE_ADDED, MESSAGE_DONE, COMPLETED]));
        let answers = [("429 No", refusal.to_owned()), ("200 OK", stream.unwrap())];
        run(LIMIT, async {
            for (status, body) in &answers {
                for (size, gap, then) in [
                    (300_000, 1, "read"),
                    (300_000, 40, "read"),
                    (4_000_000, 1, "read"),
                    (4_000_000, 40, "read"),
                    (4_000_000, 40, "close"),
                    (4_000_000, 0, "read first"),
                ] {
                    // Nobody can send the rest of a request to a closed connection. Windows then also
                    // drops what it received and cielR has not read.
                    if then == "close" && (cfg!(windows) || *status == "200 OK") {
                        continue;
                    }
                    let case = format!("{status}, {size} bytes, {gap} ms, {then}");
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let url = format!("http://{}/", listener.local_addr().unwrap());
                    let requests = Cell::new(0);
                    let serve = async {
                        loop {
                            let (mut socket, _) = listener.accept().await.unwrap();
                            requests.set(requests.get() + 1);
                            let _ = socket.read(&mut [0; 5000]).await;
                            let head = format!(
                                "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            sleep(Duration::from_millis(gap)).await;
                            let mut rest = [0; 5000];
                            let mut last = Vec::new();
                            while then == "read first" && !last.ends_with(b"0\r\n\r\n") {
                                let read = socket.read(&mut rest).await.unwrap();
                                assert_ne!(read, 0, "{case}: the request ends");
                                last.drain(..last.len().saturating_sub(5));
                                last.extend_from_slice(&rest[..read]);
                            }
                            let _ = socket.write_all(body.as_bytes()).await;
                            while then != "close" && matches!(socket.read(&mut rest).await, Ok(1..))
                            {
                            }
                        }
                    };
                    let client = client(url, fast());
                    let items: Vec<InputItem> = (0..size / 10_000)
                        .map(|_| user(&"a".repeat(10_000)))
                        .collect();
                    let sent = tokio::select! {
                        (sent, _) = send_text(&client, &items) => sent,
                        () = serve => unreachable!("the server goes on"),
                    };
                    match sent {
                        Ok(_) => assert_eq!(*status, "200 OK", "{case}"),
                        Err(error) => {
                            assert_eq!(*status, "429 No", "{case}: {}", error.message);
                            assert_eq!(error.class, ErrorClass::UsageLimit, "{case}");
                        }
                    }
                    assert_eq!(requests.get(), 1, "{case}");
                }
            }
        });
    }

    #[test]
    fn a_text_answer() {
        run(LIMIT, async {
            let server = FakeServer::start(vec![hello()]).await;
            let client = client(server.url(), fast());
            let (result, text) = send_text(&client, &[user("hi")]).await;
            let finished = result.expect("the answer finished");
            assert_eq!(text, "Hello");
            assert_eq!(finished.status, Status::Completed);
            assert_eq!(
                finished.usage,
                Usage {
                    uncached_input: 60,
                    cached_input: 40,
                    output: 5,
                    reasoning: 2
                }
            );
            let [item] = &finished.items[..] else {
                panic!("1 item")
            };
            assert!(MESSAGE_DONE.contains(item.get()));
            assert_eq!(
                view(item),
                Ok(ItemView::Message {
                    text: "Hello".into(),
                    refused: false,
                })
            );

            let seen = server.seen();
            assert_eq!(seen[0].path, "/v1/responses");
            assert_eq!(seen[0].header("authorization"), Some("Bearer old"));
            let agent = format!("cielr/{}", identity::VERSION);
            assert_eq!(seen[0].header("user-agent"), Some(agent.as_str()));
            let body: Value = serde_json::from_slice(&seen[0].body).expect("the body is JSON");
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            assert!(body.get("instructions").is_none());
            assert_eq!(
                body["input"][0],
                serde_json::json!({"role": "developer", "content": "You are cielR."})
            );
            assert_eq!(body["input"][1]["role"], "user");
            assert_eq!(body["tools"][0]["type"], "namespace");
            assert_eq!(body["tools"][0]["tools"][0]["name"], "read");
        });
    }

    #[test]
    fn a_reasoning_item_replays_byte_for_byte() {
        // Odd spacing, key order and escapes, which a parse and re-serialize would change.
        let reasoning = r#"{"id":"rs_1", "type":"reasoning","summary":[{"type":"summary_text","text":"Plan é"}],"encrypted_content":"gAAAA\/x=="}"#;
        let done = format!(
            r#"{{"type":"response.output_item.done","output_index":0,"item":{reasoning}}}"#
        );
        run(LIMIT, async {
            let first = Reply::sse(&[CREATED, &done, MESSAGE_DONE, COMPLETED]);
            let server = FakeServer::start(vec![first, hello()]).await;
            let client = client(server.url(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let finished = result.expect("the first answer finished");
            assert_eq!(finished.items[0].get(), reasoning);
            let summary = "Plan é".to_owned();
            assert_eq!(
                view(&finished.items[0]),
                Ok(ItemView::Reasoning { summary })
            );

            let mut items = vec![user("hi")];
            items.extend(finished.items.into_iter().map(InputItem::Raw));
            items.push(user("go on"));
            let (result, _) = send_text(&client, &items).await;
            result.expect("the second answer finished");
            let body = String::from_utf8(server.seen()[1].body.clone()).expect("UTF-8");
            assert!(body.contains(&format!(",{reasoning},")));
        });
    }

    #[test]
    fn a_plain_429_is_retried() {
        run(LIMIT, async {
            // A `resets_at` of null is no reset time, so this is not a usage limit.
            let limited = Reply::status(
                429,
                &[("retry-after-ms", "10")],
                r#"{"error":{"type":"rate_limit_exceeded","message":"slow down","resets_at":null}}"#,
            );
            let server = FakeServer::start(vec![limited, hello()]).await;
            let client = client(server.url(), fast());
            let (result, text) = send_text(&client, &[user("hi")]).await;
            result.expect("the retry finished");
            assert_eq!(text, "Hello");
            assert_eq!(server.seen().len(), 2);
        });
    }

    #[test]
    fn a_429_usage_limit_fails_at_once() {
        run(LIMIT, async {
            let limited = Reply::status(
                429,
                &[("x-request-id", "req_9")],
                r#"{"error":{"type":"usage_limit_reached","code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}"#,
            );
            let server = FakeServer::start(vec![limited, hello()]).await;
            let client = client(server.url(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("a usage limit fails");
            assert_eq!(error.class, ErrorClass::UsageLimit);
            assert_eq!(error.reset_at, None);
            assert!(error.message.contains(USAGE_URL) && error.message.contains("req_9"));
            assert!(error.before_stream, "the provider refused before streaming");
            assert_eq!(server.seen().len(), 1);
        });
    }

    #[test]
    fn a_usage_limit_in_response_failed_fails_at_once() {
        let failed = r#"{"type":"response.failed","response":{"id":"resp_1","status":"failed","error":{"code":"usage_limit_reached","message":"limit","resets_at":1767225600}}}"#;
        run(LIMIT, async {
            let server = FakeServer::start(vec![Reply::sse(&[CREATED, failed]), hello()]).await;
            let client = client(server.url(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("a usage limit fails");
            assert_eq!(error.class, ErrorClass::UsageLimit);
            assert_eq!(error.reset_at.as_deref(), Some("2026-01-01T00:00:00Z"));
            assert!(!error.before_stream, "the refusal came inside the stream");
            assert_eq!(server.seen().len(), 1);
        });
    }

    #[test]
    fn a_refused_connection_is_retried() {
        run(LIMIT, async {
            let addr = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|listener| listener.local_addr())
                .expect("a free port");
            let timing = Timing {
                backoff: Duration::from_millis(100),
                ..fast()
            };
            let client = client(format!("http://{addr}/v1/responses"), timing);
            let late_server = async {
                sleep(Duration::from_millis(150)).await;
                FakeServer::start_on(addr, vec![hello()]).await
            };
            let ((result, text), server) =
                join2(send_text(&client, &[user("hi")]), late_server).await;
            result.expect("a retry reached the server");
            assert_eq!(text, "Hello");
            assert_eq!(server.seen().len(), 1);
        });
    }

    #[test]
    fn a_closed_pooled_connection_is_retried() {
        run(LIMIT, async {
            let server = FakeServer::start(vec![hello(), Reply::Close, hello()]).await;
            let client = client(server.url(), fast());
            send_text(&client, &[user("hi")])
                .await
                .0
                .expect("the first answer finished");
            let (result, text) = send_text(&client, &[user("again")]).await;
            result.expect("the retry finished");
            assert_eq!(text, "Hello");
            let seen = server.seen();
            assert_eq!(seen.len(), 3);
            assert_eq!(
                seen[1].connection, seen[0].connection,
                "the second request reused the connection"
            );
            assert_ne!(seen[2].connection, seen[1].connection);
        });
    }

    /// Sends "hi" to a server that answers with `reply`, with no retries, and returns the error
    /// and how long it took. `first_event` and `between_events` are set apart, so the time shows
    /// which deadline fired.
    async fn time_failure(
        reply: Reply,
        first_event: u64,
        between_events: u64,
    ) -> (ModelError, Duration) {
        let server = FakeServer::start(vec![reply]).await;
        let timing = Timing {
            first_event: Duration::from_millis(first_event),
            between_events: Duration::from_millis(between_events),
            max_retries: 0,
            ..fast()
        };
        let client = client(server.url(), timing);
        let started = Instant::now();
        let (result, _) = send_text(&client, &[user("hi")]).await;
        (result.expect_err("the request fails"), started.elapsed())
    }

    fn within(elapsed: Duration, from_ms: u64, to_ms: u64) -> bool {
        (Duration::from_millis(from_ms)..Duration::from_millis(to_ms)).contains(&elapsed)
    }

    #[test]
    fn no_answer_head_fails_at_the_first_event_deadline() {
        run(LIMIT, async {
            let (error, elapsed) = time_failure(Reply::Hang, 500, 100).await;
            assert!(
                error.message.contains("did not answer"),
                "{}",
                error.message
            );
            assert!(within(elapsed, 500, 1500), "{elapsed:?}");
        });
    }

    #[test]
    fn no_first_event_fails_at_the_first_event_deadline() {
        run(LIMIT, async {
            // Keep-alive comments are no event, so they do not stop the deadline.
            let ping = || Part::Bytes(b": ping\n\n".to_vec());
            let quiet = Reply::Sse(vec![
                ping(),
                Part::Delay(Duration::from_millis(150)),
                ping(),
                Part::Hang,
            ]);
            let (error, elapsed) = time_failure(quiet, 500, 100).await;
            assert!(error.message.contains("no event"), "{}", error.message);
            assert!(within(elapsed, 500, 1500), "{elapsed:?}");
        });
    }

    #[test]
    fn a_silent_stream_fails_at_the_between_events_deadline() {
        run(LIMIT, async {
            let silent = Reply::Sse(vec![
                Part::Bytes(sse_body(&[CREATED, MESSAGE_ADDED, &delta("Hel")])),
                Part::Hang,
            ]);
            let (error, elapsed) = time_failure(silent, 3000, 200).await;
            assert_eq!(error.class, ErrorClass::Internal);
            assert!(error.message.contains("mid-stream"), "{}", error.message);
            assert!(within(elapsed, 200, 1200), "{elapsed:?}");
        });
    }

    #[test]
    fn keep_alives_do_not_reset_the_between_events_deadline() {
        run(LIMIT, async {
            let mut parts = vec![Part::Bytes(sse_body(&[CREATED, MESSAGE_ADDED]))];
            for _ in 0..15 {
                parts.push(Part::Delay(Duration::from_millis(100)));
                parts.push(Part::Bytes(b": ping\n\n".to_vec()));
            }
            parts.push(Part::Hang);
            let (error, elapsed) = time_failure(Reply::Sse(parts), 5000, 400).await;
            assert!(error.message.contains("mid-stream"), "{}", error.message);
            // Were the pings events, the stream would last 1.5 s plus 0.4 s.
            assert!(within(elapsed, 400, 1200), "{elapsed:?}");
        });
    }

    #[test]
    fn no_retry_once_output_began() {
        let unavailable = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_usage_unavailable","message":"busy"}}}"#;
        let arguments =
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{"}"#;
        let reasoning_done = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#;
        let cut_after =
            |event| Reply::Sse(vec![Part::Bytes(sse_body(&[CREATED, event])), Part::Cut]);
        let cases = [
            // The control: before any output the same failure is retried.
            (
                "a failure before output",
                Reply::sse(&[CREATED, unavailable]),
                2,
            ),
            (
                "a failure after a text delta",
                Reply::sse(&[CREATED, &delta("Hel"), unavailable]),
                1,
            ),
            (
                "a cut after function call arguments",
                cut_after(arguments),
                1,
            ),
            ("a cut after a finished item", cut_after(reasoning_done), 1),
        ];
        for (case, reply, requests) in cases {
            run(LIMIT, async {
                let server = FakeServer::start(vec![reply, hello()]).await;
                let client = client(server.url(), fast());
                let (result, _) = send_text(&client, &[user("hi")]).await;
                assert_eq!(result.is_ok(), requests == 2, "{case}");
                assert_eq!(server.seen().len(), requests, "{case}");
            });
        }
    }

    #[test]
    fn a_key_pays_for_at_most_1_request_the_provider_may_have_worked_on() {
        run(LIMIT, async {
            // The answer began and broke off before any output, as while a model reasons.
            let cut = || Reply::sse(&[CREATED]);
            let server = FakeServer::start(vec![cut(), cut(), hello()]).await;
            let client = client(server.url(), fast()).on(Api::OpenAi);
            let (result, _) = send_text(&client, &[user("hi")]).await;
            assert_eq!(result.expect_err("it fails").class, ErrorClass::Internal);
            assert_eq!(server.seen().len(), 2);

            // A refused request cost nothing, so it has the usual retries.
            let busy = || Reply::status(503, &[], r#"{"error":{"code":"server_is_overloaded"}}"#);
            let server = FakeServer::start(vec![busy(), busy(), busy(), hello()]).await;
            let client = self::client(server.url(), fast()).on(Api::OpenAi);
            let (result, _) = send_text(&client, &[user("hi")]).await;
            result.expect("the last retry finished");
        });
    }

    #[test]
    fn a_key_has_all_retries_until_the_connection_took_the_whole_request() {
        run(LIMIT, async {
            for (api, whole, expected) in [
                (Api::OpenAi, false, 4),
                (Api::OpenAi, true, 2),
                (Api::ChatGpt, false, 4),
                (Api::ChatGpt, true, 4),
            ] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}/", listener.local_addr().unwrap());
                let requests = Cell::new(0);
                let serve = async {
                    loop {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        requests.set(requests.get() + 1);
                        let (mut read, mut last) = (vec![0; 1 << 16], Vec::new());
                        while !last.ends_with(b"0\r\n\r\n") {
                            let count = socket.read(&mut read).await.unwrap();
                            last.drain(..last.len().saturating_sub(5));
                            last.extend_from_slice(&read[..count]);
                            if !whole {
                                break;
                            }
                        }
                    }
                };
                let client = client(url, fast()).on(api);
                // More than the connection takes in before the server reads.
                let items: Vec<InputItem> = (0..800).map(|_| user(&"a".repeat(10_000))).collect();
                let sent = tokio::select! {
                    (sent, _) = send_text(&client, &items) => sent,
                    () = serve => unreachable!("the server goes on"),
                };
                assert!(sent.is_err());
                assert_eq!(requests.get(), expected, "{api:?}, whole: {whole}");
            }
        });
    }

    #[test]
    fn a_key_resends_once_after_a_failure_inside_the_stream() {
        run(LIMIT, async {
            let failed = || {
                Reply::sse(&[
                    CREATED,
                    r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"boom"}}}"#,
                ])
            };
            for (api, requests) in [(Api::OpenAi, 2), (Api::ChatGpt, 4)] {
                let server = FakeServer::start((0..5).map(|_| failed()).collect()).await;
                let client = client(server.url(), fast()).on(api);
                let (result, _) = send_text(&client, &[user("hi")]).await;
                assert_eq!(result.expect_err("it fails").class, ErrorClass::Overloaded);
                assert_eq!(server.seen().len(), requests);
            }
        });
    }

    /// The answer to a request that never gets whole would never end, and asking again would fail
    /// the same way.
    #[test]
    fn an_unreadable_image_fails_the_request_though_the_answer_started() {
        run(LIMIT, async {
            let head = |status| format!("HTTP/1.1 {status}\r\nx-request-id: req_1\r\n");
            let whole = |status, body: &str| {
                format!(
                    "{}content-length: {}\r\n\r\n{body}",
                    head(status),
                    body.len()
                )
            };
            let (ok, limited) = ("200 OK", "429 Too Many Requests");
            let spent = r#"{"error":{"type":"usage_limit_reached","message":"The limit is reached","resets_at":4102444800}}"#;
            let (image, limit) = (ErrorClass::Internal, ErrorClass::UsageLimit);
            for (early, before_stream, class) in [
                (head(ok) + "\r\n", false, image),
                (format!("{}\r\ndata: {CREATED}\n\n", head(ok)), false, image),
                (head(limited) + "\r\n", true, image),
                (whole(limited, "{}"), true, image),
                (
                    head("503 Service Unavailable") + "\r\n{\"error\":",
                    true,
                    image,
                ),
                // The provider's reason counts, also when the answer does not end.
                (format!("{}\r\n{spent}", head(limited)), true, limit),
                (whole(limited, spent), true, limit),
            ] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}/", listener.local_addr().unwrap());
                let requests = Cell::new(0);
                let serve = async {
                    loop {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        requests.set(requests.get() + 1);
                        let _ = socket.read(&mut [0; 5000]).await;
                        socket.write_all(early.as_bytes()).await.unwrap();
                        while let Ok(1..) = socket.read(&mut [0; 5000]).await {}
                    }
                };
                let mut items: Vec<InputItem> =
                    (0..400).map(|_| user(&"a".repeat(10_000))).collect();
                items.push(missing_image());
                let client = client(url, fast());
                let sent = tokio::select! {
                    (sent, _) = send_text(&client, &items) => sent,
                    () = serve => unreachable!("the server goes on"),
                };
                let error = sent.expect_err("an image that cannot be read fails");
                let lead = error.message.starts_with("Could not read");
                assert_eq!((error.class, lead), (class, class == image), "{early}");
                assert!(error.message.contains("req_1"), "{}", error.message);
                assert_eq!((error.retryable, requests.get()), (false, 1), "{early}");
                assert_eq!(error.before_stream, before_stream, "{early}");
            }
        });
    }

    #[test]
    fn a_redirect_is_not_followed() {
        run(LIMIT, async {
            let other = FakeServer::start(vec![hello()]).await;
            let to = Reply::status(302, &[("location", &other.url())], "{}");
            let server = FakeServer::start(vec![to]).await;
            let client = client(server.url(), fast());
            assert!(send_text(&client, &[user("hi")]).await.0.is_err());
            assert!(other.seen().is_empty());
        });
    }

    #[test]
    fn only_words_with_a_key_are_replaced() {
        let said = "A risk-free task-based plan";
        assert_eq!(without_keys(said), said);
        assert_eq!(
            without_keys("wrong \"sk-proj-a***b\". Go"),
            "wrong [key] Go"
        );
    }

    #[test]
    fn an_answer_that_says_not_to_retry_is_final() {
        run(LIMIT, async {
            let busy = Reply::status(503, &[("x-should-retry", "false")], "{}");
            let server = FakeServer::start(vec![busy, hello()]).await;
            let client = client(server.url(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            assert_eq!(result.expect_err("it fails").class, ErrorClass::Overloaded);
            assert_eq!(server.seen().len(), 1);
        });
    }

    #[test]
    fn retries_stop_at_the_cap() {
        run(LIMIT, async {
            let failed = || Reply::status(503, &[], r#"{"detail":"busy"}"#);
            let server = FakeServer::start(vec![failed(), failed(), failed(), hello()]).await;
            let timing = Timing {
                max_retries: 2,
                ..fast()
            };
            let client = client(server.url(), timing);
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("the third 503 fails");
            assert_eq!(error.class, ErrorClass::Overloaded);
            assert!(error.retryable);
            assert_eq!(server.seen().len(), 3, "1 request and 2 retries");
        });
    }

    #[test]
    fn retry_after_headers_set_the_wait() {
        run(LIMIT, async {
            let server = FakeServer::start(vec![
                Reply::status(
                    429,
                    &[("retry-after-ms", "300")],
                    r#"{"detail":"slow down"}"#,
                ),
                Reply::status(503, &[("retry-after", "1")], r#"{"detail":"busy"}"#),
                hello(),
            ])
            .await;
            // The backoff alone would wait at least 2 s, then 4 s.
            let timing = Timing {
                backoff: Duration::from_secs(2),
                ..fast()
            };
            let client = client(server.url(), timing);
            let started = Instant::now();
            let (result, _) = send_text(&client, &[user("hi")]).await;
            result.expect("the second retry finished");
            let elapsed = started.elapsed();
            // Honoring only 1 of the 2 headers would take 3 s or more.
            assert!(within(elapsed, 1300, 2800), "{elapsed:?}");
        });
    }

    #[test]
    fn a_bad_url_fails_without_retries() {
        run(LIMIT, async {
            let timing = Timing {
                backoff: Duration::from_secs(1),
                ..fast()
            };
            let client = client("not a url".into(), timing);
            let started = Instant::now();
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("a bad URL fails");
            assert_eq!(error.class, ErrorClass::Internal);
            assert!(!error.retryable);
            assert!(started.elapsed() < Duration::from_millis(500));
        });
    }

    #[test]
    fn a_body_cut_short_is_never_sent_whole() {
        run(LIMIT, async {
            let (tx, rx) = mpsc::channel(1);
            let mut body = pin!(ChannelBody {
                rx,
                polled: Arc::default(),
                whole: Arc::default(),
            });
            let piece = Piece::Data(Bytes::from_static(b"{\"model\""));
            tx.send(piece).await.expect("the body is open");
            // The writer stops without `Piece::End`, as when an image cannot be read.
            drop(tx);
            let first = poll_fn(|cx| http_body::Body::poll_frame(body.as_mut(), cx)).await;
            assert!(matches!(first, Some(Ok(_))), "the piece goes out");
            let second = poll_fn(|cx| http_body::Body::poll_frame(body.as_mut(), cx)).await;
            assert!(
                matches!(second, Some(Err(_))),
                "the body fails, so the connection never ends it as whole"
            );
        });
    }

    #[test]
    fn an_unreadable_image_fails_without_a_retry() {
        run(LIMIT, async {
            let server = FakeServer::start(vec![hello()]).await;
            let client = client(server.url(), fast());
            let missing =
                std::env::temp_dir().join(format!("cielr-missing-{}.png", std::process::id()));
            let items = [InputItem::Message {
                role: Role::User,
                content: vec![Content::Image {
                    path: missing,
                    mime: "image/png",
                }],
            }];
            let (result, _) = send_text(&client, &items).await;
            let error = result.expect_err("an image that cannot be read fails");
            assert_eq!(error.class, ErrorClass::Internal);
            assert!(!error.retryable);
            assert!(
                server.seen().is_empty(),
                "no whole request reached the server"
            );
        });
    }

    #[test]
    fn only_sign_in_codes_name_the_login_command() {
        let login = "run `cielr login chatgpt`";
        for (code, class, names_login) in [
            ("chatpass_v2_scope_not_authorized", ErrorClass::Auth, true),
            (NOT_ELIGIBLE_CODE, ErrorClass::Auth, true),
            (
                "unsupported_country_region_territory",
                ErrorClass::Internal,
                false,
            ),
        ] {
            let body = serde_json::json!({"error": {"code": code, "message": "No. Not here."}});
            let failure = classify(Some(403), &body, None, Some("req_1"), login);
            let error = failure.error;
            assert_eq!(error.class, class, "{code}");
            assert_eq!(error.message.contains(login), names_login, "{code}");
            assert_eq!(error.code.as_deref(), Some(code));
            assert!(matches!(failure.next, Next::Stop), "{code}");
            // One sentence: the provider's periods stay inside its quoted words.
            let ours = error.message.replace(r#""No. Not here.""#, "");
            assert_eq!(ours.matches('.').count(), 1, "{}", error.message);
            assert!(ours.ends_with('.'), "{}", error.message);
        }
    }

    #[test]
    fn retry_after_is_capped_before_it_becomes_a_duration() {
        for (name, value, wait) in [
            ("retry-after-ms", "1500", Duration::from_millis(1500)),
            ("retry-after", "2", Duration::from_secs(2)),
            ("retry-after", "120", RETRY_AFTER_MAX),
            // `Duration::from_secs_f64` panics on these.
            ("retry-after", "99999999999999999999", RETRY_AFTER_MAX),
            ("retry-after-ms", "1e300", RETRY_AFTER_MAX),
        ] {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(name, value.parse().expect("a valid header value"));
            assert_eq!(retry_after(&headers), Some(wait), "{name}: {value}");
        }
    }

    #[test]
    fn provider_words_in_a_message_are_json_and_short() {
        run(LIMIT, async {
            let page = format!("<html><body>{}</body></html>", "Bad gateway. ".repeat(1500));
            let server = FakeServer::start(vec![Reply::status(502, &[], &page)]).await;
            let timing = Timing {
                max_retries: 0,
                ..fast()
            };
            let (result, _) = send_text(&client(server.url(), timing), &[user("hi")]).await;
            let error = result.expect_err("a 502 fails");
            assert_eq!(error.message, "The provider failed (HTTP 502).");
        });
        let long = "x".repeat(1000);
        let body = serde_json::json!({"error": {"code": "bad", "message": long}});
        let message = classify(Some(400), &body, None, None, "login")
            .error
            .message;
        let words = format!("{:?}", format!("{}…", &long[..PROVIDER_WORDS_MAX_CHARS]));
        assert!(message.contains(&words), "{message}");
        assert!(
            message.chars().count() < PROVIDER_WORDS_MAX_CHARS + 60,
            "{message}"
        );
    }

    #[test]
    fn classify_picks_the_class_and_whether_to_retry() {
        let error = |fields: Value| serde_json::json!({ "error": fields });
        let cases = [
            (
                "a reset time without a usage-limit code",
                None,
                error(serde_json::json!({"code": "other", "resets_at": 1767225600})),
                ErrorClass::UsageLimit,
                false,
            ),
            (
                "a context overflow",
                Some(400),
                error(serde_json::json!({"code": "context_length_exceeded"})),
                ErrorClass::ContextOverflow,
                false,
            ),
            (
                "a 529",
                Some(529),
                Value::Null,
                ErrorClass::Overloaded,
                true,
            ),
            (
                "a server error inside the stream",
                None,
                error(serde_json::json!({"code": "server_error"})),
                ErrorClass::Overloaded,
                true,
            ),
            (
                "a rate limit inside the stream",
                None,
                error(serde_json::json!({"type": "rate_limit_exceeded"})),
                ErrorClass::RateLimit,
                true,
            ),
            (
                "any other failure inside the stream",
                None,
                error(serde_json::json!({"code": "invalid_prompt"})),
                ErrorClass::Internal,
                false,
            ),
        ];
        for (case, status, body, class, retried) in cases {
            let failure = classify(status, &body, None, None, "login");
            assert_eq!(failure.error.class, class, "{case}");
            assert_eq!(matches!(failure.next, Next::Retry(_)), retried, "{case}");
            assert_eq!(failure.error.retryable, retried, "{case}");
        }
    }

    #[test]
    fn classify_keeps_the_rejected_param() {
        let body = serde_json::json!({"error": {
            "code": "subscription_sharing_unsupported_capability",
            "param": "include",
            "message": "Not supported."
        }});
        let error = classify(Some(400), &body, None, None, "login").error;
        assert_eq!(error.param.as_deref(), Some("include"));
    }

    #[test]
    fn terminal_events_set_the_status() {
        let incomplete = || Status::Incomplete {
            reason: Some("max_output_tokens".into()),
        };
        let reason = r#""incomplete_details":{"reason":"max_output_tokens"}"#;
        let cases = [
            (
                r#"{"type":"response.completed","response":{"status":"completed"}}"#.to_owned(),
                Some(Status::Completed),
            ),
            (
                r#"{"type":"response.done","response":{"status":"completed"}}"#.to_owned(),
                Some(Status::Completed),
            ),
            // The event says incomplete, the response has no status.
            (
                format!(r#"{{"type":"response.incomplete","response":{{{reason}}}}}"#),
                Some(incomplete()),
            ),
            // The status says incomplete, the event does not.
            (
                format!(
                    r#"{{"type":"response.done","response":{{"status":"incomplete",{reason}}}}}"#
                ),
                Some(incomplete()),
            ),
            (
                r#"{"type":"response.completed","response":{"status":"failed","error":{"code":"x"}}}"#
                    .to_owned(),
                None,
            ),
        ];
        for (event, status) in cases {
            let result = Stream::default().handle(&event, &mut |_| {}, "login");
            match (result, status) {
                (Ok(Some(finished)), Some(status)) => {
                    assert_eq!(finished.status, status, "{event}")
                }
                (Err(_), None) => {}
                (Ok(finished), _) => panic!("{event} gave {finished:?}"),
                (Err(failure), _) => panic!("{event} failed: {}", failure.error),
            }
        }
    }

    #[test]
    fn a_stream_without_a_terminal_event_fails_and_is_retried() {
        run(LIMIT, async {
            let server =
                FakeServer::start(vec![Reply::sse(&[CREATED]), Reply::sse(&[CREATED])]).await;
            let timing = Timing {
                max_retries: 1,
                ..fast()
            };
            let (result, _) = send_text(&client(server.url(), timing), &[user("hi")]).await;
            let error = result.expect_err("an unfinished stream fails");
            assert!(error.message.contains("ended before"), "{}", error.message);
            assert_eq!(server.seen().len(), 2, "1 request and 1 retry");
        });
    }

    #[test]
    fn a_tls_handshake_that_never_ends_fails_at_the_connect_deadline() {
        run(LIMIT, async {
            // The kernel accepts the TCP connection into the backlog, and nothing answers the
            // TLS hello.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
            let addr = listener
                .local_addr()
                .expect("a bound listener has an address");
            let timing = Timing {
                connect: Duration::from_millis(300),
                first_event: Duration::from_secs(3),
                max_retries: 0,
                ..fast()
            };
            let client = client(format!("https://{addr}/v1/responses"), timing);
            let started = Instant::now();
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("the connection never finished");
            assert!(
                error.message.contains("did not connect"),
                "{}",
                error.message
            );
            assert!(error.retryable && error.before_stream);
            assert!(
                within(started.elapsed(), 300, 1500),
                "{:?}",
                started.elapsed()
            );
            drop(listener);
        });
    }

    #[test]
    fn a_sign_in_read_ahead_is_used_until_it_is_too_old() {
        run(LIMIT, async {
            let server = FakeServer::start(vec![hello(), hello()]).await;
            let client = client(server.url(), fast());
            let old = crate::limits::STORED_SIGN_IN_MAX_AGE;
            for (age, token) in [(Duration::ZERO, "Bearer ahead"), (old, "Bearer old")] {
                let stored = Stored {
                    token: "ahead".into(),
                    expires_at: u64::MAX,
                    read_at: std::time::Instant::now() - age,
                };
                let prefix = &prefix();
                let request = Request { prefix, items: &[] };
                let sent = client.send_signed(Some(stored), &request, |_| {}).await;
                sent.expect("the request finished");
                let seen = server.seen();
                assert_eq!(seen[seen.len() - 1].header("authorization"), Some(token));
            }
        });
    }

    #[test]
    fn a_401_refreshes_once_and_retries() {
        run(LIMIT, async {
            let refused = Reply::status(401, &[], r#"{"detail":"token expired"}"#);
            let server = FakeServer::start(vec![refused, hello()]).await;
            let client = client(server.url(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            result.expect("the retry finished");
            assert_eq!(client.credentials.refreshes(), 1);
            let seen = server.seen();
            assert_eq!(seen[0].header("authorization"), Some("Bearer old"));
            assert_eq!(seen[1].header("authorization"), Some("Bearer token-1"));
        });
    }

    #[test]
    fn a_signed_out_route_fails_before_the_stream_and_sends_nothing() {
        run(LIMIT, async {
            let server = FakeServer::start(vec![]).await;
            let http = http_client().expect("the client builds");
            let client = Client::new(http, server.url(), FakeCredentials::signed_out(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("a signed-out route fails");
            assert_eq!(error.class, ErrorClass::Auth);
            assert!(error.before_stream, "no request reached the provider");
            assert!(server.seen().is_empty());
        });
    }

    #[test]
    fn a_failed_refresh_after_a_401_fails_before_the_stream() {
        run(LIMIT, async {
            let refused = Reply::status(401, &[], r#"{"detail":"token expired"}"#);
            let server = FakeServer::start(vec![refused, hello()]).await;
            let http = http_client().expect("the client builds");
            let credentials = FakeCredentials::signed_out_at_refresh("old");
            let client = Client::new(http, server.url(), credentials, fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("the refresh fails");
            assert_eq!(error.class, ErrorClass::Auth);
            assert!(error.before_stream, "the provider refused before streaming");
            assert_eq!(server.seen().len(), 1);
        });
    }

    #[test]
    fn a_failure_after_an_earlier_attempt_streamed_is_not_before_the_stream() {
        let failed = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"busy"}}}"#;
        let refused = || Reply::status(401, &[], r#"{"detail":"token expired"}"#);
        let cases = [
            (
                "a failed refresh",
                FakeCredentials::signed_out_at_refresh("old"),
            ),
            ("a second 401", FakeCredentials::new("old")),
        ];
        for (case, credentials) in cases {
            run(LIMIT, async {
                let replies = vec![Reply::sse(&[CREATED, failed]), refused(), refused()];
                let server = FakeServer::start(replies).await;
                let http = http_client().expect("the client builds");
                let client = Client::new(http, server.url(), credentials, fast());
                let (result, _) = send_text(&client, &[user("hi")]).await;
                let error = result.expect_err(case);
                assert_eq!(error.class, ErrorClass::Auth, "{case}");
                assert!(!error.before_stream, "{case}: the first attempt streamed");
            });
        }
    }

    #[test]
    fn a_second_401_fails_with_auth() {
        run(LIMIT, async {
            let refused = || Reply::status(401, &[], r#"{"detail":"no"}"#);
            let server = FakeServer::start(vec![refused(), refused(), hello()]).await;
            let client = client(server.url(), fast());
            let (result, _) = send_text(&client, &[user("hi")]).await;
            let error = result.expect_err("a second 401 fails");
            assert_eq!(error.class, ErrorClass::Auth);
            assert!(error.message.contains("cielr login chatgpt"));
            assert_eq!(client.credentials.refreshes(), 1);
            assert_eq!(server.seen().len(), 2);
        });
    }

    #[test]
    fn two_401s_at_once_make_one_refresh() {
        run(LIMIT, async {
            let refused = || Reply::status(401, &[], r#"{"detail":"token expired"}"#);
            let server = FakeServer::start(vec![refused(), refused(), hello(), hello()]).await;
            let client = client(server.url(), fast());
            let ((a, _), (b, _)) = join2(
                send_text(&client, &[user("a")]),
                send_text(&client, &[user("b")]),
            )
            .await;
            a.expect("the first request finished");
            b.expect("the second request finished");
            assert_eq!(client.credentials.refreshes(), 1);
            let seen = server.seen();
            let tokens: Vec<_> = seen
                .iter()
                .map(|seen| seen.header("authorization"))
                .collect();
            assert_eq!(tokens[..2], [Some("Bearer old"), Some("Bearer old")]);
            assert_eq!(
                tokens[2..],
                [Some("Bearer token-1"), Some("Bearer token-1")]
            );
        });
    }

    #[test]
    fn a_stream_cut_mid_tool_call_fails() {
        let added = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"cielr","name":"bash","arguments":""}}"#;
        let args = r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"command\":\"rm"}"#;
        run(LIMIT, async {
            let cut = Reply::Sse(vec![
                Part::Bytes(sse_body(&[CREATED, added, args])),
                Part::Cut,
            ]);
            let server = FakeServer::start(vec![cut, hello()]).await;
            let client = client(server.url(), fast());
            let prefix = prefix();
            let mut done = 0;
            let result = client
                .send(
                    &Request {
                        prefix: &prefix,
                        items: &[user("hi")],
                    },
                    |event| {
                        done += usize::from(matches!(event, StreamEvent::ItemDone(_)));
                    },
                )
                .await;
            let error = result.expect_err("a cut stream fails");
            assert_eq!(error.class, ErrorClass::Internal);
            assert_eq!(done, 0, "no tool call finished");
            assert_eq!(server.seen().len(), 1, "output began, so no retry");
        });
    }

    #[test]
    fn a_configuration_update_leaves_earlier_bytes_unchanged() {
        run(LIMIT, async {
            let prefix = prefix();
            let mut items = vec![user("hi")];
            let before = collect_body(&Request {
                prefix: &prefix,
                items: &items,
            })
            .await;
            items.push(InputItem::Raw(configuration_update("high")));
            let after = collect_body(&Request {
                prefix: &prefix,
                items: &items,
            })
            .await;

            let open = before
                .strip_suffix(b"]}")
                .expect("the body ends the input list");
            assert!(after.starts_with(open));
            assert_eq!(
                &after[open.len()..],
                br#",{"type":"configuration_update","reasoning":{"effort":"high"}}]}"#
            );
            let body: Value = serde_json::from_slice(&after).expect("the body is JSON");
            assert_eq!(body["reasoning"]["effort"], "medium");
        });
    }

    #[test]
    fn a_request_body_matches_its_golden_bytes() {
        run(LIMIT, async {
            let tools = [Function {
                name: "read",
                description: "Read a file.",
                parameters: params(),
            }];
            let prefix = encode_prefix(
                Api::ChatGpt,
                &Prefix {
                    model: "gpt-5.5",
                    effort: Some("medium"),
                    prompt_cache_key: Some("ses_1"),
                    system_prompt: "You are cielR.",
                    tools: &[Namespace {
                        name: "cielr",
                        description: "cielR's tools.",
                        tools: &tools,
                    }],
                    uncached: false,
                },
            );
            let found = [Namespace {
                name: "ciel",
                description: "Ciel's tools.",
                tools: &tools,
            }];
            let items = [
                user("hi"),
                InputItem::Raw(additional_tools(&found)),
                InputItem::ToolOutput {
                    call_id: "call_1".into(),
                    namespace: Some("ciel".into()),
                    name: "read".into(),
                    output: Vec::new(),
                },
            ];
            let body = collect_body(&Request {
                prefix: &prefix,
                items: &items,
            })
            .await;
            let expected = concat!(
                r#"{"model":"gpt-5.5","store":false,"stream":true,"text":{"verbosity":"low"},"#,
                r#""include":["reasoning.encrypted_content"],"tool_choice":"auto","#,
                r#""parallel_tool_calls":true,"reasoning":{"effort":"medium","summary":"auto"},"#,
                r#""prompt_cache_key":"ses_1","tools":[{"type":"namespace","name":"cielr","#,
                r#""description":"cielR's tools.","tools":[{"type":"function","name":"read","#,
                r#""description":"Read a file.","parameters":{"type":"object","properties":"#,
                r#"{"path":{"type":"string"}}},"strict":false}]}],"input":["#,
                r#"{"role":"developer","content":"You are cielR."},"#,
                r#"{"role":"user","content":[{"type":"input_text","text":"hi"}]},"#,
                r#"{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","#,
                r#""name":"ciel","description":"Ciel's tools.","tools":[{"type":"function","#,
                r#""name":"read","description":"Read a file.","parameters":{"type":"object","#,
                r#""properties":{"path":{"type":"string"}}},"strict":false}]}]},"#,
                r#"{"type":"function_call_output","call_id":"call_1","namespace":"ciel","#,
                r#""name":"read","output":""}]}"#,
            );
            assert_eq!(String::from_utf8(body).expect("UTF-8"), expected);
        });
    }

    /// The pool's only thread is taken until `release` drops, so a read hangs as on a dead disk.
    fn with_a_hanging_disk<F: Future>(test: impl FnOnce(std::sync::mpsc::Sender<()>) -> F) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, hangs) = std::sync::mpsc::channel();
        runtime.spawn_blocking(move || hangs.recv());
        runtime
            .block_on(async { timeout_at(Instant::now() + LIMIT, test(release)).await })
            .unwrap();
    }

    /// Sends an image over a disk that hangs, with `first_event` as the answer's deadline.
    async fn send_from_a_hanging_disk(
        first_event: Duration,
        name: &str,
    ) -> Result<Finished, ModelError> {
        let server = FakeServer::start(vec![hello()]).await;
        let timing = Timing {
            first_event,
            ..fast()
        };
        let path = std::env::temp_dir().join(format!("cielr-{name}-{}.png", std::process::id()));
        std::fs::write(&path, b"image").unwrap();
        let content = vec![Content::Image {
            path: path.clone(),
            mime: "image/png",
        }];
        let items = [InputItem::Message {
            role: Role::User,
            content,
        }];
        let request = Request {
            prefix: b"{\"input\":[1",
            items: &items,
        };
        let sent = client(server.url(), timing).send(&request, |_| {}).await;
        std::fs::remove_file(&path).unwrap();
        sent
    }

    #[test]
    fn a_file_read_that_hangs_runs_into_the_answers_deadline_in_every_try() {
        with_a_hanging_disk(|release| async move {
            let first_event = Duration::from_millis(100);
            let started = Instant::now();
            let sent = send_from_a_hanging_disk(first_event, "read-hangs").await;
            let error = sent.unwrap_err();
            assert_eq!(error.message, "The provider did not answer in time.");
            assert!(started.elapsed() >= 4 * first_event);
            drop(release);
        });
    }

    #[test]
    fn a_read_before_the_request_that_hangs_fails_like_every_try_of_it() {
        run(LIMIT, async {
            let first_event = Duration::from_millis(20);
            let timing = Timing {
                first_event,
                ..fast()
            };
            let client = client("http://127.0.0.1:9".to_owned(), timing);
            let started = Instant::now();
            let read = client.in_time(std::future::pending::<()>()).await;
            let error = read.unwrap_err();
            assert_eq!(error.message, "The provider did not answer in time.");
            assert!(error.retryable && error.before_stream);
            assert!(started.elapsed() >= 4 * first_event);
        });
    }

    #[test]
    fn a_later_try_succeeds_once_the_disk_answers() {
        with_a_hanging_disk(|release| async move {
            let first_event = Duration::from_millis(500);
            let answer = async {
                sleep(first_event * 3 / 2).await;
                drop(release);
            };
            let send = send_from_a_hanging_disk(first_event, "answers");
            assert!(join2(send, answer).await.0.is_ok());
        });
    }

    #[test]
    fn the_head_waits_for_a_first_piece_that_comes_from_the_disk() {
        with_a_hanging_disk(|release| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let path = std::env::temp_dir().join(format!("cielr-head-{}.png", std::process::id()));
            std::fs::write(&path, b"image").unwrap();
            let items = [InputItem::Message {
                role: Role::User,
                content: vec![Content::Image {
                    path: path.clone(),
                    mime: "image/png",
                }],
            }];
            let request = Request {
                prefix: b"{\"input\":[1",
                items: &items,
            };
            let client = client(format!("http://{}", listener.local_addr().unwrap()), fast());
            let arrived = async {
                sleep(Duration::from_millis(50)).await;
                drop(release);
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut first = vec![0; 1 << 16];
                let len = socket.read(&mut first).await.unwrap();
                String::from_utf8_lossy(&first[..len]).into_owned()
            };
            let first = tokio::select! {
                sent = client.send(&request, |_| {}) => panic!("{sent:?} without an answer"),
                first = arrived => first,
            };
            std::fs::remove_file(&path).unwrap();
            assert!(first.contains("{\"input\":[1"), "only {first:?}");
        });
    }

    #[test]
    fn a_new_attempt_waits_for_the_read_that_the_last_one_left() {
        run(LIMIT, async {
            let reading = Reading::default();
            let (release, hangs) = std::sync::mpsc::channel::<()>();
            let soon = || Instant::now() + Duration::from_millis(20);
            let left = reading.run(move || {
                let _ = hangs.recv();
                Ok(())
            });
            assert!(timeout_at(soon(), left).await.is_err());
            let (ran, runs) = std::sync::mpsc::channel();
            let next = reading.run(move || Ok(ran.send(())));
            assert!(timeout_at(soon(), next).await.is_err());
            assert!(runs.recv().is_err(), "a second read ran next to the first");
            drop(release);
            assert!(reading.run(|| Ok(())).await.is_ok());
        });
    }

    #[test]
    fn items_of_the_log_go_out_whole_wherever_a_piece_ends() {
        let item = |len: usize| {
            let json = format!("{{\"text\":\"{}\"}}", "ab".repeat(len / 2));
            RawValue::from_string(json).expect("valid JSON")
        };
        let bodies = [2, 2 * BODY_PIECE, 40, 2, 6000, POOLED_PIECE + 9, 300].map(item);
        let records = bodies.iter().cloned().map(Record::Assistant).collect();
        let (_home, history) = history_of(records);
        let logged: Vec<InputItem> = (history.entries().iter())
            .filter_map(|entry| entry.record.item())
            .map(|item| InputItem::Logged {
                slice: history.slice(item),
                kind: None,
            })
            .collect();
        let raw: Vec<InputItem> = bodies.into_iter().map(InputItem::Raw).collect();
        run(LIMIT, async {
            for left in (0..40).chain(LOG_READ_MIN - 8..LOG_READ_MIN + 8) {
                let prefix = vec![b'p'; BODY_PIECE - left];
                let [read, held] = [&logged, &raw].map(|items| Request {
                    prefix: &prefix,
                    items,
                });
                let same = collect_body(&read).await == collect_body(&held).await;
                assert!(same, "{left} bytes left in the first piece");
            }
        });
    }

    #[test]
    fn an_image_streams_from_its_file() {
        let path = std::env::temp_dir().join(format!("cielr-image-{}.png", std::process::id()));
        run(LIMIT, async {
            let prefix = prefix();
            for size in [0, 1, 2, 3, 48_000, POOLED_PIECE * 2 + 1000] {
                let image: Vec<u8> = (0..size).map(|i| (i * 7 % 251) as u8).collect();
                std::fs::write(&path, &image).expect("the image is written");
                let expected = format!("data:image/png;base64,{}", STANDARD.encode(&image));
                for text in [4]
                    .into_iter()
                    .chain((BODY_PIECE - 400..BODY_PIECE).step_by(57))
                {
                    let items = [InputItem::Message {
                        role: Role::User,
                        content: vec![
                            Content::Text("a".repeat(text).into()),
                            Content::Image {
                                path: path.clone(),
                                mime: "image/png",
                            },
                        ],
                    }];
                    let body = collect_body(&Request {
                        prefix: &prefix,
                        items: &items,
                    })
                    .await;
                    let body: Value = serde_json::from_slice(&body).expect("the body is JSON");
                    let url = &body["input"][1]["content"][1]["image_url"];
                    assert!(*url == expected.as_str(), "{size} bytes after {text}");
                }
            }
        });
        let _ = std::fs::remove_file(&path);
    }
}
