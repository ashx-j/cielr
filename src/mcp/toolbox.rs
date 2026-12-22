//! The MCP tools of one thread, the same for every engine: the servers they come from, the
//! tools the thread is offered, and their calls. Nothing here knows how an engine tells its
//! model about a tool.
//!
//! An engine keeps one `Toolbox` per thread:
//!
//! 1. Each activation gives it the servers with `set_servers`, which sends nothing.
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
//! 5. When the thread closes, `close` ends the servers' sessions.
//!
//! A server that fails costs its tools and a warning on stderr, never the turn. The next turn
//! tries it again.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::time::timeout;

use super::client::{Client, Error, HttpClients, Timing, Tool};
use super::{output, warn};
use crate::approvals::Owner;
use crate::identity;
use crate::limits::{MCP_CLOSE_TIMEOUT, MCP_LIST_TRIES, MCP_TOOL_NAME_MAX_BYTES};
use crate::model::{Api, schema};
use crate::tools::{CancelSignal, ToolOutput, failure};

/// The namespace of Ciel's tools, and the name Ciel gives its server in every activation
/// (`packages/provider-acp/src/server/adapter.ts`, `acpMcpContext`). It sends no other server.
/// Its tools run without a permission, so a server of the user's own must never get this name.
pub const CIEL: &str = "ciel";

/// Ciel's tool that makes its server list more tools.
const TOOL_SEARCH: &str = "tool_search";

/// An HTTP server of an activation. Its headers are never stored.
pub struct HttpServer {
    pub name: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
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
    /// `Owner::Ciel` runs in every mode without a permission or a review.
    pub owner: Owner,
    /// The server says the tool changes nothing, so it may run next to other such calls.
    pub read_only: bool,
}

/// A call the model made of an MCP tool.
pub struct Call<'a> {
    /// Names the file that holds the whole result when it is cut.
    pub call_id: &'a str,
    pub namespace: &'a str,
    pub name: &'a str,
    /// The model's arguments, as text. Empty text counts as no arguments.
    pub arguments: &'a str,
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

/// See the module's comment.
pub struct Toolbox {
    http: HttpClients,
    timing: Timing,
    /// Whose model calls the tools.
    api: Api,
    /// Replaced as a whole by an activation, while a call may still use the earlier ones.
    servers: RefCell<Rc<[Server]>>,
    /// Every tool the thread is offered, with the latest definition a server gave.
    offers: RefCell<Offers>,
}

impl Toolbox {
    /// A toolbox with no servers and no tools. `http` holds the process's clients for MCP.
    pub fn new(http: HttpClients, timing: Timing) -> Toolbox {
        Toolbox {
            http,
            timing,
            api: Api::ChatGpt,
            servers: RefCell::new(Rc::new([])),
            offers: RefCell::default(),
        }
    }

    /// Leaves out the tools the model of `api` cannot call.
    pub fn on(mut self, api: Api) -> Toolbox {
        self.api = api;
        self
    }

    /// Replaces the servers with an activation's. Sends nothing to those. A server whose name,
    /// URL or headers cannot be used is left out with a warning. The session of a replaced
    /// server ends with its last running call. Its new list is still due after a `tool_search`
    /// that ran before.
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
        let servers = servers.collect();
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

    /// Lists the servers that have no list yet or failed to give one, and returns the tools the
    /// thread was not offered. Call it when a turn starts.
    pub async fn connect(&self) -> Offers {
        self.list(|server| server.stale.get() || server.tries.get() > 0)
            .await
    }

    /// Lists again the servers whose `tool_search` ran since their last list, and returns the
    /// tools the thread was not offered. Call it after each round of calls. It sends nothing
    /// when no `tool_search` ran. When the list fails, the next `MCP_LIST_TRIES - 1` calls try
    /// again.
    pub async fn find_new(&self) -> Offers {
        self.list(|server| server.tries.get() > 0).await
    }

    /// Adds tools `connect` or `find_new` returned, once they are logged.
    pub fn offer(&self, new: Offers) {
        self.offers.borrow_mut().extend(new);
    }

    /// Reads every tool the thread is offered, with its latest definition.
    pub fn with_offers<R>(&self, read: impl FnOnce(&Offers) -> R) -> R {
        read(&self.offers.borrow())
    }

    /// The tool a call names, if the thread is offered it.
    pub fn find(&self, namespace: &str, name: &str) -> Option<Found> {
        let offers = self.offers.borrow();
        let tool = offers.get(namespace, name)?;
        Some(Found {
            owner: match namespace {
                CIEL => Owner::Ciel,
                _ => Owner::UserMcp,
            },
            read_only: tool.annotations.read_only_hint,
        })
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
        let servers = self.servers.borrow().clone();
        let Some(server) = pick(&servers, call) else {
            return failure(format!(
                "No MCP server with the tool {} is connected.",
                call.name
            ));
        };
        if call.namespace == CIEL && call.name == TOOL_SEARCH {
            server.tries.set(MCP_LIST_TRIES);
        }
        let sent = Cell::new(false);
        let result = tokio::select! {
            result = server.client.call_tool(call.name, arguments, &sent) => result,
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
        let servers = self.servers.replace(Rc::new([]));
        // Each task runs on its own, so a server that hangs does not keep the others waiting.
        let ending: Vec<_> = (servers.iter())
            .filter_map(|server| server.client.end_session())
            .collect();
        let _ = timeout(MCP_CLOSE_TIMEOUT, async {
            for task in ending {
                let _ = task.await;
            }
        })
        .await;
    }

    /// Lists the servers `due` picks. A tool the thread is offered already takes the
    /// definition listed now, and is not returned.
    async fn list(&self, due: impl Fn(&Server) -> bool) -> Offers {
        let servers = self.servers.borrow().clone();
        let mut new = Offers::default();
        for server in servers.iter().filter(|server| due(server)) {
            let name = server.client.name();
            let listed = timeout(self.timing.list, server.client.list_tools()).await;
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
                if !valid_name(&tool.name) || !self.api.takes_tool(&server.namespace, &tool.name) {
                    warn(&format!(
                        "leaving out tool {:?} of MCP server {name}: no model takes that name",
                        tool.name
                    ));
                    continue;
                }
                if let Some(owner) = owner(&servers, &server.namespace, &tool.name)
                    && !std::ptr::eq(owner, server)
                {
                    warn(&format!(
                        "leaving out tool {} of MCP server {name}: MCP server {} has it too",
                        tool.name,
                        owner.client.name()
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
                    Some(_) => offers.put(&server.namespace, tool),
                }
            }
        }
        new
    }
}

/// The namespace of the server an activation calls `name`: that name, in the characters a
/// provider takes. `None` when it has no name, or cielR's own, whose tools are cielR's.
fn namespace(name: &str) -> Option<String> {
    let taken = |c: char| if is_name_char(c) { c } else { '_' };
    let namespace: String = (name.chars().map(taken))
        .take(MCP_TOOL_NAME_MAX_BYTES)
        .collect();
    (!namespace.is_empty() && namespace != identity::NAME).then_some(namespace)
}

/// The server that owns a tool, if one listed it.
fn owner<'s>(servers: &'s [Server], namespace: &str, name: &str) -> Option<&'s Server> {
    let mut own = servers.iter().filter(|s| s.namespace == namespace);
    own.find(|server| server.owns.borrow().contains(name))
}

/// The server a call goes to: the tool's owner. A tool no server listed, such as one Ciel
/// forgot when it restarted, goes to the namespace's first server.
fn pick<'s>(servers: &'s [Server], call: &Call<'_>) -> Option<&'s Server> {
    let first = || servers.iter().find(|s| s.namespace == call.namespace);
    owner(servers, call.namespace, call.name).or_else(first)
}

/// Whether every provider takes `name` as a tool's name. One that is not taken would fail each
/// later request of the thread.
fn valid_name(name: &str) -> bool {
    (1..=MCP_TOOL_NAME_MAX_BYTES).contains(&name.len()) && name.chars().all(is_name_char)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}
