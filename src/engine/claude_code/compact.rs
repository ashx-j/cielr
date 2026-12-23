//! The compactions of a turn. Claude Code decides when to summarize a thread, or `/compact`
//! asks it to, and it replaces the history itself. cielR reports what it does and logs the
//! start of the new history ("Compaction" in `reference/claude-route.md`).
//!
//! The lines come in this order: `Line::Compacting`, `Line::CompactingEnded`,
//! `Line::Compacted`, and the summary as a synthetic user line. Claude Code writes its
//! transcript only after them, and dies with cielR, so the log never lags behind the
//! transcript. A Claude Code killed in between resumes with the old history while the log holds
//! the compaction: then the client only repeats its instructions, and Claude Code compacts
//! again when the thread needs it.

use std::mem;

use super::record::{self, CompactionInfo, Logged, Remains};
use super::turn::{Live, Turn};
use super::wire::Compacted;
use crate::engine::compaction::IMAGE_TOKENS;
use crate::engine::log::log_failure;
use crate::engine::{CompactionState, Event, Failure, Part, Prompt, Sink, new_id};
use crate::limits::{
    CLAUDE_COMPACTION_NEAR_TOKENS, CLAUDE_COMPACTION_RESERVE_TOKENS, COMPACTION_CEILING_TOKENS,
};
use crate::mcp::sdk_server;
use crate::model::Usage;
use crate::session::record::HeldBlock;

/// The error of a thread with too little history to split into a part to summarize and a part
/// to keep.
const TOO_FEW_GROUPS: &str = "too_few_groups";

/// The start of Claude Code's answer to a `/compact` it does not know, as with `DISABLE_COMPACT`.
pub(super) const NOT_AVAILABLE: &str = "/compact isn't available";

/// A turn's compactions.
#[derive(Default)]
pub(super) struct Compactions {
    /// The turn is one of `/compact`.
    pub requested: bool,
    /// Claude Code answered that it has no `/compact`.
    pub off: bool,
    instructions: Option<String>,
    running: Option<Running>,
    /// One started since the last `take_started`.
    started: bool,
    /// How the last one ended. An error is a text for the user.
    pub outcome: Option<Result<(), String>>,
}

struct Running {
    id: String,
    /// Claude Code replaced the history, and its summary follows.
    replaced: Option<Compacted>,
}

impl Compactions {
    pub fn requested(instructions: Option<&str>) -> Compactions {
        Compactions {
            requested: true,
            instructions: instructions.map(str::to_owned),
            ..Compactions::default()
        }
    }

    pub fn take_started(&mut self) -> bool {
        mem::take(&mut self.started)
    }
}

impl<S: Sink> Turn<'_, S> {
    /// Whether Claude Code may compact before it sends `prompt` to the model.
    pub fn compaction_near(&self, prompt: &Prompt) -> bool {
        let ceiling = match self.sink.window() {
            0 => COMPACTION_CEILING_TOKENS,
            window => (window.saturating_sub(CLAUDE_COMPACTION_RESERVE_TOKENS))
                .min(COMPACTION_CEILING_TOKENS),
        };
        let used = self.thread.state.borrow().used;
        used + 2 * estimate(prompt) + CLAUDE_COMPACTION_NEAR_TOKENS > ceiling
    }

    pub fn compacting(&self, live: &mut Live) {
        if live.compactions.running.is_some() {
            return;
        }
        self.report_usage(live, false);
        let id = new_id();
        let state = CompactionState::InProgress;
        self.emit(Event::Compaction { id: &id, state });
        live.compactions.started = true;
        live.compactions.running = Some(Running { id, replaced: None });
    }

    pub fn compacting_ended(&self, error: Option<String>, live: &mut Live) {
        if let Some(error) = error {
            self.not_compacted(&error, live);
        }
    }

    pub fn replaced(&self, compacted: Compacted, live: &mut Live) {
        // A summary written ahead of time could come without its `Line::Compacting`.
        self.compacting(live);
        if let Some(running) = &mut live.compactions.running {
            running.replaced = Some(compacted);
        }
    }

    /// Ends a compaction whose Claude Code is gone.
    pub fn compaction_lost(&self, live: &mut Live) {
        let failure = live
            .ending
            .as_ref()
            .and_then(|end| end.result.as_ref().err());
        let error = failure.map_or_else(String::new, |failure| failure.message.clone());
        self.not_compacted(&error, live);
    }

    /// Ends the running compaction, which left the history as it was.
    fn not_compacted(&self, error: &str, live: &mut Live) {
        let Some(Running { id, .. }) = live.compactions.running.take() else {
            return;
        };
        let error = match error {
            TOO_FEW_GROUPS => &nothing().message,
            error => error,
        };
        let state = match self.cancel.is_cancelled() {
            true => CompactionState::Cancelled,
            false => CompactionState::Failed { error },
        };
        self.emit(Event::Compaction { id: &id, state });
        live.compactions.outcome = Some(Err(error.to_owned()));
    }

    /// Claude Code wrote a message of its own. After `Line::Compacted` it is the summary, and
    /// the compaction is complete.
    pub async fn summarized(
        &self,
        line: Option<String>,
        text: &str,
        live: &mut Live,
        process: &super::process::Process,
    ) -> Result<(), Failure> {
        let running = live
            .compactions
            .running
            .take_if(|running| running.replaced.is_some());
        let Some(Running {
            id,
            replaced: Some(compacted),
        }) = running
        else {
            return Ok(());
        };
        let kept = compacted.kept.map_or_else(Vec::new, |kept| kept.uuids);
        let frames = live
            .frames
            .iter()
            .filter(|frame| frame.unlogged.is_none() && kept.contains(&frame.uuid));
        let blocks: Vec<HeldBlock> = frames.flat_map(|frame| frame.held.clone()).collect();
        let mut prefix = process.prefix.clone();
        // For the next process. This one keeps the tools at the front of its requests.
        prefix.tools =
            (self.thread.mcp).with_offers(|offers| sdk_server::with_search(&prefix.tools, offers));
        let front = prefix.system_prompt.len() + prefix.tools.get().len();
        let used = compacted.post_tokens + front as u64 / 4;
        self.thread.forgot_running.set(true);
        let info = CompactionInfo {
            id: id.clone(),
            reason: match live.compactions.requested {
                true => "request".into(),
                false => "auto".into(),
            },
            instructions: live.compactions.instructions.clone(),
            used_before: compacted.pre_tokens,
            used,
            summary: summary(text).to_owned(),
        };
        let logged = {
            let state = &mut *self.thread.state.borrow_mut();
            state.latest = (blocks.iter())
                .map(|block| (block.name.clone(), block.hash.clone()))
                .collect();
            state.used = used;
            state.logged.clone()
        };
        let in_step = live.in_step;
        let (info, logged, written) = (self.thread)
            .with_log(move |log| {
                let logged = Logged {
                    // The turn's copy lacks a change made since it started.
                    mode: Logged::read(&log.history).mode,
                    ..logged
                };
                let from = logged.resume_points.last();
                let remains = Remains {
                    covered: match in_step {
                        true => log.history.entries().len(),
                        false => from.map_or(0, |point| point.through),
                    },
                    summary: line,
                    kept,
                    blocks,
                };
                let record = record::compaction(&log.history, &info, &prefix, &logged, remains);
                let written = log.append(vec![record], true);
                (info, Logged::read(&log.history), written)
            })
            .await;
        self.thread.state.borrow_mut().logged = logged;
        // The summary request's own usage comes with the next `result`.
        self.emit(Event::Usage {
            usage: Usage::default(),
            used,
            turn_end: false,
        });
        let state = CompactionState::Completed {
            summary: &info.summary,
        };
        self.emit(Event::Compaction { id: &id, state });
        live.compactions.outcome = Some(Ok(()));
        written.map_err(log_failure)?;
        self.wrote.set(true);
        Ok(())
    }
}

/// Tokens the prompt adds to a request, estimated as `compaction::estimate` does.
fn estimate(prompt: &Prompt) -> u64 {
    let parts = prompt.parts.iter().map(|part| match part {
        Part::Text(text) => text.len() as u64 / 4,
        Part::Image { .. } => IMAGE_TOKENS,
    });
    parts.sum()
}

/// The model's summary in the message Claude Code puts at the start of the new history.
fn summary(message: &str) -> &str {
    let from = message
        .split_once("\nSummary:\n")
        .map_or(message, |(_, rest)| rest);
    let summary = from.rsplit_once("\n\nIf you need specific details from before compaction");
    summary.map_or(from, |(summary, _)| summary).trim()
}

/// The provider's HTTP status in the text of a failed summary request, such as
/// `API Error: 500 Internal server error`.
pub(super) fn status(error: &str) -> Option<u16> {
    let (_, status) = error.split_once("API Error: ")?;
    status.split(' ').next()?.parse().ok()
}

/// The failure of `/compact` with `DISABLE_COMPACT` in the `env` of Claude Code's `.claude.json`,
/// which its `--settings` cannot take back.
pub(super) fn off() -> Failure {
    Failure::internal(
        "Compaction is turned off in Claude Code. Remove DISABLE_COMPACT from `env` in its .claude.json.",
    )
}

pub(super) fn nothing() -> Failure {
    Failure::internal("The thread has nothing to compact yet.")
}
