//! The MCP tools of one thread, the same for every engine: the servers they come from, the
//! tools the thread is offered, and their calls. Nothing here knows how an engine tells its
//! model about a tool.
//!
//! An engine keeps one `Toolbox` per thread:
//!
//! 1. Each activation gives it the servers with `activate`, which sends nothing.
//! 2. Under the session lock, `restore` takes the tools the thread's log says it was offered. A
//!    thread keeps those whether or not a server still lists them.
//! 3. When a turn starts, `connect` lists the servers that have no list yet. After each round
//!    of calls, `find_new` lists again the ones whose `tool_search` ran. Both return only tools
//!    the thread was not offered yet. The engine logs them (`Record::ToolsOffered`), tells its
//!    model, and then passes them to `offer`. A tool the thread has keeps its definition when
//!    the server's new one is no object schema.
//! 4. `find` says whose tool a call names, which decides whether the call needs a permission,
//!    and `call` runs it. A call that failed, or whose outcome nobody knows, is a failed
//!    `ToolOutput` for the model.
//!
//! 5. When the thread closes, `close` ends the servers' sessions and stops their children.
//!
//! The user's own servers (`user`) join with `use_folders`, and those of a client other than Ciel join
//! them with `activate`. `connect` reads their files once and
//! offers the model `find_tools`, which it answers itself. The next `find_new` returns what a
//! search found. The engine calls `approve` before `call`, which asks the user about a server
//! that a project's file brought. Such a server never has Ciel's trust: `find` gives that to
//! the namespace `CIEL` of a server that Ciel sent. `config` lets no entry have the name, and calls
//! of it only ever go to an activation's server.
//!
//! A server that fails costs its tools and a warning on stderr, never the turn. The next turn
//! tries it again.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::time::timeout;

use super::client::{Client, Error, HttpClients, Timing, Tool};
use super::user::{self, Approvals, FIND_TOOLS, Folders, NAME_TAKEN, Reach, UserServer};
use super::{output, warn};
use crate::approvals::Owner;
use crate::identity;
use crate::limits::{MCP_CLOSE_TIMEOUT, MCP_LIST_TRIES, MCP_TOOL_NAME_MAX_BYTES};
use crate::model::{Api, schema};
use crate::tools::user::{Question, Reply};
use crate::tools::{CancelSignal, ToolOutput, failure, join_all};

/// The namespace of Ciel's tools, and the name Ciel gives its server in every activation
/// (`packages/provider-acp/src/server/adapter.ts`, `acpMcpContext`). It sends no other server.
/// Its tools run without a permission, so no server of the user's own or of another client gets this
/// name.
pub const CIEL: &str = "ciel";

/// The namespace of cielR's `find_tools`.
pub const SEARCH: &str = "mcp";

/// Ciel's tool that makes its server list more tools.
const TOOL_SEARCH: &str = "tool_search";

/// An HTTP server that Ciel sent with an activation. Its headers are never stored.
pub struct HttpServer {
    pub name: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// The servers of an activation.
pub enum Servers {
    Ciel(Vec<HttpServer>),
    /// Of any other client, by name, each as an entry of an `mcp.json`. They count as the user's own.
    Client(Vec<(String, Value)>),
}

/// The tools of one namespace.
#[derive(Serialize, Deserialize, Debug)]
pub struct Namespace {
    pub name: String,
    pub tools: Vec<Tool>,
}

/// Tools by namespace, in the order they were first offered. A name is in a namespace once.
#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(transparent)]
pub struct Offers(Vec<Namespace>);

impl Offers {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn namespaces(&self) -> &[Namespace] {
        &self.0
    }

    pub fn get(&self, namespace: &str, name: &str) -> Option<&Tool> {
        let known = self.0.iter().find(|known| known.name == namespace)?;
        known.tools.iter().find(|tool| tool.name == name)
    }

    /// Adds a tool. One the namespace has already keeps its place and gets this definition.
    pub fn put(&mut self, namespace: &str, tool: Tool) {
        let index = self.0.iter().position(|known| known.name == namespace);
        let index = index.unwrap_or_else(|| {
            self.0.push(Namespace {
                name: namespace.to_owned(),
                tools: Vec::new(),
            });
            self.0.len() - 1
        });
        let tools = &mut self.0[index].tools;
        match tools.iter_mut().find(|known| known.name == tool.name) {
            Some(known) => *known = tool,
            None => tools.push(tool),
        }
    }

    /// Adds the tools of `more` (`put`).
    pub fn extend(&mut self, more: Offers) {
        for (namespace, tool) in more.into_tools() {
            self.put(&namespace, tool);
        }
    }

    fn into_tools(self) -> impl Iterator<Item = (String, Tool)> {
        self.0.into_iter().flat_map(|namespace| {
            let Namespace { name, tools } = namespace;
            tools.into_iter().map(move |tool| (name.clone(), tool))
        })
    }
}

/// What `Toolbox::find` says about a tool the thread is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    /// `Owner::Ciel` runs in every mode without a permission or a review. `Owner::Cielr` is
    /// `find_tools`, which runs the same way except in mode `plan`: it may start a server.
    pub owner: Owner,
    /// The server says the tool changes nothing, so it may run next to other such calls.
    pub read_only: bool,
    /// A server would get the call. Without one it fails, so nobody has to decide on it.
    pub connected: bool,
}

/// A call the model made of an MCP tool.
pub struct Call<'a> {
    /// Names the file that holds the whole result when it is cut.
    pub call_id: &'a str,
    pub namespace: &'a str,
    pub name: &'a str,
    /// The model's arguments, as text. Empty text counts as no arguments.
    pub arguments: &'a str,
    /// What `Toolbox::find` said when the call was decided on. A call of a tool of Ciel's, which
    /// nobody is asked about, reaches no other server.
    pub found: Found,
    /// Of a call that runs only because the user allowed its tool for the session: the
    /// `Toolbox::grant` they allowed. The call fails when that is no longer the tool's.
    pub grant: Option<&'a str>,
}

struct Server {
    namespace: String,
    client: Client,
    /// The names of the tools it owns: it was the first of its namespace to list them. Their
    /// definitions come from it, and their calls go to it.
    owns: RefCell<HashSet<String>>,
    /// It has no list yet, or its last try to list failed.
    stale: Cell<bool>,
    /// The lists `find_new` may still try since its `tool_search` ran. 0 once one worked.
    tries: Cell<u32>,
}

impl Server {
    fn is_ciels(&self) -> bool {
        self.namespace == CIEL
    }
}

/// See the module's comment.
pub struct Toolbox {
    http: HttpClients,
    timing: Timing,
    /// Whose model calls the tools.
    api: Api,
    reach: Reach,
    /// Replaced as a whole by an activation, while a call may still use the earlier ones.
    servers: RefCell<Rc<[Server]>>,
    /// A search can add tools only to the session that ran it.
    searched: RefCell<Option<Rc<[Server]>>>,
    /// Every tool the thread is offered, with the latest definition a server gave.
    offers: RefCell<Offers>,
    /// Where the user's servers are read from.
    folders: RefCell<Option<Folders>>,
    /// What a client other than Ciel sent.
    sent: RefCell<Vec<(String, Value)>>,
    /// Counts the changes of `folders` and `sent`.
    changes: Cell<u64>,
    /// The `changes` when `user` was read.
    read: Cell<u64>,
    user: RefCell<Rc<[Rc<UserServer>]>>,
    /// What searches found and no `find_new` returned yet.
    found: RefCell<Offers>,
    /// A list ran, and what it found did not reach `offer`, such as when the user stopped the turn.
    unoffered: Cell<bool>,
}

impl Toolbox {
    /// A toolbox with no servers and no tools. `http` holds the process's clients for MCP.
    pub fn new(http: HttpClients, timing: Timing) -> Toolbox {
        Toolbox {
            http,
            timing,
            api: Api::ChatGpt,
            reach: Reach::Call,
            servers: RefCell::new(Rc::new([])),
            searched: RefCell::default(),
            offers: RefCell::default(),
            folders: RefCell::default(),
            sent: RefCell::default(),
            changes: Cell::new(0),
            read: Cell::new(0),
            user: RefCell::new(Rc::new([])),
            found: RefCell::default(),
            unoffered: Cell::default(),
        }
    }

    /// Adds the user's own servers. The first `connect` reads their files. A later activation
    /// changes nothing, so a running child and the user's answers stay.
    pub fn use_folders(&self, folders: Folders) {
        if self.folders.replace(Some(folders)).is_none() {
            self.changes.update(|count| count + 1);
        }
    }

    /// Takes the servers of an activation. When a client other than Ciel sends others than before, the
    /// next `connect` reads the user's files again too.
    pub fn activate(&self, servers: Servers) {
        match servers {
            Servers::Ciel(servers) => {
                if !self.sent.borrow().is_empty() {
                    self.set_sent(Vec::new());
                }
                self.set_servers(servers);
            }
            Servers::Client(sent) => {
                self.set_servers(Vec::new());
                self.set_sent(sent);
            }
        }
    }

    /// Never part of its caller, so that a thread of Ciel holds none of it in memory.
    #[inline(never)]
    fn set_sent(&self, sent: Vec<(String, Value)>) {
        if *self.sent.borrow() != sent {
            self.sent.replace(sent);
            self.changes.update(|count| count + 1);
        }
    }

    /// Leaves out the tools the model of `api` cannot call.
    pub fn on(mut self, api: Api) -> Toolbox {
        self.api = api;
        self
    }

    /// Tells the model to load what a search found with Claude Code's `ToolSearch`.
    pub fn deferred(mut self) -> Toolbox {
        self.reach = Reach::ToolSearch;
        self
    }

    /// Replaces the servers Ciel sent. Sends nothing to those. A server whose name,
    /// URL or headers cannot be used is left out with a warning. A replaced session ends
    /// after its last running call and the list that follows a successful search.
    pub fn set_servers(&self, servers: Vec<HttpServer>) {
        let old = self.servers.borrow().clone();
        let servers = servers.iter().filter_map(|server| {
            let Some(namespace) = namespace(&server.name) else {
                warn(&format!(
                    "leaving out MCP server {:?}: it cannot have that name",
                    server.name
                ));
                return None;
            };
            let replaced = old.iter().filter(|old| old.namespace == namespace);
            let tries = replaced.map(|old| old.tries.get()).max().unwrap_or(0);
            let headers = (server.headers.iter()).map(|(name, value)| (&**name, &**value));
            match Client::http(&self.http, &server.name, &server.url, headers, self.timing) {
                Ok(client) => Some(Server {
                    namespace,
                    client,
                    owns: RefCell::default(),
                    stale: Cell::new(true),
                    tries: Cell::new(tries),
                }),
                Err(error) => {
                    warn(&error);
                    None
                }
            }
        });
        let servers: Rc<[Server]> = servers.collect();
        if old.len() == servers.len()
            && old
                .iter()
                .zip(servers.iter())
                .all(|(a, b)| a.client.same_server(&b.client))
        {
            for server in old.iter() {
                server.stale.set(true);
            }
            return;
        }
        if !servers.iter().any(Server::is_ciels) {
            self.searched.take();
        }
        *self.servers.borrow_mut() = servers;
    }

    /// Adds the tools the thread's log says it was offered. A tool the toolbox has already
    /// keeps its definition, which is as new or newer.
    pub fn restore(&self, logged: Offers) {
        let mut offers = self.offers.borrow_mut();
        for (namespace, tool) in logged.into_tools() {
            if offers.get(&namespace, &tool.name).is_none() {
                offers.put(&namespace, tool);
            }
        }
    }

    /// Lists the servers that have no list yet or failed to give one, or all when the thread did not
    /// get the tools of the last lists. Returns the tools the thread was not offered. Of the user's servers that is only `find_tools`. Call it when a
    /// turn starts.
    pub async fn connect(&self) -> Offers {
        // An activation during the read is for the next one.
        let changes = self.changes.get();
        let unread = changes != self.read.get();
        let folders = self.folders.borrow().clone().filter(|_| unread);
        if let Some(folders) = folders {
            let (sent, old) = (self.sent.borrow().clone(), self.user.borrow().clone());
            let user = user::read(folders, sent, &old, &self.http, self.timing).await;
            for gone in old
                .iter()
                .filter(|old| !user.iter().any(|new| Rc::ptr_eq(old, new)))
            {
                gone.end_session();
            }
            self.user.replace(user);
            self.read.set(changes);
        }
        let user = self.user.borrow().clone();
        if !user.is_empty() {
            let find_tools = user::find_tools(&user, self.reach);
            let mut found = self.found.borrow_mut();
            found.put(SEARCH, find_tools);
        }
        let all = self.unoffered.get();
        let new = self.list(|server| all || server.stale.get() || server.tries.get() > 0);
        self.with_found(new.await)
    }

    /// Lists again the servers whose `tool_search` ran since their last list, and returns the
    /// tools the thread was not offered. Call it after each round of calls. It sends nothing
    /// when no `tool_search` ran. When the list fails, the next `MCP_LIST_TRIES - 1` calls try
    /// again.
    pub async fn find_new(&self) -> Offers {
        let new = self.list(|server| server.tries.get() > 0);
        self.with_found(new.await)
    }

    /// Refresh existing definitions. New names still need a logged offer on the next turn.
    pub async fn refresh(&self) {
        self.list(|_| true).await;
    }

    /// Adds what the searches found to `new`. As with a list, a tool the thread has only takes
    /// the newer definition, and one with the full name of another is left out.
    fn with_found(&self, mut new: Offers) -> Offers {
        let mut offers = self.offers.borrow_mut();
        for (namespace, tool) in self.found.take().into_tools() {
            match offers.get(&namespace, &tool.name) {
                None if self.is_taken(&namespace, &tool.name, [&*offers, &new]) => {
                    warn(&format!(
                        "leaving out tool {} of MCP server {namespace}: {NAME_TAKEN}",
                        tool.name
                    ));
                }
                None => new.put(&namespace, tool),
                Some(_) => offers.put(&namespace, tool),
            }
        }
        new
    }

    /// Whether the model calls another tool in one of `offers` by the name of this one.
    fn is_taken(&self, namespace: &str, name: &str, offers: [&Offers; 2]) -> bool {
        (offers.iter()).any(|offers| self.reach.is_taken(namespace, name, offers))
    }

    /// Adds tools `connect` or `find_new` returned, once they are logged.
    pub fn offer(&self, new: Offers) {
        self.unoffered.set(false);
        self.offers.borrow_mut().extend(new);
    }

    /// Reads every tool the thread is offered, with its latest definition.
    pub fn with_offers<R>(&self, read: impl FnOnce(&Offers) -> R) -> R {
        read(&self.offers.borrow())
    }

    /// The tool a call names, if the thread is offered it.
    pub fn find(&self, namespace: &str, name: &str) -> Option<Found> {
        let offers = self.offers.borrow();
        offers.get(namespace, name)?;
        let user = self.user.borrow();
        let mut projects = user.iter().filter(|server| server.is_projects());
        let servers = self.servers.borrow();
        let server = pick(&servers, namespace, name);
        let own = user.iter().find(|s| s.namespace == namespace);
        Some(Found {
            owner: match namespace {
                SEARCH => Owner::Cielr,
                _ if projects.any(|server| server.namespace == namespace) => Owner::ProjectMcp,
                _ if server.is_some_and(Server::is_ciels) => Owner::Ciel,
                _ => Owner::UserMcp,
            },
            read_only: match own {
                Some(own) => own.read_only(name),
                None => server.is_some_and(|s| !s.stale.get() && s.client.read_only(name)),
            },
            connected: namespace == SEARCH || server.is_some() || own.is_some(),
        })
    }

    /// What it covers when the user allows this tool of one of their servers for the session. It
    /// changes with the server's entry and with the tool's definition. `None` for a tool of any
    /// other server.
    pub fn grant(&self, namespace: &str, name: &str) -> Option<String> {
        let (user, offers) = (self.user.borrow(), self.offers.borrow());
        let server = user.iter().find(|s| s.namespace == namespace)?;
        Some(server.grant(offers.get(namespace, name)?))
    }

    /// Asks the user, with `ask`, about each server of a project's file that a call of a tool of
    /// `namespace` would start or contact and they have not decided on. Fails with the result of a
    /// call that cannot run without their approval. `call` uses no server without it either.
    ///
    /// Call it before anything else decides on the call: the user may change the mode while the
    /// form is open.
    pub async fn approve(
        &self,
        namespace: &str,
        approvals: Approvals,
        ask: impl AsyncFn(&Question) -> Option<Reply>,
    ) -> Result<(), String> {
        let user = self.user.borrow().clone();
        for server in user.iter() {
            let used = [SEARCH, &server.namespace].contains(&namespace);
            if used && !server.allow(approvals, &ask).await {
                break;
            }
        }
        let server = user.iter().find(|server| server.namespace == namespace);
        match server.and_then(|server| server.refusal()) {
            Some(refusal) => Err(refusal.to_string()),
            None => Ok(()),
        }
    }

    /// Runs a call of a tool `find` found. A long result is cut, and `output_dir` then holds
    /// the whole of it. A `cancel` tells the server to stop and ends the call at once. The result
    /// then says whether the tool may have run.
    pub async fn call(
        &self,
        call: &Call<'_>,
        output_dir: &Path,
        cancel: &CancelSignal,
    ) -> ToolOutput {
        let arguments = match call.arguments.trim() {
            "" => "{}",
            arguments => arguments,
        };
        let arguments = match serde_json::from_str::<&RawValue>(arguments) {
            Ok(raw) if raw.get().starts_with('{') => raw,
            _ => {
                return failure(format!(
                    "Invalid arguments for {}: not a JSON object",
                    call.name
                ));
            }
        };
        let (servers, user) = (self.servers.borrow().clone(), self.user.borrow().clone());
        let sent = Cell::new(false);
        let work = async {
            if (call.namespace, call.name) == (SEARCH, FIND_TOOLS) {
                let (output, found) = {
                    let is_taken = |namespace: &str, name: &str| {
                        let offers = [&*self.offers.borrow(), &*self.found.borrow()];
                        self.is_taken(namespace, name, offers)
                    };
                    user::search(&user, self.api, self.reach, is_taken, arguments).await
                };
                let mut waiting = self.found.borrow_mut();
                for (namespace, tool) in found.into_tools() {
                    waiting.put(&namespace, tool);
                }
                return Err(output);
            }
            if let Some(server) = user.iter().find(|s| s.namespace == call.namespace) {
                return Ok(server.call(call, arguments, &sent).await);
            }
            let server = pick(&servers, call.namespace, call.name);
            let Some(server) = server.filter(|s| call.found.owner != Owner::Ciel || s.is_ciels())
            else {
                return Err(not_connected(call.name));
            };
            let search = call.namespace == CIEL && call.name == TOOL_SEARCH;
            if search {
                server.tries.set(MCP_LIST_TRIES);
            }
            let result = server
                .client
                .call_tool(call.name, arguments, call.found.read_only, &sent)
                .await;
            if search && result.is_ok() && self.servers.borrow().iter().any(Server::is_ciels) {
                self.searched.replace(Some(servers.clone()));
            }
            Ok(result)
        };
        let result = tokio::select! {
            result = work => match result {
                Ok(result) => result,
                Err(output) => return output,
            },
            () = cancel.cancelled() => match sent.get() {
                true => Err(Error::OutcomeUnknown("The user stopped the call after it was sent".to_owned())),
                false => return failure("Operation aborted".to_owned()),
            },
        };
        match result {
            Ok(result) => output::tool_output(result, call.call_id, output_dir).await,
            Err(Error::Failed(message)) => failure(message),
            Err(Error::OutcomeUnknown(message)) => failure(format!(
                "Outcome unknown. {message}, and the tool may have run. Check before you call it again."
            )),
        }
    }

    /// Ends the servers' sessions, for at most `MCP_CLOSE_TIMEOUT`. Call it when the thread
    /// closes and none of its calls runs. The toolbox has no servers afterwards.
    pub async fn close(&self) {
        self.searched.take();
        let servers = self.servers.replace(Rc::new([]));
        let user = self.user.replace(Rc::new([]));
        // Each task runs on its own, so a server that hangs does not keep the others waiting.
        let ending: Vec<_> = (servers.iter())
            .filter_map(|server| server.client.end_session())
            .chain(user.iter().filter_map(|server| server.end_session()))
            .collect();
        let _ = timeout(MCP_CLOSE_TIMEOUT, async {
            for task in ending {
                let _ = task.await;
            }
        })
        .await;
    }

    /// Lists the servers `due` picks, all at the same time, and takes their answers in the order of
    /// the servers. A tool the thread is offered already takes the definition listed now, and is
    /// not returned.
    async fn list(&self, due: impl Fn(&Server) -> bool) -> Offers {
        let servers = self.servers.borrow().clone();
        let mut new = Offers::default();
        let searched = self
            .searched
            .take()
            .filter(|old| !Rc::ptr_eq(old, &servers));
        let previous = searched.as_deref().unwrap_or_default();
        let searches = previous
            .iter()
            .filter(|s| s.tries.get() > 0)
            .map(|s| (s, true));
        let current = servers
            .iter()
            .filter(|server| due(server))
            .map(|s| (s, false));
        let due: Vec<_> = searches.chain(current).collect();
        let lists = due.iter().map(|(server, _)| server.client.list_tools());
        let listed = join_all(lists.map(|list| timeout(self.timing.list, list))).await;
        for ((server, retired), listed) in due.into_iter().zip(listed) {
            self.unoffered.set(true);
            let name = server.client.name();
            server.stale.set(!matches!(listed, Ok(Ok(_))));
            server.tries.set(match server.stale.get() {
                true => server.tries.get().saturating_sub(1),
                false => 0,
            });
            let tools = match listed {
                Ok(Ok(tools)) => tools,
                Ok(Err(error)) => {
                    warn(&error);
                    continue;
                }
                Err(_) => {
                    warn(&format!("MCP server {name} did not list its tools in time"));
                    continue;
                }
            };
            for tool in tools {
                let (namespace, tool_name) = (&*server.namespace, &*tool.name);
                if !valid_name(tool_name) || !self.reach.takes(self.api, namespace, tool_name) {
                    warn(&format!(
                        "leaving out tool {:?} of MCP server {name}: no model takes that name",
                        tool.name
                    ));
                    continue;
                }
                if !retired
                    && let Some(owner) = owner(&servers, &server.namespace, &tool.name)
                    && !std::ptr::eq(owner, server)
                {
                    warn(&format!(
                        "leaving out tool {} of MCP server {name}: MCP server {} has it too",
                        tool.name,
                        owner.client.name()
                    ));
                    continue;
                }
                if self.is_taken(namespace, tool_name, [&self.offers.borrow(), &new]) {
                    warn(&format!(
                        "leaving out tool {tool_name} of MCP server {name}: {NAME_TAKEN}"
                    ));
                    continue;
                }
                server.owns.borrow_mut().insert(tool.name.clone());
                if schema::parameters(&tool.input_schema).is_none() {
                    warn(&format!(
                        "leaving out this definition of tool {} of MCP server {name}: no model takes its input schema",
                        tool.name
                    ));
                    continue;
                }
                let mut offers = self.offers.borrow_mut();
                match offers.get(&server.namespace, &tool.name) {
                    None => new.put(&server.namespace, tool),
                    Some(_) if !retired => offers.put(&server.namespace, tool),
                    Some(_) => {}
                }
            }
        }
        if new.is_empty() {
            self.unoffered.set(false);
        }
        new
    }
}

/// The namespace of the server an activation or the user calls `name`: that name, in the
/// characters a provider takes. `None` when it has no name, or one of cielR's own namespaces.
pub(super) fn namespace(name: &str) -> Option<String> {
    let taken = |c: char| if is_name_char(c) { c } else { '_' };
    let namespace: String = (name.chars().map(taken))
        .take(MCP_TOOL_NAME_MAX_BYTES)
        .collect();
    (!["", identity::NAME, SEARCH].contains(&&*namespace)).then_some(namespace)
}

/// The server that owns a tool, if one listed it.
fn owner<'s>(servers: &'s [Server], namespace: &str, name: &str) -> Option<&'s Server> {
    let mut own = servers.iter().filter(|s| s.namespace == namespace);
    own.find(|server| server.owns.borrow().contains(name))
}

/// The result of a call that no server gets.
pub fn not_connected(name: &str) -> ToolOutput {
    failure(format!("No MCP server with the tool {name} is connected."))
}

/// The server a call goes to: the tool's owner. A tool no server listed, such as one Ciel
/// forgot when it restarted, goes to the namespace's first server.
fn pick<'s>(servers: &'s [Server], namespace: &str, name: &str) -> Option<&'s Server> {
    let first = || servers.iter().find(|s| s.namespace == namespace);
    owner(servers, namespace, name).or_else(first)
}

/// Whether every provider takes `name` as a tool's name. One that is not taken would fail each
/// later request of the thread.
pub(super) fn valid_name(name: &str) -> bool {
    (1..=MCP_TOOL_NAME_MAX_BYTES).contains(&name.len()) && name.chars().all(is_name_char)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}
