//! The lines of a session log. Line 1 is a `Header`. Every later line is one finished item,
//! `{"seq":<n>,"<kind>":<body>}`, read into an `Entry` and written with `Line::encode`.
//!
//! Provider items stay `Box<RawValue>`: the bytes the engine pushed are the bytes on disk, and
//! the bytes a resume reads back, so a request can be written from them unchanged.

use std::fmt;

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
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

/// One finished item of a thread. The engine builds it and passes it to `History::push`.
/// Bodies typed `Box<RawValue>` are the engine's own JSON: provider items as the provider sent
/// them, or what the engine needs to restore a setting. Stream deltas are never records.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Record {
    /// The exact system prompt and tool list. Written at the first prompt and again after each
    /// compaction. A resume sends it byte for byte.
    Prefix(Box<RawValue>),
    User(Box<RawValue>),
    Assistant(Box<RawValue>),
    Thinking(Box<RawValue>),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    TurnEnd(TurnEnd),
    /// Starts a new history. Loading keeps this line and what follows it, so the engine writes
    /// the rebuilt prefix, the offered tools, the summary, the settings and the kept tail after
    /// it, in request order.
    Compaction(Box<RawValue>),
    /// A change of model, effort or mode, and the provider item that announces it, if any.
    Config(Box<RawValue>),
    /// Tools the thread was offered after its prefix, such as tools found by `tool_search`.
    ToolsOffered(Box<RawValue>),
    /// The instruction blocks a kept message added to what the thread holds.
    Held(Held),
    BackgroundExit(BackgroundExit),
    /// The Auto reviewer's decision on a call. Its request is never logged.
    Review(Review),
}

/// A tool call as the model made it. Written, and synced when the tool is not read-only,
/// before the tool runs.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub item: Box<RawValue>,
}

/// A tool's result, written before the next model request. `interrupted` marks the result
/// loading made for a call that had none (see `INTERRUPTED`).
#[derive(Serialize, Deserialize, Debug)]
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
#[derive(Serialize, Deserialize, Debug)]
pub struct Held {
    pub blocks: Vec<HeldBlock>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct HeldBlock {
    pub name: String,
    pub hash: String,
}

/// A background command's exit, and whether the model has been told. Written again with
/// `told: true` once it has.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundExit {
    pub command_id: String,
    /// `None` when cielR killed the command.
    pub exit_code: Option<i32>,
    pub told: bool,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub call_id: String,
    pub decision: ReviewDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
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

/// One encoded log line, newline included. `History::push` makes it and `LogWriter::write`
/// writes it.
pub struct Line(pub(super) Vec<u8>);

impl Line {
    /// Writes `{"seq":<seq>,"<kind>":<body>}` and a newline. A raw body could only hold a line
    /// break as whitespace between tokens, so line breaks become spaces and the log stays one
    /// record per line.
    pub(super) fn encode(seq: u64, record: &Record) -> Line {
        let mut bytes = format!("{{\"seq\":{seq}").into_bytes();
        let brace = bytes.len();
        serde_json::to_writer(&mut bytes, record).expect("a record always serializes");
        bytes[brace] = b',';
        for byte in &mut bytes[brace..] {
            if matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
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
