//! One ACP session: a thread, its config options, its mode, and the contract's turn rules
//! ("ACP: a turn" in `reference/contract.md`).
//!
//! **Prompts reach the engine one at a time, in the order they arrived** (`Session::prompt`).
//! A prompt that arrives while a turn takes steering joins it with `Thread::steer`. Otherwise it
//! starts a turn, and the next prompt waits until that turn started, so it steers into it
//! rather than racing it for the thread. A `/compact` prompt takes no steering: it waits until
//! every turn finished, and starts a turn of its own.
//!
//! **Each turn has a `View`**: what the ACP side knows of it. Its `Sink` sends the engine's
//! events as `session/update`s with the turn's id, answers a steered prompt once its message is
//! kept, and asks the user before a call runs. When the turn ends, `end` sends the turn end marker
//! if the engine sent none and the turn was seen, then `finish` answers the prompts still open.
//!
//! **A wake** is a turn no prompt started (`Session::wake_turns`): a background command ended
//! while no turn ran. Its `View` has no prompt to answer until one steers into it. Its marker is
//! always sent by `end`, which knows whether the turn failed.
//!
//! **A cancel** interrupts the thread and marks every turn not yet finished, so a turn that
//! starts after the cancel interrupts itself at its first event. A prompt still waiting for its
//! turn when the cancel arrives is answered `cancelled` without reaching the engine.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use tokio::sync::{MutexGuard, Notify};
use tokio::time::timeout;

use super::agent::{
    self, AgentNotification, AgentRequest, CompactionStatus, ConfigCategory, ConfigKind,
    ConfigOption, ConfigValue, ErrorClass, ErrorData, NoticeSeverity, PermissionOption,
    PermissionOptionKind, PlanEntry, PlanEntryStatus, PlanPriority, PromptMark, PromptResponse,
    ProposedPlan, RequestPermissionRequest, ResultBlock, SessionMode, SessionModes,
    SessionNotification, SessionUpdate, StopReason, TurnMark,
};
use super::cards;
use super::client::{PermissionOutcome, Request, RequestPermissionResponse};
use super::common::{CielrMeta, ContentBlock, SessionId, TurnId};
use super::json::LongText;
use super::jsonrpc::{RequestId, RpcError};
use super::models::{self, Models};
use super::peer::{Peer, Received};
use super::prompt::{self, Built};
use super::questions;
use crate::approvals::{self, Answers, Decision, Mode, ReviewModel, Verdict};
use crate::engine::{
    CompactionState, Ended, Event, Failure, Permission, Prompt, Sink, Steer, Stop, Thread,
    ToolCall, new_id,
};
use crate::identity::DISPLAY_NAME;
use crate::limits::{CONTEXT_SIZE_WAIT, TITLE_FILES};
use crate::mcp::toolbox::Servers;
use crate::mcp::user::Approvals;
use crate::model::Usage;
use crate::model::catalog::{self, ModelInfo};
use crate::prompt::catalog::Catalog;
use crate::session::record::{Subject, arrived};
use crate::tasks::{blocking, spawn_local};
use crate::tools::CancelSignal;
use crate::tools::user::{Question, Reply, TodoStatus};

/// The result of a call the user rejected.
const REJECTED: &str = "The user rejected this tool call.";

/// The result of a call whose permission request failed or got an answer cielR cannot read.
const UNANSWERED: &str = "The permission request failed, so the call did not run.";

pub struct Session<T> {
    peer: Rc<Peer>,
    id: String,
    pub thread: T,
    catalog: Arc<Catalog>,
    models: RefCell<Models>,
    mode: Cell<Mode>,
    answers: RefCell<Answers>,
    /// Counts the cancels, so a prompt that waited through one is cancelled too.
    cancels: Cell<u64>,
    next_prompt: Cell<u64>,
    /// The prompts that no turn has and that are not answered, in arrival order.
    waiting: RefCell<Vec<RequestId>>,
    /// Held by a prompt from its arrival until it reached the engine.
    delivery: tokio::sync::Mutex<()>,
    /// The prompts that arrived and did not reach the engine yet.
    arrivals: Rc<Arrivals>,
    /// The turn a new prompt steers into.
    current: RefCell<Option<Rc<View>>>,
    /// Every turn that has not finished, for a cancel.
    live: RefCell<Vec<Rc<View>>>,
    /// Signalled when the last live turn finished.
    idle: Notify,
    /// The session is closing. Ends `wake_turns`.
    stopped: CancelSignal,
}

/// What a turn the ACP side starts does.
enum Work {
    Prompt(Prompt),
    /// Tells the model of the background commands that ended.
    Wake,
    /// `/compact`, with the instructions for the summary.
    Compact(Option<String>),
}

/// Counts the prompts on their way to the engine.
#[derive(Default)]
struct Arrivals {
    count: Cell<usize>,
    /// A `/compact` waits for the running turn to end. The prompts behind it do not join that
    /// turn, so its review must not wait for them.
    held_back: Cell<bool>,
    changed: Notify,
}

impl Arrivals {
    /// Completes once no prompt that can join the running turn is on its way.
    async fn delivered(&self) {
        while self.count.get() > 0 && !self.held_back.get() {
            self.changed.notified().await;
        }
    }
}

/// One prompt on its way, until it is dropped.
struct Arrival {
    arrivals: Rc<Arrivals>,
    /// `Asked::order`.
    order: u64,
}

impl Arrival {
    fn new(arrivals: &Rc<Arrivals>) -> Arrival {
        arrivals.count.set(arrivals.count.get() + 1);
        Arrival {
            arrivals: arrivals.clone(),
            order: arrived(),
        }
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        self.arrivals.count.set(self.arrivals.count.get() - 1);
        self.arrivals.changed.notify_waiters();
    }
}

/// The ACP side of one engine turn.
struct View {
    /// No prompt started the turn, so its marker says when it failed.
    wake: bool,
    /// The contract's turn id, from `Event::TurnStarted` or a steer that joined.
    id: RefCell<Option<String>>,
    /// An update of the turn was sent, or an answer named it. From then on the turn ends with
    /// its marker and every answer names it.
    named: Cell<bool>,
    /// The turn's marker was sent.
    ended: Cell<bool>,
    /// When the first cancel arrived while the turn had not finished, as `Asked::order`.
    cancelled: Cell<Option<u64>>,
    started: Cell<bool>,
    on_start: Notify,
    /// The turn's model, set when the turn starts.
    model: OnceCell<ModelInfo>,
    /// The model's context window, when the turn learned it.
    window: Cell<Option<u64>>,
    /// Tokens of the requests since the last answer of the turn.
    usage: Cell<Tokens>,
    /// The turn's prompts not answered yet, in arrival order.
    open: RefCell<Vec<Open>>,
    /// The prompts the engine reported kept.
    kept: RefCell<Vec<u64>>,
}

/// A prompt of a turn that waits for its answer.
struct Open {
    request: RequestId,
    prompt: u64,
    /// A later prompt joined the turn: this one is answered `end_turn` once it is kept.
    early: bool,
}

/// The `usage` of a prompt's answer, summed over model requests.
#[derive(Clone, Copy, Default)]
struct Tokens {
    input: u64,
    cached: u64,
    output: u64,
    thought: u64,
}

impl Tokens {
    fn add(self, usage: Usage) -> Tokens {
        Tokens {
            input: self.input + usage.uncached_input + usage.cached_input,
            cached: self.cached + usage.cached_input,
            output: self.output + usage.output,
            thought: self.thought + usage.reasoning,
        }
    }

    fn wire(self) -> agent::Usage {
        agent::Usage {
            total_tokens: self.input + self.output,
            input_tokens: self.input,
            cached_read_tokens: self.cached,
            output_tokens: self.output,
            thought_tokens: self.thought,
        }
    }
}

impl View {
    fn new(wake: bool) -> View {
        View {
            wake,
            id: RefCell::new(None),
            named: Cell::new(false),
            ended: Cell::new(false),
            cancelled: Cell::new(None),
            started: Cell::new(false),
            on_start: Notify::new(),
            model: OnceCell::new(),
            window: Cell::new(None),
            usage: Cell::new(Tokens::default()),
            open: RefCell::new(Vec::new()),
            kept: RefCell::new(Vec::new()),
        }
    }

    /// The model's context window, the `size` of each `usage_update`, or 0 when unknown.
    fn size(&self) -> u64 {
        let known = self.model.get().and_then(|model| model.context_window);
        self.window.get().or(known).unwrap_or(0)
    }

    fn mark_started(&self) {
        self.started.set(true);
        self.on_start.notify_waiters();
    }

    /// Completes once the turn started or finished.
    async fn wait_started(&self) {
        loop {
            let notified = self.on_start.notified();
            if self.started.get() {
                return;
            }
            notified.await;
        }
    }

    /// Whether `answer` was read after a cancel, which had settled the request already. Both can
    /// come in one batch, before the turn sees the cancel.
    fn too_late(&self, answer: &Received) -> bool {
        (self.cancelled.get()).is_some_and(|cancelled| cancelled < answer.order)
    }

    /// The turn id an answer carries now.
    fn named_id(&self) -> Option<TurnId<'static>> {
        let id = self.id.borrow().clone()?;
        self.named.get().then_some(TurnId(Cow::Owned(id)))
    }
}

/// What `session/new` and `session/resume` make a session from.
pub struct Activation<T> {
    pub peer: Rc<Peer>,
    pub thread: T,
    pub catalog: Arc<Catalog>,
    pub models: Models,
}

/// How full the context of `thread` is, for a client other than Ciel that opens it. 0 is unknown.
pub async fn context_size(thread: &impl Thread) -> u64 {
    (timeout(CONTEXT_SIZE_WAIT, thread.context_size()).await).unwrap_or(0)
}

/// Offers the thread's model and fits its level to the choices the route now knows.
fn fit(models: &mut Models, thread: &impl Thread) {
    let settings = thread.settings();
    models.include(&settings.model);
    if let Some(model) = models.get(&settings.model)
        && model.efforts.is_some()
    {
        let effort = match settings.effort.as_deref() {
            Some(level) => models::kept_effort(model, level),
            None => models::first_effort(model),
        };
        if effort != settings.effort.as_deref() {
            thread.set_effort(effort);
        }
    }
}

impl<T: Thread + 'static> Session<T> {
    pub fn new(activation: Activation<T>) -> Session<T> {
        let Activation {
            peer,
            thread,
            catalog,
            mut models,
        } = activation;
        let settings = thread.settings();
        fit(&mut models, &thread);
        Session {
            peer,
            id: thread.id().to_owned(),
            catalog,
            models: RefCell::new(models),
            mode: Cell::new(settings.mode),
            thread,
            answers: RefCell::new(Answers::default()),
            cancels: Cell::new(0),
            next_prompt: Cell::new(1),
            waiting: RefCell::new(Vec::new()),
            delivery: tokio::sync::Mutex::new(()),
            arrivals: Rc::default(),
            current: RefCell::new(None),
            live: RefCell::new(Vec::new()),
            idle: Notify::new(),
            stopped: CancelSignal::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Offers `models` from now on, and tells the client when that changes the options. Ciel reads
    /// the list from `cielr status`, so it hears nothing, and the thread keeps a thinking level that
    /// Ciel still shows.
    pub fn offer(&self, mut models: Models) {
        if self.peer.client.get().ciel {
            models.include(&self.thread.settings().model);
            *self.models.borrow_mut() = models;
            return;
        }
        let before = self.config_options();
        fit(&mut models, &self.thread);
        *self.models.borrow_mut() = models;
        let config_options = self.config_options();
        if config_options != before {
            self.send(SessionUpdate::ConfigOptionUpdate { config_options }, None);
        }
    }

    /// Takes what a resume or a load sent. When the session `was_open` before, every `allow_always`
    /// ends.
    pub fn activated(&self, was_open: bool, servers: Servers) {
        if was_open {
            self.answers.take();
            fit(&mut self.models.borrow_mut(), &self.thread);
            self.thread.resumed();
        }
        self.thread.set_mcp_servers(servers);
    }

    /// Sends `available_commands_update`, once per activation.
    pub fn send_commands(&self) {
        self.send(
            SessionUpdate::AvailableCommandsUpdate {
                available_commands: self.catalog.available_commands(),
            },
            None,
        );
    }

    /// Sends a `context_size` that is not 0, once cielR knows the model's window.
    pub fn send_usage(&self, used: u64) {
        let models = self.models.borrow();
        let model = models.get(&self.thread.settings().model);
        if let Some(size) = model.and_then(|model| model.context_window) {
            self.send(SessionUpdate::UsageUpdate { used, size }, None);
        }
    }

    /// The `configOptions` of activation and `session/set_config_option` answers.
    pub fn config_options(&self) -> Vec<ConfigOption> {
        let settings = self.thread.settings();
        let models = self.models.borrow();
        let select = |id: &str, name: &str, category, current: &str, options| ConfigOption {
            id: id.to_owned(),
            name: name.to_owned(),
            category: Some(category),
            kind: ConfigKind::Select,
            current_value: current.to_owned(),
            options,
        };
        let value = |value: &str, name: &str| ConfigValue {
            value: value.to_owned(),
            name: name.to_owned(),
            description: None,
        };
        let details = !self.peer.client.get().ciel;
        let mode = |mode: &Mode| ConfigValue {
            description: details.then(|| mode.description().to_owned()),
            ..value(mode.id(), mode.label())
        };
        let mut options = vec![select(
            "model",
            "Model",
            ConfigCategory::Model,
            &settings.model,
            models.0.iter().map(|m| value(&m.id, &m.label)).collect(),
        )];
        let efforts = (models.get(&settings.model))
            .map(models::efforts)
            .unwrap_or_default();
        if let (Some(effort), false) = (&settings.effort, efforts.is_empty()) {
            options.push(select(
                "reasoningEffort",
                "Reasoning effort",
                ConfigCategory::ThoughtLevel,
                effort,
                efforts.iter().map(|e| value(e, e)).collect(),
            ));
        }
        options.push(select(
            "mode",
            "Mode",
            ConfigCategory::Mode,
            self.mode.get().id(),
            Mode::ALL.iter().map(mode).collect(),
        ));
        options
    }

    /// The mode option as ACP's session modes, for another client than Ciel.
    pub fn modes(&self) -> Option<SessionModes> {
        (!self.peer.client.get().ciel).then(|| self.session_modes())
    }

    /// Never part of its caller, so that a thread of Ciel holds none of it in memory.
    #[inline(never)]
    fn session_modes(&self) -> SessionModes {
        let mode = |mode: Mode| SessionMode {
            id: mode.id().to_owned(),
            name: mode.label().to_owned(),
            description: mode.description().to_owned(),
        };
        SessionModes {
            current_mode_id: self.mode.get().id().to_owned(),
            available_modes: Mode::ALL.into_iter().map(mode).collect(),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode.get()
    }

    /// Tells another client than Ciel of a mode it set, in the way it did not use: a client may
    /// show both. Never part of its caller, so that a thread of Ciel holds none of it in memory.
    #[inline(never)]
    pub fn send_mode(&self, by_set_mode: bool) {
        let update = if by_set_mode {
            SessionUpdate::ConfigOptionUpdate {
                config_options: self.config_options(),
            }
        } else {
            SessionUpdate::CurrentModeUpdate {
                current_mode_id: self.mode.get().id().to_owned(),
            }
        };
        self.send(update, None);
    }

    /// `session/set_config_option`, and `session/set_mode` for the mode. A value the option does
    /// not offer fails with `-32602`.
    pub fn set_option(&self, id: &str, value: &str) -> Result<(), RpcError> {
        let offers_not = |name: &str| {
            Err(RpcError::InvalidParams(format!(
                "The {name} option does not offer {value}."
            )))
        };
        match id {
            "model" => {
                let models = self.models.borrow();
                let Some(model) = models.get(value) else {
                    return offers_not("model");
                };
                self.thread.set_model(&model.id);
                // The thinking level stays when the new model offers it.
                let effort = self.thread.settings().effort;
                if effort.is_none_or(|e| !models::efforts(model).contains(&e)) {
                    self.thread.set_effort(models::first_effort(model));
                }
            }
            "reasoningEffort" => {
                let model = self.thread.settings().model;
                let models = self.models.borrow();
                let model = models.get(&model);
                let effort = match catalog::sent_level(value) {
                    sent if sent != value => model.and_then(|m| models::kept_effort(m, sent)),
                    _ => Some(value).filter(|value| {
                        let offered = model.map(models::efforts).unwrap_or_default();
                        offered.iter().any(|effort| effort == value)
                    }),
                };
                if effort.is_none() {
                    return offers_not("reasoning effort");
                }
                self.thread.set_effort(effort);
            }
            "mode" => {
                let Some(mode) = Mode::parse(value) else {
                    return offers_not("mode");
                };
                self.mode.set(mode);
                self.thread.set_mode(mode);
            }
            _ => {
                return Err(RpcError::InvalidParams(format!(
                    "cielR has no config option {id}."
                )));
            }
        }
        Ok(())
    }

    /// `session/prompt`: answers request `request` once its turn ends, or once a later prompt
    /// joined the turn and this one is kept. Call it when the request is read: a cancel read
    /// after it cancels it too.
    pub fn prompt(
        self: Rc<Self>,
        request: RequestId,
        content: Vec<ContentBlock<'static>>,
        sent: Option<Request>,
    ) -> impl Future<Output = ()> {
        let cancels = self.cancels.get();
        let arrival = Arrival::new(&self.arrivals);
        self.waiting.borrow_mut().push(request.clone());
        self.deliver(request, content, sent, cancels, arrival)
    }

    /// Delivers a prompt to the engine once the prompts before it are delivered. `cancels` is
    /// the count of cancels when it arrived. `arrival` counts it until the engine has it.
    async fn deliver(
        self: Rc<Self>,
        request: RequestId,
        content: Vec<ContentBlock<'static>>,
        sent: Option<Request>,
        cancels: u64,
        arrival: Arrival,
    ) {
        let _delivery = self.delivery.lock().await;
        let id = self.next_prompt.get();
        self.next_prompt.set(id + 1);
        let (latest, catalog) = (self.thread.latest(), self.catalog.clone());
        let built = blocking(move || prompt::build(id, content, sent, latest, &catalog)).await;
        if self.cancels.get() != cancels {
            return self.answer(request, Ok(Stop::Cancelled), Tokens::default(), false, None);
        }
        let prompt = match built {
            Ok(Built::Prompt(mut prompt)) => {
                if let Some(asked) = &mut prompt.asked {
                    asked.order = arrival.order;
                }
                prompt
            }
            Ok(Built::Compact(instructions)) => {
                drop(arrival);
                return self.compact(request, id, instructions, cancels).await;
            }
            Err(failure) => {
                return self.answer(request, Err(&failure), Tokens::default(), false, None);
            }
        };
        let current = self.current.borrow().clone();
        let prompt = match current {
            None => prompt,
            Some(view) => match self.thread.steer(prompt) {
                Ok(turn_id) => return self.join(&view, turn_id, request, id),
                Err(Steer::QueueFull(failure)) => {
                    return self.answer(request, Err(&failure), Tokens::default(), false, None);
                }
                Err(Steer::NoTurn(prompt)) => *prompt,
            },
        };
        let view = self.open_view(Some((request, id)));
        self.clone().start_turn(view.clone(), Work::Prompt(prompt));
        drop(arrival);
        view.wait_started().await;
    }

    /// A `/compact` prompt: its turn takes no steering, so it starts once every running turn
    /// has ended. The prompts after it wait.
    async fn compact(
        self: &Rc<Self>,
        request: RequestId,
        prompt: u64,
        instructions: Option<String>,
        cancels: u64,
    ) {
        self.arrivals.held_back.set(true);
        self.arrivals.changed.notify_waiters();
        self.wait_idle().await;
        self.arrivals.held_back.set(false);
        if self.cancels.get() != cancels {
            return self.answer(request, Ok(Stop::Cancelled), Tokens::default(), false, None);
        }
        let view = self.open_view(Some((request, prompt)));
        let work = Work::Compact(instructions);
        self.clone().start_turn(view.clone(), work);
        view.wait_started().await;
    }

    /// Starts a turn each time a background command ends while none runs, until the session is
    /// stopped. It goes through `delivery` like a prompt, so it never races one for the thread:
    /// a prompt that came first starts a turn that tells the model, and one that comes later
    /// steers into the wake.
    pub async fn wake_turns(self: Rc<Self>) {
        loop {
            tokio::select! {
                () = self.stopped.cancelled() => return,
                () = self.thread.wake_due() => {}
            }
            let _delivery = self.delivery.lock().await;
            if !self.thread.wakes() {
                continue;
            }
            self.wait_idle().await;
            if self.stopped.is_cancelled() {
                return;
            }
            let view = self.open_view(None);
            self.clone().start_turn(view.clone(), Work::Wake);
            view.wait_started().await;
        }
    }

    /// What `replay` needs: while it is held no turn starts, and a prompt waits. Fails while a turn or
    /// another replay runs.
    pub fn quiet(&self) -> Result<Quiet<'_>, Failure> {
        match self.delivery.try_lock() {
            Ok(delivery) if self.live.borrow().is_empty() => Ok(Quiet(delivery)),
            _ => Err(Failure {
                class: ErrorClass::SessionBusy,
                message: "The thread is open here, and a turn or another load of it runs. Load it \
                          afterwards."
                    .into(),
                retryable: true,
                reset_at: None,
            }),
        }
    }

    /// Sends the whole thread for `session/load`, without turn ids. Returns its `context_size`.
    pub async fn replay(&self, _quiet: Quiet<'_>) -> Result<u64, Failure> {
        let view = View::new(false);
        let sink = TurnSink::new(self, &view, false);
        let logged = self.thread.replay(&sink).await?;
        Ok(match context_size(&self.thread).await {
            // Another process has gone on with the thread since this one read it.
            0 => logged,
            used => used,
        })
    }

    /// The view of a new turn, the one a later prompt steers into. `prompt` starts it, or none
    /// for a wake.
    fn open_view(&self, prompt: Option<(RequestId, u64)>) -> Rc<View> {
        let view = Rc::new(View::new(prompt.is_none()));
        if let Some((request, _)) = &prompt {
            self.waits_no_more(request);
        }
        (view.open.borrow_mut()).extend(prompt.map(|(request, prompt)| Open {
            request,
            prompt,
            early: false,
        }));
        *self.current.borrow_mut() = Some(view.clone());
        self.live.borrow_mut().push(view.clone());
        view
    }

    /// A prompt `steer` took into `view`'s turn: every earlier open prompt is answered once it
    /// is kept.
    fn join(&self, view: &View, turn_id: String, request: RequestId, prompt: u64) {
        self.waits_no_more(&request);
        view.id.borrow_mut().get_or_insert(turn_id);
        let mut open = view.open.borrow_mut();
        for earlier in open.iter_mut() {
            earlier.early = true;
        }
        open.push(Open {
            request,
            prompt,
            early: false,
        });
        drop(open);
        self.answer_kept(view);
    }

    /// Answers each early prompt that is kept, `end_turn` with the usage so far.
    fn answer_kept(&self, view: &View) {
        let ready: Vec<Open> = {
            let kept = view.kept.borrow();
            let mut open = view.open.borrow_mut();
            let (ready, waiting) = std::mem::take(&mut *open)
                .into_iter()
                .partition(|o| o.early && kept.contains(&o.prompt));
            *open = waiting;
            ready
        };
        for open in ready {
            view.named.set(true);
            let usage = view.usage.take();
            self.answer(
                open.request,
                Ok(Stop::EndTurn),
                usage,
                true,
                view.named_id(),
            );
        }
    }

    fn start_turn(self: Rc<Self>, view: Rc<View>, work: Work) {
        spawn_local(self.run_turn(view, work));
    }

    async fn run_turn(self: Rc<Self>, view: Rc<View>, work: Work) {
        let sink = TurnSink::new(&self, &view, matches!(work, Work::Compact(_)));
        let ended = match work {
            Work::Prompt(prompt) => self.thread.turn(prompt, &sink).await,
            Work::Wake => self.thread.wake(&sink).await,
            Work::Compact(instructions) => {
                self.thread.compact(instructions.as_deref(), &sink).await
            }
        };
        self.finish(&view, ended);
        #[cfg(windows)]
        crate::tools::check_when_idle();
    }

    /// Sends the marker of `view`'s turn when none was sent and the turn was seen or is a wake
    /// that failed.
    fn end(&self, view: &View, result: Result<Stop, &Failure>) {
        let error = result
            .err()
            .filter(|_| view.wake)
            .map(|failure| *error_data(failure));
        if (view.named.get() || error.is_some()) && !view.ended.get() {
            let marker = SessionUpdate::UsageUpdate {
                used: self.thread.used(),
                size: view.size(),
            };
            self.send_marked(view, marker, true, error);
        }
    }

    /// Ends `view`'s turn, then answers its open prompts with the turn's result.
    fn finish(&self, view: &Rc<View>, ended: Ended) {
        if view.id.borrow().is_none() {
            *view.id.borrow_mut() = ended.turn_id;
        }
        self.end(view, ended.result.as_ref().copied());
        let open = view.open.take();
        for open in open {
            let kept = view.kept.borrow().contains(&open.prompt);
            let result = ended.result.as_ref().copied();
            self.answer(
                open.request,
                result,
                view.usage.take(),
                kept,
                view.named_id(),
            );
        }
        self.current
            .borrow_mut()
            .take_if(|current| Rc::ptr_eq(current, view));
        let mut live = self.live.borrow_mut();
        live.retain(|other| !Rc::ptr_eq(other, view));
        if live.is_empty() {
            self.idle.notify_waiters();
        }
        drop(live);
        view.mark_started();
    }

    /// `session/cancel`: interrupts the running turn, and marks every unfinished turn and
    /// every prompt still on its way. When no turn runs, one that waits for its time to start by
    /// itself sends no request.
    pub fn cancel(&self) {
        self.cancels.set(self.cancels.get() + 1);
        let order = arrived();
        for view in self.live.borrow().iter() {
            view.cancelled.set(view.cancelled.get().or(Some(order)));
        }
        self.thread.interrupt();
    }

    /// Cancels every turn and waits until all have finished and every prompt is answered, for
    /// `session/close` and the end of the process. No background command wakes the thread afterwards.
    pub async fn stop(&self) {
        self.stopped.cancel();
        self.cancel();
        // The prompts that still wait for it came first, and each is answered `cancelled`. A prompt
        // whose task has not started yet does not wait for it, and starts after a few rounds.
        loop {
            drop(self.delivery.lock().await);
            if self.waiting.borrow().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        self.wait_idle().await;
    }

    /// `_cielr/background_stop`: stops a command and sends its final update, unless the running
    /// turn did.
    pub async fn stop_command(&self, task_id: &str) -> Result<(), RpcError> {
        let exit = self.thread.stop_command(task_id).await;
        if let Some(exit) = exit.map_err(RpcError::InvalidParams)? {
            let exited = SessionUpdate::ToolCallUpdate(cards::background_exited(
                &exit,
                self.fences_output(),
            ));
            let running = (self.live.borrow().iter())
                .find(|view| view.id.borrow().is_some() && !view.ended.get())
                .cloned();
            match running {
                Some(view) => self.update(&view, exited),
                None => self.send(exited, None),
            }
        }
        Ok(())
    }

    /// Stops the thread's background commands and sends their final updates, outside any turn.
    pub async fn stop_commands(&self) {
        for exit in self.thread.stop_commands().await {
            let exited = cards::background_exited(&exit, self.fences_output());
            self.send(SessionUpdate::ToolCallUpdate(exited), None);
        }
    }

    /// Waits until every turn has finished.
    async fn wait_idle(&self) {
        loop {
            let idle = self.idle.notified();
            if self.live.borrow().is_empty() {
                return;
            }
            idle.await;
        }
    }

    fn waits_no_more(&self, request: &RequestId) {
        let mut waiting = self.waiting.borrow_mut();
        if let Some(at) = waiting.iter().position(|waits| waits == request) {
            waiting.remove(at);
        }
    }

    /// Answers every prompt that `stop` did not get to in time, for the end of the process.
    pub fn answer_rest(&self) {
        let live = self.live.borrow().clone();
        for view in live {
            let (turn_id, result) = (None, Ok(Stop::Cancelled));
            self.finish(&view, Ended { turn_id, result });
        }
        for request in self.waiting.take() {
            self.answer(request, Ok(Stop::Cancelled), Tokens::default(), false, None);
        }
    }

    /// Answers a prompt: a result with its stop reason and usage, or an error whose data says
    /// whether it was kept. `turn_id` is set when the answer names its turn.
    fn answer(
        &self,
        request: RequestId,
        result: Result<Stop, &Failure>,
        usage: Tokens,
        kept: bool,
        turn_id: Option<TurnId<'static>>,
    ) {
        self.waits_no_more(&request);
        match result {
            Ok(stop) => self.peer.answer(
                request,
                PromptResponse {
                    stop_reason: match stop {
                        Stop::EndTurn => StopReason::EndTurn,
                        Stop::Cancelled => StopReason::Cancelled,
                        Stop::MaxTokens => StopReason::MaxTokens,
                        Stop::Refusal => StopReason::Refusal,
                    },
                    usage: usage.wire(),
                    meta: CielrMeta {
                        cielr: PromptMark { kept, turn_id },
                    },
                },
            ),
            Err(failure) => {
                let mut data = error_data(failure);
                data.kept = Some(kept);
                data.turn_id = turn_id;
                self.peer.fail(Some(request), RpcError::Failed(data));
            }
        }
    }

    /// Sends one update of `view`'s turn, which names the turn from now on.
    fn update(&self, view: &View, update: SessionUpdate<'_>) {
        self.send_marked(view, update, false, None);
    }

    fn fences_output(&self) -> bool {
        let client = self.peer.client.get();
        !client.ciel && !client.t3_code
    }

    /// Shows `text` as a paragraph of the answer, for what the client has no update for.
    fn tell(&self, view: &View, text: &str) {
        let text = Cow::Owned(format!("\n\n{text}\n\n"));
        let content = ContentBlock::Text { text };
        self.update(view, SessionUpdate::AgentMessageChunk { content });
    }

    /// `turn_end` is set on the turn's last update, and `error` when it is a wake that failed. Only
    /// Ciel takes a size of 0 as unknown.
    fn send_marked(
        &self,
        view: &View,
        update: SessionUpdate<'_>,
        turn_end: bool,
        error: Option<ErrorData>,
    ) {
        view.named.set(true);
        view.ended.set(view.ended.get() || turn_end);
        if matches!(update, SessionUpdate::UsageUpdate { size: 0, .. })
            && !self.peer.client.get().ciel
        {
            return;
        }
        let id = view.id.borrow();
        let mark = id.as_deref().map(|id| CielrMeta {
            cielr: TurnMark {
                turn_id: TurnId(Cow::Borrowed(id)),
                turn_end,
                error,
            },
        });
        self.send(update, mark);
    }

    fn card<'a>(&self, call: &ToolCall<'a>) -> agent::ToolCall<'a> {
        match self.peer.client.get().ciel {
            true => cards::tool_call(call),
            false => cards::detailed_tool_call(call),
        }
    }

    fn send(&self, update: SessionUpdate<'_>, meta: Option<CielrMeta<TurnMark<'_>>>) {
        self.peer
            .notify(AgentNotification::SessionUpdate(SessionNotification {
                session_id: SessionId(Cow::Borrowed(&self.id)),
                update,
                meta,
            }));
    }

    /// Decides whether `call` may run, by the session's mode. In mode `auto` a call that
    /// `allow_always` does not cover goes to `review`, and the user is asked only when the
    /// reviewer did not approve it, or when they rejected the same call before.
    async fn permission(
        &self,
        view: &View,
        call: &ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        if view.cancelled.get().is_some() {
            return Permission::Cancel;
        }
        let settled = |mode| match self.answers.borrow().decide(mode, call) {
            Decision::Allow => Some(Permission::Allow),
            Decision::Covered => Some(Permission::Covered),
            Decision::Refuse(reason) => Some(Permission::Refuse(reason.to_owned())),
            Decision::Ask => None,
        };
        let mut mode = self.mode.get();
        if let Some(permission) = settled(mode) {
            return permission;
        }
        let mut unapproved = None;
        let mut accepts = Vec::new();
        if mode == Mode::Auto
            && !call.rejected
            && let Some(active) = view.model.get()
        {
            let model = approvals::review_model(&self.models.borrow().0, &active.id);
            let verdict = review(&model).await;
            // The user may have changed the mode while the review ran.
            mode = self.mode.get();
            if let Some(permission) = settled(mode) {
                return permission;
            }
            match verdict {
                Verdict::Allow { .. } if mode == Mode::Auto => return Permission::Allow,
                Verdict::Allow { .. } => {}
                Verdict::Block { reason, files } => {
                    unapproved = (mode == Mode::Auto).then_some(reason);
                    accepts = files;
                }
            }
        }
        let option = |kind, name: &str| PermissionOption {
            option_id: kind,
            name: name.to_owned(),
            kind,
        };
        let mut tool_call = self.card(call);
        if !self.peer.client.get().ciel {
            tool_call.content = cards::asked_change(call).await;
        }
        let title = tool_call.title.to_mut();
        let changed = self.answers.borrow().changed_since(mode, call);
        if !changed.is_empty() {
            let names = changed.iter().map(|change| change.name.as_str());
            let names = first_names(&names.collect::<Vec<_>>());
            title.push_str(&format!(
                " ({names} changed since you allowed this command)"
            ));
        }
        if !accepts.is_empty() {
            let names = first_names(&accepts);
            title.push_str(&format!(
                " (an allow also accepts the present content of {names})"
            ));
        }
        // The reason is one sentence that may end in a period, and the texts below add their own.
        let unapproved = unapproved
            .as_deref()
            .map(|reason| reason.trim_end_matches('.'));
        if let Some(reason) = unapproved {
            title.push_str(&format!(" (not approved by the reviewer: {reason})"));
        }
        let rejected = match unapproved {
            Some(reason) => format!("{REJECTED} The reviewer did not approve it: {reason}."),
            None => REJECTED.to_owned(),
        };
        let always = match call.grant {
            Some(_) if mode == Mode::Ask => "Allow this tool with any input for this session",
            _ => "Allow for this session",
        };
        let request = RequestPermissionRequest {
            session_id: SessionId(Cow::Borrowed(&self.id)),
            tool_call,
            options: vec![
                option(PermissionOptionKind::AllowOnce, "Allow once"),
                option(PermissionOptionKind::AllowAlways, always),
                option(PermissionOptionKind::RejectOnce, "Reject"),
            ],
        };
        let answer = self
            .peer
            .request(AgentRequest::RequestPermission(request))
            .await;
        if answer.as_ref().is_some_and(|answer| view.too_late(answer)) {
            return Permission::Cancel;
        }
        let outcome = answer
            .and_then(|answer| {
                serde_json::from_str::<RequestPermissionResponse>(answer.result.get()).ok()
            })
            .map(|answer| answer.outcome);
        // The user may have switched to a mode that refuses the call while the question was open.
        if let Some(PermissionOutcome::Selected { option_id }) = &outcome
            && *option_id != PermissionOptionKind::RejectOnce
            && let Decision::Refuse(reason) = self.answers.borrow().decide(self.mode.get(), call)
        {
            return Permission::Refuse(reason.to_owned());
        }
        match outcome {
            Some(PermissionOutcome::Selected { option_id }) => match option_id {
                PermissionOptionKind::AllowOnce => Permission::AllowOnce,
                PermissionOptionKind::AllowAlways => {
                    self.answers.borrow_mut().allow_always(mode, call);
                    Permission::AllowAlways
                }
                PermissionOptionKind::RejectOnce => Permission::Reject(rejected),
            },
            Some(PermissionOutcome::Cancelled) => Permission::Cancel,
            None => Permission::Refuse(UNANSWERED.to_owned()),
        }
    }

    /// Asks the user `questions` of `ask_user` call `call_id` in one form, when the client
    /// can show forms. A cancel of the turn ends the wait in the engine.
    async fn ask(&self, view: &View, call_id: &str, questions: &[Question]) -> Option<Reply> {
        let client = self.peer.client.get();
        if view.cancelled.get().is_some() || !client.forms {
            return None;
        }
        let form = questions::request(&self.id, call_id, questions, client.ciel);
        let answer = self.peer.request(AgentRequest::Elicitation(form)).await?;
        questions::answers(&answer, questions, client.ciel, client.agents_answer)
            .filter(|_| !view.too_late(&answer))
    }
}

/// At most `TITLE_FILES` of `names`, paths as JSON strings, and how many more there are.
fn first_names<T: AsRef<str>>(names: &[T]) -> String {
    let shown = names.iter().take(TITLE_FILES);
    let shown: Vec<String> = shown.map(|name| cards::quoted(name.as_ref())).collect();
    let shown = shown.join(", ");
    match names.len().saturating_sub(TITLE_FILES) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// The error data of a failure, without the prompt's `kept` and `turnId`.
pub fn error_data(failure: &Failure) -> Box<ErrorData> {
    Box::new(ErrorData {
        class: failure.class,
        message: failure.message.clone(),
        details: None,
        retryable: failure.retryable,
        kept: None,
        turn_id: None,
        reset_at: failure.reset_at.clone(),
        resets_at: None,
        session_id: None,
    })
}

/// Holds off every turn of a session.
pub struct Quiet<'s>(#[expect(dead_code)] MutexGuard<'s, ()>);

/// The `Sink` of one turn, or of a replay.
struct TurnSink<'s, T> {
    session: &'s Session<T>,
    view: &'s View,
    /// The turn is a `/compact`.
    compact: bool,
    /// The user's message a replay sends, from its next image on.
    message: RefCell<Message>,
}

#[derive(Default)]
struct Message {
    id: String,
    /// As `prompt::shown`.
    parts: VecDeque<Option<String>>,
}

impl<'s, T: Thread + 'static> TurnSink<'s, T> {
    fn new(session: &'s Session<T>, view: &'s View, compact: bool) -> TurnSink<'s, T> {
        TurnSink {
            session,
            view,
            compact,
            message: RefCell::default(),
        }
    }

    fn send_part(&self, content: ResultBlock<'_>) {
        let chunk = SessionUpdate::UserMessageChunk {
            message_id: Cow::Borrowed(&self.message.borrow().id),
            content,
        };
        self.session.update(self.view, chunk);
    }

    /// Sends the texts of the message up to its next image.
    fn send_texts(&self) {
        while let Some(text) = {
            let mut message = self.message.borrow_mut();
            message.parts.pop_front_if(|part| part.is_some()).flatten()
        } {
            self.send_part(ResultBlock::Text {
                text: LongText(text.into()),
            });
        }
    }
}

impl<T: Thread + 'static> Sink for TurnSink<'_, T> {
    fn event(&self, event: Event<'_>) {
        let (session, view) = (self.session, self.view);
        let text = |text| ContentBlock::Text {
            text: Cow::Borrowed(text),
        };
        match event {
            Event::TurnStarted { turn_id } => {
                *view.id.borrow_mut() = Some(turn_id.to_owned());
                if let Some(model) = session
                    .models
                    .borrow()
                    .get(&session.thread.settings().model)
                {
                    let _ = view.model.set(model.clone());
                }
                view.mark_started();
                // A cancel that came before the turn had started.
                if view.cancelled.get().is_some() {
                    session.thread.interrupt();
                }
            }
            Event::UserMessage { parts, asked, old } => {
                let parts = prompt::shown(parts, asked, old).into_iter();
                *self.message.borrow_mut() = Message {
                    id: new_id(),
                    parts: parts.map(|part| part.map(str::to_owned)).collect(),
                };
                self.send_texts();
            }
            Event::UserImage(image) => {
                let next = self.message.borrow_mut().parts.pop_front();
                // None left when the message is not shown.
                if next.is_some() {
                    self.send_part(cards::block(image));
                    self.send_texts();
                }
            }
            Event::Text(delta) => {
                let chunk = SessionUpdate::AgentMessageChunk {
                    content: text(delta),
                };
                session.update(view, chunk);
            }
            // The client has shown it.
            Event::TextLost { .. } => {}
            Event::Thinking(delta) => {
                let chunk = SessionUpdate::AgentThoughtChunk {
                    content: text(delta),
                };
                session.update(view, chunk);
            }
            Event::Kept { prompt } => {
                view.kept.borrow_mut().push(prompt);
                session.answer_kept(view);
            }
            Event::ToolCall(call) => {
                session.update(view, SessionUpdate::ToolCall(session.card(&call)));
            }
            Event::ToolRunning { call_id } => {
                let running = SessionUpdate::ToolCallUpdate(cards::running(call_id));
                session.update(view, running);
            }
            Event::ToolOutput { call_id, text } => {
                let output = cards::printed(call_id, text, session.fences_output());
                session.update(view, SessionUpdate::ToolCallUpdate(output));
            }
            Event::ToolDone { call_id, output } => {
                let done = SessionUpdate::ToolCallUpdate(cards::done(
                    call_id,
                    output,
                    session.fences_output(),
                ));
                session.update(view, done);
            }
            Event::ToolResult { call_id, output } => {
                let result = cards::result(call_id, output, session.fences_output());
                session.update(view, SessionUpdate::ToolCallUpdate(result));
            }
            Event::BackgroundStarted { call_id, task_id } => {
                let started = cards::background_started(call_id, task_id);
                session.update(view, SessionUpdate::ToolCallUpdate(started));
            }
            Event::BackgroundExited(exit) => {
                if session.peer.client.get().t3_code {
                    let call = cards::background_again(exit);
                    session.update(view, SessionUpdate::ToolCall(call));
                }
                let exited = cards::background_exited(exit, session.fences_output());
                session.update(view, SessionUpdate::ToolCallUpdate(exited));
            }
            Event::Todos(todos) => {
                let entries = (todos.iter())
                    .map(|todo| PlanEntry {
                        content: todo.content.clone(),
                        priority: PlanPriority::Medium,
                        status: match todo.status {
                            TodoStatus::Pending => PlanEntryStatus::Pending,
                            TodoStatus::InProgress => PlanEntryStatus::InProgress,
                            TodoStatus::Completed => PlanEntryStatus::Completed,
                        },
                    })
                    .collect();
                session.update(view, SessionUpdate::Plan { entries });
            }
            Event::PlanProposed { plan } if !session.peer.client.get().plans => {
                session.tell(view, plan);
            }
            Event::PlanProposed { plan } => {
                let plan = ProposedPlan::Markdown {
                    plan_id: new_id(),
                    content: plan.to_owned(),
                };
                session.update(view, SessionUpdate::PlanUpdate { plan });
            }
            Event::Usage {
                usage,
                used,
                turn_end,
            } => {
                view.usage.set(view.usage.get().add(usage));
                if turn_end && view.wake {
                    // `end` sends it, with the error if the turn fails after all.
                    return view.named.set(true);
                }
                let update = SessionUpdate::UsageUpdate {
                    used,
                    size: view.size(),
                };
                session.send_marked(view, update, turn_end, None);
            }
            Event::Window { model, tokens } => {
                view.window.set(Some(tokens));
                session.models.borrow_mut().learn_window(model, tokens);
            }
            Event::Notice { title, description } => {
                if !session.peer.client.get().notices {
                    return session.tell(view, &format!("[{DISPLAY_NAME}] {title}. {description}"));
                }
                let notice = SessionUpdate::Notice {
                    severity: NoticeSeverity::Warning,
                    title: title.into(),
                    description: description.into(),
                };
                session.update(view, notice);
            }
            Event::Compaction { id, state } => {
                if !session.peer.client.get().compactions {
                    // The turn of a `/compact` has nothing else to show.
                    if self.compact && matches!(state, CompactionState::Completed { .. }) {
                        let told = format!("[{DISPLAY_NAME}] The conversation is compacted.");
                        session.tell(view, &told);
                    }
                    return;
                }
                let (status, summary, error) = match state {
                    CompactionState::InProgress => (CompactionStatus::InProgress, None, None),
                    CompactionState::Completed { summary } => {
                        (CompactionStatus::Completed, Some(vec![text(summary)]), None)
                    }
                    CompactionState::Failed { error } => {
                        (CompactionStatus::Failed, None, Some(error.to_owned()))
                    }
                    CompactionState::Cancelled => (CompactionStatus::Cancelled, None, None),
                };
                let update = SessionUpdate::CompactionUpdate {
                    compaction_id: id.to_owned(),
                    status,
                    summary,
                    error,
                };
                session.update(view, update);
            }
        }
    }

    fn ended(&self, result: Result<Stop, &Failure>) {
        self.session.end(self.view, result);
    }

    async fn permission(
        &self,
        call: &ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        self.session.permission(self.view, call, review).await
    }

    fn has_allowed(&self, subject: &Subject) -> bool {
        self.session.answers.borrow().has(subject)
    }

    async fn delivered(&self) {
        self.session.arrivals.delivered().await;
    }

    async fn ask(&self, call_id: &str, questions: &[Question]) -> Option<Reply> {
        self.session.ask(self.view, call_id, questions).await
    }

    fn shows_questions(&self) -> bool {
        let client = self.session.peer.client.get();
        // Without forms Ciel's user leaves the questions unanswered.
        client.forms || client.ciel
    }

    fn shows_output(&self) -> bool {
        !self.session.peer.client.get().ciel
    }

    fn approvals(&self) -> Approvals {
        let client = self.session.peer.client.get();
        match (client.ciel, client.t3_code) {
            (true, _) => Approvals::ForGood,
            (_, true) => Approvals::Never,
            _ => Approvals::ForSession,
        }
    }

    fn window(&self) -> u64 {
        self.view.size()
    }

    fn efforts(&self) -> Option<&[String]> {
        self.view.model.get()?.efforts.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use tokio::sync::oneshot;

    use super::{Arrival, Arrivals};

    #[tokio::test(flavor = "current_thread")]
    async fn a_prompt_is_awaited_until_the_last_that_arrived_is_delivered() {
        let arrivals = Rc::new(Arrivals::default());
        let [first, second] = [Arrival::new(&arrivals), Arrival::new(&arrivals)];
        let (sender, mut delivered) = oneshot::channel();
        let wait = async {
            arrivals.delivered().await;
            sender.send(()).unwrap();
        };
        let deliver = async {
            for arrival in [first, second] {
                tokio::task::yield_now().await;
                assert!(delivered.try_recv().is_err());
                drop(arrival);
            }
        };
        tokio::join!(wait, deliver);
        assert!(delivered.try_recv().is_ok());
    }
}
