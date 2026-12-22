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
//! kept, and asks the user before a call runs. When the turn ends, `finish` sends the turn end
//! marker if the engine sent none and the turn was seen, then answers the prompts still open.
//!
//! **A cancel** interrupts the thread and marks every turn not yet finished, so a turn that
//! starts after the cancel interrupts itself at its first event. A prompt still waiting for its
//! turn when the cancel arrives is answered `cancelled` without reaching the engine.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use tokio::sync::Notify;

use super::agent::{
    self, AgentNotification, AgentRequest, CompactionStatus, ConfigCategory, ConfigKind,
    ConfigOption, ConfigValue, ErrorData, NoticeSeverity, PermissionOption, PermissionOptionKind,
    PlanEntry, PlanEntryStatus, PlanPriority, PromptMark, PromptResponse, ProposedPlan,
    RequestPermissionRequest, SessionNotification, SessionUpdate, StopReason, TurnMark,
};
use super::cards;
use super::client::{PermissionOutcome, RequestPermissionResponse};
use super::common::{CielrMeta, ContentBlock, SessionId, TurnId};
use super::jsonrpc::{RequestId, RpcError};
use super::models::{self, Models};
use super::peer::Peer;
use super::prompt::{self, Built};
use super::questions;
use crate::approvals::{self, Answers, Decision, Mode, ReviewModel, Verdict};
use crate::engine::{
    CompactionState, Ended, Event, Failure, Permission, Prompt, Sink, Steer, Stop, Thread,
    ToolCall, new_id,
};
use crate::model::Usage;
use crate::prompt::catalog::Catalog;
use crate::tools::user::{Question, TodoStatus};

/// The result of a call the user rejected.
const REJECTED: &str = "The user rejected this tool call.";

pub struct Session<T> {
    peer: Rc<Peer>,
    id: String,
    pub thread: T,
    catalog: Arc<Catalog>,
    models: Models,
    /// The client takes `compaction_update`.
    compaction: bool,
    /// The client takes `notice`.
    notices: bool,
    mode: Cell<Mode>,
    answers: RefCell<Answers>,
    /// Counts the cancels, so a prompt that waited through one is cancelled too.
    cancels: Cell<u64>,
    next_prompt: Cell<u64>,
    /// Held by a prompt from its arrival until it reached the engine.
    delivery: tokio::sync::Mutex<()>,
    /// The turn a new prompt steers into.
    current: RefCell<Option<Rc<View>>>,
    /// Every turn that has not finished, for a cancel.
    live: RefCell<Vec<Rc<View>>>,
    /// Signalled when the last live turn finished.
    idle: Notify,
}

/// What a turn the ACP side starts does.
enum Work {
    Prompt(Prompt),
    /// `/compact`, with the instructions for the summary.
    Compact(Option<String>),
}

/// The ACP side of one engine turn.
struct View {
    /// The contract's turn id, from `Event::TurnStarted` or a steer that joined.
    id: RefCell<Option<String>>,
    /// An update of the turn was sent, or an answer named it. From then on the turn ends with
    /// its marker and every answer names it.
    named: Cell<bool>,
    /// The engine's last `Event::Usage` carried `turn_end`.
    ended: Cell<bool>,
    /// A cancel arrived while the turn had not finished.
    cancelled: Cell<bool>,
    started: Cell<bool>,
    on_start: Notify,
    /// The model's context window, the `size` of each `usage_update`.
    size: u64,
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
    fn new(size: u64) -> View {
        View {
            id: RefCell::new(None),
            named: Cell::new(false),
            ended: Cell::new(false),
            cancelled: Cell::new(false),
            started: Cell::new(false),
            on_start: Notify::new(),
            size,
            usage: Cell::new(Tokens::default()),
            open: RefCell::new(Vec::new()),
            kept: RefCell::new(Vec::new()),
        }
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
    /// The client offered the `session.compaction` capability.
    pub compaction: bool,
    /// The client offered the `session.notices` capability.
    pub notices: bool,
}

impl<T: Thread + 'static> Session<T> {
    pub fn new(activation: Activation<T>) -> Session<T> {
        let Activation {
            peer,
            thread,
            catalog,
            mut models,
            compaction,
            notices,
        } = activation;
        let settings = thread.settings();
        models.include(&settings.model);
        Session {
            peer,
            id: thread.id().to_owned(),
            catalog,
            models,
            compaction,
            notices,
            mode: Cell::new(settings.mode),
            thread,
            answers: RefCell::new(Answers::default()),
            cancels: Cell::new(0),
            next_prompt: Cell::new(1),
            delivery: tokio::sync::Mutex::new(()),
            current: RefCell::new(None),
            live: RefCell::new(Vec::new()),
            idle: Notify::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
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

    /// The `configOptions` of activation and `session/set_config_option` answers.
    pub fn config_options(&self) -> Vec<ConfigOption> {
        let settings = self.thread.settings();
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
        };
        let mut options = vec![select(
            "model",
            "Model",
            ConfigCategory::Model,
            &settings.model,
            self.models
                .0
                .iter()
                .map(|m| value(&m.id, &m.label))
                .collect(),
        )];
        let efforts = (self.models.get(&settings.model))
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
            Mode::ALL.iter().map(|m| value(m.id(), m.label())).collect(),
        ));
        options
    }

    /// `session/set_config_option`. A value the option does not offer fails with `-32602`.
    pub fn set_option(&self, id: &str, value: &str) -> Result<Vec<ConfigOption>, RpcError> {
        let offers_not = |name: &str| {
            Err(RpcError::InvalidParams(format!(
                "The {name} option does not offer {value}."
            )))
        };
        match id {
            "model" => {
                let Some(model) = self.models.get(value) else {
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
                let offered = self.models.get(&model).map(models::efforts);
                if !offered.unwrap_or_default().iter().any(|e| e == value) {
                    return offers_not("reasoning effort");
                }
                self.thread.set_effort(Some(value));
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
        Ok(self.config_options())
    }

    /// `session/prompt`: answers request `request` once its turn ends, or once a later prompt
    /// joined the turn and this one is kept. Call it when the request is read: a cancel read
    /// after it cancels it too.
    pub fn prompt(
        self: Rc<Self>,
        request: RequestId,
        content: Vec<ContentBlock<'static>>,
    ) -> impl Future<Output = ()> {
        let cancels = self.cancels.get();
        self.deliver(request, content, cancels)
    }

    /// Delivers a prompt to the engine once the prompts before it are delivered. `cancels` is
    /// the count of cancels when it arrived.
    async fn deliver(
        self: Rc<Self>,
        request: RequestId,
        content: Vec<ContentBlock<'static>>,
        cancels: u64,
    ) {
        let _delivery = self.delivery.lock().await;
        let id = self.next_prompt.get();
        self.next_prompt.set(id + 1);
        let (latest, catalog) = (self.thread.latest(), self.catalog.clone());
        let built =
            tokio::task::spawn_blocking(move || prompt::build(id, content, latest, &catalog))
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        if self.cancels.get() != cancels {
            return self.answer(request, Ok(Stop::Cancelled), Tokens::default(), false, None);
        }
        let prompt = match built {
            Ok(Built::Prompt(prompt)) => prompt,
            Ok(Built::Compact(instructions)) => {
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
        let view = self.open_view(request, id);
        tokio::task::spawn_local(self.clone().run_turn(view.clone(), Work::Prompt(prompt)));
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
        self.wait_idle().await;
        if self.cancels.get() != cancels {
            return self.answer(request, Ok(Stop::Cancelled), Tokens::default(), false, None);
        }
        let view = self.open_view(request, prompt);
        let work = Work::Compact(instructions);
        tokio::task::spawn_local(self.clone().run_turn(view.clone(), work));
        view.wait_started().await;
    }

    /// The view of a new turn for prompt `prompt`, the turn a later prompt steers into.
    fn open_view(&self, request: RequestId, prompt: u64) -> Rc<View> {
        let size = (self.models.get(&self.thread.settings().model))
            .and_then(|model| model.context_window)
            .unwrap_or(0);
        let view = Rc::new(View::new(size));
        view.open.borrow_mut().push(Open {
            request,
            prompt,
            early: false,
        });
        *self.current.borrow_mut() = Some(view.clone());
        self.live.borrow_mut().push(view.clone());
        view
    }

    /// A prompt `steer` took into `view`'s turn: every earlier open prompt is answered once it
    /// is kept.
    fn join(&self, view: &View, turn_id: String, request: RequestId, prompt: u64) {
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

    async fn run_turn(self: Rc<Self>, view: Rc<View>, work: Work) {
        let sink = TurnSink {
            session: &self,
            view: &view,
        };
        let ended = match work {
            Work::Prompt(prompt) => self.thread.turn(prompt, &sink).await,
            Work::Compact(instructions) => {
                self.thread.compact(instructions.as_deref(), &sink).await
            }
        };
        self.finish(&view, ended);
    }

    /// Ends `view`'s turn: sends its marker when the engine sent none and the turn was seen,
    /// then answers its open prompts with the turn's result.
    fn finish(&self, view: &Rc<View>, ended: Ended) {
        if view.id.borrow().is_none() {
            *view.id.borrow_mut() = ended.turn_id;
        }
        if view.named.get() && !view.ended.get() {
            let marker = SessionUpdate::UsageUpdate {
                used: self.thread.used(),
                size: view.size,
            };
            self.update(view, marker, true);
        }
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
    /// every prompt still on its way. Does nothing when no turn runs.
    pub fn cancel(&self) {
        self.cancels.set(self.cancels.get() + 1);
        for view in self.live.borrow().iter() {
            view.cancelled.set(true);
        }
        self.thread.interrupt();
    }

    /// Cancels every turn and waits until all have finished, for `session/close` and the end
    /// of the process.
    pub async fn stop_turns(&self) {
        self.cancel();
        self.wait_idle().await;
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
    fn update(&self, view: &View, update: SessionUpdate<'_>, turn_end: bool) {
        view.named.set(true);
        let id = view.id.borrow();
        let mark = id.as_deref().map(|id| CielrMeta {
            cielr: TurnMark {
                turn_id: TurnId(Cow::Borrowed(id)),
                turn_end,
            },
        });
        self.send(update, mark);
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
        if view.cancelled.get() {
            return Permission::Cancel;
        }
        let settled = |mode| match self.answers.borrow().decide(mode, call) {
            Decision::Allow => Some(Permission::Allow),
            Decision::Refuse(reason) => Some(Permission::Reject(reason.to_owned())),
            Decision::Ask => None,
        };
        let mut mode = self.mode.get();
        if let Some(permission) = settled(mode) {
            return permission;
        }
        let mut unapproved = None;
        if mode == Mode::Auto && !self.answers.borrow().was_rejected(call) {
            let thread_model = self.thread.settings().model;
            let model = approvals::review_model(None, &self.models.0, &thread_model);
            let verdict = review(&model).await;
            // The user may have changed the mode while the review ran.
            mode = self.mode.get();
            if let Some(permission) = settled(mode) {
                return permission;
            }
            if mode == Mode::Auto {
                match verdict {
                    Verdict::Allow => return Permission::Allow,
                    Verdict::Block { reason } => unapproved = Some(reason),
                }
            }
        }
        let option = |kind, name: &str| PermissionOption {
            option_id: kind,
            name: name.to_owned(),
            kind,
        };
        let mut tool_call = cards::tool_call(call);
        // The reason is one sentence that may end in a period, and the texts below add their own.
        let unapproved = unapproved
            .as_deref()
            .map(|reason| reason.trim_end_matches('.'));
        if let Some(reason) = unapproved {
            tool_call.title = Cow::Owned(format!(
                "{} (not approved by the reviewer: {reason})",
                tool_call.title
            ));
        }
        let rejected = match unapproved {
            Some(reason) => format!("{REJECTED} The reviewer did not approve it: {reason}."),
            None => REJECTED.to_owned(),
        };
        let request = RequestPermissionRequest {
            session_id: SessionId(Cow::Borrowed(&self.id)),
            tool_call,
            options: vec![
                option(PermissionOptionKind::AllowOnce, "Allow once"),
                option(PermissionOptionKind::AllowAlways, "Allow for this session"),
                option(PermissionOptionKind::RejectOnce, "Reject"),
            ],
        };
        let answer = self
            .peer
            .request(AgentRequest::RequestPermission(request))
            .await;
        let outcome = answer
            .and_then(|raw| serde_json::from_str::<RequestPermissionResponse>(raw.get()).ok())
            .map(|answer| answer.outcome);
        // The user may have switched to a mode that refuses the call while the question was open.
        if let Some(PermissionOutcome::Selected { option_id }) = &outcome
            && *option_id != PermissionOptionKind::RejectOnce
            && let Decision::Refuse(reason) = self.answers.borrow().decide(self.mode.get(), call)
        {
            return Permission::Reject(reason.to_owned());
        }
        match outcome {
            Some(PermissionOutcome::Selected { option_id }) => match option_id {
                PermissionOptionKind::AllowOnce => Permission::Allow,
                PermissionOptionKind::AllowAlways => {
                    self.answers.borrow_mut().allow_always(mode, call);
                    Permission::Allow
                }
                PermissionOptionKind::RejectOnce => {
                    self.answers.borrow_mut().reject(call);
                    Permission::Reject(rejected)
                }
            },
            Some(PermissionOutcome::Cancelled) => Permission::Cancel,
            // An error answer, or one cielR cannot read, refuses the call.
            None => {
                self.answers.borrow_mut().reject(call);
                Permission::Reject(rejected)
            }
        }
    }

    /// Asks the user `questions` of `ask_user` call `call_id` in one form, when the client
    /// can show forms. A cancel of the turn ends the wait in the engine.
    async fn ask(
        &self,
        view: &View,
        call_id: &str,
        questions: &[Question],
    ) -> Option<Vec<Vec<String>>> {
        if view.cancelled.get() || !self.peer.forms.get() {
            return None;
        }
        let form = questions::request(&self.id, call_id, questions);
        let answer = self.peer.request(AgentRequest::Elicitation(form)).await?;
        questions::answers(&answer, questions)
    }
}

/// The error data of a failure, without the prompt's `kept` and `turnId`.
pub fn error_data(failure: &Failure) -> ErrorData {
    ErrorData {
        class: failure.class,
        message: failure.message.clone(),
        retryable: failure.retryable,
        kept: None,
        turn_id: None,
        reset_at: failure.reset_at.clone(),
    }
}

/// The `Sink` of one turn.
struct TurnSink<'s, T> {
    session: &'s Session<T>,
    view: &'s View,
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
                view.mark_started();
                // A cancel that came before the turn had started.
                if view.cancelled.get() {
                    session.thread.interrupt();
                }
            }
            Event::Text(delta) => {
                let chunk = SessionUpdate::AgentMessageChunk {
                    content: text(delta),
                };
                session.update(view, chunk, false);
            }
            Event::Thinking(delta) => {
                let chunk = SessionUpdate::AgentThoughtChunk {
                    content: text(delta),
                };
                session.update(view, chunk, false);
            }
            Event::Kept { prompt } => {
                view.kept.borrow_mut().push(prompt);
                session.answer_kept(view);
            }
            Event::ToolCall(call) => {
                session.update(
                    view,
                    SessionUpdate::ToolCall(cards::tool_call(&call)),
                    false,
                );
            }
            Event::ToolRunning { call_id } => {
                let running = SessionUpdate::ToolCallUpdate(cards::running(call_id));
                session.update(view, running, false);
            }
            Event::ToolDone { call_id, output } => {
                let done = SessionUpdate::ToolCallUpdate(cards::done(call_id, output));
                session.update(view, done, false);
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
                session.update(view, SessionUpdate::Plan { entries }, false);
            }
            Event::PlanProposed { plan } => {
                let plan = ProposedPlan::Markdown {
                    plan_id: new_id(),
                    content: plan.to_owned(),
                };
                session.update(view, SessionUpdate::PlanUpdate { plan }, false);
            }
            Event::Usage {
                usage,
                used,
                turn_end,
            } => {
                view.usage.set(view.usage.get().add(usage));
                view.ended.set(turn_end);
                let update = SessionUpdate::UsageUpdate {
                    used,
                    size: view.size,
                };
                session.update(view, update, turn_end);
            }
            Event::Notice { title, description } => {
                if !session.notices {
                    return;
                }
                let notice = SessionUpdate::Notice {
                    severity: NoticeSeverity::Warning,
                    title: title.into(),
                    description: description.into(),
                };
                session.update(view, notice, false);
            }
            Event::Compaction { id, state } => {
                if !session.compaction {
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
                session.update(view, update, false);
            }
        }
    }

    async fn permission(
        &self,
        call: &ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        self.session.permission(self.view, call, review).await
    }

    async fn ask(&self, call_id: &str, questions: &[Question]) -> Option<Vec<Vec<String>>> {
        self.session.ask(self.view, call_id, questions).await
    }

    fn window(&self) -> u64 {
        self.view.size
    }
}
