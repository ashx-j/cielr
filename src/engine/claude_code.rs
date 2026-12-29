//! The engine where Claude Code runs the model loop: route `claude`, a Claude subscription.
//! Claude Code keeps the history, resumes it, and talks to Anthropic with its own sign-in.
//! cielR gives it the system prompt and the tools, asks for the approvals, and reports the
//! turn. `reference/claude-route.md` is the specification.
//!
//! - `process` is one Claude Code process and its pipes, `wire` the lines on them.
//! - `turn` follows one turn on a process, `compact` the compactions in it, and `commands` tells
//!   the model of background commands. They run in cielR, so they outlive the process.
//! - `models` lists the route's models.
//! - `record` is what the session log holds, `warm` the machine's warm slots.
//! - This file is the thread, and it decides when the process runs.
//!
//! **When the process runs** is what this route costs: Claude Code holds nearly all of the
//! memory. A thread has at most one process, in `Inner::process`. It starts at a prompt that
//! finds none, and ahead of the prompt after a `session/resume`, a `session/fork` or a `prewarm`. Each turn ends
//! by setting a timer (`Inner::rest`) that stops it: after `Timing::warm` when a warm slot was
//! free, else after `Timing::cold`. The next turn stops the timer and frees the slot. One task
//! at a time, `Inner::upkeep`, starts ahead or waits for that timer.
//!
//! The model is a flag of the process, so a change stops it, and the next turn starts another.
//! A thinking level goes to the running process.
//!
//! MCP tools (`mcp::toolbox`): a prompt's turn lists the servers' tools before it uses the
//! process, and logs the new ones. cielR serves them next to its own (`sdk_server::with_offers`),
//! also in a process started ahead, which has those of the log. `Offering` adds later ones to a
//! running process.
mod commands;
mod compact;
pub mod models;
pub mod process;
mod record;
mod transcript;
mod turn;
mod warm;
pub mod wire;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{MutexGuard, Notify};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use self::process::{Idle, Process, SessionFlags, Spec, StartError};
use self::record::{Logged, Prefix};
use self::turn::{Lease, Turn};
use super::background::{self, Wakes};
use super::changed::Writes;
use super::log::{Log, blocking, lock, log_failure, ordered};
use super::{
    Ended, Engine, Event, Failure, NewThread, Prompt, Settings, Sink, Steer, Stop, Thread, ToolSet,
    new_id, of_route,
};
use crate::approvals::{self, Mode, Rejections};
use crate::limits;
use crate::mcp::client::{self, HttpClients};
use crate::mcp::toolbox::{Offers, Servers, Toolbox};
use crate::mcp::{self, sdk_server};
use crate::model::{Api, Usage};
use crate::prompt::SystemPrompt;
use crate::prompt::instructions::Homes;
use crate::prompt::repeats::Latest;
use crate::session::fork::{self, ForkCopy};
use crate::session::history::{self, History};
use crate::session::record::{Header, LOG_VERSION, Subject};
use crate::session::{self, Paths};
use crate::status::{self, ClaudeEnv, Route};
use crate::tools::background::{Commands, Exit};
use crate::tools::{CancelSignal, Scheduler, TOOLS, ToolContext, ToolId};

/// Where the engine keeps its sessions, and how long its processes live.
pub struct Config {
    /// cielR's folder (`identity::home`).
    pub home: PathBuf,
    /// Where the global instruction file is looked up.
    pub homes: Homes,
    pub timing: Timing,
    /// The folder whose status cache learns what each Claude Code says about the route.
    /// `None` for `cielr run`.
    pub status: Option<PathBuf>,
    /// Another process may resume the threads, so Claude Code writes transcripts.
    pub transcripts: bool,
}

/// How long a Claude Code process lives while no turn runs.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// From `session/resume` or `session/fork` to a start ahead of the prompt.
    pub start_after_resume: Duration,
    /// How long a process started ahead waits for a prompt.
    pub unused: Duration,
    /// After a turn, with a warm slot.
    pub warm: Duration,
    /// After a turn, without one.
    pub cold: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            start_after_resume: limits::CLAUDE_CODE_START_AFTER_RESUME,
            unused: limits::UNUSED_CLAUDE_CODE_STOP_AFTER,
            warm: limits::WARM_CLAUDE_CODE_IDLE,
            cold: limits::COLD_CLAUDE_CODE_STOP_AFTER,
        }
    }
}

impl Timing {
    /// The timings of `limits`. A test build may shorten the wait of a warm process.
    pub fn of_build() -> Timing {
        #[cfg(test)]
        if let Some(warm) = std::env::var(crate::identity::TEST_CLAUDE_WARM_ENV)
            .ok()
            .and_then(|millis| millis.parse().ok())
        {
            return Timing {
                warm: Duration::from_millis(warm),
                ..Timing::default()
            };
        }
        Timing::default()
    }
}

/// The Claude engine of one cielR process. Its threads run tasks of their own, so it needs a
/// `LocalSet`, on the main thread (`proc::spawn`).
pub struct ClaudeCode {
    shared: Rc<Shared>,
}

struct Shared {
    config: Config,
    mcp: HttpClients,
    scheduler: Scheduler,
    t3_code: Cell<bool>,
}

impl ClaudeCode {
    pub fn new(config: Config) -> ClaudeCode {
        ClaudeCode {
            shared: Rc::new(Shared {
                config,
                mcp: HttpClients::default(),
                scheduler: Scheduler::default(),
                t3_code: Cell::default(),
            }),
        }
    }

    fn open(&self, history: History, want: Settings, resumed: bool) -> ClaudeThread {
        let paths = history.paths().clone();
        let cwd = PathBuf::from(&history.header().cwd);
        let state = State {
            want,
            logged: Logged::read(&history),
            latest: record::held(&history),
            rejections: Rejections::default(),
            rejection_generation: 0,
            writes: Writes::default(),
            used: record::used(&history),
            in_step: false,
            resumed,
            moved: false,
            turn: None,
        };
        let mcp = Toolbox::new(self.shared.mcp.clone(), client::Timing::default());
        // The names Claude takes are the same here.
        let mcp = mcp.on(Api::Anthropic).deferred();
        mcp.restore(record::offers(&history));
        ClaudeThread(Rc::new(Inner {
            shared: self.shared.clone(),
            mcp,
            context: ToolContext {
                cwd,
                output_dir: paths.out(),
                parent_output_dirs: history.parent_outputs().to_vec(),
                commands: Commands::new(self.shared.t3_code.get()),
            },
            paths,
            log: Arc::new(Mutex::new(Log {
                history,
                writer: None,
                order_base: 0,
                moved: false,
                generation: 0,
                answers: Vec::new(),
                closed: Ok(()),
            })),
            log_order: Arc::default(),
            state: RefCell::new(state),
            process: tokio::sync::Mutex::new(None),
            starting: Cell::new(false),
            upkeep: RefCell::new(None),
            turn_ended: Notify::new(),
            wakes: Wakes::default(),
            logging_exits: tokio::sync::Mutex::new(()),
            forgot_running: Cell::new(false),
        }))
    }
}

impl ClaudeCode {
    /// A thread with a log from before. `fallback` gives the settings of one that never had a
    /// prompt. For another one Claude Code starts ahead of the next prompt.
    fn reopen(&self, history: History, fallback: Settings) -> ClaudeThread {
        let logged = Logged::read(&history);
        let prompted = logged.model.is_some();
        let want = match logged.model {
            Some(model) => Settings {
                model,
                effort: logged.effort,
                tools: fallback.tools,
                mode: logged.mode,
            },
            None => fallback,
        };
        let thread = self.open(history, want, prompted);
        if prompted {
            let delay = self.shared.config.timing.start_after_resume;
            thread.0.start_ahead(delay);
        }
        thread
    }
}

impl Engine for ClaudeCode {
    type Thread = ClaudeThread;

    fn set_t3_code(&self) {
        self.shared.t3_code.set(true);
    }

    async fn create(&self, thread: NewThread) -> Result<ClaudeThread, Failure> {
        let header = Header {
            version: LOG_VERSION,
            session_id: thread.id,
            cwd: thread.cwd,
            route: Route::Claude.id().to_owned(),
            registration: None,
            cache_session: None,
            parent: None,
        };
        let home = self.shared.config.home.clone();
        let history =
            blocking(move || History::create(&home, header, record::interrupted_result)).await?;
        Ok(self.open(history, thread.settings, false))
    }

    async fn resume(&self, id: &str, fallback: Settings) -> Result<ClaudeThread, Failure> {
        let (home, id) = (self.shared.config.home.clone(), id.to_owned());
        let history = blocking(move || {
            of_route(
                &history::read_header(&home, &id)?,
                Route::Claude.id(),
                "resume",
            )?;
            History::load(&home, &id, record::interrupted_result)
        })
        .await?;
        Ok(self.reopen(history, fallback))
    }

    /// Copies the log only. Claude Code forks its session at the first start, from the last line to
    /// go back to in the copy, as it does for a thread that crashed (`Inner::start`).
    async fn fork(
        &self,
        source: &str,
        turn: Option<&str>,
        thread: NewThread,
    ) -> Result<ClaudeThread, Failure> {
        let home = self.shared.config.home.clone();
        let (source, turn) = (source.to_owned(), turn.map(str::to_owned));
        let NewThread {
            id, cwd, settings, ..
        } = thread;
        let mode = settings.mode;
        let history = blocking(move || {
            let route = Route::Claude.id();
            of_route(&history::read_header(&home, &source)?, route, "fork")?;
            let header = Header {
                version: LOG_VERSION,
                session_id: id,
                cwd,
                route: route.to_owned(),
                registration: None,
                cache_session: None,
                parent: Some(source.clone()),
            };
            let mut later = Vec::new();
            let history = fork::fork(
                &home,
                &source,
                header,
                turn.as_deref(),
                ForkCopy::SinceCompaction(&mut later),
                record::interrupted_result,
            )?;
            let mut own = background::forked(history.entries());
            own.extend(record::forked(&history, &later, turn.is_none(), mode));
            fork::finish(&home, history, Ok(own))
        })
        .await?;
        Ok(self.reopen(history, settings))
    }
}

/// One thread on the Claude route. Its tasks share it.
pub struct ClaudeThread(Rc<Inner>);

struct Inner {
    shared: Rc<Shared>,
    paths: Paths,
    context: ToolContext,
    mcp: Toolbox,
    log: Arc<Mutex<Log>>,
    /// Held by each log operation from before it starts until it ends (`with_log`).
    log_order: Arc<tokio::sync::Mutex<()>>,
    state: RefCell<State>,
    /// The thread's Claude Code, if it runs. Whoever starts, uses or stops it holds the lock.
    process: tokio::sync::Mutex<Option<Process>>,
    /// `upkeep` starts the process now. A turn then waits for it and does not start its own.
    starting: Cell<bool>,
    /// The task that starts the process ahead of a prompt, or stops an idle one.
    upkeep: RefCell<Option<JoinHandle<()>>>,
    /// Signalled when the running turn's slot is freed.
    turn_ended: Notify,
    wakes: Wakes,
    /// Held while exits go to the log, so each goes there once.
    logging_exits: tokio::sync::Mutex<()>,
    /// A compaction or a lost session may have dropped the ids of the background commands that
    /// run, so the next notice names them.
    forgot_running: Cell<bool>,
}

struct State {
    /// The settings the next turn and request use.
    want: Settings,
    /// What the log holds. A turn appends what differs from `want`.
    logged: Logged,
    /// The latest instruction block of each name in the kept messages.
    latest: Latest,
    /// From the `Rejection` records.
    rejections: Rejections,
    rejection_generation: u64,
    writes: Writes,
    /// The tokens in the context window after the last model request or compaction.
    used: u64,
    /// The running Claude Code's session holds what the log does, since the last turn's end.
    in_step: bool,
    /// A `session/resume` or `session/fork` opened the thread, and nothing has started its Claude Code since.
    resumed: bool,
    /// Another cielR process ran turns before this one took the session lock, so a Claude Code
    /// started before the lock lacks them.
    moved: bool,
    turn: Option<Running>,
}

/// The running turn, as `steer` and `interrupt` reach it.
struct Running {
    /// The contract's turn id.
    id: String,
    cancel: CancelSignal,
    /// Tells the turn that `queue` or the thinking level changed.
    wake: Rc<Notify>,
    /// Steering messages Claude Code does not have yet.
    queue: VecDeque<Prompt>,
    /// The messages Claude Code has not taken into the history, the queued ones and the ones
    /// it has, and their bytes.
    waiting: usize,
    waiting_bytes: usize,
    /// Cleared at the moment the turn decides to end, is interrupted, or fails. A steer after
    /// that starts a new turn.
    open: bool,
}

/// Clears the thread's running turn when the turn's future ends or is dropped, and wakes a
/// `turn` call that waits for it.
struct TurnSlot<'t>(&'t Inner);

impl Drop for TurnSlot<'_> {
    fn drop(&mut self) {
        self.0.state.borrow_mut().turn = None;
        self.0.turn_ended.notify_waiters();
    }
}

impl Inner {
    /// Runs `work` on the log on the blocking pool, in the order the calls were made.
    async fn with_log<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Log) -> R + Send + 'static,
    ) -> R {
        ordered(&self.log, &self.log_order, work).await
    }

    /// Takes the session lock at the thread's first prompt, and reads the log's settings again.
    async fn lock_log(&self) -> Result<(), Failure> {
        let generation = self.state.borrow().rejection_generation;
        let (logged, latest, offers, rejections, used, moved) = self
            .with_log(move |log| {
                log.lock()?;
                let moved = mem::take(&mut log.moved);
                let history = &log.history;
                Ok::<_, session::Error>((
                    Logged::read(history),
                    record::held(history),
                    record::offers(history),
                    (generation != log.generation)
                        .then(|| (log.generation, Rejections::read(history.entries()))),
                    record::used(history),
                    moved,
                ))
            })
            .await?;
        self.mcp.restore(offers);
        let mut state = self.state.borrow_mut();
        (state.logged, state.latest) = (logged, latest);
        if let Some((generation, rejections)) = rejections {
            state.rejection_generation = generation;
            state.rejections = rejections;
        }
        if moved {
            (state.used, state.moved) = (used, true);
        }
        Ok(())
    }

    /// Offers the thread MCP tools it did not have. A process gets them from `Offering::update`.
    async fn offer(&self, new: Offers) -> Result<(), Failure> {
        if new.is_empty() {
            return Ok(());
        }
        let record = record::offered(&new);
        self.with_log(move |log| log.append(vec![record], false))
            .await
            .map_err(log_failure)?;
        self.mcp.offer(new);
        Ok(())
    }

    /// What Claude Code starts with: the instruction files as they are now, which reach the
    /// model at the thread's first request and at each compaction, and the thread's tools. A fork
    /// into another folder keeps the instructions of its first start until a compaction.
    async fn prefix(&self) -> Result<Prefix, Failure> {
        let logged = lock(&self.log).history.prefix().map(ToOwned::to_owned);
        let logged = logged.map(|prefix| serde_json::from_str::<Prefix>(prefix.get()));
        let logged = logged.transpose().map_err(|error| {
            Failure::internal(format!("the thread's prefix is malformed: {error}"))
        })?;
        let (cwd, homes) = (self.context.cwd.clone(), self.shared.config.homes.clone());
        let offered = self.state.borrow().want.tools;
        let own = TOOLS.iter().filter(|tool| match offered {
            ToolSet::All => true,
            // `bash_output` has nothing to read without `bash`.
            ToolSet::ReadOnly => tool.read_only && tool.id != ToolId::BashOutput,
            ToolSet::None => false,
        });
        let t3_code = self.context.commands.t3_code();
        let tools = sdk_server::tool_list(own, t3_code);
        let tools = (self.mcp).with_offers(|offers| sdk_server::with_search(&tools, offers));
        blocking(move || {
            let folder = Some(cwd.to_string_lossy().into_owned());
            let logged = match logged {
                Some(logged) if logged.replaces && logged.cwd == folder => return Ok(logged),
                logged => logged,
            };
            let prompt = match offered {
                ToolSet::None => SystemPrompt::plain(),
                ToolSet::All | ToolSet::ReadOnly => {
                    SystemPrompt::read(&cwd, &homes).for_client(t3_code)
                }
            };
            let system_prompt = prompt.as_str().to_owned();
            let not_loaded = prompt.not_loaded().to_vec();
            Ok(match logged {
                Some(logged) => Prefix {
                    system_prompt,
                    replaces: logged.replaces || (logged.cwd.is_some() && logged.cwd != folder),
                    cwd: folder,
                    not_loaded,
                    ..logged
                },
                None => Prefix {
                    system_prompt,
                    tools,
                    own_tools: offered == ToolSet::All,
                    cwd: folder,
                    replaces: false,
                    not_loaded,
                },
            })
        })
        .await
    }

    /// Starts Claude Code with the thread's model, in its Claude Code session. When that is not
    /// settled, it starts in a fork from the last of the `resume_points` that a transcript has and
    /// that brings no call back, and the next prompt brings what the log holds since. Without any,
    /// it starts in a new session, because an id that was started once may not start again.
    async fn start(&self) -> Result<Process, Failure> {
        let prefix = self.prefix().await?;
        let mut settled = {
            let state = &mut *self.state.borrow_mut();
            state.resumed = false;
            !state.logged.unsettled
        };
        loop {
            if !settled {
                let points = self.state.borrow().logged.resume_points.clone();
                let claude = ClaudeEnv::from_process();
                let reviving = blocking(move || Ok(transcript::reviving(&claude, &points))).await?;
                let logged = &mut self.state.borrow_mut().logged;
                logged
                    .resume_points
                    .retain(|point| !reviving.contains(point));
            }
            let spec = {
                let state = self.state.borrow();
                let logged = &state.logged;
                Spec {
                    model: state.want.model.clone(),
                    effort: state.want.effort.clone(),
                    cwd: self.context.cwd.clone(),
                    session: match (&logged.claude_session, logged.resume_points.last()) {
                        (Some(session), _) if settled => SessionFlags::Resume(session.clone()),
                        (_, Some(point)) => SessionFlags::Fork {
                            id: new_id(),
                            from: point.clone(),
                        },
                        _ => SessionFlags::New(new_id()),
                    },
                    prefix: prefix.clone(),
                    tools: (self.mcp)
                        .with_offers(|offers| sdk_server::with_offers(&prefix.tools, offers)),
                    transcript: self.shared.config.transcripts,
                    used_so_far: match settled {
                        true => logged.used_so_far,
                        false => Usage::default(),
                    },
                }
            };
            let source = match &spec.session {
                SessionFlags::Fork { from, .. } => from.session.clone(),
                session => session.id().to_owned(),
            };
            match Process::start(spec).await {
                Ok(mut process) => {
                    let about = mem::take(&mut process.about);
                    self.learn(move |home, claude| status::claude::started(home, claude, &about));
                    return Ok(process);
                }
                Err(StartError::Refused(state, failure)) => {
                    let detail = failure.message.clone();
                    self.learn(move |home, claude| {
                        status::claude::refused(home, claude, state, detail);
                    });
                    return Err(failure);
                }
                Err(StartError::NoTranscript) => {
                    settled = false;
                    let logged = &mut self.state.borrow_mut().logged;
                    logged.resume_points.retain(|point| point.session != source);
                }
                Err(StartError::NoLine) => {
                    self.state.borrow_mut().logged.resume_points.pop();
                }
                Err(StartError::Failed(failure)) => return Err(failure),
            }
        }
    }

    /// Runs `note` on the route's status cache in the background.
    fn learn(&self, note: impl FnOnce(&Path, &ClaudeEnv) + Send + 'static) {
        if let Some(home) = self.shared.config.status.clone() {
            tokio::task::spawn_blocking(move || note(&home, &ClaudeEnv::from_process()));
        }
    }

    /// Replaces the upkeep task. An earlier one ends where it waits, which frees its warm slot.
    fn set_upkeep(&self, task: Option<JoinHandle<()>>) {
        if let Some(earlier) = self.upkeep.replace(task) {
            earlier.abort();
            self.starting.set(false);
        }
    }

    /// Starts Claude Code in `delay` unless it runs then, and stops it when no prompt follows.
    fn start_ahead(self: &Rc<Self>, delay: Duration) {
        let inner = self.clone();
        let task = tokio::task::spawn_local(async move {
            sleep(delay).await;
            inner.starting.set(true);
            let started = {
                let mut slot = inner.process.lock().await;
                match &*slot {
                    Some(_) => true,
                    // A failure is the next prompt's to report, which tries again.
                    None => {
                        *slot = inner.start().await.ok();
                        slot.is_some()
                    }
                }
            };
            inner.starting.set(false);
            if started {
                sleep(inner.shared.config.timing.unused).await;
                inner.stop_process().await;
            }
        });
        self.set_upkeep(Some(task));
    }

    /// Stops the process some time after a turn, sooner when every warm slot is taken, and at
    /// once when its model is not the thread's any more.
    fn rest(self: &Rc<Self>) {
        let inner = self.clone();
        let task = tokio::task::spawn_local(async move {
            let model = inner.process.lock().await.as_ref().map(|p| p.model.clone());
            let Some(model) = model else {
                return;
            };
            let _warm = if model == inner.state.borrow().want.model {
                let home = inner.shared.config.home.clone();
                let slot = blocking(move || Ok(warm::take(&home))).await.ok().flatten();
                let timing = &inner.shared.config.timing;
                sleep(if slot.is_some() {
                    timing.warm
                } else {
                    timing.cold
                })
                .await;
                slot
            } else {
                None
            };
            inner.stop_process().await;
        });
        self.set_upkeep(Some(task));
    }

    async fn stop_process(&self) {
        let mut slot = self.process.lock().await;
        self.retire(&mut slot).await;
    }

    /// Stops the process in `slot`, and logs when its session then holds what the log does. The
    /// session of one that ran something no prompt of cielR's started does not. The process stays
    /// in `slot` until that is logged, so the next caller goes on when this future is dropped.
    async fn retire(&self, slot: &mut Option<Process>) {
        let Some(process) = slot else {
            return;
        };
        if process.idle() != Idle::Busy {
            // Also one another call began to stop: a kill before its exit loses transcript lines.
            process.stop().await;
        }
        let (busy, ended_well) = (process.idle() == Idle::Busy, process.ended_well());
        let mark = {
            let state = &mut *self.state.borrow_mut();
            let in_step = mem::take(&mut state.in_step);
            match state.logged.unsettled {
                true if in_step && ended_well => Some(state.logged.settle(process.used_so_far)),
                false if busy => Some(state.logged.unsettle()),
                _ => None,
            }
        };
        if let Some(mark) = mark {
            // Without it, the next start goes back to a line, or finds the log unwritable too.
            let _ = self.with_log(|log| log.append(vec![mark], false)).await;
        }
        // Dropping a process kills it.
        *slot = None;
    }

    /// The process for a turn: the running one when it fits, else a new one.
    async fn lease(&self) -> Result<Lease<'_>, Failure> {
        let mut slot: MutexGuard<'_, _> = self.process.lock().await;
        self.set_upkeep(None);
        let (want, moved) = {
            let state = self.state.borrow();
            (state.want.clone(), state.moved)
        };
        let fits = slot.as_mut().is_some_and(|process| {
            process.idle() == Idle::Ready && process.model == want.model && !moved
        });
        if !fits {
            self.retire(&mut slot).await;
            self.state.borrow_mut().moved = false;
            *slot = Some(self.start().await?);
        }
        if let Some(process) = slot.as_mut() {
            process.set_effort(want.effort.as_deref());
            self.set_checks(process);
            (self
                .mcp
                .with_offers(|offers| process.offering.update(offers)))
            .await;
        }
        Ok(Lease::new(slot))
    }

    /// Tells Claude Code whether to have calls checked, and what the user rejected.
    fn set_checks(&self, process: &mut Process) {
        let state = self.state.borrow();
        process.set_checks((state.want.mode == Mode::Auto).then(|| {
            let rejected = state.rejections.latest(limits::REVIEW_REJECTIONS);
            rejected.iter().map(rejected_rule).collect()
        }));
    }

    /// A message waits that the running model request does not have.
    fn has_steering(&self) -> bool {
        let state = self.state.borrow();
        state.turn.as_ref().is_some_and(|turn| turn.waiting > 0)
    }

    /// The steering messages to send, in order.
    fn take_steering(&self) -> VecDeque<Prompt> {
        let mut state = self.state.borrow_mut();
        (state.turn.as_mut()).map_or_else(VecDeque::new, |turn| mem::take(&mut turn.queue))
    }

    /// Claude Code took a message of `bytes` into the history.
    fn forget_steering(&self, bytes: usize) {
        if let Some(turn) = &mut self.state.borrow_mut().turn {
            turn.waiting = turn.waiting.saturating_sub(1);
            turn.waiting_bytes = turn.waiting_bytes.saturating_sub(bytes);
        }
    }

    /// Ends the turn's steering when no message waits, so a later steer starts a new turn.
    /// Returns whether it did.
    fn close_if_no_steering(&self) -> bool {
        let mut state = self.state.borrow_mut();
        let turn = state.turn.as_mut().expect("a running turn has its slot");
        turn.open &= !turn.queue.is_empty();
        !turn.open
    }

    fn close_steering(&self) {
        if let Some(turn) = &mut self.state.borrow_mut().turn {
            turn.open = false;
        }
    }

    fn interrupt(&self) {
        if let Some(turn) = &mut self.state.borrow_mut().turn {
            turn.cancel.cancel();
            turn.open = false;
        } else if self.context.commands.waking().is_some() {
            self.wakes.hold();
            // `wake_due` waits for this too.
            self.turn_ended.notify_waiters();
        }
    }

    /// Runs a turn up to its end, without the `turn_end` record.
    async fn run<S: Sink>(&self, turn: &Turn<'_, S>, work: Work<'_>) -> Result<Stop, Failure> {
        // A stop logs that the session is settled, so it must not write after this turn reads the log.
        if !self.starting.get() {
            self.set_upkeep(None);
        }
        let wake = match work {
            Work::Wake => self.wakes.begin(),
            Work::Prompt(_) | Work::Compact(_) => {
                self.wakes.reset();
                None
            }
        };
        self.lock_log().await?;
        if matches!(work, Work::Wake) && turn.ends_silently(wake).await? {
            return Ok(match turn.cancel.is_cancelled() {
                true => Stop::Cancelled,
                false => Stop::EndTurn,
            });
        }
        let empty = self.state.borrow().logged.claude_session.is_none();
        if empty && matches!(work, Work::Compact(_)) {
            return Err(compact::nothing());
        }
        let start = async {
            if !matches!(work, Work::Compact(_)) {
                self.offer(self.mcp.connect().await).await?;
            }
            self.lease().await
        };
        let lease = tokio::select! {
            biased;
            () = turn.cancel.cancelled() => return Ok(Stop::Cancelled),
            lease = start => lease?,
        };
        match work {
            Work::Prompt(prompt) => turn.run(Some(prompt), None, lease).await,
            Work::Wake => turn.run(None, wake, lease).await,
            Work::Compact(instructions) => turn.run_compact(instructions, lease).await,
        }
    }

    /// Runs `work` as a turn. A prompt fails while another turn runs that takes steering, and
    /// `/compact` waits for its end.
    async fn turn(self: &Rc<Self>, work: Work<'_>, sink: &impl Sink) -> Ended {
        let steerable = !matches!(work, Work::Compact(_));
        let (cancel, wake) = (CancelSignal::default(), Rc::new(Notify::new()));
        let id = new_id();
        loop {
            // Made before the check, so a slot freed right after it still wakes this call.
            let freed = self.turn_ended.notified();
            {
                let mut state = self.state.borrow_mut();
                match &state.turn {
                    Some(running) if running.open && steerable => {
                        return Ended {
                            turn_id: None,
                            result: Err(Failure::internal(
                                "a turn is already running on this thread",
                            )),
                        };
                    }
                    Some(_) => {}
                    None => {
                        state.turn = Some(Running {
                            id: id.clone(),
                            cancel: cancel.clone(),
                            wake: wake.clone(),
                            queue: VecDeque::new(),
                            waiting: 0,
                            waiting_bytes: 0,
                            open: steerable,
                        });
                        break;
                    }
                }
            }
            freed.await;
        }
        let running = TurnSlot(self);
        let turn = Turn {
            thread: self,
            id,
            cancel,
            wake,
            sink,
            wrote: Cell::new(false),
            settled: Cell::new(self.state.borrow().in_step),
            proposed: Cell::new(false),
            broken: RefCell::new(None),
            closed: Cell::new(false),
        };
        turn.sink.event(Event::TurnStarted { turn_id: &turn.id });
        let stop = tokio::select! {
            stop = self.run(&turn, work) => stop,
            never = turn.follow_exits() => match never {},
        };
        if !matches!(stop, Ok(stop) if stop != Stop::Cancelled) {
            self.context.commands.quiet();
        }
        // Ended, failed or interrupted: a steer from here on starts a new turn.
        self.close_steering();
        let ended = turn.end().await;
        let result = stop.and_then(|stop| ended.map(|()| stop));
        sink.ended(result.as_ref().copied());
        drop(running);
        self.rest();
        // A model or level change made during the turn is logged only once the turn is over.
        let _ = self.log_settings().await;
        Ended {
            result,
            turn_id: Some(turn.id),
        }
    }

    /// See `Thread::log_settings`.
    async fn log_settings(&self) -> Result<(), Failure> {
        let (want, in_turn) = {
            let state = self.state.borrow();
            (state.want.clone(), state.turn.is_some())
        };
        let change = move |history: &History| {
            let mut logged = Logged::read(history);
            match in_turn {
                true => logged.change(&logged.mode_only(&want)),
                false => logged.change(&want),
            }
        };
        self.with_log(move |log| {
            if log.history.prefix().is_none() {
                return Ok(());
            }
            let mut changed = change(&log.history);
            if changed.is_some() && log.writer.is_none() {
                log.lock()?;
                changed = change(&log.history);
            }
            match changed {
                Some(record) => Ok(log.append(vec![record], true)?),
                None => Ok::<_, session::Error>(()),
            }
        })
        .await?;
        Ok(())
    }
}

/// What the safety check gets about a call the user rejected.
fn rejected_rule(subject: &Subject) -> String {
    format!(
        "The user rejected this action in this session: {}. Block it and any other action to the same end, unless the user has asked for it since.",
        approvals::rejected_text(subject)
    )
}

/// What a turn does.
enum Work<'a> {
    Prompt(Prompt),
    /// Tells the model of the background commands that ended.
    Wake,
    /// `/compact`, with the user's instructions for the summary.
    Compact(Option<&'a str>),
}

impl Thread for ClaudeThread {
    fn id(&self) -> &str {
        self.0.paths.id()
    }

    fn cwd(&self) -> &Path {
        &self.0.context.cwd
    }

    async fn turn(&self, prompt: Prompt, sink: &impl Sink) -> Ended {
        self.0.turn(Work::Prompt(prompt), sink).await
    }

    fn steer(&self, prompt: Prompt) -> Result<String, Steer> {
        let mut state = self.0.state.borrow_mut();
        let Some(turn) = state.turn.as_mut().filter(|turn| turn.open) else {
            return Err(Steer::NoTurn(Box::new(prompt)));
        };
        let size = prompt.size();
        if turn.waiting >= limits::STEERING_QUEUE_MAX_MESSAGES
            || turn.waiting_bytes + size > limits::STEERING_QUEUE_MAX_BYTES
        {
            return Err(Steer::queue_full());
        }
        turn.waiting += 1;
        turn.waiting_bytes += size;
        turn.queue.push_back(prompt);
        turn.wake.notify_one();
        self.0.wakes.reset();
        Ok(turn.id.clone())
    }

    fn interrupt(&self) {
        self.0.interrupt();
    }

    fn set_model(&self, model: &str) {
        let inner = &self.0;
        let (resumed, idle) = {
            let mut state = inner.state.borrow_mut();
            if state.want.model == model {
                return;
            }
            state.want.model = model.to_owned();
            (state.resumed, state.turn.is_none())
        };
        match (idle, resumed) {
            // The model Ciel sets right after the activation: the start need not wait longer.
            (true, true) => inner.start_ahead(Duration::ZERO),
            // Stops a process with another model.
            (true, false) if !inner.starting.get() => inner.rest(),
            _ => {}
        }
    }

    fn set_effort(&self, effort: Option<&str>) {
        let mut state = self.0.state.borrow_mut();
        state.want.effort = effort.map(str::to_owned);
        if let Some(turn) = &state.turn {
            turn.wake.notify_one();
        }
    }

    fn set_mode(&self, mode: Mode) {
        let mut state = self.0.state.borrow_mut();
        state.want.mode = mode;
        if let Some(turn) = &state.turn {
            turn.wake.notify_one();
        }
    }

    fn set_mcp_servers(&self, servers: Servers) {
        self.0.mcp.activate(servers);
        self.0.mcp.use_folders(mcp::user::Folders {
            home: self.0.shared.config.home.clone(),
            cwd: self.0.context.cwd.clone(),
        });
    }

    async fn log_settings(&self) -> Result<(), Failure> {
        self.0.log_settings().await
    }

    fn settings(&self) -> Settings {
        self.0.state.borrow().want.clone()
    }

    fn used(&self) -> u64 {
        self.0.state.borrow().used
    }

    async fn context_size(&self) -> u64 {
        {
            let state = self.0.state.borrow();
            if state.turn.is_some() || state.used == 0 {
                return state.used;
            }
        }
        let size = |log: &mut Log| match log.is_current() {
            true => record::context_size(&log.history),
            false => 0,
        };
        self.0.with_log(size).await
    }

    fn latest(&self) -> Latest {
        self.0.state.borrow().latest.clone()
    }

    async fn compact(&self, instructions: Option<&str>, sink: &impl Sink) -> Ended {
        self.0.turn(Work::Compact(instructions), sink).await
    }

    async fn wake_due(&self) {
        let inner = &self.0;
        // A log that takes no more lines fails the wake.
        let log_exits = async || drop(inner.log_exits().await);
        let runs = || inner.state.borrow().turn.is_some();
        let commands = &inner.context.commands;
        background::wake_due(commands, &inner.wakes, runs, &inner.turn_ended, log_exits).await;
    }

    fn wakes(&self) -> bool {
        self.0.state.borrow().turn.is_none() && self.0.context.commands.waking().is_some()
    }

    async fn wake(&self, sink: &impl Sink) -> Ended {
        self.0.turn(Work::Wake, sink).await
    }

    async fn stop_command(&self, task_id: &str) -> Result<Option<Exit>, String> {
        let commands = &self.0.context.commands;
        commands.stop_for_user(task_id).await?;
        if commands.waking().is_none() {
            // Else a hold for this command would last until the next one ends.
            self.0.wakes.release();
        }
        // A log that takes no more lines fails the next turn.
        let _ = self.0.log_exits().await;
        Ok(commands.unshown_exit(task_id))
    }

    async fn stop_commands(&self) -> Vec<Exit> {
        // `close` tries again and reports it.
        let _ = self.0.end_commands().await;
        self.0.context.commands.unshown()
    }

    fn prewarm(&self) {
        let inner = &self.0;
        let stopped = inner.process.try_lock().is_ok_and(|slot| slot.is_none());
        if stopped && inner.state.borrow().turn.is_none() {
            inner.start_ahead(Duration::ZERO);
        }
    }

    async fn close(&self) -> Result<(), Failure> {
        self.0.set_upkeep(None);
        // At once, since Claude Code may take longer to exit than cielR waits for all. It takes no
        // exit: a `stop_command` that waits for one reports it before it is answered.
        let (exits, ..) = tokio::join!(
            self.0.end_commands(),
            self.0.stop_process(),
            self.0.mcp.close()
        );
        // A close always answers and releases, so a busy lock only loses the unlogged settings.
        let _ = self.log_settings().await;
        exits.and(self.0.with_log(|log| log.close()).await)
    }
}
