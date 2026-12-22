//! What a Claude thread's session log holds. Claude Code keeps the model's history in a
//! transcript of its own, so the log holds what cielR needs to start it again: the thread's
//! prefix and settings, its Claude Code session, and the messages and calls. Those go to the
//! model only when Claude Code lost the transcript (`recovered`), so a call's result says how
//! it ended and not what it printed.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::approvals::Mode;
use crate::engine::compaction::{asked_before, cut_middle};
use crate::engine::log::LastUsed;
use crate::engine::{Part, Settings};
use crate::identity::DISPLAY_NAME;
use crate::limits::{CLAUDE_RECOVERED_MAX_BYTES, CLAUDE_RECOVERED_MESSAGE_MAX_CHARS};
use crate::session::history::History;
use crate::session::record::{
    Compaction, Entry, Held, HeldBlock, INTERRUPTED, Record, ToolCall, ToolResult, TurnEnd,
};

/// The `prefix` record: the system prompt the thread runs with, and its tools.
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
    /// `true` before a turn's first frame, `false` once Claude Code let go of every frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    unsettled: Option<bool>,
}

/// The settings and the Claude Code session a thread's log holds.
#[derive(Clone, Debug, Default)]
pub struct Logged {
    /// `None` before the first prompt.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Mode,
    pub claude_session: Option<String>,
    /// The uuid of the last `assistant` line of the thread's last settled turn that has one, in
    /// that session.
    pub last_assistant: Option<String>,
    /// Claude Code or cielR stopped in the middle of the last turn. The transcript then ends
    /// anywhere: it can hold a prompt cielR never saw taken up, and lack the last messages and
    /// calls the log holds.
    pub unsettled: bool,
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
                    logged.unsettled = config.unsettled.unwrap_or(logged.unsettled);
                }
                Record::TurnEnd(end) => {
                    let session = logged.claude_session.as_ref();
                    let claude = (end.claude.as_ref())
                        .filter(|claude| Some(&claude.claude_session_id) == session);
                    if let Some(claude) = claude {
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
    pub fn move_to(&mut self, session: &str) -> Record {
        self.claude_session = Some(session.to_owned());
        self.last_assistant = None;
        Record::Config(raw(&Config {
            claude_session: Some(session.to_owned()),
            ..Config::default()
        }))
    }

    /// The `config` record that a turn starts, or that Claude Code let go of all its frames, and
    /// marks it logged.
    pub fn settle(&mut self, settled: bool) -> Record {
        self.unsettled = !settled;
        Record::Config(raw(&Config {
            unsettled: Some(!settled),
            ..Config::default()
        }))
    }
    /// Everything `read` finds in `config` records, as one.
    fn config(&self) -> Record {
        Record::Config(raw(&Config {
            model: self.model.clone(),
            effort: self.effort.clone(),
            mode: Some(self.mode),
            claude_session: self.claude_session.clone(),
            unsettled: Some(self.unsettled),
        }))
    }
}

/// The `info` of a `compaction` record.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionInfo {
    pub id: String,
    /// `auto` or `request`.
    pub reason: Cow<'static, str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The size of the context before and after it, in tokens.
    pub used_before: u64,
    pub used: u64,
    pub summary: String,
}

impl CompactionInfo {
    /// The one that starts `history`.
    fn read(history: &History) -> Option<CompactionInfo> {
        match &history.entries().first()?.record {
            Record::Compaction(compaction) => serde_json::from_str(compaction.info.get()).ok(),
            _ => None,
        }
    }
}

/// The `compaction` record for `history`, whose settings are `logged`. `kept` holds the
/// instruction blocks of the messages Claude Code kept as they were, and is `None` when it
/// kept no message.
pub fn compaction(
    history: &History,
    info: &CompactionInfo,
    prefix: &Prefix,
    logged: &Logged,
    kept: Option<Vec<HeldBlock>>,
) -> Record {
    let entries = history.entries();
    let cut = kept
        .as_ref()
        .map_or(entries.len(), |_| last_exchange(entries));
    let mut start = vec![Record::Prefix(raw(prefix)), logged.config()];
    let ended = |entry: &Entry| match &entry.record {
        // Its `used` counts the history before the compaction.
        Record::TurnEnd(end) => Some(Record::TurnEnd(TurnEnd {
            used: None,
            ..end.clone()
        })),
        _ => None,
    };
    start.extend(entries[..cut].iter().rev().find_map(ended));
    start.extend(asked_before(entries, cut));
    start.extend(
        entries[cut..]
            .iter()
            .filter_map(|entry| match &entry.record {
                Record::Prefix(_) | Record::Config(_) | Record::Compaction(_) | Record::Held(_) => {
                    None
                }
                Record::TurnEnd(_) => ended(entry),
                record => Some(record.clone()),
            }),
    );
    let held = kept.filter(|blocks| !blocks.is_empty());
    start.extend(held.map(|blocks| Record::Held(Held { blocks })));
    Record::Compaction(Compaction {
        info: raw(info),
        start,
    })
}

/// Where the thread's last exchange starts: the model's last answer with its calls, and the
/// messages after it.
fn last_exchange(entries: &[Entry]) -> usize {
    let of_model = |entry: &Entry| {
        matches!(
            entry.record,
            Record::Assistant(_) | Record::ToolCall(_) | Record::ToolResult(_)
        )
    };
    let Some(last) = entries.iter().rposition(of_model) else {
        return entries.len();
    };
    // An answer's text is logged before its calls. One without text is not logged.
    let before = entries[..=last].iter().rposition(|entry| {
        matches!(
            entry.record,
            Record::Assistant(_) | Record::User(_) | Record::Compaction(_)
        )
    });
    match before {
        Some(index) if matches!(entries[index].record, Record::Assistant(_)) => index,
        Some(index) => index + 1,
        None => 0,
    }
}

/// The tokens in the context window after `history`'s last model request or compaction.
pub fn used(history: &History) -> u64 {
    match LastUsed::read(history).used {
        0 => CompactionInfo::read(history).map_or(0, |info| info.used),
        used => used,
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

/// The thread as text for a Claude Code session that lacks it: the summary of its last
/// compaction, and the messages and calls logged since. With `since` it is what follows the
/// `assistant` line of that uuid. The oldest messages are left out past
/// `CLAUDE_RECOVERED_MAX_BYTES`. `None` when there is nothing.
pub fn recovered(history: &History, since: Option<&str>) -> Option<String> {
    let entries = history.entries();
    let answer = since.and_then(|uuid| after_answer(entries, uuid));
    // An answer the log no longer has is one the summary covers.
    let summary = match answer {
        Some(_) => None,
        None => CompactionInfo::read(history).map(|info| info.summary),
    };
    let entries = &entries[answer.unwrap_or(0)..];
    let outcome = |call: &ToolCall| {
        let result = entries.iter().find_map(|entry| match &entry.record {
            Record::ToolResult(result) if result.call_id == call.call_id => Some(result),
            _ => None,
        });
        let outcome = result.and_then(|r| serde_json::from_str::<Outcome>(r.item.get()).ok());
        outcome.map_or(INTERRUPTED.into(), |outcome| outcome.outcome)
    };
    let mut lines = Vec::new();
    let summary = summary.map_or(String::new(), |summary| {
        format!("Summary of what came before them:\n{summary}\n\n")
    });
    let mut left = CLAUDE_RECOVERED_MAX_BYTES.saturating_sub(summary.len());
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
        let line = cut_middle(&line, CLAUDE_RECOVERED_MESSAGE_MAX_CHARS).into_owned();
        if line.len() > left {
            cut = true;
            break;
        }
        left -= line.len();
        lines.push(line);
    }
    if lines.is_empty() && summary.is_empty() {
        return None;
    }
    lines.reverse();
    let note = match cut {
        true => " Older ones are left out.",
        false => "",
    };
    let lost = match answer {
        None => {
            "The history of this thread was lost. These are its earlier messages and tool calls"
        }
        Some(_) => {
            "The end of this thread was lost. These are the messages and tool calls after your last answer above"
        }
    };
    Some(format!(
        "<recovered_thread>\n{lost}, recovered from {DISPLAY_NAME}'s log.{note} Every call listed here was already made, so its changes are in place. What the calls returned is not recorded.\n\n{summary}{}\n</recovered_thread>",
        lines.join("\n\n")
    ))
}

/// The index of the first entry after the answer whose last `assistant` line has this uuid.
/// `None` when a compaction took the answer out of the log.
fn after_answer(entries: &[Entry], uuid: &str) -> Option<usize> {
    let ends_in = |entry: &Entry| {
        matches!(&entry.record, Record::TurnEnd(TurnEnd { claude: Some(claude), .. })
            if claude.last_assistant_uuid == uuid)
    };
    let of_model = |entry: &Entry| {
        matches!(
            entry.record,
            Record::Assistant(_) | Record::ToolCall(_) | Record::ToolResult(_)
        )
    };
    // The first turn end with it is the answer's own. Messages may have come after the answer.
    let end = entries.iter().position(ends_in)?;
    let answer = entries[..end].iter().rposition(of_model);
    let compacted = matches!(entries[0].record, Record::Compaction(_));
    match answer {
        Some(index) => Some(index + 1),
        None => (!compacted).then_some(end),
    }
}

pub fn raw<T: Serialize + ?Sized>(value: &T) -> Box<RawValue> {
    to_raw_value(value).expect("the value has only string keys")
}
