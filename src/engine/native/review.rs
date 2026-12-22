//! The engine's review step in mode `auto`: what the reviewer sees of a thread, and the log's
//! line about its decision, and what the log knows of the files the agent changed.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::bodies::PrefixBody;
use super::{
    CHANGED_MEANWHILE, Call, Log, NAMESPACE, Turn, UNLOGGED_REVIEW, blocking, lock, named,
};
use crate::approvals::files::{self, ChangedFiles, Content, NamedChange, Pending};
use crate::approvals::{
    self, Action, ActionState, LastAsked, Owner, Patience, ReviewInput, ReviewModel, Target,
    Verdict, needs_review,
};
use crate::engine::{Failure, Prompt, Sink};
use crate::limits::{REVIEW_OTHER_ACTIONS, REVIEW_REJECTIONS};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt;
use crate::session::record::{Acted, Asked, ChangeState, Changed, Entry, Lines, Record, Subject};
use crate::tools::{self, Input, Private};

/// What `Turn::review` made of a call.
pub(super) struct Reviewed {
    pub verdict: Verdict,
    /// The changed files the block is about, which `Verdict::Block` names.
    pub cited: Vec<Content>,
    /// The hash of the content the call would give its file, when any command may run that.
    pub judged: Option<String>,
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

    /// The files the command of `call` may name that hold changes no review saw.
    pub(super) async fn named_changes(&self, call: &Call) -> Vec<NamedChange> {
        let Input::Bash(args) = &call.input else {
            return Vec::new();
        };
        let named = self.read_changed(&args.command, files::named).await;
        let mut named = named.unwrap_or_default();
        let writes = &self.thread.state.borrow().writes;
        for change in &mut named {
            let last = |uncovered: bool| {
                let counts = |(path, covered): &(PathBuf, bool)| {
                    *path == change.path && !(uncovered && *covered)
                };
                writes.iter().rposition(counts).map_or(0, |at| at + 1)
            };
            (change.writes, change.uncovered) = (last(false), last(true));
        }
        named
    }

    /// Runs `read` on the blocking pool, with the changed files, `command`, the workspace and the
    /// private paths. `None` when the agent changed no file.
    async fn read_changed<R: Send + 'static>(
        &self,
        command: &str,
        read: fn(&[Changed], &str, &Path, &Private) -> R,
    ) -> Option<R> {
        let changed: Vec<Changed> = {
            let log = lock(&self.thread.log);
            let latest = files::latest(log.history.entries());
            latest.into_iter().cloned().collect()
        };
        if changed.is_empty() {
            return None;
        }
        let (command, context) = (command.to_owned(), self.thread.context.clone());
        let work = move || {
            // The paths of the records have their symlinks followed.
            let workspace = tools::real(&context.cwd).unwrap_or(context.cwd.clone());
            read(&changed, &command, &workspace, &Private::of(&context))
        };
        match tokio::task::spawn_blocking(work).await {
            Ok(result) => Some(result),
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    /// Marks `cited`, the files a request named as the reason of its block, as accepted by the user,
    /// except the ones a process changed while the request was open.
    pub(super) async fn accept(&self, cited: Vec<Content>) {
        let mut records = Vec::new();
        for content in cited {
            if self.hash(&content.path).await == content.hash {
                records.push(content.into_seen());
            }
        }
        // Without these lines cielR asks once more.
        let _ = self.append(records, false).await;
    }

    /// Logs that the call about to change the file at `path` was not reviewed. A file with unseen
    /// changes keeps its `before` and becomes the latest one, which a review shows first. `covered` when an `allow_always` of the user covers it. Returns what
    /// `log_failed` needs when the call then fails.
    pub(super) async fn log_unseen(&self, path: &Path, covered: bool) -> Result<Earlier, Failure> {
        let (now, hash) = self.content(path).await?;
        let (before, state) = match self.change_state(path) {
            Some(ChangeState::Unseen { before }) => (before, None),
            state => (now, Some(state.unwrap_or(ChangeState::Unchanged))),
        };
        if state.is_some() || !self.changed_last(path) {
            self.log_change(path, ChangeState::Unseen { before })
                .await?;
        }
        let write = (path.to_owned(), covered);
        self.thread.state.borrow_mut().writes.push(write);
        Ok(Earlier { state, hash })
    }

    /// Takes back what `log_unseen` noted for a call that failed, when the file at `path` still
    /// holds what it held.
    pub(super) async fn log_failed(&self, path: &Path, earlier: Earlier) -> Result<(), Failure> {
        let (_, hash) = self.content(path).await?;
        if hash.is_none() || hash != earlier.hash {
            return Ok(());
        }
        self.thread.state.borrow_mut().writes.pop();
        match earlier.state {
            Some(state) => self.log_change(path, state).await,
            None => Ok(()),
        }
    }

    async fn content(&self, path: &Path) -> Result<(Option<Lines>, Option<String>), Failure> {
        let (path, context) = (path.to_owned(), self.thread.context.clone());
        blocking(move || Ok(files::content(&path, &Private::of(&context)))).await
    }

    /// The hash of the file at `path`. `None` when it cannot be read.
    pub(super) async fn hash(&self, path: &Path) -> Option<String> {
        self.content(path).await.ok().and_then(|(_, hash)| hash)
    }

    async fn log_change(&self, path: &Path, state: ChangeState) -> Result<(), Failure> {
        let path = path.to_owned();
        self.append(vec![Record::Changed(Changed { path, state })], false)
            .await
    }

    /// Logs that all of the file at `path` was approved, when the log says otherwise.
    pub(super) async fn log_seen(&self, path: &Path) -> Result<(), Failure> {
        match self.change_state(path) {
            None => Ok(()),
            Some(_) => self.log_change(path, ChangeState::Seen).await,
        }
    }

    fn change_state(&self, path: &Path) -> Option<ChangeState> {
        let log = lock(&self.thread.log);
        let mut entries = log.history.entries().iter().rev();
        entries.find_map(|entry| match &entry.record {
            Record::Changed(changed) if changed.path == path => Some(changed.state.clone()),
            _ => None,
        })
    }

    /// Whether the log's latest `changed` record is about `path`.
    fn changed_last(&self, path: &Path) -> bool {
        let log = lock(&self.thread.log);
        let mut entries = log.history.entries().iter().rev();
        let last = entries.find_map(|entry| match &entry.record {
            Record::Changed(changed) => Some(changed.path == path),
            _ => None,
        });
        last == Some(true)
    }
}

/// A file right before a call that changes it without a review.
pub(super) struct Earlier {
    /// The state to go back to. `None` when the file had unseen changes already.
    state: Option<ChangeState>,
    hash: Option<String>,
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
