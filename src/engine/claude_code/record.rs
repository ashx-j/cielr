//! What a Claude thread's session log holds. Claude Code keeps the model's history in a
//! transcript of its own, so the log holds what cielR needs to start it again: the thread's
//! prefix and settings, its Claude Code session, and the messages and calls. Those go to the
//! model only when Claude Code lost the transcript (`recovered`), so a call's result says how
//! it ended and not what it printed.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::approvals::Mode;
use crate::engine::{Part, Settings};
use crate::identity::DISPLAY_NAME;
use crate::limits::CLAUDE_RECOVERED_MAX_BYTES;
use crate::session::history::History;
use crate::session::record::{INTERRUPTED, Record, ToolCall, ToolResult};

/// The `prefix` record: what every start of Claude Code gives it.
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Prefix {
    pub system_prompt: String,
    /// The `tools/list` result with cielR's own tools.
    pub tools: Box<RawValue>,
}

/// A `config` record: the settings that changed.
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<Mode>,
    /// The thread runs in this Claude Code session from here on.
    #[serde(skip_serializing_if = "Option::is_none")]
    claude_session: Option<String>,
}

/// The settings and the Claude Code session a thread's log holds.
#[derive(Clone, Debug, Default)]
pub struct Logged {
    /// `None` before the first prompt.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Mode,
    pub claude_session: Option<String>,
    /// The uuid of the last `assistant` line of the thread's last finished turn, in that
    /// session.
    pub last_assistant: Option<String>,
}

impl Logged {
    pub fn read(history: &History) -> Logged {
        let mut logged = Logged::default();
        for entry in history.entries() {
            match &entry.record {
                Record::Config(body) => {
                    let config: Config = serde_json::from_str(body.get()).unwrap_or_default();
                    logged.model = config.model.or(logged.model);
                    logged.effort = config.effort.or(logged.effort);
                    logged.mode = config.mode.unwrap_or(logged.mode);
                    if config.claude_session.is_some() {
                        logged.claude_session = config.claude_session;
                        logged.last_assistant = None;
                    }
                }
                Record::TurnEnd(end) => {
                    if let Some(claude) = &end.claude {
                        logged.last_assistant = Some(claude.last_assistant_uuid.clone());
                    }
                }
                _ => {}
            }
        }
        logged
    }

    /// The `config` record of what `want` changed, if anything, and marks it logged.
    pub fn change(&mut self, want: &Settings) -> Option<Record> {
        let config = Config {
            model: (self.model.as_ref() != Some(&want.model)).then(|| want.model.clone()),
            effort: want.effort.clone().filter(|_| self.effort != want.effort),
            mode: (self.mode != want.mode).then_some(want.mode),
            claude_session: None,
        };
        if config.model.is_none() && config.effort.is_none() && config.mode.is_none() {
            return None;
        }
        self.model = Some(want.model.clone());
        self.effort = want.effort.clone().or(self.effort.take());
        self.mode = want.mode;
        Some(Record::Config(raw(&config)))
    }

    /// The `config` record of a new Claude Code session, and marks it logged.
    pub fn move_to(&mut self, session: &str) -> Record {
        self.claude_session = Some(session.to_owned());
        self.last_assistant = None;
        Record::Config(raw(&Config {
            claude_session: Some(session.to_owned()),
            ..Config::default()
        }))
    }
}

/// The body of a `user` and an `assistant` record.
#[derive(Serialize, Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    text: Cow<'a, str>,
}

/// The arguments in a `tool_call` record.
#[derive(Serialize, Deserialize)]
struct Arguments<'a> {
    #[serde(borrow)]
    arguments: Cow<'a, str>,
}

/// The body of a `tool_result` record.
#[derive(Serialize, Deserialize)]
struct Outcome<'a> {
    #[serde(borrow)]
    outcome: Cow<'a, str>,
}

/// A prompt as its `user` record. An image becomes a note: Claude Code has it.
pub fn user(parts: &[Part]) -> Record {
    let texts = parts.iter().map(|part| match part {
        Part::Text(text) => text.as_str(),
        Part::Image { .. } => "[an image]",
    });
    let text = texts.collect::<Vec<_>>().join("\n").into();
    Record::User(raw(&Message { text }))
}

pub fn assistant(text: &str) -> Record {
    Record::Assistant(raw(&Message { text: text.into() }))
}

pub fn tool_call(call_id: &str, name: &str, arguments: &str) -> Record {
    Record::ToolCall(ToolCall {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        item: raw(&Arguments {
            arguments: arguments.into(),
        }),
    })
}

pub fn tool_result(call_id: &str, is_error: bool) -> Record {
    let outcome = match is_error {
        true => "failed",
        false => "completed",
    };
    Record::ToolResult(ToolResult {
        call_id: call_id.to_owned(),
        item: raw(&Outcome {
            outcome: outcome.into(),
        }),
        interrupted: false,
    })
}

/// The result loading gives a call the log holds no result for (`History::load`).
pub fn interrupted_result(_call: &ToolCall) -> Box<RawValue> {
    raw(&Outcome {
        outcome: INTERRUPTED.into(),
    })
}

/// The thread's logged messages and calls as text for a fresh Claude Code session, the newest
/// `CLAUDE_RECOVERED_MAX_BYTES` of them. `None` for a thread whose log holds no message.
pub fn recovered(history: &History) -> Option<String> {
    let entries = history.entries();
    if !(entries.iter()).any(|entry| matches!(entry.record, Record::User(_))) {
        return None;
    }
    let outcome = |call: &ToolCall| {
        let result = entries.iter().find_map(|entry| match &entry.record {
            Record::ToolResult(result) if result.call_id == call.call_id => Some(result),
            _ => None,
        });
        let outcome = result.and_then(|r| serde_json::from_str::<Outcome>(r.item.get()).ok());
        outcome.map_or(INTERRUPTED.into(), |outcome| outcome.outcome)
    };
    let mut lines = Vec::new();
    let mut left = CLAUDE_RECOVERED_MAX_BYTES;
    let mut cut = false;
    for entry in entries.iter().rev() {
        let message = |body: &RawValue| {
            serde_json::from_str::<Message>(body.get())
                .map(|message| message.text.into_owned())
                .unwrap_or_default()
        };
        let line = match &entry.record {
            Record::User(body) => format!("User: {}", message(body)),
            Record::Assistant(body) => format!("You: {}", message(body)),
            Record::ToolCall(call) => {
                let arguments = serde_json::from_str::<Arguments>(call.item.get());
                let arguments = arguments.map(|a| a.arguments).unwrap_or_default();
                format!("You called {} {arguments}: {}", call.name, outcome(call))
            }
            _ => continue,
        };
        if line.len() > left {
            cut = true;
            break;
        }
        left -= line.len();
        lines.push(line);
    }
    lines.reverse();
    let note = match cut {
        true => " Older ones are left out.",
        false => "",
    };
    Some(format!(
        "<recovered_thread>\nThe history of this thread was lost. These are its earlier messages and tool calls, recovered from {DISPLAY_NAME}'s log.{note} Every call listed here was already made, so its changes are in place. What the calls returned is not recorded.\n\n{}\n</recovered_thread>",
        lines.join("\n\n")
    ))
}

pub fn raw<T: Serialize + ?Sized>(value: &T) -> Box<RawValue> {
    to_raw_value(value).expect("the value has only string keys")
}
