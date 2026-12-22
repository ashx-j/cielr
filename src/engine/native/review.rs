//! The engine's review step in mode `auto`: what the reviewer sees of a thread, and the log's
//! line about its decision.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::time::Instant;

use super::bodies::PrefixBody;
use super::{Call, Log, NAMESPACE, Turn, UNLOGGED_REVIEW, blocking, lock, named};
use crate::approvals::{
    self, Action, ActionState, LastAsked, Owner, ReviewInput, ReviewModel, Target, Verdict,
    needs_review,
};
use crate::engine::{Prompt, Sink};
use crate::limits::{REVIEW_OTHER_ACTIONS, REVIEW_REJECTIONS, REVIEW_TIMEOUT};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt;
use crate::session::record::{self, Asked, Record, Subject};
use crate::tools::{self, Input};

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// The Auto reviewer's verdict on `call` of `owner`'s tool, which lands in `target`. A call
    /// that needs no review is allowed. A steering message that arrives while a review runs may
    /// change what the user wants, so the call is reviewed again with it. Each decision is
    /// logged with the time its review took.
    pub(super) async fn review(
        &self,
        call: &Call,
        owner: Owner,
        target: Option<&Target>,
        model: &ReviewModel,
    ) -> Verdict {
        let thread = self.thread;
        let name = tool_name(call.namespace.as_deref(), &call.name);
        let action = approvals::Call {
            owner,
            name: &name,
            input: &call.input,
        };
        if !needs_review(&action, target) {
            return Verdict::Allow;
        }
        loop {
            self.sink.delivered().await;
            let (seen, waiting) = {
                let (state, log) = (thread.state.borrow(), lock(&thread.log));
                let turn = state.turn.as_ref().expect("a running turn has its slot");
                let rejected = self.rejected.borrow();
                let mut seen = ReviewContext::read(&log, &turn.queue, &rejected, &call.call_id);
                seen.rejections = state.rejections.latest(REVIEW_REJECTIONS);
                (seen, turn.queue.len())
            };
            let other_actions: Vec<Action> = (seen.actions.iter())
                .map(|(name, input, state)| Action {
                    call: approvals::Call {
                        owner: Owner::Cielr,
                        name,
                        input,
                    },
                    state: *state,
                })
                .collect();
            let input = ReviewInput {
                workspace: &thread.context.cwd,
                instructions: seen.instructions.as_deref(),
                asked: &seen.asked,
                other_actions: &other_actions,
                action,
                target,
                rejections: &seen.rejections,
            };
            let started = Instant::now();
            let verdict = approvals::review(&thread.client, model, &input, REVIEW_TIMEOUT).await;
            let record = Record::Review(verdict.record(&call.call_id, started.elapsed()));
            let logged = self.append(vec![record], false).await;
            self.sink.delivered().await;
            let state = thread.state.borrow();
            let turn = state.turn.as_ref().expect("a running turn has its slot");
            if turn.queue.len() > waiting {
                continue;
            }
            return match (logged, verdict) {
                (Ok(()), verdict) => verdict,
                (Err(_), Verdict::Allow) => Verdict::block(UNLOGGED_REVIEW),
                (Err(_), Verdict::Block { reason }) => {
                    Verdict::block(format!("{reason} {UNLOGGED_REVIEW}"))
                }
            };
        }
    }

    /// Where a `write` or `edit` of `location` lands as the file system is now. `Ok(None)` for a
    /// call without a location, such as `bash`. Fails for a path that leads nowhere.
    pub(super) async fn target(&self, location: Option<&Path>) -> Result<Option<Target>, String> {
        let Some(path) = location.map(Path::to_owned) else {
            return Ok(None);
        };
        let cwd = self.thread.context.cwd.clone();
        let target = blocking(move || Ok(Target::of(&path, &cwd))).await;
        match target.ok().flatten() {
            None => Err(tools::UNREACHABLE.to_owned()),
            target => Ok(target),
        }
    }
}

/// A tool's name as the reviewer reads it: bare for cielR's own.
fn tool_name<'a>(namespace: Option<&str>, name: &'a str) -> Cow<'a, str> {
    match namespace {
        Some(NAMESPACE) | None => Cow::Borrowed(name),
        Some(namespace) => Cow::Owned(format!("{namespace}.{name}")),
    }
}

/// What the Auto reviewer sees of a thread, copied out of its history: the instruction files,
/// what the user asked for last and the running turn's other calls, oldest first.
struct ReviewContext {
    instructions: Option<String>,
    asked: Vec<Asked>,
    /// Each call's name, input and state.
    actions: Vec<(String, Input, ActionState)>,
    rejections: Vec<Subject>,
}

impl ReviewContext {
    /// Reads the log and the steering messages in `queue` for a review of call `call_id`.
    /// `rejected` are the ids of the turn's rejected calls. Tool results are never read, and of
    /// a prompt only its `Asked`.
    fn read(
        log: &Log,
        queue: &VecDeque<Prompt>,
        rejected: &[String],
        call_id: &str,
    ) -> ReviewContext {
        let instructions = (log.history.prefix())
            .and_then(|prefix| serde_json::from_str::<PrefixBody>(prefix.get()).ok())
            .and_then(|body| prompt::instructions(&body.system_prompt).map(str::to_owned));
        let entries = log.history.entries();
        let logged = entries.iter().filter_map(|entry| match &entry.record {
            Record::Asked(asked) => Some((asked.order, asked)),
            _ => None,
        });
        let queued = (queue.iter())
            .filter_map(|prompt| prompt.asked.as_ref())
            .map(|asked| (log.order_base + asked.order, asked));
        let mut asked: Vec<(u64, &Asked)> = logged.chain(queued).collect();
        asked.sort_by_key(|(order, _)| *order);
        let mut last = LastAsked::default();
        let mut asked: Vec<Asked> = (asked.into_iter().rev())
            .map(|(_, asked)| asked)
            .filter(|asked| last.takes(asked))
            .cloned()
            .collect();
        asked.reverse();

        let mut calls: Vec<&record::ToolCall> = (entries.iter().rev())
            .take_while(|entry| !matches!(entry.record, Record::TurnEnd(_)))
            .filter_map(|entry| match &entry.record {
                Record::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        calls.reverse();
        let pending = calls.iter().position(|call| call.call_id == call_id);
        let (before, after) = calls.split_at(pending.unwrap_or(calls.len()));
        let before = &before[before.len().saturating_sub(REVIEW_OTHER_ACTIONS)..];
        let after = after
            .iter()
            .skip(1)
            .take(REVIEW_OTHER_ACTIONS - before.len());
        let ran = before
            .iter()
            .map(|call| match rejected.contains(&call.call_id) {
                true => (call, ActionState::Rejected),
                false => (call, ActionState::Ran),
            });
        let actions = ran
            .chain(after.map(|call| (call, ActionState::Waiting)))
            .filter_map(|(call, state)| match responses::view(&call.item) {
                Ok(ItemView::FunctionCall {
                    namespace,
                    name,
                    arguments,
                    ..
                }) => {
                    let input = Input::parse(named(namespace.as_deref(), &name), &arguments);
                    let name = tool_name(namespace.as_deref(), &name).into_owned();
                    Some((name, input, state))
                }
                _ => None,
            })
            .collect();
        ReviewContext {
            instructions,
            asked,
            actions,
            rejections: Vec::new(),
        }
    }
}
