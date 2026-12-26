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
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use serde_json::value::RawValue;
use tokio::sync::Notify;

use super::agent::{
    AgentCapabilities, ConfigOptionsResponse, Implementation, InitializeResponse, McpCapabilities,
    NewSessionResponse, PromptCapabilities, SessionCapabilities, WireMark,
};
use super::client::{
    ClientNotification, ClientRequest, CutImage, ForkSessionRequest, HttpMcpServer, McpServer,
    take_images, uncut,
};
use super::common::{CielrMeta, Empty, SessionId};
use super::jsonrpc::{Envelope, RequestId, RpcError};
use super::models::{self, Models};
use super::peer::Peer;
use super::session::{Activation, Session, error_data};
use super::stdio::{Input, Line, Out};
use crate::approvals::Mode;
use crate::auth::route::SignIn;
use crate::engine::{Engine, Failure, NewThread, Settings, Thread, ToolSet, new_id};
use crate::identity::{self, DISPLAY_NAME, NAME};
use crate::limits::{ACP_EXIT_WAIT, ACP_LINE_MAX_BYTES};
use crate::mcp::toolbox::HttpServer;
use crate::prompt::catalog::Catalog;
use crate::prompt::instructions::Homes;
use crate::session::prune;
#[cfg(unix)]
use crate::signals::Signals;
use crate::status::Route;
use crate::tasks::{self, blocking, spawn_local};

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
    sessions: RefCell<HashMap<String, Rc<Session<E::Thread>>>>,
    /// The `session/close` requests that run, whose sessions are no longer in `sessions`.
    closes: RefCell<Vec<Close<E::Thread>>>,
    /// Signalled when one of them was answered.
    closed: Notify,
    /// The client offered the `session.compaction` capability in `initialize`.
    compaction: Cell<bool>,
    /// The client offered the `session.notices` capability in `initialize`.
    notices: Cell<bool>,
    /// The session the last `session/new` made, until it has a prompt. A fork drops it.
    unprompted: RefCell<Option<String>>,
}

impl<E: Engine + 'static> Agent<E> {
    pub fn new(
        engine: E,
        sign_in: Option<SignIn>,
        home: PathBuf,
        homes: Homes,
        route: Route,
    ) -> Agent<E> {
        Agent {
            engine,
            sign_in,
            peer: Rc::new(Peer::new(Out::start())),
            home,
            homes,
            route,
            sessions: RefCell::new(HashMap::new()),
            closes: RefCell::new(Vec::new()),
            closed: Notify::new(),
            compaction: Cell::new(false),
            notices: Cell::new(false),
            unprompted: RefCell::new(None),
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
                    Ok(Some(mut request)) => {
                        if let ClientRequest::Prompt(prompt) = &mut request {
                            prompt.put_images(images);
                        }
                        self.request(id, request);
                    }
                    Ok(None) => self.peer.fail(
                        Some(id),
                        RpcError::MethodNotFound(format!("cielR has no method {method}.")),
                    ),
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
            (None, None) => self.peer.fail(
                None,
                RpcError::InvalidRequest("The line has no method and no id.".into()),
            ),
        }
    }

    fn request(self: &Rc<Self>, id: RequestId, request: ClientRequest) {
        let agent = self.clone();
        match request {
            ClientRequest::Initialize(initialize) => {
                (self.compaction).set(initialize.client_capabilities.compaction());
                (self.notices).set(initialize.client_capabilities.notices());
                (self.peer.forms).set(initialize.client_capabilities.forms());
                self.peer.answer(id, initialize_answer());
                // After the answer, which must leave within 20 ms of the spawn.
                let home = self.home.clone();
                drop(tasks::spawn_blocking(move || {
                    prune::prune_if_due(&home, SystemTime::now())
                }));
            }
            ClientRequest::NewSession(new) => {
                let servers = http_servers(new.mcp_servers);
                spawn_local(async move { agent.new_session(id, new.cwd, servers).await });
            }
            ClientRequest::ResumeSession(resume) => {
                let servers = http_servers(resume.mcp_servers);
                spawn_local(async move { agent.resume(id, resume.session_id, servers).await });
            }
            ClientRequest::ForkSession(fork) => {
                spawn_local(async move { agent.fork(id, fork).await });
            }
            ClientRequest::CloseSession(close) => {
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
            ClientRequest::Prompt(prompt) => {
                if let Some(session) = self.session(&id, &prompt.session_id) {
                    self.no_longer_unprompted(session.id());
                    let (content, sent) = prompt.into_parts();
                    spawn_local(session.prompt(id, content, sent));
                }
            }
            ClientRequest::SetConfigOption(set) => {
                if let Some(session) = self.session(&id, &set.session_id) {
                    if let Err(error) = session.set_option(&set.config_id, &set.value) {
                        return self.peer.fail(Some(id), error);
                    }
                    let answer = move |session: &Session<E::Thread>| {
                        let config_options = session.config_options();
                        (agent.peer).answer(id, ConfigOptionsResponse { config_options });
                    };
                    // A log that cannot be written leaves the change to the next turn and to close.
                    if set.config_id == "mode" {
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

    fn notification(&self, notification: ClientNotification) {
        let (ClientNotification::Cancel(target) | ClientNotification::Prewarm(target)) =
            &notification;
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

    /// The open session `id` names, or `None` after failing request `request` for it.
    fn session(&self, request: &RequestId, id: &SessionId) -> Option<Rc<Session<E::Thread>>> {
        let session = self.sessions.borrow().get(id.0.as_ref()).cloned();
        if session.is_none() {
            let failure = Failure::internal(format!(
                "No session {} is open in this cielR process.",
                id.0
            ));
            self.peer.fail(
                Some(request.clone()),
                RpcError::Failed(error_data(&failure)),
            );
        }
        session
    }

    async fn new_session(
        self: Rc<Self>,
        request: RequestId,
        cwd: PathBuf,
        servers: Vec<HttpServer>,
    ) {
        let read_route = self.route_reader(cwd.clone());
        let plan = move || {
            let (models, catalog, registration) = read_route();
            let thread = models.default_model().map(|model| NewThread {
                id: new_id(),
                cwd: cwd.to_string_lossy().into_owned(),
                registration,
                settings: Settings {
                    model: model.id.clone(),
                    effort: models::first_effort(model).map(str::to_owned),
                    tools: ToolSet::All,
                    mode: Mode::default(),
                },
            });
            (thread, (models, catalog))
        };
        let failure = match self.engine.create_planned(plan).await {
            Ok((Some(thread), (models, catalog))) => {
                thread.set_mcp_servers(servers);
                let session = self.open(thread, models, catalog);
                *self.unprompted.borrow_mut() = Some(session.id().to_owned());
                return self.answer_new(request, &session);
            }
            Ok((None, _)) => Failure::internal(format!(
                "cielR knows no models of route {route} yet; run `{NAME} status --json --route {route} --refresh`.",
                route = self.route.id()
            )),
            Err(failure) => failure,
        };
        (self.peer).fail(Some(request), RpcError::Failed(error_data(&failure)));
    }

    /// `session/fork`, which Ciel sends in place of the first prompt of the `session/new` right
    /// before it. A fork that works replaces that session. After one that fails Ciel goes on with it.
    async fn fork(self: Rc<Self>, request: RequestId, fork: ForkSessionRequest) {
        let replaced = self.unprompted.borrow().clone();
        let (models, catalog, registration) = blocking(self.route_reader(fork.cwd.clone())).await;
        let thread = NewThread {
            id: new_id(),
            cwd: fork.cwd.to_string_lossy().into_owned(),
            registration,
            settings: fallback_settings(&models),
        };
        let turn = fork.turn_id().map(|turn| turn.0.as_ref());
        match self.engine.fork(&fork.session_id.0, turn, thread).await {
            Ok(thread) => {
                if let Some(id) = replaced {
                    self.drop_unprompted(id).await;
                }
                thread.set_mcp_servers(http_servers(fork.mcp_servers));
                let session = self.open(thread, models, catalog);
                self.answer_new(request, &session);
            }
            Err(failure) => self
                .peer
                .fail(Some(request), RpcError::Failed(error_data(&failure))),
        }
    }

    /// Answers `session/new` or `session/fork` with the session, then sends its commands.
    fn answer_new(&self, request: RequestId, session: &Session<E::Thread>) {
        let answer = NewSessionResponse {
            session_id: SessionId(session.id().into()),
            config_options: session.config_options(),
        };
        self.peer.answer(request, answer);
        session.send_commands();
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
        blocking(move || prune::delete(&home, &id)).await.ok();
    }

    /// Forgets that session `id` is the unprompted one. Returns whether it was.
    fn no_longer_unprompted(&self, id: &str) -> bool {
        let mut unprompted = self.unprompted.borrow_mut();
        unprompted.take_if(|newest| newest == id).is_some()
    }

    async fn resume(
        self: Rc<Self>,
        request: RequestId,
        id: SessionId<'static>,
        servers: Vec<HttpServer>,
    ) {
        if let Some(session) = self.sessions.borrow().get(id.0.as_ref()).cloned() {
            session.forget_allows();
            session.thread.resumed();
            session.thread.set_mcp_servers(servers);
            let config_options = session.config_options();
            self.peer
                .answer(request, ConfigOptionsResponse { config_options });
            return session.send_commands();
        }
        // The cwd is the thread's own, from its log, so the catalog is read once it is known.
        let models = {
            let (home, route) = (self.home.clone(), self.route);
            blocking(move || Models::read(&home, route)).await
        };
        match self.engine.resume(&id.0, fallback_settings(&models)).await {
            Ok(thread) => {
                thread.set_mcp_servers(servers);
                let cwd = thread.cwd().to_owned();
                let homes = self.homes.clone();
                let catalog = blocking(move || Catalog::read(&cwd, &homes)).await;
                let session = self.open(thread, models, Arc::new(catalog));
                let config_options = session.config_options();
                self.peer
                    .answer(request, ConfigOptionsResponse { config_options });
                session.send_commands();
            }
            Err(failure) => self
                .peer
                .fail(Some(request), RpcError::Failed(error_data(&failure))),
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
    fn route_reader(
        &self,
        cwd: PathBuf,
    ) -> impl FnOnce() -> (Models, Arc<Catalog>, Option<String>) + Send + 'static + use<E> {
        let (home, homes, route) = (self.home.clone(), self.homes.clone(), self.route);
        let sign_in = self.sign_in.clone();
        move || {
            let catalog = Catalog::read(&cwd, &homes);
            let registration = sign_in.and_then(|sign_in| sign_in.current());
            (Models::read(&home, route), Arc::new(catalog), registration)
        }
    }

    fn open(
        &self,
        thread: E::Thread,
        models: Models,
        catalog: Arc<Catalog>,
    ) -> Rc<Session<E::Thread>> {
        let session = Rc::new(Session::new(Activation {
            peer: self.peer.clone(),
            thread,
            catalog,
            models,
            compaction: self.compaction.get(),
            notices: self.notices.get(),
        }));
        self.sessions
            .borrow_mut()
            .insert(session.id().to_owned(), session.clone());
        spawn_local(session.clone().wake_turns());
        session
    }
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

/// The `initialize` answer, in the version 1 shape whatever version was asked for.
fn initialize_answer() -> InitializeResponse {
    InitializeResponse {
        protocol_version: 1,
        agent_capabilities: AgentCapabilities {
            load_session: false,
            prompt_capabilities: PromptCapabilities {
                image: true,
                audio: false,
                embedded_context: false,
            },
            mcp_capabilities: McpCapabilities {
                http: true,
                sse: false,
            },
            session_capabilities: SessionCapabilities::default(),
        },
        auth_methods: [],
        agent_info: Implementation {
            name: NAME.to_owned(),
            title: DISPLAY_NAME.to_owned(),
            version: identity::VERSION.to_owned(),
        },
        meta: CielrMeta {
            cielr: WireMark {
                wire_version: identity::WIRE_VERSION,
            },
        },
    }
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

/// The HTTP servers of an activation. cielR uses no others, and says so on stderr.
fn http_servers(servers: Vec<McpServer>) -> Vec<HttpServer> {
    let http = servers.into_iter().filter_map(|server| match server {
        McpServer::Http(HttpMcpServer {
            name, url, headers, ..
        }) => Some(HttpServer {
            name,
            url,
            headers: (headers.into_iter())
                .map(|header| (header.name, header.value))
                .collect(),
        }),
        McpServer::Other { kind, name } => {
            let kind = kind.as_deref().unwrap_or("stdio");
            eprintln!(
                "{NAME}: ignoring MCP server {name}: cielR uses HTTP servers only, not {kind}"
            );
            None
        }
    });
    http.collect()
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
