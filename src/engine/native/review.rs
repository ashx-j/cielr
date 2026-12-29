//! The engine's review step in mode `auto`: what the reviewer sees of a thread, and the log's
//! line about its decision.

use std::borrow::Cow;
use std::io;
use std::path::Path;
use std::time::Instant;

use super::bodies::PrefixBody;
use super::{
    CHANGED_MEANWHILE, Call, Entry, Failure, History, NAMESPACE, Turn, UNLOGGED_REVIEW,
    UNREADABLE_LOG, lock, named,
};
use crate::approvals::files::{self, ChangedFiles, Content, FileHash, Pending};
use crate::approvals::{
    self, Action, ActionState, LastAsked, Owner, Patience, ReviewInput, ReviewModel, Target,
    Verdict, needs_review,
};
use crate::engine::Sink;
use crate::engine::changed::{Changes, change_state};
use crate::limits::{REVIEW_OTHER_ACTIONS, REVIEW_REJECTIONS};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt;
use crate::session::record::{Acted, Asked, Lines, LogItem, Record};
use crate::tools::{self, Input, Private};

/// What `Turn::review` made of a call.
pub(super) struct Reviewed {
    pub verdict: Verdict,
    /// The changed files the block is about, which `Verdict::Block` names.
    pub cited: Vec<Content>,
    /// The hash of the content the call would give its file, when any command may run that.
    pub judged: Option<FileHash>,
    /// The result of an `edit` that does not fit its file, which must not run: the file may change
    /// so that it fits.
    pub unfit: Option<String>,
}

impl Reviewed {
    /// Allowed without a review.
    fn unasked(unfit: Option<String>) -> Reviewed {
        Reviewed {
            verdict: Verdict::Allow {
                safe: Vec::new(),
                reruns: true,
            },
            cited: Vec::new(),
            judged: None,
            unfit,
        }
    }

    fn blocked(reason: &str) -> Reviewed {
        Reviewed {
            verdict: Verdict::block(reason),
            cited: Vec::new(),
            judged: None,
            unfit: None,
        }
    }
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// The Auto reviewer's verdict on `call` of `owner`'s tool, which lands in `target`. A call
    /// that needs no review is allowed, but a `write` or `edit` always gets one while a background
    /// command runs that may load the file later. A steering message that arrives while a review runs may
    /// change what the user wants, so the call is reviewed again with it. Each decision of
    /// the reviewer is logged with the time it took. A call is blocked without one when the log cannot
    /// be read.
    pub(super) async fn review(
        &self,
        call: &Call,
        owner: Owner,
        target: Option<&Target>,
        model: &ReviewModel,
    ) -> Reviewed {
        let thread = self.thread;
        let name = tool_name(call.namespace.as_deref(), &call.name);
        let action = approvals::Call {
            owner,
            name: &name,
            input: &call.input,
        };
        let rerunning = thread.context.commands.rerunning();
        let loaded =
            matches!(call.input, Input::Write(_) | Input::Edit(_)) && !rerunning.is_empty();
        if !needs_review(&action, target) && !loaded {
            return Reviewed::unasked(None);
        }
        let lands = target.filter(|target| loaded && target.is_ordinary());
        let namespace = call.namespace.as_deref().unwrap_or_default();
        let description = (thread.mcp).with_offers(|offers| {
            let tool = offers.get(namespace, &call.name)?;
            tool.description.clone()
        });
        // A `write` or `edit` runs no file, so its review shows none and leaves them unseen.
        let command = match &call.input {
            Input::Write(_) | Input::Edit(_) => None,
            Input::Bash(args) => Some(args.command.clone()),
            other => Some(other.json()),
        };
        // `pending` holds the file only where the reviewer reads what it would become. What the file
        // is now counts for a review that a message starts again too, since nobody reads it.
        let unshown = match (&command, lands) {
            (None, None) => target.map(|target| &*target.path),
            _ => None,
        };
        let before = self.hash_of(unshown).await;
        loop {
            self.sink.delivered().await;
            let (queued, waiting, rejections) = {
                let state = thread.state.borrow();
                let turn = state.turn.as_ref().expect("a running turn has its slot");
                let queued = turn.queue.iter().filter_map(|prompt| prompt.asked.clone());
                let rejections = state.rejections.latest(REVIEW_REJECTIONS);
                (queued.collect::<Vec<_>>(), turn.queue.len(), rejections)
            };
            let id = call.call_id.clone();
            let order_base = lock(&thread.log).order_base;
            let calls = self.calls.get();
            let read = move |history: &History| {
                ReviewContext::read(history, order_base, &queued, &id, calls)
            };
            let Ok(mut seen) = thread.read_log(read).await else {
                return Reviewed::blocked(UNREADABLE_LOG);
            };
            if let (Input::BashStop(args), Some(command)) = (&call.input, self.stopped_by(call)) {
                seen.actions.push(Action {
                    name: format!("bash (background command {})", args.task_id),
                    arguments: approvals::shown_arguments(&command),
                    state: ActionState::Ran,
                });
            }
            let files = match &command {
                None => Ok(ChangedFiles::default()),
                Some(command) => self.changed_files(command).await,
            };
            let (Ok(files), Ok(pending)) = (files, self.pending(&call.input, lands).await) else {
                return Reviewed::blocked(UNREADABLE_LOG);
            };
            let pending = match pending {
                Ok(pending) => pending,
                Err(unfit) => return Reviewed::unasked(Some(unfit)),
            };
            let input = ReviewInput {
                workspace: &thread.context.cwd,
                instructions: seen.instructions.as_deref(),
                asked: &seen.asked,
                other_actions: &seen.actions,
                action,
                description: description.as_deref(),
                target,
                rerunning: &rerunning,
                rejections: &rejections,
                files: Some(&files),
                pending: pending.as_ref(),
            };
            let started = Instant::now();
            let mut verdict =
                approvals::review(&thread.client, model, &input, Patience::default()).await;
            // A process an earlier command left running may have changed them during the review.
            if matches!(verdict, Verdict::Allow { .. }) {
                let same = match &command {
                    Some(command) => (self.changed_files(command).await).map(|now| now == files),
                    None => (self.pending(&call.input, lands).await)
                        .map(|now| now.as_ref() == Ok(&pending)),
                };
                match same {
                    Ok(true) if self.hash_of(unshown).await == before => {}
                    Ok(_) => verdict = Verdict::block(CHANGED_MEANWHILE),
                    Err(_) => verdict = Verdict::block(UNREADABLE_LOG),
                }
            }
            let mut cited = files.cited(&verdict);
            // `accept` compares it, also for a file that was only listed by its path.
            for content in cited.iter_mut().filter(|content| content.hash.is_none()) {
                content.hash = self.hash(&content.path).await;
            }
            let record = Record::Review(verdict.record(&call.call_id, started.elapsed()));
            let logged = self.append(vec![record], false).await;
            self.sink.delivered().await;
            let queued = {
                let state = thread.state.borrow();
                let turn = state.turn.as_ref().expect("a running turn has its slot");
                turn.queue.len()
            };
            if queued > waiting {
                continue;
            }
            let logged = match &verdict {
                Verdict::Allow { safe, .. } if logged.is_ok() => {
                    self.append(files.judged_safe(safe), false).await
                }
                _ => logged,
            };
            if let (Err(_), Verdict::Block { reason, .. }) = (&logged, &verdict) {
                verdict = Verdict::block(format!("{reason} {UNLOGGED_REVIEW}"));
            } else if logged.is_err() {
                verdict = Verdict::block(UNLOGGED_REVIEW);
            }
            if let Verdict::Block { files, .. } = &mut verdict {
                *files = cited.iter().map(|content| content.name.clone()).collect();
            }
            let judged = match &verdict {
                Verdict::Allow { safe, .. } => pending.and_then(|file| file.judged_safe(safe)),
                Verdict::Block { .. } => None,
            };
            return Reviewed {
                verdict,
                cited,
                judged,
                unfit: None,
            };
        }
    }

    async fn hash_of(&self, path: Option<&Path>) -> Option<FileHash> {
        self.hash(path?).await
    }

    /// The command that `call`, a `bash_stop`, stops.
    pub(super) fn stopped_by(&self, call: &Call) -> Option<String> {
        let Input::BashStop(args) = &call.input else {
            return None;
        };
        let started = self.thread.context.commands.started(&args.task_id)?;
        Some(started.command)
    }

    /// The files the agent changed without a review, as they are now, for a review of `command`.
    async fn changed_files(&self, command: &str) -> Result<ChangedFiles, Failure> {
        if files::latest(lock(&self.thread.log).history.entries()).is_empty() {
            return Ok(ChangedFiles::default());
        }
        let (command, context) = (command.to_owned(), self.thread.context.clone());
        let read = move |history: &History| {
            let changed = (files::latest(history.entries()).into_iter())
                .map(|changed| changed.clone().try_map(|lines| lines_of(history, &lines)))
                .collect::<io::Result<Vec<_>>>()?;
            // The paths of the records have their symlinks followed.
            let workspace = tools::real(&context.cwd).unwrap_or(context.cwd.clone());
            let private = Private::of(&context);
            Ok(ChangedFiles::read(&changed, &command, &workspace, &private))
        };
        self.thread.read_log(read).await
    }

    /// `Pending::read` for the file `input` changes at `target`.
    async fn pending(
        &self,
        input: &Input,
        target: Option<&Target>,
    ) -> Result<Result<Option<Pending>, String>, Failure> {
        let Some(Target { path, .. }) = target else {
            return Ok(Ok(None));
        };
        let (input, path, context) = (input.clone(), path.to_owned(), self.thread.context.clone());
        let read = move |history: &History| {
            let state = change_state(history, &path).cloned();
            let state = state.map(|state| state.try_map(|lines| lines_of(history, &lines)));
            let workspace = tools::real(&context.cwd).unwrap_or(context.cwd.clone());
            let private = Private::of(&context);
            let state = state.transpose()?;
            Ok(Pending::read(&input, &path, state, &workspace, &private))
        };
        self.thread.read_log(read).await
    }
}

fn lines_of(history: &History, lines: &LogItem) -> io::Result<Lines> {
    Lines::from_json(&history.read(lines)?)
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
    actions: Vec<Action>,
}

impl ReviewContext {
    /// Reads the log for a review of call `call_id`, with `queue`, the user's words in the waiting
    /// steering messages, which come after `order_base`. Of the request items it reads only the calls
    /// it shows.
    fn read(
        history: &History,
        order_base: u64,
        queue: &[Asked],
        call_id: &str,
        count: usize,
    ) -> io::Result<ReviewContext> {
        let prefix = history.read_prefix()?;
        let instructions = (prefix.as_deref())
            .and_then(|prefix| serde_json::from_str::<PrefixBody>(prefix.get()).ok())
            .and_then(|body| prompt::instructions(&body.system_prompt).map(str::to_owned));
        let entries = history.entries();
        let logged = entries.iter().filter_map(|entry| match &entry.record {
            Record::Asked(asked) => Some((asked.order, asked)),
            _ => None,
        });
        let queued = (queue.iter()).map(|asked| (order_base + asked.order, asked));
        let mut asked: Vec<(u64, &Asked)> = logged.chain(queued).collect();
        asked.sort_by_key(|(order, _)| *order);
        let mut last = LastAsked::default();
        let mut asked: Vec<Asked> = (asked.into_iter().rev())
            .map(|(_, asked)| asked)
            .filter(|asked| last.takes(asked))
            .cloned()
            .collect();
        asked.reverse();

        let calls = turn_calls(entries, count);
        let pending = (calls.iter()).position(|call| call.call_id == call_id);
        let pending = pending.unwrap_or(calls.len());
        let read = |call: &TurnCall<'_>| call.read(history).transpose();
        let mut before = (calls[..pending].iter().rev())
            .filter_map(read)
            .take(REVIEW_OTHER_ACTIONS)
            .collect::<io::Result<Vec<Acted>>>()?;
        before.reverse();
        let after = (calls.iter().skip(pending + 1))
            .filter_map(read)
            .take(REVIEW_OTHER_ACTIONS - before.len())
            .collect::<io::Result<Vec<Acted>>>()?;
        let action = |acted: Acted, state| Action {
            name: acted.name,
            arguments: acted.arguments,
            state: match acted.rejected {
                true => ActionState::Rejected,
                false => state,
            },
        };
        let before = (before.into_iter()).map(|acted| action(acted, ActionState::Ran));
        let after = (after.into_iter()).map(|acted| action(acted, ActionState::Waiting));
        let actions = before.chain(after).collect();
        Ok(ReviewContext {
            instructions,
            asked,
            actions,
        })
    }
}

/// A call of the running turn.
struct TurnCall<'e> {
    /// Its entry in the history.
    index: usize,
    call_id: &'e str,
    rejected: bool,
    source: CallSource<'e>,
}

enum CallSource<'e> {
    Item(&'e LogItem),
    /// A compaction cut the call away.
    Cut(&'e Acted),
}

impl TurnCall<'_> {
    /// `None` for an item that is no call, which cielR never logs as one.
    fn read(&self, history: &History) -> io::Result<Option<Acted>> {
        let acted = match self.source {
            CallSource::Cut(acted) => acted.clone(),
            CallSource::Item(item) => {
                let item = history.read(item)?;
                let Ok(ItemView::FunctionCall {
                    call_id,
                    namespace,
                    name,
                    arguments,
                }) = responses::view(&item)
                else {
                    return Ok(None);
                };
                let call = Call {
                    input: Input::parse(named(namespace.as_deref(), &name), &arguments),
                    call_id: call_id.into_owned(),
                    namespace: namespace.map(Cow::into_owned),
                    name: name.into_owned(),
                };
                self::acted(&call, false)
            }
        };
        Ok(Some(Acted {
            rejected: self.rejected,
            ..acted
        }))
    }
}

/// Only this turn's calls, including those a compaction cut away, oldest first.
fn turn_calls(entries: &[Entry], count: usize) -> Vec<TurnCall<'_>> {
    if count == 0 {
        return Vec::new();
    }
    let start = (entries.iter())
        .rposition(|entry| matches!(entry.record, Record::TurnEnd(_)))
        .map_or(0, |end| end + 1);
    let mut calls: Vec<TurnCall> = Vec::new();
    for (index, entry) in entries.iter().enumerate().skip(start) {
        let (call_id, rejected, source) = match &entry.record {
            Record::ToolCall(call) => (&call.call_id, false, CallSource::Item(&call.item)),
            Record::Acted(acted) => {
                let mut known = calls.iter_mut().rev();
                if let Some(known) = known.find(|known| known.call_id == acted.call_id) {
                    known.rejected = acted.rejected;
                    continue;
                }
                (&acted.call_id, acted.rejected, CallSource::Cut(acted))
            }
            _ => continue,
        };
        calls.push(TurnCall {
            index,
            call_id,
            rejected,
            source,
        });
    }
    // A crash leaves calls after the last turn_end that belong only to replay.
    calls.drain(..calls.len().saturating_sub(count));
    calls
}

/// What the reviewer still sees of the running turn's calls before `cut`, for a compaction.
pub(super) fn acted_before(history: &History, cut: usize, count: usize) -> io::Result<Vec<Record>> {
    let calls = turn_calls(history.entries(), count);
    let mut acted = (calls.iter().rev())
        .filter_map(|call| Some((call.index, call.read(history).transpose()?)))
        .take(REVIEW_OTHER_ACTIONS)
        .filter(|(index, _)| *index < cut)
        .map(|(_, acted)| acted.map(|acted| Record::Acted(Box::new(acted))))
        .collect::<io::Result<Vec<Record>>>()?;
    acted.reverse();
    Ok(acted)
}

/// A call as the reviews of later calls show it.
pub(super) fn acted(call: &Call, rejected: bool) -> Acted {
    let name = tool_name(call.namespace.as_deref(), &call.name).into_owned();
    Acted {
        call_id: call.call_id.clone(),
        name,
        arguments: approvals::action_arguments(&call.input),
        rejected,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use serde_json::value::to_raw_value;

    use super::*;
    use crate::session::record::ToolCall;
    use crate::session::tests::history_of;

    /// Only a log that something damaged has such a call.
    #[test]
    fn a_logged_call_that_does_not_parse_is_left_out_of_reviews() {
        let call = |id: &str, item| {
            Record::ToolCall(ToolCall {
                call_id: id.to_owned(),
                name: "read".to_owned(),
                item: to_raw_value(&item).unwrap(),
            })
        };
        let whole =
            json!({"type": "function_call", "call_id": "b", "name": "read", "arguments": "{}"});
        let (_home, history) = history_of(vec![
            call(
                "a",
                json!({"type": "function_call", "call_id": "a", "name": 1}),
            ),
            call("b", whole),
            call("c", json!({"type": "unheard_of", "call_id": "c"})),
        ]);

        let kept = acted_before(&history, history.entries().len(), 3).unwrap();
        assert!(matches!(&*kept, [Record::Acted(acted)] if acted.call_id == "b"));
        let seen = ReviewContext::read(&history, 0, &[], "d", 3).unwrap();
        assert_eq!(seen.actions.len(), 1);
    }
}
