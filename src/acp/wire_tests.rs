//! Replays every exchange in `reference/wire/` against cielR's message types and the rules of
//! "Wire fixtures" and "ACP: a turn" in `reference/contract.md`.
//!
//! Each line is read into the types of its direction and written back, and `Bindings` compares
//! the result with the fixture's line. Ciel's lines go through the same lenient types cielR
//! reads them with, so the write-back holds only the fields those types model: a fixture that
//! misspells or drops one of them fails. `Exchange` then checks the line against what came
//! before it: request ids, answers, and turns.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};

use super::agent::{
    AgentNotification, AgentRequest, ConfigOptionsResponse, InitializeResponse,
    ListSessionsResponse, NewSessionResponse, PromptResponse,
};
use super::client::{
    ClientNotification, ClientRequest, ElicitationResponse, RequestPermissionResponse,
};
use super::common::Empty;
use super::json;
use super::jsonrpc::{
    Envelope, ErrorResponse, Notification, Request, RequestId, Response, Version,
};
use super::tests::Sidecar;
use super::wire_match::{self, Bindings};

type Check<T = ()> = Result<T, Box<dyn Error>>;

/// Ciel's exchanges, and the folder of the other clients'.
const WIRE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/reference/wire");
const PLAIN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/reference/wire/plain");

/// The first id of Ciel's requests in each process. cielR's start at 0.
const CIEL_FIRST_ID: i64 = 1 << 30;

/// Keys of a client's `initialize` that cielR ignores on purpose: the version 2 fields and the
/// capabilities it does not act on. They are removed from the fixture's line before it is
/// compared with what the types write back.
const IGNORED_INITIALIZE_KEYS: [&str; 11] = [
    "/params/protocolVersion",
    "/params/info",
    "/params/capabilities",
    "/params/clientInfo/version",
    "/params/clientInfo/title",
    "/params/clientCapabilities/fs",
    "/params/clientCapabilities/terminal",
    "/params/clientCapabilities/subagents",
    "/params/clientCapabilities/_meta",
    "/params/clientCapabilities/session/configOptions",
    "/params/clientCapabilities/elicitation/url",
];

/// One fixture line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line<'a> {
    from: Side,
    #[serde(borrow)]
    message: &'a RawValue,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Side {
    Client,
    Agent,
}

// A client's error codes and data are its own, unlike cielR's RpcError.
#[derive(Deserialize, Serialize)]
struct ClientErrorResponse {
    jsonrpc: Version,
    id: RequestId,
    error: ClientError,
}

#[derive(Deserialize, Serialize)]
struct ClientError {
    code: i64,
    message: String,
    #[serde(default)]
    data: Value,
}

#[test]
fn wire_fixtures_replay() {
    let fixtures = |dir, first_id| {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "ndjson"))
            .map(|path| (path, first_id))
            .collect();
        paths.sort();
        assert!(!paths.is_empty(), "no fixtures in {dir}");
        paths
    };
    let mut paths = fixtures(WIRE_DIR, Some(CIEL_FIRST_ID));
    paths.extend(fixtures(PLAIN_DIR, None));

    let mut failures = Vec::new();
    for (path, first_id) in &paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let lines = fs::read_to_string(path).unwrap();
        let errors = validate(path, &lines, *first_id);
        failures.extend(errors.into_iter().map(|error| format!("{name}:{error}")));
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

fn validate(path: &Path, lines: &str, first_id: Option<i64>) -> Vec<String> {
    let sidecar = match fs::read_to_string(path.with_extension("model.json")) {
        Ok(json) => serde_json::from_str::<Sidecar>(&json).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Sidecar::default(),
        Err(error) => panic!("{}: {error}", path.display()),
    };
    let mut bindings = Bindings::default();
    let mut exchange = Exchange {
        first_id,
        ..Exchange::default()
    };
    let mut failures = Vec::new();
    for (index, line) in lines.lines().enumerate() {
        let number = index + 1;
        let errors = replay(
            line,
            &mut exchange,
            &mut bindings,
            sidecar.estimates.contains(&number),
        );
        failures.extend(errors.map(|error| format!("{number}: {error}")));
    }
    failures.extend(exchange.finish());
    failures
}

fn modified(case: &str, edit: impl FnOnce(&mut Vec<Value>)) -> Vec<String> {
    let path = Path::new(WIRE_DIR).join(format!("{case}.ndjson"));
    let mut lines: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    edit(&mut lines);
    let lines = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    validate(&path, &lines, Some(CIEL_FIRST_ID))
}

#[test]
fn reviewer_text_and_request_can_be_omitted() {
    let check = |meta: Value| {
        modified("set-config-option", |lines| {
            lines[11]["message"]["params"]["_meta"]["cielr"] = meta;
        })
    };
    for meta in [
        json!({}),
        json!({"request": null}),
        json!({"request":{"from":"other"}}),
        json!({"request":{"from":"other","text":""}}),
        json!({"request":{"from":"user","text":"Hi"}}),
    ] {
        let errors = check(meta);
        assert!(errors.is_empty(), "{errors:?}");
    }
    assert!(!check(json!({"request":{"from":"other","text":42}})).is_empty());
    assert!(!check(json!({"request":{"from":"other","typo":true}})).is_empty());
}

#[test]
fn the_first_thought_and_wake_exit_need_turn_ids() {
    for (case, line) in [("new-and-prompt", 7), ("background-wake", 15)] {
        let errors = modified(case, |lines| {
            lines[line - 1]["message"]["params"]
                .as_object_mut()
                .unwrap()
                .remove("_meta");
        });
        assert!(
            errors.iter().any(|e| e.contains("without a turn id")),
            "{errors:?}"
        );
    }
}

#[test]
fn each_background_task_exits_once_on_its_own_tool_before_close() {
    let wrong_tool = modified("background", |lines| {
        lines[37]["message"]["params"]["update"]["toolCallId"] = json!("<tool:watch>");
    });
    let wrong_task = modified("background-wake", |lines| {
        lines[14]["message"]["params"]["update"]["rawOutput"]["taskId"] = json!("<task:unknown>");
    });
    let duplicate = modified("background", |lines| lines.insert(38, lines[37].clone()));
    for errors in [wrong_tool, wrong_task, duplicate] {
        assert!(
            errors
                .iter()
                .any(|e| e.contains("no matching background start")),
            "{errors:?}"
        );
    }
    let errors = modified("background", |lines| {
        lines.remove(43);
    });
    assert!(
        errors
            .iter()
            .any(|e| e.contains("closed with running tasks")),
        "{errors:?}"
    );
}

#[test]
fn an_estimated_turn_marker_repeats_the_summary_usage() {
    for (case, line) in [("compaction", 29), ("repeated-instructions", 48)] {
        for field in ["used", "size"] {
            let errors = modified(case, |lines| {
                lines[line - 1]["message"]["params"]["update"][field] = json!(0);
            });
            assert!(
                errors.iter().any(|e| e.contains("ended with")),
                "{errors:?}"
            );
        }
    }
}

#[test]
fn a_client_error_answers_only_an_open_request_and_has_no_result() {
    let check = |answer: Value| {
        modified("permission-rejected", |lines| {
            lines[9]["message"] = answer;
            lines[10]["message"]["params"]["update"]["content"][0]["content"]["text"] =
                json!("The permission request failed, so the call did not run.");
        })
    };
    let mut answer =
        json!({"jsonrpc":"2.0", "id":0, "error":{"code":-32603, "message":"The window closed."}});
    let errors = check(answer.clone());
    assert!(errors.is_empty(), "{errors:?}");
    answer["id"] = json!(1);
    assert!(!check(answer.clone()).is_empty());
    answer["id"] = json!(0);
    answer["result"] = json!({});
    assert!(!check(answer).is_empty());
}

/// Checks one fixture line: its types and placeholders, then its place in the exchange. The
/// exchange takes the line in even when its types fail, so a bad line does not fail the
/// lines after it.
fn replay(
    line: &str,
    exchange: &mut Exchange,
    bindings: &mut Bindings,
    estimate: bool,
) -> impl Iterator<Item = String> {
    let checks = match serde_json::from_str::<Line>(line) {
        Ok(line) => {
            let message: Value = serde_json::from_str(line.message.get()).unwrap_or_default();
            let typed = check_types(&line, &message, exchange, bindings).and_then(|()| {
                if estimate {
                    bindings.estimate(&message)?;
                }
                Ok(())
            });
            [typed, exchange.track(line.from, &message)]
        }
        Err(error) => [Err(error.into()), Ok(())],
    };
    checks
        .into_iter()
        .filter_map(Result::err)
        .map(|error| error.to_string())
}

/// Reads a line into the types of its direction and method, writes it back, and matches the
/// result against the line.
fn check_types(
    line: &Line,
    message: &Value,
    exchange: &Exchange,
    bindings: &mut Bindings,
) -> Check {
    let raw = line.message.get();
    let envelope: Envelope = serde_json::from_str(raw)?;
    let mut pattern = message.clone();
    let method = envelope.method.as_deref();
    let written = match (line.from, method, envelope.id.clone()) {
        (Side::Client, Some(method), Some(id)) => {
            if method == "initialize" {
                for pointer in IGNORED_INITIALIZE_KEYS {
                    let (parent, key) = pointer.rsplit_once('/').unwrap_or_default();
                    if let Some(Value::Object(parent)) = pattern.pointer_mut(parent) {
                        parent.remove(key);
                    }
                }
            }
            if method == "session/prompt"
                && let Some(Value::Object(meta)) = pattern.pointer_mut("/params/_meta/cielr")
                && let Value::Object(request) = meta.entry("request").or_insert(Value::Null)
            {
                request.entry("text").or_insert_with(|| Value::from(""));
            }
            let call = ClientRequest::parse(method, params(&envelope, method)?)?
                .ok_or(format!("cielR implements no method {method}"))?;
            written(&Request {
                jsonrpc: Version::V2,
                id,
                call,
            })?
        }
        (Side::Client, Some(method), None) => {
            let call = ClientNotification::parse(method, params(&envelope, method)?)?
                .ok_or(format!("cielR knows no notification {method}"))?;
            written(&Notification {
                jsonrpc: Version::V2,
                call,
            })?
        }
        (Side::Client, None, Some(id)) => match exchange.open_method(Side::Agent, &id) {
            // `Exchange::track` reports an answer to a request that is not open.
            None => return Ok(()),
            _ if envelope.error.is_some() => {
                if let Value::Object(error) = &mut pattern["error"] {
                    error.entry("data").or_insert(Value::Null);
                }
                rewrite::<ClientErrorResponse>(raw)?
            }
            Some("session/request_permission") => {
                rewrite::<Response<RequestPermissionResponse>>(raw)?
            }
            Some("elicitation/create") => rewrite::<Response<ElicitationResponse>>(raw)?,
            Some(other) => return Err(format!("no answer type for {other}").into()),
        },
        (Side::Agent, Some(_), Some(_)) => rewrite::<Request<AgentRequest>>(raw)?,
        (Side::Agent, Some(_), None) => rewrite::<Notification<AgentNotification>>(raw)?,
        (Side::Agent, None, Some(id)) => match exchange.open_method(Side::Client, &id) {
            None => return Ok(()),
            _ if envelope.error.is_some() => rewrite::<ErrorResponse>(raw)?,
            Some("initialize") => rewrite::<Response<InitializeResponse>>(raw)?,
            Some("session/new" | "session/fork") => rewrite::<Response<NewSessionResponse>>(raw)?,
            Some("session/list") => rewrite::<Response<ListSessionsResponse>>(raw)?,
            Some("session/resume" | "session/load" | "session/set_config_option") => {
                rewrite::<Response<ConfigOptionsResponse>>(raw)?
            }
            Some(
                "session/close" | "session/delete" | "session/set_mode" | "_cielr/background_stop",
            ) => rewrite::<Response<Empty>>(raw)?,
            Some("session/prompt") => rewrite::<Response<PromptResponse>>(raw)?,
            Some(other) => return Err(format!("no answer type for {other}").into()),
        },
        (_, None, None) => return Err("neither a method nor an id".into()),
    };
    Ok(bindings.check(&pattern, &written)?)
}

fn params<'a>(envelope: &Envelope<'a>, method: &str) -> Check<&'a RawValue> {
    Ok(envelope.params.ok_or(format!("{method} has no params"))?)
}

/// Reads `json` as `T` and writes it back.
fn rewrite<T: DeserializeOwned + Serialize>(json: &str) -> Check<Value> {
    written(&serde_json::from_str::<T>(json)?)
}

/// `message` as cielR writes it.
fn written(message: &impl Serialize) -> Check<Value> {
    Ok(serde_json::from_slice(&json::to_vec(
        message,
        &json::Long::default(),
    ))?)
}

/// What the lines so far left open: requests, sessions and turns. Reads the lines as JSON, so phase 2's
/// replay can run it on the lines the binary wrote.
#[derive(Default)]
struct Exchange {
    /// The first id of the client's requests in each process, when it counts them.
    first_id: Option<i64>,
    /// Every cielR process of the file, the current one last.
    processes: Vec<Process>,
    /// Each session's open turn.
    open_turns: HashMap<String, String>,
    /// Every turn id started so far, with its session and its place in the order turns
    /// started.
    turns: HashMap<String, (String, usize)>,
    /// Per session, the turn a prompt's answer named before that turn sent its first update.
    /// The session's next turn must be it.
    named_turns: HashMap<String, String>,
}

/// One cielR process: a second `initialize` starts the next, and the earlier one stays alive.
#[derive(Default)]
struct Process {
    /// Ciel's requests.
    client: Requests,
    /// cielR's requests.
    agent: Requests,
    /// The sessions this process activated and has not closed.
    sessions: HashSet<String>,
    /// Each open prompt's turn, as known when it arrived.
    prompts: HashMap<RequestId, PromptTurn>,
    tasks: HashMap<String, HashMap<String, String>>,
    stops: HashMap<RequestId, String>,
    opening_usage: HashSet<String>,
}

impl Process {
    // History replay describes old calls and must not register them as running again.
    fn track_update(
        &mut self,
        session: &str,
        update: &Value,
        kind: &str,
        plain: bool,
    ) -> Check<bool> {
        let pending = |method: &str, task: Option<&str>| {
            self.client.open.iter().any(|(id, (name, target))| {
                name == method
                    && target.as_deref() == Some(session)
                    && task.is_none_or(|task| self.stops.get(id).is_some_and(|stop| stop == task))
            })
        };
        if pending("session/load", None) {
            return Ok(true);
        }
        let raw = &update["rawOutput"];
        match raw["type"].as_str() {
            Some(action @ ("background_started" | "background_exited")) => {
                let task = raw["taskId"].as_str().ok_or("missing background task id")?;
                let tool = update["toolCallId"]
                    .as_str()
                    .ok_or("missing background tool id")?;
                if task == "<any>" || tool == "<any>" {
                    return Err("background updates need named task and tool ids".into());
                }
                let tasks = self.tasks.entry(session.to_owned()).or_default();
                if action == "background_started" {
                    if tasks.contains_key(task) || tasks.values().any(|id| id == tool) {
                        return Err(
                            format!("duplicate background start for {task} or {tool}").into()
                        );
                    }
                    tasks.insert(task.to_owned(), tool.to_owned());
                    return Ok(false);
                }
                if tasks.get(task).is_none_or(|id| id != tool) {
                    return Err(format!("no matching background start for {task} on {tool}").into());
                }
                tasks.remove(task);
                Ok(pending("session/close", None) || pending("_cielr/background_stop", Some(task)))
            }
            _ => Ok(match kind {
                "available_commands_update" => true,
                "config_option_update" | "current_mode_update" => plain,
                "usage_update" => self.opening_usage.remove(session),
                _ => false,
            }),
        }
    }
}

/// Where an open prompt meets its turn.
enum PromptTurn {
    /// It arrived while this turn ran, so it joined it.
    Joined(String),
    /// It arrived while no turn ran, after this many turns had started, so its turn starts
    /// later, if at all.
    After(usize),
}

/// The requests one side of a process sent.
#[derive(Default)]
struct Requests {
    /// The open ones, with their method and session.
    open: HashMap<RequestId, (String, Option<String>)>,
    /// How many were sent.
    count: i64,
}

impl Requests {
    /// Opens request `id`, which must not be open. For a side that counts, it must be the next id:
    /// `first` plus the requests sent before it.
    fn open(
        &mut self,
        first: Option<i64>,
        id: RequestId,
        method: &str,
        session: Option<String>,
    ) -> Check {
        let expected = first.map(|first| RequestId::Number(first + self.count));
        self.count += 1;
        let open = (method.to_owned(), session);
        if self.open.insert(id.clone(), open).is_some() {
            return Err(format!("request {id} is already open").into());
        }
        if let Some(expected) = expected.filter(|expected| id != *expected) {
            return Err(format!("request {id} should be {expected}").into());
        }
        Ok(())
    }

    /// Closes request `id` with its answer, and returns its method and session.
    fn answer(&mut self, id: &RequestId) -> Check<(String, Option<String>)> {
        Ok((self.open.remove(id)).ok_or(format!("an answer to {id}, which is not open"))?)
    }
}

impl Exchange {
    /// The method of the current process's open request `id`, sent by `from`.
    fn open_method(&self, from: Side, id: &RequestId) -> Option<&str> {
        let process = self.processes.last()?;
        let requests = match from {
            Side::Client => &process.client,
            Side::Agent => &process.agent,
        };
        Some(&requests.open.get(id)?.0)
    }

    /// Takes one line in, in file order, and fails if it breaks a rule of the contract.
    fn track(&mut self, from: Side, message: &Value) -> Check {
        check_id_placeholders(message)?;
        let text = |pointer: &str| message.pointer(pointer).and_then(Value::as_str);
        let method = text("/method");
        let session = text("/params/sessionId").map(str::to_owned);
        let id: Option<RequestId> = message
            .get("id")
            .filter(|id| !id.is_null())
            .map(|id| serde_json::from_value(id.clone()))
            .transpose()?;
        if from == Side::Client && method == Some("initialize") {
            self.processes.push(Process::default());
        }
        let process = self
            .processes
            .last_mut()
            .ok_or("a line before initialize")?;
        // A line names a session this process activated. Resume, load, fork and delete name one
        // that may belong to another process.
        let activation = matches!(
            method,
            Some("session/resume" | "session/load" | "session/fork" | "session/delete")
        );
        if let Some(session) = &session
            && !activation
            && !process.sessions.contains(session)
        {
            return Err(format!("session {session} is not active in this process").into());
        }
        match (from, method, id) {
            (Side::Client, Some(method), Some(id)) => {
                if method == "session/prompt" {
                    if let Some(session) = &session {
                        process.opening_usage.remove(session);
                    }
                    let turn = match session.as_ref().and_then(|s| self.open_turns.get(s)) {
                        Some(open) => PromptTurn::Joined(open.clone()),
                        None => PromptTurn::After(self.turns.len()),
                    };
                    process.prompts.insert(id.clone(), turn);
                }
                // The thread's history comes before the answer.
                if method == "session/load" {
                    process.sessions.extend(session.clone());
                }
                if method == "_cielr/background_stop" {
                    let task = text("/params/taskId").ok_or("a stop without a task")?;
                    process.stops.insert(id.clone(), task.to_owned());
                }
                process.client.open(self.first_id, id, method, session)?;
            }
            (Side::Agent, Some(method), Some(id)) => {
                let in_turn = session
                    .as_ref()
                    .is_some_and(|s| self.open_turns.contains_key(s));
                process.agent.open(Some(0), id, method, session)?;
                if !in_turn {
                    return Err(format!("{method} outside a turn").into());
                }
            }
            (Side::Client, None, Some(id)) => {
                process.agent.answer(&id)?;
            }
            (Side::Agent, None, Some(id)) => {
                let (method, session) = process.client.answer(&id)?;
                let failed = message.get("error").is_some();
                if let Some(task) = process.stops.remove(&id)
                    && !failed
                    && session
                        .as_ref()
                        .and_then(|s| process.tasks.get(s))
                        .is_some_and(|tasks| tasks.contains_key(&task))
                {
                    return Err(format!("stop answered before {task} exited").into());
                }
                match method.as_str() {
                    _ if failed => {}
                    "session/new" | "session/fork" => {
                        let new = text("/result/sessionId").ok_or("an answer without sessionId")?;
                        process.sessions.insert(new.to_owned());
                        if self.first_id.is_none() && method == "session/fork" {
                            process.opening_usage.insert(new.to_owned());
                        }
                    }
                    "session/resume" | "session/load" => {
                        process.sessions.extend(session.clone());
                        if self.first_id.is_none() {
                            process.opening_usage.extend(session.clone());
                        }
                    }
                    "session/close" => {
                        let session = session.as_ref().ok_or("close without a session")?;
                        process.sessions.remove(session);
                        process.opening_usage.remove(session);
                        if let Some(tasks) = process.tasks.remove(session)
                            && !tasks.is_empty()
                        {
                            return Err(
                                format!("{session} closed with running tasks {tasks:?}").into()
                            );
                        }
                    }
                    _ => {}
                }
                let kept = message.pointer("/error/data/kept");
                if method != "session/prompt" {
                    if kept.is_some() {
                        return Err(format!("kept in the answer to {method}").into());
                    }
                    return Ok(());
                }
                if failed && !kept.is_some_and(Value::is_boolean) {
                    return Err("a failed prompt without kept".into());
                }
                // A prompt answered early by a steer leaves the turn open for the next one.
                let other_prompt = (process.client.open.values())
                    .any(|(m, s)| m == "session/prompt" && *s == session);
                let session = session.ok_or("a prompt without a session")?;
                if let (false, Some(turn)) = (other_prompt, self.open_turns.get(&session)) {
                    return Err(format!("the last open prompt is answered in turn {turn}").into());
                }
                let named = (message.pointer("/result/_meta/cielr/turnId"))
                    .or_else(|| message.pointer("/error/data/turnId"))
                    .and_then(Value::as_str);
                let start = process.prompts.remove(&id).ok_or("an unknown prompt")?;
                match (start, named) {
                    (PromptTurn::Joined(joined), Some(named)) if joined == named => {}
                    (PromptTurn::Joined(joined), named) => {
                        let named = named.unwrap_or("no turn");
                        return Err(format!("a prompt that joined {joined} names {named}").into());
                    }
                    // A turn that started after the prompt and already ended was its own, so
                    // the answer must name it. One still running is a wake turn.
                    (PromptTurn::After(before), None) => {
                        // A prompt answered early by a steer names its turn. A failed steer may not.
                        if other_prompt && !failed {
                            return Err("a prompt answered early by a steer names no turn".into());
                        }
                        let ended = self.turns.iter().find(|(turn, (s, index))| {
                            *s == session
                                && *index >= before
                                && self.open_turns.get(s) != Some(*turn)
                        });
                        if let Some((turn, _)) = ended {
                            return Err(format!(
                                "the answer names no turn, but its turn {turn} ended"
                            )
                            .into());
                        }
                    }
                    // Its turn is the session's first one that started after it arrived.
                    (PromptTurn::After(before), Some(named)) => match self.turns.get(named) {
                        Some(_) => {
                            let own = (self.turns.iter())
                                .filter(|(_, (s, index))| *s == session && *index >= before)
                                .min_by_key(|(_, (_, index))| *index);
                            if own.is_none_or(|(turn, _)| turn != named) {
                                return Err(
                                    format!("the answer names {named}, not its turn").into()
                                );
                            }
                        }
                        // Answered early by a steer before the turn's first update.
                        None if other_prompt => {
                            self.named_turns.insert(session, named.to_owned());
                        }
                        None => {
                            return Err(
                                format!("the answer names {named}, which never started").into()
                            );
                        }
                    },
                }
            }
            (Side::Agent, Some("session/update"), None) => {
                let session = session.ok_or("an update without a session")?;
                self.update(session, message)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// A `session/update`: inside a turn it carries the turn's id, outside one none, and the
    /// turn's last update is a `usage_update` with `turnEnd`.
    fn update(&mut self, session: String, message: &Value) -> Check {
        let meta = message.pointer("/params/_meta/cielr");
        let turn = meta.and_then(|meta| meta.get("turnId")?.as_str());
        let end = meta.and_then(|meta| meta.get("turnEnd")) == Some(&Value::Bool(true));
        if !end && meta.is_some_and(|meta| meta.get("error").is_some()) {
            return Err("an error on an update that does not end its turn".into());
        }
        let update = &message["params"]["update"];
        let kind = update["sessionUpdate"]
            .as_str()
            .ok_or("missing sessionUpdate")?;
        let process = self
            .processes
            .last_mut()
            .ok_or("update before initialize")?;
        let outside = process.track_update(&session, update, kind, self.first_id.is_none())?;
        let Some(turn) = turn else {
            return match self.open_turns.get(&session) {
                Some(open) => Err(format!("an update without a turn id inside turn {open}").into()),
                None if outside => Ok(()),
                None => Err(format!("{kind} without a turn id").into()),
            };
        };
        match self.open_turns.get(&session) {
            Some(open) if open != turn => {
                return Err(format!("turn {turn} inside turn {open}").into());
            }
            Some(_) => {}
            None => {
                let start = (session.clone(), self.turns.len());
                if let Some((other, _)) = self.turns.insert(turn.to_owned(), start) {
                    return Err(format!("turn {turn} started again, it was {other}'s").into());
                }
                self.open_turns.insert(session.clone(), turn.to_owned());
                if let Some(named) = self.named_turns.remove(&session)
                    && named != turn
                {
                    return Err(format!("turn {turn} starts, but a prompt named {named}").into());
                }
            }
        }
        if end {
            if kind != "usage_update" {
                return Err(format!("turnEnd on {kind}").into());
            }
            self.open_turns.remove(&session);
        }
        Ok(())
    }

    /// What is still open at the end of the file: every request must have its answer, every
    /// turn its end, and every turn a prompt named must have started.
    fn finish(self) -> impl Iterator<Item = String> {
        let requests = self
            .processes
            .into_iter()
            .enumerate()
            .flat_map(|(index, process)| {
                let open = process.client.open.into_iter().chain(process.agent.open);
                open.map(move |(id, (method, _))| {
                    format!("process {}: {method} {id} is never answered", index + 1)
                })
            });
        let turns = self
            .open_turns
            .into_iter()
            .map(|(session, turn)| format!("turn {turn} of {session} never ends"));
        let named = (self.named_turns.into_iter())
            .map(|(session, turn)| format!("turn {turn} of {session} is named but never starts"));
        requests.chain(turns).chain(named)
    }
}

/// Id fields whose values vary per run, and the placeholder kind each must use.
const ID_KINDS: [(&str, &str); 5] = [
    ("sessionId", "session"),
    ("toolCallId", "tool"),
    ("turnId", "turn"),
    ("taskId", "task"),
    ("compactionId", "compaction"),
];

/// Checks that every id field anywhere in a fixture line is a placeholder: `<any>`, or a named
/// one of the field's kind. A literal id would make the replay compare run-specific values.
fn check_id_placeholders(value: &Value) -> Check {
    match value {
        Value::Object(map) => map.iter().try_for_each(|(key, value)| {
            if let (Some((_, kind)), Value::String(text)) =
                (ID_KINDS.iter().find(|(field, _)| field == key), value)
                && text != "<any>"
                && wire_match::named(text).map(|(k, _)| k) != Some(*kind)
            {
                return Err(format!("{key} {text:?} is not a <{kind}:label> placeholder").into());
            }
            check_id_placeholders(value)
        }),
        Value::Array(items) => items.iter().try_for_each(check_id_placeholders),
        _ => Ok(()),
    }
}
