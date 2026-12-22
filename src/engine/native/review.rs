//! The engine's review step in mode `auto`: what the reviewer sees of a thread, and the log's
//! line about its decision, and what the log knows of the files the agent changed.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::bodies::PrefixBody;
use super::{
    CHANGED_MEANWHILE, Call, Log, NAMESPACE, Turn, UNLOGGED_REVIEW, UNREADABLE_LOG, blocking, lock,
    named,
};
use crate::approvals::files::{self, ChangedFiles, Content, NamedChange};
use crate::approvals::{
    self, Action, ActionState, LastAsked, Owner, ReviewInput, ReviewModel, Target, Verdict,
    needs_review,
};
use crate::engine::{Failure, Sink};
use crate::limits::{REVIEW_OTHER_ACTIONS, REVIEW_REJECTIONS, REVIEW_TIMEOUT};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt;
use crate::session::history::History;
use crate::session::record::{Acted, Asked, ChangeState, Changed, Entry, Lines, LogItem, Record};
use crate::tools::{self, Input, Private};

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// The Auto reviewer's verdict on `call` of `owner`'s tool, which lands in `target`. A call
    /// that needs no review is allowed. A steering message that arrives while a review runs may
    /// change what the user wants, so the call is reviewed again with it. Each decision is
    /// logged with the time its review took. A block comes with the changed files it is about,
    /// which `Verdict::Block` names.
    pub(super) async fn review(
        &self,
        call: &Call,
        owner: Owner,
        target: Option<&Target>,
        model: &ReviewModel,
    ) -> (Verdict, Vec<Content>) {
        let thread = self.thread;
        let name = tool_name(call.namespace.as_deref(), &call.name);
        let action = approvals::Call {
            owner,
            name: &name,
            input: &call.input,
        };
        if !needs_review(&action, target) {
            return (Verdict::Allow { safe: Vec::new() }, Vec::new());
        }
        // A `write` or `edit` runs no file, so its review shows none and leaves them unseen.
        let command = match &call.input {
            Input::Write(_) | Input::Edit(_) => None,
            Input::Bash(args) => Some(args.command.clone()),
            other => Some(other.json()),
        };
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
            let read = move |log: &mut Log| ReviewContext::read(log, &queued, &id);
            let Ok(mut seen) = thread.with_log(read).await else {
                return (Verdict::block(UNREADABLE_LOG), Vec::new());
            };
            if let (Input::BashStop(args), Some(command)) = (&call.input, self.stopped_by(call)) {
                seen.actions.push(Action {
                    name: format!("bash (background command {})", args.task_id),
                    arguments: approvals::shown_arguments(&command),
                    state: ActionState::Ran,
                });
            }
            let files = match &command {
                None => ChangedFiles::default(),
                Some(command) => self.changed_files(command).await,
            };
            let input = ReviewInput {
                workspace: &thread.context.cwd,
                instructions: seen.instructions.as_deref(),
                asked: &seen.asked,
                other_actions: &seen.actions,
                action,
                target,
                rejections: &rejections,
                files: Some(&files),
            };
            let started = Instant::now();
            let mut verdict =
                approvals::review(&thread.client, model, &input, REVIEW_TIMEOUT).await;
            // A process an earlier command left running may have changed them during the review.
            if let Some(command) = &command
                && matches!(verdict, Verdict::Allow { .. })
                && self.changed_files(command).await != files
            {
                verdict = Verdict::block(CHANGED_MEANWHILE);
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
                Verdict::Allow { safe } if logged.is_ok() => {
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
            return (verdict, cited);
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
    async fn hash(&self, path: &Path) -> Option<String> {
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
}

impl ReviewContext {
    /// Reads the log for a review of call `call_id`, with `queue`, the user's words in the waiting
    /// steering messages. Of the request items it reads only the calls it shows.
    fn read(log: &Log, queue: &[Asked], call_id: &str) -> io::Result<ReviewContext> {
        let instructions = (log.history.prefix())
            .and_then(|prefix| serde_json::from_str::<PrefixBody>(prefix.get()).ok())
            .and_then(|body| prompt::instructions(&body.system_prompt).map(str::to_owned));
        let entries = log.history.entries();
        let logged = entries.iter().filter_map(|entry| match &entry.record {
            Record::Asked(asked) => Some((asked.order, asked)),
            _ => None,
        });
        let queued = (queue.iter()).map(|asked| (log.order_base + asked.order, asked));
        let mut asked: Vec<(u64, &Asked)> = logged.chain(queued).collect();
        asked.sort_by_key(|(order, _)| *order);
        let mut last = LastAsked::default();
        let mut asked: Vec<Asked> = (asked.into_iter().rev())
            .map(|(_, asked)| asked)
            .filter(|asked| last.takes(asked))
            .cloned()
            .collect();
        asked.reverse();

        let calls = turn_calls(entries);
        let pending = (calls.iter()).position(|call| call.call_id == call_id);
        let pending = pending.unwrap_or(calls.len());
        let from = pending.saturating_sub(REVIEW_OTHER_ACTIONS);
        let actions = (calls.into_iter().enumerate())
            .filter(|(index, _)| *index != pending)
            .skip(from)
            .take(REVIEW_OTHER_ACTIONS)
            .map(|(index, call)| {
                let acted = call.read(&log.history)?;
                Ok(Action {
                    name: acted.name,
                    arguments: acted.arguments,
                    state: match acted.rejected {
                        true => ActionState::Rejected,
                        false if index > pending => ActionState::Waiting,
                        false => ActionState::Ran,
                    },
                })
            })
            .collect::<io::Result<_>>()?;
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
    fn read(&self, history: &History) -> io::Result<Acted> {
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
                    return Err(io::ErrorKind::InvalidData.into());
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
        Ok(Acted {
            rejected: self.rejected,
            ..acted
        })
    }
}

/// The calls since the last `turn_end`, also the ones that compactions cut away, oldest first.
fn turn_calls(entries: &[Entry]) -> Vec<TurnCall<'_>> {
    let start = (entries.iter())
        .rposition(|entry| matches!(entry.record, Record::TurnEnd(_)))
        .map_or(0, |end| end + 1);
    let mut calls: Vec<TurnCall> = Vec::new();
    for (index, entry) in entries.iter().enumerate().skip(start) {
        let (call_id, rejected, source) = match &entry.record {
            Record::ToolCall(call) => (&call.call_id, false, CallSource::Item(&call.item)),
            Record::Acted(acted) => {
                let mut known = calls.iter_mut();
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
    calls
}

/// What the reviewer still sees of the running turn's calls before `cut`, for a compaction.
pub(super) fn acted_before(history: &History, cut: usize) -> io::Result<Vec<Record>> {
    let calls = turn_calls(history.entries());
    let from = calls.len().saturating_sub(REVIEW_OTHER_ACTIONS);
    (calls.into_iter().skip(from))
        .filter(|call| call.index < cut)
        .map(|call| call.read(history).map(Record::Acted))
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
