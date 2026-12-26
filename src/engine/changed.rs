//! What a thread knows of the files the agent changed without a review ("Files changed without a
//! review" in `reference/contract.md`): which ones a command names, so that it ends an
//! `allow_always`, and what the log says about each. Both engines' turns share it.
//! `approvals::files` reads the files.

use std::cell::RefMut;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::value::RawValue;

use super::Failure;
use super::log::{Log, blocking, lock, read_failure};
use crate::approvals::Target;
use crate::approvals::files::{self, Content, FileHash, NamedChange};
use crate::session::history::History;
use crate::session::record::{Body, ChangeState, Changed, Record};
use crate::tools::{self, Input, MayChange, Private, ToolContext, ToolOutput, failure};

/// A call that may run.
#[derive(Default)]
pub(super) struct Granted {
    /// Where a `write` or `edit` lands.
    pub target: Option<Target>,
    /// The call runs wherever its path leads, as in mode `full`.
    pub anywhere: bool,
    /// The user or a review saw this very call, so what it writes needs no other review.
    pub approved: bool,
    /// An `allow_always` of the user covers the call.
    pub covered: bool,
    /// The `Toolbox::grant` that `allow_always` was for.
    pub grant: Option<String>,
    /// The reviewer said that the background command loads no project file after its start.
    pub loads_once: bool,
    /// The hash of the content a review judged safe for any command to run (`Pending::judged_safe`).
    pub judged: Option<FileHash>,
    /// The result of an `edit` that does not fit its file, which must not run.
    pub unfit: Option<String>,
}

impl Granted {
    pub fn may_change(&self) -> MayChange {
        match &self.target {
            _ if self.anywhere => MayChange::Anything,
            Some(target) => MayChange::Only(target.path.clone()),
            None => MayChange::Nothing,
        }
    }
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
pub(super) struct LastWrites {
    any: usize,
    /// The last one that no `allow_always` covered.
    uncovered: usize,
}

impl Writes {
    /// Counts a write of `path` and returns what `undo` needs.
    pub fn add(&mut self, path: &Path, covered: bool) -> LastWrites {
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
    pub fn undo(&mut self, path: &Path, before: LastWrites) {
        self.files.insert(path.to_owned(), before);
    }

    fn of(&self, path: &Path) -> LastWrites {
        self.files.get(path).copied().unwrap_or_default()
    }
}

pub(super) trait Changes<B: Body + Send + Sync + 'static = Box<RawValue>> {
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
        let is_write = matches!(input, Input::Write(_));
        self.run_change(is_write, granted, run).await
    }

    /// The same without the input, which `run` may own.
    async fn run_change(
        &self,
        is_write: bool,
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
            if is_write && !output.is_error {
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
        let changed: Vec<PathBuf> = {
            let log = lock(self.log());
            (files::latest(log.history.entries()).into_iter())
                .filter(|changed| matches!(changed.state, ChangeState::Unseen { .. }))
                .map(|changed| changed.path.clone())
                .collect()
        };
        if changed.is_empty() {
            return Vec::new();
        }
        let (command, cwd) = (args.command.clone(), self.context().cwd.clone());
        let named = blocking(move || {
            // The paths of the records have their symlinks followed.
            let workspace = tools::real(&cwd).unwrap_or(cwd);
            Ok(files::named(&changed, &command, &workspace))
        });
        let mut named = named.await.unwrap_or_default();
        let writes = self.writes();
        for change in &mut named {
            let LastWrites { any, uncovered } = writes.of(&change.path);
            (change.writes, change.uncovered) = (any, uncovered);
        }
        named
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
        let history = lock(self.log()).history.clone();
        let (named, context) = (path.to_owned(), self.context().clone());
        let noted = blocking(move || {
            Ok(Unseen::read(&history, named, &Private::of(&context)).map_err(read_failure))
        });
        let Unseen {
            state,
            hash,
            record,
        } = noted.await??;
        self.append(record.into_iter().collect()).await?;
        Ok(Earlier {
            state,
            hash,
            writes: self.writes().add(path, covered),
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
    async fn hash(&self, path: &Path) -> Option<FileHash> {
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
        let changed = change_state(&lock(self.log()).history, path).is_some();
        match changed {
            true => self.log_change(path, ChangeState::Seen).await,
            false => Ok(()),
        }
    }
}

/// The latest state of the file at `path`.
pub(super) fn change_state<'h, B: Body>(
    history: &'h History<B>,
    path: &Path,
) -> Option<&'h ChangeState<B>> {
    let mut entries = history.entries().iter().rev();
    entries.find_map(|entry| match &entry.record {
        Record::Changed(changed) if changed.path == path => Some(&changed.state),
        _ => None,
    })
}

/// What the log has to say before a call changes a file without a review.
pub(super) struct Unseen {
    /// `Earlier::state`.
    pub state: Option<ChangeState>,
    pub hash: Option<FileHash>,
    /// `None` when the log says it already.
    pub record: Option<Record>,
}

impl Unseen {
    /// Reads the file at `path`, and from the log the lines it had before its first unseen change.
    /// Blocks.
    pub fn read<B: Body>(
        history: &History<B>,
        path: PathBuf,
        private: &Private,
    ) -> io::Result<Unseen> {
        let mut entries = history.entries().iter().rev();
        let last = entries.find_map(|entry| match &entry.record {
            Record::Changed(changed) => Some(&changed.path),
            _ => None,
        });
        let is_last = last == Some(&path);
        let (hash, before, state) = match change_state(history, &path) {
            Some(ChangeState::Unseen { .. }) if is_last => {
                return Ok(Unseen {
                    state: None,
                    hash: files::content_hash(&path, private),
                    record: None,
                });
            }
            Some(ChangeState::Unseen { before }) => {
                let before = before.as_ref().map(|lines| history.read(lines));
                (
                    files::content_hash(&path, private),
                    before.transpose()?,
                    None,
                )
            }
            state => {
                let seen = matches!(state, Some(ChangeState::Seen));
                let (now, hash) = files::content(&path, private);
                let state = match seen {
                    true => ChangeState::Seen,
                    false => ChangeState::Unchanged,
                };
                (hash, now.map(|lines| lines.to_json()), Some(state))
            }
        };
        let state_now = ChangeState::Unseen { before };
        Ok(Unseen {
            state,
            hash,
            record: Some(Record::Changed(Changed {
                path,
                state: state_now,
            })),
        })
    }
}

/// A file right before a call that changes it without a review.
pub(super) struct Earlier {
    /// The state to go back to. `None` when the file had unseen changes already.
    pub state: Option<ChangeState>,
    pub hash: Option<FileHash>,
    pub writes: LastWrites,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tools::CancelSignal;
    use crate::tools::test_support::{Scratch, link_folder, text, write_file};

    /// The path of the call was a folder when it was approved, and is a link to another one now.
    #[test]
    fn a_grant_for_1_file_changes_no_other_one() {
        let scratch = Scratch::new();
        let context = scratch.context();
        for folder in ["approved", "other"] {
            std::fs::create_dir(scratch.path(folder)).unwrap();
            write_file(&scratch.path(folder).join("a.txt"), "before");
        }
        let path = scratch.path("approved/a.txt");
        let target = Target::of(&path, &context.cwd);
        assert!(target.is_some());
        std::fs::rename(scratch.path("approved"), scratch.path("aside")).unwrap();
        link_folder(&scratch.path("other"), &scratch.path("approved"));

        let write = json!({"path": path.to_str(), "content": "after"});
        let edits = json!([{"oldText": "before", "newText": "after"}]);
        let edit = json!({"path": path.to_str(), "edits": edits});
        let run = |granted: &Granted| {
            [("edit", &edit), ("write", &write)].map(|(tool, arguments)| {
                let input = Input::parse(tools::find(tool), &arguments.to_string());
                let may = granted.may_change();
                tools::change(input, &may, &context, &CancelSignal::default())
            })
        };
        let of_1_file = Granted {
            target: target.clone(),
            ..Granted::default()
        };
        for output in run(&of_1_file) {
            assert_eq!((output.is_error, text(&output)), (true, tools::MOVED));
        }
        // A grant that names no file is none for a file.
        assert!(
            run(&Granted::default())
                .iter()
                .all(|output| output.is_error)
        );
        let other = scratch.path("other/a.txt");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "before");

        let of_all = Granted {
            anywhere: true,
            ..of_1_file
        };
        assert!(run(&of_all).iter().all(|output| !output.is_error));
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "after");
    }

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
