//! The engine where cielR runs the model loop itself: route `chatgpt` over the Responses client,
//! and in phase 5 route `openai` on the same code. "The loop" and "Request and stream rules for
//! every Responses route" in `reference/native-routes.md` are its specification.
//!
//! How a thread's history becomes a request:
//!
//! - The log's `prefix` record holds the system prompt, the tool list, and the thread's first
//!   model, thinking level and cache key (`PrefixBody`). Each turn encodes the front of its
//!   requests from it with the current model, so a resume sends the same bytes, also after an
//!   instruction file changed on disk.
//! - Every later record that is a request item holds the item's JSON, the bytes the request
//!   sends: the provider's items as it sent them, and cielR's own messages and tool results as
//!   cielR wrote them. A request borrows these bodies from the history (`Lent`) and puts them
//!   back afterwards, so the history is never copied. An item with images holds the names of
//!   its image files, and becomes an `InputItem` that reads each file as the request is written.
//! - A request's new input (the prompt, steering messages, the environment item) goes into the
//!   log only once the model answered it: when its response finished, or failed or was
//!   interrupted after output began. A prompt the model never answered leaves no trace, so it
//!   is not kept.
//!
//! Write order for tools ("Session log" in `PLAN.md`): a response's items, its tool calls among
//! them, are appended before any tool runs, and synced when a call is not read-only. Results
//! are appended in the model's order: a call that is not read-only appends its own and every
//! earlier one as soon as it ends, so a kill right after it ran loses no finished change. The
//! rest are appended when the round's tools have all ended, before the next request. The log
//! is synced again at each turn's end. Each turn starts by giving any call the history holds
//! without a result the result "interrupted", as loading does: a turn dropped midway, or one
//! that failed to write its results, leaves such calls behind.
//!
//! Compaction ("Compaction" in `reference/native-routes.md`, `compaction` for its decisions): a
//! turn compacts before its first request, and before each later one, when the context passes
//! the model's window less the reserve or the ceiling, and once when the provider reports an
//! overflow, which it then retries. `/compact` runs a turn that only compacts. The summary
//! request goes out first, and only a written `compaction` record replaces the history, so a
//! failure leaves the old one.
//!
//! Every log operation runs on the blocking pool (`NativeThread::with_log`), with the history
//! and its writer behind a mutex, so a turn that is dropped midway never loses them. They run
//! one at a time in the order they were asked for, also when their caller was dropped, so a
//! dropped turn's last write ends before the next turn reads the history.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::sync::Notify;

use super::compaction::{self, Plan};
use super::{
    CompactionState, Ended, Engine, Event, Failure, NewThread, Part, Permission, Prompt, Settings,
    Sink, Steer, Stop, Thread, ToolCall, ToolSet, new_id, restore,
};
use crate::acp::ErrorClass;
use crate::approvals::{
    self, Mode, Owner, ReviewInput, ReviewModel, UserMessage, Verdict, needs_review,
};
use crate::limits::{
    COMPACTION_SUMMARY_RESULT_MAX_CHARS, COMPACTION_TAIL_RESULT_MAX_BYTES, REVIEW_EARLIER_ACTIONS,
    REVIEW_USER_MESSAGES, STEERING_QUEUE_MAX_BYTES, STEERING_QUEUE_MAX_MESSAGES,
};
use crate::model::responses::{
    self, Client, Content, Finished, Function, InputItem, ItemView, Namespace, Request, Status,
    StreamEvent, Timing,
};
use crate::model::{Credentials, Usage};
use crate::prompt::environment::environment;
use crate::prompt::instructions::Homes;
use crate::prompt::repeats::{Dropped, Latest};
use crate::prompt::{self, SystemPrompt};
use crate::session::fork::{self, ForkCopy};
use crate::session::history::{self, History, LogWriter};
use crate::session::record::{self, Entry, Header, Held, LOG_VERSION, Record, ToolResult, TurnEnd};
use crate::session::{self, Paths, prune};
use crate::tools::user;
use crate::tools::{self, CancelSignal, Scheduler, TOOLS, Tool, ToolContext, ToolId, ToolOutput};

/// The namespace of cielR's own tools. Ciel's tools get `ciel` in phase 2.
const NAMESPACE: &str = "cielr";
const NAMESPACE_DESCRIPTION: &str = "cielR's own tools.";

/// The image types a stored item may name. A request needs the type as a `&'static str`.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The result of a call whose permission request the user cancelled.
const CANCELLED: &str = "Cancelled by the user.";

/// The result of a call that came after `propose_plan` in the same answer.
const AFTER_PLAN: &str = "The plan was proposed, so this call did not run.";

/// Where the engine keeps its sessions and which provider it talks to.
pub struct Config {
    /// cielR's folder (`identity::home`). Sessions live in its `sessions/`.
    pub home: PathBuf,
    /// Where the global instruction file is looked up.
    pub homes: Homes,
    /// The route id written into each new thread's header, such as `chatgpt`.
    pub route: String,
    /// The Responses endpoint: `responses::URL` outside tests.
    pub url: String,
    pub timing: Timing,
    /// How long a review in mode `auto` may take: `limits::REVIEW_TIMEOUT` outside tests.
    pub review_limit: Duration,
}

/// The native engine of one process. Its threads share its HTTP client and its tool scheduler.
pub struct Native<C> {
    shared: Rc<Shared<C>>,
}

/// Gives the credentials of one sign-in registration. See `Native::new`.
type CredentialsFor<C> = Box<dyn Fn(Option<&str>) -> C>;

struct Shared<C> {
    config: Config,
    http: reqwest::Client,
    credentials: CredentialsFor<C>,
    scheduler: Scheduler,
}

impl<C: Credentials> Native<C> {
    /// `http` is the process's one client (`responses::http_client`). `credentials` gives the
    /// token source of one sign-in registration, `None` on a route without registrations. Each
    /// thread asks for its own registration's, so it keeps the account it was made under after
    /// another one becomes current.
    pub fn new(
        config: Config,
        http: reqwest::Client,
        credentials: impl Fn(Option<&str>) -> C + 'static,
    ) -> Native<C> {
        Native {
            shared: Rc::new(Shared {
                config,
                http,
                credentials: Box::new(credentials),
                scheduler: Scheduler::default(),
            }),
        }
    }

    fn open(&self, history: History, want: Settings) -> NativeThread<C> {
        let header = history.header();
        let credentials = (self.shared.credentials)(header.registration.as_deref());
        let config = &self.shared.config;
        let client = Client::new(
            self.shared.http.clone(),
            config.url.clone(),
            credentials,
            config.timing,
        );
        let paths = history.paths().clone();
        let cwd = PathBuf::from(&header.cwd);
        let logged = Logged::read(&history);
        let latest = held_blocks(&history);
        let (used, used_seq) = last_used(&history);
        NativeThread {
            shared: self.shared.clone(),
            client,
            context: ToolContext {
                cwd,
                output_dir: paths.out(),
            },
            paths,
            log: Arc::new(Mutex::new(Log {
                history,
                writer: None,
            })),
            log_order: Arc::default(),
            state: RefCell::new(State {
                want,
                logged,
                latest,
                used,
                used_seq,
                turn: None,
            }),
            turn_ended: Notify::new(),
            warming: RefCell::new(None),
        }
    }
}

impl<C: Credentials> Engine for Native<C> {
    type Thread = NativeThread<C>;

    async fn create(&self, thread: NewThread) -> Result<NativeThread<C>, Failure> {
        let header = Header {
            version: LOG_VERSION,
            session_id: thread.id,
            cwd: thread.cwd,
            route: self.shared.config.route.clone(),
            registration: thread.registration,
            parent: None,
        };
        let home = self.shared.config.home.clone();
        let history = blocking(move || History::create(&home, header, interrupted_result)).await?;
        Ok(self.open(history, thread.settings))
    }

    async fn resume(&self, id: &str, fallback: Settings) -> Result<NativeThread<C>, Failure> {
        let (home, id) = (self.shared.config.home.clone(), id.to_owned());
        let history = blocking(move || History::load(&home, &id, interrupted_result)).await?;
        let logged = Logged::read(&history);
        let want = match logged.model.clone() {
            Some(model) => Settings {
                model,
                effort: logged.effort.clone(),
                tools: fallback.tools,
                mode: logged.mode,
            },
            None => fallback,
        };
        Ok(self.open(history, want))
    }

    async fn fork(
        &self,
        source: &str,
        turn: Option<&str>,
        thread: NewThread,
    ) -> Result<NativeThread<C>, Failure> {
        let config = &self.shared.config;
        let (home, homes) = (config.home.clone(), config.homes.clone());
        let (route, source, turn) = (
            config.route.clone(),
            source.to_owned(),
            turn.map(str::to_owned),
        );
        let NewThread {
            id,
            cwd,
            registration,
            settings,
        } = thread;
        let mode = settings.mode;
        let history = blocking(move || {
            let from = history::read_header(&home, &source)?;
            if from.route != route {
                return Err(session::Error::Missing(format!(
                    "session {source} is a thread of route {}, which a {route} process cannot fork",
                    from.route
                )));
            }
            let header = Header {
                version: LOG_VERSION,
                session_id: id.clone(),
                cwd,
                route,
                // The copied reasoning items belong to the source's account.
                registration: from.registration.or(registration),
                parent: Some(source.clone()),
            };
            let mut history = fork::fork(
                &home,
                &source,
                header,
                turn.as_deref(),
                ForkCopy::History,
                interrupted_result,
            )?;
            let written = fork_records(&history, &from.cwd, mode, &homes).and_then(|records| {
                if records.is_empty() {
                    return Ok(());
                }
                let mut writer = history.lock()?;
                for record in records {
                    writer.append(&mut history, record)?;
                }
                Ok(writer.sync()?)
            });
            match written {
                Ok(()) => Ok(history),
                Err(error) => {
                    let log = history.paths().log();
                    drop(history);
                    let _ = prune::delete(&home, &id);
                    Err(match error {
                        session::Error::Io(error) => session::Error::Missing(format!(
                            "cannot write the fork's log {}: {error}",
                            log.display()
                        )),
                        other => other,
                    })
                }
            }
        })
        .await?;
        let logged = Logged::read(&history);
        let want = match logged.model {
            Some(model) => Settings {
                model,
                effort: logged.effort,
                tools: settings.tools,
                mode,
            },
            None => settings,
        };
        Ok(self.open(history, want))
    }
}

/// One thread on a native route.
pub struct NativeThread<C> {
    shared: Rc<Shared<C>>,
    /// Bound to the thread's own registration.
    client: Client<C>,
    paths: Paths,
    context: ToolContext,
    log: Arc<Mutex<Log>>,
    /// Held by each log operation from before it starts until it ends (`with_log`).
    log_order: Arc<tokio::sync::Mutex<()>>,
    state: RefCell<State>,
    /// Signalled when the running turn's slot is freed.
    turn_ended: Notify,
    /// The connection `prewarm` opens. The next request waits for it, so it reuses it.
    warming: RefCell<Option<tokio::task::JoinHandle<()>>>,
}

/// The history and, from the first prompt on, the writer that holds the session lock.
struct Log {
    history: History,
    writer: Option<LogWriter>,
}

impl Log {
    fn writer(&mut self) -> io::Result<&mut LogWriter> {
        self.writer.as_mut().ok_or_else(not_locked)
    }

    /// Appends `records` in order, then syncs when `sync` is set.
    fn append(&mut self, records: Vec<Record>, sync: bool) -> io::Result<()> {
        let writer = self.writer.as_mut().ok_or_else(not_locked)?;
        for record in records {
            writer.append(&mut self.history, record)?;
        }
        if sync {
            writer.sync()?;
        }
        Ok(())
    }
}

struct State {
    /// The settings the next turn and request use.
    want: Settings,
    /// The settings the log says the thread uses. A turn appends what differs from `want`.
    logged: Logged,
    /// The latest instruction block of each name in the kept messages, from `Held` records.
    latest: Latest,
    /// The tokens in the context window after the last model request.
    used: u64,
    /// The sequence number of the last record `used` counts. Compaction estimates the records
    /// after it.
    used_seq: u64,
    turn: Option<Running>,
}

/// The running turn, as `steer` and `interrupt` reach it.
struct Running {
    /// The contract's turn id.
    id: String,
    cancel: CancelSignal,
    queue: VecDeque<Prompt>,
    queued_bytes: usize,
    /// Cleared at the moment the turn decides to end, is interrupted, or fails. A steer after
    /// that starts a new turn.
    open: bool,
}

/// The model settings a thread's log holds, read from its `prefix` and `config` records.
#[derive(Clone, Debug, Default)]
struct Logged {
    /// `None` before the first prompt wrote the prefix.
    model: Option<String>,
    effort: Option<String>,
    /// `Ask` until a `config` record says otherwise.
    mode: Mode,
}

impl Logged {
    /// The `config` record of a model or mode `want` changed, and marks it logged.
    fn config_record(&mut self, want: &Settings) -> Option<Record> {
        let model = (self.model.as_deref() != Some(&want.model)).then(|| want.model.clone());
        let mode = (self.mode != want.mode).then_some(want.mode);
        if model.is_none() && mode.is_none() {
            return None;
        }
        self.model = Some(want.model.clone());
        self.mode = want.mode;
        let body = raw(&ConfigBody {
            model,
            reasoning: None,
            mode,
        });
        Some(Record::Config(body))
    }

    /// The `configuration_update` item of a thinking level `want` changed, and marks it
    /// logged.
    fn effort_record(&mut self, want: &Settings) -> Option<Record> {
        let effort =
            (want.effort.as_ref()).filter(|effort| self.effort.as_ref() != Some(effort))?;
        self.effort = Some(effort.clone());
        Some(Record::Config(responses::configuration_update(effort)))
    }

    fn read(history: &History) -> Logged {
        let mut logged = Logged::default();
        for entry in history.entries() {
            match &entry.record {
                Record::Prefix(body) => {
                    if let Ok(prefix) = serde_json::from_str::<PrefixBody>(body.get()) {
                        logged.model = Some(prefix.model.into_owned());
                        logged.effort = prefix.effort.map(Cow::into_owned);
                    }
                }
                Record::Config(body) => {
                    if let Ok(config) = serde_json::from_str::<ConfigBody>(body.get()) {
                        if let Some(model) = config.model {
                            logged.model = Some(model);
                        }
                        if let Some(reasoning) = config.reasoning {
                            logged.effort = Some(reasoning.effort);
                        }
                        if let Some(mode) = config.mode {
                            logged.mode = mode;
                        }
                    }
                }
                _ => {}
            }
        }
        logged
    }
}

/// The `used` of the last `turn_end` record that has one, and that record's sequence number,
/// or 0 and 0.
fn last_used(history: &History) -> (u64, u64) {
    (history.entries().iter().rev())
        .find_map(|entry| match &entry.record {
            Record::TurnEnd(end) => end.used.map(|used| (used, entry.seq)),
            _ => None,
        })
        .unwrap_or((0, 0))
}

/// What a fork appends to the history it copied: its own mode where the source's differs, and,
/// in a cwd other than the source's, a prefix with the system prompt read there and the
/// environment item. The rebuilt prefix starts from the source's current model and thinking
/// level and the fork's own cache key, since the parent's cached front no longer matches.
fn fork_records(
    history: &History,
    source_cwd: &str,
    mode: Mode,
    homes: &Homes,
) -> Result<Vec<Record>, session::Error> {
    let logged = Logged::read(history);
    let mut records = Vec::new();
    let header = history.header();
    if header.cwd != source_cwd
        && let Some(prefix) = history.prefix()
    {
        let mut body: PrefixBody = serde_json::from_str(prefix.get()).map_err(|error| {
            session::Error::Missing(format!("the source's prefix is malformed: {error}"))
        })?;
        let cwd = Path::new(&header.cwd);
        let prompt = SystemPrompt::read(cwd, homes);
        body.system_prompt = Cow::Borrowed(prompt.as_str());
        body.prompt_cache_key = Some(Cow::Borrowed(&header.session_id));
        if let Some(model) = &logged.model {
            body.model = Cow::Borrowed(model);
        }
        body.effort = logged.effort.as_deref().map(Cow::Borrowed);
        records.push(Record::Prefix(raw(&body)));
        let text = environment(cwd, tools::shell(), SystemTime::now());
        records.push(Record::User(message_body(
            "developer",
            &[PartBody::text(&text)],
        )));
    }
    if logged.mode != mode {
        records.push(Record::Config(raw(&ConfigBody {
            model: None,
            reasoning: None,
            mode: Some(mode),
        })));
    }
    Ok(records)
}

/// The latest block of each name the `Held` records of `history` name.
fn held_blocks(history: &History) -> Latest {
    let mut latest = Latest::new();
    for entry in history.entries() {
        if let Record::Held(held) = &entry.record {
            for block in &held.blocks {
                latest.insert(block.name.clone(), block.hash.clone());
            }
        }
    }
    latest
}

impl<C: Credentials> NativeThread<C> {
    /// Runs `work` on the log on the blocking pool. The log stays in its mutex, so a caller
    /// that is dropped while it waits loses nothing. Operations run in the order they were
    /// asked for: `work` keeps its place in `log_order` until it ends, also when its caller was
    /// dropped, so a later turn never reads the history while a dropped turn still writes it.
    async fn with_log<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Log) -> R + Send + 'static,
    ) -> R {
        let order = self.log_order.clone().lock_owned().await;
        let log = self.log.clone();
        let work = move || {
            let _order = order;
            work(&mut lock(&log))
        };
        match tokio::task::spawn_blocking(work).await {
            Ok(result) => result,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    /// Takes the session lock at the thread's first prompt. Reads the logged settings and
    /// held blocks again, because the lock reloads a log another process appended to since it
    /// was read.
    async fn lock_log(&self) -> Result<(), Failure> {
        let (logged, latest) = self
            .with_log(|log| {
                if log.writer.is_none() {
                    log.writer = Some(log.history.lock()?);
                }
                let history = &log.history;
                Ok::<_, session::Error>((Logged::read(history), held_blocks(history)))
            })
            .await?;
        let mut state = self.state.borrow_mut();
        state.logged = logged;
        state.latest = latest;
        Ok(())
    }

    /// Runs one turn of `work`: a prompt's, or a compaction's, which takes no steering and waits
    /// for a running turn to end.
    async fn run_turn(&self, work: Work<'_>, sink: &impl Sink) -> Ended {
        let id = new_id();
        let steerable = matches!(work, Work::Prompt(_));
        let cancel = loop {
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
                    // Interrupted, failed or ending: it takes no more prompts.
                    Some(_) => {}
                    None => {
                        let cancel = CancelSignal::default();
                        state.turn = Some(Running {
                            id: id.clone(),
                            cancel: cancel.clone(),
                            queue: VecDeque::new(),
                            queued_bytes: 0,
                            open: steerable,
                        });
                        break cancel;
                    }
                }
            }
            freed.await;
        };
        let running = TurnSlot(self);
        let turn = Turn {
            thread: self,
            id,
            cancel,
            sink,
            pending: RefCell::new(Vec::new()),
            answered: Cell::new(false),
            wrote: Cell::new(false),
            proposed: Cell::new(false),
        };
        turn.emit(Event::TurnStarted { turn_id: &turn.id });
        let stop = match work {
            Work::Prompt(prompt) => turn.run(prompt).await,
            Work::Compact(instructions) => turn.run_compact(instructions).await,
        };
        // Ended, failed or interrupted: a steer from here on starts a new turn.
        if let Some(running) = &mut self.state.borrow_mut().turn {
            running.open = false;
        }
        let committed = if turn.answered.get() {
            turn.commit(Vec::new(), false).await
        } else {
            Ok(())
        };
        let ended = turn.end().await;
        drop(running);
        // A model or mode change made during the turn is logged only once the turn is over.
        let _ = self.log_settings().await;
        Ended {
            result: committed.and(stop).and_then(|stop| ended.map(|()| stop)),
            turn_id: Some(turn.id),
        }
    }

    /// Makes every later log write fail, the way a full disk does.
    #[cfg(test)]
    pub(super) fn break_log(&self) {
        lock(&self.log)
            .writer
            .as_mut()
            .expect("the turn took the session lock")
            .break_now();
    }
}

impl<C: Credentials> Thread for NativeThread<C> {
    fn id(&self) -> &str {
        self.paths.id()
    }

    fn cwd(&self) -> &Path {
        &self.context.cwd
    }

    async fn turn(&self, prompt: Prompt, sink: &impl Sink) -> Ended {
        self.run_turn(Work::Prompt(prompt), sink).await
    }

    fn steer(&self, prompt: Prompt) -> Result<String, Steer> {
        let mut state = self.state.borrow_mut();
        let Some(turn) = state.turn.as_mut().filter(|turn| turn.open) else {
            return Err(Steer::NoTurn(prompt));
        };
        let size = prompt.size();
        if turn.queue.len() >= STEERING_QUEUE_MAX_MESSAGES
            || turn.queued_bytes + size > STEERING_QUEUE_MAX_BYTES
        {
            return Err(Steer::QueueFull(Failure::internal(format!(
                "too many steering messages wait: at most {STEERING_QUEUE_MAX_MESSAGES}, or {STEERING_QUEUE_MAX_BYTES} bytes together"
            ))));
        }
        turn.queued_bytes += size;
        turn.queue.push_back(prompt);
        Ok(turn.id.clone())
    }

    fn interrupt(&self) {
        if let Some(turn) = &mut self.state.borrow_mut().turn {
            turn.cancel.cancel();
            turn.open = false;
        }
    }

    fn set_model(&self, model: &str) {
        self.state.borrow_mut().want.model = model.to_owned();
    }

    fn set_effort(&self, effort: Option<&str>) {
        self.state.borrow_mut().want.effort = effort.map(str::to_owned);
    }

    fn set_mode(&self, mode: Mode) {
        self.state.borrow_mut().want.mode = mode;
    }

    async fn log_settings(&self) -> Result<(), Failure> {
        let want = {
            let state = self.state.borrow();
            if state.turn.is_some() {
                return Ok(());
            }
            state.want.clone()
        };
        let logged = self
            .with_log(move |log| {
                if log.history.prefix().is_none() {
                    return Ok(None);
                }
                let records = |logged: &mut Logged| -> Vec<Record> {
                    [logged.config_record(&want), logged.effort_record(&want)]
                        .into_iter()
                        .flatten()
                        .collect()
                };
                let mut logged = Logged::read(&log.history);
                let mut changes = records(&mut logged);
                if !changes.is_empty() && log.writer.is_none() {
                    log.writer = Some(log.history.lock()?);
                    logged = Logged::read(&log.history);
                    changes = records(&mut logged);
                }
                if !changes.is_empty() {
                    log.append(changes, true)?;
                }
                Ok::<_, session::Error>(Some(logged))
            })
            .await?;
        let mut state = self.state.borrow_mut();
        // A turn that started meanwhile keeps the record of what it logged itself.
        if let (Some(logged), None) = (logged, &state.turn) {
            state.logged = logged;
        }
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.state.borrow().want.clone()
    }

    fn used(&self) -> u64 {
        self.state.borrow().used
    }

    fn latest(&self) -> Latest {
        self.state.borrow().latest.clone()
    }

    async fn compact(&self, instructions: Option<&str>, sink: &impl Sink) -> Ended {
        self.run_turn(Work::Compact(instructions), sink).await
    }

    /// Opens a connection to the provider in the process's pool with a `HEAD` of the endpoint,
    /// which carries no credentials. Does nothing while a turn runs or an earlier prewarm still
    /// connects.
    fn prewarm(&self) {
        if self.state.borrow().turn.is_some() {
            return;
        }
        let mut warming = self.warming.borrow_mut();
        if warming.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let config = &self.shared.config;
        let head = (self.shared.http.head(&config.url))
            .timeout(config.timing.connect)
            .send();
        *warming = Some(tokio::spawn(async move {
            // The connection goes back to the pool once its answer is read to the end.
            if let Ok(answer) = head.await {
                let _ = answer.bytes().await;
            }
        }));
    }

    async fn close(&self) -> Result<(), Failure> {
        // A close always answers and releases, so a busy lock only loses the unlogged settings.
        let _ = self.log_settings().await;
        self.with_log(|log| match log.writer.take() {
            Some(mut writer) => writer.sync(),
            None => Ok(()),
        })
        .await
        .map_err(log_failure)
    }
}

/// What a turn does.
enum Work<'a> {
    Prompt(Prompt),
    /// `/compact`, with the user's instructions for the summary.
    Compact(Option<&'a str>),
}

/// How a compaction ended, when it did not fail.
enum Compacted {
    /// The history is replaced. The turn's requests use this front from now on.
    Done(Front),
    Cancelled,
    /// The history holds nothing a summary could replace.
    Nothing,
}

/// The engine's own JSON about a compaction, in its record's `info`.
#[derive(Serialize)]
struct CompactionInfo<'a> {
    id: &'a str,
    /// `auto`, `overflow` or `request`.
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
}

/// Clears the thread's running turn when the turn's future ends or is dropped, and wakes a
/// `turn` call that waits for it.
struct TurnSlot<'s, C>(&'s NativeThread<C>);

impl<C> Drop for TurnSlot<'_, C> {
    fn drop(&mut self) {
        self.0.state.borrow_mut().turn = None;
        self.0.turn_ended.notify_waiters();
    }
}

/// One running turn of a thread.
struct Turn<'t, C, S> {
    thread: &'t NativeThread<C>,
    id: String,
    cancel: CancelSignal,
    sink: &'t S,
    /// New input of the next request, written to the log once the model answers it.
    pending: RefCell<Vec<Pending>>,
    /// The model began answering `pending`, but the turn failed or was interrupted before the
    /// answer was logged. `turn` writes `pending` once steering is closed.
    answered: Cell<bool>,
    /// The turn appended to the log, so it ends with a `turn_end` record.
    wrote: Cell<bool>,
    /// A `propose_plan` call of the current round succeeded. The round's later calls fail
    /// without running, and the turn ends after the round unless a steering message waits.
    proposed: Cell<bool>,
}

/// A record of new input, with the prompt it came from.
struct Pending {
    record: Record,
    prompt: Option<u64>,
    /// The blocks the repeat check took out of a prompt's message that the thread still held
    /// when it was staged, to put back after a compaction.
    dropped: Vec<(usize, Dropped)>,
}

/// A function call of a finished response, copied out of its item.
#[derive(Clone)]
struct Call {
    call_id: String,
    namespace: Option<String>,
    name: String,
    arguments: String,
}

/// One answer's calls while they run. `outputs` holds each ended call's output until it is
/// appended; `appended` counts the calls whose results are in the log.
struct Round {
    calls: Vec<Call>,
    outputs: RefCell<Vec<Option<ToolOutput>>>,
    appended: Cell<usize>,
}

/// The front of a turn's requests and the cielR tools its prefix offers.
struct Front {
    bytes: Vec<u8>,
    offered: Vec<&'static Tool>,
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    fn emit(&self, event: Event<'_>) {
        self.sink.event(event);
    }

    /// The loop of "The loop" in `reference/native-routes.md`.
    async fn run(&self, prompt: Prompt) -> Result<Stop, Failure> {
        let thread = self.thread;
        thread.lock_log().await?;
        self.answer_open_calls().await?;
        let mut front = self.front().await?;
        let first = !lock(&thread.log)
            .history
            .entries()
            .iter()
            .any(|entry| matches!(entry.record, Record::User(_)));
        // Before the prompt is staged, so its repeat check sees the compacted thread.
        if self.due(prompt.estimate()) {
            match self.compact("auto", None).await? {
                Compacted::Done(compacted) => front = compacted,
                Compacted::Cancelled => return Ok(Stop::Cancelled),
                Compacted::Nothing => {}
            }
        }
        self.stage(prompt).await?;
        if first {
            let cwd = thread.context.cwd.clone();
            let text =
                blocking(move || Ok(environment(&cwd, tools::shell(), SystemTime::now()))).await?;
            self.pending.borrow_mut().push(Pending {
                record: Record::User(message_body("developer", &[PartBody::text(&text)])),
                prompt: None,
                dropped: Vec::new(),
            });
        }
        let mut retried = false;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(Stop::Cancelled);
            }
            self.take_steering().await?;
            self.log_effort().await?;
            if self.due(0) {
                match self.compact("auto", None).await? {
                    Compacted::Done(compacted) => front = compacted,
                    Compacted::Cancelled => return Ok(Stop::Cancelled),
                    Compacted::Nothing => {}
                }
            }
            let finished = match self.request(&front.bytes).await {
                Err(failure)
                    if failure.class == ErrorClass::ContextOverflow
                        && !retried
                        && !self.answered.get() =>
                {
                    retried = true;
                    match self.compact("overflow", None).await? {
                        Compacted::Done(compacted) => front = compacted,
                        Compacted::Cancelled => return Ok(Stop::Cancelled),
                        Compacted::Nothing => return Err(failure),
                    }
                    continue;
                }
                result => result?,
            };
            let Some(finished) = finished else {
                return Ok(Stop::Cancelled);
            };
            retried = false;
            let Finished {
                items,
                usage,
                status,
            } = finished;
            let calls = self.log_answer(items).await?;
            // The one place a turn decides whether a waiting steering message joins it.
            let complete = status == Status::Completed;
            let ends = (!complete || calls.is_empty()) && self.close_if_no_steering();
            let resolved = match complete {
                true => self.announce(&calls, &front.offered),
                false => Vec::new(),
            };
            let used = usage.uncached_input + usage.cached_input + usage.output;
            let used_seq = last_seq(&lock(&self.thread.log).history);
            {
                let mut state = self.thread.state.borrow_mut();
                (state.used, state.used_seq) = (used, used_seq);
            }
            self.emit(Event::Usage {
                usage,
                used,
                turn_end: ends,
            });
            if !complete {
                self.fail_calls(&calls).await?;
            }
            if ends {
                return Ok(match &status {
                    _ if self.cancel.is_cancelled() => Stop::Cancelled,
                    Status::Incomplete { reason }
                        if reason.as_deref() == Some("content_filter") =>
                    {
                        Stop::Refusal
                    }
                    Status::Incomplete { .. } => Stop::MaxTokens,
                    Status::Completed => Stop::EndTurn,
                });
            }
            if complete && !calls.is_empty() {
                // The loop's top ends the turn when the user interrupted the tools.
                self.run_tools(calls, resolved).await?;
                // A proposed plan ends the turn, unless the user steered meanwhile.
                if self.proposed.take()
                    && !self.cancel.is_cancelled()
                    && self.close_if_no_steering()
                {
                    return Ok(Stop::EndTurn);
                }
            }
        }
    }

    /// The turn of `/compact`: logs a changed setting as a turn does, then compacts.
    async fn run_compact(&self, instructions: Option<&str>) -> Result<Stop, Failure> {
        let thread = self.thread;
        thread.lock_log().await?;
        if lock(&thread.log).history.prefix().is_none() {
            return Err(nothing_to_compact());
        }
        self.answer_open_calls().await?;
        self.front().await?;
        match self.compact("request", instructions).await? {
            Compacted::Done(_) => Ok(Stop::EndTurn),
            Compacted::Cancelled => Ok(Stop::Cancelled),
            Compacted::Nothing => Err(nothing_to_compact()),
        }
    }

    /// Whether the context passes the compaction limit of the turn's model: the last request's
    /// reported usage, the estimate of the records written and staged since, and `extra`.
    fn due(&self, extra: u64) -> bool {
        let (used, used_seq) = {
            let state = self.thread.state.borrow();
            (state.used, state.used_seq)
        };
        let since: u64 = (lock(&self.thread.log).history.entries().iter())
            .filter(|entry| entry.seq > used_seq)
            .map(|entry| compaction::estimate(&entry.record))
            .sum();
        let staged: u64 = (self.pending.borrow().iter())
            .map(|pending| compaction::estimate(&pending.record))
            .sum();
        compaction::due(used + since + staged + extra, self.sink.window())
    }

    /// Replaces the history before a cut with a summary, and reports it with
    /// `Event::Compaction`. The new input the turn staged stays staged. `reason` goes into the
    /// record.
    async fn compact(
        &self,
        reason: &str,
        instructions: Option<&str>,
    ) -> Result<Compacted, Failure> {
        let keep = compaction::budget(self.sink.window()).keep;
        let plan = compaction::plan(lock(&self.thread.log).history.entries(), keep);
        let Some(plan) = plan else {
            return Ok(Compacted::Nothing);
        };
        let id = new_id();
        let state = CompactionState::InProgress;
        self.emit(Event::Compaction { id: &id, state });
        let usage = Cell::new(None);
        let info = CompactionInfo {
            id: &id,
            reason,
            instructions,
        };
        let result = self.replace_history(plan, info, &usage).await;
        if let Some(usage) = usage.get() {
            let used = self.thread.state.borrow().used;
            self.emit(Event::Usage {
                usage,
                used,
                turn_end: false,
            });
        }
        let state = match &result {
            Ok(Some((summary, _))) => CompactionState::Completed { summary },
            Ok(None) => CompactionState::Cancelled,
            Err(failure) => CompactionState::Failed {
                error: &failure.message,
            },
        };
        self.emit(Event::Compaction { id: &id, state });
        Ok(match result? {
            Some((_, front)) => {
                self.restore_staged()?;
                Compacted::Done(front)
            }
            None => Compacted::Cancelled,
        })
    }

    /// Summarizes the history before `plan.cut`, then writes the `compaction` record: the
    /// rebuilt prefix with the instruction files read again, the found tools, the summary, a new
    /// environment item, the mode, and the kept tail. Returns the summary and the new front, or
    /// `None` when the user interrupted. Adds the summary requests' usage to `usage`.
    async fn replace_history(
        &self,
        plan: Plan,
        info: CompactionInfo<'_>,
        usage: &Cell<Option<Usage>>,
    ) -> Result<Option<(String, Front)>, Failure> {
        let thread = self.thread;
        let (model, effort, mode, tools) = {
            let state = thread.state.borrow();
            // The turn's model: a model change takes effect at the next turn.
            let model = state.logged.model.clone();
            let model = model.unwrap_or_else(|| state.want.model.clone());
            (
                model,
                state.want.effort.clone(),
                state.logged.mode,
                state.want.tools,
            )
        };
        let summary = self
            .summarize(&plan, &model, effort.as_deref(), info.instructions, usage)
            .await?;
        let Some(summary) = summary else {
            return Ok(None);
        };
        let (cwd, homes) = (
            thread.context.cwd.clone(),
            thread.shared.config.homes.clone(),
        );
        let (system_prompt, environment) = blocking(move || {
            let prompt = match tools {
                ToolSet::None => SystemPrompt::plain(),
                ToolSet::All | ToolSet::ReadOnly => SystemPrompt::read(&cwd, &homes),
            };
            Ok((prompt, environment(&cwd, tools::shell(), SystemTime::now())))
        })
        .await?;
        let settings = Settings {
            model,
            effort,
            tools,
            mode,
        };
        let prefix = prefix_body(&settings, system_prompt.as_str(), thread.paths.id());
        let summary_text = compaction::summary_message(&summary);
        let summary_item = message_body("user", &[PartBody::text(&summary_text)]);
        let environment_item = message_body("developer", &[PartBody::text(&environment)]);
        let mode_record = (mode != Mode::default()).then(|| {
            Record::Config(raw(&ConfigBody {
                model: None,
                reasoning: None,
                mode: Some(mode),
            }))
        });
        let info = raw(&info);
        let cut = plan.cut;
        thread
            .with_log(move |log| {
                let entries = log.history.entries();
                let mut start = vec![Record::Prefix(prefix)];
                start.extend(compaction::offered_tools(entries).map(Record::ToolsOffered));
                start.push(Record::User(summary_item));
                start.push(Record::User(environment_item));
                start.extend(mode_record);
                start.extend(
                    entries[cut..]
                        .iter()
                        .filter_map(|entry| kept(&entry.record)),
                );
                let compaction = record::Compaction { info, start };
                log.append(vec![Record::Compaction(compaction)], true)
            })
            .await
            .map_err(log_failure)?;
        self.wrote.set(true);

        let (logged, latest) = {
            let log = lock(&thread.log);
            (Logged::read(&log.history), held_blocks(&log.history))
        };
        let state = &mut *thread.state.borrow_mut();
        state.logged = logged;
        state.latest = latest;
        let front = self.refront(state)?;
        let log = lock(&thread.log);
        let items: u64 = (log.history.entries().iter())
            .map(|entry| compaction::estimate(&entry.record))
            .sum();
        state.used = front.bytes.len() as u64 / 4 + items;
        state.used_seq = last_seq(&log.history);
        Ok(Some((summary, front)))
    }

    /// The summary of `plan`'s items, in one request on the turn's model with no tools. When a
    /// request overflows, its older half is summarized first and the newer half updates that
    /// summary. `None` when the user interrupted.
    async fn summarize(
        &self,
        plan: &Plan,
        model: &str,
        effort: Option<&str>,
        instructions: Option<&str>,
        usage: &Cell<Option<Usage>>,
    ) -> Result<Option<String>, Failure> {
        let front = responses::encode_prefix(&responses::Prefix {
            model,
            effort,
            prompt_cache_key: None,
            system_prompt: compaction::SYSTEM_PROMPT,
            tools: &[],
        });
        let mut previous = plan.previous.clone();
        // The next chunk to summarize is the last.
        let mut chunks = vec![&plan.parts[..]];
        while let Some(chunk) = chunks.pop() {
            let text = compaction::request_text(chunk, previous.as_deref(), instructions);
            let items = [InputItem::Message {
                role: responses::Role::User,
                content: vec![Content::Text(text.into())],
            }];
            let request = Request {
                prefix: &front,
                items: &items,
            };
            let result = tokio::select! {
                result = self.thread.client.send(&request, |_| {}) => result,
                () = self.cancel.cancelled() => return Ok(None),
            };
            match result {
                Ok(finished) => {
                    usage.set(Some(add(usage.get().unwrap_or_default(), finished.usage)));
                    previous = Some(answer_text(&finished)?);
                }
                Err(error) if error.class == ErrorClass::ContextOverflow && chunk.len() > 1 => {
                    let (older, newer) = chunk.split_at(chunk.len() / 2);
                    chunks.extend([newer, older]);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(previous)
    }

    /// The front of the turn's requests from the history's prefix, with the turn's model.
    fn refront(&self, state: &State) -> Result<Front, Failure> {
        let mut want = state.want.clone();
        if let Some(model) = &state.logged.model {
            want.model = model.clone();
        }
        let log = lock(&self.thread.log);
        let prefix = log.history.prefix().expect("a compaction writes a prefix");
        encode_front(prefix, &want)
    }

    /// Appends the turn's `turn_end` and syncs, when the turn wrote anything.
    async fn end(&self) -> Result<(), Failure> {
        if !self.wrote.get() {
            return Ok(());
        }
        let end = Record::TurnEnd(TurnEnd {
            turn_id: self.id.clone(),
            used: Some(self.thread.state.borrow().used),
            claude: None,
        });
        self.thread
            .with_log(move |log| log.append(vec![end], true))
            .await
            .map_err(log_failure)
    }

    async fn append(&self, records: Vec<Record>, sync: bool) -> Result<(), Failure> {
        if records.is_empty() {
            return Ok(());
        }
        self.thread
            .with_log(move |log| log.append(records, sync))
            .await
            .map_err(log_failure)?;
        self.wrote.set(true);
        Ok(())
    }

    /// The front of this turn's requests. At the thread's first prompt it reads the
    /// instruction files, unless the thread is offered no tools, and writes the prefix. A
    /// changed model is logged here: it takes effect at the next turn. So is a changed mode,
    /// for a resume to restore.
    async fn front(&self) -> Result<Front, Failure> {
        let thread = self.thread;
        let has_prefix = lock(&thread.log).history.prefix().is_some();
        let want = thread.state.borrow().want.clone();
        if !has_prefix {
            let (cwd, homes) = (
                thread.context.cwd.clone(),
                thread.shared.config.homes.clone(),
            );
            let prompt = match want.tools {
                ToolSet::None => SystemPrompt::plain(),
                ToolSet::All | ToolSet::ReadOnly => {
                    blocking(move || Ok(SystemPrompt::read(&cwd, &homes))).await?
                }
            };
            let cache_key = thread.paths.id();
            let prefix = prefix_body(&want, prompt.as_str(), cache_key);
            self.append(vec![Record::Prefix(prefix)], false).await?;
            let logged = &mut thread.state.borrow_mut().logged;
            logged.model = Some(want.model.clone());
            logged.effort = want.effort.clone();
        }
        let config = thread.state.borrow_mut().logged.config_record(&want);
        if let Some(config) = config {
            self.append(vec![config], false).await?;
        }
        let log = lock(&thread.log);
        let prefix = log.history.prefix().expect("the prefix was written");
        encode_front(prefix, &want)
    }

    /// Appends a `configuration_update` item when the thinking level changed since the log's
    /// last one. The prefix keeps the first level, so the cached front stays the same.
    async fn log_effort(&self) -> Result<(), Failure> {
        let item = {
            let state = &mut *self.thread.state.borrow_mut();
            state.logged.effort_record(&state.want)
        };
        match item {
            Some(item) => self.append(vec![item], false).await,
            None => Ok(()),
        }
    }

    /// Adds a prompt to the next request's new input, followed by its held blocks. A block the
    /// repeat check dropped goes back in when the thread no longer holds it. Its images are
    /// written to the session's image folder now. An unsent image file costs disk only.
    async fn stage(&self, mut prompt: Prompt) -> Result<(), Failure> {
        prompt.restore(&self.thread.state.borrow().latest);
        let id = prompt.id;
        let held = mem::take(&mut prompt.held);
        let dropped = mem::take(&mut prompt.dropped);
        let body = self
            .thread
            .with_log(move |log| {
                let writer = log.writer()?;
                let mut parts = Vec::with_capacity(prompt.parts.len());
                for part in &prompt.parts {
                    parts.push(match part {
                        Part::Text(text) => PartBody::text(text),
                        Part::Image { data, mime } => PartBody::image(writer, data, mime)?,
                    });
                }
                Ok::<_, io::Error>(message_body("user", &parts))
            })
            .await
            .map_err(log_failure)?;
        let mut pending = self.pending.borrow_mut();
        pending.push(Pending {
            record: Record::User(body),
            prompt: Some(id),
            dropped,
        });
        if !held.is_empty() {
            pending.push(Pending {
                record: Record::Held(Held { blocks: held }),
                prompt: None,
                dropped: Vec::new(),
            });
        }
        Ok(())
    }

    /// Puts back into each staged prompt the dropped blocks the thread no longer holds after a
    /// compaction, and holds them, as `stage` does.
    fn restore_staged(&self) -> Result<(), Failure> {
        let latest = &self.thread.state.borrow().latest;
        let pending = &mut *self.pending.borrow_mut();
        let mut index = 0;
        while index < pending.len() {
            let entry = &mut pending[index];
            index += 1;
            let Record::User(body) = &mut entry.record else {
                continue;
            };
            if entry.dropped.is_empty() {
                continue;
            }
            let source = body.clone();
            let mut message: StoredMessage = serde_json::from_str(source.get())
                .map_err(|error| Failure::internal(format!("a staged message: {error}")))?;
            let restored =
                restore(
                    &mut entry.dropped,
                    latest,
                    &mut message.content,
                    |part| match part {
                        PartBody::InputText { text } => Some(text.to_mut()),
                        PartBody::InputImage { .. } => None,
                    },
                );
            if restored.is_empty() {
                continue;
            }
            *body = message_body("user", &message.content);
            // `stage` puts a prompt's held blocks right after its message.
            match pending.get_mut(index).map(|next| &mut next.record) {
                Some(Record::Held(held)) => {
                    held.blocks.splice(0..0, restored);
                }
                _ => pending.insert(
                    index,
                    Pending {
                        record: Record::Held(Held { blocks: restored }),
                        prompt: None,
                        dropped: Vec::new(),
                    },
                ),
            }
        }
        Ok(())
    }

    /// Moves the waiting steering messages into the next request's new input.
    async fn take_steering(&self) -> Result<(), Failure> {
        let queued = {
            let mut state = self.thread.state.borrow_mut();
            let turn = state.turn.as_mut().expect("a running turn has its slot");
            turn.queued_bytes = 0;
            mem::take(&mut turn.queue)
        };
        for prompt in queued {
            self.stage(prompt).await?;
        }
        Ok(())
    }

    /// Ends the turn's steering when no message waits or the user interrupted, so a later
    /// steer starts a new turn. Returns whether it did.
    fn close_if_no_steering(&self) -> bool {
        let mut state = self.thread.state.borrow_mut();
        let turn = state.turn.as_mut().expect("a running turn has its slot");
        turn.open &= !turn.queue.is_empty();
        !turn.open
    }

    /// Gives each call the history holds without a result the result "interrupted", in memory
    /// and in the log, so no request sends a call without its output.
    async fn answer_open_calls(&self) -> Result<(), Failure> {
        let results = {
            let log = lock(&self.thread.log);
            let mut open: Vec<&record::ToolCall> = Vec::new();
            for entry in log.history.entries() {
                match &entry.record {
                    Record::ToolCall(call) => open.push(call),
                    Record::ToolResult(result) => {
                        open.retain(|call| call.call_id != result.call_id)
                    }
                    _ => {}
                }
            }
            open.into_iter()
                .map(|call| {
                    Record::ToolResult(ToolResult {
                        call_id: call.call_id.clone(),
                        item: interrupted_result(call),
                        interrupted: true,
                    })
                })
                .collect()
        };
        self.append(results, false).await
    }

    /// Sends one request and streams its answer. `None` when the user interrupted it. Sets
    /// `answered` when output began, if the request did not finish.
    async fn request(&self, front: &[u8]) -> Result<Option<Finished>, Failure> {
        let warming = self.thread.warming.borrow_mut().take();
        if let Some(warming) = warming {
            tokio::select! {
                _ = warming => {}
                () = self.cancel.cancelled() => return Ok(None),
            }
        }
        let output_began = Cell::new(false);
        let result = {
            let lent = Lent::new(&self.thread.log, &self.thread.paths, &self.pending.borrow())?;
            let request = Request {
                prefix: front,
                items: &lent.items,
            };
            let send = self.thread.client.send(&request, |event| {
                output_began.set(true);
                match event {
                    StreamEvent::TextDelta(text) | StreamEvent::RefusalDelta(text) => {
                        self.emit(Event::Text(text));
                    }
                    StreamEvent::ReasoningDelta(text) => self.emit(Event::Thinking(text)),
                    StreamEvent::ItemAdded(_) | StreamEvent::ItemDone(_) => {}
                }
            });
            tokio::select! {
                result = send => Some(result),
                () = self.cancel.cancelled() => None,
            }
        };
        // A request that failed or was interrupted before any output leaves its input
        // unwritten: the model never answered it, so its prompt is not kept. This covers a
        // failure before the stream, a refusal at its start, and a token that could not be had.
        if result.as_ref().is_none_or(Result::is_err) && output_began.get() {
            self.answered.set(true);
        }
        match result {
            None => Ok(None),
            Some(result) => result.map(Some).map_err(Failure::from),
        }
    }

    /// Writes the new input, then `answer`, and reports each prompt kept. The held blocks of
    /// the kept prompts join the thread's latest ones.
    async fn commit(&self, answer: Vec<Record>, sync: bool) -> Result<(), Failure> {
        let pending = mem::take(&mut *self.pending.borrow_mut());
        let prompts: Vec<u64> = pending.iter().filter_map(|p| p.prompt).collect();
        let held: Vec<(String, String)> = pending
            .iter()
            .filter_map(|p| match &p.record {
                Record::Held(held) => Some(&held.blocks),
                _ => None,
            })
            .flatten()
            .map(|block| (block.name.clone(), block.hash.clone()))
            .collect();
        let mut records: Vec<Record> = pending.into_iter().map(|p| p.record).collect();
        records.extend(answer);
        self.append(records, sync).await?;
        self.thread.state.borrow_mut().latest.extend(held);
        for prompt in prompts {
            self.emit(Event::Kept { prompt });
        }
        Ok(())
    }

    /// Writes a finished answer after its input, and returns its function calls. Syncs when a
    /// call is not read-only, so its line is on disk before it runs.
    async fn log_answer(&self, items: Vec<Box<RawValue>>) -> Result<Vec<Call>, Failure> {
        enum Kind {
            Call(Call),
            Reasoning,
            Other,
        }
        let mut records = Vec::with_capacity(items.len());
        let mut calls = Vec::new();
        for item in items {
            let kind = match responses::view(&item) {
                Ok(ItemView::FunctionCall {
                    call_id,
                    namespace,
                    name,
                    arguments,
                }) => Kind::Call(Call {
                    call_id: call_id.into_owned(),
                    namespace: namespace.map(Cow::into_owned),
                    name: name.into_owned(),
                    arguments: arguments.into_owned(),
                }),
                Ok(ItemView::Reasoning) => Kind::Reasoning,
                Ok(ItemView::Message { .. } | ItemView::Other) => Kind::Other,
                Err(error) => {
                    self.answered.set(true);
                    return Err(error.into());
                }
            };
            records.push(match kind {
                Kind::Call(call) => {
                    let record = Record::ToolCall(record::ToolCall {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        item,
                    });
                    calls.push(call);
                    record
                }
                Kind::Reasoning => Record::Thinking(item),
                Kind::Other => Record::Assistant(item),
            });
        }
        let sync = calls
            .iter()
            .any(|call| !named(call).is_some_and(|tool| tool.read_only));
        self.commit(records, sync).await?;
        Ok(calls)
    }

    /// Answers each call of a cut-off answer with a failure, without running it.
    async fn fail_calls(&self, calls: &[Call]) -> Result<(), Failure> {
        let results = calls
            .iter()
            .map(|call| {
                result_record(
                    call,
                    "The answer was cut off before this call was complete, so it did not run.",
                )
            })
            .collect();
        self.append(results, false).await
    }

    /// Finds the tool and location of each of an answer's calls, and reports each call with
    /// `Event::ToolCall`.
    fn announce(&self, calls: &[Call], offered: &[&'static Tool]) -> Vec<Resolved> {
        let cwd = &self.thread.context.cwd;
        let resolved: Vec<Resolved> = calls
            .iter()
            .map(|call| {
                let tool = resolve(call, offered);
                let location = tool.and_then(|tool| tools::location(tool, &call.arguments, cwd));
                (tool, location)
            })
            .collect();
        for (call, (tool, location)) in calls.iter().zip(&resolved) {
            self.emit(Event::ToolCall(event_call(
                call,
                *tool,
                location.as_deref(),
            )));
        }
        resolved
    }

    /// Runs one answer's calls: read-only ones at once, every other one alone, in the model's
    /// order. An interrupt reaches each through the turn's `CancelSignal`. The results are
    /// appended in the model's order: up to a call that is not read-only as soon as it ends,
    /// the rest once all have ended. When that first append fails, the turn interrupts itself,
    /// so no later call runs, and fails.
    async fn run_tools(&self, calls: Vec<Call>, resolved: Vec<Resolved>) -> Result<(), Failure> {
        let round = Round {
            calls,
            outputs: RefCell::new(resolved.iter().map(|_| None).collect()),
            appended: Cell::new(0),
        };
        let failed = RefCell::new(None);
        let runs = round
            .calls
            .iter()
            .zip(&resolved)
            .enumerate()
            .map(|(index, (call, (tool, location)))| {
                let read_only = tool.is_none_or(|tool| tool.read_only);
                let (round, failed) = (&round, &failed);
                let run = async move {
                    let output = self.run_call(call, *tool, location.as_deref()).await;
                    round.outputs.borrow_mut()[index] = Some(output);
                    // The scheduler ran this call alone, after every earlier one ended.
                    if !read_only && let Err(failure) = self.append_results(round).await {
                        // The turn fails: the later calls end as "Operation aborted" unrun.
                        self.thread.interrupt();
                        failed.borrow_mut().get_or_insert(failure);
                    }
                };
                (read_only, run)
            })
            .collect();
        self.thread.shared.scheduler.run_in_order(runs).await;
        let rest = self.append_results(&round).await;
        failed.into_inner().map_or(rest, Err)
    }

    /// Appends the results of the round's ended calls after the last appended one, in the
    /// model's order, up to the first call still running.
    async fn append_results(&self, round: &Round) -> Result<(), Failure> {
        let start = round.appended.get();
        let ended: Vec<(Call, ToolOutput)> = round.outputs.borrow_mut()[start..]
            .iter_mut()
            .map_while(Option::take)
            .zip(&round.calls[start..])
            .map(|(output, call)| (call.clone(), output))
            .collect();
        if ended.is_empty() {
            return Ok(());
        }
        round.appended.set(start + ended.len());
        self.thread
            .with_log(move |log| {
                let writer = log.writer()?;
                let mut records = Vec::with_capacity(ended.len());
                for (call, output) in &ended {
                    records.push(output_record(call, output, writer)?);
                }
                log.append(records, false)
            })
            .await
            .map_err(log_failure)?;
        self.wrote.set(true);
        Ok(())
    }

    async fn run_call(
        &self,
        call: &Call,
        tool: Option<&'static Tool>,
        location: Option<&Path>,
    ) -> ToolOutput {
        let output = match tool {
            None => error_output(format!("Tool {} does not exist.", shown_name(call))),
            // A call the user interrupted before it started never runs, and so is never
            // `in_progress`.
            Some(_) if self.cancel.is_cancelled() => error_output("Operation aborted".to_owned()),
            Some(_) if self.proposed.get() => error_output(AFTER_PLAN.to_owned()),
            Some(tool) => match self.refusal(call, tool, location).await {
                Some(refused) => refused,
                None => {
                    self.emit(Event::ToolRunning {
                        call_id: &call.call_id,
                    });
                    if tool.talks_to_user() {
                        let mode = self.thread.state.borrow().want.mode;
                        let (id, arguments) = (&call.call_id, &call.arguments);
                        let output =
                            user::run(tool, id, arguments, mode, self.sink, &self.cancel).await;
                        if tool.id == ToolId::ProposePlan && !output.is_error {
                            self.proposed.set(true);
                        }
                        output
                    } else {
                        tools::run(
                            tool,
                            &call.call_id,
                            &call.arguments,
                            &self.thread.context,
                            &self.cancel,
                        )
                        .await
                    }
                }
            },
        };
        self.emit(Event::ToolDone {
            call_id: &call.call_id,
            output: &output,
        });
        output
    }

    /// The Auto reviewer's verdict on `call` of one of cielR's tools, asked right before it
    /// runs, so `needs_review` sees what the answer's earlier calls changed. A call that needs
    /// no review is allowed. The decision is logged with the time the review took.
    async fn review(&self, call: &Call, model: &ReviewModel) -> Verdict {
        let thread = self.thread;
        let workspace = thread.context.cwd.clone();
        let (name, arguments) = (call.name.clone(), call.arguments.clone());
        let reviewed = blocking(move || {
            let call = approvals::Call {
                owner: Owner::Cielr,
                name: &name,
                arguments: &arguments,
            };
            Ok::<_, session::Error>(needs_review(&call, &workspace))
        })
        .await;
        if matches!(reviewed, Ok(false)) {
            return Verdict::Allow;
        }
        let seen = ReviewContext::read(&lock(&thread.log).history, &call.call_id);
        let messages: Vec<UserMessage> = (seen.messages.iter())
            .map(|text| UserMessage {
                text,
                from_feature: false,
            })
            .collect();
        let earlier: Vec<approvals::Call> = (seen.actions.iter())
            .map(|(name, arguments)| approvals::Call {
                owner: Owner::Cielr,
                name,
                arguments,
            })
            .collect();
        let input = ReviewInput {
            workspace: &thread.context.cwd,
            instructions: seen.instructions.as_deref(),
            user_messages: &messages,
            earlier_actions: &earlier,
            action: approvals::Call {
                owner: Owner::Cielr,
                name: &call.name,
                arguments: &call.arguments,
            },
        };
        let started = Instant::now();
        let limit = thread.shared.config.review_limit;
        let verdict = approvals::review(&thread.client, model, &input, limit).await;
        let record = Record::Review(verdict.record(&call.call_id, started.elapsed()));
        match self.append(vec![record], false).await {
            Ok(()) => verdict,
            Err(_) => Verdict::block("cielR could not write the review to the session log."),
        }
    }

    /// Asks the sink whether a call that is not read-only may run. Returns the failed result
    /// of a call that may not. A cancelled permission request interrupts the turn.
    async fn refusal(
        &self,
        call: &Call,
        tool: &'static Tool,
        location: Option<&Path>,
    ) -> Option<ToolOutput> {
        if tool.read_only {
            return None;
        }
        let asked = event_call(call, Some(tool), location);
        let review = async |model: &ReviewModel| self.review(call, model).await;
        let permission = tokio::select! {
            biased;
            () = self.cancel.cancelled() => Permission::Cancel,
            permission = self.sink.permission(&asked, review) => permission,
        };
        // An allow read in the same batch as a cancel resolves before the cancel is seen.
        let permission = match self.cancel.is_cancelled() {
            true => Permission::Cancel,
            false => permission,
        };
        match permission {
            Permission::Allow => None,
            Permission::Reject(reason) => Some(error_output(reason)),
            Permission::Cancel => {
                self.thread.interrupt();
                Some(error_output(CANCELLED.to_owned()))
            }
        }
    }
}

/// A record of the tail a compaction keeps, as it keeps it. A tool result past
/// `COMPACTION_TAIL_RESULT_MAX_BYTES` keeps the start and end of each of its texts. The prefix
/// and offered tools are written anew in front of the tail.
fn kept(record: &Record) -> Option<Record> {
    match record {
        // A `turn_end`'s `used` counts the history before the compaction.
        Record::Prefix(_)
        | Record::Compaction(_)
        | Record::ToolsOffered(_)
        | Record::TurnEnd(_) => None,
        Record::ToolResult(result)
            if result.item.get().len() > COMPACTION_TAIL_RESULT_MAX_BYTES =>
        {
            let item = shortened(&result.item).unwrap_or_else(|| result.item.clone());
            Some(Record::ToolResult(ToolResult {
                item,
                ..result.clone()
            }))
        }
        record => Some(record.clone()),
    }
}

/// A stored tool result whose texts keep only their first and last
/// `COMPACTION_SUMMARY_RESULT_MAX_CHARS / 2` characters.
fn shortened(item: &RawValue) -> Option<Box<RawValue>> {
    #[derive(Deserialize)]
    struct Stored<'a> {
        #[serde(borrow)]
        call_id: Cow<'a, str>,
        #[serde(default, borrow)]
        namespace: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        name: Cow<'a, str>,
        #[serde(borrow)]
        output: StoredOutput<'a>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredOutput<'a> {
        Text(String),
        Parts(#[serde(borrow)] Vec<PartBody<'a>>),
    }
    let cut = |text: &str| {
        let text = compaction::cut_middle(text, COMPACTION_SUMMARY_RESULT_MAX_CHARS);
        PartBody::InputText {
            text: Cow::Owned(text.into_owned()),
        }
    };
    let stored: Stored = serde_json::from_str(item.get()).ok()?;
    let parts: Vec<PartBody> = match stored.output {
        StoredOutput::Text(text) => vec![cut(&text)],
        StoredOutput::Parts(parts) => (parts.into_iter())
            .map(|part| match part {
                PartBody::InputText { text } => cut(&text),
                image => image,
            })
            .collect(),
    };
    Some(output_body(
        &stored.call_id,
        stored.namespace.as_deref(),
        &stored.name,
        &parts,
    ))
}

/// The text of a finished answer's messages, which must have some and be complete.
fn answer_text(finished: &Finished) -> Result<String, Failure> {
    if finished.status != Status::Completed {
        return Err(Failure::internal("The summary request ended incomplete."));
    }
    let mut texts = Vec::new();
    for item in &finished.items {
        if let ItemView::Message { text } = responses::view(item)? {
            texts.push(text);
        }
    }
    let text = texts.join("\n");
    match text.trim().is_empty() {
        true => Err(Failure::internal("The summary request returned no text.")),
        false => Ok(text),
    }
}

fn add(a: Usage, b: Usage) -> Usage {
    Usage {
        uncached_input: a.uncached_input + b.uncached_input,
        cached_input: a.cached_input + b.cached_input,
        output: a.output + b.output,
        reasoning: a.reasoning + b.reasoning,
    }
}

/// The sequence number of the history's last record, or 0.
fn last_seq(history: &History) -> u64 {
    history.entries().last().map_or(0, |entry| entry.seq)
}

fn nothing_to_compact() -> Failure {
    Failure::internal("The thread has nothing to compact yet.")
}

/// What the Auto reviewer sees of a thread, copied out of its history: the instruction files,
/// the user's last messages and the running turn's other calls, oldest first.
struct ReviewContext {
    instructions: Option<String>,
    messages: Vec<String>,
    /// Each call's name and arguments.
    actions: Vec<(String, String)>,
}

impl ReviewContext {
    /// Reads `history` for a review of call `call_id`. Tool results are never read.
    fn read(history: &History, call_id: &str) -> ReviewContext {
        #[derive(Deserialize)]
        struct Message<'a> {
            #[serde(borrow)]
            role: Cow<'a, str>,
            #[serde(borrow)]
            content: Vec<PartBody<'a>>,
        }
        let instructions = history
            .prefix()
            .and_then(|prefix| serde_json::from_str::<PrefixBody>(prefix.get()).ok())
            .and_then(|body| prompt::instructions(&body.system_prompt).map(str::to_owned));
        let entries = history.entries();
        let mut messages: Vec<String> = (entries.iter().rev())
            .filter_map(|entry| match &entry.record {
                Record::User(body) => serde_json::from_str::<Message>(body.get()).ok(),
                _ => None,
            })
            .filter(|message| message.role == "user")
            .map(|message| {
                let texts = message.content.into_iter().filter_map(|part| match part {
                    PartBody::InputText { text } => Some(text),
                    PartBody::InputImage { .. } => None,
                });
                texts.collect::<Vec<_>>().join("\n")
            })
            .take(REVIEW_USER_MESSAGES)
            .collect();
        messages.reverse();
        let mut actions: Vec<(String, String)> = (entries.iter().rev())
            .take_while(|entry| !matches!(entry.record, Record::TurnEnd(_)))
            .filter_map(|entry| match &entry.record {
                Record::ToolCall(call) if call.call_id != call_id => {
                    match responses::view(&call.item) {
                        Ok(ItemView::FunctionCall {
                            namespace,
                            name,
                            arguments,
                            ..
                        }) => {
                            let name = match namespace.as_deref() {
                                Some(NAMESPACE) | None => name.into_owned(),
                                Some(namespace) => format!("{namespace}.{name}"),
                            };
                            Some((name, arguments.into_owned()))
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .take(REVIEW_EARLIER_ACTIONS)
            .collect();
        actions.reverse();
        ReviewContext {
            instructions,
            messages,
            actions,
        }
    }
}

/// A call's tool, if cielR offers it, and the path it works on.
type Resolved = (Option<&'static Tool>, Option<PathBuf>);

/// A call as `Event::ToolCall` and `Sink::permission` show it.
fn event_call<'a>(
    call: &'a Call,
    tool: Option<&'static Tool>,
    location: Option<&'a Path>,
) -> ToolCall<'a> {
    ToolCall {
        call_id: &call.call_id,
        namespace: call.namespace.as_deref(),
        name: &call.name,
        arguments: &call.arguments,
        tool,
        location,
    }
}

/// The cielR tool a call names, by namespace and name, if the thread's prefix offers it. A
/// thread offered no tools runs none.
fn resolve(call: &Call, offered: &[&'static Tool]) -> Option<&'static Tool> {
    named(call).filter(|tool| offered.iter().any(|t| t.id == tool.id))
}

/// The cielR tool a call names, by namespace and name, whether or not it was offered.
fn named(call: &Call) -> Option<&'static Tool> {
    if call.namespace.as_deref() != Some(NAMESPACE) {
        return None;
    }
    tools::find(&call.name)
}

fn error_output(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![tools::Content::Text(text)],
        is_error: true,
        ..ToolOutput::default()
    }
}

fn shown_name(call: &Call) -> String {
    match &call.namespace {
        Some(namespace) => format!("{namespace}.{}", call.name),
        None => call.name.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// Requests from the history
// ---------------------------------------------------------------------------------------------

/// The history's items lent to one request, followed by the new input. Dropping it puts every
/// borrowed body back into its record.
struct Lent<'l> {
    log: &'l Mutex<Log>,
    items: Vec<InputItem>,
    /// For each item taken from a record: that record's index in the history.
    from: Vec<Option<usize>>,
}

impl<'l> Lent<'l> {
    fn new(log: &'l Mutex<Log>, paths: &Paths, pending: &[Pending]) -> Result<Lent<'l>, Failure> {
        let blobs = paths.blobs();
        let mut guard = lock(log);
        let entries = guard.history.entries_mut();
        let (mut items, mut from) = (Vec::new(), Vec::new());
        for (index, entry) in entries.iter_mut().enumerate() {
            let item = match request_body(&mut entry.record) {
                None => continue,
                Some(body) if has_blobs(body) => blob_item(body, &blobs).map(|item| (item, None)),
                Some(body) => Ok((
                    InputItem::Raw(mem::replace(body, RawValue::NULL.to_owned())),
                    Some(index),
                )),
            };
            match item {
                Ok((item, index)) => {
                    items.push(item);
                    from.push(index);
                }
                Err(failure) => {
                    give_back(entries, items, &from);
                    return Err(failure);
                }
            }
        }
        for pending in pending {
            // Held blocks are cielR's own record, not request input.
            let Record::User(body) = &pending.record else {
                continue;
            };
            let item = match has_blobs(body) {
                false => InputItem::Raw(body.clone()),
                true => match blob_item(body, &blobs) {
                    Ok(item) => item,
                    Err(failure) => {
                        give_back(entries, items, &from);
                        return Err(failure);
                    }
                },
            };
            items.push(item);
            from.push(None);
        }
        drop(guard);
        Ok(Lent { log, items, from })
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        let mut log = lock(self.log);
        give_back(
            log.history.entries_mut(),
            mem::take(&mut self.items),
            &self.from,
        );
    }
}

/// Puts each lent body back into the record it came from. It goes by the record's kind only:
/// the lent slot holds `null` now, which `request_body` cannot tell from a model change.
fn give_back(entries: &mut [Entry], items: Vec<InputItem>, from: &[Option<usize>]) {
    for (item, from) in items.into_iter().zip(from) {
        if let (InputItem::Raw(body), Some(index)) = (item, from)
            && let Some(slot) = item_body(&mut entries[*index].record)
        {
            *slot = body;
        }
    }
}

/// The body of a record that is a request item. `None` for a record the model never sees, and
/// for a `config` record that is not a provider item, such as a model change.
fn request_body(record: &mut Record) -> Option<&mut Box<RawValue>> {
    match record {
        Record::Config(body) if !is_provider_item(body) => None,
        record => item_body(record),
    }
}

/// The body of a record of a kind that can be a request item.
fn item_body(record: &mut Record) -> Option<&mut Box<RawValue>> {
    match record {
        Record::User(body)
        | Record::Assistant(body)
        | Record::Thinking(body)
        | Record::Config(body)
        | Record::ToolsOffered(body) => Some(body),
        Record::ToolCall(call) => Some(&mut call.item),
        Record::ToolResult(result) => Some(&mut result.item),
        Record::Prefix(_)
        | Record::TurnEnd(_)
        | Record::Compaction(_)
        | Record::Held(_)
        | Record::BackgroundExit(_)
        | Record::Review(_) => None,
    }
}

/// Whether a `config` body is an item for the provider, such as a `configuration_update`.
fn is_provider_item(body: &RawValue) -> bool {
    #[derive(Deserialize)]
    struct Kind<'a> {
        #[serde(rename = "type", borrow)]
        kind: Option<Cow<'a, str>>,
    }
    serde_json::from_str::<Kind>(body.get()).is_ok_and(|kind| kind.kind.is_some())
}

/// Whether a stored item names image files, and so needs `blob_item` before a request sends
/// it. In JSON text, `"blob":` with its quotes unescaped can only be a key.
fn has_blobs(body: &RawValue) -> bool {
    body.get().contains("\"blob\":")
}

/// A stored message or tool result with images, as a request item that reads each image from
/// its file.
fn blob_item(body: &RawValue, blobs: &Path) -> Result<InputItem, Failure> {
    #[derive(Deserialize)]
    struct Stored<'a> {
        #[serde(default, borrow)]
        role: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        content: Option<Vec<PartBody<'a>>>,
        #[serde(default, borrow)]
        call_id: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        namespace: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        name: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        output: Option<Vec<PartBody<'a>>>,
    }
    let stored: Stored = serde_json::from_str(body.get())
        .map_err(|error| Failure::internal(format!("a stored item is malformed: {error}")))?;
    let content = |parts: Vec<PartBody>| {
        parts
            .into_iter()
            .map(|part| match part {
                PartBody::InputText { text } => Content::Text(text.into()),
                PartBody::InputImage { blob, mime } => {
                    match IMAGE_TYPES.into_iter().find(|known| *known == mime) {
                        Some(mime) => Content::Image {
                            path: blobs.join(&*blob),
                            mime,
                        },
                        None => Content::Text(format!("[an image of type {mime}]").into()),
                    }
                }
            })
            .collect()
    };
    Ok(match (stored.call_id, stored.output) {
        (Some(call_id), Some(output)) => InputItem::ToolOutput {
            call_id: call_id.into(),
            namespace: stored.namespace.map(Into::into),
            name: stored.name.unwrap_or_default().into(),
            output: content(output),
        },
        _ => InputItem::Message {
            role: match stored.role.as_deref() {
                Some("developer") => responses::Role::Developer,
                _ => responses::Role::User,
            },
            content: content(stored.content.unwrap_or_default()),
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Stored bodies
// ---------------------------------------------------------------------------------------------

/// The `prefix` record of a native thread. `tools` are kept in cielR's own shape and encoded
/// into the provider's namespaces with each turn's front.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrefixBody<'a> {
    #[serde(borrow)]
    model: Cow<'a, str>,
    /// The thread's first thinking level. The request's top-level level stays at it while the
    /// thread keeps its first model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<Cow<'a, str>>,
    /// The session id the thread was made under. A fork in its parent's cwd keeps its parent's
    /// until its first compaction, so its first request can read the parent's cached front.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<Cow<'a, str>>,
    #[serde(borrow)]
    system_prompt: Cow<'a, str>,
    #[serde(borrow)]
    tools: Vec<StoredNamespace<'a>>,
}

#[derive(Serialize, Deserialize)]
struct StoredNamespace<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    description: Cow<'a, str>,
    #[serde(borrow)]
    tools: Vec<StoredFunction<'a>>,
}

#[derive(Serialize, Deserialize)]
struct StoredFunction<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    description: Cow<'a, str>,
    #[serde(borrow)]
    parameters: &'a RawValue,
}

/// A `config` record that is not a provider item: a model or mode change. Read back from a
/// `configuration_update` item too, for its thinking level.
#[derive(Serialize, Deserialize)]
struct ConfigBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing)]
    reasoning: Option<ReasoningBody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<Mode>,
}

#[derive(Deserialize)]
struct ReasoningBody {
    effort: String,
}

/// A part of a stored message or tool result. Text is the provider's `input_text`. An image
/// names its file in the session's image folder, and `blob_item` turns it into an
/// `input_image` when a request is written.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PartBody<'a> {
    InputText {
        #[serde(borrow)]
        text: Cow<'a, str>,
    },
    InputImage {
        #[serde(borrow)]
        blob: Cow<'a, str>,
        #[serde(borrow)]
        mime: Cow<'a, str>,
    },
}

impl<'a> PartBody<'a> {
    fn text(text: &'a str) -> PartBody<'a> {
        PartBody::InputText {
            text: Cow::Borrowed(text),
        }
    }

    /// Writes an image to the session's image folder and names it.
    fn image(writer: &mut LogWriter, data: &[u8], mime: &str) -> io::Result<PartBody<'static>> {
        let extension = mime.strip_prefix("image/").unwrap_or("bin");
        let blob = writer.write_blob(data, extension)?;
        Ok(PartBody::InputImage {
            blob: Cow::Owned(blob),
            mime: Cow::Owned(mime.to_owned()),
        })
    }
}

/// The parts of a message `message_body` wrote.
#[derive(Deserialize)]
struct StoredMessage<'a> {
    #[serde(borrow)]
    content: Vec<PartBody<'a>>,
}

/// A user or developer message: `{"type":"message","role":...,"content":[...]}`. Without
/// images it is the exact item a request sends.
fn message_body(role: &str, parts: &[PartBody]) -> Box<RawValue> {
    #[derive(Serialize)]
    struct Message<'a> {
        r#type: &'static str,
        role: &'a str,
        content: &'a [PartBody<'a>],
    }
    raw(&Message {
        r#type: "message",
        role,
        content: parts,
    })
}

/// A tool result, `{"type":"function_call_output","call_id","namespace","name","output"}`, with
/// the call's id, namespace and name. A text-only output is a plain string, as lunR sends it.
fn output_body(
    call_id: &str,
    namespace: Option<&str>,
    name: &str,
    output: &[PartBody],
) -> Box<RawValue> {
    #[derive(Serialize)]
    struct Output<'a> {
        r#type: &'static str,
        call_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        namespace: Option<&'a str>,
        name: &'a str,
        output: OutputValue<'a>,
    }
    #[derive(Serialize)]
    #[serde(untagged)]
    enum OutputValue<'a> {
        Text(&'a str),
        Parts(&'a [PartBody<'a>]),
    }
    let output = match output {
        [] => OutputValue::Text(""),
        [PartBody::InputText { text }] => OutputValue::Text(text),
        parts => OutputValue::Parts(parts),
    };
    raw(&Output {
        r#type: "function_call_output",
        call_id,
        namespace,
        name,
        output,
    })
}

/// A text-only result of `call`.
fn result_record(call: &Call, text: &str) -> Record {
    Record::ToolResult(ToolResult {
        call_id: call.call_id.clone(),
        item: output_body(
            &call.call_id,
            call.namespace.as_deref(),
            &call.name,
            &[PartBody::text(text)],
        ),
        interrupted: false,
    })
}

/// A tool's output as its result record. Images go to the session's image folder.
fn output_record(call: &Call, output: &ToolOutput, writer: &mut LogWriter) -> io::Result<Record> {
    let mut parts = Vec::with_capacity(output.content.len());
    for content in &output.content {
        parts.push(match content {
            tools::Content::Text(text) => PartBody::text(text),
            tools::Content::Image { mime_type, data } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(io::Error::other)?;
                PartBody::image(writer, &bytes, mime_type)?
            }
        });
    }
    Ok(Record::ToolResult(ToolResult {
        call_id: call.call_id.clone(),
        item: output_body(&call.call_id, call.namespace.as_deref(), &call.name, &parts),
        interrupted: false,
    }))
}

/// The result loading gives a call the log holds no result for (`History::load`).
fn interrupted_result(call: &record::ToolCall) -> Box<RawValue> {
    let namespace = match responses::view(&call.item) {
        Ok(ItemView::FunctionCall { namespace, .. }) => namespace.map(Cow::into_owned),
        _ => None,
    };
    output_body(
        &call.call_id,
        namespace.as_deref(),
        &call.name,
        &[PartBody::text(record::INTERRUPTED)],
    )
}

/// The `prefix` record of a thread's first prompt.
fn prefix_body(settings: &Settings, system_prompt: &str, cache_key: &str) -> Box<RawValue> {
    let offered: Vec<StoredFunction> = TOOLS
        .iter()
        .filter(|tool| match settings.tools {
            ToolSet::All => true,
            ToolSet::ReadOnly => tool.read_only,
            ToolSet::None => false,
        })
        .map(|tool| StoredFunction {
            name: Cow::Borrowed(tool.name),
            description: Cow::Borrowed(tool.description),
            parameters: serde_json::from_str(tool.parameters).expect("tool schemas are JSON"),
        })
        .collect();
    let tools = match offered.is_empty() {
        true => Vec::new(),
        false => vec![StoredNamespace {
            name: Cow::Borrowed(NAMESPACE),
            description: Cow::Borrowed(NAMESPACE_DESCRIPTION),
            tools: offered,
        }],
    };
    raw(&PrefixBody {
        model: Cow::Borrowed(&settings.model),
        effort: settings.effort.as_deref().map(Cow::Borrowed),
        prompt_cache_key: Some(Cow::Borrowed(cache_key)),
        system_prompt: Cow::Borrowed(system_prompt),
        tools,
    })
}

/// Encodes the front of a turn's requests from the thread's `prefix` record and its current
/// model. While the thread keeps its first model, the top-level thinking level stays the
/// prefix's first one, so a level change keeps the cached front. Another model changes the
/// front anyway, and sends the current level, which the new model may need. A model without
/// levels sends none.
fn encode_front(prefix: &RawValue, want: &Settings) -> Result<Front, Failure> {
    let body: PrefixBody = serde_json::from_str(prefix.get())
        .map_err(|error| Failure::internal(format!("the thread's prefix is malformed: {error}")))?;
    let functions: Vec<Vec<Function>> = body
        .tools
        .iter()
        .map(|namespace| {
            namespace
                .tools
                .iter()
                .map(|function| Function {
                    name: &function.name,
                    description: &function.description,
                    parameters: function.parameters,
                })
                .collect()
        })
        .collect();
    let namespaces: Vec<Namespace> = body
        .tools
        .iter()
        .zip(&functions)
        .map(|(namespace, tools)| Namespace {
            name: &namespace.name,
            description: &namespace.description,
            tools,
        })
        .collect();
    let offered = body
        .tools
        .iter()
        .filter(|namespace| namespace.name == NAMESPACE)
        .flat_map(|namespace| &namespace.tools)
        .filter_map(|function| tools::find(&function.name))
        .collect();
    let bytes = responses::encode_prefix(&responses::Prefix {
        model: &want.model,
        effort: match want.model == body.model {
            true => want.effort.as_ref().and(body.effort.as_deref()),
            false => want.effort.as_deref(),
        },
        prompt_cache_key: body
            .prompt_cache_key
            .as_deref()
            .filter(|_| sends_cache_key(&want.model)),
        system_prompt: &body.system_prompt,
        tools: &namespaces,
    });
    Ok(Front { bytes, offered })
}

/// Whether a request on `model` sends `prompt_cache_key`: on GPT models before 5.6. From 5.6
/// on OpenAI routes by the prompt itself. Any other name sends none.
fn sends_cache_key(model: &str) -> bool {
    let Some(version) = model.strip_prefix("gpt-") else {
        return false;
    };
    let number = |text: &str| -> Option<u32> {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    let Some(major) = number(version) else {
        return false;
    };
    let rest = &version[major.to_string().len()..];
    let minor = rest.strip_prefix('.').and_then(number).unwrap_or(0);
    (major, minor) < (5, 6)
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn raw<T: Serialize + ?Sized>(value: &T) -> Box<RawValue> {
    serde_json::value::to_raw_value(value).expect("the value has only string keys")
}

fn lock(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(PoisonError::into_inner)
}

fn not_locked() -> io::Error {
    io::Error::other("the session log is not locked")
}

fn log_failure(error: io::Error) -> Failure {
    Failure::internal(format!("cannot write the session log: {error}"))
}

/// Runs file work on the blocking pool.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, session::Error> + Send + 'static,
) -> Result<T, Failure> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.map_err(Failure::from),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
