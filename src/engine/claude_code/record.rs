//! What a Claude thread's session log holds. Claude Code keeps the model's history in a
//! transcript of its own, so the log holds what cielR needs to start it again: the thread's
//! prefix and settings, its Claude Code session, and the messages and calls. Those go to the
//! model only when Claude Code lost the transcript (`recovered`), so a call's result says how
//! it ended and not what it printed.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::approvals::Mode;
use crate::engine::compaction::cut_middle;
use crate::engine::log::blocks_in;
use crate::engine::{Part, Settings};
use crate::identity::DISPLAY_NAME;
use crate::limits::{
    CLAUDE_CODE_RESUME_POINTS, CLAUDE_RECOVERED_MAX_BYTES, CLAUDE_RECOVERED_MESSAGE_MAX_CHARS,
};
use crate::prompt::repeats::Latest;
use crate::session::history::History;
use crate::session::record::{Entry, INTERRUPTED, Record, ToolCall, ToolResult};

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
    /// That session is a fork, so the lines to go back to in the earlier ones stay good.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    fork: bool,
    /// `true` before a turn's first frame, `false` once Claude Code exited with a session that
    /// holds what the log does.
    #[serde(skip_serializing_if = "Option::is_none")]
    unsettled: Option<bool>,
    /// The uuid of a line in the Claude Code session. Up to that line the session holds what the
    /// log holds before this record.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_at: Option<String>,
    /// The user knows that requests are billed as extra usage in this window of a plan limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_usage: Option<String>,
    /// The session got the thread back in a shortened text, so it may lack any instruction block
    /// held before this record.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    shortened: bool,
}

/// The settings and the Claude Code session a thread's log holds.
#[derive(Clone, Debug, Default)]
pub struct Logged {
    /// `None` before the first prompt.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Mode,
    pub claude_session: Option<String>,
    /// The last `CLAUDE_CODE_RESUME_POINTS` lines to go back to, the newest at the end.
    pub resume_points: Vec<ResumePoint>,
    /// The transcript may end anywhere: it can hold a prompt cielR never saw taken up, and lack
    /// the last messages and calls the log holds. So it is from a turn's start until Claude Code
    /// exits by itself.
    pub unsettled: bool,
    pub extra_usage: Option<String>,
}

/// A line of a Claude Code session, and how much of the log the session holds up to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumePoint {
    pub session: String,
    pub line: String,
    /// The sequence number of the last log entry it covers.
    pub through: u64,
}

impl Logged {
    pub fn read(history: &History) -> Logged {
        let mut logged = Logged::default();
        for entry in history.entries() {
            let Record::Config(body) = &entry.record else {
                continue;
            };
            let config: Config = serde_json::from_str(body.get()).unwrap_or_default();
            logged.model = config.model.or(logged.model);
            logged.effort = config.effort.or(logged.effort);
            logged.mode = config.mode.unwrap_or(logged.mode);
            if config.claude_session.is_some() {
                logged.claude_session = config.claude_session;
                if !config.fork {
                    logged.resume_points.clear();
                }
            }
            logged.unsettled = config.unsettled.unwrap_or(logged.unsettled);
            logged.extra_usage = config.extra_usage.or(logged.extra_usage);
            if let Some(line) = config.resume_at {
                logged.push_point(line, entry.seq);
            }
        }
        logged
    }

    /// Adds the line of a `resume_at` record with this sequence number.
    pub fn push_point(&mut self, line: String, seq: u64) {
        self.resume_points.push(ResumePoint {
            session: self.claude_session.clone().unwrap_or_default(),
            line,
            through: seq,
        });
        let excess = (self.resume_points.len()).saturating_sub(CLAUDE_CODE_RESUME_POINTS);
        self.resume_points.drain(..excess);
    }

    /// The `config` record of a window of a plan limit whose extra usage the user was told of,
    /// and marks it logged. `None` when it was before.
    pub fn told_extra_usage(&mut self, window: String) -> Option<Record> {
        if self.extra_usage.as_ref() == Some(&window) {
            return None;
        }
        self.extra_usage = Some(window.clone());
        Some(Record::Config(raw(&Config {
            extra_usage: Some(window),
            ..Config::default()
        })))
    }

    /// The `config` record of what `want` changed, if anything, and marks it logged.
    pub fn change(&mut self, want: &Settings) -> Option<Record> {
        let config = Config {
            model: (self.model.as_ref() != Some(&want.model)).then(|| want.model.clone()),
            effort: want.effort.clone().filter(|_| self.effort != want.effort),
            mode: (self.mode != want.mode).then_some(want.mode),
            ..Config::default()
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
    pub fn move_to(&mut self, session: &str, fork: bool) -> Record {
        self.claude_session = Some(session.to_owned());
        if !fork {
            self.resume_points.clear();
        }
        Record::Config(raw(&Config {
            claude_session: Some(session.to_owned()),
            fork,
            ..Config::default()
        }))
    }

    /// The `config` record that a turn starts, or that Claude Code exited in step with the log,
    /// and marks it logged.
    pub fn settle(&mut self, settled: bool) -> Record {
        self.unsettled = !settled;
        Record::Config(raw(&Config {
            unsettled: Some(!settled),
            ..Config::default()
        }))
    }
}

/// The tokens in the context window after `history`'s last model request. 0 is a turn that ended
/// before its first answer.
pub fn used(history: &History) -> u64 {
    let entries = history.entries().iter().rev();
    let mut reported = entries.filter_map(|entry| match &entry.record {
        Record::TurnEnd(end) => end.used,
        _ => None,
    });
    reported.find(|used| *used > 0).unwrap_or(0)
}

/// The `config` record of a line to go back to. It goes to the log right after the records of what
/// the session holds up to that line.
pub fn resume_at(line: &str) -> Record {
    Record::Config(raw(&Config {
        resume_at: Some(line.to_owned()),
        ..Config::default()
    }))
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

/// A prompt as its `user` record. An image becomes a note, which the model reads only when Claude
/// Code lost the image (`recovered`).
pub fn user(parts: &[Part]) -> Record {
    let texts = parts.iter().map(|part| match part {
        Part::Text(text) => text.as_str(),
        Part::Image { .. } => "[an image that was lost, ask for it again if you need it]",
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

/// The logged messages and calls as text for a Claude Code session that lacks them: all of
/// them, or with `since` those after the entry of that sequence number. The oldest are left out
/// past `CLAUDE_RECOVERED_MAX_BYTES`. `None` when there are none.
pub fn recovered(history: &History, since: Option<u64>) -> Option<Recovered> {
    let entries = history.entries();
    let entries = &entries[entries.partition_point(|entry| Some(entry.seq) <= since)..];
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
    let (mut cut, mut shortened) = (false, false);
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
        let line = cut_middle(&line, CLAUDE_RECOVERED_MESSAGE_MAX_CHARS);
        shortened |= matches!(line, Cow::Owned(_));
        let line = line.into_owned();
        if line.len() > left {
            cut = true;
            break;
        }
        left -= line.len();
        lines.push(line);
    }
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    let note = match cut {
        true => " Older ones are left out.",
        false => "",
    };
    let lost = match since {
        None => {
            "The history of this thread was lost. These are its earlier messages and tool calls"
        }
        Some(_) => {
            "The end of this thread was lost. These are the messages and tool calls after the history above"
        }
    };
    let text = format!(
        "<recovered_thread>\n{lost}, recovered from {DISPLAY_NAME}'s log.{note} Every call listed here was already made, so its changes are in place. What the calls returned is not recorded.\n\n{}\n</recovered_thread>",
        lines.join("\n\n")
    );
    Some(Recovered {
        text,
        shortened: cut || shortened,
    })
}

/// The end of the log as text for the model.
pub struct Recovered {
    pub text: String,
    /// Messages were cut or left out, and instruction blocks may have been in them.
    pub shortened: bool,
}

/// The `config` record that the prompt after it brings a shortened `Recovered`.
pub fn shortened() -> Record {
    Record::Config(raw(&Config {
        shortened: true,
        ..Config::default()
    }))
}

/// The latest instruction block of each name that the Claude Code session holds.
pub fn held(history: &History) -> Latest {
    let entries = history.entries();
    let is_mark = |entry: &Entry| match &entry.record {
        Record::Config(body) => {
            serde_json::from_str::<Config>(body.get()).is_ok_and(|config| config.shortened)
        }
        _ => false,
    };
    blocks_in(&entries[entries.iter().rposition(is_mark).unwrap_or(0)..])
}

pub fn raw<T: Serialize + ?Sized>(value: &T) -> Box<RawValue> {
    to_raw_value(value).expect("the value has only string keys")
}
