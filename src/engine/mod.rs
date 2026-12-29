//! The engines that run a thread's turns. `--route` picks one: `native::Native` on the routes
//! where cielR runs the model loop itself, and `claude_code` where Claude Code runs it.
//! Tools, approvals, MCP, the prompt builder, the session log and ACP are shared.
//!
//! The ACP layer and `cielr run` drive an engine the same way:
//!
//! 1. `Engine::create` for `session/new`, `Engine::resume` for `session/resume` and
//!    `Engine::fork` for `session/fork` give a `Thread`. None of them takes the session lock or
//!    checks the sign-in, so they fail only with class `session_missing` (or `internal` on a
//!    write error), as the contract wants of an activation.
//! 2. `Thread::turn` runs one turn to its end and reports it to its `Sink`: `Event::TurnStarted`
//!    first, then text, thinking, tool calls and one `Event::Usage` per model request. Before a
//!    call of a tool that is neither read-only nor Ciel's runs, the turn waits for
//!    `Sink::permission`, which may call the turn's review step in mode `auto`. It returns the
//!    turn id and the stop reason, or a `Failure` in the contract's error classes.
//!    `Listen` is the sink of a caller that only listens and allows every call.
//! 3. While `turn` runs, the caller may call `steer` (a second `session/prompt`) and
//!    `interrupt` (`session/cancel`) on the same thread. Everything runs on one thread of a
//!    current-thread runtime, so these take `&self`. A `steer` that takes its prompt returns
//!    the running turn's id. The ACP layer puts the id of each prompt's turn on its answer.
//! 4. `Thread::close` ends the session and releases its lock.
//!
//! Kept prompts: `Event::Kept` names each prompt once its message is in the model's history.
//! A prompt that never gets one is not kept. The ACP layer answers a steered prompt on it.
//!
//! Turn end: when a turn's last step was a model request that finished, that request's
//! `Event::Usage` has `turn_end: true`. A turn that ended any other way (a cancel during a
//! request or a tool, a failure, a `/compact` turn) sends none, and the ACP layer sends the
//! marker itself with `Thread::used`.
//!
//! Background commands (`tools::background`): a turn reports their exits as they come and tells
//! the model with its next request (`background`). When one ends while no turn runs,
//! `Thread::wake_due` completes and the ACP layer runs `Thread::wake`.
//!
//! Compaction: a native turn compacts its history when the context grows past its limit or the
//! provider reports an overflow, and `Thread::compact` runs a turn that only compacts. Each
//! compaction sends `Event::Compaction` when it starts and when it ends.
mod background;
mod changed;
pub mod claude_code;
mod compaction;
mod log;
pub mod native;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::mem;
use std::path::Path;
use std::pin::Pin;

use ring::rand::{SecureRandom, SystemRandom};

use crate::acp::ErrorClass;
use crate::approvals::files::NamedChange;
use crate::approvals::{Mode, ReviewModel, Target, Verdict};
use crate::identity::{DISPLAY_NAME, NAME};
use crate::limits::{STEERING_QUEUE_MAX_BYTES, STEERING_QUEUE_MAX_MESSAGES};
use crate::mcp::toolbox::Servers;
use crate::mcp::user::Approvals;
use crate::model::{ModelError, Usage};
use crate::prompt::repeats::{Dropped, Latest};
use crate::session;
use crate::session::record::{Asked, Header, HeldBlock, Subject};
use crate::tools::background::Exit;
use crate::tools::user::{Question, Reply, Todo};
use crate::tools::{Content, Input, MOVED, Tool, ToolOutput, UNREACHABLE};

/// Starts, resumes and forks threads on one route.
pub trait Engine {
    type Thread: Thread;

    /// The client is T3 Code. No thread opened from here on wakes, since T3 Code drops a turn that
    /// no prompt started.
    fn set_t3_code(&self);

    /// A new thread with only its header written (`session/new`). Its system prompt is read
    /// at its first prompt.
    async fn create(&self, thread: NewThread) -> Result<Self::Thread, Failure>;

    /// `create`, for the thread that `plan` names after it read what that takes. `plan` blocks.
    /// Nothing is created when it names none. Also returns what else it read.
    async fn create_planned<R: Send + 'static>(
        &self,
        plan: impl FnOnce() -> (Option<NewThread>, R) + Send + 'static,
    ) -> Result<(Option<Self::Thread>, R), Failure> {
        let (thread, read) = log::blocking(move || Ok(plan())).await?;
        let thread = match thread {
            Some(thread) => Some(self.create(thread).await?),
            None => None,
        };
        Ok((thread, read))
    }

    /// A released thread read back from its log (`session/resume`). It keeps its frozen system
    /// prompt, model and thinking level, and the sign-in registration it was made under.
    /// `fallback` gives the settings of a thread that never had a prompt, whose log holds none.
    async fn resume(&self, id: &str, fallback: Settings) -> Result<Self::Thread, Failure>;

    /// A replay can show a text placeholder for an image the next model request would need.
    async fn load(&self, id: &str, fallback: Settings) -> Result<Self::Thread, Failure> {
        self.resume(id, fallback).await
    }

    /// A new thread holding `source`'s history up to the end of `turn`, or of its last finished
    /// turn (`session/fork`). `thread` names the new id and cwd, and its settings are those of
    /// a source that never had a prompt. The fork takes the source's model and thinking level,
    /// and its mode is `thread`'s. A failed fork leaves no files and the source unchanged.
    async fn fork(
        &self,
        source: &str,
        turn: Option<&str>,
        thread: NewThread,
    ) -> Result<Self::Thread, Failure>;
}

/// One thread. Every method takes `&self`, so `steer` and `interrupt` can reach a running
/// `turn`.
pub trait Thread {
    fn id(&self) -> &str;

    /// The folder the thread works in, as its header holds it.
    fn cwd(&self) -> &Path;

    /// The client resumed the thread again while it is open here. A native thread reads its log
    /// again before its next turn, because something else may have changed it.
    fn resumed(&self) {}

    async fn check_images(&self) -> Result<(), Failure> {
        Ok(())
    }

    /// Runs one turn for `prompt` until the model answers with no tool call and no steering
    /// message waits, the user interrupts, or a request fails. At most one turn runs at a time.
    /// While a turn that takes no more steering (`Steer::NoTurn`) is still ending, a call waits
    /// for it to end, then starts its own. A call while a turn still takes steering fails with
    /// class `internal` and starts no turn. A turn's future may be dropped: the thread then
    /// treats its tool calls without a logged result as interrupted.
    async fn turn(&self, prompt: Prompt, sink: &impl Sink) -> Ended;

    /// Adds `prompt` to the running turn: it reaches the model with the turn's next request.
    /// Returns the turn's id. Gives the prompt back when no turn takes it any more, so the
    /// caller starts a turn with it. A prompt taken into a turn that then fails or is
    /// interrupted before the model's answer to it began is not kept: it gets no `Event::Kept`,
    /// and the turn's end answers it.
    fn steer(&self, prompt: Prompt) -> Result<String, Steer>;

    /// Stops the running turn: aborts its model request, and kills the commands its tools run.
    /// Background commands keep running.
    /// The turn's `turn` call then returns `Stop::Cancelled`, and a `steer` from now on gives
    /// its prompt back for a new turn. When no turn runs and one would follow for a background
    /// command that ended, `wake_due` completes at once and that `wake` sends no request.
    fn interrupt(&self);

    /// Sets the model from the next turn on.
    fn set_model(&self, model: &str);

    /// Sets the thinking level from the next model request on, or from the next turn on with a
    /// model picked for it. `None` for a model without levels.
    fn set_effort(&self, effort: Option<&str>);

    /// Sets the mode from the next tool call on.
    fn set_mode(&self, mode: Mode);

    /// Replaces the MCP servers the thread's tools come from with those of an activation, and
    /// lets the next turn read the user's own (`mcp::user`). Sends nothing: the next turn lists
    /// their tools. The thread keeps every tool it was offered.
    fn set_mcp_servers(&self, servers: Servers);

    /// Logs the model, thinking level and mode set since the log last recorded them, so a
    /// resume restores them. While a turn runs it logs only the mode, since the turn logs the
    /// others when it ends. Does nothing before the thread's first prompt. Takes the session lock
    /// if the thread does not hold it yet.
    /// `close` calls it too.
    async fn log_settings(&self) -> Result<(), Failure>;

    /// The model, thinking level, tools and mode the next turn uses. After a resume they are
    /// the ones the log holds.
    fn settings(&self) -> Settings;

    /// The tokens in the context window after the thread's last model request, read from the
    /// log after a resume. 0 before any.
    fn used(&self) -> u64;

    /// `used` for a client that opens the thread, with an estimate of what the log has after it, as
    /// after a crash. 0 when it is unknown, also when another process has gone on with the thread:
    /// it does not read the log.
    async fn context_size(&self) -> u64;

    /// The latest instruction block of each tag name the thread holds, for the repeat check
    /// (`prompt::repeats`). A prompt's `held` blocks join it once the prompt is kept.
    fn latest(&self) -> Latest;

    /// Runs a turn that compacts the history, with the user's instructions for the summary
    /// (`/compact`). It waits for a running turn to end first, and reports like `turn`, with
    /// no `Event::Kept`. A thread with nothing to compact fails with class `internal`.
    async fn compact(&self, instructions: Option<&str>, sink: &impl Sink) -> Ended;

    /// A prompt is likely soon (`_cielr/prewarm`): open the provider connection, or start
    /// Claude Code.
    fn prewarm(&self);

    /// Completes once an idle thread should wake: a background command ended by itself
    /// `limits::BACKGROUND_WAKE_WAIT` ago, no turn runs, no turn since told the model, and the
    /// last wake began long enough ago (`limits::BACKGROUND_WAKE_GAP_MAX`). An exit wakes at
    /// most once. One that a cancelled or failed turn left untold wakes nobody, so
    /// a stop stays a stop and a thread at its usage limit does not try again and again.
    async fn wake_due(&self);

    /// Whether what `wake_due` waited for still holds, for a caller that waited since.
    fn wakes(&self) -> bool;

    /// Runs a turn whose only input is the notice of the background commands that ended. It
    /// takes steering like any turn, and ends without a request when nothing is to tell.
    async fn wake(&self, sink: &impl Sink) -> Ended;

    /// Stops a background command for the user (`_cielr/background_stop`) and waits until it is
    /// gone. Its end starts no turn: the model hears of it with the running turn's next request
    /// or with the next turn. Returns its exit unless a turn reported it, for the caller to
    /// report before anything else. Fails with a text for the client when the thread has no such
    /// command or its exit was reported before.
    async fn stop_command(&self, task_id: &str) -> Result<Option<Exit>, String>;

    /// Stops the background commands and waits until they are gone. Returns the exits no turn
    /// reported yet, for `session/close`, which reports them outside any turn. `close` stops the
    /// commands too.
    async fn stop_commands(&self) -> Vec<Exit>;

    /// Whether `replay` works.
    const REPLAYS: bool = false;

    /// Reports the whole thread to `sink` (`session/load`), as the events its turns did, and the
    /// user's messages as `Event::UserMessage`. No turn may run meanwhile. A tool call has no
    /// `ToolRunning`, and an `edit` shows its replacements and not the whole file. Returns the
    /// `context_size` the log tells, or 0.
    async fn replay(&self, _sink: &impl Sink) -> Result<u64, Failure> {
        Err(Failure::internal("This route has no text of its threads."))
    }

    /// Ends the session (`session/close`): stops its background commands, syncs its log and
    /// releases its lock. The thread is not used afterwards.
    async fn close(&self) -> Result<(), Failure>;

    /// The result of a `close` that has not returned. An error unless the log's last sync ended.
    fn unfinished_close(&self) -> Result<(), Failure> {
        Err(log::not_synced())
    }
}

/// What `Engine::create` and `Engine::fork` make a thread from.
#[derive(Clone, Debug)]
pub struct NewThread {
    /// A UUID, from `new_id`.
    pub id: String,
    /// As Ciel sent it.
    pub cwd: String,
    /// The sign-in registration that was current when the thread was made, on routes that
    /// have one. The thread uses it for as long as it lives.
    pub registration: Option<String>,
    pub settings: Settings,
}

/// The model settings a thread starts with.
#[derive(Clone, Debug)]
pub struct Settings {
    pub model: String,
    /// `None` for a model without thinking levels.
    pub effort: Option<String>,
    pub tools: ToolSet,
    pub mode: Mode,
}

/// Which of cielR's tools a thread offers. Fixed when its system prompt is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSet {
    All,
    /// `cielr run --read-only`: the tools that change nothing.
    ReadOnly,
    /// `cielr run --print` without `--read-only`: one model request, no tools.
    None,
}

/// A user's prompt or steering message.
#[derive(Debug)]
pub struct Prompt {
    /// The caller's name for it, reported back in `Event::Kept`.
    pub id: u64,
    pub parts: Vec<Part>,
    /// The instruction blocks its text holds after the repeat check (`repeats::drop_repeats`).
    /// They are logged with the message once it is kept, and join `Thread::latest`.
    pub held: Vec<HeldBlock>,
    /// The blocks the repeat check took out, with the index of their part.
    pub dropped: Vec<(usize, Dropped)>,
    /// What the user asked for in it (`approvals::asked`), logged with the message once it is
    /// kept. The Auto reviewer reads nothing else of a prompt, and a compaction keeps the user's
    /// words from it.
    pub asked: Option<Asked>,
}

/// Puts each block of `dropped` that `latest` no longer holds back into the text of its part,
/// and returns those blocks in order. The others stay in `dropped`, their places moved past the
/// text put back before them, for a later call.
fn restore<P>(
    dropped: &mut Vec<(usize, Dropped)>,
    latest: &Latest,
    parts: &mut [P],
    text: impl for<'p> Fn(&'p mut P) -> Option<&'p mut String>,
) -> Vec<HeldBlock> {
    let mut restored = Vec::new();
    let mut shift = (usize::MAX, 0);
    for (index, mut block) in mem::take(dropped) {
        if shift.0 != index {
            shift = (index, 0);
        }
        block.at += shift.1;
        if latest.get(&block.block.name) == Some(&block.block.hash) {
            dropped.push((index, block));
            continue;
        }
        if let Some(text) = parts.get_mut(index).and_then(&text) {
            text.insert_str(block.at, &block.text);
            shift.1 += block.text.len();
            restored.push(block.block);
        }
    }
    restored
}

#[derive(Debug)]
pub enum Part {
    Text(String),
    /// An image as its file bytes. `mime` is `image/png`, `image/jpeg`, `image/gif` or
    /// `image/webp`.
    Image {
        data: Vec<u8>,
        mime: &'static str,
    },
}

impl Prompt {
    /// Puts back each dropped block that `latest`, the thread's blocks when the prompt is sent,
    /// no longer holds, and holds it. So the repeat check sees a compaction that ran after it.
    fn restore(&mut self, latest: &Latest) {
        let mut restored = restore(
            &mut self.dropped,
            latest,
            &mut self.parts,
            |part| match part {
                Part::Text(text) => Some(text),
                Part::Image { .. } => None,
            },
        );
        restored.append(&mut self.held);
        self.held = restored;
    }

    /// Bytes the prompt holds, for the steering queue's limit.
    fn size(&self) -> usize {
        self.parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => text.len(),
                Part::Image { data, .. } => data.len(),
            })
            .sum()
    }
}

/// How `Thread::turn` ended.
#[derive(Debug)]
pub struct Ended {
    /// The turn the prompt started. Always given once a turn started, also when it failed or
    /// was cancelled before any update. `None` only when `turn` failed without starting one.
    /// The ACP layer puts it on the prompt's answer as `_meta.cielr.turnId`, and leaves it off
    /// when no update of the turn was sent and no earlier answer named the turn. Once an answer
    /// named the turn, the ACP layer sends the turn's end marker itself if the engine sent none.
    pub turn_id: Option<String>,
    pub result: Result<Stop, Failure>,
}

/// Why `Thread::steer` did not take a prompt.
#[derive(Debug)]
pub enum Steer {
    /// No turn runs, or the running one already decided to end, was interrupted or failed.
    /// Start a turn with it: `Thread::turn` waits for a turn that is still ending.
    NoTurn(Box<Prompt>),
    /// The queue holds `limits::STEERING_QUEUE_MAX_MESSAGES` messages or
    /// `limits::STEERING_QUEUE_MAX_BYTES`. The prompt fails with class `internal`.
    QueueFull(Failure),
}

impl Steer {
    fn queue_full() -> Steer {
        Steer::QueueFull(Failure::internal(format!(
            "too many steering messages wait: at most {STEERING_QUEUE_MAX_MESSAGES}, or {STEERING_QUEUE_MAX_BYTES} bytes together"
        )))
    }
}

/// Where a turn reports its events and asks whether a call may run. The ACP layer sends each
/// event as a `session/update` and asks the user with `session/request_permission`.
pub trait Sink {
    /// One event of the turn.
    fn event(&self, event: Event<'_>);

    /// The turn's result, after its last event and before another turn can start, so that nothing
    /// comes between a turn and its end. An engine may leave it out.
    fn ended(&self, _result: Result<Stop, &Failure>) {}

    /// Whether `call` may run. The turn asks before every call of a tool that is neither
    /// read-only nor Ciel's, after its `Event::ToolCall` and before its `Event::ToolRunning`.
    /// An interrupt ends the wait as `Permission::Cancel`. `review` asks the Auto reviewer with
    /// that model, and allows a call that needs no review.
    async fn permission(
        &self,
        call: &ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission;

    /// Whether an `allow_always` was for a call like `subject`. Only then does `permission` read
    /// the call's `ToolCall::changed`, and not in mode `full`.
    fn has_allowed(&self, _subject: &Subject) -> bool {
        false
    }

    /// Completes once every message of the user's that arrived is in the turn's steering queue,
    /// for the Auto review and the request after an allowed call, which must not miss one that is
    /// still on its way.
    async fn delivered(&self) {}

    /// Asks the user the questions of `ask_user` call `call_id` and waits for the
    /// answers. `None` when the user declined or cancelled the form, or no user can see it.
    async fn ask(&self, _call_id: &str, _questions: &[Question]) -> Option<Reply> {
        None
    }

    /// Whether a user can see what `ask` asks.
    fn shows_questions(&self) -> bool {
        false
    }

    /// Whether it wants `Event::ToolOutput`.
    fn shows_output(&self) -> bool {
        false
    }

    /// How the user may approve a project's MCP server.
    fn approvals(&self) -> Approvals {
        Approvals::ForGood
    }

    /// The context window of the turn's model in tokens, or 0 when unknown. Compaction keeps
    /// below it.
    fn window(&self) -> u64 {
        0
    }

    /// The thinking levels the turn's model offers, or `None` when unknown. No request names
    /// another one.
    fn efforts(&self) -> Option<&[String]> {
        None
    }
}

/// The answer to `Sink::permission`. A call that may not run fails with the text as its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permission {
    /// The mode or the reviewer lets the call run.
    Allow,
    /// An earlier `AllowAlways` lets the call run.
    Covered,
    /// The user allowed this one call. This and `AllowAlways` also accept the present content of
    /// the files the review's `Verdict::Block` named, so the request has to name them.
    AllowOnce,
    /// The user allowed the call for the session, which ends an earlier rejection of it.
    AllowAlways,
    /// The user rejected the call. The thread remembers it.
    Reject(String),
    /// The mode does not allow the call, or the user never got to answer.
    Refuse(String),
    /// The user cancelled the turn: it is interrupted, as by `Thread::interrupt`.
    Cancel,
}

/// The `Sink` of a caller that only listens, such as `cielr run`: each event goes to the
/// function, and every call may run.
pub struct Listen<F>(RefCell<F>);

impl<F: FnMut(Event<'_>)> Listen<F> {
    pub fn new(on_event: F) -> Listen<F> {
        Listen(RefCell::new(on_event))
    }
}

impl<F: FnMut(Event<'_>)> Sink for Listen<F> {
    fn event(&self, event: Event<'_>) {
        (self.0.borrow_mut())(event);
    }

    async fn permission(
        &self,
        _call: &ToolCall<'_>,
        _review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        Permission::Allow
    }
}

/// What a turn reports while it runs, borrowed: copy what you keep.
#[derive(Debug)]
pub enum Event<'a> {
    /// The first event of every turn, with the contract's turn id.
    TurnStarted {
        turn_id: &'a str,
    },
    /// Only from `Thread::replay`, since the client knows what it sent: the parts of a message as the
    /// model read them, and what the user asked for in it.
    UserMessage {
        /// `None` is an image, which comes after it as a `UserImage`.
        parts: &'a [Option<&'a str>],
        asked: Option<&'a Asked>,
        /// An older cielR wrote it, which did not note what the user asked for.
        old: bool,
    },
    /// The next image of the last `UserMessage`.
    UserImage(&'a Content),
    /// Only from `Thread::replay`: the output of a call in a log of an older cielR, which does not
    /// say how the call ended.
    ToolResult {
        call_id: &'a str,
        output: &'a ToolOutput,
    },
    Text(&'a str),
    /// The connection broke in the middle of a text, and the model is asked again. The last
    /// `bytes` of the text so far are not part of the answer.
    TextLost {
        bytes: usize,
    },
    Thinking(&'a str),
    /// The prompt is now in the model's history: on the native routes, its line is in the
    /// session log and the model's answer to the request it went in began. On route `claude`,
    /// Claude Code took it into its own history.
    Kept {
        prompt: u64,
    },
    /// A tool call the model made, sent with its response's other calls before that
    /// response's `Usage`.
    ToolCall(ToolCall<'a>),
    /// The call started running (ACP `in_progress`).
    ToolRunning {
        call_id: &'a str,
    },
    /// The end of what a running `bash` call printed so far, only to a sink that `shows_output`. It
    /// replaces the one before.
    ToolOutput {
        call_id: &'a str,
        text: &'a str,
    },
    /// The call ended. `output.is_error` makes it `failed`.
    ToolDone {
        call_id: &'a str,
        output: &'a ToolOutput,
    },
    /// The `bash` call started a background command and runs until `BackgroundExited`. It gets
    /// no `ToolRunning` and no `ToolDone`.
    BackgroundStarted {
        call_id: &'a str,
        task_id: &'a str,
    },
    /// A background command ended, in this turn or before it while none ran.
    BackgroundExited(&'a Exit),
    /// `todo_write` replaced the todo list.
    Todos(&'a [Todo]),
    /// `propose_plan` proposed this plan, in markdown. The turn ends after its round of calls,
    /// unless a steering message waits then.
    PlanProposed {
        plan: &'a str,
    },
    /// A model request's stream ended. `used` is the tokens in the context window after it.
    /// `turn_end` marks the turn's last update. After a compaction's summary requests, one
    /// event carries their usage together, and `used` is the estimated size of the compacted
    /// context.
    Usage {
        usage: Usage,
        used: u64,
        turn_end: bool,
    },
    /// The context window of `model`, when it turned out during the turn. It replaces
    /// what the model list said.
    Window {
        model: &'a str,
        tokens: u64,
    },
    /// Something the user has to know, such as that a turn costs extra.
    Notice {
        title: &'a str,
        description: &'a str,
    },
    /// A compaction started, then ended. Every compaction sends both, automatic ones too.
    Compaction {
        id: &'a str,
        state: CompactionState<'a>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionState<'a> {
    InProgress,
    Completed { summary: &'a str },
    Failed { error: &'a str },
    Cancelled,
}

#[derive(Debug)]
pub struct ToolCall<'a> {
    pub call_id: &'a str,
    pub namespace: Option<&'a str>,
    pub name: &'a str,
    /// The model's arguments as `tool` reads them.
    pub input: &'a Input,
    /// `None` for an MCP tool, and for one the thread is not offered, whose call fails.
    pub tool: Option<&'static Tool>,
    /// The absolute path the call works on, for ACP `locations`.
    pub location: Option<&'a Path>,
    /// Where a `write` or `edit` lands. `Sink::permission` gets it, `Event::ToolCall` does not.
    pub target: Option<&'a Target>,
    /// The user rejected the same call before in the session, so only they may let it run.
    /// `Sink::permission` gets it, `Event::ToolCall` does not.
    pub rejected: bool,
    /// The files a `bash` command names that hold changes no review saw. `Sink::permission` gets
    /// them when it reads them (`Sink::has_allowed`), `Event::ToolCall` does not.
    pub changed: &'a [NamedChange],
    /// The command a `bash_stop` stops. `Sink::permission` gets it, `Event::ToolCall` does not.
    pub stops: Option<&'a str>,
    /// How many `write` and `edit` calls ran without an approval of that very call so far.
    pub writes: usize,
    /// Of a tool of the user's MCP servers: what an `allow_always` covers (`Toolbox::grant`).
    /// `Sink::permission` gets it, `Event::ToolCall` does not.
    pub grant: Option<&'a str>,
}

/// How a turn ended, the contract's stop reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    EndTurn,
    Cancelled,
    MaxTokens,
    Refusal,
}

/// A failed engine call, in the shape of the contract's error data ("ACP: errors"). Whether a
/// failed prompt was kept is told by `Event::Kept`.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub class: ErrorClass,
    /// One sentence, or a few when the user can do something about it.
    pub message: String,
    pub retryable: bool,
    /// ISO 8601, for `usage_limit` when the provider gave one.
    pub reset_at: Option<String>,
}

impl Failure {
    pub fn internal(message: impl Into<String>) -> Failure {
        Failure {
            class: ErrorClass::Internal,
            message: message.into(),
            retryable: false,
            reset_at: None,
        }
    }
}

impl From<ModelError> for Failure {
    fn from(error: ModelError) -> Failure {
        Failure {
            class: error.class,
            message: error.message,
            retryable: error.retryable,
            reset_at: error.reset_at,
        }
    }
}

impl From<session::Error> for Failure {
    fn from(error: session::Error) -> Failure {
        let (class, message) = match error {
            session::Error::Missing(detail) => (
                ErrorClass::SessionMissing,
                format!("{DISPLAY_NAME} has no readable thread with this id ({detail})."),
            ),
            session::Error::NoTurn(_) => (
                ErrorClass::SessionMissing,
                "The thread has no turn with this id.".to_owned(),
            ),
            session::Error::Busy => (ErrorClass::SessionBusy, error.to_string()),
            session::Error::Io(_) => (ErrorClass::Internal, error.to_string()),
        };
        Failure {
            class,
            retryable: class == ErrorClass::SessionBusy,
            message,
            reset_at: None,
        }
    }
}

/// Fails unless `header` is of a thread of `route`. Its sign-in, and who pays, belong to that route.
fn of_route(header: &Header, route: &str, action: &str) -> Result<(), session::Error> {
    match header.route == route {
        true => Ok(()),
        false => Err(session::Error::Missing(format!(
            "session {} is a thread of route {other}, which a process of route {route} cannot {action}. \
             `{NAME} acp --route {other}` can",
            header.session_id,
            other = header.route
        ))),
    }
}

/// The result of a call that came after `propose_plan` in the same answer.
const AFTER_PLAN: &str = "The plan was proposed, so this call did not run.";

/// Where a `write` or `edit` of `location` in a thread of `cwd` lands as the file system is now.
/// `Ok(None)` for a call without a location, such as `bash`. Fails for a path that leads nowhere.
async fn lands_in(location: Option<&Path>, cwd: &Path) -> Result<Option<Target>, String> {
    let Some(path) = location.map(Path::to_owned) else {
        return Ok(None);
    };
    let cwd = cwd.to_owned();
    let target = log::blocking(move || Ok(Target::of(&path, &cwd))).await;
    match target.ok().flatten() {
        None => Err(UNREACHABLE.to_owned()),
        target => Ok(target),
    }
}

/// Inlined, so that a large step is made on the heap and no stack frame holds it. A process keeps
/// every stack page it ever reached. The box hides the step's type, so the code of a step that few
/// turns take also stays out of its caller's, which every turn loads.
#[inline(always)]
pub fn on_heap<'f, T>(step: impl Future<Output = T> + 'f) -> Pin<Box<dyn Future<Output = T> + 'f>> {
    Box::pin(step)
}

/// A random UUID (version 4), for session and turn ids.
pub fn new_id() -> String {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system has a random source");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}
