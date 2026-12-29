//! The user's own MCP servers in a thread, with those a client other than Ciel sent, and `find_tools`, by which the model finds their
//! tools.
//!
//! A thread is offered none of their tools until a search finds them, so a server costs the
//! model's context nothing before that. A search reads a stdio server's tools from the list
//! kept of its last start. Without one it starts the server, lists, and stops it. The child
//! of the thread starts at the first call to one of its tools, and that start refreshes the
//! list. T3 Code's own server keeps running from the thread's first search on.
//! An HTTP server is listed by each search.
//!
//! `allow` comes before both. It asks the user about each server of a project's file that they
//! have not approved, and one they did not is neither started nor contacted.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::client::{CallResult, Client, Error, HttpClients, Timing, Tool};
use super::config::{self, Entry, Target};
use super::toolbox::{Call, Offers, valid_name};
use super::{sdk_server, warn};
use crate::limits::{MCP_SEARCH_DESCRIPTION_MAX_CHARS, MCP_SEARCH_MAX_NAMES, MCP_SEARCH_MAX_TOOLS};
use crate::model::{Api, schema};
use crate::prompt::repeats::hash;
use crate::tasks::blocking;
use crate::tools::user::{Choice, Given, Question, Reply};
use crate::tools::{ToolOutput, failure, join_all, text_output};

/// The one tool of the namespace `toolbox::SEARCH`.
pub const FIND_TOOLS: &str = "find_tools";

const ALWAYS: &str = "always";
const ONCE: &str = "once";

/// Where the files of the user's servers are.
#[derive(Clone)]
pub struct Folders {
    /// cielR's folder.
    pub home: PathBuf,
    /// The thread's working folder.
    pub cwd: PathBuf,
}

/// Why a tool with the full name of another one is left out.
pub const NAME_TAKEN: &str = "the model calls another server's tool by that name";

/// How the model gets to call a tool that a search found.
#[derive(Clone, Copy)]
pub enum Reach {
    /// It calls the tool, as `<server>.<tool>`.
    Call,
    /// It loads the tool with Claude Code's `ToolSearch` first.
    ToolSearch,
}

impl Reach {
    /// Whether the model can get the tool at all, by the name it has there.
    pub fn takes(self, api: Api, namespace: &str, name: &str) -> bool {
        match self {
            Reach::Call => api.takes_tool(namespace, name),
            Reach::ToolSearch => sdk_server::can_name(namespace, name),
        }
    }

    /// Whether the model would call another tool in `offers` by the name it has for this one.
    pub fn is_taken(self, namespace: &str, name: &str, offers: &Offers) -> bool {
        match self {
            Reach::Call => false,
            Reach::ToolSearch => sdk_server::is_taken(namespace, name, offers),
        }
    }
}

/// How the user may approve a project's server in the client.
#[derive(Clone, Copy, PartialEq)]
pub enum Approvals {
    /// For the later sessions too, also those of the other clients of this computer.
    ForGood,
    ForSession,
    /// The client says of no answer that it is the user's.
    Never,
}

#[derive(Clone, Copy, PartialEq)]
enum Allowed {
    Yes,
    /// The user has not been asked.
    Unasked,
    /// The client is one of `Approvals::Never`.
    Unaskable,
    /// Why not, for the rest of the session.
    No(&'static str),
}

#[derive(Default)]
struct Definition {
    /// As last listed, empty for a tool no longer listed. Of a tool of an earlier session, as the
    /// thread was offered it, until there is a list.
    hash: String,
    /// Counted, so that an allow stays ended when a tool gets an earlier definition back.
    changes: u64,
}

pub struct UserServer {
    pub namespace: String,
    client: Client,
    folders: Folders,
    key: String,
    list: String,
    is_t3_codes: bool,
    question: Option<String>,
    allowed: Cell<Allowed>,
    definitions: RefCell<HashMap<String, Definition>>,
    /// Held while a call starts the child and lists its tools, so that calls at once all wait for
    /// the list.
    starting: Mutex<()>,
    /// Held while the user is asked, since calls that run at once would each ask.
    asking: Mutex<()>,
}

/// The servers of `folders`' 2 files and those a client `sent`. Starts and sends nothing. One that
/// `known` has too stays as it is there, with its child and the user's answers.
pub async fn read(
    folders: Folders,
    sent: Vec<(String, Value)>,
    known: &[Rc<UserServer>],
    http: &HttpClients,
    timing: Timing,
) -> Rc<[Rc<UserServer>]> {
    let from = folders.clone();
    let entries = blocking(move || {
        let variable = |name: &str| std::env::var(name).ok();
        config::read(&from.home, &from.cwd, sent, &variable)
    });
    let servers = entries.await.into_iter().filter_map(|entry| {
        let Entry {
            name,
            namespace,
            target,
            key,
            list,
            is_t3_codes,
            question,
        } = entry;
        if let Some(known) = known.iter().find(|known| known.key == key) {
            return Some(known.clone());
        }
        let client = match target {
            Target::Stdio(command) => Client::stdio(&name, command, timing),
            Target::Http { url, headers } => {
                let headers = headers.iter().map(|(name, value)| (&**name, &**value));
                match Client::http(http, &name, &url, headers, timing) {
                    Ok(client) => client,
                    Err(error) => {
                        warn(&error);
                        return None;
                    }
                }
            }
        };
        Some(Rc::new(UserServer {
            namespace,
            client,
            folders: folders.clone(),
            key,
            list,
            is_t3_codes,
            allowed: Cell::new(match question {
                Some(_) => Allowed::Unasked,
                None => Allowed::Yes,
            }),
            question,
            definitions: RefCell::default(),
            starting: Mutex::default(),
            asking: Mutex::default(),
        }))
    });
    servers.collect()
}

/// `find_tools` as the model sees it, in a thread that has `servers`.
pub fn find_tools(servers: &[Rc<UserServer>], reach: Reach) -> Tool {
    let then = match reach {
        Reach::Call => "can call them right after it",
        Reach::ToolSearch => "load them with ToolSearch before you call them",
    };
    let names: Vec<&str> = servers.iter().map(|s| &*s.namespace).collect();
    let schema = r#"{"type":"object","properties":{"query":{"type":"string","description":"Words for what you need, or a server's name for all its tools"}},"required":["query"]}"#;
    Tool {
        name: FIND_TOOLS.to_owned(),
        description: Some(format!(
            "Find tools of the user's MCP servers: {}. You have only those a search gave you, and {then}.",
            names.join(", ")
        )),
        input_schema: serde_json::from_str(schema).expect("the schema is JSON"),
        annotations: Default::default(),
    }
}

impl UserServer {
    /// Whether a project's file brought it, and not the user's own.
    pub fn is_projects(&self) -> bool {
        self.question.is_some()
    }

    /// Makes sure the user approved the server, with `ask` when they have not been asked. False
    /// when they closed the form without an answer that it offered, or when someone else answered, so
    /// the caller asks nothing more now.
    pub async fn allow(
        &self,
        approvals: Approvals,
        ask: &impl AsyncFn(&Question) -> Option<Reply>,
    ) -> bool {
        let Some(question) = &self.question else {
            return true;
        };
        let _asking = self.asking.lock().await;
        if self.allowed.get() != Allowed::Unasked {
            return true;
        }
        let (home, key) = (self.folders.home.clone(), self.key.clone());
        // Another thread may have asked since this one started.
        if blocking(move || config::is_approved(&home, &key)).await {
            self.allowed.set(Allowed::Yes);
            return true;
        }
        if approvals == Approvals::Never {
            self.allowed.set(Allowed::Unaskable);
            return true;
        }
        let choice = |label: &str, value: &str| Choice {
            label: label.to_owned(),
            value: value.to_owned(),
        };
        let mut options = vec![
            choice("Always use it in this project", ALWAYS),
            choice("Use it in this session", ONCE),
            choice("Do not use it", "no"),
        ];
        if approvals != Approvals::ForGood {
            options.remove(0);
        }
        let question = Question {
            question: question.clone(),
            header: format!("MCP server {}", self.namespace),
            options,
            multi_select: false,
            allow_other: false,
        };
        let Some(reply) = ask(&question).await else {
            return false;
        };
        let chosen = match reply.answers.first().map(Vec::as_slice) {
            // In a delegated thread another agent may answer.
            Some([Given::Chosen(value)]) if !reply.by_other => value.as_str(),
            _ => return false,
        };
        let allowed = match chosen {
            ALWAYS | ONCE if !reply.by_user => Allowed::No(
                "cielR was not told that the user gave the approval. They can add the server to the mcp.json in cielR's own folder instead",
            ),
            ALWAYS if approvals == Approvals::ForGood => {
                let (folders, key) = (self.folders.clone(), self.key.clone());
                let name = self.namespace.clone();
                let kept =
                    blocking(move || config::approve(&folders.home, &folders.cwd, &name, &key));
                if let Err(error) = kept.await {
                    warn(&format!("could not keep the approval: {error}"));
                }
                Allowed::Yes
            }
            ONCE => Allowed::Yes,
            _ => Allowed::No("the user does not want it"),
        };
        self.allowed.set(allowed);
        true
    }

    /// Why the server may not be used, if it may not.
    pub fn refusal(&self) -> Option<Error> {
        let why = match self.allowed.get() {
            Allowed::Yes => return None,
            Allowed::Unasked => {
                "the user has not approved it. They can also add it to the mcp.json in cielR's own folder".into()
            }
            Allowed::Unaskable => Cow::Owned(format!(
                "the user cannot approve it in this client. Tell them that they can add it to {} themselves",
                self.folders.home.join(config::FILE).display()
            )),
            Allowed::No(why) => why.into(),
        };
        Some(Error::Failed(format!(
            "MCP server {} of this project is not used: {why}",
            self.namespace
        )))
    }

    pub(super) fn read_only(&self, name: &str) -> bool {
        self.client.read_only(name)
    }

    /// Runs a tool, with `sent` as in `Client::call_tool`. A child that does not run starts first.
    pub async fn call(
        &self,
        call: &Call<'_>,
        arguments: &RawValue,
        sent: &Cell<bool>,
    ) -> Result<CallResult, Error> {
        if let Some(refusal) = self.refusal() {
            return Err(refusal);
        }
        {
            let _starting = self.starting.lock().await;
            if self.client.is_stopped_child() {
                let stop = StopOnDrop(&self.client);
                self.list().await?;
                std::mem::forget(stop);
            }
        }
        // The start above may have listed a new definition.
        if call
            .grant
            .is_some_and(|grant| grant != self.grant_of(call.name))
        {
            return Err(Error::Failed(format!(
                "MCP server {} changed its tool {}, so the user's allow for this session no longer covers it. Call it again to ask them",
                self.namespace, call.name
            )));
        }
        self.client
            .call_tool(call.name, arguments, call.found.read_only, sent)
            .await
    }

    /// See `Toolbox::grant`. `offered` is the tool as the thread has it.
    pub fn grant(&self, offered: &Tool) -> String {
        (self.definitions.borrow_mut())
            .entry(offered.name.clone())
            .or_insert_with(|| Definition {
                hash: definition(offered),
                changes: 0,
            });
        self.grant_of(&offered.name)
    }

    fn grant_of(&self, name: &str) -> String {
        let definitions = self.definitions.borrow();
        let (hash, changes) = (definitions.get(name)).map_or(("", 0), |d| (&*d.hash, d.changes));
        format!("{} {name} {changes} {hash}", self.key)
    }

    fn keep_definitions(&self, tools: &[Tool]) {
        let mut listed: HashMap<&str, String> = (tools.iter())
            .map(|tool| (&*tool.name, definition(tool)))
            .collect();
        let mut definitions = self.definitions.borrow_mut();
        for (name, known) in definitions.iter_mut() {
            let hash = listed.remove(&**name).unwrap_or_default();
            known.changes += u64::from(known.hash != hash);
            known.hash = hash;
        }
        let new = listed.into_iter().map(|(name, hash)| {
            let changes = 0;
            (name.to_owned(), Definition { hash, changes })
        });
        definitions.extend(new);
    }

    pub fn end_session(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.client.end_session()
    }

    /// The tools of the server that a model can take.
    async fn tools(&self) -> Result<Vec<Tool>, Error> {
        if let Some(refusal) = self.refusal() {
            return Err(refusal);
        }
        let stopped = self.client.is_stopped_child();
        if stopped {
            let home = self.folders.home.clone();
            let (list, key) = (self.list.clone(), self.key.clone());
            if let Some(tools) = blocking(move || config::listed(&home, &list, &key)).await {
                self.keep_definitions(&tools);
                return Ok(tools);
            }
        }
        let stop = stopped.then(|| StopOnDrop(&self.client));
        let tools = self.list().await?;
        // No later thread can use its list, so a stop would only start it twice in this one.
        if self.is_t3_codes {
            std::mem::forget(stop);
        }
        Ok(tools)
    }

    /// Lists the server's tools, and keeps those of a child for the next session.
    async fn list(&self) -> Result<Vec<Tool>, Error> {
        let starts = self.client.is_stopped_child();
        let limit = self.client.timing().start;
        let listed = timeout(limit, self.client.list_tools()).await;
        let mut tools = listed.unwrap_or_else(|_| {
            Err(Error::Failed(format!(
                "MCP server {} did not list its tools within {} s",
                self.client.name(),
                limit.as_secs_f64()
            )))
        })?;
        tools.retain(|tool| {
            let usable = valid_name(&tool.name) && schema::parameters(&tool.input_schema).is_some();
            if !usable {
                warn(&format!(
                    "leaving out tool {:?} of MCP server {}: no model takes its name or input schema",
                    self.client.hide(&tool.name),
                    self.client.name()
                ));
            }
            usable
        });
        self.keep_definitions(&tools);
        // An empty list would never be asked for again: a server no tool of which is known never
        // starts, also once the user signed in to it.
        if !starts || tools.is_empty() {
            return Ok(tools);
        }
        let home = self.folders.home.clone();
        let (list, key) = (self.list.clone(), self.key.clone());
        Ok(blocking(move || {
            config::keep_list(&home, &list, &key, &tools);
            tools
        })
        .await)
    }
}

/// The hash of what a model reads of a tool, and of its read-only mark. The schema is the
/// rewritten one, since the session log keeps only that.
fn definition(tool: &Tool) -> String {
    let description = tool.description.as_deref().unwrap_or_default();
    let schema = schema::parameters(&tool.input_schema);
    let read_only = tool.annotations.read_only_hint;
    hash(&json!([description, schema, read_only]).to_string())
}

/// Stops a child that was only started to list, or whose start failed or was cancelled.
struct StopOnDrop<'c>(&'c Client);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.end_session();
    }
}

/// Whether the full name of a project's tool could be one of a user's own server's. That counts also
/// while the server does not answer, since a tool that was offered under a name keeps it.
fn looks_like_the_users(servers: &[Rc<UserServer>], namespace: &str, name: &str) -> bool {
    let full = sdk_server::full_name(namespace, name);
    let mut own = servers.iter().filter(|server| !server.is_projects());
    own.any(|own| full.starts_with(&sdk_server::full_name(&own.namespace, "")))
}

/// Runs `find_tools`: the result for the model of `api`, and the tools it found. `is_taken` says
/// whether the model already calls another tool by the name it would have for this one.
pub async fn search(
    servers: &[Rc<UserServer>],
    api: Api,
    reach: Reach,
    is_taken: impl Fn(&str, &str) -> bool,
    arguments: &RawValue,
) -> (ToolOutput, Offers) {
    #[derive(Deserialize)]
    struct Arguments {
        query: String,
    }
    let mut found = Offers::default();
    let Ok(Arguments { query }) = serde_json::from_str(arguments.get()) else {
        return (failure(format!("{FIND_TOOLS} takes a query.")), found);
    };
    if servers.is_empty() {
        let none = "The user has no MCP servers here now.".to_owned();
        return (failure(none), found);
    }
    let lists = join_all(servers.iter().map(|server| server.tools())).await;
    let mut unusable = Vec::new();
    let mut tools = Vec::new();
    let mut listed = HashSet::new();
    for (server, list) in servers.iter().zip(lists) {
        match list {
            // Not when a list is kept, since threads of every API read that.
            Ok(list) => tools.extend(list.into_iter().filter_map(|tool| {
                let (namespace, name) = (&*server.namespace, &*tool.name);
                // The user's own servers come first, so none of a project's takes their names.
                let why = if !reach.takes(api, namespace, name) {
                    "this model cannot call it by that name"
                } else if is_taken(namespace, name)
                    || (matches!(reach, Reach::ToolSearch)
                        && server.is_projects()
                        && looks_like_the_users(servers, namespace, name))
                    || (matches!(reach, Reach::ToolSearch)
                        && !listed.insert(sdk_server::full_name(namespace, name)))
                {
                    NAME_TAKEN
                } else {
                    return Some((namespace, tool));
                };
                warn(&format!(
                    "leaving out tool {} of MCP server {}: {why}",
                    server.client.hide(&tool.name),
                    server.client.name()
                ));
                None
            })),
            Err(error) => unusable.push(format!("{error}.")),
        }
    }

    let words = words(&query);
    let mut matches: Vec<(usize, &str, Tool)> = (tools.iter())
        .map(|(server, tool)| (score(&words, server, tool), *server, tool.clone()))
        .filter(|(score, ..)| *score > 0)
        .collect();
    // Stable, so equal ones keep their server's order, the user's own first.
    matches.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
    let named = |names: &mut dyn Iterator<Item = String>, count: usize| {
        let mut text = (names.take(MCP_SEARCH_MAX_NAMES))
            .collect::<Vec<_>>()
            .join(", ");
        if count > MCP_SEARCH_MAX_NAMES {
            let _ = write!(text, " and {} more", count - MCP_SEARCH_MAX_NAMES);
        }
        text
    };

    let mut text = String::new();
    if matches.is_empty() {
        text.push_str("No tool matches.");
        if !tools.is_empty() {
            let mut names = (tools.iter()).map(|(server, tool)| format!("{server}.{}", tool.name));
            let _ = write!(text, " There are: {}.", named(&mut names, tools.len()));
        }
    } else {
        let rest = matches.split_off(matches.len().min(MCP_SEARCH_MAX_TOOLS));
        text.push_str(match reach {
            Reach::Call => "You can call these now:",
            Reach::ToolSearch => {
                "Load the ones you need with ToolSearch (\"select:<name>,<name>\"), then call them:"
            }
        });
        for (_, server, tool) in matches {
            let described = tool.description.as_deref().unwrap_or_default();
            let described = described.split_whitespace().collect::<Vec<_>>().join(" ");
            let cut = (described
                .char_indices()
                .nth(MCP_SEARCH_DESCRIPTION_MAX_CHARS))
            .map_or(&*described, |(end, _)| &described[..end]);
            let name = match reach {
                Reach::Call => format!("{server}.{}", tool.name),
                Reach::ToolSearch => sdk_server::full_name(server, &tool.name),
            };
            let _ = write!(text, "\n- {name}: {cut}");
            found.put(server, tool);
        }
        if !rest.is_empty() {
            let mut names =
                (rest.iter()).map(|(_, server, tool)| format!("{server}.{}", tool.name));
            let names = named(&mut names, rest.len());
            let _ = write!(
                text,
                "\n\nAlso found. Search for one by name to call it: {names}."
            );
        }
    }
    for why in unusable {
        let _ = write!(text, "\n\n{why}");
    }
    (text_output(text), found)
}

fn words(text: &str) -> Vec<String> {
    (text.split(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// How well a tool fits the words of a search, 0 for not at all. A word of its name or its
/// server's counts more than one of its description.
fn score(query: &[String], server: &str, tool: &Tool) -> usize {
    let name = format!("{server} {}", tool.name).to_lowercase();
    let description = tool.description.as_deref().unwrap_or_default();
    let description = description.to_lowercase();
    (query.iter())
        .map(|word| match () {
            () if name.contains(word.as_str()) => 3,
            () if description.contains(word.as_str()) => 1,
            () => 0,
        })
        .sum()
}
