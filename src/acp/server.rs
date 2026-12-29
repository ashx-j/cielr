//! `cielr acp --route <id>`: reads the client's lines, runs each request, and keeps the
//! process's sessions.
//!
//! The main loop reads one batch of lines at a time (`stdio::Input`) and handles every line
//! of it before it waits again. A request that does file or network work runs as a task of its
//! own, so a `session/cancel` or an answer to a permission request is read while a prompt runs.
//! When stdin closes, when a write to stdout fails, or at a signal to end, every turn is cancelled,
//! which kills the commands its tools run, every session is closed, which kills its background
//! commands, a token refresh still running is awaited so a rotated token is saved, and the process
//! exits. Without such a refresh it is gone within 1 s.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use serde_json::json;
use serde_json::value::RawValue;
use tokio::sync::Notify;

use super::SIGN_IN_FLAG;
use super::agent::{
    AgentCapabilities, AuthMethod, ConfigOptionsResponse, ErrorClass, Implementation,
    InitializeResponse, ListSessionsResponse, McpCapabilities, NewSessionResponse,
    PromptCapabilities, SessionCapabilities, SessionInfo, WireMark,
};
use super::client::{
    Client, ClientNotification, ClientRequest, CutImage, ForkSessionRequest, HttpMcpServer,
    ListSessionsRequest, McpServer, NamedValue, StdioMcpServer, take_images, uncut,
};
use super::common::{CielrMeta, ContentBlock, Empty, SessionId};
use super::jsonrpc::{Envelope, RequestId, RpcError};
use super::models::{self, Models};
use super::peer::Peer;
use super::session::{Activation, Session, context_size, error_data};
use super::stdio::{Input, Line, Out};
use crate::approvals::Mode;
use crate::auth::default_route;
use crate::auth::route::SignIn;
use crate::engine::{Engine, Failure, NewThread, Settings, Thread, ToolSet, new_id};
use crate::identity::{self, DISPLAY_NAME, NAME};
use crate::limits::{ACP_EXIT_WAIT, ACP_LINE_MAX_BYTES};
use crate::mcp::toolbox::{HttpServer, Servers};
use crate::model::responses::iso_8601;
use crate::prompt::catalog::Catalog;
use crate::prompt::instructions::Homes;
use crate::session::list::Cursor;
use crate::session::{self, Paths, history, prune};
#[cfg(unix)]
use crate::signals::Signals;
use crate::status::{Route, Sources};
use crate::tasks::{self, blocking, spawn_local};
use crate::tools::CancelSignal;

/// A `session/close` and the session it closes, if one is open.
type Close<T> = (RequestId, Option<Rc<Session<T>>>);

/// The process's state: its engine, the client, and the open sessions by id.
pub struct Agent<E: Engine> {
    engine: E,
    /// `None` on the route `claude`, where Claude Code keeps the sign-in.
    sign_in: Option<SignIn>,
    peer: Rc<Peer>,
    home: PathBuf,
    homes: Homes,
    route: Route,
    /// The arguments name the route. Else it is the default one.
    route_named: bool,
    /// The default route is not yet kept for the threads to come.
    keeps_route: Cell<bool>,
    sessions: RefCell<HashMap<String, Rc<Session<E::Thread>>>>,
    /// The threads that a load, a resume or a delete opens or deletes now. Another one of the same
    /// thread waits.
    reserved: RefCell<Vec<String>>,
    /// Signalled when one of them is free again.
    freed: Notify,
    /// Each load from its request on. An ended one stays until the next.
    loads: RefCell<Vec<Rc<Load>>>,
    /// The `session/close` requests that run, whose sessions are no longer in `sessions`.
    closes: RefCell<Vec<Close<E::Thread>>>,
    /// Signalled when one of them was answered.
    closed: Notify,
    /// The session the last `session/new` made, until it has a prompt. A fork drops it.
    unprompted: RefCell<Option<String>>,
    /// The client said who it is. No session opens before, and nothing changes it after.
    initialized: Cell<bool>,
}

impl<E: Engine + 'static> Agent<E> {
    pub fn new(
        engine: E,
        sign_in: Option<SignIn>,
        home: PathBuf,
        homes: Homes,
        (route, route_named): (Route, bool),
    ) -> Agent<E> {
        Agent {
            engine,
            sign_in,
            peer: Rc::new(Peer::new(Out::start())),
            home,
            homes,
            route,
            route_named,
            keeps_route: Cell::new(!route_named),
            sessions: RefCell::new(HashMap::new()),
            reserved: RefCell::default(),
            freed: Notify::new(),
            loads: RefCell::default(),
            closes: RefCell::new(Vec::new()),
            closed: Notify::new(),
            unprompted: RefCell::new(None),
            initialized: Cell::new(false),
        }
    }

    /// Serves stdin until it closes, stdout breaks or a signal to end comes, then ends every session.
    pub async fn serve(self: Rc<Self>) {
        let mut lines = Input::start(ACP_LINE_MAX_BYTES);
        let terminated = terminated();
        tokio::pin!(terminated);
        loop {
            let batch = tokio::select! {
                batch = lines.next() => batch,
                () = self.peer.broken() => None,
                () = &mut terminated => None,
            };
            let Some(batch) = batch else {
                break;
            };
            for line in batch {
                match line {
                    Line::Text(line) => self.dispatch(line),
                    Line::TooLong(start) => self.peer.fail(
                        RequestId::of_cut_request(&start),
                        RpcError::Failed(error_data(&Failure::internal(format!(
                            "A line is longer than {ACP_LINE_MAX_BYTES} bytes."
                        )))),
                    ),
                }
            }
        }
        // The requests of the last batch start only when the runtime turns to their tasks.
        tokio::task::yield_now().await;
        self.loads
            .take()
            .iter()
            .for_each(|load| load.ended.cancel());
        let sessions: Vec<_> = self.sessions.borrow_mut().drain().map(|(_, s)| s).collect();
        let closing = sessions.iter().map(|session| async move {
            session.stop().await;
            let _ = session.thread.close().await;
        });
        let ending = async {
            futures_join(closing).await;
            while !self.closes.borrow().is_empty() {
                self.closed.notified().await;
            }
        };
        if (tokio::time::timeout(ACP_EXIT_WAIT, ending).await).is_err() {
            self.answer_rest(&sessions);
        }
        // Before the refreshes, so nothing that still ends meanwhile sends a line after its answer.
        self.peer.finish(ACP_EXIT_WAIT);
        if let Some(sign_in) = &self.sign_in {
            sign_in.finish_refreshes().await;
        }
    }

    /// Answers what a slow disk or a log that another process holds kept `sessions` and the closes
    /// from answering in time. What their commands still run ends with the process.
    fn answer_rest(&self, sessions: &[Rc<Session<E::Thread>>]) {
        for session in sessions {
            session.answer_rest();
        }
        for (request, session) in self.closes.take() {
            let result = session.map_or(Ok(()), |session| {
                session.answer_rest();
                session.thread.unfinished_close()
            });
            self.answer_close(request, result);
        }
    }

    fn dispatch(self: &Rc<Self>, mut line: Vec<u8>) {
        let images = take_images(&mut line);
        self.handle(line, images);
    }

    /// Handles a line that `images` were cut out of.
    fn handle(self: &Rc<Self>, mut line: Vec<u8>, images: Vec<CutImage>) {
        let Ok(envelope) = serde_json::from_slice::<Envelope>(&line) else {
            let error = RpcError::ParseError("The line is not a JSON-RPC message.".into());
            return self.peer.fail(None, error);
        };
        match (envelope.id, envelope.method.as_deref()) {
            (Some(id), Some(method)) => {
                let params = envelope.params.unwrap_or(empty_params());
                match ClientRequest::parse(method, params) {
                    _ if method == "session/set_mode" && self.peer.client.get().ciel => {
                        self.peer.fail(Some(id), no_method(method));
                    }
                    Ok(Some(mut request)) => {
                        if let ClientRequest::Prompt(prompt) = &mut request {
                            prompt.put_images(images);
                        }
                        self.request(id, request);
                    }
                    Ok(None) => self.peer.fail(Some(id), no_method(method)),
                    // The error names a column, which has to be the one in the client's line.
                    Err(_) if !images.is_empty() => {
                        uncut(&mut line, images);
                        self.handle(line, Vec::new());
                    }
                    Err(error) => self.peer.fail(
                        Some(id),
                        RpcError::InvalidParams(format!("The params of {method}: {error}.")),
                    ),
                }
            }
            (None, Some(method)) => {
                let params = envelope.params.unwrap_or(empty_params());
                if let Ok(Some(notification)) = ClientNotification::parse(method, params) {
                    self.notification(notification);
                }
            }
            (Some(id), None) => self.peer.answered(&id, envelope.result),
            // What some clients answer to a notification they do not know. An error gets no answer.
            (None, None) if envelope.error.is_some() && !self.peer.client.get().ciel => {}
            (None, None) => self.peer.fail(
                None,
                RpcError::InvalidRequest("The line has no method and no id.".into()),
            ),
        }
    }

    fn request(self: &Rc<Self>, id: RequestId, request: ClientRequest) {
        let agent = self.clone();
        let from_ciel = self.peer.client.get().ciel;
        let initialized = self.initialized.get();
        match request {
            ClientRequest::Initialize(_) if initialized => {
                let error = RpcError::InvalidRequest("The connection is initialized.".into());
                self.peer.fail(Some(id), error);
            }
            _ if !initialized && !matches!(request, ClientRequest::Initialize(_)) => {
                let error = RpcError::InvalidRequest("The connection needs an initialize.".into());
                self.peer.fail(Some(id), error);
            }
            ClientRequest::Initialize(initialize) => {
                self.initialized.set(true);
                let client = initialize.client();
                self.peer.client.set(client);
                if client.t3_code {
                    self.engine.set_t3_code();
                }
                let loads = E::Thread::REPLAYS && !client.ciel;
                self.peer.answer(
                    id,
                    initialize_answer(client, loads, (self.route, self.route_named)),
                );
                // After the answer, which must leave within 20 ms of the spawn.
                let home = self.home.clone();
                drop(tasks::spawn_blocking(move || {
                    if let Err(error) = prune::prune_if_due(&home, SystemTime::now()) {
                        eprintln!("{NAME}: could not finish pruning old sessions: {error}");
                    }
                }));
            }
            ClientRequest::NewSession(new) => {
                let servers = mcp_servers(new.mcp_servers, from_ciel);
                spawn_local(async move { agent.new_session(id, new.cwd, servers).await });
            }
            ClientRequest::ResumeSession(resume) => {
                let servers = mcp_servers(resume.mcp_servers, from_ciel);
                spawn_local(async move { agent.resume(id, resume.session_id, servers).await });
            }
            ClientRequest::ForkSession(fork) => {
                spawn_local(async move { agent.fork(id, fork).await });
            }
            ClientRequest::CloseSession(close) => {
                self.end_loads(&close.session_id);
                let session = self.open_or_closing(&close.session_id.0);
                self.closes.borrow_mut().push((id.clone(), session.clone()));
                spawn_local(async move {
                    agent.close(id.clone(), close.session_id, session).await;
                    let mut closes = agent.closes.borrow_mut();
                    if let Some(at) = closes.iter().position(|(request, _)| *request == id) {
                        closes.swap_remove(at);
                    }
                    agent.closed.notify_one();
                });
            }
            ClientRequest::ListSessions(_)
            | ClientRequest::DeleteSession(_)
            | ClientRequest::LoadSession(_)
                if from_ciel =>
            {
                let error = "cielR offers Ciel no session/list, session/delete or session/load.";
                (self.peer).fail(Some(id), RpcError::MethodNotFound(error.to_owned()));
            }
            ClientRequest::ListSessions(list) => {
                spawn_local(async move { agent.list(id, list).await });
            }
            ClientRequest::DeleteSession(delete) => {
                spawn_local(async move { agent.delete(id, delete.session_id).await });
            }
            ClientRequest::LoadSession(_) if !E::Thread::REPLAYS => {
                let error = "Claude Code keeps the texts of this route's threads, so cielR cannot \
                             send them again. Use session/resume.";
                (self.peer).fail(Some(id), RpcError::MethodNotFound(error.to_owned()));
            }
            ClientRequest::LoadSession(load) => {
                let servers = mcp_servers(load.mcp_servers, from_ciel);
                let running = Rc::new(Load {
                    id: load.session_id,
                    ended: CancelSignal::default(),
                });
                let mut loads = self.loads.borrow_mut();
                loads.retain(|load| Rc::strong_count(load) > 1);
                loads.push(running.clone());
                spawn_local(async move { agent.load(id, &running, load.cwd, servers).await });
            }
            ClientRequest::Prompt(prompt) => {
                if let Some(session) = self.session(&id, &prompt.session_id) {
                    self.no_longer_unprompted(session.id());
                    if self.keeps_route.take() {
                        let (home, route) = (self.home.clone(), self.route);
                        drop(tasks::spawn_blocking(move || {
                            default_route::keep(&home, route)
                        }));
                    }
                    let (mut content, sent) = prompt.into_parts();
                    // Claude Code's safety check reads the whole message as the user's.
                    if self.route == Route::Claude {
                        content.iter_mut().for_each(ContentBlock::leave_out_text);
                    }
                    spawn_local(session.prompt(id, content, sent));
                }
            }
            ClientRequest::SetConfigOption(set) => {
                self.set_option(id, &set.session_id, &set.config_id, &set.value, false);
            }
            ClientRequest::SetMode(set) => {
                self.set_option(id, &set.session_id, "mode", &set.mode_id, true);
            }
            ClientRequest::BackgroundStop(stop) => {
                if let Some(session) = self.session(&id, &stop.session_id) {
                    spawn_local(async move {
                        match session.stop_command(&stop.task_id).await {
                            Ok(()) => agent.peer.answer(id, Empty {}),
                            Err(error) => agent.peer.fail(Some(id), error),
                        }
                    });
                }
            }
        }
    }

    /// Sets an option of a session for `session/set_config_option`, or its mode for
    /// `session/set_mode`.
    fn set_option(
        self: &Rc<Self>,
        id: RequestId,
        session: &SessionId,
        option: &str,
        value: &str,
        by_set_mode: bool,
    ) {
        let Some(session) = self.session(&id, session) else {
            return;
        };
        let before = session.mode();
        if let Err(error) = session.set_option(option, value) {
            return self.peer.fail(Some(id), error);
        }
        let tell_mode = !self.peer.client.get().ciel && session.mode() != before;
        let agent = self.clone();
        let answer = move |session: &Session<E::Thread>| {
            if by_set_mode {
                agent.peer.answer(id, Empty {});
            } else {
                let answer = ConfigOptionsResponse {
                    config_options: session.config_options(),
                    modes: None,
                };
                agent.peer.answer(id, answer);
            }
            if tell_mode {
                session.send_mode(by_set_mode);
            }
        };
        // A log that cannot be written leaves the change to the next turn and to close.
        if option == "mode" {
            // After a crash the agent must not have more rights than the client was told.
            spawn_local(async move {
                let _ = session.thread.log_settings().await;
                answer(&session);
            });
        } else {
            answer(&session);
            spawn_local(async move {
                let _ = session.thread.log_settings().await;
            });
        }
    }

    fn notification(&self, notification: ClientNotification) {
        let (ClientNotification::Cancel(target) | ClientNotification::Prewarm(target)) =
            &notification;
        if matches!(notification, ClientNotification::Cancel(_)) {
            self.end_loads(&target.session_id);
        }
        let Some(session) = self
            .sessions
            .borrow()
            .get(target.session_id.0.as_ref())
            .cloned()
        else {
            return;
        };
        match notification {
            ClientNotification::Cancel(_) => session.cancel(),
            ClientNotification::Prewarm(_) => session.thread.prewarm(),
        }
    }

    /// Ends the loads of thread `id`, also those that have not opened it yet.
    fn end_loads(&self, id: &SessionId) {
        for load in self.loads.borrow().iter().filter(|load| load.id.0 == id.0) {
            load.ended.cancel();
        }
    }

    /// The open session `id` names, or `None` after failing request `request` for it.
    fn session(&self, request: &RequestId, id: &SessionId) -> Option<Rc<Session<E::Thread>>> {
        let session = self.sessions.borrow().get(id.0.as_ref()).cloned();
        if session.is_none() {
            let failure = Failure::internal(format!(
                "No session {} is open in this cielR process.",
                id.0
            ));
            (self.peer).fail_session(request.clone(), &id.0, &failure);
        }
        session
    }

    async fn new_session(self: Rc<Self>, request: RequestId, cwd: PathBuf, servers: Servers) {
        let plan = || {
            let (read_route, cwd) = (self.route_reader(cwd.clone()), cwd.clone());
            move || {
                let route = read_route();
                let thread = route.models.default_model().map(|model| NewThread {
                    id: new_id(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    registration: route.registration.clone(),
                    settings: Settings {
                        model: model.id.clone(),
                        effort: models::first_effort(model).map(str::to_owned),
                        tools: ToolSet::All,
                        mode: Mode::default(),
                    },
                });
                (thread, route)
            }
        };
        let created = async {
            if let (Some(thread), route) = self.engine.create_planned(plan()).await? {
                return Ok((thread, route));
            }
            // Without a model there is no thread, so the list is worth a wait.
            self.fetch_models().await?;
            match self.engine.create_planned(plan()).await? {
                (Some(thread), route) => Ok((thread, route)),
                (None, _) => Err(Failure::internal("cielR lost the route's list of models.")),
            }
        };
        match created.await {
            Ok((thread, route)) => {
                thread.set_mcp_servers(servers);
                let session = self.open(thread, route);
                *self.unprompted.borrow_mut() = Some(session.id().to_owned());
                self.answer_new(request, &session, 0);
            }
            Err(failure) => {
                (self.peer).fail(Some(request), RpcError::Failed(error_data(&failure)));
            }
        }
    }

    async fn fetch_models(&self) -> Result<Models, Failure> {
        let sources = Sources::default();
        Models::fetch(&self.home, self.route, &sources, self.sign_in.as_ref()).await
    }

    /// Asks for the route's models again, which every open session then offers.
    fn renew_models(self: &Rc<Self>) {
        let agent = self.clone();
        spawn_local(async move {
            // The threads keep the list they have when the provider gives none.
            let Ok(models) = agent.fetch_models().await else {
                return;
            };
            for session in agent.sessions.borrow().values() {
                session.offer(models.clone());
            }
        });
    }

    /// `session/fork`, which Ciel sends in place of the first prompt of the `session/new` right
    /// before it. A fork that works replaces that session. After one that fails Ciel goes on with it.
    /// Another client's newest session is a chat of its own, which stays.
    async fn fork(self: Rc<Self>, request: RequestId, fork: ForkSessionRequest) {
        let from_ciel = self.peer.client.get().ciel;
        let replaced = self.unprompted.borrow().clone().filter(|_| from_ciel);
        let route = blocking(self.route_reader(fork.cwd.clone())).await;
        let thread = NewThread {
            id: new_id(),
            cwd: fork.cwd.to_string_lossy().into_owned(),
            registration: route.registration.clone(),
            settings: fallback_settings(&route.models),
        };
        let source = &fork.session_id.0;
        let turn = fork.turn_id().map(|turn| turn.0.as_ref());
        match self.engine.fork(source, turn, thread).await {
            Ok(thread) => {
                if let Some(id) = replaced {
                    self.drop_unprompted(id).await;
                }
                thread.set_mcp_servers(mcp_servers(fork.mcp_servers, from_ciel));
                // Before the session is open, so that nothing about it comes ahead of the answer.
                let used = match from_ciel {
                    true => 0,
                    false => context_size(&thread).await,
                };
                let session = self.open(thread, route);
                self.answer_new(request, &session, used);
            }
            Err(failure) => self.fail_source(request, source, &failure),
        }
    }

    /// Fails a resume or a fork of the thread `source`.
    fn fail_source(&self, request: RequestId, source: &str, failure: &Failure) {
        match failure.class {
            ErrorClass::SessionMissing => self.peer.fail_session(request, source, failure),
            _ => (self.peer).fail(Some(request), RpcError::Failed(error_data(failure))),
        }
    }

    /// Answers `session/new` or `session/fork` with the session, then sends its commands and the
    /// size of its context.
    fn answer_new(&self, request: RequestId, session: &Session<E::Thread>, used: u64) {
        let answer = NewSessionResponse {
            session_id: SessionId(session.id().into()),
            config_options: session.config_options(),
            modes: session.modes(),
        };
        self.peer.answer(request, answer);
        session.send_commands();
        if used > 0 {
            session.send_usage(used);
        }
    }

    /// Closes session `id` and deletes its header-only log, unless it had a prompt meanwhile.
    async fn drop_unprompted(&self, id: String) {
        if !self.no_longer_unprompted(&id) {
            return;
        }
        let session = self.sessions.borrow_mut().remove(&id);
        if let Some(session) = session {
            session.stop().await;
            let _ = session.thread.close().await;
        }
        let home = self.home.clone();
        blocking(move || prune::delete_placeholder(&home, &id))
            .await
            .ok();
    }

    /// Forgets that session `id` is the unprompted one. Returns whether it was.
    fn no_longer_unprompted(&self, id: &str) -> bool {
        let mut unprompted = self.unprompted.borrow_mut();
        unprompted.take_if(|newest| newest == id).is_some()
    }

    async fn resume(self: Rc<Self>, request: RequestId, id: SessionId<'static>, servers: Servers) {
        let activated = async {
            let _reserved = self.reserve(&id.0).await;
            let (session, was_open) = self.activate(&id.0).await?;
            session.activated(was_open, servers);
            let used = match self.peer.client.get().ciel {
                true => 0,
                false => context_size(&session.thread).await,
            };
            Ok((session, used))
        };
        match activated.await {
            Ok((session, used)) => self.answer_activation(request, &session, used),
            Err(failure) => self.fail_source(request, &id.0, &failure),
        }
    }

    /// `session/resume` with the whole thread before the answer. One that it refuses changes nothing.
    async fn load(
        self: Rc<Self>,
        request: RequestId,
        Load { id, ended }: &Load,
        cwd: PathBuf,
        servers: Servers,
    ) {
        let load = async {
            let reserved = self.reserve(&id.0).await;
            let own = self.folder(&id.0).await?;
            let folders = (own.clone(), cwd.clone());
            if !blocking(move || is_same_folder(&folders.0, &folders.1)).await {
                return Err(Unloaded::OtherFolder(own));
            }
            let (session, was_open) = self.activate(&id.0).await?;
            let quiet = session.quiet()?;
            session.activated(was_open, servers);
            drop(reserved);
            let used = session.replay(quiet).await?;
            Ok((session, used))
        };
        let loaded = tokio::select! {
            biased;
            () = ended.cancelled() => Err(Unloaded::Failed(Failure {
                class: ErrorClass::Internal,
                message: "The load was cancelled.".into(),
                retryable: true,
                reset_at: None,
            })),
            loaded = load => loaded,
        };
        match loaded {
            Ok((session, used)) => self.answer_activation(request, &session, used),
            Err(Unloaded::Failed(failure)) => self.fail_source(request, &id.0, &failure),
            Err(Unloaded::OtherFolder(own)) => {
                let error = format!(
                    "The thread works in {}, not in {}.",
                    own.display(),
                    cwd.display()
                );
                (self.peer).fail(Some(request), RpcError::InvalidParams(error));
            }
        }
    }

    /// The folder thread `id` works in.
    async fn folder(&self, id: &str) -> Result<PathBuf, Failure> {
        let open = self.sessions.borrow().get(id).cloned();
        if let Some(session) = open {
            return Ok(session.thread.cwd().to_owned());
        }
        let (home, id) = (self.home.clone(), id.to_owned());
        let header = blocking(move || history::read_header(&home, &id)).await?;
        Ok(header.cwd.into())
    }

    /// Keeps every other load, resume and delete of thread `id` waiting until the answer is dropped.
    async fn reserve(&self, id: &str) -> Reserved<'_, E> {
        while self.reserved.borrow().iter().any(|reserved| reserved == id) {
            self.freed.notified().await;
        }
        self.reserved.borrow_mut().push(id.to_owned());
        Reserved {
            agent: self,
            id: id.to_owned(),
        }
    }

    fn answer_activation(&self, request: RequestId, session: &Session<E::Thread>, used: u64) {
        let answer = ConfigOptionsResponse {
            config_options: session.config_options(),
            modes: session.modes(),
        };
        self.peer.answer(request, answer);
        session.send_commands();
        if used > 0 {
            session.send_usage(used);
        }
    }

    /// The session of thread `id`, which this opens unless it `was_open`. The caller reserved `id`.
    async fn activate(
        self: &Rc<Self>,
        id: &str,
    ) -> Result<(Rc<Session<E::Thread>>, bool), Failure> {
        let open = self.sessions.borrow().get(id).cloned();
        if let Some(session) = open {
            let paths = Paths::new(&self.home, id)?;
            blocking(move || history::mark_used(&paths)).await?;
            return Ok((session, true));
        }
        // The cwd is the thread's own, from its log, so the catalog is read once it is known.
        let (models, models_due) = {
            let (home, route) = (self.home.clone(), self.route);
            blocking(move || Models::read(&home, route)).await
        };
        let thread = (self.engine).resume(id, fallback_settings(&models)).await?;
        let (cwd, homes) = (thread.cwd().to_owned(), self.homes.clone());
        let catalog = blocking(move || Catalog::read(&cwd, &homes)).await;
        let route = RouteRead {
            models,
            models_due,
            catalog: Arc::new(catalog),
            registration: None,
        };
        Ok((self.open(thread, route), false))
    }

    /// `session/delete`, with the rules of `cielr sessions delete`. The request names no folder, and a
    /// thread of another route, which the list never showed, stays, as does one cielR cannot read.
    async fn delete(&self, request: RequestId, id: SessionId<'static>) {
        let fail = |failure: Failure| {
            (self.peer).fail(
                Some(request.clone()),
                RpcError::Failed(error_data(&failure)),
            );
        };
        let _reserved = self.reserve(&id.0).await;
        if self.sessions.borrow().contains_key(id.0.as_ref()) {
            return fail(Failure {
                class: ErrorClass::SessionBusy,
                message: "The thread is open here. Close it before you delete it.".into(),
                retryable: false,
                reset_at: None,
            });
        }
        let (home, route) = (self.home.clone(), self.route.id());
        let deleted = blocking(move || {
            let log = Paths::new(&home, &id.0).map(|paths| paths.log());
            let is_missing = |log: PathBuf| {
                fs::symlink_metadata(log)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            };
            let other = match history::read_header(&home, &id.0) {
                Ok(header) => header.route,
                // An earlier delete that failed may have left its other files.
                Err(_) if log.map_or(true, is_missing) => route.to_owned(),
                Err(error) => {
                    let text = format!("cielR deletes no thread that it cannot read: {error}");
                    return Err(Failure::internal(text));
                }
            };
            if other != route {
                let text = format!("The thread is one of route {other}, not of route {route}.");
                return Err(Failure::internal(text));
            }
            match prune::delete(&home, &id.0) {
                Ok(()) | Err(session::Error::Missing(_)) => Ok(()),
                Err(error) => Err(error.into()),
            }
        });
        match deleted.await {
            Ok(()) => self.peer.answer(request, Empty {}),
            Err(failure) => fail(failure),
        }
    }

    async fn list(&self, request: RequestId, list: ListSessionsRequest) {
        let after = match list.cursor.as_deref().map(Cursor::parse) {
            Some(None) => {
                let error = RpcError::InvalidParams("The cursor is not one of cielR's.".into());
                return self.peer.fail(Some(request), error);
            }
            after => after.flatten(),
        };
        let (home, route) = (self.home.clone(), self.route.id());
        let page = move || session::list::list(&home, route, list.cwd.as_deref(), after.as_ref());
        match blocking(page).await {
            Ok(page) => {
                let sessions = page.rows.into_iter().map(|row| SessionInfo {
                    session_id: SessionId(row.id.into()),
                    cwd: row.cwd,
                    title: row.title,
                    updated_at: iso_8601((row.changed / 1000) as i64),
                });
                let answer = ListSessionsResponse {
                    sessions: sessions.collect(),
                    next_cursor: page.next,
                };
                self.peer.answer(request, answer);
            }
            Err(error) => {
                let failure = Failure::internal(format!("cielR cannot list its threads: {error}"));
                (self.peer).fail(Some(request), RpcError::Failed(error_data(&failure)));
            }
        }
    }

    /// The session `id`, also while an earlier close still ends it.
    fn open_or_closing(&self, id: &str) -> Option<Rc<Session<E::Thread>>> {
        let open = self.sessions.borrow().get(id).cloned();
        open.or_else(|| {
            let closes = self.closes.borrow();
            let mut closing = closes.iter().filter_map(|(_, session)| session.as_ref());
            closing.find(|session| session.id() == id).cloned()
        })
    }

    /// `session` is the one that was open when the request came. An earlier close or the end of the
    /// process may have it already, and this one waits for the same sync.
    async fn close(
        &self,
        request: RequestId,
        id: SessionId<'static>,
        session: Option<Rc<Session<E::Thread>>>,
    ) {
        self.no_longer_unprompted(id.0.as_ref());
        let mut result = Ok(());
        if let Some(session) = session {
            (self.sessions.borrow_mut()).retain(|_, open| !Rc::ptr_eq(open, &session));
            session.stop().await;
            session.stop_commands().await;
            result = session.thread.close().await;
        }
        self.answer_close(request, result);
    }

    fn answer_close(&self, request: RequestId, result: Result<(), Failure>) {
        match result {
            Ok(()) => self.peer.answer(request, Empty {}),
            Err(failure) => {
                let error = RpcError::Failed(error_data(&failure));
                self.peer.fail(Some(request), error);
            }
        }
    }

    /// Reads the route's models, and the catalog and the registration of a new thread in `cwd`. It
    /// blocks. A thread made while the route is signed out has no registration and fails its prompts
    /// with class `auth`.
    fn route_reader(&self, cwd: PathBuf) -> impl FnOnce() -> RouteRead + Send + 'static + use<E> {
        let (home, homes, route) = (self.home.clone(), self.homes.clone(), self.route);
        let sign_in = self.sign_in.clone();
        move || {
            let (models, models_due) = Models::read(&home, route);
            RouteRead {
                models,
                models_due,
                catalog: Arc::new(Catalog::read(&cwd, &homes)),
                registration: sign_in.and_then(|sign_in| sign_in.current()),
            }
        }
    }

    fn open(self: &Rc<Self>, thread: E::Thread, route: RouteRead) -> Rc<Session<E::Thread>> {
        let session = Rc::new(Session::new(Activation {
            peer: self.peer.clone(),
            thread,
            catalog: route.catalog,
            models: route.models,
        }));
        self.sessions
            .borrow_mut()
            .insert(session.id().to_owned(), session.clone());
        spawn_local(session.clone().wake_turns());
        if route.models_due {
            self.renew_models();
        }
        session
    }
}

/// Frees the thread again when it drops.
struct Reserved<'a, E: Engine> {
    agent: &'a Agent<E>,
    id: String,
}

impl<E: Engine> Drop for Reserved<'_, E> {
    fn drop(&mut self) {
        (self.agent.reserved.borrow_mut()).retain(|reserved| *reserved != self.id);
        self.agent.freed.notify_waiters();
    }
}

/// A `session/load` that runs.
struct Load {
    id: SessionId<'static>,
    /// The client cancelled it or closes the thread.
    ended: CancelSignal,
}

/// Why a load failed.
enum Unloaded {
    Failed(Failure),
    /// The thread works in this folder, and the client named another one.
    OtherFolder(PathBuf),
}

impl From<Failure> for Unloaded {
    fn from(failure: Failure) -> Unloaded {
        Unloaded::Failed(failure)
    }
}

/// Whether both paths name the same folder. Blocks.
fn is_same_folder(own: &Path, given: &Path) -> bool {
    let whole = |path| fs::canonicalize(path).ok();
    own == given || whole(own).is_some_and(|own| whole(given) == Some(own))
}

/// What an activation reads before it opens a thread.
struct RouteRead {
    models: Models,
    /// The list of models is old, or empty.
    models_due: bool,
    catalog: Arc<Catalog>,
    /// The registration of a new thread.
    registration: Option<String>,
}

/// Completes at a SIGTERM, a Ctrl-C or the end of cielR's terminal, which by themselves would end
/// cielR and leave what its commands started.
#[cfg(unix)]
async fn terminated() {
    let mut signals = vec![libc::SIGINT, libc::SIGHUP];
    signals.retain(|signal| !Signals::ignored(*signal));
    signals.push(libc::SIGTERM);
    match Signals::handle(&signals) {
        Ok(mut signals) => signals.next().await,
        Err(_) => std::future::pending().await,
    }
}

/// Windows has no such signals, and there a command's job ends with cielR.
#[cfg(windows)]
async fn terminated() {
    std::future::pending().await
}

fn no_method(name: &str) -> RpcError {
    RpcError::MethodNotFound(format!("cielR has no method {name}."))
}

/// The `initialize` answer, in the version 1 shape whatever version was asked for.
fn initialize_answer(
    client: Client,
    load_session: bool,
    (route, route_named): (Route, bool),
) -> InitializeResponse {
    let ciel = client.ciel;
    InitializeResponse {
        protocol_version: 1,
        agent_capabilities: AgentCapabilities {
            load_session,
            prompt_capabilities: PromptCapabilities {
                image: true,
                audio: false,
                embedded_context: !ciel && route != Route::Claude,
            },
            mcp_capabilities: McpCapabilities {
                http: true,
                sse: false,
            },
            session_capabilities: SessionCapabilities {
                list: (!ciel).then_some(Empty {}),
                delete: (!ciel).then_some(Empty {}),
                ..SessionCapabilities::default()
            },
        },
        auth_methods: match client.terminal_sign_in {
            true => sign_ins(route, route_named),
            false => Vec::new(),
        },
        agent_info: Implementation {
            name: NAME.to_owned(),
            title: match ciel {
                true => DISPLAY_NAME.to_owned(),
                false => format!("{DISPLAY_NAME} ({})", route.label()),
            },
            version: identity::VERSION.to_owned(),
        },
        meta: CielrMeta {
            cielr: WireMark {
                wire_version: identity::WIRE_VERSION,
            },
        },
    }
}

/// The sign-ins a client can run in a terminal: that of the route the arguments name, else 1 for
/// each route, which also makes that route the default.
#[inline(never)]
fn sign_ins(route: Route, route_named: bool) -> Vec<AuthMethod> {
    if route_named {
        return vec![AuthMethod::Terminal {
            id: route.id().to_owned(),
            name: format!("Sign in ({})", route.label()),
            args: vec![SIGN_IN_FLAG.to_owned()],
        }];
    }
    let routes = [
        Route::ChatGpt,
        Route::Claude,
        Route::OpenAi,
        Route::Anthropic,
    ];
    (routes.iter())
        .map(|route| AuthMethod::Terminal {
            id: route.id().to_owned(),
            name: route.label().to_owned(),
            args: vec![SIGN_IN_FLAG.to_owned(), route.id().to_owned()],
        })
        .collect()
}

/// The settings of a resumed or forked thread whose log holds none, because it never had a
/// prompt: the route's default model.
fn fallback_settings(models: &Models) -> Settings {
    let model = models.default_model();
    Settings {
        model: model.map(|model| model.id.clone()).unwrap_or_default(),
        effort: model.and_then(models::first_effort).map(str::to_owned),
        tools: ToolSet::All,
        mode: Mode::default(),
    }
}

/// The servers of an activation. One of another kind is left out, which stderr says.
fn mcp_servers(servers: Vec<McpServer>, from_ciel: bool) -> Servers {
    if !from_ciel {
        return client_servers(servers);
    }
    let http = servers.into_iter().filter_map(|server| match server {
        McpServer::Http(HttpMcpServer {
            name, url, headers, ..
        }) => Some(HttpServer {
            name,
            url,
            headers: pairs(headers).collect(),
        }),
        McpServer::Stdio(StdioMcpServer { name, .. }) | McpServer::Other { name, .. } => {
            eprintln!(
                "{NAME}: ignoring MCP server {name}: cielR takes only HTTP servers from Ciel"
            );
            None
        }
    });
    Servers::Ciel(http.collect())
}

/// `mcp_servers` for another client than Ciel. Never part of its caller, so that a thread of Ciel
/// holds none of it in memory.
#[inline(never)]
fn client_servers(servers: Vec<McpServer>) -> Servers {
    let entries = servers.into_iter().filter_map(|server| match server {
        McpServer::Http(HttpMcpServer {
            name, url, headers, ..
        }) => {
            let headers: HashMap<String, String> = pairs(headers).collect();
            Some((
                name,
                json!({"type": "http", "url": url, "headers": headers}),
            ))
        }
        McpServer::Stdio(StdioMcpServer {
            name,
            command,
            args,
            env,
        }) => {
            let env: HashMap<String, String> = pairs(env).collect();
            Some((name, json!({"command": command, "args": args, "env": env})))
        }
        McpServer::Other { kind, name } => {
            eprintln!("{NAME}: ignoring MCP server {name}: cielR has no {kind} servers");
            None
        }
    });
    Servers::Client(entries.collect())
}

fn pairs(pairs: Vec<NamedValue>) -> impl Iterator<Item = (String, String)> {
    pairs.into_iter().map(|pair| (pair.name, pair.value))
}

fn empty_params() -> &'static RawValue {
    serde_json::from_str("{}").expect("{} is JSON")
}

/// Runs the futures at once on this task and waits for all of them.
async fn futures_join(futures: impl Iterator<Item = impl Future<Output = ()>>) {
    let mut pinned: Vec<_> = futures.map(Box::pin).collect();
    std::future::poll_fn(|cx| {
        pinned.retain_mut(|future| future.as_mut().poll(cx).is_pending());
        match pinned.is_empty() {
            true => std::task::Poll::Ready(()),
            false => std::task::Poll::Pending,
        }
    })
    .await;
}
