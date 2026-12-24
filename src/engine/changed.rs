//! What a thread knows of the files the agent changed without a review ("Files changed without a
//! review" in `reference/contract.md`): which ones a command names, so that it ends an
//! `allow_always`, and what the log says about each. Both engines' turns share it.
//! `approvals::files` reads the files.

use std::cell::RefMut;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::value::RawValue;

use super::Failure;
use super::log::{Log, blocking, lock};
use crate::approvals::Target;
use crate::approvals::files::{self, Content, NamedChange};
use crate::session::record::{Body, ChangeState, Changed, Lines, Record};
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
    /// What the file holds, when `still_lands_in` read it.
    pub now: Option<Now>,
}

/// What a file holds right before a call changes it without an approval: its lines and its hash
/// (`files::content`).
type Now = (Option<Lines>, Option<String>);

/// Reads the file at `path`, on the blocking pool. One with `unseen` changes keeps the lines the log
/// holds from before them, so only its hash is read.
fn read_now(path: &Path, unseen: bool, context: &ToolContext) -> Now {
    let private = Private::of(context);
    match unseen {
        true => (None, files::content_hash(path, &private)),
        false => files::content(path, &private),
    }
}

fn is_unseen(state: &Option<ChangeState>) -> bool {
    matches!(state, Some(ChangeState::Unseen { .. }))
}

/// The `write` and `edit` calls that ran without an approval of that very call since the thread was
/// opened, numbered from 1.
#[derive(Default)]
pub(super) struct Writes {
    /// The number of the last one. A call that failed keeps its number.
    pub last: usize,
    files: HashMap<PathBuf, LastWrites>,
}

/// The numbers of the last writes of a file, or 0.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct LastWrites {
    any: usize,
    /// The last one that no `allow_always` covered.
    uncovered: usize,
}

impl Writes {
    /// Counts a write of `path` and returns what `undo` needs.
    fn add(&mut self, path: &Path, covered: bool) -> LastWrites {
        self.last += 1;
        let file = self.files.entry(path.to_owned()).or_default();
        let before = *file;
        file.any = self.last;
        if !covered {
            file.uncovered = self.last;
        }
        before
    }

    /// Takes back the last write of `path`, which left the file as it was.
    fn undo(&mut self, path: &Path, before: LastWrites) {
        self.files.insert(path.to_owned(), before);
    }

    fn of(&self, path: &Path) -> LastWrites {
        self.files.get(path).copied().unwrap_or_default()
    }
}

pub(super) trait Changes<B: Body = Box<RawValue>> {
    fn log(&self) -> &Arc<Mutex<Log<B>>>;
    fn context(&self) -> &ToolContext;
    fn writes(&self) -> RefMut<'_, Writes>;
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
            now,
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
        let earlier = match self.log_unseen(&path, covered, now).await {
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
            let LastWrites { any, uncovered } = writes.of(&change.path);
            (change.writes, change.uncovered) = (any, uncovered);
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

    /// Whether `location` still lands in `target`, as `lands_in` found before the call was allowed. A
    /// call that is not `approved` changes the file next, so this reads what it holds in the same
    /// trip to the blocking pool.
    async fn still_lands_in(
        &self,
        location: Option<&Path>,
        target: Option<&Target>,
        approved: bool,
    ) -> (bool, Option<Now>) {
        let (Some(location), Some(target)) = (location, target) else {
            return (location.is_none() && target.is_none(), None);
        };
        let unseen = !approved && is_unseen(&self.change_state(&target.path));
        let (location, target) = (location.to_owned(), target.clone());
        let context = self.context().clone();
        let read = blocking(move || {
            if Target::of(&location, &context.cwd).as_ref() != Some(&target) {
                return Ok((false, None));
            }
            let now = || read_now(&target.path, unseen, &context);
            Ok((true, (!approved).then(now)))
        });
        read.await.unwrap_or((false, None))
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
    /// when an `allow_always` of the user covers it. `now` is what the file holds, if that was read
    /// already. Returns what `log_failed` needs when the call then fails.
    async fn log_unseen(
        &self,
        path: &Path,
        covered: bool,
        now: Option<Now>,
    ) -> Result<Earlier, Failure> {
        let state = self.change_state(path);
        let (lines, hash) = match now {
            Some(now) => now,
            None => {
                let (unseen, context) = (is_unseen(&state), self.context().clone());
                let path = path.to_owned();
                blocking(move || Ok(read_now(&path, unseen, &context))).await?
            }
        };
        let (before, state) = match state {
            Some(ChangeState::Unseen { before }) => (before, None),
            state => (lines, Some(state.unwrap_or(ChangeState::Unchanged))),
        };
        if state.is_some() || !self.changed_last(path) {
            self.log_change(path, ChangeState::Unseen { before })
                .await?;
        }
        let writes = self.writes().add(path, covered);
        Ok(Earlier {
            state,
            hash,
            writes,
        })
    }

    /// Takes back what `log_unseen` noted for a call that failed, when the file at `path` still
    /// holds what it held.
    async fn log_failed(&self, path: &Path, earlier: Earlier) -> Result<(), Failure> {
        let hash = self.hash(path).await;
        if hash.is_none() || hash != earlier.hash {
            return Ok(());
        }
        self.writes().undo(path, earlier.writes);
        match earlier.state {
            Some(state) => self.log_change(path, state).await,
            None => Ok(()),
        }
    }

    /// The hash of the file at `path`. `None` when it cannot be read.
    async fn hash(&self, path: &Path) -> Option<String> {
        let (path, context) = (path.to_owned(), self.context().clone());
        let hash = blocking(move || Ok(files::content_hash(&path, &Private::of(&context)))).await;
        hash.ok().flatten()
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
    writes: LastWrites,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_keep_the_last_numbers_of_each_file_and_forget_a_failed_one() {
        let (a, b) = (Path::new("/a"), Path::new("/b"));
        let mut writes = Writes::default();
        for _ in 0..100 {
            writes.add(a, true);
        }
        writes.add(b, false);
        writes.add(a, false);
        writes.add(a, true);
        let file = |any, uncovered| LastWrites { any, uncovered };
        assert_eq!(
            (writes.of(a), writes.of(b)),
            (file(103, 102), file(101, 101))
        );
        assert_eq!(writes.files.len(), 2);

        let before = writes.add(b, false);
        writes.undo(b, before);
        assert_eq!(writes.of(b), file(101, 101));
        writes.add(b, true);
        assert_eq!(writes.of(b), file(105, 101));
    }
}
