//! The lines of a session log. Line 1 is a `Header`. Every later line is one finished item,
//! `{"seq":<n>,"<kind>":<body>}`, read into an `Entry` and written with `Line::encode`.
//!
//! Provider items stay `Box<RawValue>`: the bytes on disk are the bytes the engine wrote, so a
//! request can be written from them unchanged. The one change is that `Line::encode` turns line
//! breaks between tokens into spaces, in the record it writes too. The `History` of a native thread
//! keeps no item. It has a `LogItem` for each, its place in the log.

use std::borrow::Cow;
use std::convert::Infallible;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use memchr::memchr2;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};

#[cfg(target_arch = "x86_64")]
use super::scan;
use super::sum::Sum;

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
    /// The session whose prompt cache a fork reads: the first one in its line of forks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_session: Option<String>,
}

impl Header {
    /// The id the provider finds this thread's cached prompt by.
    pub fn cache_session(&self) -> &str {
        self.cache_session.as_deref().unwrap_or(&self.session_id)
    }
}

/// One finished item of a thread. The engine builds it and passes it to `LogWriter::append`.
/// Bodies typed `Box<RawValue>` are the engine's own JSON: provider items as the provider sent
/// them, or what the engine needs to restore a setting. Stream deltas are never records.
///
/// `B` is what stands for a request item: its JSON, or its `LogItem` in a native thread's `History`.
/// A long thread has thousands of records, each as large as the largest kind, so `Acted`, which is
/// rare, is in a box.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Record<B = Box<RawValue>> {
    /// The exact system prompt and tool list. Written at the first prompt. After a compaction
    /// the rebuilt one is in the compaction's `start`. A resume sends it byte for byte.
    Prefix(B),
    User(B),
    Assistant(B),
    Thinking(B),
    ToolCall(ToolCall<B>),
    ToolResult(ToolResult<B>),
    TurnEnd(TurnEnd),
    /// Starts a new history. Loading keeps the last compaction and what follows it.
    Compaction(Compaction<B>),
    /// A change of model, effort or mode, or the provider item that announces it. A `History`
    /// holds its JSON, which is small and read often.
    Config(Box<RawValue>),
    /// MCP tools the thread was offered after its prefix, such as tools found by `tool_search`.
    ToolsOffered(ToolsOffered<B>),
    /// The instruction blocks a kept message added to what the thread holds.
    Held(Held),
    BackgroundStart(BackgroundStart),
    BackgroundExit(BackgroundExit),
    /// What the user asked for in a kept message, written after its `User` and `Held` records, or
    /// the answers to an `ask_user` call, written when they come.
    Asked(Asked),
    /// The user rejected a call, or allowed that call later.
    Rejection(Rejection),
    /// The Auto reviewer's decision on a call. Its request is never logged.
    Review(Review),
    /// The agent is about to change a file without a review, or a review saw its changes.
    Changed(Changed<B>),
    /// What the Auto reviewer sees of a call that did not run, or that a compaction cut away.
    Acted(Box<Acted>),
    /// A request that did not fit, or a summary request.
    Recovery(Recovery),
    /// Image files that requests leave out from here on, by the names the items hold.
    ImagesLeftOut(Vec<String>),
}

/// A compaction and the whole start of the history after it, in one line. A kill while the
/// line is written leaves a partial last line, which loading ignores, so the old history
/// stays until the new one is complete.
///
/// `start` holds, in request order, every record the thread needs from before the cut:
/// - the rebuilt `Prefix`, with the thread's model and thinking level at the compaction, and
///   one `ToolsOffered` with every offered MCP tool the old prefix did not have,
/// - the summary and the user's own messages from before the tail, as 1 user message,
/// - a new environment item,
/// - a `Config` with the mode, unless it is `ask`,
/// - those of the thread's last `limits::REVIEW_USER_MESSAGES` `Asked` records of prompts, and
///   as many of answers, that come before the tail, as they are, since the Auto reviewer reads
///   the user's words from nothing else. Those of the user's messages next to the summary too,
///   since the next compaction takes them from there,
/// - the latest `Rejection` of each call the user rejected before the tail and had not allowed
///   for the session there, in order, since a rejected call asks the user again,
/// - one `ImagesLeftOut` with every image left out so far, if any,
/// - an `Acted` for each call of the running turn before the tail, up to the
///   `limits::REVIEW_OTHER_ACTIONS` the Auto reviewer still sees,
/// - the latest `Changed` of each file before the tail, in order, since a later command may run a
///   file no review saw,
/// - the kept tail, with the `Held` records of its messages, so the repeat check still sees
///   their blocks, and its `TurnEnd` records without their `used`, which counts the old history.
///   Its `Recovery` records go, since they are about the old history,
/// - the `BackgroundStart` of each background command whose exit the model has not been told of,
///   and its `BackgroundExit` if it ended.
///
/// Never a `Compaction` in `start`. On the Claude route Claude Code keeps the history, so
/// `info` holds the summary, and `start` what cielR's own records need: the `Prefix`, one
/// `Config` with every setting, one `ToolsOffered` with every offered MCP tool, the last `TurnEnd` before the tail, the `Asked` records, and
/// the tail with one `Held` for its messages.
///
/// In memory the records of `start` follow the compaction's entry as entries of their own, with
/// its sequence number, and the compaction keeps an empty `start` (see `History::entries`).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Compaction<B = Box<RawValue>> {
    /// The engine's own JSON about the compaction, such as its id and what started it.
    pub info: Box<RawValue>,
    pub start: Vec<Record<B>>,
}

/// Offered MCP tools: the item that tells the model, and what else a resume needs of them. On the
/// Claude route `item` is a `toolbox::Offers`, and Claude Code tells the model.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ToolsOffered<B = Box<RawValue>> {
    pub item: B,
    /// The namespace and name of each tool that changes nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only: Vec<(String, String)>,
}

/// A tool call as the model made it. Written, and synced when the tool is not read-only,
/// before the tool runs.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall<B = Box<RawValue>> {
    pub call_id: String,
    pub name: String,
    pub item: B,
}

/// A tool's result, written before the next model request. `interrupted` marks the result
/// loading made for a call that had none (see `INTERRUPTED`).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult<B = Box<RawValue>> {
    pub call_id: String,
    pub item: B,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// How the call ended, for a replay on a native route: the item says so only in its text. `None`
    /// on the Claude route, in the log of an older cielR, and with `interrupted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
    /// `ToolOutput::raw_output`, for a replay. The `History` of a native thread leaves it in the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Box<Box<RawValue>>>,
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
    /// When it ended, in milliseconds since 1970, for `list`. An older cielR did not write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<NonZeroU64>,
    /// Set on the Claude route only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ClaudeTurn>,
}

/// Where a turn ended inside Claude Code: what a Claude-route resume or fork needs.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeTurn {
    /// The uuid of the last line of the turn, in that Claude Code session, that a resume or a fork
    /// can start from.
    pub resume_at: String,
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

/// A command that `bash` started in the background, written with the call's result. One without
/// a `BackgroundExit` ran until its cielR process was killed.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundStart {
    /// The task id the model and the client know it by.
    pub command_id: String,
    pub command: String,
}

/// A background command's exit, and whether the model has been told. Written again with
/// `told: true` once it has, which may come before the line with `told: false`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundExit {
    pub command_id: String,
    /// `None` when a signal ended the command, cielR's own included.
    pub exit_code: Option<i32>,
    pub reason: ExitReason,
    pub told: bool,
}

/// Why a background command no longer runs in its thread.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Exited,
    /// By `bash_stop`, `session/close` or the end of the process.
    Stopped,
    /// By `_cielr/background_stop`. The model has to know, or it may start the command again.
    StoppedByUser,
    TimedOut,
    /// Its cielR process was killed before it logged an exit.
    Lost,
    /// It is a command of the thread this one was forked from.
    Forked,
}

impl ExitReason {
    /// What happened to the command, after "The command".
    pub fn describe(self, exit_code: Option<i32>) -> String {
        match (self, exit_code) {
            (ExitReason::Exited, Some(code)) => format!("exited with code {code}"),
            (ExitReason::Exited, None) => "was ended by a signal".to_owned(),
            (ExitReason::Stopped, _) => "was stopped".to_owned(),
            (ExitReason::StoppedByUser, _) => "was stopped by the user".to_owned(),
            (ExitReason::TimedOut, _) => "was stopped at its timeout".to_owned(),
            (ExitReason::Lost, _) => {
                "was lost, because cielR ended while it ran. Nobody knows how far it got, and \
                 a process it started may still run"
                    .to_owned()
            }
            (ExitReason::Forked, _) => {
                "belongs to the thread this one was forked from and does not run here".to_owned()
            }
        }
    }
}

/// What the user said in a prompt, or the answers to an `ask_user` call. The Auto reviewer reads
/// it, and a compaction keeps the user's words from it. The `User` record holds the prompt as the
/// model reads it, with text the user did not type. What the user typed is cut to
/// `limits::ASKED_TYPED_MAX_CHARS`, every other text to `limits::REVIEW_USER_MESSAGE_MAX_CHARS`.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Asked {
    /// Its place among what the client sent, from `arrived` until the log gives it a place after
    /// every record it held when the process took its lock. The records of a thread are not
    /// always in this order: a prompt sent while a form is open is kept after the form's answer.
    #[serde(default, alias = "sent_at")]
    pub order: u64,
    /// The user's own words, a command such as `/fix the parser` as they typed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<String>,
    /// Text that cannot authorize anything: the command or skill a prompt expanded to, or a
    /// message another agent or a scheduled task sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
    /// The thread's first message when another agent, a schedule or a feature sent it, cut to
    /// `limits::ASKED_TYPED_MAX_CHARS`. Only a compaction reads it. It is not the user's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    /// How many images came with a prompt of the user or with `opening`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub images: usize,
    /// The client said that the user gave `answers`. Without it another agent may have.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_user: bool,
    /// The answered questions of one `ask_user` call. A record holds these or a prompt's text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answered>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// The number of the next message the client sent to this process, counted from 1.
pub fn arrived() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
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
/// `L` is what stands for the JSON of `Lines`, as in `Record`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Changed<L = Box<RawValue>> {
    /// The file, symlinks followed.
    #[serde(serialize_with = "as_text")]
    pub path: PathBuf,
    pub state: ChangeState<L>,
}

impl<L> Changed<L> {
    /// The lines the file had before its first unseen change.
    pub fn before(&self) -> Option<&L> {
        match &self.state {
            ChangeState::Unseen { before } => before.as_ref(),
            ChangeState::Seen | ChangeState::Unchanged => None,
        }
    }

    pub fn try_map<M, E>(self, change: impl FnOnce(L) -> Result<M, E>) -> Result<Changed<M>, E> {
        Ok(Changed {
            path: self.path,
            state: self.state.try_map(change)?,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChangeState<L = Box<RawValue>> {
    /// Holds changes no review saw. Written before the first of them, so a crash loses none.
    Unseen {
        /// The lines it had before them. `None` when all of it counts as changed.
        #[serde(skip_serializing_if = "Option::is_none")]
        before: Option<L>,
    },
    /// A review allowed the changes, or the user did when a request named the file.
    Seen,
    /// Holds no unseen change, since the call that was about to make the first one failed.
    Unchanged,
}

impl<L> ChangeState<L> {
    pub fn try_map<M, E>(
        self,
        change: impl FnOnce(L) -> Result<M, E>,
    ) -> Result<ChangeState<M>, E> {
        Ok(match self {
            ChangeState::Unseen { before } => ChangeState::Unseen {
                before: before.map(change).transpose()?,
            },
            ChangeState::Seen => ChangeState::Seen,
            ChangeState::Unchanged => ChangeState::Unchanged,
        })
    }
}

/// The lines of a file as 64-bit hashes: 8 bytes a line in place of its text. In JSON, base64 of
/// their little-endian bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lines(pub Box<[u64]>);

impl Lines {
    pub fn of(text: &str) -> Lines {
        Lines(lines(text.as_bytes()).map(line_hash).collect())
    }

    pub fn from_json(json: &RawValue) -> io::Result<Lines> {
        Ok(serde_json::from_str(json.get())?)
    }

    pub fn to_json(&self) -> Box<RawValue> {
        to_raw_value(self).expect("line hashes always serialize")
    }
}

/// `str::lines`, whose search is slow for the short lines of code.
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = memchr::memchr_iter(b'\n', text).map(|newline| newline + 1);
    let unended = (!text.is_empty() && !text.ends_with(b"\n")).then_some(text.len());
    let mut start = 0;
    ends.chain(unended).map(move |end| {
        let line = &text[std::mem::replace(&mut start, end)..end];
        match line.strip_suffix(b"\n") {
            Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
            None => line,
        }
    })
}

/// Cut from SHA-256, so the agent cannot write a line that passes for one the file had.
fn line_hash(line: &[u8]) -> u64 {
    let digest = ring::digest::digest(&ring::digest::SHA256, line);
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
    File(
        #[cfg_attr(unix, serde(with = "file_subject"))]
        #[cfg_attr(not(unix), serde(serialize_with = "as_text"))]
        PathBuf,
    ),
    /// The command text of a `bash` call.
    Command(String),
    /// Any other call, as its tool's name and its arguments.
    Other(String),
}

#[cfg(unix)]
mod file_subject {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    use base64::Engine as _;

    use super::{BASE64, Deserialize, Deserializer, Path, PathBuf, Serialize, Serializer, de};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum File {
        Text(PathBuf),
        Native { unix: String },
    }

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => File::Native {
                unix: BASE64.encode(path.as_os_str().as_bytes()),
            }
            .serialize(serializer),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        match File::deserialize(deserializer)? {
            File::Text(path) => Ok(path),
            File::Native { unix } => {
                let bytes = BASE64.decode(unix).map_err(de::Error::custom)?;
                Ok(OsString::from_vec(bytes).into())
            }
        }
    }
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

/// What a native route's thread learned while it made room for a request. A compaction that
/// succeeds drops these records.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    /// The provider refused a request to `model` because it does not fit the window. `context` is
    /// its size as cielR counts it.
    Overflow { model: String, context: u64 },
    /// A summary request, written before it goes out, so a thread that crashed asks another way
    /// next, as long as there is one. `request` is a hash of all that sets its answer, and `context` the size of the
    /// thread.
    Summary { request: String, context: u64 },
    /// The provider turned that summary request away before it wrote anything, which costs
    /// nothing, so a later turn may send it again.
    Unpaid { request: String },
    /// The provider read that summary request and gave no summary, such as a refusal. It would
    /// say the same again, so the request never goes out twice.
    Refused { request: String },
    /// The summary that request brought for a part of the history, for the next try when a later
    /// part fails.
    Part { request: String, summary: String },
    /// Every way to ask was used up, some by a broken connection or a stop. Those count as new.
    StartOver,
}

/// A record with its sequence number, as `History` keeps it.
#[derive(Debug, Clone)]
pub struct Entry<B = Box<RawValue>> {
    pub seq: u64,
    pub record: Record<B>,
}

/// What a `History` keeps of each request item: the item's JSON, which the Claude route uses, or a
/// `LogItem`.
pub trait Body: Clone {
    /// Whether the item itself stays in the log.
    const IN_LOG: bool;
    /// `record`, whose items are slices of `line`, a line that starts at `at` in the log.
    fn loaded(record: Record<&RawValue>, line: &[u8], at: u64) -> Record<Self>;
    /// The entry of the line at the start of `log`, which is at `at` in the log, and the line's
    /// length, if there is a faster way than `serde_json` to read it.
    fn scanned(_log: &[u8], _at: u64) -> Option<(Entry<Self>, usize)> {
        None
    }
    /// `record`, whose items are the next ones in `lines`.
    fn appended(record: Record, lines: &mut NewLines<'_>) -> Record<Self>;
    /// The item's JSON. `read` reads it from the log.
    fn json(
        &self,
        read: impl FnOnce(&LogItem) -> io::Result<Box<RawValue>>,
    ) -> io::Result<Box<RawValue>>;
    fn bytes(&self) -> usize;
    /// How many images a message or a tool result holds.
    fn images(&self) -> usize;
}

impl Body for Box<RawValue> {
    const IN_LOG: bool = false;

    fn loaded(record: Record<&RawValue>, _: &[u8], _: u64) -> Record {
        record.map(|_, item| item.to_owned())
    }

    fn appended(record: Record, _: &mut NewLines<'_>) -> Record {
        record
    }

    fn json(
        &self,
        _: impl FnOnce(&LogItem) -> io::Result<Box<RawValue>>,
    ) -> io::Result<Box<RawValue>> {
        Ok(self.clone())
    }

    fn bytes(&self) -> usize {
        self.get().len()
    }

    fn images(&self) -> usize {
        self.get().matches(IMAGE_KEY).count()
    }
}

/// A request item in the `History` of a native thread: where its JSON is in the log, and what the
/// engine asks about it between requests. `History::read` reads it.
#[derive(Debug, Clone)]
pub struct LogItem {
    pub(super) at: u64,
    pub(super) len: u32,
    /// `Sum::of` its JSON.
    pub sum: u64,
    /// The message is an environment item (`prompt::environment`).
    pub environment: bool,
    /// Its record says what it is on route `anthropic` (`is_known`).
    pub known: bool,
    /// It has an `IMAGE_KEY`, so a request takes it apart.
    pub image_key: bool,
    /// The image files a message or a tool result names, in order, or `None` without any.
    images: Option<Box<Box<[String]>>>,
}

impl LogItem {
    fn new(of: Of<'_>, item: &str, at: u64) -> LogItem {
        let image_key = matches!(of, Of::Message | Of::Result(_)) && item.contains(IMAGE_KEY);
        LogItem {
            environment: of == Of::Message && is_environment(item),
            image_key,
            images: (image_key.then(|| image_names(item)))
                .filter(|names| !names.is_empty())
                .map(|names| Box::new(names.into())),
            ..LogItem::plain(of, item.as_bytes(), at)
        }
    }

    pub fn image_files(&self) -> &[String] {
        self.images.as_deref().map_or(&[], |names| names)
    }

    /// An item none of whose strings `is_telling`.
    fn plain(of: Of<'_>, item: &[u8], at: u64) -> LogItem {
        LogItem {
            at,
            len: item.len().try_into().expect("no line of a log is longer"),
            sum: Sum::of(item),
            environment: false,
            known: is_known(of, item),
            image_key: false,
            images: None,
        }
    }
}

/// Where `item`, a slice of `log`, starts in it.
fn offset(item: &[u8], log: &[u8]) -> u64 {
    (item.as_ptr().addr() - log.as_ptr().addr()) as u64
}

impl Body for LogItem {
    const IN_LOG: bool = true;

    fn loaded(record: Record<&RawValue>, line: &[u8], at: u64) -> Record<LogItem> {
        without_output(record).map(|of, item| {
            let item = item.get();
            LogItem::new(of, item, at + offset(item.as_bytes(), line))
        })
    }

    #[cfg(target_arch = "x86_64")]
    fn scanned(log: &[u8], at: u64) -> Option<(Entry<LogItem>, usize)> {
        let (Entry { seq, record }, len) = scan::entry(log)?;
        let record = record.map(|of, scan::Item { json, telling }| {
            let at = at + offset(json, log);
            match str::from_utf8(json) {
                Ok(item) if telling => LogItem::new(of, item, at),
                _ => LogItem::plain(of, json, at),
            }
        });
        Some((Entry { seq, record }, len))
    }

    fn appended(record: Record, lines: &mut NewLines<'_>) -> Record<LogItem> {
        without_output(record).map(|of, item| LogItem::new(of, item.get(), lines.find(item.get())))
    }

    fn json(
        &self,
        read: impl FnOnce(&LogItem) -> io::Result<Box<RawValue>>,
    ) -> io::Result<Box<RawValue>> {
        read(self)
    }

    fn bytes(&self) -> usize {
        self.len as usize
    }

    fn images(&self) -> usize {
        self.image_files().len()
    }
}

const _: () = assert!(size_of::<Entry<LogItem>>() <= 128);

/// Lines just written to the log, to find the places of their items in the order they have them.
pub struct NewLines<'l> {
    bytes: &'l [u8],
    /// Where the bytes not searched yet start, and their place in the log.
    next: usize,
    at: u64,
}

impl<'l> NewLines<'l> {
    pub(super) fn new(bytes: &'l [u8], at: u64) -> NewLines<'l> {
        NewLines { bytes, next: 0, at }
    }

    /// The place of the next `item`. Only the few bytes between two items come before it.
    fn find(&mut self, item: &str) -> u64 {
        let start = (self.next..self.bytes.len())
            .find(|start| starts_with(&self.bytes[*start..], item.as_bytes()))
            .expect("the lines hold the items of their records");
        self.next = start + item.len();
        self.at + start as u64
    }
}

/// `<[u8]>::starts_with` in steps of 16 bytes. That one calls the C library's `memcmp`, and zig's takes
/// 1 byte at a time, which is slow for the result of a tool.
fn starts_with(bytes: &[u8], start: &[u8]) -> bool {
    let Some(bytes) = bytes.get(..start.len()) else {
        return false;
    };
    let ((bytes, bytes_end), (start, start_end)) = (bytes.as_chunks::<16>(), start.as_chunks());
    bytes.iter().zip(start).all(|(a, b)| a == b) && bytes_end == start_end
}

/// What a request item is part of.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Of<'r> {
    Message,
    /// Text or thinking of the model, or a part of its answer that cielR does not act on.
    Answer,
    /// With the id its record has.
    Call(&'r str),
    Result(&'r str),
    Offer,
    Prefix,
    /// The `Lines` of a changed file.
    Lines,
}

/// In the JSON of a message or a tool result, these quotes unescaped can only be the key of an
/// image. An MCP tool's schema may have a parameter of that name.
pub const IMAGE_KEY: &str = "\"blob\":";

/// A message or a tool result of a native route.
#[derive(Deserialize)]
struct Stored<'a> {
    #[serde(default, borrow)]
    role: Cow<'a, str>,
    #[serde(borrow, alias = "output")]
    content: Vec<StoredPart<'a>>,
}

#[derive(Deserialize)]
struct StoredPart<'a> {
    #[serde(default, borrow)]
    text: Cow<'a, str>,
    #[serde(default)]
    blob: Option<String>,
}

/// Whether a string in an item, as it is in the JSON, may be what `is_environment` or an `IMAGE_KEY`
/// needs. No item without such a string has one.
#[cfg(target_arch = "x86_64")]
pub(super) fn is_telling(string: &[u8]) -> bool {
    string.ends_with(b"blob") || string.ends_with(b"developer")
}

/// The image files a message or a tool result names, in order.
pub fn image_names(item: &str) -> Vec<String> {
    let stored = serde_json::from_str::<Stored>(item);
    let parts = stored.map(|stored| stored.content).unwrap_or_default();
    parts.into_iter().filter_map(|part| part.blob).collect()
}

/// Whether a message is an environment item (`prompt::environment`).
pub fn is_environment(message: &str) -> bool {
    const START: &str = "<environment>";
    // These quotes unescaped cannot be inside a text.
    message.contains("\"developer\"")
        && serde_json::from_str::<Stored>(message).is_ok_and(|message| {
            let first = message.content.first();
            message.role == "developer" && first.is_some_and(|part| part.text.starts_with(START))
        })
}

/// Whether an item starts as cielR and the Anthropic API write it, with the type and the id its
/// record stands for. Any other one, such as a tool search or one that something changed, has to be
/// read to know what it is.
fn is_known(of: Of<'_>, item: &[u8]) -> bool {
    let has_id = |start: &str, id: &str| {
        let rest = item.strip_prefix(start.as_bytes());
        let rest = rest.and_then(|rest| rest.strip_prefix(id.as_bytes()));
        rest.is_some_and(|rest| rest.starts_with(b"\""))
    };
    match of {
        Of::Message => item.starts_with(br#"{"type":"message","#),
        Of::Answer => [
            r#"{"type":"text","#,
            r#"{"type":"thinking","#,
            r#"{"type":"redacted_thinking","#,
        ]
        .iter()
        .any(|start| item.starts_with(start.as_bytes())),
        Of::Call(id) => has_id(r#"{"type":"tool_use","id":""#, id),
        Of::Result(id) => has_id(r#"{"type":"function_call_output","call_id":""#, id),
        Of::Offer => item.starts_with(br#"{"type":"additional_tools","#),
        Of::Prefix | Of::Lines => false,
    }
}

impl<B> Record<B> {
    /// The request item of a record that is one. A `config` record holds its own, and a `prefix`
    /// record is the front of every request.
    pub fn item(&self) -> Option<&B> {
        match self {
            Record::User(item) | Record::Assistant(item) | Record::Thinking(item) => Some(item),
            Record::ToolsOffered(offered) => Some(&offered.item),
            Record::ToolCall(call) => Some(&call.item),
            Record::ToolResult(result) => Some(&result.item),
            Record::Prefix(_)
            | Record::Config(_)
            | Record::TurnEnd(_)
            | Record::Compaction(_)
            | Record::Held(_)
            | Record::BackgroundStart(_)
            | Record::BackgroundExit(_)
            | Record::Asked(_)
            | Record::Rejection(_)
            | Record::Review(_)
            | Record::Changed(_)
            | Record::Acted(_)
            | Record::Recovery(_)
            | Record::ImagesLeftOut(_) => None,
        }
    }

    /// The record with each of its request items changed, in the order the log has them.
    pub fn map<C>(self, mut change: impl FnMut(Of<'_>, B) -> C) -> Record<C> {
        let Ok(record) = self.try_map(&mut |of, item| Ok::<_, Infallible>(change(of, item)));
        record
    }

    pub(super) fn try_map<C, E>(
        self,
        change: &mut impl FnMut(Of<'_>, B) -> Result<C, E>,
    ) -> Result<Record<C>, E> {
        Ok(match self {
            Record::User(item) => Record::User(change(Of::Message, item)?),
            Record::Assistant(item) => Record::Assistant(change(Of::Answer, item)?),
            Record::Thinking(item) => Record::Thinking(change(Of::Answer, item)?),
            Record::ToolCall(call) => Record::ToolCall(ToolCall {
                item: change(Of::Call(&call.call_id), call.item)?,
                call_id: call.call_id,
                name: call.name,
            }),
            Record::ToolResult(result) => Record::ToolResult(ToolResult {
                item: change(Of::Result(&result.call_id), result.item)?,
                call_id: result.call_id,
                interrupted: result.interrupted,
                failed: result.failed,
                raw_output: result.raw_output,
            }),
            Record::ToolsOffered(offered) => Record::ToolsOffered(ToolsOffered {
                item: change(Of::Offer, offered.item)?,
                read_only: offered.read_only,
            }),
            Record::Compaction(compaction) => Record::Compaction(Compaction {
                info: compaction.info,
                start: (compaction.start.into_iter())
                    .map(|record| record.try_map(change))
                    .collect::<Result<_, E>>()?,
            }),
            Record::Prefix(body) => Record::Prefix(change(Of::Prefix, body)?),
            Record::Config(body) => Record::Config(body),
            Record::TurnEnd(end) => Record::TurnEnd(end),
            Record::Held(held) => Record::Held(held),
            Record::BackgroundStart(start) => Record::BackgroundStart(start),
            Record::BackgroundExit(exit) => Record::BackgroundExit(exit),
            Record::Asked(asked) => Record::Asked(asked),
            Record::Rejection(rejection) => Record::Rejection(rejection),
            Record::Review(review) => Record::Review(review),
            Record::Changed(changed) => {
                Record::Changed(changed.try_map(|lines| change(Of::Lines, lines))?)
            }
            Record::Acted(acted) => Record::Acted(acted),
            Record::Recovery(recovery) => Record::Recovery(recovery),
            Record::ImagesLeftOut(names) => Record::ImagesLeftOut(names),
        })
    }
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
            | Record::Config(body) => one_line(body),
            Record::ToolsOffered(offered) => one_line(&mut offered.item),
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
            | Record::BackgroundStart(_)
            | Record::BackgroundExit(_)
            | Record::Asked(_)
            | Record::Rejection(_)
            | Record::Review(_)
            | Record::Changed(_)
            | Record::Acted(_)
            | Record::Recovery(_)
            | Record::ImagesLeftOut(_) => {}
        }
    }
}

fn one_line(body: &mut Box<RawValue>) {
    if memchr2(b'\n', b'\r', body.get().as_bytes()).is_some() {
        let text = body.get().replace(['\n', '\r'], " ");
        *body = RawValue::from_string(text).expect("whitespace between tokens stays valid JSON");
    }
}

/// What a log line is, read without its body: `{"seq":<n>,"<kind>":...}`. Loading and forking
/// read every line this way and read a whole `Entry` only from the lines they keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Peek {
    pub seq: u64,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Compaction,
    TurnEnd,
    Config,
    Changed,
    Other,
}

fn without_output<B>(mut record: Record<B>) -> Record<B> {
    if let Record::ToolResult(result) = &mut record {
        result.raw_output = None;
    }
    record
}

/// `TurnEnd::at` of the `turn_end` record `line`.
pub(super) fn ended_at(line: &[u8]) -> Option<u64> {
    let entry: Entry<&RawValue> = serde_json::from_slice(line).ok()?;
    match entry.record {
        Record::TurnEnd(end) => end.at.map(NonZeroU64::get),
        _ => None,
    }
}

/// The time for `TurnEnd::at`. 0 before 1970.
pub fn milliseconds(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    since.as_millis() as u64
}

/// The kind of a line from its start alone, which leaves the body unchecked. `None` when the line
/// does not start as `Line::encode` writes it.
pub(super) fn start_kind(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"{\"seq\":")?;
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit());
    let kind = rest[digits.count()..].strip_prefix(b",\"")?;
    let end = (kind.iter()).position(|byte| matches!(byte, b'"' | b'\\'))?;
    (kind[end] == b'"').then(|| &kind[..end])
}

/// Whether this version has the kind of `line`, a line that `Peek` reads but `Entry` does not.
pub(super) fn is_known_kind(line: &[u8]) -> bool {
    // serde has no list of the kinds, but it reads the kind before the body.
    match serde_json::from_slice::<Entry<&RawValue>>(line) {
        Ok(_) => true,
        Err(error) => !error.to_string().starts_with("unknown variant"),
    }
}

impl Peek {
    /// What the line at the start of `log` is, and its length, if there is a faster way than
    /// `serde_json` to read it.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn scanned(log: &[u8]) -> Option<(Peek, usize)> {
        scan::peek(log)
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub(super) fn scanned(_log: &[u8]) -> Option<(Peek, usize)> {
        None
    }
}

impl Kind {
    pub(super) fn of(key: &str) -> Kind {
        match key {
            "compaction" => Kind::Compaction,
            "turn_end" => Kind::TurnEnd,
            "config" => Kind::Config,
            "changed" => Kind::Changed,
            _ => Kind::Other,
        }
    }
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
                Ok(Peek {
                    seq,
                    kind: Kind::of(kind),
                })
            }
        }

        deserializer.deserialize_map(PeekVisitor)
    }
}

/// Reads `{"seq":<n>,"<kind>":<body>}` with `seq` first. The record is read straight from the
/// line's map, so its raw bodies keep their bytes. A derived reader would buffer them.
impl<'de, B: Deserialize<'de>> Deserialize<'de> for Entry<B> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor<B>(PhantomData<B>);

        impl<'de, B: Deserialize<'de>> Visitor<'de> for EntryVisitor<B> {
            type Value = Entry<B>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"{"seq":<n>,"<kind>":<body>}"#)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry<B>, A::Error> {
                if map.next_key::<&str>()? != Some("seq") {
                    return Err(de::Error::missing_field("seq"));
                }
                let seq = map.next_value()?;
                let record = Record::deserialize(MapAccessDeserializer::new(map))?;
                Ok(Entry { seq, record })
            }
        }

        deserializer.deserialize_map(EntryVisitor(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::starts_with;

    #[test]
    fn starts_with_says_what_the_one_of_slices_says() {
        let bytes: Vec<u8> = (0..50).collect();
        for len in 0..=bytes.len() {
            let start = &bytes[..len];
            assert!(starts_with(&bytes, start) && starts_with(start, start));
            assert!(!starts_with(start, &bytes[..=len.min(49)]) || len == 50);
            for at in 0..len {
                let mut other = start.to_vec();
                other[at] ^= 1;
                assert!(!starts_with(&bytes, &other), "byte {at} of {len}");
            }
        }
    }
}
