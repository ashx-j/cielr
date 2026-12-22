//! What a thread knows of the files the agent changed without a review ("Files changed without a
//! review" in `reference/contract.md`): which ones a command names, so that it ends an
//! `allow_always`, and what the log says about each. Both engines' turns share it.
//! `approvals::files` reads the files.

use std::cell::RefMut;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::Failure;
use super::log::{Log, blocking, lock};
use crate::approvals::Target;
use crate::approvals::files::{self, Content, NamedChange};
use crate::session::record::{ChangeState, Changed, Lines, Record};
use crate::tools::{self, Input, Private, ToolContext, ToolOutput, failure};

/// A call that may run.
#[derive(Default)]
pub(super) struct Granted {
    /// Where a `write` or `edit` lands.
    pub target: Option<Target>,
    /// The user or a review saw this very call, so what it writes needs no other review.
    pub approved: bool,
    /// An `allow_always` of the user covers the call.
    pub covered: bool,
    /// The `Toolbox::grant` that `allow_always` was for.
    pub grant: Option<String>,
    /// The reviewer said that the background command loads no project file after its start.
    pub loads_once: bool,
    /// The hash of the content a review judged safe for any command to run (`Pending::judged_safe`).
    pub judged: Option<String>,
    /// The result of an `edit` that does not fit its file, which must not run.
    pub unfit: Option<String>,
}

pub(super) trait Changes {
    fn log(&self) -> &Arc<Mutex<Log>>;
    fn context(&self) -> &ToolContext;
    /// The file of each `write` and `edit` that ran without an approval of that very call since
    /// the thread was opened, and whether an `allow_always` covered it.
    fn writes(&self) -> RefMut<'_, Vec<(PathBuf, bool)>>;
    async fn append(&self, records: Vec<Record>) -> Result<(), Failure>;

    /// Runs `run`, a call with `input`. The log says beforehand that a file will hold changes no
    /// review saw, and afterwards that an approved `write` replaced them.
    async fn run_changing(
        &self,
        input: &Input,
        granted: Granted,
        run: impl Future<Output = ToolOutput>,
    ) -> ToolOutput {
        let Granted {
            target,
            approved,
            covered,
            judged,
            ..
        } = granted;
        let Some(Target { path, .. }) = target else {
            return run.await;
        };
        if approved {
            let output = run.await;
            // An approved `edit` shows only a part of the file, so it leaves the rest unseen.
            if matches!(input, Input::Write(_)) && !output.is_error {
                // Without the line a later review shows the file once more.
                let _ = self.log_seen(&path).await;
            }
            return output;
        }
        let earlier = match self.log_unseen(&path, covered).await {
            Ok(earlier) => earlier,
            Err(broken) => return failure(broken.message),
        };
        let output = run.await;
        if output.is_error {
            // Without the line the file counts as changed.
            let _ = self.log_failed(&path, earlier).await;
        } else if judged.is_some() && self.hash(&path).await == judged {
            let _ = self.log_seen(&path).await;
        }
        output
    }

    /// The files the command of a call with `input` may name that hold changes no review saw.
    async fn named_changes(&self, input: &Input) -> Vec<NamedChange> {
        let Input::Bash(args) = input else {
            return Vec::new();
        };
        let named = self.read_changed(&args.command, files::named).await;
        let mut named = named.unwrap_or_default();
        let writes = self.writes();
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
            let log = lock(self.log());
            let latest = files::latest(log.history.entries());
            latest.into_iter().cloned().collect()
        };
        if changed.is_empty() {
            return None;
        }
        let (command, context) = (command.to_owned(), self.context().clone());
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
    async fn accept(&self, cited: Vec<Content>) {
        let mut records = Vec::new();
        for content in cited {
            if self.hash(&content.path).await == content.hash {
                records.push(content.into_seen());
            }
        }
        // Without these lines cielR asks once more.
        let _ = self.append(records).await;
    }

    /// Logs that the call about to change the file at `path` was not reviewed. A file with unseen
    /// changes keeps its `before` and becomes the latest one, which a review shows first. `covered`
    /// when an `allow_always` of the user covers it. Returns what `log_failed` needs when the call
    /// then fails.
    async fn log_unseen(&self, path: &Path, covered: bool) -> Result<Earlier, Failure> {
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
        self.writes().push(write);
        Ok(Earlier { state, hash })
    }

    /// Takes back what `log_unseen` noted for a call that failed, when the file at `path` still
    /// holds what it held.
    async fn log_failed(&self, path: &Path, earlier: Earlier) -> Result<(), Failure> {
        let (_, hash) = self.content(path).await?;
        if hash.is_none() || hash != earlier.hash {
            return Ok(());
        }
        self.writes().pop();
        match earlier.state {
            Some(state) => self.log_change(path, state).await,
            None => Ok(()),
        }
    }

    async fn content(&self, path: &Path) -> Result<(Option<Lines>, Option<String>), Failure> {
        let (path, context) = (path.to_owned(), self.context().clone());
        blocking(move || Ok(files::content(&path, &Private::of(&context)))).await
    }

    /// The hash of the file at `path`. `None` when it cannot be read.
    async fn hash(&self, path: &Path) -> Option<String> {
        self.content(path).await.ok().and_then(|(_, hash)| hash)
    }

    async fn log_change(&self, path: &Path, state: ChangeState) -> Result<(), Failure> {
        let path = path.to_owned();
        self.append(vec![Record::Changed(Changed { path, state })])
            .await
    }

    /// Logs that all of the file at `path` was approved, when the log says otherwise.
    async fn log_seen(&self, path: &Path) -> Result<(), Failure> {
        match self.change_state(path) {
            None => Ok(()),
            Some(_) => self.log_change(path, ChangeState::Seen).await,
        }
    }

    fn change_state(&self, path: &Path) -> Option<ChangeState> {
        let log = lock(self.log());
        let mut entries = log.history.entries().iter().rev();
        entries.find_map(|entry| match &entry.record {
            Record::Changed(changed) if changed.path == path => Some(changed.state.clone()),
            _ => None,
        })
    }

    /// Whether the log's latest `changed` record is about `path`.
    fn changed_last(&self, path: &Path) -> bool {
        let log = lock(self.log());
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
