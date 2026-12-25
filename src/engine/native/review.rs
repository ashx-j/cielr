//! The engine's review step in mode `auto`: what the reviewer sees of a thread, and the log's
//! line about its decision.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::Instant;

use super::bodies::PrefixBody;
use super::{
    CHANGED_MEANWHILE, Call, Log, NAMESPACE, Turn, UNLOGGED_REVIEW, blocking, lock, named,
};
use crate::approvals::files::{ChangedFiles, Content, FileHash, Pending};
use crate::approvals::{
    self, Action, ActionState, LastAsked, Owner, Patience, ReviewInput, ReviewModel, Target,
    Verdict, needs_review,
};
use crate::engine::changed::Changes;
use crate::engine::{Prompt, Sink};
use crate::limits::{REVIEW_OTHER_ACTIONS, REVIEW_REJECTIONS};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt;
use crate::session::record::{Acted, Asked, Entry, Record, Subject};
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
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// The Auto reviewer's verdict on `call` of `owner`'s tool, which lands in `target`. A call
    /// that needs no review is allowed, but a `write` or `edit` always gets one while a background
    /// command runs that may load the file later. A steering message that arrives while a review runs may
    /// change what the user wants, so the call is reviewed again with it. Each decision is
    /// logged with the time its review took.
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
        loop {
            self.sink.delivered().await;
            let (seen, waiting) = {
                let (state, log) = (thread.state.borrow(), lock(&thread.log));
                let turn = state.turn.as_ref().expect("a running turn has its slot");
                let mut seen = ReviewContext::read(&log, &turn.queue, &call.call_id);
                seen.rejections = state.rejections.latest(REVIEW_REJECTIONS);
                if let (Input::BashStop(args), Some(command)) = (&call.input, self.stopped_by(call))
                {
                    seen.actions.push(Action {
                        name: format!("bash (background command {})", args.task_id),
                        arguments: approvals::shown_arguments(&command),
                        state: ActionState::Ran,
                    });
                }
                (seen, turn.queue.len())
            };
            let files = match &command {
                None => ChangedFiles::default(),
                Some(command) => self.changed_files(command).await,
            };
            let pending = match self.pending(&call.input, lands).await {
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
                rejections: &seen.rejections,
                files: Some(&files),
                pending: pending.as_ref(),
            };
            let started = Instant::now();
            let mut verdict =
                approvals::review(&thread.client, model, &input, Patience::default()).await;
            // A process an earlier command left running may have changed them during the review.
            if matches!(verdict, Verdict::Allow { .. }) {
                let changed = match &command {
                    Some(command) => self.changed_files(command).await != files,
                    None => self.pending(&call.input, lands).await.as_ref() != Ok(&pending),
                };
                if changed {
                    verdict = Verdict::block(CHANGED_MEANWHILE);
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

    /// The command that `call`, a `bash_stop`, stops.
    pub(super) fn stopped_by(&self, call: &Call) -> Option<String> {
        let Input::BashStop(args) = &call.input else {
            return None;
        };
        let started = self.thread.context.commands.started(&args.task_id)?;
        Some(started.command)
    }

    /// The files the agent changed without a review, as they are now, for a review of `command`.
    async fn changed_files(&self, command: &str) -> ChangedFiles {
        let files = self.read_changed(command, ChangedFiles::read).await;
        files.unwrap_or_default()
    }

    /// `Pending::read` for the file `input` changes at `target`.
    async fn pending(
        &self,
        input: &Input,
        target: Option<&Target>,
    ) -> Result<Option<Pending>, String> {
        let Some(Target { path, .. }) = target else {
            return Ok(None);
        };
        let state = self.change_state(path);
        let (input, path, context) = (input.clone(), path.to_owned(), self.thread.context.clone());
        let read = blocking(move || {
            let workspace = tools::real(&context.cwd).unwrap_or(context.cwd.clone());
            let private = Private::of(&context);
            Ok(Pending::read(&input, &path, state, &workspace, &private))
        });
        read.await.unwrap_or(Ok(None))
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
    actions: Vec<Action>,
    rejections: Vec<Subject>,
}

impl ReviewContext {
    /// Reads the log and the steering messages in `queue` for a review of call `call_id`.
    /// Tool results are never read, and of a prompt only its `Asked`.
    fn read(log: &Log, queue: &VecDeque<Prompt>, call_id: &str) -> ReviewContext {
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

        let calls = turn_actions(entries);
        let pending = (calls.iter()).position(|(_, acted)| acted.call_id == call_id);
        let pending = pending.unwrap_or(calls.len());
        let from = pending.saturating_sub(REVIEW_OTHER_ACTIONS);
        let actions = (calls.into_iter().enumerate())
            .filter(|(index, _)| *index != pending)
            .skip(from)
            .take(REVIEW_OTHER_ACTIONS)
            .map(|(index, (_, acted))| Action {
                name: acted.name,
                arguments: acted.arguments,
                state: match acted.rejected {
                    true => ActionState::Rejected,
                    false if index > pending => ActionState::Waiting,
                    false => ActionState::Ran,
                },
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

/// The calls since the last `turn_end` with the index of each one's entry, also the ones that
/// compactions cut away, oldest first.
fn turn_actions(entries: &[Entry]) -> Vec<(usize, Acted)> {
    let start = (entries.iter())
        .rposition(|entry| matches!(entry.record, Record::TurnEnd(_)))
        .map_or(0, |end| end + 1);
    let mut actions: Vec<(usize, Acted)> = Vec::new();
    for (index, entry) in entries.iter().enumerate().skip(start) {
        match &entry.record {
            Record::ToolCall(call) => {
                let Ok(ItemView::FunctionCall {
                    call_id,
                    namespace,
                    name,
                    arguments,
                }) = responses::view(&call.item)
                else {
                    continue;
                };
                let call = Call {
                    input: Input::parse(named(namespace.as_deref(), &name), &arguments),
                    call_id: call_id.into_owned(),
                    namespace: namespace.map(Cow::into_owned),
                    name: name.into_owned(),
                };
                actions.push((index, self::acted(&call, false)));
            }
            Record::Acted(acted) => {
                let mut known = actions.iter_mut();
                match known.find(|(_, known)| known.call_id == acted.call_id) {
                    Some((_, known)) => known.rejected = acted.rejected,
                    None => actions.push((index, acted.clone())),
                }
            }
            _ => {}
        }
    }
    actions
}

/// What the reviewer still sees of the running turn's calls before `cut`, for a compaction.
pub(super) fn acted_before(entries: &[Entry], cut: usize) -> Vec<Record> {
    let actions = turn_actions(entries);
    let from = actions.len().saturating_sub(REVIEW_OTHER_ACTIONS);
    (actions.into_iter().skip(from))
        .filter(|(index, _)| *index < cut)
        .map(|(_, acted)| Record::Acted(acted))
        .collect()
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
