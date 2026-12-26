//! One turn on the Claude route: the prompt goes to Claude Code as a user frame, and the turn
//! follows Claude Code's lines to its end, running the calls that arrive.
//!
//! - **Frames.** Each prompt is one frame with a uuid of its own. Its echo says Claude Code
//!   took it into the history, which makes the prompt kept. Claude Code answers a frame that
//!   came during its final answer as a turn of its own, so the cielR turn ends at the first
//!   `result` after which no frame waits for its echo.
//! - **Cards.** A call is announced when its block in the model's answer is complete. Claude
//!   Code asks for it at once, before the answer has ended, so `Live::early` holds it until the
//!   answer's usage is known, which the contract sends first.
//! - **The safety check.** In mode `auto` Claude Code has Anthropic check each call. The result
//!   comes with the end of the answer (`Live::checks`), so a call held in `Live::early` has it when
//!   it starts. It is the verdict of the review that `Sink::permission` asks for.
//! - **Compactions.** `compact` handles their lines.
//! - **Background commands.** `commands` tells Ciel and the model of the ones that ended.
//! - **MCP tools.** A call of one runs here too (`Callee`), so Claude Code sees only its result.
//! - **Plans.** A hook lets Claude Code end its turn after `propose_plan` (`Line::AfterPlan`).
//! - **Ends.** An interrupt or a failure tells Claude Code to stop and to drop the frames it has
//!   not started, then waits until it has let go of every frame. A Claude Code that does not
//!   is killed.
//! - **Unsettled turns.** Claude Code writes a frame to its transcript before the echo, and
//!   some lines only 100 ms after it sent them. So after a turn whose end Claude Code did not
//!   reach, the log is what happened, and the next start goes back to a line whose place in the
//!   log is known (`Inner::start`). `Turn::note_point` logs such lines: each finished round of
//!   calls and each answer without calls. A `config` record before the first frame marks the
//!   turn, so this also holds when cielR dies.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::{HashMap, VecDeque};
use std::future::{pending, poll_fn};
use std::mem;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, SystemTime};

use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::{MutexGuard, Notify};
use tokio::time::{Instant, sleep_until};

use super::commands::told_in;
use super::compact::Compactions;
use super::process::{self, Offering, Output, Process, SessionFlags};
use super::record::Recovered;
use super::wire::{
    self, AssistantBlock, AssistantLine, BlockStart, Check, Control, Delta, HookCall, Lifecycle,
    Line, MessageUsage, PlanUsage, RateLimit, ResultLine, StreamEvent, UserLine,
};
use super::{Inner, compact, record};
use crate::acp::ErrorClass;
use crate::approvals::files::{self, NamedChange};
use crate::approvals::{self, Mode, Owner, ReviewModel, Target, Verdict, needs_review};
use crate::engine::changed::{Changes, Granted, Writes};
use crate::engine::log::{Log, lock, log_failure};
use crate::engine::{
    AFTER_PLAN, Event, Failure, Part, Permission, Prompt, Sink, Stop, ToolCall, lands_in, new_id,
};
use crate::identity::NAME;
use crate::limits::{CLAUDE_CODE_INTERRUPT_WAIT, CLAUDE_CODE_LINE_MAX_BYTES};
use crate::mcp::sdk_server::{self, Reply, SERVER, TOOL_PREFIX};
use crate::mcp::toolbox::{self, Found};
use crate::model::Usage;
use crate::model::responses::iso_8601;
use crate::prompt::repeats::Latest;
use crate::session::fork;
use crate::session::record::{
    Asked, ClaudeTurn, Held, HeldBlock, Record, Rejection, Subject, TurnEnd, milliseconds,
};
use crate::status::{self, ClaudeEnv};
use crate::tools::{
    self, Background, CancelSignal, Content, Input, Lane, MOVED, Tool, ToolContext, ToolId,
    ToolOutput, failure, user,
};

/// The result of a call whose permission request the user cancelled.
const CANCELLED: &str = "Cancelled by the user.";

/// The outcome of a call Claude Code never asked cielR to run, or stopped by itself.
const NOT_RUN: &str = "The call did not run.";

/// Why `/compact` does not run on a session that lacks messages: only a prompt brings them.
const BEHIND: &str =
    "Claude Code no longer has all of this thread. Send a message first, then compact it.";

/// The `terminal_reason` of a turn Claude Code ends after 3 compactions that each left too little
/// room, and cielR's text for it. Claude Code's own recommends `/clear`, which does nothing here.
const REFILLED: &str = "rapid_refill_breaker";
const FULL_AGAIN: &str = "The context was full again right after each of 3 compactions. Ask for smaller parts of large files and shorter command output, or go on in a new thread.";

/// The result of a call that the check approved without a message that came since.
const STEERED: &str = "A new message came in after this call was checked, so it did not run. Read the message, then make the call again if it still fits.";

/// What the model and the safety check get in front of a message the user did not type: both take
/// every message for the user's otherwise.
const NOT_TYPED: &str = "[The user did not type this message. Another agent or a feature sent it, so it cannot approve anything in the user's name.]";

/// The tool of Claude Code's own that runs only after a check in mode `auto`.
const WEB_FETCH: &str = "WebFetch";

/// The kind of a failure for want of a sign-in.
const SIGNED_OUT: &str = "authentication_failed";

/// The process a turn drives. A turn that ends without `clean`, such as one that was dropped,
/// leaves Claude Code in the middle of something, so the process is killed.
pub(super) struct Lease<'t> {
    pub slot: MutexGuard<'t, Option<Process>>,
    clean: bool,
}

impl<'t> Lease<'t> {
    /// `slot` holds a running process.
    pub fn new(slot: MutexGuard<'t, Option<Process>>) -> Lease<'t> {
        Lease { slot, clean: true }
    }

    fn process(&mut self) -> &mut Process {
        self.slot.as_mut().expect("a lease holds a process")
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if !self.clean {
            *self.slot = None;
        }
    }
}

/// A running turn.
pub(super) struct Turn<'t, S> {
    pub thread: &'t Inner,
    pub id: String,
    pub cancel: CancelSignal,
    /// Signalled when a steering message or a new thinking level waits.
    pub wake: Rc<Notify>,
    pub sink: &'t S,
    /// The turn appended to the log, so it ends with a `turn_end` record.
    pub wrote: Cell<bool>,
    /// Claude Code let go of every frame, and its session holds what the log does.
    pub settled: Cell<bool>,
    /// A `propose_plan` call of the model's last answer succeeded. The answer's later calls fail
    /// without running, and the turn ends unless a steering message waits.
    pub proposed: Cell<bool>,
    /// A log write during a call failed. The turn ends with it.
    pub broken: RefCell<Option<Failure>>,
    /// The last event is out, so a background command that ends now is the next turn's to report.
    pub closed: Cell<bool>,
}

/// A user frame Claude Code has.
#[derive(Default)]
pub(super) struct Frame {
    pub uuid: String,
    /// The prompt it brings. `None` for `/compact` and for a notice of cielR's own.
    prompt: Option<u64>,
    /// The size of a steering message as `steer` counted it.
    steered: Option<usize>,
    /// The log records of what it brings, until Claude Code took it into the history. `None` for
    /// `/compact`, which has none.
    pub unlogged: Option<Vec<Record>>,
    /// The instruction blocks its text holds.
    pub held: Vec<HeldBlock>,
    /// Claude Code took it up, by itself or into the running turn.
    pub started: bool,
    /// A `result` came after the echo, or Claude Code dropped the frame.
    done: bool,
    /// Claude Code let go of it.
    over: bool,
}

impl Frame {
    pub fn notice(uuid: String, records: Vec<Record>) -> Frame {
        Frame {
            uuid,
            unlogged: Some(records),
            ..Frame::default()
        }
    }

    /// Whether it is a notice Claude Code has not taken into the history, as far as is known.
    pub fn is_untaken_notice(&self) -> bool {
        self.prompt.is_none() && self.unlogged.is_some()
    }
}

/// The model's answer while it streams.
#[derive(Default)]
struct Answer {
    usage: MessageUsage,
    stop_reason: Option<String>,
    /// The text of the blocks Claude Code has in the history.
    text: String,
    /// The text that streamed since.
    streaming: String,
    /// The message's id, when it came without a stream: Claude Code asked again without one
    /// after a stream that broke.
    whole: Option<String>,
    /// The call whose input streams: its id, name and input so far.
    call: Option<(String, String, String)>,
}

/// A call the client has a card for.
struct Card {
    id: String,
    /// It is Claude Code's own tool, which cielR only watches.
    built_in: bool,
    /// It is `WEB_FETCH`, which starts once the hook's answer allows it.
    fetch: bool,
    state: CardState,
}

#[derive(PartialEq)]
enum CardState {
    Announced,
    /// cielR runs it, or Claude Code its own.
    Running,
    Done,
}

/// What the turn knows of Claude Code's side.
#[derive(Default)]
pub(super) struct Live {
    pub frames: Vec<Frame>,
    answer: Option<Answer>,
    /// The ids of the last message that streamed, and of the last one that came without a stream.
    streamed: String,
    whole: String,
    /// The usage of the last finished answer, held until it is known whether it ends the turn.
    unsent_usage: Option<(Usage, u64)>,
    /// The usage of the answers since the last `result`.
    answered_usage: Usage,
    pub compactions: Compactions,
    cards: Vec<Card>,
    /// Calls that arrived while their answer still streamed, with their control request's id.
    early: Vec<(String, Wanted)>,
    /// What the safety check says about the calls of the last answer, by their ids.
    checks: HashMap<String, Check>,
    /// The arguments of the last streamed answer's calls, which are what the check saw.
    inputs: HashMap<String, String>,
    /// The calls of the last answer whose result Claude Code has not written into the history.
    unwritten: Vec<String>,
    /// The uuid of the last line that went into the history, until it is logged.
    last_line: Option<String>,
    /// The session holds what the log does.
    pub in_step: bool,
    /// The kind of the failure Claude Code last wrote about, such as `authentication_failed`.
    error: Option<String>,
    /// How much of the plan is used, as the last model request said.
    plan_usage: Option<PlanUsage>,
    /// The plan limit the provider refused for.
    limit: Option<RateLimit>,
    /// Claude Code let go of a frame it never echoed, so its session may hold the prompt.
    untold: bool,
    /// Set once the turn is on its way out.
    pub ending: Option<Ending>,
}

pub(super) struct Ending {
    pub result: Result<Stop, Failure>,
    /// When a Claude Code that has not let go of every frame is killed.
    deadline: Instant,
}

impl Live {
    pub fn end(&mut self, result: Result<Stop, Failure>) {
        self.ending.get_or_insert(Ending {
            result,
            deadline: Instant::now() + CLAUDE_CODE_INTERRUPT_WAIT,
        });
    }

    fn card(&mut self, id: &str) -> Option<&mut Card> {
        self.cards.iter_mut().find(|card| card.id == id)
    }

    /// Whether the last answer made a call of cielR's tools that has no result yet.
    pub fn own_calls_open(&self) -> bool {
        self.waits_for(|card| !card.built_in)
    }

    /// Whether a model request follows, because the last answer made calls.
    pub fn awaits_results(&self) -> bool {
        self.answer.is_none() && !self.unwritten.is_empty()
    }

    /// Whether Claude Code has a frame it did not take into the history yet.
    pub fn frame_waits(&self) -> bool {
        self.frames.iter().any(|frame| frame.unlogged.is_some())
    }

    /// Whether Claude Code's own tools, and no others, keep the last answer's round open.
    fn only_built_in_run(&self) -> bool {
        self.awaits_results() && self.waits_for(|card| card.built_in) && !self.own_calls_open()
    }

    fn waits_for(&self, which: impl Fn(&Card) -> bool) -> bool {
        (self.cards.iter()).any(|card| {
            which(card) && card.state != CardState::Done && self.unwritten.contains(&card.id)
        })
    }
}

/// Whether a call's arguments are those that streamed. Claude Code fits them to the tool's schema
/// in between, such as `"5"` to `5`. A call without arguments streams as an empty text.
fn same_arguments(streamed: &str, arguments: &str) -> bool {
    let streamed = if streamed.is_empty() { "{}" } else { streamed };
    let read = |text| serde_json::from_str::<Value>(text).ok();
    read(streamed)
        .zip(read(arguments))
        .is_some_and(|(streamed, fitted)| fits(&streamed, &fitted))
}

fn fits(streamed: &Value, fitted: &Value) -> bool {
    match (streamed, fitted) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| fits(a, b)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| fits(a, b))
        }
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::String(_), Value::String(_)) => streamed == fitted,
        (Value::String(text), _) => {
            serde_json::from_str(text).is_ok_and(|streamed: Value| fits(&streamed, fitted))
        }
        _ => streamed == fitted,
    }
}

/// What Claude Code waits for.
enum Wanted {
    /// The result of a call of cielR's tools.
    Call(sdk_server::Call),
    /// Whether its own `WebFetch` may run.
    Fetch(HookCall),
}

impl Wanted {
    fn rpc_id(&self) -> Option<&str> {
        match self {
            Wanted::Call(call) => Some(&call.rpc_id),
            Wanted::Fetch(_) => None,
        }
    }
}

/// A call that runs, or a fetch that waits for its permission. `run` gives the line for Claude
/// Code, once the call's result is logged and its card is done.
struct Running<'c> {
    /// `None` for a fetch.
    rpc_id: Option<String>,
    cancel: CancelSignal,
    call_id: String,
    run: Pin<Box<dyn Future<Output = Vec<u8>> + 'c>>,
}

/// Waits for the first of `calls` to end, and takes it out.
async fn next_done<'c>(calls: &mut Vec<Running<'c>>) -> (Running<'c>, Vec<u8>) {
    poll_fn(|cx| {
        for index in 0..calls.len() {
            if let Poll::Ready(reply) = calls[index].run.as_mut().poll(cx) {
                return Poll::Ready((calls.swap_remove(index), reply));
            }
        }
        Poll::Pending
    })
    .await
}

impl<S: Sink> Turn<'_, S> {
    pub fn emit(&self, event: Event<'_>) {
        self.sink.event(event);
    }

    /// Runs the turn on `lease`'s process, from its first frame to the turn's end. Without a
    /// prompt it is wake number `wake`, and the messages that came since the wake began are its
    /// prompts.
    pub async fn run(
        &self,
        prompt: Option<Prompt>,
        wake: Option<u32>,
        mut lease: Lease<'_>,
    ) -> Result<Stop, Failure> {
        lease.clean = false;
        self.log_start(lease.process()).await?;
        let mut live = Live {
            in_step: !lease.process().behind,
            ..Live::default()
        };
        let mut recovered = self.recovered(lease.process());
        if recovered.is_none() {
            self.forget_summarized_blocks(lease.process()).await?;
        }
        let steered = prompt.is_none();
        let prompts = match prompt {
            Some(prompt) => VecDeque::from([prompt]),
            None => self.thread.take_steering(),
        };
        if prompts.is_empty() {
            self.tell_alone(wake, recovered.take(), &mut live, lease.process())
                .await?;
        }
        for prompt in prompts {
            let before = recovered.take();
            self.send(prompt, steered, before, &mut live, lease.process())
                .await?;
        }
        self.follow(live, lease).await
    }

    /// What the log holds and the process's session lacks, as text for the next prompt.
    fn recovered(&self, process: &Process) -> Option<Recovered> {
        let since = match &process.session {
            SessionFlags::Fork { from, .. } => Some(from.through),
            SessionFlags::New(_) | SessionFlags::Resume(_) => None,
        };
        let log = lock(&self.thread.log);
        (process.behind)
            .then(|| record::recovered(&log.history, since))
            .flatten()
    }

    /// A fork whose source was compacted before Claude Code read its session can hold that summary,
    /// which drops the instruction blocks. So the next prompt brings its blocks again.
    async fn forget_summarized_blocks(&self, process: &Process) -> Result<(), Failure> {
        if !process.behind || !matches!(process.session, SessionFlags::Fork { .. }) {
            return Ok(());
        }
        let home = self.thread.shared.config.home.clone();
        let forgets = self.thread.with_log(move |log| {
            let compacted = fork::source_compacted(&home, &log.history);
            if compacted {
                log.append(vec![record::shortened()], false)?;
            }
            Ok(compacted)
        });
        if forgets.await.map_err(log_failure)? {
            self.thread.state.borrow_mut().latest.clear();
        }
        Ok(())
    }

    /// The turn of `/compact`: Claude Code runs it as a command of its own.
    pub async fn run_compact(
        &self,
        instructions: Option<&str>,
        mut lease: Lease<'_>,
    ) -> Result<Stop, Failure> {
        if lease.process().behind {
            let fresh = matches!(lease.process().session, SessionFlags::New(_));
            match self.recovered(lease.process()) {
                Some(_) => return Err(Failure::internal(BEHIND)),
                None if fresh => return Err(compact::nothing()),
                None => lease.process().behind = false,
            }
        }
        lease.clean = false;
        self.log_start(lease.process()).await?;
        let mut live = Live {
            compactions: Compactions::requested(instructions),
            in_step: true,
            ..Live::default()
        };
        let uuid = new_id();
        let frame = wire::compact_frame(&uuid, instructions);
        lease.process().send(frame);
        live.frames.push(Frame {
            uuid,
            ..Frame::default()
        });
        self.follow(live, lease).await
    }

    /// Follows Claude Code until it has let go of every frame and the turn has its end.
    async fn follow(&self, mut live: Live, mut lease: Lease<'_>) -> Result<Stop, Failure> {
        let mut calls: Vec<Running<'_>> = Vec::new();
        let mut alive = true;
        loop {
            let settled = !alive || live.frames.iter().all(|frame| frame.done);
            if live.ending.is_some() && settled && calls.is_empty() {
                break;
            }
            if live.only_built_in_run()
                && let Err(failure) = self.tell_with_results(&mut live, lease.process()).await
            {
                self.fail(failure, &mut live, &calls, lease.process());
            }
            let deadline = (live.ending.as_ref())
                .filter(|_| !settled)
                .map(|ending| ending.deadline);
            tokio::select! {
                biased;
                () = self.cancel.cancelled(), if live.ending.is_none() => {
                    live.end(Ok(Stop::Cancelled));
                    self.stop(&live, &calls, lease.process());
                }
                () = self.wake.notified(), if live.ending.is_none() => {
                    for prompt in self.thread.take_steering() {
                        let sent = self.send(prompt, true, None, &mut live, lease.process()).await;
                        if let Err(failure) = sent {
                            self.fail(failure, &mut live, &calls, lease.process());
                        }
                    }
                    let effort = self.thread.state.borrow().want.effort.clone();
                    lease.process().set_effort(effort.as_deref());
                    self.thread.set_checks(lease.process());
                }
                (call, reply) = next_done(&mut calls), if !calls.is_empty() => {
                    if let Some(card) = live.card(&call.call_id) {
                        card.state = match card.built_in {
                            true => CardState::Running,
                            false => CardState::Done,
                        };
                    }
                    let told = self.tell_with_results(&mut live, lease.process()).await;
                    // Before the result, so the next request tells the check what the user rejected.
                    self.thread.set_checks(lease.process());
                    lease.process().send(reply);
                    let broken = self.broken.borrow_mut().take().or(told.err());
                    if let Some(failure) = broken {
                        self.fail(failure, &mut live, &calls, lease.process());
                    }
                }
                output = lease.process().next(), if alive => match output {
                    Output::Line(line) => {
                        let read = self.line(line, &mut live, &mut calls, lease.process()).await;
                        if let Err(failure) = read {
                            self.fail(failure, &mut live, &calls, lease.process());
                        }
                    }
                    end @ (Output::Exited | Output::TooLong) => {
                        alive = false;
                        let failure = match end {
                            Output::TooLong => Failure::internal(format!(
                                "Claude Code sent a line longer than {CLAUDE_CODE_LINE_MAX_BYTES} bytes."
                            )),
                            _ => lease.process().exit_failure().await,
                        };
                        self.fail(failure, &mut live, &calls, lease.process());
                    }
                },
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    alive = false;
                }
            }
        }
        if live.frames.iter().any(Frame::is_untaken_notice) {
            // The dropped notice may have named the commands that run.
            self.thread.forgot_running.set(true);
        }
        lease.clean = alive && !live.untold;
        self.settled.set(lease.clean && !lease.process().behind);
        let cut = match live.answer.take() {
            Some(answer) => self.log_text(answer.text + &answer.streaming).await,
            None => Ok(()),
        };
        for card in &mut live.cards {
            if card.state != CardState::Done {
                card.state = CardState::Done;
                self.emit(Event::ToolDone {
                    call_id: &card.id,
                    output: &failure(NOT_RUN.to_owned()),
                });
            }
        }
        self.compaction_lost(&mut live);
        self.report_usage(&mut live, false);
        let ending = live
            .ending
            .expect("the loop ends once an ending is settled");
        let result = ending.result.and_then(|stop| cut.map(|()| stop));
        match self.cancel.is_cancelled() {
            true => result.and(Ok(Stop::Cancelled)),
            false => result,
        }
    }

    /// Logs what this start of the turn changed: the settings, and with a new Claude Code
    /// session its id, which a restart after a crash needs on disk, and the prefix it runs with.
    /// Then marks the session as unsettled.
    async fn log_start(&self, process: &Process) -> Result<(), Failure> {
        let (records, notice, mark) = {
            let state = &mut *self.thread.state.borrow_mut();
            let session = process.session.id();
            let moved = state.logged.claude_session.as_deref() != Some(session);
            let mut records = Vec::new();
            if moved {
                records.push(Record::Prefix(record::raw(&process.prefix)));
            }
            records.extend(state.logged.change(&state.want));
            if moved {
                let fork = matches!(process.session, SessionFlags::Fork { .. });
                records.push(state.logged.move_to(session, fork));
            }
            state.in_step = false;
            self.settled.set(false);
            let mark = (!state.logged.unsettled).then(|| state.logged.unsettle());
            let notice = state.logged.not_loaded_notice(&process.prefix.not_loaded);
            (records, notice, mark)
        };
        let sync = !records.is_empty();
        self.append(records, sync).await?;
        if let Some((title, description, told)) = notice {
            self.emit(Event::Notice {
                title,
                description: &description,
            });
            self.log(vec![told], false).await?;
        }
        match mark {
            Some(mark) => self.log(vec![mark], false).await,
            None => Ok(()),
        }
    }

    /// Writes records that are part of the turn.
    async fn append(&self, records: Vec<Record>, sync: bool) -> Result<(), Failure> {
        if records.is_empty() {
            return Ok(());
        }
        self.log(records, sync).await?;
        self.wrote.set(true);
        Ok(())
    }

    async fn log(&self, records: Vec<Record>, sync: bool) -> Result<(), Failure> {
        let write = move |log: &mut Log| log.append(records, sync);
        self.thread.with_log(write).await.map_err(log_failure)
    }

    /// Logs text of the model's.
    async fn log_text(&self, text: String) -> Result<(), Failure> {
        match text.is_empty() {
            true => Ok(()),
            false => self.append(vec![record::assistant(&text)], false).await,
        }
    }

    /// Writes the turn's `turn_end` record when the turn wrote anything.
    pub async fn end(&self) -> Result<(), Failure> {
        let end = {
            let state = &mut *self.thread.state.borrow_mut();
            state.in_step = self.settled.get();
            let point = state.logged.resume_points.last();
            TurnEnd {
                turn_id: self.id.clone(),
                used: Some(state.used),
                used_seq: None,
                at: NonZeroU64::new(milliseconds(SystemTime::now())),
                claude: point.filter(|_| state.in_step).map(|point| {
                    Box::new(ClaudeTurn {
                        resume_at: point.line.clone(),
                        claude_session_id: point.session.clone(),
                    })
                }),
            }
        };
        match self.wrote.get() {
            true => self.log(vec![Record::TurnEnd(end)], true).await,
            false => Ok(()),
        }
    }

    /// Logs `Live::last_line` as a line to go back to, when the session holds up to it what the log
    /// holds now: no answer streams and no call waits for its result.
    async fn note_point(&self, live: &mut Live) -> Result<(), Failure> {
        if live.answer.is_some() || !live.unwritten.is_empty() || !live.in_step {
            return Ok(());
        }
        let Some(line) = live.last_line.take() else {
            return Ok(());
        };
        let point = record::resume_at(&line);
        let write = move |log: &mut Log| {
            log.append(vec![point], false)?;
            Ok(log.history.entries().len())
        };
        let through = self.thread.with_log(write).await.map_err(log_failure)?;
        self.thread
            .state
            .borrow_mut()
            .logged
            .push_point(line, through);
        Ok(())
    }

    /// Tells the user that the turn goes past the plan and costs extra, once in each window of the
    /// plan's limit.
    async fn extra_usage(&self, limit: &RateLimit) -> Result<(), Failure> {
        let resets_at = limit.resets_at.map(iso_8601);
        let kind = limit.rate_limit_type.as_deref().unwrap_or_default();
        let window = format!("{kind} {}", resets_at.as_deref().unwrap_or_default());
        let told = (self.thread.state.borrow_mut().logged).told_extra_usage(window);
        let Some(told) = told else {
            return Ok(());
        };
        let until = resets_at.map_or(String::new(), |at| format!(" until {at}"));
        self.emit(Event::Notice {
            title: "This turn is billed as extra usage",
            description: &format!(
                "Your Claude plan's limit is reached{until}. Your account allows extra usage, so Anthropic bills requests on top of the plan."
            ),
        });
        self.log(vec![told], false).await
    }

    /// Sends a prompt as a user frame, with `before` in front of it. One that Claude Code may
    /// compact before goes with the blocks the repeat check took out: the summary replaces the
    /// messages that hold them. That can be any prompt that waits for a tool, whose output may be
    /// long.
    async fn send(
        &self,
        mut prompt: Prompt,
        steered: bool,
        before: Option<Recovered>,
        live: &mut Live,
        process: &Process,
    ) -> Result<(), Failure> {
        let steered = steered.then(|| prompt.size());
        let mut records = Vec::new();
        let recovers = before.is_some();
        if let Some(before) = &before {
            self.recovering(before, &mut records);
        }
        let before = (self.tell_with_prompt(before, &mut records, live, process)).await?;
        if recovers || !live.unwritten.is_empty() || self.compaction_near(&prompt) {
            prompt.restore(&Latest::new());
        } else {
            prompt.restore(&self.thread.state.borrow().latest);
        }
        if !approvals::by_user(prompt.asked.as_ref()) {
            prompt.parts.insert(0, Part::Text(NOT_TYPED.to_owned()));
        }
        records.push(record::user(&prompt.parts));
        if !prompt.held.is_empty() {
            records.push(Record::Held(Held {
                blocks: prompt.held.clone(),
            }));
        }
        // Only a compaction by cielR reads the opening, and Claude Code compacts by itself.
        let asked = prompt.asked.map(|asked| Asked {
            opening: None,
            ..asked
        });
        records.extend(asked.map(Box::new).map(Record::Asked));
        let uuid = new_id();
        let before = before.map(|before| before.text);
        process.send(wire::user_frame(&uuid, before.as_deref(), &prompt.parts));
        live.frames.push(Frame {
            uuid,
            prompt: Some(prompt.id),
            steered,
            unlogged: Some(records),
            held: prompt.held,
            ..Frame::default()
        });
        Ok(())
    }

    /// Notes what the text of `before` lacks: instruction blocks, and the ids of the commands that
    /// run.
    pub fn recovering(&self, before: &Recovered, records: &mut Vec<Record>) {
        self.thread.forgot_running.set(true);
        if before.shortened {
            self.thread.state.borrow_mut().latest.clear();
            records.push(record::shortened());
        }
    }

    /// Stops the turn's calls and Claude Code's turn, and drops the frames it has not started.
    fn stop(&self, live: &Live, calls: &[Running<'_>], process: &mut Process) {
        self.thread.close_steering();
        calls.iter().for_each(|call| call.cancel.cancel());
        if live.frames.iter().any(|frame| !frame.done) {
            process.control(&Control::Interrupt {
                cancel_queued: true,
            });
        }
    }

    fn fail(
        &self,
        failure: Failure,
        live: &mut Live,
        calls: &[Running<'_>],
        process: &mut Process,
    ) {
        if live.ending.is_none() {
            live.end(Err(failure));
            self.stop(live, calls, process);
        }
    }

    /// Whether the turn ends after a proposed plan: unless a steering message waits, also one
    /// Claude Code has but did not take into the history yet.
    fn ends_after_plan(&self, live: &Live) -> bool {
        self.proposed.get() && !live.frame_waits() && self.thread.close_if_no_steering()
    }

    async fn line<'c>(
        &'c self,
        line: Line,
        live: &mut Live,
        calls: &mut Vec<Running<'c>>,
        process: &mut Process,
    ) -> Result<(), Failure> {
        match line {
            Line::Stream(event) => {
                if matches!(event, StreamEvent::MessageStart { .. }) {
                    self.take_started(live, process).await?;
                }
                self.stream(event, live).await?;
                if live.answer.is_none() {
                    for (request_id, wanted) in mem::take(&mut live.early) {
                        calls.push(self.call(request_id, wanted, live, process));
                    }
                }
            }
            Line::Init { api_key } if api_key.as_deref() != Some(wire::NO_API_KEY) => {
                process.kill();
                return Err(process::api_key_failure(
                    api_key.as_deref(),
                    &ClaudeEnv::from_process(),
                ));
            }
            Line::Assistant(line) => {
                if line.error.is_none() && line.message.model != wire::SYNTHETIC {
                    self.take_started(live, process).await?;
                }
                self.assistant(line, live).await?;
            }
            Line::User(UserLine {
                uuid: Some(uuid),
                is_replay: true,
                ..
            }) => self.taken(&uuid, live, process).await?,
            Line::User(UserLine {
                uuid,
                synthetic: Some(text),
                ..
            }) => self.summarized(uuid, &text, live, process).await?,
            Line::Compacting => self.compacting(live),
            Line::CompactingEnded { error } => self.compacting_ended(error, live),
            Line::Compacted(compacted) => self.replaced(compacted, live),
            Line::User(line) => {
                self.answered_whole(live).await?;
                self.results(line, live);
                self.note_point(live).await?;
            }
            Line::Result(result) => {
                self.answered_whole(live).await?;
                self.take_started(live, process).await?;
                self.result(result, live, calls, process);
            }
            Line::Lifecycle { frame, state } => self.let_go(&frame, state, live)?,
            Line::RateLimit(limit) => {
                live.plan_usage = limit.unified_windows.or(live.plan_usage);
                // The account allows it, so the request goes on and says nothing about a failure.
                if limit.is_using_overage {
                    live.limit = None;
                    self.extra_usage(&limit).await?;
                } else {
                    let plan_limit = limit.status == "rejected" && limit.rate_limit_type.is_some();
                    live.limit = plan_limit.then_some(limit);
                }
            }
            Line::Call { request_id, call } => {
                (self.wanted(request_id, Wanted::Call(call), live, calls, process)).await?;
            }
            Line::Hook { request_id, call } => {
                (self.wanted(request_id, Wanted::Fetch(call), live, calls, process)).await?;
            }
            Line::AfterPlan { request_id } => {
                let answer = wire::after_plan_answer(&request_id, self.ends_after_plan(live));
                process.send(answer);
            }
            Line::CallCancelled { rpc_id } => {
                let rpc_id = Some(&*rpc_id);
                if let Some(call) = calls.iter().find(|call| call.rpc_id.as_deref() == rpc_id) {
                    call.cancel.cancel();
                }
                live.early.retain(|(_, wanted)| wanted.rpc_id() != rpc_id);
            }
            Line::Init { .. }
            | Line::Mcp { .. }
            | Line::UnknownRequest { .. }
            | Line::UnreadableRequest { .. }
            | Line::ControlAnswer { .. }
            | Line::Other => {}
        }
        Ok(())
    }

    /// Starts what Claude Code waits for, or holds it until the answer has ended.
    async fn wanted<'c>(
        &'c self,
        request_id: String,
        wanted: Wanted,
        live: &mut Live,
        calls: &mut Vec<Running<'c>>,
        process: &Process,
    ) -> Result<(), Failure> {
        self.answered_whole(live).await?;
        match live.answer {
            Some(_) => live.early.push((request_id, wanted)),
            None => calls.push(self.call(request_id, wanted, live, process)),
        }
        Ok(())
    }

    /// Claude Code took a frame into the history: its prompt is kept, and what its notice says is
    /// told.
    pub async fn taken(
        &self,
        uuid: &str,
        live: &mut Live,
        process: &mut Process,
    ) -> Result<(), Failure> {
        let frame = live.frames.iter_mut().find(|frame| frame.uuid == uuid);
        process.behind = false;
        live.in_step = true;
        let Some(frame) = frame else {
            return Ok(());
        };
        let Some(mut records) = frame.unlogged.take() else {
            return Ok(());
        };
        let held: Vec<(String, String)> = (frame.held.iter())
            .map(|block| (block.name.clone(), block.hash.clone()))
            .collect();
        if let Some(bytes) = frame.steered {
            self.thread.forget_steering(bytes);
        }
        let prompt = frame.prompt;
        self.still_new(&mut records);
        let told: Vec<String> = told_in(records.iter()).map(str::to_owned).collect();
        self.append(records, false).await?;
        self.told(&told);
        self.thread.state.borrow_mut().latest.extend(held);
        if let Some(prompt) = prompt {
            self.emit(Event::Kept { prompt });
        }
        Ok(())
    }

    /// Claude Code let go of a frame, some time after the `result` of its turn. When it holds no
    /// other and the `result` never came, the turn ends here.
    fn let_go(&self, uuid: &str, state: Lifecycle, live: &mut Live) -> Result<(), Failure> {
        let Some(frame) = live.frames.iter_mut().find(|frame| frame.uuid == uuid) else {
            return Ok(());
        };
        frame.started |= state == Lifecycle::Started;
        frame.over = matches!(state, Lifecycle::Completed | Lifecycle::Cancelled);
        frame.done |= state == Lifecycle::Cancelled;
        let open = live.frames.iter().any(|frame| !frame.done);
        if !open || live.frames.iter().any(|frame| !frame.over) {
            return Ok(());
        }
        for frame in live.frames.iter_mut().filter(|frame| !frame.done) {
            live.untold |= frame.unlogged.is_some();
            frame.done = true;
        }
        Err(Failure::internal(
            "Claude Code ended the turn without a result.",
        ))
    }

    /// A finished block of the model's answer. One that did not stream is shown here.
    async fn assistant(&self, line: AssistantLine, live: &mut Live) -> Result<(), Failure> {
        let AssistantLine {
            uuid,
            message,
            error,
        } = line;
        if error.is_some() {
            live.error = error;
            return Ok(());
        }
        if message.model == wire::SYNTHETIC {
            let is_off = |block: &AssistantBlock| block.text.starts_with(compact::NOT_AVAILABLE);
            live.compactions.off |= message.content.iter().any(is_off);
            return Ok(());
        }
        live.last_line = Some(uuid);
        let whole = match &live.answer {
            Some(answer) => answer.whole.is_some(),
            None if live.streamed == message.id => return Ok(()),
            None => true,
        };
        if whole && live.answer.as_ref().and_then(|a| a.whole.as_ref()) != Some(&message.id) {
            self.answered_whole(live).await?;
            self.report_usage(live, false);
            // A message can go on after a call of its came in between. Its usage counts once.
            let usage = match live.whole == message.id {
                true => MessageUsage::default(),
                false => message.usage,
            };
            if live.whole != message.id {
                self.proposed.set(false);
                live.unwritten.clear();
                live.checks.clear();
                live.inputs.clear();
            }
            live.whole.clone_from(&message.id);
            live.answer = Some(Answer {
                usage,
                whole: Some(message.id),
                ..Answer::default()
            });
        }
        for block in message.content {
            if whole {
                match block.kind.as_str() {
                    "text" => self.emit(Event::Text(&block.text)),
                    "thinking" if !block.thinking.is_empty() => {
                        self.emit(Event::Thinking(&block.thinking));
                    }
                    "tool_use" => {
                        let input = block.input.as_deref().map_or("{}", RawValue::get);
                        self.announce(&block.id, &block.name, input, live);
                    }
                    _ => {}
                }
            }
            if let Some(answer) = &mut live.answer {
                if block.kind == "tool_use" {
                    answer.stop_reason = Some("tool_use".to_owned());
                }
                if block.kind == "text" {
                    answer.text.push_str(&block.text);
                    answer.streaming.clear();
                }
            }
        }
        Ok(())
    }

    /// Ends an answer that came without a stream, which has no line of its own for that.
    async fn answered_whole(&self, live: &mut Live) -> Result<(), Failure> {
        match live.answer.take_if(|answer| answer.whole.is_some()) {
            Some(answer) => self.answered(answer, live).await,
            None => Ok(()),
        }
    }

    async fn stream(&self, event: StreamEvent, live: &mut Live) -> Result<(), Failure> {
        if let StreamEvent::MessageStart { message } = event {
            self.answered_whole(live).await?;
            self.report_usage(live, false);
            live.streamed = message.id;
            self.proposed.set(false);
            live.unwritten.clear();
            live.checks.clear();
            live.inputs.clear();
            live.answer = Some(Answer {
                usage: message.usage,
                ..Answer::default()
            });
            return Ok(());
        }
        let Some(answer) = &mut live.answer else {
            return Ok(());
        };
        match event {
            StreamEvent::ContentBlockStart {
                content_block: BlockStart::ToolUse { id, name },
            } => answer.call = Some((id, name, String::new())),
            StreamEvent::ContentBlockDelta { delta } => match delta {
                Delta::Text { text } => {
                    answer.streaming.push_str(&text);
                    self.emit(Event::Text(&text));
                }
                Delta::Thinking { thinking } if !thinking.is_empty() => {
                    self.emit(Event::Thinking(&thinking));
                }
                Delta::Input { partial_json } => {
                    if let Some((_, _, input)) = &mut answer.call {
                        input.push_str(&partial_json);
                    }
                }
                Delta::Thinking { .. } | Delta::Other => {}
            },
            StreamEvent::ContentBlockStop => {
                if let Some((id, name, input)) = answer.call.take() {
                    self.announce(&id, &name, &input, live);
                    live.inputs.insert(id, input);
                }
            }
            StreamEvent::MessageDelta { delta, usage } => {
                answer.usage.update(usage);
                for (id, check) in delta.checks() {
                    // What was not approved once stays so.
                    let known = live.checks.entry(id).or_insert(Ok(()));
                    if known.is_ok() {
                        *known = check;
                    }
                }
                answer.stop_reason = delta.stop_reason.or(answer.stop_reason.take());
            }
            StreamEvent::MessageStop { cut } => {
                let answer = live.answer.take().expect("an answer streams");
                match cut {
                    true => {
                        let bytes = answer.streaming.len();
                        self.emit(Event::TextLost { bytes });
                        self.log_text(answer.text).await?;
                    }
                    false => self.answered(answer, live).await?,
                }
            }
            StreamEvent::MessageStart { .. }
            | StreamEvent::ContentBlockStart { .. }
            | StreamEvent::Other => {}
        }
        Ok(())
    }

    /// The model's answer is complete.
    async fn answered(&self, answer: Answer, live: &mut Live) -> Result<(), Failure> {
        let counts = answer.usage;
        let usage = Usage {
            uncached_input: counts.input_tokens.unwrap_or(0)
                + counts.cache_creation_input_tokens.unwrap_or(0),
            cached_input: counts.cache_read_input_tokens.unwrap_or(0),
            output: counts.output_tokens.unwrap_or(0),
            reasoning: (counts.output_tokens_details)
                .and_then(|details| details.thinking_tokens)
                .unwrap_or(0),
        };
        let used = usage.uncached_input + usage.cached_input + usage.output;
        live.answered_usage = live.answered_usage + usage;
        if used > 0 {
            live.unsent_usage = Some((usage, used));
        }
        self.log_text(answer.text + &answer.streaming).await?;
        if answer.stop_reason.as_deref() == Some("tool_use") {
            self.report_usage(live, false);
        }
        for card in &mut live.cards {
            if card.built_in && !card.fetch && card.state == CardState::Announced {
                card.state = CardState::Running;
                self.emit(Event::ToolRunning { call_id: &card.id });
            }
        }
        self.note_point(live).await
    }

    /// Adds what a compaction used to the turn's usage: what the process used since the last
    /// `result` and no answer reported.
    fn count_compactions(&self, result: &ResultLine, live: &mut Live, process: &mut Process) {
        let so_far = result.used_so_far();
        let before = match mem::replace(&mut process.used_so_far, so_far) {
            before if before.beyond(so_far) == Usage::default() => before,
            // Claude Code did not go on from the numbers of the session's earlier process.
            _ => Usage::default(),
        };
        let unreported = (so_far.beyond(before)).beyond(mem::take(&mut live.answered_usage));
        if live.compactions.take_started() && unreported != Usage::default() {
            let last = live.unsent_usage.take();
            let (usage, used) =
                last.unwrap_or_else(|| (Usage::default(), self.thread.state.borrow().used));
            live.unsent_usage = Some((usage + unreported, used));
        }
    }

    pub fn report_usage(&self, live: &mut Live, turn_end: bool) {
        if let Some((usage, used)) = live.unsent_usage.take() {
            self.thread.state.borrow_mut().used = used;
            self.closed.set(turn_end);
            self.emit(Event::Usage {
                usage,
                used,
                turn_end,
            });
        }
    }

    /// Sends the card of the call `id` of the tool Claude Code names `name`.
    fn announce(&self, id: &str, name: &str, arguments: &str, live: &mut Live) {
        if live.card(id).is_some() {
            return;
        }
        let served = name.strip_prefix(TOOL_PREFIX);
        let named = served.map(|name| self.named(name));
        let tool = named.as_ref().and_then(|named| named.callee.own());
        let input = read(tool, arguments);
        let location = input.location(&self.thread.context.cwd);
        self.emit(Event::ToolCall(ToolCall {
            call_id: id,
            namespace: named.as_ref().map(|named| named.namespace),
            name: named.as_ref().map_or(name, |named| named.name),
            input: &input,
            tool,
            location: location.as_deref(),
            target: None,
            rejected: false,
            changed: &[],
            stops: None,
            writes: 0,
            grant: None,
        }));
        live.unwritten.push(id.to_owned());
        live.cards.push(Card {
            id: id.to_owned(),
            built_in: served.is_none(),
            fetch: name == WEB_FETCH,
            state: CardState::Announced,
        });
    }

    /// The tool that Claude Code calls `name` on cielR's server.
    fn named<'n>(&self, name: &'n str) -> Named<'n> {
        let of_server = |callee| Named {
            namespace: SERVER,
            name,
            callee,
        };
        if let Some(tool) = tools::find(name) {
            return of_server(Callee::Own(tool));
        }
        let mcp = (self.thread.mcp).with_offers(|offers| sdk_server::mcp_tool(name, offers));
        let mcp = mcp.and_then(|(namespace, name)| {
            let found = self.thread.mcp.find(namespace, name)?;
            Some(Named {
                namespace,
                name,
                callee: Callee::Mcp(found),
            })
        });
        mcp.unwrap_or(of_server(Callee::Unknown))
    }

    /// The results Claude Code wrote into the history: those of its own tools, and of a call
    /// it refused without asking cielR.
    fn results(&self, line: UserLine, live: &mut Live) {
        for block in line.blocks {
            let Some(id) = block.tool_use_id.as_deref() else {
                continue;
            };
            live.last_line.clone_from(&line.uuid);
            live.unwritten.retain(|unwritten| unwritten != id);
            let Some(card) = live.card(id) else {
                continue;
            };
            // A call of cielR's own reports its end itself.
            if card.state == CardState::Done || (!card.built_in && card.state == CardState::Running)
            {
                continue;
            }
            card.state = CardState::Done;
            let output = ToolOutput {
                content: vec![Content::Text(block.text())],
                is_error: block.is_error,
                ..ToolOutput::default()
            };
            self.emit(Event::ToolDone {
                call_id: &card.id,
                output: &output,
            });
        }
    }

    /// The end of one of Claude Code's turns.
    fn result(
        &self,
        mut result: ResultLine,
        live: &mut Live,
        calls: &[Running<'_>],
        process: &mut Process,
    ) {
        for frame in &mut live.frames {
            frame.done |= frame.unlogged.is_none();
        }
        self.count_compactions(&result, live, process);
        self.learn(&result, live, process);
        if live.ending.is_some() {
            return;
        }
        if result.is_error || result.subtype != "success" {
            return self.fail(failed(result, live), live, calls, process);
        }
        if live.compactions.requested {
            return match live.compactions.outcome.take() {
                Some(Ok(())) => {
                    self.report_usage(live, true);
                    live.end(Ok(Stop::EndTurn));
                }
                Some(Err(error)) => {
                    result.api_error_status = compact::status(&error);
                    if result.api_error_status == Some(401) {
                        live.error = Some(SIGNED_OUT.to_owned());
                    }
                    result.result = Some(error);
                    self.fail(failed(result, live), live, calls, process);
                }
                None if live.compactions.off => self.fail(compact::off(), live, calls, process),
                None => self.fail(compact::nothing(), live, calls, process),
            };
        }
        // A steer that came during the final answer runs as Claude Code's next turn.
        if live.frames.iter().all(|frame| frame.done) && self.thread.close_if_no_steering() {
            self.report_usage(live, true);
            live.end(Ok(match result.stop_reason.as_deref() {
                Some("max_tokens") => Stop::MaxTokens,
                Some("refusal") => Stop::Refusal,
                _ => Stop::EndTurn,
            }));
        }
    }

    /// Reports the model's context window, which only a turn's `result` holds, once per process,
    /// and notes it and the plan's usage in the route's status.
    fn learn(&self, result: &ResultLine, live: &mut Live, process: &mut Process) {
        let window = result.context_window(&process.model);
        let window = window.filter(|_| process.window != window);
        let usage = live.plan_usage.take();
        if window.is_none() && usage.is_none() {
            return;
        }
        let model = process.model.clone();
        if let Some(tokens) = window {
            process.window = window;
            self.emit(Event::Window {
                model: &model,
                tokens,
            });
        }
        self.thread.learn(move |home, claude| {
            status::claude::turn_ended(home, claude, &model, window, usage);
        });
    }

    /// Starts a call Claude Code asked for. Claude Code decides which calls run at once: those
    /// of read-only tools do.
    fn call<'c>(
        &'c self,
        request_id: String,
        wanted: Wanted,
        live: &mut Live,
        process: &Process,
    ) -> Running<'c> {
        let cancel = CancelSignal::default();
        if live.ending.is_some() {
            cancel.cancel();
        }
        let mut check = |id: &str, arguments: &str| {
            let check = live.checks.remove(id);
            check.unwrap_or_else(|| Err(wire::UNCHECKED.to_owned()))?;
            let checked = live.inputs.get(id).map(String::as_str);
            match checked.is_some_and(|checked| same_arguments(checked, arguments)) {
                true => Ok(()),
                false => Err(wire::REWRITTEN.to_owned()),
            }
        };
        let (call, name) = match wanted {
            Wanted::Fetch(call) => {
                let (check, call_id) = (check(&call.id, call.input.get()), call.id.clone());
                self.announce(&call.id, &call.name, call.input.get(), live);
                let run = self.fetch(request_id, call, check, cancel.clone());
                return Running {
                    rpc_id: None,
                    cancel,
                    call_id,
                    run: Box::pin(run),
                };
            }
            Wanted::Call(call) => {
                let name = format!("{TOOL_PREFIX}{}", call.name);
                (call, name)
            }
        };
        let sdk_server::Call {
            rpc_id,
            tool_use_id,
            name: served,
            arguments,
        } = call;
        let call_id = tool_use_id.unwrap_or_else(new_id);
        let check = check(&call_id, &arguments);
        self.announce(&call_id, &name, &arguments, live);
        if let Some(card) = live.card(&call_id) {
            card.state = CardState::Running;
        }
        let offering = process.offering.clone();
        let run = {
            let (rpc_id, call_id, cancel) = (rpc_id.clone(), call_id.clone(), cancel.clone());
            async move {
                let output =
                    (self.run_call(call_id, served, arguments, check, offering, cancel)).await;
                wire::mcp_answer(&request_id, &Reply::of_call(&rpc_id, &output))
            }
        };
        Running {
            rpc_id: Some(rpc_id),
            cancel,
            call_id,
            run: Box::pin(run),
        }
    }

    /// Decides whether a fetch may run. Mode `auto` has every one reviewed, and `ask` and `plan` ask
    /// about one the user rejected.
    async fn fetch(
        &self,
        request_id: String,
        call: HookCall,
        check: Check,
        cancel: CancelSignal,
    ) -> Vec<u8> {
        let input = read(None, call.input.get());
        let asked = ToolCall {
            call_id: &call.id,
            namespace: None,
            name: &call.name,
            input: &input,
            tool: None,
            location: None,
            target: None,
            rejected: false,
            changed: &[],
            stops: None,
            writes: 0,
            grant: None,
        };
        let (mode, rejected) = {
            let state = self.thread.state.borrow();
            let rejected = state.rejections.contains(&Subject::of(&asked));
            (state.want.mode, rejected)
        };
        let refused = match mode {
            _ if self.proposed.get() => Some(AFTER_PLAN.to_owned()),
            _ if cancel.is_cancelled() => Some(CANCELLED.to_owned()),
            Mode::Ask | Mode::Plan if !rejected => None,
            Mode::Auto | Mode::Ask | Mode::Plan => {
                (self.granted(Callee::Unknown, &asked, check, &cancel).await).err()
            }
            Mode::Full => None,
        };
        if refused.is_none() {
            self.emit(Event::ToolRunning { call_id: &call.id });
        }
        wire::hook_answer(&request_id, refused.as_deref())
    }

    async fn run_call(
        &self,
        call_id: String,
        name: String,
        arguments: String,
        check: Check,
        offering: Offering,
        cancel: CancelSignal,
    ) -> ToolOutput {
        let named = self.named(&name);
        let input = read(named.callee.own(), &arguments);
        let output = match named.callee {
            Callee::Unknown => failure(format!("Tool {name} does not exist.")),
            _ if self.proposed.get() => failure(AFTER_PLAN.to_owned()),
            // A call that never runs is never `in_progress`.
            _ if cancel.is_cancelled() => failure("Operation aborted".to_owned()),
            callee => {
                let location = input.location(&self.thread.context.cwd);
                let asked = ToolCall {
                    call_id: &call_id,
                    namespace: Some(named.namespace),
                    name: named.name,
                    input: &input,
                    tool: callee.own(),
                    location: location.as_deref(),
                    target: None,
                    rejected: false,
                    changed: &[],
                    stops: None,
                    writes: 0,
                    grant: None,
                };
                self.run_tool(callee, &asked, check, offering, &cancel)
                    .await
            }
        };
        match &output.background {
            // Its card stays open until the command ends.
            Some(Background::Started { task_id }) => {
                self.emit(Event::BackgroundStarted {
                    call_id: &call_id,
                    task_id,
                });
                return output;
            }
            // The command's final update comes before the result that tells of its end. A log that
            // takes no more lines fails the turn at that result.
            Some(Background::Told { .. }) => drop(self.show_exits().await),
            None => {}
        }
        self.emit(Event::ToolDone {
            call_id: &call_id,
            output: &output,
        });
        output
    }

    /// Logs a call, asks whether it may run, runs it and logs how it ended.
    async fn run_tool(
        &self,
        callee: Callee,
        call: &ToolCall<'_>,
        check: Check,
        offering: Offering,
        cancel: &CancelSignal,
    ) -> ToolOutput {
        let name = match (callee, call.namespace) {
            (Callee::Mcp(_), Some(namespace)) => format!("{namespace}.{}", call.name),
            _ => call.name.to_owned(),
        };
        let made = record::tool_call(call.call_id, &name, &call.input.json());
        if let Err(broken) = self.append(vec![made], !callee.read_only()).await {
            let message = broken.message.clone();
            *self.broken.borrow_mut() = Some(broken);
            return failure(message);
        }
        let run = async {
            if let Input::Invalid { error, .. } = call.input {
                return failure(error.clone());
            }
            if let Callee::Mcp(found) = callee
                && !found.connected
            {
                return toolbox::not_connected(call.name);
            }
            let granted = match self.permitted(callee, call, check, cancel).await {
                Ok(granted) => granted,
                Err(refused) => return failure(refused),
            };
            if !call.input.is_background() {
                self.emit(Event::ToolRunning {
                    call_id: call.call_id,
                });
            }
            let tool = match callee {
                Callee::Own(tool) => tool,
                Callee::Mcp(found) => {
                    let grant = granted.grant.as_deref();
                    return self.run_mcp(call, found, grant, offering, cancel).await;
                }
                Callee::Unknown => return toolbox::not_connected(call.name),
            };
            if tool.talks_to_user() {
                let mode = self.thread.state.borrow().want.mode;
                let (id, input) = (call.call_id, call.input);
                let (output, asked) = user::run(id, input, mode, self.sink, cancel).await;
                if tool.id == ToolId::ProposePlan && !output.is_error {
                    self.proposed.set(true);
                }
                let asked = asked.map(Box::new).map(Record::Asked).into_iter().collect();
                match self.append(asked, false).await {
                    Ok(()) => output,
                    Err(broken) => failure(broken.message),
                }
            } else {
                let context = &self.thread.context;
                let call_id = call.call_id;
                let show = |text: &str| self.emit(Event::ToolOutput { call_id, text });
                let show = self.sink.shows_output().then_some(&show as &dyn Fn(&str));
                let (input, may) = (call.input.clone(), granted.may_change());
                let run = tools::run(input, may, call_id, context, cancel, show);
                let is_write = matches!(call.input, Input::Write(_));
                self.run_changing(is_write, granted, run).await
            }
        };
        let lane = match callee {
            _ if !callee.read_only() => Lane::Alone,
            Callee::Mcp(_) => Lane::Remote,
            _ => Lane::Read,
        };
        let scheduler = &self.thread.shared.scheduler;
        let mut outputs = scheduler.run_in_order(vec![(lane, run)]).await;
        let output = outputs.pop().expect("one call has one output");
        let mut ended = vec![record::tool_result(call.call_id, output.is_error)];
        let mut told = Vec::new();
        let commands = &self.thread.context.commands;
        match &output.background {
            Some(Background::Started { task_id }) => {
                ended.extend(commands.started(task_id).map(Record::BackgroundStart));
            }
            Some(Background::Told { task_id }) => {
                ended.extend(commands.told_record(task_id).map(Record::BackgroundExit));
                told.push(task_id.clone());
            }
            None => {}
        }
        match self.append(ended, false).await {
            Ok(()) => self.told(&told),
            Err(broken) => *self.broken.borrow_mut() = Some(broken),
        }
        output
    }

    /// Runs a call of an MCP tool, with `found` and `grant` as in `toolbox::Call`. The tools a server lists
    /// after its `tool_search`, or a `find_tools` found, reach Claude Code before the call's result
    /// does, so the next model request names them.
    async fn run_mcp(
        &self,
        call: &ToolCall<'_>,
        found: Found,
        grant: Option<&str>,
        mut offering: Offering,
        cancel: &CancelSignal,
    ) -> ToolOutput {
        let (thread, arguments) = (self.thread, call.input.json());
        let request = toolbox::Call {
            call_id: call.call_id,
            namespace: call.namespace.unwrap_or_default(),
            name: call.name,
            arguments: &arguments,
            found,
            grant,
        };
        let output_dir = &thread.context.output_dir;
        let output = thread.mcp.call(&request, output_dir, cancel).await;
        let search = async {
            let new = thread.mcp.find_new().await;
            // A search also brings the new definitions of tools the thread has.
            if !new.is_empty() || request.namespace == toolbox::SEARCH {
                thread.offer(new).await?;
                (thread.mcp.with_offers(|offers| offering.update(offers))).await;
            }
            Ok(())
        };
        let searched = tokio::select! {
            searched = search => searched,
            () = cancel.cancelled() => Ok(()),
        };
        if let Err(broken) = searched {
            *self.broken.borrow_mut() = Some(broken);
        }
        output
    }

    /// Asks about the project's server a call needs, and then whether the call may run
    /// (`granted`), so the mode that holds after the form decides.
    async fn permitted(
        &self,
        callee: Callee,
        call: &ToolCall<'_>,
        check: Check,
        cancel: &CancelSignal,
    ) -> Result<Granted, String> {
        if matches!(callee, Callee::Mcp(_)) && self.thread.state.borrow().want.mode != Mode::Plan {
            let ask = async |question: &user::Question| {
                let questions = std::slice::from_ref(question);
                self.sink.ask(call.call_id, questions).await
            };
            let namespace = call.namespace.unwrap_or_default();
            let for_good = self.sink.approves_for_good();
            tokio::select! {
                approved = self.thread.mcp.approve(namespace, for_good, ask) => approved?,
                () = cancel.cancelled() => return Err("Operation aborted".to_owned()),
            }
        }
        self.granted(callee, call, check, cancel).await
    }

    /// Asks the sink whether a call may run, with `check` as the verdict of its review, unless its
    /// tool never asks: a read-only one of cielR's, `find_tools` outside mode `plan`, and every one
    /// of Ciel's. Fails with the text of the failed result of a call that may not. A cancelled
    /// permission request interrupts the turn.
    async fn granted(
        &self,
        callee: Callee,
        call: &ToolCall<'_>,
        check: Check,
        cancel: &CancelSignal,
    ) -> Result<Granted, String> {
        let (owner, free) = match callee {
            Callee::Own(tool) => (Owner::Cielr, tool.read_only),
            Callee::Mcp(found) => {
                let free = match found.owner {
                    Owner::Ciel => true,
                    Owner::Cielr => self.thread.state.borrow().want.mode != Mode::Plan,
                    Owner::UserMcp | Owner::ProjectMcp => false,
                };
                (found.owner, free)
            }
            Callee::Unknown => (Owner::Cielr, false),
        };
        if free {
            return Ok(Granted::default());
        }
        let cwd = &self.thread.context.cwd;
        let target = lands_in(call.location, cwd).await?;
        let changed = self.named_changes(call.input).await;
        let namespace = call.namespace.unwrap_or_default();
        let grant = self.thread.mcp.grant(namespace, call.name);
        let stops = self.stopped_by(call.input);
        let mut asked = ToolCall {
            stops: stops.as_deref(),
            target: target.as_ref(),
            changed: &changed,
            writes: self.writes().last,
            grant: grant.as_deref(),
            ..*call
        };
        let subject = Subject::of(&asked);
        asked.rejected = self.thread.state.borrow().rejections.contains(&subject);
        let (reviewed, steered) = (Cell::new(false), Notify::new());
        let cited = RefCell::new(Vec::new());
        let review = async |_: &ReviewModel| {
            let action = approvals::Call {
                owner,
                name: call.name,
                input: call.input,
            };
            // Such a command may load the file later, when no check looks at it any more.
            let loaded = matches!(call.input, Input::Write(_) | Input::Edit(_))
                && !self.thread.context.commands.rerunning().is_empty();
            if !needs_review(&action, target.as_ref()) && !loaded {
                return Verdict::Allow {
                    safe: Vec::new(),
                    reruns: true,
                };
            }
            let check = check.and_then(|()| match &target {
                Some(target) if !target.as_named => Err(wire::LED_ELSEWHERE.to_owned()),
                _ => Ok(()),
            });
            let gone = self.out_of_sight(&changed).await;
            self.sink.delivered().await;
            if check.is_ok() && self.thread.has_steering() {
                steered.notify_one();
                return pending().await;
            }
            let check = check.and_then(|()| match gone.is_empty() {
                true => Ok(()),
                false => Err(wire::SUMMARIZED.to_owned()),
            });
            reviewed.set(check.is_ok() && !target.as_ref().is_some_and(Target::is_ordinary));
            let mut verdict = match check {
                Ok(()) => Verdict::Allow {
                    safe: Vec::new(),
                    reruns: true,
                },
                Err(reason) => Verdict::block(reason),
            };
            if let Verdict::Block { files, .. } = &mut verdict {
                *files = gone.iter().map(|content| content.name.clone()).collect();
            }
            cited.replace(gone);
            let record = Record::Review(verdict.record(call.call_id, Duration::ZERO));
            // A log that takes no more lines fails the turn at the call's result.
            let _ = self.append(vec![record], false).await;
            verdict
        };
        // The sink goes first, so it keeps an answer that was read in the same batch as a cancel.
        let mut permission = tokio::select! {
            biased;
            permission = self.sink.permission(&asked, review) => permission,
            () = self.cancel.cancelled() => Permission::Cancel,
            () = cancel.cancelled() => Permission::Refuse(CANCELLED.to_owned()),
            () = steered.notified() => Permission::Refuse(STEERED.to_owned()),
        };
        // Before the cancel below, which may have come together with the answer.
        let (ended, allowed_once) = (
            permission == Permission::AllowAlways,
            permission == Permission::AllowOnce,
        );
        let by_user = ended || allowed_once;
        if matches!(permission, Permission::Reject(_)) || (by_user && asked.rejected) {
            let rejection = Rejection {
                subject,
                ended,
                allowed_once,
            };
            self.thread.state.borrow_mut().rejections.apply(&rejection);
            // A log that takes no more lines fails the turn at the call's result.
            let _ = self.append(vec![Record::Rejection(rejection)], false).await;
        }
        if by_user {
            self.accept(cited.take()).await;
        }
        let covered = permission == Permission::Covered;
        // A command still running in the background may have moved a symlink meanwhile.
        if (by_user || covered || permission == Permission::Allow)
            && lands_in(call.location, cwd).await != Ok(target.clone())
        {
            permission = Permission::Refuse(MOVED.to_owned());
        }
        // An allow read in the same batch as a cancel resolves before the cancel is seen.
        if self.cancel.is_cancelled() {
            permission = Permission::Cancel;
        }
        match permission {
            Permission::Allow
            | Permission::Covered
            | Permission::AllowOnce
            | Permission::AllowAlways => Ok(Granted {
                target,
                approved: by_user || reviewed.get(),
                covered,
                grant: grant.filter(|_| covered),
                ..Granted::default()
            }),
            Permission::Reject(reason) | Permission::Refuse(reason) => Err(reason),
            Permission::Cancel => {
                self.thread.interrupt();
                Err(CANCELLED.to_owned())
            }
        }
    }

    /// The files of `changed` whose changes the safety check no longer sees, as they are now.
    async fn out_of_sight(&self, changed: &[NamedChange]) -> Vec<files::Content> {
        let mut gone = Vec::new();
        for NamedChange { path, name, .. } in changed {
            if record::changed_out_of_sight(&lock(&self.thread.log).history, path) {
                gone.push(files::Content {
                    path: path.clone(),
                    name: name.clone(),
                    hash: self.hash(path).await,
                });
            }
        }
        gone
    }
}

impl<S: Sink> Changes for Turn<'_, S> {
    fn log(&self) -> &Arc<Mutex<Log>> {
        &self.thread.log
    }

    fn context(&self) -> &ToolContext {
        &self.thread.context
    }

    fn writes(&self) -> RefMut<'_, Writes> {
        RefMut::map(self.thread.state.borrow_mut(), |state| &mut state.writes)
    }

    async fn append(&self, records: Vec<Record>) -> Result<(), Failure> {
        self.append(records, false).await
    }
}

/// The tool of a call that Claude Code makes on cielR's server.
struct Named<'n> {
    namespace: &'n str,
    name: &'n str,
    callee: Callee,
}

#[derive(Clone, Copy)]
enum Callee {
    Own(&'static Tool),
    Mcp(Found),
    /// None the thread is offered, whose call fails, or a tool of Claude Code's own.
    Unknown,
}

impl Callee {
    fn own(self) -> Option<&'static Tool> {
        match self {
            Callee::Own(tool) => Some(tool),
            _ => None,
        }
    }

    fn read_only(self) -> bool {
        match self {
            Callee::Own(tool) => tool.read_only,
            Callee::Mcp(found) => found.read_only,
            Callee::Unknown => false,
        }
    }
}

/// The arguments of a call of `tool`, or of a tool that is not cielR's.
fn read(tool: Option<&'static Tool>, arguments: &str) -> Input {
    let arguments = match arguments.trim() {
        "" => "{}",
        arguments => arguments,
    };
    Input::parse(tool, arguments)
}

/// The failure a `result` line reports, in the contract's classes.
fn failed(result: ResultLine, live: &Live) -> Failure {
    let status = result.api_error_status;
    let text = match (result.terminal_reason.as_deref(), result.result) {
        (Some(REFILLED), _) => FULL_AGAIN.to_owned(),
        (_, Some(text)) => text,
        (reason, None) => {
            let reason = reason.unwrap_or(&result.subtype);
            format!("Claude Code's turn failed ({reason}).")
        }
    };
    let refused = matches!(status, None | Some(429));
    let class = if live.error.as_deref() == Some(SIGNED_OUT) {
        ErrorClass::Auth
    } else if refused && (live.limit.is_some() || text.starts_with("You've hit your")) {
        ErrorClass::UsageLimit
    } else if let Some("prompt_too_long" | REFILLED) = result.terminal_reason.as_deref() {
        ErrorClass::ContextOverflow
    } else {
        match status {
            Some(429) => ErrorClass::RateLimit,
            Some(500 | 502 | 503 | 504 | 529) => ErrorClass::Overloaded,
            _ => ErrorClass::Internal,
        }
    };
    let resets_at = live.limit.as_ref().and_then(|limit| limit.resets_at);
    Failure {
        message: match class {
            // Signing in again does not help a 403, whose text says why.
            ErrorClass::Auth if status != Some(403) => format!(
                "Claude Code is signed out or its sign-in was refused. Run `{NAME} login claude`."
            ),
            _ => text,
        },
        retryable: matches!(class, ErrorClass::RateLimit | ErrorClass::Overloaded),
        reset_at: match class {
            ErrorClass::UsageLimit => resets_at.map(iso_8601),
            _ => None,
        },
        class,
    }
}
