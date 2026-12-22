//! The lines of a session log. Line 1 is a `Header`. Every later line is one finished item,
//! `{"seq":<n>,"<kind>":<body>}`, read into an `Entry` and written with `Line::encode`.
//!
//! Provider items stay `Box<RawValue>`: the bytes on disk are the bytes in memory and the bytes
//! a resume reads back, so a request can be written from them unchanged. The one change is
//! that `Line::encode` turns line breaks between tokens into spaces, in the record it writes
//! too.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

/// Version of the log format, in every header. A log with another version fails to load.
pub const LOG_VERSION: u32 = 1;

/// The text of the result a tool call gets when the log holds no result for it: cielR stopped
/// while the tool ran, so nobody knows what the tool did.
pub const INTERRUPTED: &str = "interrupted, outcome unknown";

/// Line 1 of a log. Written once, by `History::create` or `fork`, through a temp file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Header {
    pub version: u32,
    pub session_id: String,
    /// The cwd as Ciel sent it.
    pub cwd: String,
    pub route: String,
    /// The sign-in registration the thread was made under, on routes that have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<String>,
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// One finished item of a thread. The engine builds it and passes it to `LogWriter::append`.
/// Bodies typed `Box<RawValue>` are the engine's own JSON: provider items as the provider sent
/// them, or what the engine needs to restore a setting. Stream deltas are never records.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Record {
    /// The exact system prompt and tool list. Written at the first prompt. After a compaction
    /// the rebuilt one is in the compaction's `start`. A resume sends it byte for byte.
    Prefix(Box<RawValue>),
    User(Box<RawValue>),
    Assistant(Box<RawValue>),
    Thinking(Box<RawValue>),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    TurnEnd(TurnEnd),
    /// Starts a new history. Loading keeps the last compaction and what follows it.
    Compaction(Compaction),
    /// A change of model, effort or mode, and the provider item that announces it, if any.
    Config(Box<RawValue>),
    /// Tools the thread was offered after its prefix, such as tools found by `tool_search`.
    ToolsOffered(Box<RawValue>),
    /// The instruction blocks a kept message added to what the thread holds.
    Held(Held),
    BackgroundExit(BackgroundExit),
    /// What the user asked for in a kept message, written after its `User` and `Held` records, or
    /// the answers to an `ask_user` call, written when they come.
    Asked(Asked),
    /// The user rejected a call, or allowed that call later.
    Rejection(Rejection),
    /// The Auto reviewer's decision on a call. Its request is never logged.
    Review(Review),
    /// The agent is about to change a file without a review, or a review saw its changes.
    Changed(Changed),
    /// What the Auto reviewer sees of a call that did not run, or that a compaction cut away.
    Acted(Acted),
}

/// A compaction and the whole start of the history after it, in one line. A kill while the
/// line is written leaves a partial last line, which loading ignores, so the old history
/// stays until the new one is complete.
///
/// `start` holds, in request order, every record the thread needs from before the cut:
/// - the rebuilt `Prefix`, with the thread's model and thinking level at the compaction, and
///   one `ToolsOffered` with every found tool the thread offered,
/// - the summary, as a user message,
/// - a new environment item,
/// - a `Config` with the mode, unless it is `ask`,
/// - those of the thread's last `limits::REVIEW_USER_MESSAGES` `Asked` records of prompts, and
///   as many of answers, that come before the tail, as they are, since the Auto reviewer reads
///   the user's words from nothing else,
/// - the latest `Rejection` of each call the user rejected before the tail and had not allowed
///   for the session there, in order, since a rejected call asks the user again,
/// - an `Acted` for each call of the running turn before the tail, up to the
///   `limits::REVIEW_OTHER_ACTIONS` the Auto reviewer still sees,
/// - the latest `Changed` of each file before the tail, in order, since a later command may run a
///   file no review saw,
/// - the kept tail, with the `Held` records of its messages, so the repeat check still sees
///   their blocks, and its `TurnEnd` records without their `used`, which counts the old history,
/// - a `BackgroundExit` with `told: false` for each exit the model has not been told of yet.
///
/// Never a `Compaction` in `start`. On the Claude route Claude Code keeps the history, and
/// `start` holds only what cielR's own records need. In memory the records of `start` follow
/// the compaction's entry as entries of their own, with its sequence number, and the
/// compaction keeps an empty `start` (see `History::entries`).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Compaction {
    /// The engine's own JSON about the compaction, such as its id and what started it.
    pub info: Box<RawValue>,
    pub start: Vec<Record>,
}

/// A tool call as the model made it. Written, and synced when the tool is not read-only,
/// before the tool runs.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub item: Box<RawValue>,
}

/// A tool's result, written before the next model request. `interrupted` marks the result
/// loading made for a call that had none (see `INTERRUPTED`).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub call_id: String,
    pub item: Box<RawValue>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
}

/// The end of a turn, with its contract turn id. A fork names one to start from.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TurnEnd {
    pub turn_id: String,
    /// The tokens in the context window after the turn's last model request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    /// The sequence number of the last record `used` counts, on native routes. A turn can end
    /// with records its last model request did not hold, such as tool results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_seq: Option<u64>,
    /// The context size at which the thread's last summary failed, on native routes, so a
    /// resume waits as long before it pays for another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_failed: Option<u64>,
    /// Set on the Claude route only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ClaudeTurn>,
}

/// Where a turn ended inside Claude Code: what a Claude-route resume or fork needs.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeTurn {
    /// The uuid of the turn's last `assistant` line.
    pub last_assistant_uuid: String,
    pub claude_session_id: String,
}

/// Instruction blocks of a kept message, by tag name and a hash of the whole block.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Held {
    pub blocks: Vec<HeldBlock>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HeldBlock {
    pub name: String,
    pub hash: String,
}

/// A background command's exit, and whether the model has been told. Written again with
/// `told: true` once it has.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundExit {
    pub command_id: String,
    /// `None` when cielR killed the command.
    pub exit_code: Option<i32>,
    pub told: bool,
}

/// The part of a prompt the Auto reviewer reads, or the answers to an `ask_user` call,
/// each text cut to `limits::REVIEW_USER_MESSAGE_MAX_CHARS`. The `User` record holds the prompt as
/// the model reads it, with text the user did not type, so the reviewer never reads that.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Asked {
    /// When the client sent it (`sent_now`). The records of a thread are not always in this
    /// order: a prompt sent while a form is open is kept after the form's answer.
    #[serde(default)]
    pub sent_at: u64,
    /// The user's own words, a command such as `/fix the parser` as they typed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
    /// Text that cannot authorize anything: the command or skill a prompt expanded to, or a
    /// message another agent or a scheduled task sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
    /// The client said that the user gave `answers`. Without it another agent may have.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_user: bool,
    /// The answered questions of one `ask_user` call. A record holds these or a prompt's text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answered>,
}

/// The last time `sent_now` gave, or read from a log.
static LAST_SENT: AtomicU64 = AtomicU64::new(0);

/// The time in milliseconds since 1970, or just after the last one given or read when the clock
/// is not past that. So 2 messages of one read keep their order, and a clock set back does not
/// put a new message before the thread's old ones.
pub fn sent_now() -> u64 {
    let now = (SystemTime::now().duration_since(UNIX_EPOCH)).map_or(0, |d| d.as_millis() as u64);
    let next = |last: u64| now.max(last.saturating_add(1));
    let last = LAST_SENT.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
        Some(next(last))
    });
    next(last.unwrap_or_else(|last| last))
}

/// Makes every later `sent_now` come after `sent_at`.
pub fn later_than(sent_at: u64) {
    LAST_SENT.fetch_max(sent_at, Ordering::Relaxed);
}

/// A question the model asked and how it was answered. The model wrote `question` and
/// `options`, and `typed` is what the user, or another agent that answered for them, wrote.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub question: String,
    /// One, or several where the question takes several.
    pub answers: Vec<Answer>,
}

/// One answer: `typed`, or one of `options` by the label the user saw. The client gives only an
/// option's value. When that fits several options, or an option and typed text, the answer
/// holds each it can be.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// What the user answered about one call, for later calls that match `subject`. The latest one
/// about a subject counts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Rejection {
    pub subject: Subject,
    /// The user allowed the call for the session, which ends its rejection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    /// The user allowed the call once since. The same call still asks the user again, but the
    /// reviewer no longer takes the action for an unwanted one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allowed_once: bool,
}

/// A call as the Auto reviewer sees it among the turn's other actions.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Acted {
    pub call_id: String,
    pub name: String,
    /// The arguments the tool read, cut to `limits::REVIEW_OTHER_ACTION_MAX_CHARS`.
    pub arguments: String,
    /// The user or the mode refused the call, so it did not run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rejected: bool,
}

/// What the Auto reviewer knows of a file that the agent changed with `write` or `edit`. The
/// latest one about a path counts. A file without one was changed by nobody, or with an approval.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Changed {
    /// The file, symlinks followed.
    #[serde(serialize_with = "as_text")]
    pub path: PathBuf,
    pub state: ChangeState,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum ChangeState {
    /// Holds changes no review saw. Written before the first of them, so a crash loses none.
    Unseen {
        /// The lines it had before them. `None` when all of it counts as changed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Lines>,
    },
    /// A review, or the user, allowed the content with this SHA-256.
    Seen { hash: String },
}

/// The different lines of a file, as sorted 64-bit hashes: 8 bytes a line in place of its text.
/// In JSON, base64 of their little-endian bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lines(Box<[u64]>);

impl Lines {
    pub fn of(text: &str) -> Lines {
        let mut lines: Vec<u64> = text.lines().map(line_hash).collect();
        lines.sort_unstable();
        lines.dedup();
        Lines(lines.into())
    }

    pub fn contains(&self, line: &str) -> bool {
        self.0.binary_search(&line_hash(line)).is_ok()
    }

    /// How many of these lines `other` does not have.
    pub fn missing_from(&self, other: &Lines) -> usize {
        let missing = |line: &&u64| other.0.binary_search(line).is_err();
        self.0.iter().filter(missing).count()
    }
}

/// Cut from SHA-256, so the agent cannot write a line that passes for one the file had.
fn line_hash(line: &str) -> u64 {
    let digest = ring::digest::digest(&ring::digest::SHA256, line.as_bytes());
    let (first, _) = digest.as_ref().split_first_chunk().expect("32 bytes");
    u64::from_le_bytes(*first)
}

impl Serialize for Lines {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes: Vec<u8> = self.0.iter().flat_map(|line| line.to_le_bytes()).collect();
        serializer.serialize_str(&BASE64.encode(bytes))
    }
}

impl<'de> Deserialize<'de> for Lines {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Lines, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = BASE64.decode(text).map_err(de::Error::custom)?;
        let (lines, _) = bytes.as_chunks();
        Ok(Lines(
            lines.iter().map(|line| u64::from_le_bytes(*line)).collect(),
        ))
    }
}

/// What a later call must match for the user's answer to an earlier one to count.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    /// The file a `write` or `edit` lands in, symlinks followed.
    File(#[serde(serialize_with = "as_text")] PathBuf),
    /// The command text of a `bash` call.
    Command(String),
    /// Any other call, as its tool's name and its arguments.
    Other(String),
}

/// A log line is UTF-8, so a path that is not loses the bytes that are not.
fn as_text<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub call_id: String,
    pub decision: ReviewDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How long the review's 1 request took, so a live check can report what a review adds.
    #[serde(default)]
    pub ms: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Allow,
    Block,
}

/// A record with its sequence number, as loading reads it and `History` keeps it.
#[derive(Debug)]
pub struct Entry {
    pub seq: u64,
    pub record: Record,
}

/// One encoded log line, newline included.
pub struct Line(pub(super) Vec<u8>);

impl Line {
    /// Writes `{"seq":<seq>,"<kind>":<body>}` and a newline. First it turns the line breaks of
    /// the record's raw bodies into spaces, in `record` itself, so the log stays one record per
    /// line and memory holds the bytes the log does. Valid JSON holds a raw line break only as
    /// whitespace between tokens, and serde escapes the ones in strings.
    pub(super) fn encode(seq: u64, record: &mut Record) -> Line {
        record.flatten_line_breaks();
        let mut bytes = format!("{{\"seq\":{seq}").into_bytes();
        let brace = bytes.len();
        serde_json::to_writer(&mut bytes, &*record).expect("a record always serializes");
        bytes[brace] = b',';
        bytes.push(b'\n');
        Line(bytes)
    }

    /// Writes a header line.
    pub(super) fn header(header: &Header) -> Line {
        let mut bytes = serde_json::to_vec(header).expect("a header always serializes");
        bytes.push(b'\n');
        Line(bytes)
    }
}

impl Record {
    /// Turns the line breaks in every raw body into spaces.
    fn flatten_line_breaks(&mut self) {
        match self {
            Record::Prefix(body)
            | Record::User(body)
            | Record::Assistant(body)
            | Record::Thinking(body)
            | Record::Config(body)
            | Record::ToolsOffered(body) => one_line(body),
            Record::ToolCall(call) => one_line(&mut call.item),
            Record::ToolResult(result) => one_line(&mut result.item),
            Record::Compaction(compaction) => {
                one_line(&mut compaction.info);
                compaction
                    .start
                    .iter_mut()
                    .for_each(Record::flatten_line_breaks);
            }
            Record::TurnEnd(_)
            | Record::Held(_)
            | Record::BackgroundExit(_)
            | Record::Asked(_)
            | Record::Rejection(_)
            | Record::Review(_)
            | Record::Changed(_)
            | Record::Acted(_) => {}
        }
    }
}

fn one_line(body: &mut Box<RawValue>) {
    if body.get().contains(['\n', '\r']) {
        let text = body.get().replace(['\n', '\r'], " ");
        *body = RawValue::from_string(text).expect("whitespace between tokens stays valid JSON");
    }
}

/// What a log line is, read without its body: `{"seq":<n>,"<kind>":...}`. Loading and forking
/// read every line this way and read a whole `Entry` only from the lines they keep.
#[derive(Debug, Clone, Copy)]
pub(super) struct Peek {
    pub seq: u64,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Compaction,
    TurnEnd,
    Changed,
    Other,
}

impl<'de> Deserialize<'de> for Peek {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PeekVisitor;

        impl<'de> Visitor<'de> for PeekVisitor {
            type Value = Peek;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"{"seq":<n>,"<kind>":<body>}"#)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Peek, A::Error> {
                if map.next_key::<&str>()? != Some("seq") {
                    return Err(de::Error::missing_field("seq"));
                }
                let seq = map.next_value()?;
                let Some(kind) = map.next_key::<&str>()? else {
                    return Err(de::Error::missing_field("<kind>"));
                };
                map.next_value::<de::IgnoredAny>()?;
                let kind = match kind {
                    "compaction" => Kind::Compaction,
                    "turn_end" => Kind::TurnEnd,
                    "changed" => Kind::Changed,
                    _ => Kind::Other,
                };
                Ok(Peek { seq, kind })
            }
        }

        deserializer.deserialize_map(PeekVisitor)
    }
}

/// Reads `{"seq":<n>,"<kind>":<body>}` with `seq` first. The record is read straight from the
/// line's map, so its raw bodies keep their bytes. A derived reader would buffer them.
impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = Entry;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"{"seq":<n>,"<kind>":<body>}"#)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry, A::Error> {
                if map.next_key::<&str>()? != Some("seq") {
                    return Err(de::Error::missing_field("seq"));
                }
                let seq = map.next_value()?;
                let record = Record::deserialize(MapAccessDeserializer::new(map))?;
                Ok(Entry { seq, record })
            }
        }

        deserializer.deserialize_map(EntryVisitor)
    }
}
