//! Background commands: `bash` with `background: true`, `bash_output` and `bash_stop`.
//!
//! A thread's [`Commands`] are part of its [`ToolContext`], so a call on any engine reaches them
//! through [`super::run`]. A task of its own follows each command (`follow`). It sleeps while the
//! command prints nothing and writes what it prints to the output file. Memory holds the output
//! only past the file's limit, and then its last `output::TAIL_BYTES`.
//!
//! A command ends when its shell does, at its timeout, or when it is stopped. Whatever is left
//! of its process group is killed then, so nothing it started outlives it.
//!
//! What the engine does with an exit:
//!
//! 1. [`Commands::unlogged`] and [`Commands::logged`]: writes it to the session log.
//! 2. [`Commands::unshown`]: sends the call's final update.
//! 3. [`Commands::told`]: once the model was told, by a notice (`engine::background`) or by the
//!    result of a call that names it (`Background::Told`).
//!
//! [`Commands::waking`] is what an idle thread wakes for, and [`Commands::quiet`] ends that. A
//! command the user stops ([`Commands::stop_for_user`]) never wakes it.

use std::collections::VecDeque;
use std::future::pending;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use tokio::time::Instant;

use super::bash::{self, PIPE_GRACE};
use super::output::{Counts, Order, OutputFile, Pipes, TAIL_BYTES, last_bytes, push_tail};
use super::saved::output_path;
use super::{Background, CancelSignal, ToolContext, ToolOutput, text_output};
use crate::limits::{
    BACKGROUND_COMMANDS_PER_THREAD, BACKGROUND_ENDED_KEPT, BACKGROUND_EXIT_OUTPUT_BYTES,
};
use crate::proc;
use crate::session::record::{BackgroundExit, BackgroundStart, ExitReason};
use crate::tasks;

/// Bytes read from a command at once. Each running command keeps a buffer of this size.
const READ_BYTES: usize = 16 * 1024;

/// What the 2 pipes of a command that ended may still hold, 64 KiB each on Linux.
const PIPES_HOLD_BYTES: usize = 128 * 1024;

/// The arguments of `bash_output` and `bash_stop`.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Args {
    pub task_id: String,
}

/// The background commands of one thread. A clone is the same commands.
#[derive(Debug, Clone, Default)]
pub struct Commands(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    /// Oldest first.
    list: Mutex<Vec<Command>>,
    /// Signalled when a command ends.
    changed: Notify,
    /// The foreground commands that left processes running, each with its process group.
    left: Mutex<Vec<(u32, String)>>,
}

#[derive(Debug)]
struct Command {
    task_id: String,
    call_id: String,
    command: String,
    path: PathBuf,
    written: Arc<Mutex<Written>>,
    stop: CancelSignal,
    stopped_by_user: bool,
    /// It may run or load project files again after it started. True until a review says no.
    reruns: bool,
    ended: Option<Ended>,
}

/// An ended command, and what is still to do about it.
#[derive(Debug)]
struct Ended {
    exit: Exit,
    at: Instant,
    logged: bool,
    shown: bool,
    told: bool,
    wakes: bool,
}

impl Ended {
    /// The exit, the first time only.
    fn show(&mut self) -> Option<Exit> {
        (!std::mem::replace(&mut self.shown, true)).then(|| self.exit.clone())
    }
}

/// How a command ended.
#[derive(Debug, Clone)]
pub struct Exit {
    pub task_id: String,
    /// The `bash` call that started it.
    pub call_id: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub reason: ExitReason,
    /// The last `BACKGROUND_EXIT_OUTPUT_BYTES` it printed.
    pub output: String,
}

/// What a command printed so far.
#[derive(Debug, Clone, Default)]
struct Written {
    counts: Counts,
    /// Bytes in the output file.
    saved: u64,
    /// The end of what the file no longer took.
    unsaved: VecDeque<u8>,
}

impl Written {
    /// The last `max` bytes, read on the blocking pool.
    async fn last(self, path: PathBuf, max: usize) -> Vec<u8> {
        let read = move || last_bytes(&path, self.saved, &Vec::from(self.unsaved), max);
        tasks::spawn_blocking(read).await.unwrap_or_default()
    }
}

impl Exit {
    fn record(&self, told: bool) -> BackgroundExit {
        BackgroundExit {
            command_id: self.task_id.clone(),
            exit_code: self.exit_code,
            reason: self.reason,
            told,
        }
    }
}

impl Commands {
    /// Starts `script` and returns the call's result. Without a `timeout` it may run for as long
    /// as the thread is open.
    pub(super) async fn start(
        &self,
        script: &str,
        timeout: Option<Duration>,
        call_id: &str,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, String> {
        self.check_room()?;
        let path = output_path(&ctx.output_dir, call_id);
        let (command, command_file) = bash::command(script, &ctx.cwd, &path).await?;
        let file = OutputFile::open(&ctx.output_dir, &path).await?;
        // Another call may have started one meanwhile. Nothing waits from here on.
        self.check_room()?;
        let child = match proc::spawn_apart(command) {
            Ok(child) => child,
            Err(error) => return Err(bash::could_not_start(error, &ctx.cwd).await),
        };
        let task_id = new_task_id();
        let (written, stop) = (Arc::default(), CancelSignal::default());
        let mut text = format!(
            "Started background command {task_id}. You get a notice when it ends. Its output goes to {}",
            path.display()
        );
        if let Some(timeout) = timeout {
            text.push_str(&format!(
                ". It stops after {} seconds",
                timeout.as_secs_f64()
            ));
        }
        self.list().push(Command {
            task_id: task_id.clone(),
            call_id: call_id.to_owned(),
            command: script.to_owned(),
            path: path.clone(),
            written: Arc::clone(&written),
            stop: stop.clone(),
            stopped_by_user: false,
            reruns: true,
            ended: None,
        });
        let (commands, id) = (self.clone(), task_id.clone());
        tasks::spawn(async move {
            let _command_file = command_file;
            let (exit_code, reason) = follow(child, file, &written, timeout, &stop).await;
            let written = lock(&written).clone();
            let output = written.last(path, BACKGROUND_EXIT_OUTPUT_BYTES).await;
            commands.end(&id, exit_code, reason, readable(&output));
        });
        Ok(ToolOutput {
            background: Some(Background::Started { task_id }),
            ..text_output(text)
        })
    }

    fn check_room(&self) -> Result<(), String> {
        let running = self.running().len();
        if running < BACKGROUND_COMMANDS_PER_THREAD {
            return Ok(());
        }
        Err(format!(
            "{running} background commands already run, the most a thread may have. Stop one with bash_stop first."
        ))
    }

    fn end(&self, task_id: &str, exit_code: Option<i32>, reason: ExitReason, output: String) {
        if let Some(command) = (self.list().iter_mut()).find(|c| c.task_id == task_id) {
            let reason = match reason {
                ExitReason::Stopped if command.stopped_by_user => ExitReason::StoppedByUser,
                reason => reason,
            };
            command.ended = Some(Ended {
                exit: Exit {
                    task_id: command.task_id.clone(),
                    call_id: command.call_id.clone(),
                    command: command.command.clone(),
                    exit_code,
                    reason,
                    output,
                },
                at: Instant::now(),
                logged: false,
                shown: false,
                told: false,
                wakes: reason != ExitReason::Stopped && !command.stopped_by_user,
            });
        }
        self.0.changed.notify_waiters();
    }

    /// `bash_output`: the end of what a command printed, and how it ended.
    pub(super) async fn output(&self, args: Args) -> Result<ToolOutput, String> {
        let (written, path) = self.find(&args.task_id, |command| {
            (lock(&command.written).clone(), command.path.clone())
        })?;
        let counts = written.counts.clone();
        let tail = written.last(path.clone(), TAIL_BYTES).await;
        let (mut text, _) = counts.show(&tail, Some(&path));
        let Some(exit) = self.exit(&args.task_id) else {
            if text.is_empty() {
                text.push_str("(no output yet)");
            }
            return Ok(text_output(text));
        };
        if text.is_empty() {
            text.push_str("(no output)");
        }
        text.push_str(&format!(
            "\n\n[The command {}.]",
            exit.reason.describe(exit.exit_code)
        ));
        Ok(tells(exit, text))
    }

    /// `bash_stop`: stops a command and waits until it is gone.
    pub(super) async fn stop(&self, args: Args) -> Result<ToolOutput, String> {
        let signal = self.find(&args.task_id, |command| command.stop.clone())?;
        signal.cancel();
        loop {
            let changed = self.changed();
            if let Some(exit) = self.exit(&args.task_id) {
                let text = match exit.reason {
                    ExitReason::Stopped => "Stopped.".to_owned(),
                    reason => format!(
                        "It was no longer running: it {}.",
                        reason.describe(exit.exit_code)
                    ),
                };
                return Ok(tells(exit, text));
            }
            changed.await;
        }
    }

    /// `_cielr/background_stop`: stops a command and waits until it is gone. Its end wakes
    /// nobody, also when it came by itself a moment before. Fails for an id the thread does not
    /// have and for a command whose final update was sent.
    pub async fn stop_for_user(&self, task_id: &str) -> Result<(), String> {
        self.find(task_id, |command| {
            match &mut command.ended {
                Some(ended) if ended.shown => {
                    return Err(format!("Background command {task_id} has already ended."));
                }
                Some(ended) => ended.wakes = false,
                None => command.stop.cancel(),
            }
            command.stopped_by_user = true;
            Ok(())
        })??;
        loop {
            let changed = self.changed();
            if !self.runs(task_id) {
                return Ok(());
            }
            changed.await;
        }
    }

    /// Stops every running command and waits until all are gone.
    pub async fn stop_all(&self) {
        for command in self.list().iter() {
            command.stop.cancel();
        }
        loop {
            let changed = self.changed();
            if self.running().is_empty() {
                return;
            }
            changed.await;
        }
    }

    /// Completes when a command ends after this call, also before the first poll.
    pub fn changed(&self) -> Notified<'_> {
        self.0.changed.notified()
    }

    /// The task id and command text of each command that runs.
    pub fn running(&self) -> Vec<(String, String)> {
        (self.list().iter())
            .filter(|command| command.ended.is_none())
            .map(|command| (command.task_id.clone(), command.command.clone()))
            .collect()
    }

    /// A review said that this command runs and loads no project file again after it started.
    pub fn loads_once(&self, task_id: &str) {
        let mut list = self.list();
        for command in list.iter_mut().filter(|c| c.task_id == task_id) {
            command.reruns = false;
        }
    }

    /// The foreground command `script` ended. Its process group `group` may still run something.
    pub(super) fn left(&self, group: u32, script: &str) {
        if proc::group_runs(group) {
            lock(&self.0.left).push((group, script.to_owned()));
        }
    }

    /// The commands that run and may run or load a project file that changes now, with those whose
    /// foreground call ended and left something running.
    pub fn rerunning(&self) -> Vec<String> {
        let mut left = lock(&self.0.left);
        left.retain(|(group, _)| proc::group_runs(*group));
        let left = left.iter().map(|(_, script)| script.clone());
        (self.list().iter())
            .filter(|command| command.ended.is_none() && command.reruns)
            .map(|command| command.command.clone())
            .chain(left)
            .collect()
    }

    /// The log record of a command that `start` started.
    pub fn started(&self, task_id: &str) -> Option<BackgroundStart> {
        let list = self.list();
        let command = list.iter().find(|command| command.task_id == task_id)?;
        Some(BackgroundStart {
            command_id: command.task_id.clone(),
            command: command.command.clone(),
        })
    }

    pub fn runs(&self, task_id: &str) -> bool {
        let list = self.list();
        (list.iter()).any(|command| command.task_id == task_id && command.ended.is_none())
    }

    /// How a command ended. `None` for one that runs, or that this process never ran.
    pub fn exit(&self, task_id: &str) -> Option<Exit> {
        self.ended(|ended| {
            ended
                .into_iter()
                .find(|ended| ended.exit.task_id == task_id)
                .map(|ended| ended.exit.clone())
        })
    }

    /// The exits the session log does not hold yet.
    pub fn unlogged(&self) -> Vec<BackgroundExit> {
        self.ended(|ended| {
            ended
                .into_iter()
                .filter(|ended| !ended.logged)
                .map(|ended| ended.exit.record(false))
                .collect()
        })
    }

    pub fn logged(&self, exits: &[String]) {
        self.ended(|ended| {
            ended
                .into_iter()
                .for_each(|ended| ended.logged |= exits.contains(&ended.exit.task_id));
        });
    }

    pub fn has_unshown(&self) -> bool {
        self.ended(|ended| ended.iter().any(|ended| !ended.shown))
    }

    /// The exits whose final update was not sent, each given once.
    pub fn unshown(&self) -> Vec<Exit> {
        self.ended(|ended| ended.into_iter().filter_map(Ended::show).collect())
    }

    /// The exit of 1 command, if its final update was not sent. Given once.
    pub fn unshown_exit(&self, task_id: &str) -> Option<Exit> {
        self.ended(|ended| {
            (ended.into_iter())
                .find(|ended| ended.exit.task_id == task_id)?
                .show()
        })
    }

    /// The model was told of this exit.
    pub fn told(&self, task_id: &str) {
        let mut list = self.list();
        for ended in list.iter_mut().filter_map(|command| command.ended.as_mut()) {
            ended.told |= ended.exit.task_id == task_id;
        }
        let done = |command: &Command| {
            (command.ended.as_ref()).is_some_and(|ended| ended.told && ended.shown && ended.logged)
        };
        let mut surplus =
            (list.iter().filter(|c| done(c)).count()).saturating_sub(BACKGROUND_ENDED_KEPT);
        list.retain(|command| {
            let drop = surplus > 0 && done(command);
            surplus -= usize::from(drop);
            !drop
        });
    }

    /// The record that says the model was told how this command ended, unless it was before.
    pub fn told_record(&self, task_id: &str) -> Option<BackgroundExit> {
        self.ended(|ended| {
            ended
                .into_iter()
                .find(|ended| ended.exit.task_id == task_id && !ended.told)
                .map(|ended| ended.exit.record(true))
        })
    }

    /// When the first command ended that an idle thread must wake for.
    pub fn waking(&self) -> Option<Instant> {
        self.ended(|ended| {
            ended
                .into_iter()
                .filter(|ended| ended.wakes && !ended.told)
                .map(|ended| ended.at)
                .min()
        })
    }

    /// No exit so far wakes the thread any more. The next turn tells of them.
    pub fn quiet(&self) {
        self.ended(|ended| ended.into_iter().for_each(|ended| ended.wakes = false));
    }

    fn ended<R>(&self, visit: impl FnOnce(Vec<&mut Ended>) -> R) -> R {
        let mut list = self.list();
        visit(
            list.iter_mut()
                .filter_map(|command| command.ended.as_mut())
                .collect(),
        )
    }

    fn list(&self) -> MutexGuard<'_, Vec<Command>> {
        lock(&self.0.list)
    }

    fn find<R>(&self, task_id: &str, pick: impl FnOnce(&mut Command) -> R) -> Result<R, String> {
        let found = (self.list().iter_mut())
            .find(|command| command.task_id == task_id)
            .map(pick);
        found.ok_or_else(|| {
            let running: Vec<String> = self.running().into_iter().map(|(id, _)| id).collect();
            let running = match running.is_empty() {
                true => "none".to_owned(),
                false => running.join(", "),
            };
            format!("There is no background command {task_id}. Running: {running}.")
        })
    }
}

/// A result that says how a command ended, so the model needs no notice of it.
fn tells(exit: Exit, text: String) -> ToolOutput {
    ToolOutput {
        background: Some(Background::Told {
            task_id: exit.task_id,
        }),
        ..text_output(text)
    }
}

/// Follows a command to its end and stops what it left running. Returns its exit code, `None`
/// when a signal ended it, and why it ended.
async fn follow(
    mut child: proc::Child,
    mut file: OutputFile,
    written: &Mutex<Written>,
    timeout: Option<Duration>,
    stop: &CancelSignal,
) -> (Option<i32>, ExitReason) {
    let mut pipes = Pipes::of(&mut child, READ_BYTES, Order::StdoutFirst);
    let reason = {
        let deadline = async {
            match timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => pending().await,
            }
        };
        let exited = child.exited();
        tokio::pin!(deadline, exited);
        loop {
            tokio::select! {
                Some(bytes) = pipes.next() => save(&mut file, written, bytes).await,
                _ = &mut exited => break ExitReason::Exited,
                () = &mut deadline => break ExitReason::TimedOut,
                () = stop.cancelled() => break ExitReason::Stopped,
            }
        }
    };
    if reason != ExitReason::Exited {
        child.kill_group();
    }
    // A process the command left running may hold the pipes open, and may print without a pause. The
    // command's own last output may have to wait for a busy disk.
    let until = Instant::now() + PIPE_GRACE;
    let (mut grace, mut late) = (PIPE_GRACE, 0);
    while !grace.is_zero() && late < PIPES_HOLD_BYTES {
        let waits = Instant::now();
        let Ok(Some(bytes)) = tokio::time::timeout(grace, pipes.next()).await else {
            break;
        };
        grace = grace.saturating_sub(waits.elapsed());
        if waits > until {
            late += bytes.len();
        }
        save(&mut file, written, bytes).await;
    }
    child.kill_group();
    let status = child.wait().await;
    match reason {
        ExitReason::Exited => (status.ok().and_then(bash::exit_code), reason),
        reason => (None, reason),
    }
}

async fn save(file: &mut OutputFile, written: &Mutex<Written>, bytes: &[u8]) {
    let rest = file.save(bytes).await;
    let mut written = lock(written);
    written.counts.add(bytes);
    written.saved = file.saved;
    push_tail(&mut written.unsaved, rest);
}

/// The end of an output as text, without the rest of a character the cut split.
fn readable(output: &[u8]) -> String {
    let split = (output.iter().take(3))
        .take_while(|&&byte| byte & 0b1100_0000 == 0b1000_0000)
        .count();
    String::from_utf8_lossy(&output[split..]).into_owned()
}

/// 8 hex digits, which a model copies without mistakes, random so that a resumed or forked thread
/// does not reuse one.
fn new_task_id() -> String {
    let mut bytes = [0; 4];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system has a random source");
    format!("{:08x}", u32::from_be_bytes(bytes))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::json;

    use super::{Commands, PIPE_GRACE};
    use crate::limits::{
        BACKGROUND_COMMANDS_PER_THREAD, BACKGROUND_EXIT_OUTPUT_BYTES, BLOCKING_THREADS,
        COMMAND_OUTPUT_MAX_BYTES, TOOL_RESULT_MAX_BYTES,
    };
    use crate::session::record::ExitReason;
    use crate::tools::test_support::{Scratch, call, dead, os_pid, run_test, text};
    use crate::tools::{Background, ToolContext};

    /// Starts `command` in the background and returns its task id.
    async fn start(ctx: &ToolContext, command: &str) -> String {
        let arguments = json!({"command": command, "background": true});
        let output = call("bash", arguments, ctx).await;
        match output.background {
            Some(Background::Started { task_id }) => task_id,
            _ => panic!("{}", text(&output)),
        }
    }

    async fn ended(commands: &Commands, task_id: &str) -> super::Exit {
        loop {
            let changed = commands.changed();
            if let Some(exit) = commands.exit(task_id) {
                return exit;
            }
            changed.await;
        }
    }

    /// The process id a command wrote to `path`.
    async fn pid(path: &Path) -> u32 {
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && text.ends_with('\n')
            {
                return text.trim().parse().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn gone(pid: u32) {
        while !dead(pid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn what_a_command_left_running_is_gone_once_it_ended() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            // One holds the output pipes, one does not.
            let task = start(
                &ctx,
                &format!("sleep 300 & echo {pid} > held; sleep 300 > /dev/null 2>&1 & echo {pid} > free; echo up; exit 3", pid = os_pid("$!")),
            )
            .await;
            let exit = ended(&ctx.commands, &task).await;
            assert_eq!((exit.reason, exit.exit_code), (ExitReason::Exited, Some(3)));
            assert_eq!(exit.output, "up\n");
            for name in ["held", "free"] {
                gone(pid(&scratch.path(name)).await).await;
            }
        });
    }

    #[test]
    fn the_last_output_is_kept_while_the_disk_is_busy() {
        run_test(Duration::from_secs(30), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let print = "head -c 60000 /dev/zero | tr '\\0' a";
            let command = format!("sleep 0.1; {print}; {{ {print}; echo end; }} >&2");
            let task = start(&ctx, &command).await;
            for _ in 0..BLOCKING_THREADS {
                tokio::spawn(async {
                    let busy = || std::thread::sleep(PIPE_GRACE + Duration::from_millis(50));
                    while tokio::task::spawn_blocking(busy).await.is_ok() {}
                });
            }
            let exit = ended(&ctx.commands, &task).await;
            assert!(exit.output.ends_with("aend\n"), "{}", exit.output.len());
        });
    }

    #[test]
    fn what_a_foreground_command_leaves_running_may_load_files_until_it_ends() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let command = "while [ ! -e go ]; do sleep 0.05; done > /dev/null 2>&1 &";
            let output = call("bash", json!({"command": command}), &ctx).await;
            assert!(!output.is_error, "{}", text(&output));
            // On Windows it ends with the call.
            let left = if cfg!(windows) { vec![] } else { vec![command] };
            assert_eq!(ctx.commands.rerunning(), left);
            std::fs::write(scratch.path("go"), "").unwrap();
            while !ctx.commands.rerunning().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
    }

    #[test]
    fn a_stop_ends_a_command_with_everything_it_started() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let task = start(
                &ctx,
                &format!("echo up; sleep 300 & echo {} > child; wait", os_pid("$!")),
            )
            .await;
            let child = pid(&scratch.path("child")).await;
            // The child's id can be in its file before cielR has read what the command printed.
            let seen = loop {
                let seen = call("bash_output", json!({"taskId": task}), &ctx).await;
                if text(&seen) != "(no output yet)" {
                    break seen;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            assert_eq!(text(&seen), "up");
            assert!(seen.background.is_none());

            let stopped = call("bash_stop", json!({"taskId": task}), &ctx).await;
            assert_eq!(text(&stopped), "Stopped.");
            assert!(matches!(stopped.background, Some(Background::Told { .. })));
            gone(child).await;
            assert!(ctx.commands.waking().is_none(), "a stop wakes nobody");
            let seen = call("bash_output", json!({"taskId": task}), &ctx).await;
            assert_eq!(text(&seen), "up\n\n[The command was stopped.]");
        });
    }

    #[test]
    fn a_background_command_has_no_timeout_unless_the_call_sets_one() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let arguments = json!({"command": "sleep 300", "background": true, "timeout": 0.1});
            let started = call("bash", arguments, &ctx).await;
            let Some(Background::Started { task_id }) = started.background else {
                panic!("{}", text(&started));
            };
            let exit = ended(&ctx.commands, &task_id).await;
            assert_eq!((exit.reason, exit.exit_code), (ExitReason::TimedOut, None));
        });
    }

    #[test]
    fn a_thread_runs_at_most_8_and_an_ended_one_makes_room() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let mut tasks = Vec::new();
            for index in 0..BACKGROUND_COMMANDS_PER_THREAD {
                // Each has its own output file, as each call has its own id.
                let ctx = ToolContext {
                    output_dir: scratch.path(&index.to_string()),
                    ..ctx.clone()
                };
                tasks.push(start(&ctx, "sleep 300").await);
            }
            let arguments = json!({"command": "sleep 300", "background": true});
            let refused = call("bash", arguments, &ctx).await;
            assert!(refused.is_error);
            assert_eq!(
                text(&refused),
                "8 background commands already run, the most a thread may have. Stop one with bash_stop first."
            );
            call("bash_stop", json!({"taskId": tasks[0]}), &ctx).await;
            start(&ctx, "true").await;
            ctx.commands.stop_all().await;
            assert!(ctx.commands.running().is_empty());
        });
    }

    #[test]
    fn output_past_the_files_limit_leaves_only_its_end_in_memory() {
        run_test(Duration::from_secs(60), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let command = format!(
                "head -c {} /dev/zero | tr '\\0' 'a'; echo; echo done; echo ü",
                COMMAND_OUTPUT_MAX_BYTES + 1024 * 1024
            );
            let task = start(&ctx, &command).await;
            let exit = ended(&ctx.commands, &task).await;
            assert_eq!(exit.output.len(), BACKGROUND_EXIT_OUTPUT_BYTES);
            assert!(exit.output.ends_with("a\ndone\nü\n"));
            let seen = call("bash_output", json!({"taskId": task}), &ctx).await;
            assert!(text(&seen).starts_with("done\nü\n\n[Showing lines 2-3 of 3"));
            assert!(text(&seen).contains("[The file holds the first 50.0MB only.]"));
            assert!(text(&seen).ends_with("[The command exited with code 0.]"));
            let file = ctx.output_dir.join("call_1.log");
            assert_eq!(
                std::fs::metadata(file).unwrap().len(),
                COMMAND_OUTPUT_MAX_BYTES
            );
            let kept = ctx.commands.0.list.lock().unwrap();
            let written = kept[0].written.lock().unwrap();
            assert!(written.unsaved.len() <= 2 * TOOL_RESULT_MAX_BYTES);
        });
    }

    #[test]
    fn a_task_id_the_thread_does_not_have_names_the_ones_that_run() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let task = start(&ctx, "sleep 300").await;
            for tool in ["bash_output", "bash_stop"] {
                let output = call(tool, json!({"taskId": "nope"}), &ctx).await;
                assert!(output.is_error);
                assert_eq!(
                    text(&output),
                    format!("There is no background command nope. Running: {task}.")
                );
            }
        });
    }
}
