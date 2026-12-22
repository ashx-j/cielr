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
//! [`Commands::waking`] is what an idle thread wakes for, and [`Commands::quiet`] ends that.

use std::collections::VecDeque;
use std::future::{pending, poll_fn};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use tokio::time::Instant;

use super::bash::{self, PIPE_GRACE};
use super::output::{Counts, OutputFile, TAIL_BYTES, last_bytes, push_tail};
use super::saved::output_path;
use super::{Background, CancelSignal, ToolContext, ToolOutput, text_output};
use crate::limits::{
    BACKGROUND_COMMANDS_PER_THREAD, BACKGROUND_ENDED_KEPT, BACKGROUND_EXIT_OUTPUT_BYTES,
};
use crate::proc;
use crate::session::record::{BackgroundExit, BackgroundStart, ExitReason};

/// Bytes read from a command at once. Each running command keeps a buffer of this size.
const READ_BYTES: usize = 16 * 1024;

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
}

#[derive(Debug)]
struct Command {
    task_id: String,
    call_id: String,
    command: String,
    path: PathBuf,
    written: Arc<Mutex<Written>>,
    stop: CancelSignal,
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
        tokio::task::spawn_blocking(read).await.unwrap_or_default()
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
        let command = bash::command(script, &ctx.cwd).await?;
        let path = output_path(&ctx.output_dir, call_id);
        let file = OutputFile::open(&ctx.output_dir, &path).await?;
        // Another call may have started one meanwhile. Nothing waits from here on.
        self.check_room()?;
        let child = proc::spawn(command).map_err(bash::could_not_start)?;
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
            ended: None,
        });
        let (commands, id) = (self.clone(), task_id.clone());
        tokio::spawn(async move {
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
                wakes: reason != ExitReason::Stopped,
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
        let (mut text, _) = counts.show(&tail, &path);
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
        self.ended(|ended| {
            ended
                .into_iter()
                .filter_map(|ended| {
                    let shown = std::mem::replace(&mut ended.shown, true);
                    (!shown).then(|| ended.exit.clone())
                })
                .collect()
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

    /// The record that says the model was told how this command ended.
    pub fn told_record(&self, task_id: &str) -> Option<BackgroundExit> {
        self.exit(task_id).map(|exit| exit.record(true))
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

    fn find<R>(&self, task_id: &str, pick: impl FnOnce(&Command) -> R) -> Result<R, String> {
        let found = (self.list().iter())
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
    let mut pipes = Pipes {
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
        buffer: vec![0; READ_BYTES],
    };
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
    let rest = async {
        while let Some(bytes) = pipes.next().await {
            save(&mut file, written, bytes).await;
        }
    };
    // A process the command left running may hold the pipes open.
    let _ = tokio::time::timeout(PIPE_GRACE, rest).await;
    child.kill_group();
    let status = child.wait().await;
    match reason {
        ExitReason::Exited => (status.ok().and_then(|status| status.code()), reason),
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

/// A command's output pipes, read with 1 buffer.
struct Pipes {
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    buffer: Vec<u8>,
}

impl Pipes {
    /// The next bytes of either pipe. `None` once both are closed. Cancel-safe.
    async fn next(&mut self) -> Option<&[u8]> {
        let read = poll_fn(|cx| {
            let mut buffer = ReadBuf::new(&mut self.buffer);
            if poll_pipe(&mut self.stdout, cx, &mut buffer)
                || poll_pipe(&mut self.stderr, cx, &mut buffer)
            {
                return Poll::Ready(buffer.filled().len());
            }
            match (&self.stdout, &self.stderr) {
                (None, None) => Poll::Ready(0),
                _ => Poll::Pending,
            }
        })
        .await;
        (read > 0).then(|| &self.buffer[..read])
    }
}

/// Whether `pipe` gave bytes. Drops it at its end or on an error.
fn poll_pipe(
    pipe: &mut Option<impl AsyncRead + Unpin>,
    cx: &mut std::task::Context<'_>,
    buffer: &mut ReadBuf<'_>,
) -> bool {
    let Some(open) = pipe else {
        return false;
    };
    match Pin::new(open).poll_read(cx, buffer) {
        Poll::Ready(Ok(())) if !buffer.filled().is_empty() => true,
        Poll::Ready(_) => {
            *pipe = None;
            false
        }
        Poll::Pending => false,
    }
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
