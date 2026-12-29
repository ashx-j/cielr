//! The engine where cielR runs the model loop itself: routes `chatgpt` and `openai` over the
//! Responses client. "The loop" and "Request and stream rules for
//! every Responses route" in `reference/native-routes.md` are its specification.
//!
//! How a thread's history becomes a request (`bodies`):
//!
//! - The log's `prefix` record holds the system prompt, the tool list, and the thread's first
//!   model, thinking level and cache key (`PrefixBody`). Each turn encodes the front of its
//!   requests from it with the current model, so a resume sends the same bytes, also after an
//!   instruction file changed on disk.
//! - Every later record that is a request item holds the item's JSON, the bytes the request
//!   sends: the provider's items as it sent them, and cielR's own messages and tool results as
//!   cielR wrote them. Memory holds only its place in the log (`LogItem`), and a request reads it
//!   from there as it is written. An item with images holds the names of its image files, and
//!   becomes an `InputItem` that reads each file as the request is written.
//! - A request's new input (the prompt, steering messages, the environment item) goes into the
//!   log only once the model answered it: when its response finished, or failed or was
//!   interrupted after the model began an item. A prompt the model never answered leaves no trace
//!   but the end of a turn the client saw, so it is not kept. Once a later prompt came, the ones
//!   before it have to be answered, so the new input is written while the response still streams
//!   (`Turn::owes_answer`).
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
//! MCP tools (`mcp::toolbox`): a turn lists the servers' tools before its first request. The
//! ones there at the thread's first prompt go into the prefix, in a namespace next to cielR's
//! own. Any later one goes into the history as an `additional_tools` item where it was found, a
//! `tools_offered` record, so the front of the requests stays the same. The user's own servers
//! add only `find_tools` to the front, and the tools a search finds come later.
//!
//! Compaction ("Compaction" in `reference/native-routes.md`, `compact` for the work and
//! `engine::compaction` for its decisions): `Turn::make_room` decides before each request, and
//! again when the provider refuses it as too large. It compacts at most once for each, and only
//! the provider's refusal can end the turn. What earlier tries did is in `recovery` records.
//! `/compact` runs a turn that only compacts. The summary request goes out first, and only a
//! written `compaction` record replaces the history, so a failure leaves the old one.
//!
//! Background commands (`tools::background`, and `engine::background` for what the log says of
//! them): each exit goes into the log as a `background_exit` record with `told: false` as soon as
//! it is seen. `Turn::stage_exits` puts a notice of the untold ones into the new input of each
//! request, with a `told: true` record for each. So the notice and those records enter the log
//! together, once the model answered. A `bash_output` or `bash_stop` result that says how a
//! command ended is logged with such a record instead, and no notice follows.
//!
//! Every log operation runs on the blocking pool (`NativeThread::with_log`), with the history
//! and its writer behind a mutex, so a turn that is dropped midway never loses them. They run
//! one at a time in the order they were asked for, also when their caller was dropped, so a
//! dropped turn's last write ends before the next turn reads the history.
//!
//! The prefix stays in the log too. `Turn::catch_up` reads it at the start of each turn, and the turn
//! drops it once it has the front. `PrefixStart` is what memory keeps of it.

mod bodies;
mod change;
mod compact;
mod images;
mod replay;
mod review;

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell, RefMut};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::{pending, poll_fn};
use std::io;
use std::mem;
use std::num::NonZeroU64;
use std::ops::ControlFlow;
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

use self::bodies::{
    ConfigBody, Front, Items, PartBody, PrefixBody, StoredMessage, encode_front, extension,
    interrupted_result, logged_offers, message_body, output_record, prefix_body, result_record,
    stored_offers, tools_offered,
};
use self::compact::{Fit, Room};
use super::changed::{Changes, Granted, Writes};
use super::log::{
    self, blocking, held_blocks, hold, lock, log_failure, not_synced, ordered, read_failure,
    reading,
};
use super::{
    AFTER_PLAN, Ended, Engine, Event, Failure, NewThread, Part, Permission, Prompt, Settings, Sink,
    Steer, Stop, Thread, ToolCall, ToolSet, background, compaction, lands_in, new_id, of_route,
    on_heap, restore,
};
use crate::acp::ErrorClass;
use crate::approvals::{self, Mode, Owner, Rejections, ReviewModel, Target, Verdict};
use crate::http::{self, Ahead};
use crate::limits::{
    ANTHROPIC_PAUSES_MAX, MODEL_PAID_RESENDS, STEERING_QUEUE_MAX_BYTES, STEERING_QUEUE_MAX_MESSAGES,
};
use crate::mcp;
use crate::mcp::client::HttpClients;
use crate::mcp::toolbox::{self, Found, Offers, Servers, Toolbox};
use crate::model::catalog::{sent_level, takes_level};
use crate::model::responses::{
    self, Client, Finished, ItemView, Request, Status, StreamEvent, Timing,
};
use crate::model::{Api, Credentials, Stored};
use crate::prompt::environment::environment;
use crate::prompt::instructions::Homes;
use crate::prompt::repeats::{Dropped, Latest};
use crate::prompt::{self, SystemPrompt};
use crate::session::fork::{self, ForkCopy};
use crate::session::history::{self, unreadable};
use crate::session::record::{
    self, Header, Held, LOG_VERSION, LogItem, Record, Rejection, Subject, TurnEnd,
};
use crate::session::{self, Paths};
use crate::tasks;
use crate::tools::background::Exit;
use crate::tools::user;
use crate::tools::{
    self, Background, CancelSignal, Content, Input, Lane, MOVED, Scheduler, Tool, ToolContext,
    ToolId, ToolOutput,
};
use crate::unread;

/// The namespace of cielR's own tools. MCP tools have the toolbox's.
const NAMESPACE: &str = "cielr";
const NAMESPACE_DESCRIPTION: &str = "cielR's own tools.";

/// The result of a call whose permission request the user cancelled.
const CANCELLED: &str = "Cancelled by the user.";

/// A native thread's history keeps of each request item its place in the log.
pub(super) type History = history::History<LogItem>;
pub(super) type Entry = record::Entry<LogItem>;
type Log = log::Log<LogItem>;

/// What a block says when the review's log line could not be written.
const UNLOGGED_REVIEW: &str = "cielR could not write the review to the session log.";

/// What a block says when the calls and words a review shows could not be read.
const UNREADABLE_LOG: &str = "cielR could not read the session log.";

/// What a block says when a changed file the review showed is not the same after it.
const CHANGED_MEANWHILE: &str = "A file the agent changed was changed again during the review.";

/// Where the engine keeps its sessions and which provider it talks to.
pub struct Config {
    /// cielR's folder (`identity::home`). Sessions live in its `sessions/`.
    pub home: PathBuf,
    /// Where the global instruction file is looked up.
    pub homes: Homes,
    /// The route it serves. Each new thread's header names it.
    pub api: Api,
    /// The API's endpoint: `responses::URL` outside tests.
    pub url: String,
    pub timing: Timing,
}

/// The native engine of one process. Its threads share its HTTP client and its tool scheduler.
pub struct Native<C> {
    shared: Rc<Shared<C>>,
}

/// Gives the credentials of one sign-in registration. See `Native::new`.
type CredentialsFor<C> = Box<dyn Fn(Option<&str>) -> C>;

struct Shared<C> {
    config: Config,
    http: http::Client,
    mcp: HttpClients,
    credentials: CredentialsFor<C>,
    scheduler: Scheduler,
    t3_code: Cell<bool>,
}

impl<C: Credentials> Native<C> {
    /// `http` is the process's one client (`responses::http_client`). `credentials` gives the
    /// token source of one sign-in registration, `None` on a route without registrations. Each
    /// thread asks for its own registration's, so it keeps the account it was made under after
    /// another one becomes current.
    pub fn new(
        config: Config,
        http: http::Client,
        credentials: impl Fn(Option<&str>) -> C + 'static,
    ) -> Native<C> {
        Native {
            shared: Rc::new(Shared {
                config,
                http,
                mcp: HttpClients::default(),
                credentials: Box::new(credentials),
                scheduler: Scheduler::default(),
                t3_code: Cell::default(),
            }),
        }
    }

    fn open(&self, opened: Opened) -> NativeThread<C> {
        let Opened {
            history,
            want,
            logged,
            last,
        } = opened;
        let header = history.header();
        let credentials = (self.shared.credentials)(header.registration.as_deref());
        let config = &self.shared.config;
        let client = Client::new(
            self.shared.http.clone(),
            &config.url,
            credentials,
            config.timing,
        )
        .on(config.api)
        .for_session(header.cache_session());
        let paths = history.paths().clone();
        let cwd = PathBuf::from(&header.cwd);
        let latest = held_blocks(&history);
        NativeThread {
            shared: self.shared.clone(),
            client,
            context: ToolContext {
                cwd,
                output_dir: paths.out(),
                commands: tools::background::Commands::new(self.shared.t3_code.get()),
                parent_output_dirs: history.parent_outputs().to_vec(),
            },
            paths,
            mcp: Toolbox::new(self.shared.mcp.clone(), mcp::client::Timing::default())
                .on(config.api),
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
            #[cfg(test)]
            held_read: Cell::default(),
            resumed: Cell::default(),
            told_replaced: Cell::default(),
            logging_exits: tokio::sync::Mutex::new(()),
            synced: OnceCell::new(),
            wakes: background::Wakes::default(),
            state: RefCell::new(State {
                want,
                changes: 1,
                changes_logged: 0,
                logged,
                latest,
                rejections: Rejections::default(),
                rejection_generation: 0,
                used: last.used,
                used_seq: last.used_seq,
                turn: None,
                writes: Writes::default(),
            }),
            turn_ended: Notify::new(),
            steered: Notify::new(),
            warming: RefCell::new(None),
        }
    }
}

impl<C: Credentials> Engine for Native<C> {
    type Thread = NativeThread<C>;

    fn set_t3_code(&self) {
        self.shared.t3_code.set(true);
    }

    async fn create(&self, thread: NewThread) -> Result<NativeThread<C>, Failure> {
        let (thread, ()) = self.create_planned(|| (Some(thread), ())).await?;
        Ok(thread.expect("the plan names a thread"))
    }

    /// In 1 trip to the blocking pool, since a new process has no thread there yet, and a second
    /// trip right after the first one starts another.
    async fn create_planned<R: Send + 'static>(
        &self,
        plan: impl FnOnce() -> (Option<NewThread>, R) + Send + 'static,
    ) -> Result<(Option<NativeThread<C>>, R), Failure> {
        let (home, api) = (self.shared.config.home.clone(), self.shared.config.api);
        let (created, read) = blocking(move || {
            let (thread, read) = plan();
            let Some(thread) = thread else {
                return Ok((None, read));
            };
            let header = Header {
                version: LOG_VERSION,
                session_id: thread.id,
                cwd: thread.cwd,
                route: api.route().id().to_owned(),
                registration: thread.registration,
                parent: None,
                cache_session: None,
            };
            let history = History::create(&home, header, interrupted_result)?;
            let opened = Opened::read(history, api, |_| thread.settings)?;
            Ok((Some(opened), read))
        })
        .await?;
        Ok((created.map(|opened| self.open(opened)), read))
    }

    async fn resume(&self, id: &str, fallback: Settings) -> Result<NativeThread<C>, Failure> {
        let (home, id) = (self.shared.config.home.clone(), id.to_owned());
        let api = self.shared.config.api;
        let opened = blocking(move || {
            of_route(
                &history::read_header(&home, &id)?,
                api.route().id(),
                "resume",
            )?;
            let history = History::load(&home, &id, interrupted_result)?;
            Opened::read(history, api, |logged| match logged.model.clone() {
                Some(model) => Settings {
                    model,
                    effort: logged.effort.clone(),
                    tools: fallback.tools,
                    mode: logged.mode,
                },
                None => fallback,
            })
        })
        .await?;
        Ok(self.open(opened))
    }

    async fn fork(
        &self,
        source: &str,
        turn: Option<&str>,
        thread: NewThread,
    ) -> Result<NativeThread<C>, Failure> {
        let config = &self.shared.config;
        let (home, homes) = (config.home.clone(), config.homes.clone());
        let t3_code = self.shared.t3_code.get();
        let (api, source, turn) = (config.api, source.to_owned(), turn.map(str::to_owned));
        let NewThread {
            id,
            cwd,
            registration,
            settings,
        } = thread;
        let opened = blocking(move || {
            let from = history::read_header(&home, &source)?;
            of_route(&from, api.route().id(), "fork")?;
            let header = Header {
                version: LOG_VERSION,
                session_id: id.clone(),
                cwd,
                route: api.route().id().to_owned(),
                cache_session: Some(from.cache_session().to_owned()),
                // The copied reasoning items belong to the source's account.
                registration: from.registration.or(registration),
                parent: Some(source.clone()),
            };
            let history = fork::fork(
                &home,
                &source,
                header,
                turn.as_deref(),
                ForkCopy::History,
                interrupted_result,
            )?;
            let records = fork_records(&history, settings.mode, &homes, t3_code);
            let history = fork::finish(&home, history, records)?;
            Opened::read(history, api, |logged| match logged.model.clone() {
                Some(model) => Settings {
                    model,
                    effort: logged.effort.clone(),
                    ..settings
                },
                None => settings,
            })
            .inspect_err(|_| fork::undo(&home, &id))
        })
        .await?;
        Ok(self.open(opened))
    }
}

/// A history to open a thread on, and what the thread starts with, read on the blocking pool.
struct Opened {
    history: History,
    want: Settings,
    logged: Logged,
    last: LastUsed,
}

impl Opened {
    fn read(
        history: History,
        api: Api,
        want: impl FnOnce(&Logged) -> Settings,
    ) -> Result<Opened, session::Error> {
        let failed = |error| unreadable(&history.paths().log(), &error);
        let logged = Logged::read(&history, None).map_err(failed)?;
        let mut want = want(&logged);
        want.effort = want.effort.as_deref().map(sent_level).map(str::to_owned);
        let last = LastUsed::read(&history, &want, api).map_err(failed)?;
        Ok(Opened {
            history,
            want,
            logged,
            last,
        })
    }
}

/// One thread on a native route.
pub struct NativeThread<C> {
    shared: Rc<Shared<C>>,
    /// Bound to the thread's own registration.
    client: Client<C>,
    paths: Paths,
    pub(super) context: ToolContext,
    /// Holds the tools the log says the thread was offered from the first turn on (`Turn::catch_up`).
    mcp: Toolbox,
    log: Arc<Mutex<Log>>,
    /// Held by each log operation from before it starts until it ends (`with_log`).
    log_order: Arc<tokio::sync::Mutex<()>>,
    /// The next read of `read_after` waits until its sender is dropped.
    #[cfg(test)]
    held_read: Cell<Option<std::sync::mpsc::Receiver<()>>>,
    /// `Thread::resumed` was called since the last turn began.
    resumed: Cell<bool>,
    /// The user was told that something else replaced the log.
    told_replaced: Cell<bool>,
    /// Held while exits are logged, so 2 callers do not log the same one.
    logging_exits: tokio::sync::Mutex<()>,
    /// How the last sync of `close` went, once it ended.
    synced: OnceCell<Result<(), Failure>>,
    pub(super) wakes: background::Wakes,
    state: RefCell<State>,
    /// Signalled when the running turn's slot is freed.
    turn_ended: Notify,
    /// Signalled when a prompt joined the running turn's queue.
    steered: Notify,
    /// The connection `prewarm` opens. The next request waits for it, so it reuses it.
    warming: RefCell<Option<tokio::task::JoinHandle<()>>>,
}

struct State {
    /// The settings the next turn and request use.
    want: Settings,
    /// How often `want` changed, or differed from the log when a turn read it.
    changes: u64,
    /// `changes` when `log_settings` last logged all of `want`.
    changes_logged: u64,
    /// The settings the log says the thread uses. A turn appends what differs from `want`.
    logged: Logged,
    /// The latest instruction block of each name in the kept messages, from `Held` records.
    latest: Latest,
    /// From the `Rejection` records.
    rejections: Rejections,
    rejection_generation: u64,
    /// The tokens in the context window after the last model request.
    used: u64,
    /// The sequence number of the last record `used` counts. Compaction estimates the records
    /// after it.
    used_seq: u64,
    turn: Option<Running>,
    writes: Writes,
}

impl State {
    /// `want`, to change it.
    fn want_mut(&mut self) -> &mut Settings {
        self.changes += 1;
        &mut self.want
    }

    /// The settings of the running turn's requests. A model picked during the turn waits for
    /// the next one, and so does its thinking level, which this turn's model may not offer.
    fn turn_settings(&self) -> Settings {
        let turn = self.turn.as_ref().expect("a running turn has its slot");
        match turn.settings.model == self.want.model {
            true => self.want.clone(),
            false => turn.settings.clone(),
        }
    }
}

/// The running turn, as `steer` and `interrupt` reach it.
struct Running {
    /// The contract's turn id.
    id: String,
    /// What the thread was set to when the turn started, with the level of its last request.
    settings: Settings,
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
    prefix: Option<PrefixStart>,
    model: Option<String>,
    effort: Option<String>,
    /// `Ask` until a `config` record says otherwise.
    mode: Mode,
    /// All files left out of the system prompt that the user was told of.
    told_not_loaded: Vec<String>,
}

/// What `Logged` takes of a `PrefixBody`. The rest is long, so it stays in the log.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrefixStart {
    /// `LogItem::sum` of the prefix, which tells whether the history still has that one.
    #[serde(skip)]
    sum: u64,
    model: String,
    effort: Option<String>,
    /// The files left out of the system prompt.
    #[serde(default)]
    not_loaded: Vec<String>,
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
            mode,
            ..ConfigBody::default()
        });
        Some(Record::Config(body))
    }

    /// The notice of files left out of the system prompt that the user was not told of, and the
    /// `config` record of all they were told of. Marks them told.
    fn not_loaded_notice(&mut self) -> Option<(&'static str, String, Record)> {
        let not_loaded = &self.prefix.as_ref()?.not_loaded;
        let (title, description) =
            prompt::not_loaded_notice(not_loaded, &mut self.told_not_loaded)?;
        Some((title, description, self.told_record()?))
    }

    fn told_record(&self) -> Option<Record> {
        let told_not_loaded = self.told_not_loaded.clone();
        (!told_not_loaded.is_empty()).then(|| {
            Record::Config(raw(&ConfigBody {
                told_not_loaded,
                ..ConfigBody::default()
            }))
        })
    }

    /// The `configuration_update` item of a thinking level `want` changed, and marks it
    /// logged.
    fn effort_record(&mut self, want: &Settings) -> Option<Record> {
        let effort =
            (want.effort.as_ref()).filter(|effort| self.effort.as_ref() != Some(effort))?;
        self.effort = Some(effort.clone());
        Some(Record::Config(responses::configuration_update(effort)))
    }

    /// The records of everything `want` changed, and marks it logged.
    fn changes(&mut self, want: &Settings) -> Vec<Record> {
        [self.config_record(want), self.effort_record(want)]
            .into_iter()
            .flatten()
            .collect()
    }

    /// `want` with only its mode changed, for a running turn, which logs the others itself.
    fn mode_only(&self, want: &Settings) -> Settings {
        Settings {
            model: self.model.clone().unwrap_or_else(|| want.model.clone()),
            effort: self.effort.clone(),
            ..want.clone()
        }
    }

    /// `known` is the start of the prefix the thread had last. Another one comes from the log.
    fn read(history: &History, known: Option<PrefixStart>) -> io::Result<Logged> {
        let sum = history.prefix().map(|prefix| prefix.sum);
        let prefix = match known.filter(|known| Some(known.sum) == sum) {
            None => history.read_prefix()?.and_then(|json| {
                let start = serde_json::from_str::<PrefixStart>(json.get()).ok()?;
                Some(PrefixStart { sum: sum?, ..start })
            }),
            known => known,
        };
        let mut logged = Logged::default();
        for entry in history.entries() {
            match &entry.record {
                // The latest one sets all that an earlier one did.
                Record::Prefix(_) => {
                    if let Some(prefix) = &prefix {
                        logged.model = Some(prefix.model.clone());
                        logged.effort = prefix.effort.clone();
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
                        if !config.told_not_loaded.is_empty() {
                            logged.told_not_loaded = config.told_not_loaded;
                        }
                    }
                }
                _ => {}
            }
        }
        logged.prefix = prefix;
        Ok(logged)
    }
}

/// The context size a history's last `turn_end` with one gives, or an estimate of the whole
/// history, as after a first turn that was interrupted or a crash after a compaction.
struct LastUsed {
    /// The sequence number of the last `turn_end`, or of the compaction that starts the history,
    /// or 0.
    at: u64,
    used: u64,
    /// The last record `used` counts.
    used_seq: u64,
}

impl LastUsed {
    fn read(history: &History, want: &Settings, api: Api) -> io::Result<LastUsed> {
        match LastUsed::reported(history) {
            Some(reported) => Ok(reported),
            None => LastUsed::estimated(history, want, api),
        }
    }

    fn reported(history: &History) -> Option<LastUsed> {
        history.entries().iter().rev().find_map(|entry| {
            let Record::TurnEnd(end) = &entry.record else {
                return None;
            };
            // 0 is a turn that ended before its first answer.
            end.used.filter(|used| *used > 0).map(|used| LastUsed {
                at: entry.seq,
                used,
                used_seq: end.used_seq.unwrap_or(entry.seq),
            })
        })
    }

    /// Where the history ends that a missing report is about, for `at`.
    fn end(history: &History) -> u64 {
        let last = (history.entries().iter().rev())
            .find(|entry| matches!(entry.record, Record::TurnEnd(_) | Record::Compaction(_)));
        last.map_or(0, |entry| entry.seq)
    }

    /// Reads the prefix from the log.
    fn estimated(history: &History, want: &Settings, api: Api) -> io::Result<LastUsed> {
        let prefix = history.read_prefix()?;
        let front = prefix.and_then(|prefix| encode_front(&prefix, want, None, api).ok());
        Ok(LastUsed {
            at: LastUsed::end(history),
            used: front.map_or(0, |front| compact::estimated(history, &front)),
            used_seq: last_seq(history),
        })
    }
}

/// What a fork appends to the history it copied: its own mode where the source's differs, and,
/// for each background command that ran in the source, that it does not run here, and, in a cwd
/// other than the one that history is about, a prefix with the system prompt read there and the
/// environment item. The rebuilt prefix starts from the source's current model and thinking
/// level and the fork's own cache key, since the parent's cached front no longer matches.
fn fork_records(
    history: &History,
    mode: Mode,
    homes: &Homes,
    t3_code: bool,
) -> Result<Vec<Record>, session::Error> {
    let unreadable =
        |error| session::Error::Missing(format!("cannot read the source's session log: {error}"));
    let logged = Logged::read(history, None).map_err(unreadable)?;
    let mut records = background::forked(history.entries());
    let header = history.header();
    if environment_cwd(history).map_err(unreadable)?.as_deref() != Some(&*header.cwd)
        && let Some(prefix) = history.read_prefix().map_err(unreadable)?
    {
        let mut body: PrefixBody = serde_json::from_str(prefix.get()).map_err(|error| {
            session::Error::Missing(format!("the source's prefix is malformed: {error}"))
        })?;
        let cwd = Path::new(&header.cwd);
        let prompt = SystemPrompt::read(cwd, homes).for_client(t3_code);
        body.system_prompt = Cow::Borrowed(prompt.as_str());
        body.not_loaded = prompt.not_loaded().to_vec();
        body.prompt_cache_key = Some(Cow::Borrowed(&header.session_id));
        if let Some(model) = &logged.model {
            body.model = Cow::Borrowed(model);
        }
        body.effort = logged.effort.as_deref().map(Cow::Borrowed);
        records.push(Record::Prefix(raw(&body)));
        // Without a message yet, the first prompt adds the item after itself.
        if (history.entries().iter()).any(|entry| matches!(entry.record, Record::User(_))) {
            let text = environment(cwd, tools::shell(), SystemTime::now());
            records.push(Record::User(message_body(
                "developer",
                &[PartBody::text(&text)],
            )));
        }
    }
    if logged.mode != mode {
        records.push(Record::Config(raw(&ConfigBody {
            mode: Some(mode),
            ..ConfigBody::default()
        })));
    }
    Ok(records)
}

/// The cwd the last environment item of `history` names, which is the one its prefix was made in.
/// The source's own cwd may be another one: a fork's history starts with its parent's turns.
fn environment_cwd(history: &History) -> io::Result<Option<String>> {
    let item = (history.entries().iter().rev()).find_map(|entry| match &entry.record {
        Record::User(item) if item.environment => Some(item),
        _ => None,
    });
    let Some(item) = item else {
        return Ok(None);
    };
    let body = history.read(item)?;
    let message = serde_json::from_str::<StoredMessage>(body.get());
    Ok(message.ok().and_then(|message| {
        let Some(PartBody::InputText { text }) = message.content.first() else {
            return None;
        };
        let cwd = text.lines().find_map(|line| line.strip_prefix("cwd: "));
        cwd.map(str::to_owned)
    }))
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
        ordered(&self.log, &self.log_order, work).await
    }

    /// Runs `write` on the log like `with_log`, and after it `read` on a copy of the history, in the same
    /// job. Gives what `write` gave and the wait for `read`, which the caller can give up: a disk
    /// that hangs in `read` holds up nothing else that needs the log.
    async fn read_after<W: Send + 'static, E: Send + 'static, R: Send + 'static>(
        &self,
        read: impl FnOnce(&History) -> io::Result<R> + Send + 'static,
        write: impl FnOnce(&mut Log) -> Result<W, E> + Send + 'static,
    ) -> Result<(W, impl Future<Output = Result<R, Failure>>), E> {
        let order = self.log_order.clone().lock_owned().await;
        let log = self.log.clone();
        let (sender, written) = oneshot::channel();
        #[cfg(test)]
        let held = self.held_read.take();
        let reading = tasks::spawn_blocking(move || {
            let (written, history) = {
                let _order = order;
                let log = &mut *lock(&log);
                (write(log), log.history.clone())
            };
            let is_written = written.is_ok();
            let _ = sender.send(written);
            #[cfg(test)]
            let _ = held.map(|held| held.recv());
            is_written.then(|| read(&history))
        });
        let written = written.await.expect("the job sends what it wrote")?;
        let read = async {
            let read = reading
                .await
                .unwrap_or_else(|error| resume_unwind(error.into_panic()));
            read.expect("the write worked").map_err(read_failure)
        };
        Ok((written, read))
    }

    /// What `read` reads from the log. It works on a copy of the history, so a disk that hangs holds
    /// up nothing else that needs the log, and after `Client::in_time` the caller fails.
    async fn read_log<R: Send + 'static>(
        &self,
        read: impl FnOnce(&History) -> io::Result<R> + Send + 'static,
    ) -> Result<R, Failure> {
        let log = self.paths.log();
        let named = move |error| io::Error::other(format!("{}: {error}", log.display()));
        let read = async {
            let history = {
                let _order = self.log_order.lock().await;
                lock(&self.log).history.clone()
            };
            reading(move || read(&history).map_err(named)).await
        };
        self.client.in_time(read).await?
    }

    /// Takes the session lock at the thread's first prompt. Reads the logged settings, held
    /// blocks and rejections again, because the lock reloads a log another process appended to
    /// since it was read. The same goes for `used`, when the log holds a newer one. Gives whether
    /// the thread writes to a log that something else replaced, and whether `estimate_used` still has
    /// to set `used`.
    async fn lock_log(&self) -> Result<(bool, bool), Failure> {
        let known = self.state.borrow().logged.prefix.clone();
        let generation = self.state.borrow().rejection_generation;
        let resumed = self.resumed.take();
        let (logged, latest, rejections, reported, end, replaced) = self
            .with_log(move |log| {
                if resumed {
                    log.read_again()?;
                }
                log.lock()?;
                let history = &log.history;
                Ok::<_, Failure>((
                    Logged::read(history, known).map_err(read_failure)?,
                    held_blocks(history),
                    (generation != log.generation)
                        .then(|| (log.generation, Rejections::read(history.entries()))),
                    LastUsed::reported(history),
                    LastUsed::end(history),
                    (log.writer.as_ref()).is_some_and(|writer| history.is_replaced(writer)),
                ))
            })
            .await?;
        let state = &mut *self.state.borrow_mut();
        if !logged.clone().changes(&state.want).is_empty() {
            state.changes += 1;
        }
        state.logged = logged;
        state.latest = latest;
        if let Some((generation, rejections)) = rejections {
            state.rejection_generation = generation;
            state.rejections = rejections;
        }
        let is_estimate = reported.is_none() && end > state.used_seq;
        if let Some(last) = reported.filter(|last| last.at > state.used_seq) {
            (state.used, state.used_seq) = (last.used, last.used_seq);
        }
        Ok((replaced, is_estimate))
    }

    /// Sets `used` for a history whose log reports none.
    async fn estimate_used(&self) -> Result<(), Failure> {
        let (want, api) = (self.settings(), self.shared.config.api);
        let read = move |history: &History| LastUsed::estimated(history, &want, api);
        let last = self.read_log(read).await?;
        let state = &mut *self.state.borrow_mut();
        (state.used, state.used_seq) = (last.used, last.used_seq);
        Ok(())
    }

    /// Starts to read the system prompt, whose files a thread offered no tools does without, and
    /// then the environment item's text. The prompt comes before the text does.
    fn read_front(
        &self,
        tools: ToolSet,
    ) -> (
        oneshot::Receiver<SystemPrompt>,
        impl Future<Output = String>,
    ) {
        let (cwd, homes) = (self.context.cwd.clone(), self.shared.config.homes.clone());
        let t3_code = self.context.commands.t3_code();
        let (sender, prompt) = oneshot::channel();
        let text = tasks::spawn_blocking(move || {
            let _ = sender.send(match tools {
                ToolSet::None => SystemPrompt::plain(),
                ToolSet::All | ToolSet::ReadOnly => {
                    SystemPrompt::read(&cwd, &homes).for_client(t3_code)
                }
            });
            environment(&cwd, tools::shell(), SystemTime::now())
        });
        let text = async {
            text.await
                .unwrap_or_else(|error| resume_unwind(error.into_panic()))
        };
        (prompt, text)
    }

    /// Opens the connection of a turn's first request, if there is none yet and `prewarm` opens
    /// none. A sign-in that needs a refresh gets one too, because the refresh talks to another
    /// server and takes longer. The turn closes it when the refresh fails.
    fn open_ahead(&self) -> Option<Ahead> {
        let warming = matches!(&*self.warming.borrow(), Some(task) if !task.is_finished());
        let url = self.client.url()?;
        if warming || self.shared.http.is_connected(url) {
            return None;
        }
        let read = self.client.stored_sign_in();
        (self.shared.http).open_ahead(url.clone(), move || read().is_some())
    }

    /// The MCP tool a call names, if the thread is offered it.
    fn found(&self, call: &Call) -> Option<Found> {
        self.mcp.find(call.namespace.as_deref()?, &call.name)
    }

    /// Writes the exits of background commands the log does not hold yet, and those that come
    /// meanwhile, because the caller then tells of every command that ended.
    async fn log_exits(&self) -> Result<(), Failure> {
        let _alone = self.logging_exits.lock().await;
        let commands = &self.context.commands;
        loop {
            let exits = commands.unlogged();
            if exits.is_empty() {
                return Ok(());
            }
            let ids: Vec<String> = exits.iter().map(|exit| exit.command_id.clone()).collect();
            let records = exits.into_iter().map(Record::BackgroundExit).collect();
            self.with_log(move |log| log.append(records, true))
                .await
                .map_err(log_failure)?;
            commands.logged(&ids);
        }
    }

    /// Stops the background commands and logs their exits. A resume takes a command without a
    /// logged exit for lost, and says so.
    async fn end_commands(&self) -> Result<(), Failure> {
        self.context.commands.stop_all().await;
        self.log_exits().await
    }

    /// Runs one turn of `work`: a prompt's, a wake's, or a compaction's, which takes no steering
    /// and waits for a running turn to end.
    async fn run_turn(&self, work: Work<'_>, sink: &impl Sink) -> Ended {
        let id = new_id();
        let steerable = !matches!(work, Work::Compact(_));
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
                            settings: state.want.clone(),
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
        let wakes = matches!(work, Work::Wake);
        let turn = Turn {
            thread: self,
            id,
            cancel,
            sink,
            pending: RefCell::new(Vec::new()),
            answered: Cell::new(false),
            wrote: Cell::new(false),
            shown: Cell::new(false),
            ended: Cell::new(None),
            proposed: Cell::new(false),
            calls: Cell::new(0),
            failed: RefCell::new(None),
            closed: Cell::new(false),
        };
        turn.emit(Event::TurnStarted { turn_id: &turn.id });
        let work = async {
            match work {
                Work::Prompt(prompt) => {
                    self.wakes.reset();
                    turn.run(Some(prompt), None).await
                }
                Work::Wake => turn.run(None, self.wakes.begin()).await,
                Work::Compact(instructions) => {
                    self.wakes.reset();
                    turn.run_compact(instructions).await
                }
            }
        };
        let stop = tokio::select! {
            stop = work => stop,
            never = turn.follow_exits() => match never {},
        };
        if wakes && stop.is_err() {
            // The client reads why in the marker that ends the turn.
            turn.shown.set(true);
        }
        if !matches!(stop, Ok(stop) if stop != Stop::Cancelled) {
            self.context.commands.quiet();
        }
        // Ended, failed or interrupted: a steer from here on starts a new turn.
        if let Some(running) = &mut self.state.borrow_mut().turn {
            running.open = false;
        }
        let committed = if turn.answered.get() {
            turn.commit(Vec::new(), false, None).await
        } else {
            turn.drop_pending().await;
            Ok(())
        };
        let ended = turn.end().await;
        let result = committed.and(stop).and_then(|stop| ended.map(|()| stop));
        sink.ended(result.as_ref().copied());
        drop(running);
        // A model or level change made during the turn is logged only once the turn is over.
        let _ = self.log_settings().await;
        Ended {
            result,
            turn_id: Some(turn.id),
        }
    }

    #[cfg(test)]
    pub fn fail_next_sync(&self) {
        let mut log = lock(&self.log);
        log.writer.as_mut().expect("a turn ran").fail_next_sync();
    }

    #[cfg(test)]
    pub fn unsynced(&self) -> u64 {
        let log = lock(&self.log);
        log.writer.as_ref().expect("a turn ran").unsynced()
    }

    /// Makes the next read of `read_after` hang until the returned sender is dropped.
    #[cfg(test)]
    pub(super) fn hold_read(&self) -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel();
        self.held_read.set(Some(held));
        release
    }

    /// Keeps every work on the log waiting until the returned guard is dropped.
    #[cfg(test)]
    pub(super) fn hold_log(&self) -> tokio::sync::OwnedMutexGuard<()> {
        let order = self.log_order.clone();
        order.try_lock_owned().expect("nothing uses the log")
    }

    #[cfg(all(test, unix))]
    pub(super) fn has_session_lock(&self) -> bool {
        lock(&self.log).writer.is_some()
    }

    /// Reads the log again in the middle of a turn, which no turn does.
    #[cfg(all(test, unix))]
    pub(super) fn read_log_again(&self) {
        lock(&self.log).read_again().expect("the log reads");
    }

    #[cfg(test)]
    pub(super) fn tear_next_append(&self) {
        lock(&self.log).writer().unwrap().tear_next = true;
    }

    /// Makes every log write after the next `writes` fail, the way a full disk does.
    #[cfg(test)]
    pub(super) fn break_log_after(&self, writes: usize) {
        lock(&self.log)
            .writer
            .as_mut()
            .expect("the turn took the session lock")
            .break_after(writes);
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
            return Err(Steer::NoTurn(Box::new(prompt)));
        };
        let size = prompt.size();
        if turn.queue.len() >= STEERING_QUEUE_MAX_MESSAGES
            || turn.queued_bytes + size > STEERING_QUEUE_MAX_BYTES
        {
            return Err(Steer::queue_full());
        }
        turn.queued_bytes += size;
        turn.queue.push_back(prompt);
        self.wakes.reset();
        self.steered.notify_waiters();
        Ok(turn.id.clone())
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

    fn set_model(&self, model: &str) {
        self.state.borrow_mut().want_mut().model = model.to_owned();
    }

    fn set_effort(&self, effort: Option<&str>) {
        self.state.borrow_mut().want_mut().effort = effort.map(sent_level).map(str::to_owned);
    }

    fn set_mode(&self, mode: Mode) {
        self.state.borrow_mut().want_mut().mode = mode;
    }

    fn resumed(&self) {
        self.resumed.set(true);
    }

    fn set_mcp_servers(&self, servers: Servers) {
        self.mcp.activate(servers);
        self.mcp.use_folders(mcp::user::Folders {
            home: self.shared.config.home.clone(),
            cwd: self.context.cwd.clone(),
        });
    }

    async fn log_settings(&self) -> Result<(), Failure> {
        let changes = {
            let state = self.state.borrow();
            if state.changes == state.changes_logged {
                return Ok(());
            }
            state.changes
        };
        // Without a prefix there is nothing to log. While no log operation runs, a look at the
        // history does not wait.
        if let Ok(_alone) = self.log_order.try_lock()
            && lock(&self.log).history.prefix().is_none()
        {
            return Ok(());
        }
        let (want, known, in_turn) = {
            let state = self.state.borrow();
            let known = state.logged.prefix.clone();
            (state.want.clone(), known, state.turn.is_some())
        };
        let changed = move |history: &History| {
            let mut logged = Logged::read(history, known.clone())?;
            let changes = match in_turn {
                true => logged.changes(&logged.mode_only(&want)),
                false => logged.changes(&want),
            };
            Ok::<_, io::Error>((logged, changes))
        };
        let logged = self
            .with_log(move |log| {
                if log.history.prefix().is_none() {
                    return Ok(None);
                }
                let (mut logged, mut changes) = changed(&log.history)?;
                if !changes.is_empty() && log.writer.is_none() {
                    log.lock()?;
                    (logged, changes) = changed(&log.history)?;
                }
                if !changes.is_empty() {
                    log.append(changes, true)?;
                }
                Ok::<_, session::Error>(Some(logged))
            })
            .await?;
        let mut state = self.state.borrow_mut();
        let Some(logged) = logged else {
            return Ok(());
        };
        if !in_turn {
            state.changes_logged = changes;
        }
        // A turn that started meanwhile keeps the record of what it logged itself.
        if state.turn.is_none() {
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

    async fn context_size(&self) -> u64 {
        let (used, used_seq) = {
            let state = self.state.borrow();
            if state.turn.is_some() || state.used == 0 {
                return state.used;
            }
            (state.used, state.used_seq)
        };
        self.with_log(move |log| {
            if !log.is_current() {
                return 0;
            }
            // A change of the settings may have read a longer log since `used`.
            let history = &log.history;
            let (used, used_seq) = match LastUsed::reported(history) {
                Some(last) if last.at > used_seq => (last.used, last.used_seq),
                None if LastUsed::end(history) > used_seq => return 0,
                _ => (used, used_seq),
            };
            used + compaction::estimate_after(history.entries(), used_seq)
        })
        .await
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
        let Some(url) = self.client.url().cloned() else {
            return;
        };
        let (http, limit) = (self.shared.http.clone(), self.shared.config.timing.connect);
        *warming = Some(tasks::spawn(async move {
            // The answer has no body, so its end gives the connection back.
            let head = http::Request::new("HEAD", url);
            let _ = timeout(limit, http.send(head, b"")).await;
        }));
    }

    async fn wake_due(&self) {
        // A log that takes no more lines fails the wake.
        let log_exits = async || drop(self.log_exits().await);
        let runs = || self.state.borrow().turn.is_some();
        let commands = &self.context.commands;
        background::wake_due(commands, &self.wakes, runs, &self.turn_ended, log_exits).await;
    }

    fn wakes(&self) -> bool {
        self.state.borrow().turn.is_none() && self.context.commands.waking().is_some()
    }

    async fn wake(&self, sink: &impl Sink) -> Ended {
        self.run_turn(Work::Wake, sink).await
    }

    async fn stop_command(&self, task_id: &str) -> Result<Option<Exit>, String> {
        let commands = &self.context.commands;
        commands.stop_for_user(task_id).await?;
        if commands.waking().is_none() {
            // Else a hold for this command would last until the next one ends.
            self.wakes.release();
        }
        // A log that takes no more lines fails the next turn.
        let _ = self.log_exits().await;
        Ok(commands.unshown_exit(task_id))
    }

    async fn stop_commands(&self) -> Vec<Exit> {
        // `close` tries again and reports it.
        let _ = self.end_commands().await;
        self.context.commands.unshown()
    }

    const REPLAYS: bool = true;

    async fn replay(&self, sink: &impl Sink) -> Result<u64, Failure> {
        replay::run(self, sink).await
    }

    async fn close(&self) -> Result<(), Failure> {
        // Takes no exit: a `stop_command` that waits for one reports it before it is answered.
        let exits = self.end_commands().await;
        // A close always answers and releases, so a busy lock only loses the unlogged settings.
        let _ = self.log_settings().await;
        let closed = self.with_log(|log| log.close()).await;
        let synced = self.synced.get_or_init(|| exits.and(closed));
        // Last, so a slow server never keeps the log locked.
        self.mcp.close().await;
        synced.clone()
    }

    fn unfinished_close(&self) -> Result<(), Failure> {
        let synced = self.synced.get().cloned();
        synced.unwrap_or_else(|| Err(not_synced()))
    }
}

/// What a turn does.
enum Work<'a> {
    Prompt(Prompt),
    /// Tells the model of the background commands that ended.
    Wake,
    /// `/compact`, with the user's instructions for the summary.
    Compact(Option<&'a str>),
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
    /// The client may know the turn's id, so it ends with one too.
    shown: Cell<bool>,
    /// Set once the log has the `turn_end`: its `used_seq`.
    ended: Cell<Option<u64>>,
    /// A `propose_plan` call of the current round succeeded. The round's later calls fail
    /// without running, and the turn ends after the round unless a steering message waits.
    proposed: Cell<bool>,
    /// How many calls belong to this turn, even when the previous turn has no end marker.
    calls: Cell<usize>,
    /// The first failure to save a tool result or a decision.
    failed: RefCell<Option<Failure>>,
    /// The turn's last event is out, so an exit that comes now waits for the next turn.
    closed: Cell<bool>,
}

/// A record of new input, with the prompt it came from.
struct Pending {
    record: Record,
    prompt: Option<u64>,
    /// The blocks the repeat check took out of a prompt's message that the thread still held
    /// when it was staged, to put back after a compaction.
    dropped: Vec<(usize, Dropped)>,
}

impl Pending {
    /// Whether this is the item with the thread's folder and the date.
    fn is_environment(&self) -> bool {
        matches!(&self.record, Record::User(item) if record::is_environment(item.get()))
    }

    /// The background command whose exit this record says the model was told of.
    fn told(&self) -> Option<&str> {
        match &self.record {
            Record::BackgroundExit(exit) => Some(&exit.command_id),
            _ => None,
        }
    }
}

/// A function call of a finished response, copied out of its item.
struct Call {
    call_id: String,
    namespace: Option<String>,
    name: String,
    input: Input,
}

/// What the record of a call's result needs of the call.
#[derive(Clone)]
struct ResultOf {
    call_id: String,
    namespace: Option<String>,
    name: String,
}

/// One answer's calls while they run. `outputs` holds each ended call's output until it is
/// appended; `appended` counts the calls whose results are in the log.
struct Round {
    calls: Vec<ResultOf>,
    decisions: tokio::sync::Mutex<()>,
    outputs: RefCell<Vec<Option<CallEnd>>>,
    appended: Cell<usize>,
    /// Read right after the last result was appended.
    sign_in: Cell<Option<Stored>>,
}

/// What a call gave.
struct CallEnd {
    output: ToolOutput,
    /// The files of its images.
    images: Vec<String>,
}

/// A call's place in its round.
#[derive(Clone, Copy)]
struct Place<'r> {
    round: &'r Round,
    index: usize,
}

impl<C: Credentials, S: Sink> Changes<LogItem> for Turn<'_, C, S> {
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

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    fn emit(&self, event: Event<'_>) {
        // Its updates carry the turn's id, and a fork may start from each id the client has.
        if !matches!(event, Event::TurnStarted { .. }) {
            self.shown.set(true);
        }
        self.sink.event(event);
    }

    /// Logs and reports the exits of background commands while the turn runs.
    async fn follow_exits(&self) -> Infallible {
        let commands = &self.thread.context.commands;
        loop {
            let changed = commands.changed();
            if commands.has_unshown() {
                // A log that takes no more lines fails the turn at its next append.
                let _ = self.show_exits().await;
            }
            changed.await;
        }
    }

    /// Logs the exits of background commands and reports each once.
    async fn show_exits(&self) -> Result<(), Failure> {
        self.thread.log_exits().await?;
        if !self.closed.get() {
            for exit in self.thread.context.commands.unshown() {
                self.emit(Event::BackgroundExited(&exit));
            }
        }
        Ok(())
    }

    /// Adds a notice of the ended background commands the model has not been told of to the next
    /// request's new input. `wake` is the number of the turn when they started it.
    async fn stage_exits(&self, wake: Option<u32>) -> Result<(), Failure> {
        self.show_exits().await?;
        let mut untold = {
            let log = lock(&self.thread.log);
            background::untold(log.history.entries(), &self.thread.context.commands)
        };
        let mut pending = self.pending.borrow_mut();
        untold.retain(|command| {
            !(pending.iter().filter_map(Pending::told)).any(|told| told == command.id())
        });
        if untold.is_empty() {
            return Ok(());
        }
        let notice = background::notice(&untold, wake);
        let message = Record::User(message_body("user", &[PartBody::text(&notice)]));
        let told = untold.into_iter().map(background::Untold::told);
        pending.extend([message].into_iter().chain(told).map(|record| Pending {
            record,
            prompt: None,
            dropped: Vec::new(),
        }));
        Ok(())
    }

    /// The loop of "The loop" in `reference/native-routes.md`. Without a prompt it is a wake's,
    /// with its number in `wake`, or none when it may send no request (`Wakes::begin`).
    async fn run(&self, prompt: Option<Prompt>, wake: Option<u32>) -> Result<Stop, Failure> {
        let thread = self.thread;
        if !self.lock_log().await? {
            return Ok(Stop::Cancelled);
        }
        let _ahead = prompt.as_ref().and_then(|_| thread.open_ahead());
        self.stage_exits(wake).await?;
        let nothing = self.pending.borrow().is_empty();
        // The user stopped the command this wake was for after the wake was due.
        let called_off = wake.is_some() && thread.context.commands.waking().is_none();
        let silent = nothing || wake.is_none() || called_off;
        if prompt.is_none() && silent && self.close_if_no_steering() {
            thread.context.commands.quiet();
            if !nothing {
                if !called_off && thread.wakes.used_up() {
                    self.emit(Event::Text(&background::paused()));
                }
                // So the log has the end of a turn the user saw.
                self.wrote.set(true);
            }
            return Ok(match self.cancel.is_cancelled() {
                true => Stop::Cancelled,
                false => Stop::EndTurn,
            });
        }
        let Some(prefix) = self.catch_up().await? else {
            return Ok(Stop::Cancelled);
        };
        let Some(new) = self.uninterrupted(thread.mcp.connect()).await else {
            return Ok(Stop::Cancelled);
        };
        let Some((mut front, read_with_front)) = self.front(prefix, new).await? else {
            return Ok(Stop::Cancelled);
        };
        let first = !(lock(&thread.log).history.entries().iter())
            .any(|entry| matches!(&entry.record, Record::User(item) if item.environment));
        if let Some(prompt) = prompt {
            self.stage(prompt).await?;
        }
        if first {
            let text = match read_with_front {
                Some(text) => text,
                None => {
                    let cwd = thread.context.cwd.clone();
                    let read =
                        blocking(move || Ok(environment(&cwd, tools::shell(), SystemTime::now())));
                    self.uninterrupted(read).await.transpose()?
                }
            };
            let Some(text) = text else {
                return Ok(Stop::Cancelled);
            };
            self.pending.borrow_mut().push(Pending {
                record: Record::User(message_body("developer", &[PartBody::text(&text)])),
                prompt: None,
                dropped: Vec::new(),
            });
        }
        let api = thread.shared.config.api;
        let mut fit = Fit::Unchecked;
        let mut refusal = None;
        let mut unfinished = 0;
        let mut sign_in = None;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(Stop::Cancelled);
            }
            self.stage_exits(None).await?;
            self.take_steering().await?;
            let level = self.log_effort().await?;
            if api == Api::ChatGpt && front.level != level {
                let Some(new) = on_heap(self.front_again()).await? else {
                    return Ok(Stop::Cancelled);
                };
                front = new;
            }
            match on_heap(self.make_room(&mut fit, refusal.take())).await? {
                Room::Send => {}
                Room::Again(new) => {
                    front = new.unwrap_or(front);
                    continue;
                }
                Room::Cancelled => return Ok(Stop::Cancelled),
            }
            self.limit_images().await?;
            let finished = match on_heap(self.request(&front.bytes, sign_in.take())).await {
                Err(failure)
                    if failure.class == ErrorClass::ContextOverflow && !self.answered.get() =>
                {
                    refusal = Some(failure);
                    continue;
                }
                result => result?,
            };
            let Some(finished) = finished else {
                return Ok(Stop::Cancelled);
            };
            fit = Fit::Unchecked;
            let Finished {
                items,
                usage,
                status,
            } = finished;
            let used = usage.uncached_input + usage.cached_input + usage.output;
            let calls = match status {
                // In the history, the refused input and what it got would have every later request
                // refused too.
                Status::Refused => {
                    let is_environment = |pending: &mut Pending| pending.is_environment();
                    let environment: Vec<Pending> = (self.pending.borrow_mut())
                        .extract_if(.., is_environment)
                        .collect();
                    self.drop_pending().await;
                    // No prompt brought it, and a steering prompt that waits needs it.
                    self.pending.borrow_mut().extend(environment);
                    Vec::new()
                }
                Status::Mismatched => Vec::new(),
                _ => {
                    let finished = status == Status::Completed;
                    self.log_answer(items, finished.then_some(used)).await?
                }
            };
            // How often in a row the turn asks for the rest of such an answer, or for a new one.
            let again = match status {
                Status::Paused => Some(ANTHROPIC_PAUSES_MAX),
                Status::Mismatched => Some(MODEL_PAID_RESENDS),
                _ => None,
            };
            // Whether a waiting steering message joins the turn. `log_answer` may have decided it.
            let complete = again.is_some() || status == Status::Completed;
            let ends =
                again.is_none() && (!complete || calls.is_empty()) && self.close_if_no_steering();
            let callees = match complete {
                true => self.announce(&calls, &front.offered),
                false => Vec::new(),
            };
            let ended = self.ended.get();
            let used_seq = ended.unwrap_or_else(|| last_seq(&lock(&thread.log).history));
            {
                let mut state = self.thread.state.borrow_mut();
                (state.used, state.used_seq) = (used, used_seq);
            }
            self.closed.set(ends);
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
                    Status::Refused => Stop::Refusal,
                    Status::Incomplete { .. } => Stop::MaxTokens,
                    Status::Completed | Status::Paused | Status::Mismatched => Stop::EndTurn,
                });
            }
            if complete && !calls.is_empty() {
                // The loop's top ends the turn when the user interrupted the tools.
                sign_in = on_heap(self.run_tools(calls, callees)).await?;
                // A proposed plan ends the turn, unless the user steered meanwhile.
                if self.proposed.take()
                    && !self.cancel.is_cancelled()
                    && self.close_if_no_steering()
                {
                    return Ok(Stop::EndTurn);
                }
                let Some(new) = self.uninterrupted(thread.mcp.find_new()).await else {
                    return Ok(Stop::Cancelled);
                };
                self.offer(new).await?;
            }
            unfinished = if again.is_some() { unfinished + 1 } else { 0 };
            if again.is_some_and(|most| unfinished > most) && !self.cancel.is_cancelled() {
                // The model had the prompt, so the thread keeps it.
                self.answered.set(true);
                let how = match status {
                    Status::Paused => "paused its answer without finishing it",
                    _ => "wrote a tool call that does not fit the tool",
                };
                return Err(Failure::internal(format!(
                    "The model {how}, {unfinished} times in a row."
                )));
            }
        }
    }

    /// The result of `work`, or `None` when the user interrupts it.
    async fn uninterrupted<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            result = work => Some(result),
            () = self.cancel.cancelled() => None,
        }
    }

    /// `NativeThread::lock_log` and what it leaves to do, or `false` when the user stopped the turn
    /// before that was done.
    async fn lock_log(&self) -> Result<bool, Failure> {
        let (replaced, is_estimate) = self.thread.lock_log().await?;
        if replaced && !self.thread.told_replaced.get() {
            self.emit(Event::Notice {
                title: "Something else replaced the thread's log",
                description: &format!(
                    "Another program deleted or replaced {}. The thread goes on, but cielR can no longer save it: what comes after that is gone once cielR ends.",
                    self.thread.paths.log().display()
                ),
            });
        }
        self.thread.told_replaced.set(replaced);
        if !is_estimate {
            return Ok(true);
        }
        let estimated = self.uninterrupted(self.thread.estimate_used()).await;
        Ok(estimated.transpose()?.is_some())
    }

    /// Offers the model MCP tools it did not have, from this point of the history on.
    async fn offer(&self, new: Offers) -> Result<(), Failure> {
        if new.is_empty() {
            return Ok(());
        }
        let record = tools_offered(&stored_offers(&new, |_, _| true));
        self.append(record.into_iter().collect(), false).await?;
        self.thread.mcp.offer(new);
        Ok(())
    }

    /// Appends the turn's `turn_end` and syncs, when the turn wrote anything or the client knows it, and
    /// the log has none.
    async fn end(&self) -> Result<(), Failure> {
        let ends = self.wrote.get() || self.shown.get();
        if !ends || self.ended.get().is_some() {
            return Ok(());
        }
        let end = {
            let state = self.thread.state.borrow();
            turn_end(self.id.clone(), state.used, state.used_seq)
        };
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

    /// `append` and `end` in 1 write with 1 sync, for the turn's last records. `used` is what the thread
    /// uses with them.
    async fn append_last(&self, mut records: Vec<Record>, used: u64) -> Result<(), Failure> {
        if records.is_empty() {
            return Ok(());
        }
        let turn_id = self.id.clone();
        let append = move |log: &mut Log| {
            let used_seq = log.history.next_seq() + records.len() as u64 - 1;
            records.push(turn_end(turn_id, used, used_seq));
            log.append(records, true).map(|()| used_seq)
        };
        let used_seq = self.thread.with_log(append).await.map_err(log_failure)?;
        self.wrote.set(true);
        self.ended.set(Some(used_seq));
        Ok(())
    }

    /// The front of this turn's requests, from the thread's `prefix`. At its first prompt it reads the
    /// instruction files, unless the thread is offered no tools, and writes the prefix with the
    /// MCP tools in `new`. Later it offers those after the history. Logs the mode the thread has
    /// now and the other settings it had when the turn started, if they changed since the log's
    /// last ones.
    ///
    /// The second value is the environment item's text if it was read with the prefix, and in it
    /// `None` when the user interrupted that. All is `None` when the user interrupted the read of the
    /// written prefix, whose records the log keeps.
    async fn front(
        &self,
        prefix: Option<Box<RawValue>>,
        new: Offers,
    ) -> Result<Option<(Front, Option<Option<String>>)>, Failure> {
        let thread = self.thread;
        let (mut want, mut logged) = {
            let state = thread.state.borrow();
            let turn = state.turn.as_ref().expect("a running turn has its slot");
            (turn.settings.clone(), state.logged.clone())
        };
        let mut records = Vec::new();
        let (mut in_prefix, mut environment) = (Offers::default(), None);
        if prefix.is_some() {
            self.offer(new).await?;
        } else {
            let (prompt, text) = thread.read_front(want.tools);
            // An interrupt ends only the wait for the text. The log still gets the settings.
            environment = Some(self.uninterrupted(text).await);
            let prompt = prompt.await.expect("the prompt's reader sends it");
            let mcp = stored_offers(&new, |_, _| true);
            let t3_code = thread.context.commands.t3_code();
            let prefix = prefix_body(&want, &prompt, thread.paths.id(), mcp, t3_code);
            records.push(Record::Prefix(prefix));
            in_prefix = new;
            logged.model = Some(want.model.clone());
            logged.effort = want.effort.clone();
            logged.prefix = Some(PrefixStart {
                sum: 0,
                model: want.model.clone(),
                effort: want.effort.clone(),
                not_loaded: prompt.not_loaded().to_vec(),
            });
        }
        // `log_settings` wrote nothing while the log had no prefix.
        want.mode = thread.state.borrow().want.mode;
        records.extend(logged.changes(&want));
        let notice = logged.not_loaded_notice();
        let notice = notice.map(|(title, description, told)| {
            records.push(told);
            (title, description)
        });
        let mut written = None;
        if prefix.is_some() {
            self.append(records, false).await?;
        } else {
            let (sum, read) = self.append_prefix(records).await?;
            if let Some(start) = &mut logged.prefix {
                start.sum = sum;
            }
            written = Some(read);
        }
        thread.mcp.offer(in_prefix);
        thread.state.borrow_mut().logged = logged;
        if let Some((title, description)) = notice {
            self.emit(Event::Notice {
                title,
                description: &description,
            });
        }
        let prefix = match written {
            Some(read) => self.read_in_time(read).await?,
            None => prefix,
        };
        let Some(prefix) = prefix else {
            return Ok(None);
        };
        let api = self.thread.shared.config.api;
        let front = encode_front(&prefix, &want, self.sink.efforts(), api)?;
        Ok(Some((front, environment)))
    }

    /// The front of this turn's next request, from the prefix in the log and the settings that
    /// `log_effort` logged. `None` when the user interrupted the read.
    async fn front_again(&self) -> Result<Option<Front>, Failure> {
        let thread = self.thread;
        let settings = {
            let state = thread.state.borrow();
            let turn = state.turn.as_ref().expect("a running turn has its slot");
            turn.settings.clone()
        };
        let read = self.uninterrupted(thread.read_log(History::read_prefix));
        let Some(prefix) = read.await.transpose()? else {
            return Ok(None);
        };
        let prefix = prefix.expect("the turn's front came from a prefix");
        let api = thread.shared.config.api;
        encode_front(&prefix, &settings, self.sink.efforts(), api).map(Some)
    }

    /// Appends the thread's `prefix` record and the others of its first prompt. Returns its
    /// `LogItem::sum` and the read of the prefix as the log has it, which is what every later turn
    /// sends.
    async fn append_prefix(
        &self,
        records: Vec<Record>,
    ) -> Result<(u64, impl Future<Output = Result<Box<RawValue>, Failure>>), Failure> {
        let append = move |log: &mut Log| {
            log.append(records, false).map_err(log_failure)?;
            let prefix = log.history.prefix().expect("the prefix was written");
            Ok::<_, Failure>(prefix.sum)
        };
        let read = |history: &History| {
            let prefix = history.read_prefix()?;
            Ok(prefix.expect("the prefix was written"))
        };
        let written = self.thread.read_after(read, append).await?;
        self.wrote.set(true);
        Ok(written)
    }

    /// What `read` gives within `Client::in_time`, or `None` when the user interrupts it.
    async fn read_in_time<T>(
        &self,
        read: impl Future<Output = Result<T, Failure>>,
    ) -> Result<Option<T>, Failure> {
        let read = self.uninterrupted(self.thread.client.in_time(read)).await;
        read.transpose()?.transpose()
    }

    /// Appends a `configuration_update` item when the thinking level changed since the log's
    /// last one. Gives the level of the next request.
    async fn log_effort(&self) -> Result<Option<String>, Failure> {
        let (level, item) = {
            let state = &mut *self.thread.state.borrow_mut();
            let settings = state.turn_settings();
            let item = state.logged.effort_record(&settings);
            let turn = state.turn.as_mut().expect("a running turn has its slot");
            turn.settings = settings;
            (turn.settings.effort.clone(), item)
        };
        if let Some(item) = item {
            self.append(vec![item], false).await?;
        }
        Ok(level)
    }

    /// Adds a prompt to the next request's new input, followed by its held blocks and what the
    /// user asked for in it. A block the repeat check dropped goes back in when the thread and the
    /// input staged before it do not hold it as the latest of its name. Its images are written to
    /// the session's image folder now. An unsent image file costs disk only. Of the
    /// messages other agents sent only the thread's first keeps its `Asked::opening`.
    async fn stage(&self, mut prompt: Prompt) -> Result<(), Failure> {
        let mut latest = self.thread.latest();
        for pending in &*self.pending.borrow() {
            hold(&mut latest, &pending.record);
        }
        prompt.restore(&latest);
        let id = prompt.id;
        let held = mem::take(&mut prompt.held);
        let dropped = mem::take(&mut prompt.dropped);
        let mut asked = prompt.asked.take();
        let started = (self.pending.borrow().iter())
            .any(|pending| matches!(pending.record, Record::User(_)) && !pending.is_environment())
            || (lock(&self.thread.log).history.entries().iter())
                .any(|entry| matches!(entry.record, Record::User(_)));
        if let (true, Some(asked)) = (started, &mut asked) {
            asked.opening = None;
        }
        let texts = prompt.parts.iter().map(|part| match part {
            Part::Text(text) => Some(PartBody::text(text)),
            Part::Image { .. } => None,
        });
        let text_only = texts.collect::<Option<Vec<_>>>();
        let body = match text_only.map(|parts| message_body("user", &parts)) {
            Some(body) => body,
            None => (self.thread)
                .with_log(move |log| {
                    let images = prompt.parts.iter().filter_map(|part| match part {
                        Part::Image { data, mime } => Some((data.as_slice(), extension(mime))),
                        Part::Text(_) => None,
                    });
                    let names = log.writer()?.images().store(images)?;
                    let mut names = names.iter();
                    let parts = prompt.parts.iter().map(|part| match part {
                        Part::Text(text) => PartBody::text(text),
                        Part::Image { mime, .. } => {
                            PartBody::image(names.next().expect("the image is stored"), mime)
                        }
                    });
                    let parts: Vec<_> = parts.collect();
                    Ok::<_, io::Error>(message_body("user", &parts))
                })
                .await
                .map_err(log_failure)?,
        };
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
        pending.extend(asked.map(|asked| Pending {
            record: Record::Asked(asked),
            prompt: None,
            dropped: Vec::new(),
        }));
        Ok(())
    }

    /// Drops the new input, which the thread does not keep, and deletes the images of its prompts.
    async fn drop_pending(&self) {
        let pending = self.pending.take();
        let images: Vec<String> = (pending.iter())
            .flat_map(|pending| images::names(&pending.record))
            .collect();
        if images.is_empty() {
            return;
        }
        let remove =
            move |log: &mut Log| log.writer().map(|writer| writer.images().remove(&images));
        let _ = self.thread.with_log(remove).await;
    }

    /// Puts back into each staged prompt the dropped blocks the thread no longer holds after a
    /// compaction, and holds them, as `stage` does.
    fn restore_staged(&self) -> Result<(), Failure> {
        let mut latest = self.thread.latest();
        let pending = &mut *self.pending.borrow_mut();
        let mut index = 0;
        while index < pending.len() {
            let entry = &mut pending[index];
            index += 1;
            hold(&mut latest, &entry.record);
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
                    &latest,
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

    /// Reads what the turn needs from the items of the log before its first request: the tools the
    /// thread was offered, and the calls to repair. Fails when the thread has tools but its folder
    /// is gone. Returns the JSON of the thread's prefix, for `front`, or nothing when the user
    /// interrupted.
    async fn catch_up(&self) -> Result<Option<Option<Box<RawValue>>>, Failure> {
        let thread = self.thread;
        let has_tools = thread.settings().tools != ToolSet::None;
        let cwd = has_tools.then(|| thread.context.cwd.clone());
        // The folder may be on a mount that hangs, so nothing else may wait for this look at it.
        let read = thread.read_log(move |history| {
            let missing = cwd.filter(|cwd| !cwd.is_dir());
            let prefix = history.read_prefix()?;
            Ok((logged_offers(history, prefix.as_deref())?, prefix, missing))
        });
        let Some(read) = self.uninterrupted(read).await else {
            return Ok(None);
        };
        let (offers, prefix, missing) = read?;
        if let Some(cwd) = missing {
            let missing = format!("The thread's folder {} is missing.", cwd.display());
            return Err(Failure::internal(missing));
        }
        thread.mcp.restore(offers);
        Ok(self.repair_history().await?.then_some(prefix))
    }

    /// Repairs the answer a dropped or failed turn left half written: gives each call without a
    /// result the result "interrupted", in memory and in the log, and drops the reasoning items
    /// nothing follows, so the provider takes the next request. Returns false when the user
    /// interrupted.
    async fn repair_history(&self) -> Result<bool, Failure> {
        {
            let mut log = lock(&self.thread.log);
            log.history.drop_cut_reasoning();
            if !log.history.has_open_calls() {
                return Ok(true);
            }
        }
        let results = self.thread.read_log(History::interrupted_results);
        let Some(results) = self.uninterrupted(results).await else {
            return Ok(false);
        };
        self.append(results?, false).await?;
        Ok(true)
    }

    /// Waits for the connection `prewarm` opens, so the next request reuses it. Returns false
    /// when the user interrupted.
    async fn warmed(&self) -> bool {
        let warming = self.thread.warming.borrow_mut().take();
        let Some(warming) = warming else {
            return true;
        };
        tokio::select! {
            _ = warming => true,
            () = self.cancel.cancelled() => false,
        }
    }

    /// Whether a prompt in `pending` has to be answered once it is kept, because a later one came,
    /// in the queue or in `pending` too. On route `anthropic` they are kept only once the answer
    /// ended, since a refusal drops them.
    fn owes_answer(&self) -> bool {
        let state = self.thread.state.borrow();
        let turn = state.turn.as_ref().expect("a running turn has its slot");
        let pending = self.pending.borrow();
        let prompts = pending.iter().filter(|pending| pending.prompt.is_some());
        self.thread.shared.config.api != Api::Anthropic
            && prompts.count() > usize::from(turn.queue.is_empty())
    }

    /// Completes once the model began and the turn owes an answer. Nothing wakes it when that
    /// happens, so the same task has to poll it after the request each time.
    async fn answer_due(&self, model_began: &Cell<bool>) {
        poll_fn(|_| match model_began.get() {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
        loop {
            let steered = self.thread.steered.notified();
            if self.owes_answer() {
                return;
            }
            steered.await;
        }
    }

    /// Sends one request and streams its answer. `None` when the user interrupted it. Sets
    /// `answered` when the model began an item, also one it shows nothing of, if the request did
    /// not finish.
    async fn request(
        &self,
        front: &[u8],
        sign_in: Option<Stored>,
    ) -> Result<Option<Finished>, Failure> {
        if !self.warmed().await {
            return Ok(None);
        }
        let model_began = Cell::new(false);
        let result = {
            let has_level = self.thread.state.borrow().turn_settings().effort.is_some();
            let efforts = self.sink.efforts();
            let takes = |level: &str| has_level && takes_level(efforts, level);
            let blobs = self.thread.paths.blobs();
            let api = self.thread.shared.config.api;
            let mut items = Items::of(&lock(&self.thread.log).history, api, takes);
            let read = self.thread.client.in_time(items.read_images(&blobs));
            let Some(read) = self.uninterrupted(read).await else {
                return Ok(None);
            };
            read??;
            items.add_new(&self.pending.borrow(), &blobs)?;
            let request = Request {
                prefix: front,
                items: &items.list,
            };
            let send = self.thread.client.send_signed(sign_in, &request, |event| {
                model_began.set(true);
                match event {
                    StreamEvent::TextDelta(text) | StreamEvent::RefusalDelta(text) => {
                        self.emit(Event::Text(text));
                    }
                    StreamEvent::ReasoningDelta(text) => self.emit(Event::Thinking(text)),
                    StreamEvent::ItemAdded(_) | StreamEvent::ItemDone(_) => {}
                }
            });
            let writing = Cell::new(false);
            let mut write = pin!(async {
                self.answer_due(&model_began).await;
                writing.set(true);
                let written = on_heap(self.commit(Vec::new(), false, None)).await;
                writing.set(false);
                written
            });
            let write_fails = async {
                match write.as_mut().await {
                    Ok(()) => pending().await,
                    Err(failure) => failure,
                }
            };
            let result = tokio::select! {
                biased;
                () = self.cancel.cancelled() => None,
                result = send => Some(result),
                // This ends the turn, and its prompts are not kept.
                failure = write_fails => return Err(failure),
            };
            // `commit` took the new input, so it has to end before the turn goes on.
            if writing.get() {
                write.await?;
            }
            result
        };
        // A request that failed or was interrupted before the model began leaves its input
        // unwritten: the model never answered it, so its prompt is not kept. This covers a
        // failure before the stream, a refusal at its start, and a token that could not be had.
        if result.as_ref().is_none_or(Result::is_err) && model_began.get() {
            self.answered.set(true);
        }
        match result {
            None => Ok(None),
            Some(result) => result.map(Some).map_err(|error| self.name_way_out(error)),
        }
    }

    /// Writes the new input, then `answer`, and reports each prompt kept. The held blocks of
    /// the kept prompts join the thread's latest ones. `last` is `append_last`'s `used`, for an answer
    /// that ends the turn.
    async fn commit(
        &self,
        answer: Vec<Record>,
        sync: bool,
        last: Option<u64>,
    ) -> Result<(), Failure> {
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
        let told: Vec<String> = (pending.iter())
            .filter_map(|pending| pending.told().map(str::to_owned))
            .collect();
        let mut records: Vec<Record> = pending.into_iter().map(|p| p.record).collect();
        records.extend(answer);
        match last {
            Some(used) => self.append_last(records, used).await?,
            None => self.append(records, sync).await?,
        }
        self.thread.state.borrow_mut().latest.extend(held);
        for command in told {
            self.thread.context.commands.told(&command);
        }
        for prompt in prompts {
            self.emit(Event::Kept { prompt });
        }
        Ok(())
    }

    /// Writes a finished answer after its input, and returns its function calls. Syncs when a
    /// call is not read-only, so its line is on disk before it runs. `used` is set for an answer that
    /// may end the turn: what the thread uses with it. It does when it has no calls and no steering
    /// message waits, and the log then gets the turn's end with it.
    async fn log_answer(
        &self,
        items: Vec<Box<RawValue>>,
        used: Option<u64>,
    ) -> Result<Vec<Call>, Failure> {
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
                }) => {
                    let tool = named(namespace.as_deref(), &name);
                    Kind::Call(Call {
                        call_id: call_id.into_owned(),
                        namespace: namespace.map(Cow::into_owned),
                        name: name.into_owned(),
                        input: Input::parse(tool, &arguments),
                    })
                }
                Ok(ItemView::Reasoning { .. }) => Kind::Reasoning,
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
        // An answer that broke off after its reasoning. The next request must not hold it.
        while matches!(records.last(), Some(Record::Thinking(_))) {
            records.pop();
        }
        let sync = calls.iter().any(|call| match self.thread.found(call) {
            Some(found) => !found.read_only,
            None => !call.tool().is_some_and(|tool| tool.read_only),
        });
        let last = used.filter(|_| calls.is_empty() && self.close_if_no_steering());
        self.commit(records, sync, last).await?;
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

    /// Finds the tool of each of an answer's calls, and reports each call with
    /// `Event::ToolCall`.
    fn announce(&self, calls: &[Call], offered: &[&'static Tool]) -> Vec<Callee> {
        let cwd = &self.thread.context.cwd;
        let callees: Vec<Callee> = calls
            .iter()
            .map(
                |call| match (resolve(call, offered), self.thread.found(call)) {
                    (Some(tool), _) => Callee::Own {
                        tool,
                        location: call.input.location(cwd),
                    },
                    (None, Some(found)) => Callee::Mcp(found),
                    (None, None) => Callee::Unknown,
                },
            )
            .collect();
        for (call, callee) in calls.iter().zip(&callees) {
            self.emit(Event::ToolCall(event_call(call, callee)));
        }
        callees
    }

    /// Runs one answer's calls: read-only ones at once, every other one alone, in the model's
    /// order. An interrupt reaches each through the turn's `CancelSignal`. The results are
    /// appended in the model's order: up to a call that is not read-only as soon as it ends,
    /// the rest once all have ended. When that first append fails, the turn interrupts itself,
    /// so no later call runs, and fails. Returns the sign-in for the next request.
    async fn run_tools(
        &self,
        calls: Vec<Call>,
        callees: Vec<Callee>,
    ) -> Result<Option<Stored>, Failure> {
        let of = |call: &Call| ResultOf {
            call_id: call.call_id.clone(),
            namespace: call.namespace.clone(),
            name: call.name.clone(),
        };
        self.calls.set(self.calls.get() + calls.len());
        let round = Round {
            decisions: tokio::sync::Mutex::new(()),
            calls: calls.iter().map(of).collect(),
            outputs: RefCell::new(callees.iter().map(|_| None).collect()),
            appended: Cell::new(0),
            sign_in: Cell::new(None),
        };
        let runs = calls
            .into_iter()
            .zip(&callees)
            .enumerate()
            .map(|(index, (call, callee))| {
                let lane = callee.lane();
                let round = &round;
                let run = async move {
                    let place = Place { round, index };
                    let (end, logged) = self.run_call(call, callee, place).await;
                    let logged = match logged {
                        Some(logged) => logged,
                        None => {
                            round.outputs.borrow_mut()[index] = Some(end);
                            // The scheduler ran this call alone, after every earlier one ended.
                            match lane {
                                Lane::Alone => self.append_results(round).await,
                                Lane::Read | Lane::Remote => Ok(()),
                            }
                        }
                    };
                    if let Err(failure) = logged {
                        // The turn fails: the later calls end as "Operation aborted" unrun.
                        self.fail_tools(failure);
                    }
                };
                (lane, on_heap(run))
            })
            .collect();
        self.thread.shared.scheduler.run_in_order(runs).await;
        let rest = self.append_results(&round).await;
        self.failed.take().map_or(rest, Err)?;
        Ok(round.sign_in.take())
    }

    fn fail_tools(&self, failure: Failure) {
        self.thread.interrupt();
        self.failed.borrow_mut().get_or_insert(failure);
    }

    /// Appends the results of the round's ended calls after the last appended one, in the
    /// model's order, up to the first call still running.
    async fn append_results(&self, round: &Round) -> Result<(), Failure> {
        let start = round.appended.get();
        let ended: Vec<(ResultOf, CallEnd)> = round.outputs.borrow_mut()[start..]
            .iter_mut()
            .map_while(Option::take)
            .zip(&round.calls[start..])
            .map(|(end, call)| (call.clone(), end))
            .collect();
        if ended.is_empty() {
            return Ok(());
        }
        round.appended.set(start + ended.len());
        let commands = self.thread.context.commands.clone();
        let all = round.appended.get() == round.calls.len();
        let sign_in = all.then(|| self.thread.client.stored_sign_in());
        let sign_in = self
            .thread
            .with_log(move |log| {
                let mut records = Vec::with_capacity(ended.len());
                let mut told = Vec::new();
                for (call, CallEnd { output, images }) in ended {
                    records.push(output_record(&call, &output, &images));
                    match output.background {
                        Some(Background::Started { task_id }) => {
                            records.extend(commands.started(&task_id).map(Record::BackgroundStart));
                        }
                        Some(Background::Told { task_id }) if !told.contains(&task_id) => {
                            records
                                .extend(commands.told_record(&task_id).map(Record::BackgroundExit));
                            told.push(task_id);
                        }
                        Some(Background::Told { .. }) | None => {}
                    }
                }
                log.append(records, false)?;
                for command in told {
                    commands.told(&command);
                }
                Ok::<_, io::Error>(sign_in.and_then(|read| read()))
            })
            .await
            .map_err(log_failure)?;
        round.sign_in.set(sign_in);
        self.wrote.set(true);
        Ok(())
    }

    /// Runs a call and reports its end. The second value is there when the log holds its result, or
    /// the disk failed to take it.
    async fn run_call(
        &self,
        call: Call,
        callee: &Callee,
        place: Place<'_>,
    ) -> (CallEnd, Option<Result<(), Failure>>) {
        let call_id = &place.round.calls[place.index].call_id;
        (unread::CLIENT.before_call(&call.input, &self.cancel)).await;
        let mut logged = None;
        let mut output = match callee {
            Callee::Unknown => error_output(format!("Tool {} does not exist.", shown_name(&call))),
            // A call the user interrupted before it started never runs, and so is never
            // `in_progress`.
            _ if self.cancel.is_cancelled() => error_output("Operation aborted".to_owned()),
            _ if self.proposed.get() => error_output(AFTER_PLAN.to_owned()),
            _ if let Input::Invalid { error, .. } = &call.input => error_output(error.clone()),
            Callee::Mcp(found) if !found.connected => toolbox::not_connected(&call.name),
            _ => match self.permitted(&call, callee, place.round).await {
                Err(refused) => error_output(refused),
                Ok(granted) => {
                    if !call.input.is_background() {
                        self.emit(Event::ToolRunning { call_id });
                    }
                    match callee {
                        Callee::Own { tool, .. } => {
                            let ran = self.run_own(call, tool, granted, place).await;
                            logged = ran.1;
                            ran.0
                        }
                        Callee::Mcp(found) => {
                            (self.run_mcp(&call, *found, granted.grant.as_deref())).await
                        }
                        Callee::Unknown => unreachable!("such a call ended above"),
                    }
                }
            },
        };
        if let Some(Background::Started { task_id }) = &output.background {
            self.emit(Event::BackgroundStarted { call_id, task_id });
            let images = Vec::new();
            return (CallEnd { output, images }, None);
        }
        if let Some(Background::Told { .. }) = &output.background {
            // The command's final update comes before the result that tells of its end. A log
            // that takes no more lines fails the turn at that result.
            let _ = self.show_exits().await;
        }
        // The first poll starts the disk's work, which goes on while the client's line is made.
        let (stored, ()) = tokio::join!(biased; self.store_images(&output), async {
            self.emit(Event::ToolDone {
                call_id,
                output: &output,
            });
        });
        for content in &mut output.content {
            if let Content::Image { data, .. } = content {
                *data = Arc::default();
            }
        }
        let images = stored.unwrap_or_else(|failure| {
            logged = Some(Err(failure));
            Vec::new()
        });
        (CallEnd { output, images }, logged)
    }

    /// Writes the images of `output` to the session's image folder and returns the names of their
    /// files. Nothing else writes to the log meanwhile.
    async fn store_images(&self, output: &ToolOutput) -> Result<Vec<String>, Failure> {
        let images = output.content.iter().filter_map(|content| match content {
            Content::Image { mime_type, data } => Some((data.clone(), *mime_type)),
            Content::Text(_) => None,
        });
        let images: Vec<_> = images.collect();
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let log = self.thread.log.clone();
        let order = self.thread.log_order.clone().lock_owned().await;
        let store = move || {
            let _order = order;
            let store = lock(&log).writer()?.images().clone();
            let images = images.iter();
            store.store(images.map(|(data, mime)| (data.bytes(), extension(mime))))
        };
        blocking(move || Ok(store())).await?.map_err(log_failure)
    }

    /// Runs a call of one of cielR's own tools. The second value is `run_call`'s.
    async fn run_own(
        &self,
        call: Call,
        tool: &'static Tool,
        granted: Granted,
        place: Place<'_>,
    ) -> (ToolOutput, Option<Result<(), Failure>>) {
        if !tool.talks_to_user() {
            let Granted {
                loads_once, unfit, ..
            } = &granted;
            if let Some(unfit) = unfit {
                return (error_output(unfit.clone()), None);
            }
            let loads_once = *loads_once;
            let Call { call_id, input, .. } = match self.change(call, &granted, place).await {
                ControlFlow::Break(changed) => return changed,
                ControlFlow::Continue(call) => call,
            };
            let is_write = matches!(input, Input::Write(_));
            let show = |text: &str| {
                self.emit(Event::ToolOutput {
                    call_id: &call_id,
                    text,
                })
            };
            let show = self.sink.shows_output().then_some(&show as &dyn Fn(&str));
            let (may, context) = (granted.may_change(), &self.thread.context);
            let run = tools::run_within(input, may, &call_id, context, &self.cancel, show);
            let output = self.run_change(is_write, granted, run).await;
            if loads_once && let Some(Background::Started { task_id }) = &output.background {
                self.thread.context.commands.loads_once(task_id);
            }
            return (output, None);
        }
        let mode = self.thread.state.borrow().want.mode;
        let (id, input) = (&call.call_id, &call.input);
        let (output, asked) = user::run(id, input, mode, self.sink, &self.cancel).await;
        // Before the answer's later calls, whose review reads it.
        if let Some(asked) = asked
            && let Err(message) = self.save_answer(Record::Asked(asked)).await
        {
            return (error_output(message), None);
        }
        if tool.id == ToolId::ProposePlan && !output.is_error {
            self.proposed.set(true);
        }
        (output, None)
    }

    async fn run_mcp(&self, call: &Call, found: Found, grant: Option<&str>) -> ToolOutput {
        let request = toolbox::Call {
            call_id: &call.call_id,
            namespace: call.namespace.as_deref().unwrap_or_default(),
            name: &call.name,
            arguments: &call.input.json(),
            found,
            grant,
        };
        let output_dir = &self.thread.context.output_dir;
        (self.thread.mcp.call(&request, output_dir, &self.cancel)).await
    }

    async fn save_answer(&self, answer: Record) -> Result<(), String> {
        let saved = self.thread.with_log(move |log| log.answer(answer)).await;
        saved.map_err(|error| {
            let failure = log_failure(error);
            let message = failure.message.clone();
            self.fail_tools(failure);
            message
        })
    }

    /// Acts on what the user answered about a call. An answer that rejects it, or allows one they
    /// rejected before (`rejected`), is remembered, in the log too. `cited` are the files the request
    /// named, which the user accepts with the call.
    async fn answered(
        &self,
        answer: Rejection,
        rejected: bool,
        cited: Vec<approvals::files::Content>,
    ) -> Result<(), String> {
        let allowed = answer.ended || answer.allowed_once;
        if rejected || !allowed {
            self.thread.state.borrow_mut().rejections.apply(&answer);
            self.save_answer(Record::Rejection(answer)).await?;
        }
        if allowed {
            self.accept(cited).await;
            // So a message the user sent before the answer joins the next request. After a cancel it
            // would wait for a prompt that waits for this turn's end.
            self.uninterrupted(self.sink.delivered()).await;
        }
        Ok(())
    }

    /// Asks about the project's server a call needs, and then whether the call may run
    /// (`granted`), so the mode that holds after the form decides.
    async fn permitted(
        &self,
        call: &Call,
        callee: &Callee,
        round: &Round,
    ) -> Result<Granted, String> {
        // Remote calls first poll in model order. Release the FIFO lock before the reads run.
        let _decision;
        if let Callee::Mcp(found) = callee
            && matches!(found.owner, Owner::UserMcp | Owner::ProjectMcp)
        {
            _decision = round.decisions.lock().await;
            if self.cancel.is_cancelled() {
                return Err(CANCELLED.to_owned());
            }
        }
        if matches!(callee, Callee::Mcp(_)) && self.thread.state.borrow().want.mode != Mode::Plan {
            let namespace = call.namespace.as_deref().unwrap_or_default();
            let ask = async |question: &user::Question| {
                let questions = std::slice::from_ref(question);
                self.sink.ask(&call.call_id, questions).await
            };
            let approvals = self.sink.approvals();
            (self.uninterrupted(self.thread.mcp.approve(namespace, approvals, ask)))
                .await
                .unwrap_or_else(|| Err("Operation aborted".to_owned()))?;
        }
        self.granted(call, callee).await
    }

    /// Asks the sink whether a call may run, unless its tool never asks: a read-only one of
    /// cielR's, `find_tools` outside mode `plan`, and every one of Ciel's in every mode. Fails
    /// with the text of the failed result of a call that may not. A cancelled permission request
    /// interrupts the turn.
    async fn granted(&self, call: &Call, callee: &Callee) -> Result<Granted, String> {
        let (owner, free, location) = match callee {
            Callee::Own { tool, location } => (Owner::Cielr, tool.read_only, location.as_deref()),
            Callee::Mcp(found) => {
                let free = match found.owner {
                    Owner::Ciel => true,
                    Owner::Cielr => self.thread.state.borrow().want.mode != Mode::Plan,
                    Owner::UserMcp | Owner::ProjectMcp => false,
                };
                (found.owner, free, None)
            }
            Callee::Unknown => (Owner::Cielr, false, None),
        };
        if free {
            return Ok(Granted::default());
        }
        let cwd = &self.thread.context.cwd;
        let target = lands_in(location, cwd).await?;
        let namespace = call.namespace.as_deref().unwrap_or_default();
        let grant = self.thread.mcp.grant(namespace, &call.name);
        let stops = self.stopped_by(call);
        let mut asked = ToolCall {
            stops: stops.as_deref(),
            target: target.as_ref(),
            writes: self.thread.state.borrow().writes.last,
            grant: grant.as_deref(),
            ..event_call(call, callee)
        };
        let subject = Subject::of(&asked);
        let is_full = || self.thread.state.borrow().want.mode == Mode::Full;
        let changed = match !is_full() && self.sink.has_allowed(&subject) {
            true => self.named_changes(&call.input).await,
            false => Vec::new(),
        };
        asked.changed = &changed;
        asked.rejected = self.thread.state.borrow().rejections.contains(&subject);
        let (reviewed, loads_once) = (Cell::new(false), Cell::new(false));
        let (cited, judged) = (RefCell::new(Vec::new()), RefCell::new(None));
        let unfit = RefCell::new(None);
        let review = async |model: &ReviewModel| {
            let review = on_heap(self.review(call, owner, target.as_ref(), model)).await;
            cited.replace(review.cited);
            judged.replace(review.judged);
            unfit.replace(review.unfit);
            if let Verdict::Allow { reruns, .. } = review.verdict {
                // The decision about an ordinary file asks what the running commands would do with
                // it, not what another command would. `judged` does.
                reviewed.set(!target.as_ref().is_some_and(Target::is_ordinary));
                loads_once.set(!reruns);
            }
            review.verdict
        };
        // The sink goes first, so it keeps an answer that was read in the same batch as a cancel.
        let mut permission = tokio::select! {
            biased;
            permission = self.sink.permission(&asked, review) => permission,
            () = self.cancel.cancelled() => Permission::Cancel,
        };
        // Before the cancel below, which may have come together with the answer.
        let (ended, allowed_once) = (
            matches!(permission, Permission::AllowAlways),
            matches!(permission, Permission::AllowOnce),
        );
        let allowed = ended || allowed_once;
        if allowed || matches!(permission, Permission::Reject(_)) {
            let answer = Rejection {
                subject,
                ended,
                allowed_once,
            };
            on_heap(self.answered(answer, asked.rejected, cited.take())).await?;
        }
        let covered = matches!(permission, Permission::Covered);
        // A command still running in the background may have moved a symlink meanwhile.
        if (allowed || covered || matches!(permission, Permission::Allow))
            && lands_in(location, cwd).await != Ok(target.clone())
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
                approved: allowed || reviewed.get(),
                covered,
                grant: grant.filter(|_| covered),
                loads_once: loads_once.get() && !allowed,
                judged: judged.take(),
                unfit: unfit.take(),
            }),
            Permission::Reject(reason) | Permission::Refuse(reason) => {
                let refused = Record::Acted(Box::new(review::acted(call, true)));
                if let Err(failure) = self.append(vec![refused], false).await {
                    self.fail_tools(failure);
                }
                Err(reason)
            }
            Permission::Cancel => {
                self.thread.interrupt();
                Err(CANCELLED.to_owned())
            }
        }
    }
}

fn turn_end(turn_id: String, used: u64, used_seq: u64) -> Record {
    Record::TurnEnd(TurnEnd {
        turn_id,
        used: Some(used),
        used_seq: Some(used_seq),
        at: NonZeroU64::new(record::milliseconds(SystemTime::now())),
        claude: None,
    })
}

/// The sequence number of the history's last record, or 0.
fn last_seq(history: &History) -> u64 {
    history.entries().last().map_or(0, |entry| entry.seq)
}

/// The tool a call names.
enum Callee {
    /// One of cielR's own, with the path the call works on.
    Own {
        tool: &'static Tool,
        location: Option<PathBuf>,
    },
    Mcp(Found),
    /// None the thread is offered. The call fails.
    Unknown,
}

impl Callee {
    fn lane(&self) -> Lane {
        match self {
            Callee::Own { tool, .. } if !tool.read_only => Lane::Alone,
            Callee::Mcp(found) if !found.read_only => Lane::Alone,
            Callee::Mcp(_) => Lane::Remote,
            Callee::Own { .. } | Callee::Unknown => Lane::Read,
        }
    }
}

/// A call as `Event::ToolCall` and `Sink::permission` show it.
fn event_call<'a>(call: &'a Call, callee: &'a Callee) -> ToolCall<'a> {
    let (tool, location) = match callee {
        Callee::Own { tool, location } => (Some(*tool), location.as_deref()),
        Callee::Mcp(_) | Callee::Unknown => (None, None),
    };
    ToolCall {
        call_id: &call.call_id,
        namespace: call.namespace.as_deref(),
        name: &call.name,
        input: &call.input,
        tool,
        location,
        target: None,
        rejected: false,
        changed: &[],
        stops: None,
        writes: 0,
        grant: None,
    }
}

/// The cielR tool a call names, by namespace and name, if the thread's prefix offers it. A
/// thread offered no tools runs none.
fn resolve(call: &Call, offered: &[&'static Tool]) -> Option<&'static Tool> {
    call.tool()
        .filter(|tool| offered.iter().any(|t| t.id == tool.id))
}

impl Call {
    /// The cielR tool the call names, whether or not it was offered.
    fn tool(&self) -> Option<&'static Tool> {
        named(self.namespace.as_deref(), &self.name)
    }
}

fn named(namespace: Option<&str>, name: &str) -> Option<&'static Tool> {
    (namespace == Some(NAMESPACE)).then(|| tools::find(name))?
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

fn raw<T: Serialize + ?Sized>(value: &T) -> Box<RawValue> {
    serde_json::value::to_raw_value(value).expect("the value has only string keys")
}
