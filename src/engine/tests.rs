//! The native engine's tests of `PLAN.md` phase 1, against `model::testkit`'s fake Responses
//! server and a scratch cielR home. Each runs under its own time limit.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use super::native::{Config, Native, NativeThread};
use super::{
    Engine, Event, Failure, Listen, NewThread, Part, Permission, Prompt, Settings, Sink, Steer,
    Stop, Thread, ToolSet,
};
use crate::acp::ErrorClass;
use crate::approvals::{self, Mode, ReviewModel, Verdict};
use crate::http;
use crate::limits::{STEERING_QUEUE_MAX_BYTES, STEERING_QUEUE_MAX_MESSAGES, STOPPED_TURN_WAIT};
use crate::model::responses::{Timing, http_client};
use crate::model::testkit::{FakeServer, Part as Chunk, Reply, join2, run, sse_body};
use crate::model::{Api, Credentials, ModelError, ReadStored, Stored};
use crate::prompt::instructions::Homes;
use crate::session::history::History;
use crate::session::record::{INTERRUPTED, Record, ToolCall};
use crate::tools::Content;
use crate::tools::test_support::{dead, in_shell, link_folder, os_pid};
use crate::tools::user::{self, Question};

use self::compaction::log_path;

mod background;
mod compaction;
mod ending;
mod mcp;
mod recovery;
mod requests;

const LIMIT: Duration = Duration::from_secs(20);

const CREATED: &str =
    r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#;
const COMPLETED: &str = r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":2},"total_tokens":105}}}"#;

/// A cielR home and a working folder of their own, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cielr-engine-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).unwrap();
        Scratch(dir)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn cwd(&self) -> PathBuf {
        self.0.join("work")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.cwd().join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Sign-ins by registration: its token, or none once it is signed out.
type Accounts = Rc<RefCell<HashMap<String, String>>>;

/// A registration whose `stored` takes longer than any test.
const SLOW_SIGN_IN: &str = "slow";
/// A registration that needs a refresh, which ends once `Accounts` has its token.
const DUE_SIGN_IN: &str = "due";

/// A token in `Accounts` that stands for a sign-in file nobody can read.
const UNREADABLE_SIGN_IN: &str = "unreadable";

/// The credentials of one registration, read from `Accounts` at each request.
struct Account {
    accounts: Accounts,
    registration: String,
}

impl Credentials for Account {
    async fn token(&self) -> Result<String, ModelError> {
        let token = || self.accounts.borrow().get(&self.registration).cloned();
        while self.registration == DUE_SIGN_IN && token().is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let token = token();
        if token.as_deref() == Some(UNREADABLE_SIGN_IN) {
            let message = "cielR could not use its sign-in file.";
            return Err(ModelError::new(ErrorClass::Internal, false, message));
        }
        token.ok_or_else(|| {
            let message = format!(
                "{} is signed out. Run cielr login chatgpt.",
                self.registration
            );
            ModelError::new(ErrorClass::Auth, false, message)
        })
    }

    fn stored(&self) -> ReadStored {
        let token = self.accounts.borrow().get(&self.registration).cloned();
        let is_slow = self.registration == SLOW_SIGN_IN;
        if self.registration == DUE_SIGN_IN {
            return Box::new(|| Some(Stored::needs_refresh()));
        }
        Box::new(move || {
            if is_slow {
                std::thread::sleep(LIMIT);
            }
            token.map(Stored::new)
        })
    }

    async fn refresh(&self, _failed: &str) -> Result<String, ModelError> {
        self.token().await
    }

    fn remedy(&self) -> &str {
        "run `cielr login chatgpt`"
    }
}

fn fast() -> Timing {
    Timing {
        connect: Duration::from_secs(2),
        first_event: Duration::from_secs(2),
        between_events: Duration::from_secs(2),
        backoff: Duration::from_millis(20),
        max_retries: 1,
        ..Timing::default()
    }
}

/// An engine on `scratch` whose registrations are `accounts`. A thread with no registration
/// uses `default`.
fn engine_with(scratch: &Scratch, url: String, accounts: Accounts) -> Native<Account> {
    engine_as(scratch, url, accounts, Api::ChatGpt)
}

fn engine_as(scratch: &Scratch, url: String, accounts: Accounts, api: Api) -> Native<Account> {
    engine_timed(scratch, url, accounts, api, fast())
}

fn engine_timed(
    scratch: &Scratch,
    url: String,
    accounts: Accounts,
    api: Api,
    timing: Timing,
) -> Native<Account> {
    engine_over(http_client().unwrap(), scratch, url, accounts, api, timing)
}

fn engine_over(
    http: http::Client,
    scratch: &Scratch,
    url: String,
    accounts: Accounts,
    api: Api,
    timing: Timing,
) -> Native<Account> {
    let config = Config {
        home: scratch.home(),
        resumable: true,
        homes: Homes {
            cielr: scratch.home(),
            user: None,
        },
        api,
        url,
        timing,
    };
    Native::new(config, http, move |registration| Account {
        accounts: accounts.clone(),
        registration: registration.unwrap_or("default").to_owned(),
    })
}

fn engine(scratch: &Scratch, server: &FakeServer) -> Native<Account> {
    engine_on(scratch, server.url(), Api::ChatGpt)
}

/// An engine of `api`'s route, signed in.
fn engine_on(scratch: &Scratch, url: String, api: Api) -> Native<Account> {
    let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
    engine_as(scratch, url, Rc::new(RefCell::new(accounts)), api)
}

fn settings(effort: Option<&str>) -> Settings {
    Settings {
        model: "gpt-6.2".to_owned(),
        effort: effort.map(str::to_owned),
        tools: ToolSet::All,
        mode: Mode::Ask,
    }
}

async fn new_thread(
    engine: &Native<Account>,
    scratch: &Scratch,
    registration: Option<&str>,
) -> NativeThread<Account> {
    new_thread_with(engine, scratch, registration, settings(Some("medium"))).await
}

async fn new_thread_with(
    engine: &Native<Account>,
    scratch: &Scratch,
    registration: Option<&str>,
    settings: Settings,
) -> NativeThread<Account> {
    let thread = NewThread {
        id: super::new_id(),
        cwd: scratch.cwd().to_string_lossy().into_owned(),
        registration: registration.map(str::to_owned),
        settings,
    };
    engine.create(thread).await.unwrap()
}

fn prompt(id: u64, text: &str) -> Prompt {
    Prompt {
        id,
        parts: vec![Part::Text(text.to_owned())],
        held: Vec::new(),
        dropped: Vec::new(),
        asked: None,
    }
}

/// An event, owned, as a test compares it.
#[derive(Debug, PartialEq)]
enum Seen {
    Started,
    Text(String),
    Kept(u64),
    Call(String),
    Running(String),
    Done(String),
    Usage { turn_end: bool },
}

fn record(seen: &RefCell<Vec<Seen>>, event: &Event<'_>) {
    let seen_event = match event {
        Event::TurnStarted { .. } => Seen::Started,
        Event::Text(text) => Seen::Text((*text).to_owned()),
        Event::UserMessage { .. }
        | Event::UserImage(_)
        | Event::ToolResult { .. }
        | Event::ToolOutput { .. }
        | Event::Thinking(_)
        | Event::TextLost { .. }
        | Event::Todos(_)
        | Event::PlanProposed { .. }
        | Event::Window { .. }
        | Event::BackgroundStarted { .. }
        | Event::BackgroundExited(_)
        | Event::Notice { .. }
        | Event::Compaction { .. } => return,
        Event::Kept { prompt } => Seen::Kept(*prompt),
        Event::ToolCall(call) => Seen::Call(call.call_id.to_owned()),
        Event::ToolRunning { call_id } => Seen::Running((*call_id).to_owned()),
        Event::ToolDone { call_id, .. } => Seen::Done((*call_id).to_owned()),
        Event::Usage { turn_end, .. } => Seen::Usage {
            turn_end: *turn_end,
        },
    };
    seen.borrow_mut().push(seen_event);
}

/// Runs one turn for `text` and returns its result and events.
async fn turn(thread: &NativeThread<Account>, text: &str) -> (Result<Stop, Failure>, Vec<Seen>) {
    let seen = RefCell::new(Vec::new());
    let ended = thread
        .turn(prompt(1, text), &Listen::new(|event| record(&seen, &event)))
        .await;
    (ended.result, seen.into_inner())
}

/// An engine that asks once, so that a deadline is not 4 of them.
fn engine_without_retries(scratch: &Scratch, server: &FakeServer) -> Native<Account> {
    let timing = Timing {
        max_retries: 0,
        ..fast()
    };
    let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
    let accounts = Rc::new(RefCell::new(accounts));
    engine_timed(scratch, server.url(), accounts, Api::ChatGpt, timing)
}

/// Runs `test` like `testkit::run`, on a runtime with 1 blocking thread, which `hold_files`
/// can hold.
fn run_on_one_blocking_thread<F: Future>(test: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(LIMIT, test)
                .await
                .expect("the test ran past its time limit")
        })
}

/// Holds the one blocking thread of `run_on_one_blocking_thread`, so no tool's file work can
/// end, until the returned sender is dropped or `wait` passed.
fn hold_files(wait: Duration) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || {
        let _ = released.recv_timeout(wait);
    });
    release
}

/// Runs a turn whose 2 file tool calls start with the file work held: from the first call's
/// `ToolCall` until the second call runs, or `wait` passed. A call cannot end while the work is
/// held, so the order of the events shows whether the second call started before the first
/// ended. Returns the tool events.
async fn turn_holding_files(
    thread: &NativeThread<Account>,
    text: &str,
    wait: Duration,
) -> (Result<Stop, Failure>, Vec<Seen>) {
    let seen = RefCell::new(Vec::new());
    let held = RefCell::new(None);
    let ended = thread
        .turn(
            prompt(1, text),
            &Listen::new(|event| {
                match &event {
                    Event::ToolCall(call) if call.call_id == "call_1" => {
                        *held.borrow_mut() = Some(hold_files(wait));
                    }
                    Event::ToolRunning { call_id: "call_2" } => drop(held.borrow_mut().take()),
                    _ => {}
                }
                record(&seen, &event);
            }),
        )
        .await;
    let tools = seen
        .into_inner()
        .into_iter()
        .filter(|seen| matches!(seen, Seen::Running(_) | Seen::Done(_)))
        .collect();
    (ended.result, tools)
}

fn done(item: &str) -> String {
    format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{item}}}"#)
}

fn message(text: &str) -> String {
    json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
    .to_string()
}

fn call_in(namespace: &str, call_id: &str, name: &str, arguments: Value) -> String {
    json!({"type": "function_call", "id": format!("fc_{call_id}"), "call_id": call_id,
        "namespace": namespace, "name": name, "arguments": arguments.to_string(),
        "status": "completed"})
    .to_string()
}

fn call(call_id: &str, name: &str, arguments: Value) -> String {
    call_in("cielr", call_id, name, arguments)
}

/// A response whose output is `items`.
fn answer(items: &[String]) -> Reply {
    let mut events = vec![CREATED.to_owned()];
    events.extend(items.iter().map(|item| done(item)));
    events.push(COMPLETED.to_owned());
    Reply::sse(&events.iter().map(String::as_str).collect::<Vec<_>>())
}

fn delta(text: &str) -> String {
    json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
        "delta": text})
    .to_string()
}

/// A text answer, streamed in 2 deltas.
fn text_answer(first: &str, second: &str) -> Reply {
    let item = done(&message(&format!("{first}{second}")));
    Reply::sse(&[CREATED, &delta(first), &delta(second), &item, COMPLETED])
}

fn body(server: &FakeServer, index: usize) -> Vec<u8> {
    server.seen()[index].body.clone()
}

fn input(server: &FakeServer, index: usize) -> Vec<Value> {
    let body: Value = serde_json::from_slice(&body(server, index)).unwrap();
    body["input"].as_array().unwrap().clone()
}

/// The result item of `call_id` in a request's input.
fn output_of(input: &[Value], call_id: &str) -> Value {
    input
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .unwrap_or_else(|| panic!("no result for {call_id}"))
        .clone()
}

/// The open front of a request body: every byte before its closing `]}`.
fn open(body: &[u8]) -> &[u8] {
    body.strip_suffix(b"]}")
        .expect("the body ends its input list")
}

/// The kind of each record of a thread's history, read from its log.
fn kinds(scratch: &Scratch, thread: &str) -> Vec<&'static str> {
    let history = <History>::load(&scratch.home(), thread, |call: &ToolCall| {
        panic!("call {} has no result", call.call_id)
    })
    .unwrap();
    history
        .entries()
        .iter()
        .map(|entry| match &entry.record {
            Record::Prefix(_) => "prefix",
            Record::User(_) => "user",
            Record::Assistant(_) => "assistant",
            Record::Thinking(_) => "thinking",
            Record::ToolCall(_) => "tool_call",
            Record::ToolResult(_) => "tool_result",
            Record::Config(_) => "config",
            Record::TurnEnd(_) => "turn_end",
            Record::Asked(_) => "asked",
            Record::Review(_) => "review",
            Record::Compaction(_) => "compaction",
            _ => "other",
        })
        .collect()
}

#[test]
fn a_text_answer() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("Hel", "lo")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (result, seen) = turn(&thread, "hi").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert_eq!(
            seen,
            [
                Seen::Started,
                Seen::Text("Hello".into()),
                Seen::Kept(1),
                Seen::Usage { turn_end: true },
            ]
        );

        let input = input(&server, 0);
        assert_eq!(
            input[0]["role"], "developer",
            "the system prompt comes first"
        );
        assert_eq!(
            input[1],
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]})
        );
        assert_eq!(input[2]["role"], "developer");
        let environment = input[2]["content"][0]["text"].as_str().unwrap();
        assert!(environment.starts_with("<environment>\ncwd: "));
        assert_eq!(input.len(), 3);

        assert_eq!(
            kinds(&scratch, thread.id()),
            ["prefix", "user", "user", "assistant", "turn_end"]
        );
    });
}

#[test]
fn a_loop_of_3_requests_with_2_tool_rounds() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a.txt"), "alpha\n").unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "read", json!({"path": "a.txt"}))]),
            answer(&[
                call("call_2", "ls", json!({})),
                // The same name in another namespace is not cielR's tool.
                call_in("other", "call_3", "read", json!({"path": "a.txt"})),
            ]),
            text_answer("do", "ne"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (result, _) = turn(&thread, "look").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert_eq!(server.seen().len(), 3);

        let second = input(&server, 1);
        assert_eq!(second[second.len() - 2]["call_id"], "call_1");
        let read = output_of(&second, "call_1");
        assert_eq!(read["namespace"], "cielr");
        assert_eq!(read["name"], "read");
        assert!(read["output"].as_str().unwrap().contains("alpha"));

        let third = input(&server, 2);
        let ls = output_of(&third, "call_2");
        assert!(ls["output"].as_str().unwrap().contains("a.txt"));
        let other = output_of(&third, "call_3");
        assert_eq!(other["namespace"], "other");
        assert_eq!(other["output"], "Tool other.read does not exist.");
    });
}

#[test]
fn a_reasoning_item_is_replayed() {
    // Odd spacing, key order and escapes, which a parse and re-serialize would change.
    let reasoning = r#"{"id":"rs_1", "type":"reasoning","summary":[{"type":"summary_text","text":"Plan é"}],"encrypted_content":"gAAAA\/x=="}"#;
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[reasoning.to_owned(), call("call_1", "ls", json!({}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (result, _) = turn(&thread, "look").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        let second = String::from_utf8(body(&server, 1)).unwrap();
        assert!(second.contains(&format!(",{reasoning},")));
    });
}

#[test]
fn two_read_only_calls_overlap() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a.txt"), "a").unwrap();
    fs::write(scratch.file("b.txt"), "b").unwrap();
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![
            answer(&[
                call("call_1", "read", json!({"path": "a.txt"})),
                call("call_2", "read", json!({"path": "b.txt"})),
            ]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        // An engine that ran the reads one by one would wait out the hold and then fail.
        let (result, tools) =
            turn_holding_files(&thread, "read both", Duration::from_secs(2)).await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert!(
            matches!(tools[..2], [Seen::Running(_), Seen::Running(_)]),
            "both started before either ended: {tools:?}"
        );
    });
}

#[test]
fn a_write_then_a_read_of_the_same_file_run_in_order() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a.txt"), "old").unwrap();
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![
            answer(&[
                call(
                    "call_1",
                    "write",
                    json!({"path": "a.txt", "content": "new"}),
                ),
                call("call_2", "read", json!({"path": "a.txt"})),
            ]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        // The write cannot end before the hold ends, so a read started at once would show.
        let (result, tools) =
            turn_holding_files(&thread, "rewrite", Duration::from_millis(100)).await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert_eq!(
            tools,
            [
                Seen::Running("call_1".into()),
                Seen::Done("call_1".into()),
                Seen::Running("call_2".into()),
                Seen::Done("call_2".into()),
            ]
        );
        let read = output_of(&input(&server, 1), "call_2");
        assert_eq!(read["output"], "new");
    });
}

#[test]
fn a_read_of_the_log_that_hangs_ends_with_its_deadline_or_a_stop() {
    hangs(text_answer("One.", ""), Ok(Stop::EndTurn));
    // The log has no size of a thread whose first turn failed, so the next one estimates it.
    hangs(
        Reply::status(400, &[], r#"{"error":{"message":"No."}}"#),
        Err(ErrorClass::Internal),
    );
}

fn hangs(first: Reply, ended: Result<Stop, ErrorClass>) {
    let scratch = Scratch::new();
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![first, text_answer("Two.", "")]).await;
        let engine = engine_without_retries(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let result = turn(&thread, "first").await.0;
        assert_eq!(result.map_err(|failure| failure.class), ended);

        for stops in [false, true] {
            let mut hanging = pin!(turn(&thread, "second"));
            // The disk hangs once the turn has the session lock, which this first poll asks for. It
            // gets the lock only after the poll, or the turn could read the log before the disk hangs.
            let locked = hold_files(LIMIT);
            tokio::select! {
                biased;
                _ = &mut hanging => panic!("the turn waits for the lock"),
                () = async {} => {}
            }
            let held = hold_files(LIMIT);
            drop(locked);
            if stops {
                assert!(
                    timeout(Duration::from_millis(50), &mut hanging)
                        .await
                        .is_err()
                );
                thread.interrupt();
                drop(held);
                assert_eq!(hanging.await.0, Ok(Stop::Cancelled));
            } else {
                let failure = hanging.await.0.unwrap_err();
                assert_eq!(failure.message, "The provider did not answer in time.");
                assert!(failure.retryable);
                drop(held);
            }
        }
        assert_eq!(server.seen().len(), 1);
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));
    });
}

/// A `write` that began, and the first part of its arguments.
const CALL_ADDED: &str = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"cielr","name":"write","arguments":""}}"#;
const CALL_ARGUMENTS: &str = r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":\"x.txt\""}"#;

fn text_delta(text: &str) -> String {
    json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
        "delta": text})
    .to_string()
}

/// An answer whose connection breaks after `events`.
fn cut_after(events: &[&str]) -> Reply {
    let events = [&[CREATED], events].concat();
    Reply::Sse(vec![Chunk::Bytes(sse_body(&events)), Chunk::Cut])
}

#[test]
fn a_compaction_whose_read_of_the_log_hangs_ends_with_its_deadline_or_a_stop() {
    let scratch = Scratch::new();
    run_on_one_blocking_thread(async {
        let answers = ["One.", "SUMMARY"].map(|text| text_answer(text, "")).into();
        let server = FakeServer::start(answers).await;
        let engine = engine_without_retries(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));

        let sink = Listen::new(|_| {});
        for stops in [false, true] {
            let mut hanging = pin!(thread.compact(None, &sink));
            // As for a turn, in `a_read_of_the_log_that_hangs_ends_with_its_deadline_or_a_stop`.
            let locked = hold_files(LIMIT);
            tokio::select! {
                biased;
                _ = &mut hanging => panic!("the compaction waits for the lock"),
                () = async {} => {}
            }
            let held = hold_files(LIMIT);
            drop(locked);
            if stops {
                let before = Duration::from_millis(50);
                assert!(timeout(before, &mut hanging).await.is_err());
                thread.interrupt();
                assert_eq!(hanging.await.result, Ok(Stop::Cancelled));
            } else {
                let failure = hanging.await.result.unwrap_err();
                assert_eq!(failure.message, "The provider did not answer in time.");
            }
            drop(held);
        }
        assert_eq!(server.seen().len(), 1);
        assert_eq!(thread.compact(None, &sink).await.result, Ok(Stop::EndTurn));
    });
}

#[test]
fn a_stop_ends_a_first_prompt_that_waits_for_a_disk() {
    let scratch = Scratch::new();
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![text_answer("Hi.", "")]).await;
        let engine = engine(&scratch, &server);
        // At the read under the session lock, and at the instruction files after it.
        for has_lock in [false, true] {
            let thread = new_thread(&engine, &scratch, None).await;
            // The first poll asks for the lock. When that comes only after the poll, the turn cannot
            // get past the instruction files before the disk hangs again.
            let first = hold_files(LIMIT);
            let mut hanging = pin!(turn(&thread, "first"));
            tokio::select! {
                biased;
                _ = &mut hanging => panic!("the turn waits for the lock"),
                () = async {} => {}
            }
            let next = hold_files(LIMIT);
            let first = (!has_lock).then_some(first);
            let before = Duration::from_millis(50);
            assert!(timeout(before, &mut hanging).await.is_err());
            thread.interrupt();
            let stopped = timeout(Duration::from_secs(3), hanging).await;
            assert_eq!(stopped.unwrap().0, Ok(Stop::Cancelled), "{has_lock}");
            drop((first, next));
            if has_lock {
                assert_eq!(turn(&thread, "again").await.0, Ok(Stop::EndTurn));
            }
        }
    });
}

#[test]
fn a_stop_ends_a_prompt_that_waits_for_the_lock_of_another_process() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("Hi.", "")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let other = <History>::load(&scratch.home(), thread.id(), |_| unreachable!());
        let lock = other.unwrap().lock().unwrap();
        for text in ["first", "second"] {
            let stop = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                thread.interrupt();
                Instant::now()
            };
            let ended = async { (turn(&thread, text).await.0, Instant::now()) };
            let ((ended, at), stopped) = tokio::join!(ended, stop);
            assert_eq!(ended, Ok(Stop::Cancelled), "{text}");
            let took = at - stopped;
            assert!(
                took < STOPPED_TURN_WAIT * 9 / 5,
                "it waited twice: {took:?}"
            );
        }
        drop(lock);
        assert_eq!(turn(&thread, "third").await.0, Ok(Stop::EndTurn));
    });
}

/// A proxy may lock an account after a few wrong passwords.
#[test]
fn a_turn_asks_a_proxy_that_wants_a_sign_in_once() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = http::Client::through(&format!("http://{}", listener.local_addr().unwrap()));
        let asked = Cell::new(0);
        let proxy = async {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                asked.set(asked.get() + 1);
                let _ = stream.read(&mut [0; 4096]).await;
                let _ = stream.write_all(b"HTTP/1.1 407 No\r\n\r\n").await;
            }
        };
        let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
        let accounts = Rc::new(RefCell::new(accounts));
        let url = "https://model.test/".to_owned();
        let engine = engine_over(http, &scratch, url, accounts, Api::ChatGpt, fast());
        let thread = new_thread(&engine, &scratch, None).await;
        let turns = async {
            for turns in 1..3 {
                let failure = turn(&thread, "hello").await.0.unwrap_err();
                assert!(!failure.retryable);
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(asked.get(), turns);
            }
        };
        tokio::select! {
            () = turns => {}
            () = proxy => {}
        }
    });
}

#[test]
fn a_stream_cut_mid_tool_call_runs_no_tool() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let cut = cut_after(&[&text_delta("So"), CALL_ADDED, CALL_ARGUMENTS]);
        let server = FakeServer::start(vec![cut]).await;
        let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
        let accounts = Rc::new(RefCell::new(accounts));
        let timing = Timing {
            max_retries: 0,
            ..fast()
        };
        let engine = engine_timed(&scratch, server.url(), accounts, Api::ChatGpt, timing);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let steered = RefCell::new(None);
        let ended = thread
            .turn(
                prompt(1, "write it"),
                &Listen::new(|event| {
                    if let Event::Kept { .. } = event {
                        *steered.borrow_mut() = Some(thread.steer(prompt(2, "late")));
                    }
                    record(&seen, &event);
                }),
            )
            .await;
        let (result, seen) = (ended.result, seen.into_inner());
        let failure = result.expect_err("a cut stream fails the turn");
        assert_eq!(failure.class, ErrorClass::Internal);
        assert!(
            matches!(steered.into_inner(), Some(Err(Steer::NoTurn(_)))),
            "the turn failed, so a steer while it writes the prompt starts a new turn"
        );
        assert!(!scratch.file("x.txt").exists());
        assert!(!seen.iter().any(|seen| matches!(seen, Seen::Call(_))));
        // The client saw a part of the answer, so the model got the prompt.
        assert!(seen.contains(&Seen::Kept(1)));
        assert_eq!(server.seen().len(), 1);
        assert_eq!(
            kinds(&scratch, thread.id()),
            ["prefix", "user", "user", "turn_end"]
        );
    });
}

#[test]
fn an_answer_that_breaks_off_is_asked_for_again_and_only_the_new_one_counts() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let write = call("call_1", "write", json!({"path": "x.txt", "content": "x"}));
        let server = FakeServer::start(vec![
            // A whole call of a broken answer does not run either.
            cut_after(&[&text_delta("Broken"), &done(&write)]),
            answer(&[write]),
            cut_after(&[&text_delta("Lost")]),
            text_answer("ok", ""),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (seen, lost) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let listen = Listen::new(|event| {
            if let Event::TextLost { bytes } = event {
                lost.borrow_mut().push(bytes);
            }
            record(&seen, &event);
        });
        let ended = thread.turn(prompt(1, "write it"), &listen).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let text = |text: &str| Seen::Text(text.to_owned());
        let called = || "call_1".to_owned();
        assert_eq!(
            *seen.borrow(),
            [
                Seen::Started,
                text("Broken"),
                Seen::Kept(1),
                Seen::Call(called()),
                Seen::Usage { turn_end: false },
                Seen::Running(called()),
                Seen::Done(called()),
                text("Lost"),
                text("ok"),
                Seen::Usage { turn_end: true },
            ]
        );
        assert_eq!(*lost.borrow(), ["Broken".len(), "Lost".len()]);
        assert_eq!(body(&server, 0), body(&server, 1));
        assert_eq!(body(&server, 2), body(&server, 3));
        assert_eq!(server.seen().len(), 4);
    });
}

#[test]
fn a_broken_answer_is_asked_for_3_times_more_on_the_plan_and_once_on_a_key() {
    let silently = || cut_after(&[CALL_ADDED]);
    let shown = || cut_after(&[&text_delta("So")]);
    let hung = || {
        let begun = sse_body(&[CREATED, &text_delta("So")]);
        Reply::Sse(vec![Chunk::Bytes(begun), Chunk::Hang])
    };
    let read = || answer(&[call("call_1", "read", json!({"path": "x.txt"}))]);
    let end = || text_answer("o", "k");
    let (plan, key) = (Api::ChatGpt, Api::OpenAi);
    for (api, replies, requests, ends) in [
        (plan, vec![shown(), shown(), shown(), end()], 4, true),
        (
            plan,
            vec![shown(), silently(), shown(), shown(), end()],
            4,
            false,
        ),
        (plan, vec![hung(), end()], 2, true),
        (plan, vec![hung(), hung(), end()], 2, false),
        (key, vec![shown(), shown(), end()], 2, false),
        // The client and the turn share the count.
        (key, vec![silently(), shown(), end()], 2, false),
        // A finished answer starts it anew.
        (key, vec![shown(), read(), shown(), end()], 4, true),
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(replies).await;
            let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
            let accounts = Rc::new(RefCell::new(accounts));
            let timing = Timing {
                between_events: Duration::from_millis(1500),
                long: Duration::from_secs(1),
                max_retries: 3,
                ..fast()
            };
            let engine = engine_timed(&scratch, server.url(), accounts, api, timing);
            let thread = new_thread(&engine, &scratch, None).await;
            let (result, seen) = turn(&thread, "go").await;
            assert_eq!(result.is_ok(), ends, "{result:?}");
            assert_eq!(server.seen().len(), requests, "{api:?}, ends: {ends}");
            // The client saw a part of an answer to it in each case.
            assert!(seen.contains(&Seen::Kept(1)), "{seen:?}");
        });
    }
}

/// An answer of `api`'s route that shows a text and breaks off a little later.
fn broken_answer(api: Api) -> Reply {
    let mut shown = match api {
        Api::Anthropic => {
            let block = json!({"type": "text", "text": "So"});
            let Reply::Sse(mut parts) = Reply::blocks(&[block], "end_turn") else {
                unreachable!()
            };
            let Chunk::Bytes(events) = parts.remove(0) else {
                unreachable!()
            };
            events
        }
        _ => sse_body(&[CREATED, &text_delta("So"), "content_block_stop"]),
    };
    let end = String::from_utf8_lossy(&shown).find("content_block_stop");
    shown.truncate(end.unwrap());
    let wait = Chunk::Delay(Duration::from_millis(300));
    Reply::Sse(vec![Chunk::Bytes(shown), wait, Chunk::Cut])
}

#[test]
fn a_message_that_comes_after_a_broken_answer_joins_the_next_try() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let replies = vec![cut_after(&[&text_delta("So")]), text_answer("o", "k")];
        let server = FakeServer::start(replies).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let requests_when_kept = Cell::new(0);
        let listen = Listen::new(|event| {
            match event {
                Event::TextLost { .. } => {
                    assert!(thread.steer(prompt(2, "in French")).is_ok());
                }
                Event::Kept { prompt: 1 } => requests_when_kept.set(server.seen().len()),
                _ => {}
            }
            record(&seen, &event);
        });
        let ended = thread.turn(prompt(1, "greet me"), &listen).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        for id in [1, 2] {
            assert!(seen.borrow().contains(&Seen::Kept(id)), "{id}");
        }
        let sent = String::from_utf8(body(&server, 1)).unwrap();
        assert!(
            sent.contains("greet me") && sent.contains("in French"),
            "{sent}"
        );
        assert_eq!(server.seen().len(), 2);
        assert_eq!(requests_when_kept.get(), 1, "in the log before the wait");
    });
}

#[test]
fn an_interrupt_ends_the_wait_after_a_broken_answer_and_the_prompt_is_kept() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![cut_after(&[&text_delta("So")])]).await;
        let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
        let timing = Timing {
            backoff: LIMIT,
            ..fast()
        };
        let accounts = Rc::new(RefCell::new(accounts));
        let engine = engine_timed(&scratch, server.url(), accounts, Api::ChatGpt, timing);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let listen = Listen::new(|event| {
            // It comes right before the wait.
            if let Event::TextLost { .. } = event {
                thread.interrupt();
            }
            record(&seen, &event);
        });
        let ended = thread.turn(prompt(1, "go"), &listen).await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        assert!(seen.borrow().contains(&Seen::Kept(1)));
        assert_eq!(server.seen().len(), 1);
    });
}

#[test]
fn an_answer_that_breaks_off_unseen_is_asked_for_again_and_its_prompt_is_kept() {
    let scratch = Scratch::new();
    let cut = || cut_after(&[CALL_ADDED, CALL_ARGUMENTS]);
    run(LIMIT, async {
        let write = call("call_1", "write", json!({"path": "x.txt", "content": "x"}));
        let replies = vec![cut(), cut(), cut(), answer(&[write]), text_answer("o", "k")];
        let server = FakeServer::start(replies).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;

        let (failed, seen) = turn(&thread, "keep the tests").await;
        assert_eq!(failed.unwrap_err().class, ErrorClass::Internal);
        assert!(seen.contains(&Seen::Kept(1)), "{seen:?}");
        assert_eq!(server.seen().len(), 2);

        let (result, seen) = turn(&thread, "write it").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        let calls = seen.iter().filter(|seen| matches!(seen, Seen::Call(_)));
        assert_eq!(calls.count(), 1, "{seen:?}");
        assert!(seen.contains(&Seen::Kept(1)), "{seen:?}");
        assert_eq!(server.seen().len(), 5);
        let sent = String::from_utf8(body(&server, 4)).unwrap();
        assert!(sent.contains("keep the tests"), "{sent}");
    });
}

#[test]
fn a_stop_while_the_model_thinks_silently_keeps_the_prompt() {
    let scratch = Scratch::new();
    let thinks = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#;
    run(LIMIT, async {
        let begun = Chunk::Bytes(sse_body(&[CREATED, thinks]));
        let silent = Reply::Sse(vec![begun, Chunk::Hang]);
        let server = FakeServer::start(vec![silent, text_answer("o", "k")]).await;
        let accounts = HashMap::from([("default".to_owned(), "token".to_owned())]);
        let accounts = Rc::new(RefCell::new(accounts));
        let timing = Timing {
            between_events: LIMIT,
            ..fast()
        };
        let engine = engine_timed(&scratch, server.url(), accounts, Api::ChatGpt, timing);
        let thread = new_thread(&engine, &scratch, None).await;
        let stop = async {
            while server.seen().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Nothing tells the client that the model thinks.
            tokio::time::sleep(Duration::from_millis(500)).await;
            thread.interrupt();
        };
        let ((stopped, seen), ()) = join2(turn(&thread, "keep the tests"), stop).await;
        assert_eq!(stopped, Ok(Stop::Cancelled));
        assert!(seen.contains(&Seen::Kept(1)), "{seen:?}");
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let sent = String::from_utf8(body(&server, 1)).unwrap();
        assert!(sent.contains("keep the tests"), "{sent}");
    });
}

#[test]
fn an_interrupt_kills_the_tool_process_group() {
    let scratch = Scratch::new();
    let pid_file = scratch.file("grandchild.pid");
    let command = format!(
        "sleep 300 & echo {} > {}; wait",
        os_pid("$!"),
        in_shell(&pid_file)
    );
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[call(
            "call_1",
            "bash",
            json!({"command": command}),
        )])])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let interrupt = async {
            while fs::read_to_string(&pid_file).map_or(true, |pid| !pid.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            thread.interrupt();
        };
        let ((result, _), ()) = join2(turn(&thread, "run it"), interrupt).await;
        assert_eq!(result, Ok(Stop::Cancelled));
        assert_eq!(server.seen().len(), 1, "no request after the interrupt");

        let grandchild: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        while !dead(grandchild) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            kinds(&scratch, thread.id()),
            [
                "prefix",
                "user",
                "user",
                "tool_call",
                "tool_result",
                "turn_end"
            ]
        );
    });
}

/// The environment of `killed_after_a_write_child`: the scratch folder and the session id.
const KILL_DIR: &str = "CIELR_TEST_KILL_DIR";
const KILL_SESSION: &str = "CIELR_TEST_KILL_SESSION";

/// Run by `cielr_killed_right_after_a_write_ran` in a process of its own: a turn whose `write`
/// runs, and the process exits the moment the tool ends. The result of the `read` before it is not
/// in the log by then, so the result line of the `write` isn't either.
#[test]
#[ignore = "run only as the child of cielr_killed_right_after_a_write_ran"]
fn killed_after_a_write_child() {
    let (Ok(dir), Ok(id)) = (std::env::var(KILL_DIR), std::env::var(KILL_SESSION)) else {
        return;
    };
    let scratch = Scratch(PathBuf::from(dir));
    run(LIMIT, async {
        let read = call("call_1", "read", json!({"path": "b.txt"}));
        let write = call(
            "call_2",
            "write",
            json!({"path": "a.txt", "content": "written"}),
        );
        let server = FakeServer::start(vec![answer(&[read, write])]).await;
        let engine = engine(&scratch, &server);
        let thread = NewThread {
            id,
            cwd: scratch.cwd().to_string_lossy().into_owned(),
            registration: None,
            settings: settings(Some("medium")),
        };
        let thread = engine.create(thread).await.unwrap();
        let _ = thread
            .turn(
                prompt(1, "write it"),
                &Listen::new(|event| {
                    if let Event::ToolDone {
                        call_id: "call_2", ..
                    } = event
                    {
                        std::process::exit(0);
                    }
                }),
            )
            .await;
        panic!("the write never ended");
    });
}

#[test]
fn cielr_killed_right_after_a_write_ran() {
    let scratch = Scratch::new();
    let id = super::new_id();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "engine::tests::killed_after_a_write_child",
            "--exact",
            "--ignored",
            "--quiet",
        ])
        .env(KILL_DIR, &scratch.0)
        .env(KILL_SESSION, &id)
        .output()
        .unwrap();
    assert!(child.status.success(), "the child failed: {child:?}");
    assert_eq!(
        fs::read_to_string(scratch.file("a.txt")).unwrap(),
        "written"
    );
    // A rerun of the write would undo this.
    fs::write(scratch.file("a.txt"), "changed since").unwrap();

    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        let (result, seen) = turn(&thread, "go on").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert!(!seen.iter().any(|seen| matches!(seen, Seen::Running(_))));
        assert_eq!(
            fs::read_to_string(scratch.file("a.txt")).unwrap(),
            "changed since"
        );
        let result = output_of(&input(&server, 0), "call_2");
        assert_eq!(result["output"], INTERRUPTED);
        assert_eq!(result["namespace"], "cielr");
    });
}

#[cfg(windows)]
#[test]
fn a_resumed_thread_removes_the_command_file_a_killed_cielr_left() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("a", "b"), text_answer("c", "d")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
        thread.close().await.unwrap();

        let out = crate::session::Paths::new(&scratch.home(), &id)
            .unwrap()
            .out();
        fs::create_dir_all(&out).unwrap();
        let [command, log] = ["call_1.command", "call_1.log"].map(|name| out.join(name));
        fs::write(&command, "sleep 60").unwrap();
        fs::write(&log, "output").unwrap();
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));
        assert!(!command.exists());
        assert!(log.exists());
    });
}

#[test]
fn a_resume_sends_the_same_prefix_after_agents_md_changed() {
    let scratch = Scratch::new();
    fs::write(scratch.file("AGENTS.md"), "Rule one.\n").unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("a", "b"), text_answer("c", "d")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
        thread.close().await.unwrap();

        fs::write(scratch.file("AGENTS.md"), "Rule two.\n").unwrap();
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));

        let (first, second) = (body(&server, 0), body(&server, 1));
        let first_text = String::from_utf8(first.clone()).unwrap();
        assert!(first_text.contains("Rule one."));
        assert!(second.starts_with(open(&first)));
        assert!(!String::from_utf8(second).unwrap().contains("Rule two."));
    });
}

#[test]
fn a_thinking_level_change_appends_a_configuration_update() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            text_answer("a", "b"),
            text_answer("c", "d"),
            text_answer("e", "f"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
        thread.set_effort(Some("high"));
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));
        assert_eq!(turn(&thread, "third").await.0, Ok(Stop::EndTurn));

        let (first, second, third) = (body(&server, 0), body(&server, 1), body(&server, 2));
        assert!(second.starts_with(open(&first)));
        // The item stays where it was, and the log holds it once.
        assert!(third.starts_with(open(&second)));
        let configs = kinds(&scratch, thread.id());
        assert_eq!(configs.iter().filter(|kind| **kind == "config").count(), 1);
        let body: Value = serde_json::from_slice(&second).unwrap();
        assert_eq!(body["reasoning"]["effort"], "medium");
        let input = body["input"].as_array().unwrap();
        let tail: Vec<&Value> = input[input.len() - 3..].iter().collect();
        assert_eq!(tail[0]["type"], "message");
        assert_eq!(tail[0]["role"], "assistant");
        assert_eq!(
            *tail[1],
            json!({"type": "configuration_update", "reasoning": {"effort": "high"}})
        );
        assert_eq!(tail[2]["content"][0]["text"], "second");
    });
}

#[test]
fn a_thread_keeps_its_registration() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("a", "b"), text_answer("c", "d")]).await;
        let accounts: Accounts = Rc::new(RefCell::new(HashMap::from([
            ("reg-a".to_owned(), "token-a".to_owned()),
            ("reg-b".to_owned(), "token-b".to_owned()),
        ])));
        let engine = engine_with(&scratch, server.url(), accounts.clone());
        let first = new_thread(&engine, &scratch, Some("reg-a")).await;
        let id = first.id().to_owned();
        first.close().await.unwrap();
        // A thread made after another registration became current.
        let second = new_thread(&engine, &scratch, Some("reg-b")).await;
        assert_eq!(turn(&second, "hi").await.0, Ok(Stop::EndTurn));

        let first = engine.resume(&id, settings(None)).await.unwrap();
        assert_eq!(turn(&first, "hi").await.0, Ok(Stop::EndTurn));
        let seen = server.seen();
        assert_eq!(seen[0].header("authorization"), Some("Bearer token-b"));
        assert_eq!(seen[1].header("authorization"), Some("Bearer token-a"));

        accounts.borrow_mut().remove("reg-a");
        let (result, events) = turn(&first, "again").await;
        let failure = result.expect_err("a signed-out registration fails the prompt");
        assert_eq!(failure.class, ErrorClass::Auth);
        assert!(failure.message.contains("reg-a"));
        assert!(!events.iter().any(|seen| matches!(seen, Seen::Kept(_))));
        assert_eq!(server.seen().len(), 2);
    });
}

#[test]
fn a_steering_message_joins_the_next_request() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "ls", json!({}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let (started, joined) = (RefCell::new(String::new()), RefCell::new(String::new()));
        let ended = thread
            .turn(
                prompt(1, "list"),
                &Listen::new(|event| {
                    match &event {
                        Event::TurnStarted { turn_id } => {
                            *started.borrow_mut() = (*turn_id).to_owned()
                        }
                        Event::ToolRunning { .. } => {
                            *joined.borrow_mut() =
                                thread.steer(prompt(2, "and then stop")).unwrap();
                        }
                        _ => {}
                    }
                    record(&seen, &event);
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        // The steered prompt joined the turn its first prompt started.
        assert_eq!(ended.turn_id.as_ref(), Some(&*started.borrow()));
        assert_eq!(*joined.borrow(), *started.borrow());
        let seen = seen.into_inner();
        let kept: Vec<&Seen> = seen
            .iter()
            .filter(|seen| matches!(seen, Seen::Kept(_) | Seen::Usage { .. }))
            .collect();
        assert_eq!(
            kept,
            [
                &Seen::Kept(1),
                &Seen::Usage { turn_end: false },
                &Seen::Kept(2),
                &Seen::Usage { turn_end: true },
            ]
        );
        let second = input(&server, 1);
        assert_eq!(second[second.len() - 2]["type"], "function_call_output");
        assert_eq!(
            second[second.len() - 1]["content"][0]["text"],
            "and then stop"
        );
        // The turn ended, so a steer now starts a new turn.
        assert!(thread.steer(prompt(3, "late")).is_err());
    });
}

/// A response that stopped early for `reason`, after `items`.
fn cut_off(items: &[String], reason: &str) -> Reply {
    let incomplete = json!({"type": "response.incomplete", "response": {"id": "resp_1",
        "status": "incomplete", "incomplete_details": {"reason": reason}}})
    .to_string();
    let mut events = vec![CREATED.to_owned()];
    events.extend(items.iter().map(|item| done(item)));
    events.push(incomplete);
    Reply::sse(&events.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The ids of the calls whose results are in the thread's log on disk now. Reads without the
/// lock, as a fork does.
fn results_on_disk(scratch: &Scratch, thread: &str) -> Vec<String> {
    let history = <History>::load(&scratch.home(), thread, |_| {
        RawValue::from_string("null".to_owned()).unwrap()
    })
    .unwrap();
    history
        .entries()
        .iter()
        .filter_map(|entry| match &entry.record {
            Record::ToolResult(result) if !result.interrupted => Some(result.call_id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn two_steers_in_one_request_are_both_kept_while_its_response_streams() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let slow = Reply::Sse(vec![
            Chunk::Bytes(sse_body(&[&delta("one")])),
            Chunk::Delay(Duration::from_millis(500)),
            Chunk::Bytes(sse_body(&[
                &delta("two"),
                &done(&message("onetwo")),
                COMPLETED,
            ])),
        ]);
        let list = answer(&[call("call_1", "ls", json!({}))]);
        let server = FakeServer::start(vec![list, slow]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let ended = thread
            .turn(
                prompt(1, "list"),
                &Listen::new(|event| {
                    if let Event::ToolRunning { .. } = event {
                        thread.steer(prompt(2, "second")).unwrap();
                        thread.steer(prompt(3, "third")).unwrap();
                    }
                    record(&seen, &event);
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(server.seen().len(), 2);
        let seen = seen.into_inner();
        assert_eq!(
            seen[seen.len() - 5..],
            [
                Seen::Text("one".into()),
                Seen::Kept(2),
                Seen::Kept(3),
                Seen::Text("two".into()),
                Seen::Usage { turn_end: true },
            ]
        );
    });
}

#[test]
fn a_steered_prompt_answered_during_silent_thinking_survives_a_break_and_a_resend() {
    let scratch = Scratch::new();
    let thinks = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#;
    run(LIMIT, async {
        let breaks = Reply::Sse(vec![
            Chunk::Bytes(sse_body(&[CREATED, thinks])),
            Chunk::Delay(Duration::from_millis(500)),
            Chunk::Cut,
        ]);
        let list = answer(&[call("call_1", "ls", json!({}))]);
        let replies = vec![list, breaks, text_answer("o", "k"), text_answer("o", "k")];
        let server = FakeServer::start(replies).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let requests_when_kept = Cell::new(0);
        let sink = Listen::new(|event| {
            match event {
                Event::ToolRunning { .. } => {
                    thread.steer(prompt(2, "use teal")).unwrap();
                    thread.steer(prompt(3, "use amber")).unwrap();
                }
                Event::Kept { prompt: 2 } => requests_when_kept.set(server.seen().len()),
                _ => {}
            }
            record(&seen, &event);
        });
        let ended = thread.turn(prompt(1, "list"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(requests_when_kept.get(), 2, "before the break");
        let seen = seen.into_inner();
        for prompt in 1..=3 {
            let kept = seen.iter().filter(|seen| **seen == Seen::Kept(prompt));
            assert_eq!(kept.count(), 1, "{seen:?}");
        }
        assert_eq!(body(&server, 1), body(&server, 2), "the same request again");

        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let sent = String::from_utf8(body(&server, 3)).unwrap();
        for text in ["use teal", "use amber"] {
            assert_eq!(sent.matches(text).count(), 1, "{sent}");
        }
    });
}

/// The write is held until after the response's end, or after the interrupt.
#[test]
fn text_streams_on_while_a_steered_prompt_is_written_and_the_turn_waits_for_the_write() {
    for interrupted in [false, true] {
        let scratch = Scratch::new();
        run_on_one_blocking_thread(async {
            let mut answer = vec![
                Chunk::Bytes(sse_body(&[&delta("one")])),
                Chunk::Delay(Duration::from_millis(50)),
                Chunk::Bytes(sse_body(&[&delta("two")])),
            ];
            answer.push(match interrupted {
                true => Chunk::Hang,
                false => Chunk::Bytes(sse_body(&[&done(&message("onetwo")), COMPLETED])),
            });
            let server = FakeServer::start(vec![Reply::Sse(answer), text_answer("o", "k")]).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let seen = RefCell::new(Vec::new());
            let held = RefCell::new(None);
            let ended = thread
                .turn(
                    prompt(1, "first"),
                    &Listen::new(|event| {
                        match &event {
                            Event::Text("one") => {
                                *held.borrow_mut() = Some(hold_files(LIMIT));
                                thread.steer(prompt(2, "second")).unwrap();
                            }
                            Event::Text("two") => {
                                // Late enough that a turn which doesn't wait has ended.
                                let held = held.take();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    drop(held);
                                });
                                if interrupted {
                                    thread.interrupt();
                                }
                            }
                            _ => {}
                        }
                        record(&seen, &event);
                    }),
                )
                .await;
            let seen = seen.into_inner();
            let at = |wanted| seen.iter().position(|seen| *seen == wanted);
            let (two, kept) = (at(Seen::Text("two".into())), at(Seen::Kept(1)));
            assert!(two.is_some() && two < kept, "{seen:?}");
            let logged = kinds(&scratch, thread.id());
            if interrupted {
                assert_eq!(ended.result, Ok(Stop::Cancelled));
                assert_eq!(logged, ["prefix", "user", "user", "turn_end"]);
            } else {
                assert_eq!(ended.result, Ok(Stop::EndTurn));
                let sent = input(&server, 1);
                let texts = sent
                    .iter()
                    .filter_map(|item| item["content"][0]["text"].as_str());
                let prompts = texts.filter(|text| ["first", "second"].contains(text));
                assert_eq!(prompts.collect::<Vec<_>>(), ["first", "second"]);
            }
        });
    }
}

#[test]
fn an_interrupt_ends_steering_and_starts_no_later_call() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[
            call("call_1", "bash", json!({"command": "touch one"})),
            call("call_2", "bash", json!({"command": "touch two"})),
        ])])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let steered = RefCell::new(None);
        let ended = thread
            .turn(
                prompt(1, "run both"),
                &Listen::new(|event| {
                    if let Event::ToolRunning { call_id: "call_1" } = event {
                        thread.set_effort(Some("high"));
                        thread.interrupt();
                        *steered.borrow_mut() = Some(thread.steer(prompt(2, "late")));
                    }
                    record(&seen, &event);
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        assert!(
            matches!(steered.into_inner(), Some(Err(Steer::NoTurn(_)))),
            "a steer after the interrupt starts a new turn"
        );
        let seen = seen.into_inner();
        // The second call never ran, so it went from pending straight to failed.
        assert!(!seen.contains(&Seen::Running("call_2".into())));
        assert!(seen.contains(&Seen::Done("call_2".into())));
        assert!(!scratch.file("two").exists());
        assert_eq!(server.seen().len(), 1);
        // The turn took no step after the interrupt, and logged the level change once it ended.
        assert!(kinds(&scratch, thread.id()).ends_with(&["turn_end", "config"]));
    });
}

/// A sink whose answer to a permission request comes with an interrupt, so both are ready
/// when the turn next looks.
struct AllowWithCancel<'t> {
    thread: &'t NativeThread<Account>,
    seen: RefCell<Vec<Seen>>,
}

impl Sink for AllowWithCancel<'_> {
    fn event(&self, event: Event<'_>) {
        record(&self.seen, &event);
    }

    async fn permission(
        &self,
        _call: &super::ToolCall<'_>,
        _review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        self.thread.interrupt();
        Permission::Allow
    }
}

/// A sink in mode `auto` that does `before` before each review, holds what it gives until the review
/// is over, and keeps the reason of the block it gets.
struct ReviewAfter<F> {
    before: F,
    reason: RefCell<String>,
}

impl<F> ReviewAfter<F> {
    fn new(before: F) -> ReviewAfter<F> {
        let reason = RefCell::default();
        ReviewAfter { before, reason }
    }
}

impl<H, F: Fn() -> H> Sink for ReviewAfter<F> {
    fn event(&self, _event: Event<'_>) {}

    async fn permission(
        &self,
        _call: &super::ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        let _held = (self.before)();
        let model = ReviewModel {
            id: "gpt-6.2".to_owned(),
            effort: None,
        };
        let Verdict::Block { reason, .. } = review(&model).await else {
            panic!("the review allowed the call");
        };
        self.reason.replace(reason.clone());
        Permission::Reject(reason)
    }
}

#[test]
fn a_review_that_cannot_be_logged_blocks_and_keeps_the_reviewers_reason() {
    for (verdict, reason) in [
        (r#"{"decision":"allow"}"#, ""),
        (
            r#"{"decision":"block","reason":"It deletes your home."}"#,
            "It deletes your home. ",
        ),
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(vec![
                answer(&[call("call_1", "bash", json!({"command": "touch ran"}))]),
                text_answer(verdict, ""),
            ])
            .await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let sink = ReviewAfter::new(|| thread.break_log_after(0));
            let ended = thread.turn(prompt(1, "touch it"), &sink).await;
            assert!(ended.result.is_err());
            assert_eq!(
                sink.reason.into_inner(),
                format!("{reason}cielR could not write the review to the session log.")
            );
            assert!(!scratch.file("ran").exists());
        });
    }
}

#[test]
fn a_call_whose_review_cannot_read_the_log_is_blocked_without_a_request() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        // The review of each names the other.
        let calls =
            ["call_1", "call_2"].map(|id| call(id, "bash", json!({"command": "touch ran"})));
        let server = FakeServer::start(vec![answer(&calls)]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let log = compaction::log_path(&scratch, thread.id());
        let sink = ReviewAfter::new(|| {
            let text = std::fs::read_to_string(&log).unwrap();
            std::fs::write(&log, text.replace("touch ran", "touch RAN")).unwrap();
        });
        let ended = thread.turn(prompt(1, "touch it"), &sink).await;
        assert!(ended.result.is_err());
        let reason = sink.reason.into_inner();
        assert_eq!(reason, "cielR could not read the session log.");
        assert_eq!(server.seen().len(), 1);
        assert!(!scratch.file("ran").exists());
    });
}

#[test]
fn a_review_whose_read_of_the_log_hangs_ends_with_its_deadline_or_a_stop() {
    for stops in [false, true] {
        let scratch = Scratch::new();
        run_on_one_blocking_thread(async {
            let calls = answer(&[call("call_1", "bash", json!({"command": "touch ran"}))]);
            let server = FakeServer::start(vec![calls, text_answer("Stopped", ".")]).await;
            let engine = engine_without_retries(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let sink = ReviewAfter::new(|| {
                if stops {
                    thread.interrupt();
                }
                hold_files(LIMIT)
            });
            let ended = thread.turn(prompt(1, "touch it"), &sink).await;
            let (result, reason, requests) = match stops {
                false => (Stop::EndTurn, "cielR could not read the session log.", 2),
                true => (Stop::Cancelled, "", 1),
            };
            assert_eq!(ended.result, Ok(result));
            assert_eq!(*sink.reason.borrow(), reason);
            assert_eq!(server.seen().len(), requests);
            assert!(!scratch.file("ran").exists());
        });
    }
}

#[test]
fn a_review_that_cannot_read_the_lines_of_a_changed_file_blocks() {
    for while_reviewed in [false, true] {
        let scratch = Scratch::new();
        fs::write(scratch.file("a.txt"), "before\n").unwrap();
        run(LIMIT, async {
            let write = json!({"path": "a.txt", "content": "after\n"});
            let mut replies = vec![
                answer(&[call("call_1", "write", write)]),
                text_answer("Wrote ", "it."),
                answer(&[call("call_2", "bash", json!({"command": "touch ran"}))]),
            ];
            if while_reviewed {
                let item = done(&message(r#"{"decision":"allow"}"#));
                replies.push(Reply::Sse(vec![
                    Chunk::Delay(Duration::from_millis(100)),
                    Chunk::Bytes(sse_body(&[CREATED, &item, COMPLETED])),
                ]));
            }
            replies.push(text_answer("Not ", "run."));
            let requests = replies.len();
            let server = FakeServer::start(replies).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            assert_eq!(turn(&thread, "write it").await.0, Ok(Stop::EndTurn));

            let log = log_path(&scratch, thread.id());
            let change_hashes = || {
                let mut bytes = fs::read(&log).unwrap();
                let key = br#""before":""#;
                let hashes = bytes.windows(key.len()).position(|part| part == key);
                bytes[hashes.unwrap() + key.len()] ^= 1;
                fs::write(&log, bytes).unwrap();
            };
            let sink = ReviewAfter::new(|| {
                if !while_reviewed {
                    change_hashes();
                }
            });
            let change_later = async {
                while while_reviewed && server.seen().len() < 4 {
                    tokio::task::yield_now().await;
                }
                if while_reviewed {
                    change_hashes();
                }
            };
            let turn = thread.turn(prompt(2, "touch it"), &sink);
            let (ended, ()) = tokio::join!(turn, change_later);
            assert_eq!(ended.result, Ok(Stop::EndTurn));
            assert_eq!(
                sink.reason.into_inner(),
                "cielR could not read the session log."
            );
            assert!(!scratch.file("ran").exists());
            assert_eq!(server.seen().len(), requests);
        });
    }
}

/// A sink in mode `auto` with a message on its way, which reaches the thread the second time a
/// review waits for messages, so after the verdict on the first review.
struct SteerAfterVerdict<'t> {
    thread: &'t NativeThread<Account>,
    waits: Cell<u32>,
    /// A file that something else writes to right before the message.
    writes: Option<PathBuf>,
}

impl Sink for SteerAfterVerdict<'_> {
    fn event(&self, _event: Event<'_>) {}

    async fn permission(
        &self,
        _call: &super::ToolCall<'_>,
        review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        let model = ReviewModel {
            id: "gpt-6.2".to_owned(),
            effort: None,
        };
        match review(&model).await {
            Verdict::Allow { .. } => Permission::Allow,
            Verdict::Block { reason, .. } => Permission::Reject(reason),
        }
    }

    async fn delivered(&self) {
        self.waits.set(self.waits.get() + 1);
        if self.waits.get() == 2 {
            if let Some(file) = &self.writes {
                fs::write(file, "theirs").unwrap();
            }
            let message = Prompt {
                asked: approvals::asked("Do not touch it.", ""),
                ..prompt(2, "Do not touch it.")
            };
            self.thread.steer(message).unwrap();
        }
    }
}

#[test]
fn a_message_on_its_way_when_a_review_allows_a_call_is_reviewed_before_it_runs() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "bash", json!({"command": "touch ran"}))]),
            text_answer(r#"{"decision":"allow"}"#, ""),
            text_answer(r#"{"decision":"block","reason":"The user said no."}"#, ""),
            text_answer("Stopped", "."),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = SteerAfterVerdict {
            thread: &thread,
            waits: Cell::new(0),
            writes: None,
        };
        let ended = thread.turn(prompt(1, "touch it"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert!(!scratch.file("ran").exists());
        let review = String::from_utf8(server.seen()[2].body.clone()).unwrap();
        assert!(review.contains("Do not touch it."), "{review}");
    });
}

#[test]
fn a_file_that_changed_before_a_message_restarts_its_review_is_not_written() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let file = scratch.0.join("outside.txt");
        fs::write(&file, "old").unwrap();
        let write = json!({"path": file, "content": "new"});
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "write", write)]),
            text_answer(r#"{"decision":"allow"}"#, ""),
            text_answer(r#"{"decision":"allow"}"#, ""),
            text_answer("Stopped", "."),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = SteerAfterVerdict {
            thread: &thread,
            waits: Cell::new(0),
            writes: Some(file.clone()),
        };
        let ended = thread.turn(prompt(1, "write it"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(server.seen().len(), 4);
        assert_eq!(fs::read_to_string(&file).unwrap(), "theirs");
    });
}

/// A sink that points the link `docs` out of the project before it allows a call, as a command
/// left running could while the user decides.
struct AllowAfterMove<'t>(&'t Scratch);

impl Sink for AllowAfterMove<'_> {
    fn event(&self, _event: Event<'_>) {}

    async fn permission(
        &self,
        _call: &super::ToolCall<'_>,
        _review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        link_folder(&self.0.0, &self.0.file("docs"));
        Permission::Allow
    }
}

#[test]
fn a_write_whose_path_moved_after_it_was_approved_does_not_run() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let write = json!({"path": "docs/a.md", "content": "x"});
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "write", write)]),
            text_answer("Not ", "run."),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let ended = thread
            .turn(prompt(1, "write it"), &AllowAfterMove(&scratch))
            .await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert!(!scratch.0.join("a.md").exists());
    });
}

#[test]
fn an_allow_that_comes_with_a_cancel_never_starts_the_call() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[call(
            "call_1",
            "bash",
            json!({"command": "touch ran"}),
        )])])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = AllowWithCancel {
            thread: &thread,
            seen: RefCell::new(Vec::new()),
        };
        let ended = thread.turn(prompt(1, "touch it"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        let seen = sink.seen.into_inner();
        assert!(!seen.contains(&Seen::Running("call_1".into())), "{seen:?}");
        assert!(seen.contains(&Seen::Done("call_1".into())));
        assert!(!scratch.file("ran").exists());
        assert_eq!(server.seen().len(), 1);
    });
}

#[test]
fn an_interrupt_while_the_answer_is_logged_ends_the_turn_cancelled() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        // The turn takes no message any more while it logs a finished answer without calls.
        let server = FakeServer::start(vec![cut_off(&[message("ok")], "max_output_tokens")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let late = RefCell::new(None);
        let ended = thread
            .turn(
                prompt(1, "hi"),
                &Listen::new(|event| {
                    match event {
                        // The request finished, and its answer is in the log.
                        Event::Kept { prompt: 1 } => {
                            thread.steer(prompt(2, "queued")).unwrap();
                            thread.interrupt();
                        }
                        Event::Usage { .. } => {
                            *late.borrow_mut() = Some(thread.steer(prompt(3, "late")));
                        }
                        _ => {}
                    }
                    record(&seen, &event);
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        // The queued steer does not reopen steering, so this request ends the turn.
        assert!(seen.into_inner().contains(&Seen::Usage { turn_end: true }));
        assert!(matches!(late.into_inner(), Some(Err(Steer::NoTurn(_)))));
        assert_eq!(server.seen().len(), 1);
    });
}

#[test]
fn a_prompt_sent_right_after_an_interrupt_starts_the_next_turn() {
    let scratch = Scratch::new();
    let started = scratch.file("started");
    run(LIMIT, async {
        let command = format!("touch {}; sleep 30", in_shell(&started));
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "bash", json!({"command": command}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let next = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The first turn still has to kill the command and sync its log.
            thread.interrupt();
            let Err(Steer::NoTurn(next)) = thread.steer(prompt(2, "next")) else {
                panic!("an interrupted turn takes no steering");
            };
            thread.turn(*next, &Listen::new(|_| {})).await
        };
        let ((first, _), second) = join2(turn(&thread, "run it"), next).await;
        assert_eq!(first, Ok(Stop::Cancelled));
        assert_eq!(second.result, Ok(Stop::EndTurn));
        assert!(second.turn_id.is_some());
        assert_eq!(server.seen().len(), 2);
    });
}

#[test]
fn a_result_that_cannot_be_logged_stops_the_round() {
    let write = |path: &str| call("call_1", "write", json!({"path": path, "content": "x"}));
    let run_one = call("call_1", "bash", json!({"command": "touch one"}));
    // The records that a call that changes a file has in front of its result.
    for (first, records, runs) in [
        (run_one, 0, true),
        (write("one"), 1, true),
        (write("one"), 0, false),
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let second = call("call_2", "bash", json!({"command": "touch two"}));
            let server = FakeServer::start(vec![answer(&[first, second])]).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let seen = RefCell::new(Vec::new());
            let ended = thread
                .turn(
                    prompt(1, "go"),
                    &Listen::new(|event| {
                        if let Event::ToolRunning { call_id: "call_1" } = event {
                            thread.break_log_after(records);
                        }
                        record(&seen, &event);
                    }),
                )
                .await;
            let failure = ended.result.expect_err("the turn fails");
            assert_eq!(failure.class, ErrorClass::Internal);
            let seen = seen.into_inner();
            assert!(seen.contains(&Seen::Done("call_1".into())));
            assert!(!seen.contains(&Seen::Running("call_2".into())));
            assert!(seen.contains(&Seen::Done("call_2".into())));
            assert_eq!(scratch.file("one").exists(), runs);
            assert!(!scratch.file("two").exists());
        });
    }
}

#[test]
fn a_call_that_changes_a_file_is_logged_before_and_after_it() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a"), "x\ny\n").unwrap();
    fs::write(scratch.file("c"), "y").unwrap();
    run(LIMIT, async {
        let edit = |id: &str, path: &str, old: &str| {
            let edits = json!([{"oldText": old, "newText": "new"}]);
            call(id, "edit", json!({"path": path, "edits": edits}))
        };
        let write = |id: &str, path: &str| call(id, "write", json!({"path": path, "content": "z"}));
        let read = |id: &str| call(id, "read", json!({"path": "a"}));
        let server = FakeServer::start(vec![
            answer(&[
                edit("call_1", "a", "x"),
                edit("call_2", "a", "y"),
                write("call_3", "b"),
                write("call_4", "a"),
                edit("call_5", "c", "gone"),
                read("call_6"),
                edit("call_7", "a", "gone"),
                read("call_8"),
                write("call_9", "d"),
            ]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "go").await.0, Ok(Stop::EndTurn));

        let log = fs::read_to_string(log_path(&scratch, thread.id())).unwrap();
        let (mut noted, mut before) = (Vec::new(), Vec::new());
        for line in log.lines() {
            let line: Value = serde_json::from_str(line).unwrap();
            if let Some(id) = line["tool_result"]["callId"].as_str() {
                noted.push(id.to_owned());
            }
            if let Some(path) = line["changed"]["path"].as_str() {
                let name = Path::new(path).file_name().unwrap().to_str().unwrap();
                let state = &line["changed"]["state"];
                let unseen = state["unseen"].is_object();
                let state = if unseen {
                    "unseen"
                } else {
                    state.as_str().unwrap()
                };
                noted.push(format!("{name} {state}"));
                if name == "a" {
                    before.push(line["changed"]["state"]["unseen"]["before"].clone());
                }
            }
        }
        assert_eq!(
            noted,
            [
                "a unseen",
                "call_1",
                "call_2",
                "b unseen",
                "call_3",
                "a unseen",
                "call_4",
                "c unseen",
                "c unchanged",
                "call_5",
                "a unseen",
                "call_6",
                "call_7",
                "d unseen",
                "call_8",
                "call_9",
            ]
        );
        assert!(before[0].is_string());
        assert_eq!(before, vec![before[0].clone(); 3]);
    });
}

/// Unix only: on Windows a file link needs an administrator or Developer Mode.
#[cfg(unix)]
#[test]
fn a_file_left_out_of_the_prompt_is_not_told_of_when_the_prompt_cannot_be_logged() {
    let scratch = Scratch::new();
    fs::create_dir_all(scratch.home()).unwrap();
    fs::write(scratch.home().join("auth.json"), "{}").unwrap();
    std::os::unix::fs::symlink(scratch.home().join("auth.json"), scratch.file("AGENTS.md"))
        .unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        for broken in [true, false] {
            let thread = new_thread(&engine, &scratch, None).await;
            let notices = Cell::new(0);
            let sink = Listen::new(|event| {
                if let Event::Notice { .. } = event {
                    notices.set(notices.get() + 1);
                }
            });
            // Between the turn's session lock and its first log line.
            let held = thread.hold_log();
            let break_log = async {
                let mut held = held;
                while !thread.has_session_lock() {
                    tokio::task::yield_now().await;
                    held = thread.hold_log_again(held).await;
                }
                if broken {
                    thread.break_log_after(0);
                }
                drop(held);
            };
            let (ended, ()) = join2(thread.turn(prompt(1, "go"), &sink), break_log).await;
            assert_eq!(ended.result.is_err(), broken);
            assert_eq!(notices.get(), i32::from(!broken));
        }
    });
}

#[test]
fn a_finished_write_is_logged_before_the_next_call_runs() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[
                call("call_1", "write", json!({"path": "a.txt", "content": "x"})),
                call("call_2", "bash", json!({"command": "true"})),
            ]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let on_disk = RefCell::new(Vec::new());
        let ended = thread
            .turn(
                prompt(1, "write and run"),
                &Listen::new(|event| {
                    if let Event::ToolRunning { call_id: "call_2" } = event {
                        *on_disk.borrow_mut() = results_on_disk(&scratch, thread.id());
                    }
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(on_disk.into_inner(), ["call_1"]);
    });
}

#[test]
fn a_call_a_dropped_turn_left_gets_the_result_interrupted() {
    let scratch = Scratch::new();
    let started = scratch.file("started");
    run(LIMIT, async {
        let command = format!("touch {}; sleep 30", in_shell(&started));
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "bash", json!({"command": command}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let running = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = turn(&thread, "run it") => panic!("the command ended"),
            () = running => {}
        }

        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let result = output_of(&input(&server, 1), "call_1");
        assert_eq!(result["output"], INTERRUPTED);
    });
}

#[test]
fn a_model_change_is_logged_and_sends_the_current_thinking_level() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            text_answer("a", "b"),
            text_answer("c", "d"),
            text_answer("e", "f"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
        thread.set_model("gpt-6.3");
        thread.set_effort(Some("low"));
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));
        thread.close().await.unwrap();

        let thread = engine.resume(&id, settings(None)).await.unwrap();
        assert_eq!(turn(&thread, "third").await.0, Ok(Stop::EndTurn));
        let body = |index| serde_json::from_slice::<Value>(&body(&server, index)).unwrap();
        assert_eq!(body(0)["reasoning"]["effort"], "medium");
        for index in [1, 2] {
            assert_eq!(body(index)["model"], "gpt-6.3");
            assert_eq!(body(index)["reasoning"]["effort"], "low");
        }
    });
}

#[test]
fn prompt_cache_key_is_sent_only_below_gpt_5_6() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("a", "b"), text_answer("c", "d")]).await;
        let engine = engine(&scratch, &server);
        let mut on = settings(None);
        on.model = "gpt-5.4".to_owned();
        let thread = new_thread_with(&engine, &scratch, None, on).await;
        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
        thread.set_model("gpt-5.6");
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));

        let body = |index| serde_json::from_slice::<Value>(&body(&server, index)).unwrap();
        assert_eq!(body(0)["prompt_cache_key"], thread.id());
        assert_eq!(body(1).get("prompt_cache_key"), None);
    });
}

#[test]
fn a_cut_off_answer_fails_its_calls_and_stops_for_max_tokens() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let write = call("call_1", "write", json!({"path": "a.txt", "content": "x"}));
        let server = FakeServer::start(vec![
            cut_off(&[write], "max_output_tokens"),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (result, seen) = turn(&thread, "write it").await;
        assert_eq!(result, Ok(Stop::MaxTokens));
        assert!(!seen.iter().any(|seen| matches!(seen, Seen::Running(_))));
        assert!(!scratch.file("a.txt").exists());

        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let result = output_of(&input(&server, 1), "call_1");
        assert!(result["output"].as_str().unwrap().contains("cut off"));
    });
}

#[test]
fn a_content_filter_stop_is_a_refusal() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![cut_off(&[message("No.")], "content_filter")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "hi").await.0, Ok(Stop::Refusal));
    });
}

#[test]
fn the_steering_queue_is_limited() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "ls", json!({}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let refused = Cell::new(0);
        let full = |steered: Result<String, Steer>| match steered {
            Err(Steer::QueueFull(failure)) => failure.class == ErrorClass::Internal,
            _ => false,
        };
        let ended = thread
            .turn(
                prompt(1, "list"),
                &Listen::new(|event| {
                    if !matches!(event, Event::ToolRunning { .. }) {
                        return;
                    }
                    let large = prompt(2, &"x".repeat(STEERING_QUEUE_MAX_BYTES + 1));
                    refused.set(refused.get() + u32::from(full(thread.steer(large))));
                    for id in 0..STEERING_QUEUE_MAX_MESSAGES as u64 {
                        thread.steer(prompt(10 + id, "more")).unwrap();
                    }
                    refused
                        .set(refused.get() + u32::from(full(thread.steer(prompt(99, "one more")))));
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(refused.get(), 2);
    });
}

#[test]
fn a_read_only_thread_does_not_run_a_tool_its_prefix_does_not_offer() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call(
                "call_1",
                "write",
                json!({"path": "a.txt", "content": "x"}),
            )]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let mut read_only = settings(None);
        read_only.tools = ToolSet::ReadOnly;
        let thread = new_thread_with(&engine, &scratch, None, read_only).await;
        assert_eq!(turn(&thread, "write it").await.0, Ok(Stop::EndTurn));
        assert!(!scratch.file("a.txt").exists());
        let result = output_of(&input(&server, 1), "call_1");
        assert_eq!(result["output"], "Tool cielr.write does not exist.");
    });
}

fn in_mode(mode: Mode) -> Settings {
    Settings {
        mode,
        ..settings(Some("medium"))
    }
}

/// A sink that allows every call and answers each question of `ask_user` with "jest". It
/// records the calls it was asked about and each call's result text. With `cancel`, an answer
/// comes with an interrupt, so both are ready when the turn next looks.
struct Answering<'t> {
    thread: &'t NativeThread<Account>,
    cancel: bool,
    seen: RefCell<Vec<Seen>>,
    asked: RefCell<Vec<String>>,
    results: RefCell<HashMap<String, String>>,
}

impl<'t> Answering<'t> {
    fn new(thread: &'t NativeThread<Account>, cancel: bool) -> Answering<'t> {
        Answering {
            thread,
            cancel,
            seen: RefCell::new(Vec::new()),
            asked: RefCell::new(Vec::new()),
            results: RefCell::new(HashMap::new()),
        }
    }
}

impl Sink for Answering<'_> {
    fn event(&self, event: Event<'_>) {
        if let Event::ToolDone { call_id, output } = &event {
            let text = (output.content.iter())
                .filter_map(|content| match content {
                    Content::Text(text) => Some(text.as_str()),
                    Content::Image { .. } => None,
                })
                .collect();
            self.results
                .borrow_mut()
                .insert((*call_id).to_owned(), text);
        }
        record(&self.seen, &event);
    }

    async fn permission(
        &self,
        call: &super::ToolCall<'_>,
        _review: impl AsyncFnOnce(&ReviewModel) -> Verdict,
    ) -> Permission {
        self.asked.borrow_mut().push(call.call_id.to_owned());
        Permission::Allow
    }

    fn shows_questions(&self) -> bool {
        true
    }

    async fn ask(&self, _call_id: &str, questions: &[Question]) -> Option<user::Reply> {
        if self.cancel {
            self.thread.interrupt();
        }
        Some(user::Reply {
            order: 1,
            by_user: true,
            by_other: false,
            answers: questions
                .iter()
                .map(|_| vec![user::Given::Chosen("jest".to_owned())])
                .collect(),
        })
    }
}

#[test]
fn prompts_that_waited_for_another_process_come_after_its_words_in_their_order() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            text_answer("o", "k"),
            text_answer("o", "k"),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let asking = |id, text: &str| Prompt {
            asked: approvals::asked(text, ""),
            ..prompt(id, text)
        };
        let created = new_thread(&engine, &scratch, None).await;
        let id = created.id().to_owned();
        let sink = Listen::new(|_| {});
        let ended = created.turn(asking(1, "first"), &sink).await;
        ended.result.unwrap();
        created.close().await.unwrap();

        let thread = engine.resume(&id, settings(None)).await.unwrap();
        let (steering, waiting) = (asking(3, "mine 1"), asking(2, "mine 2"));
        let theirs = json!({"order": 1_000_000, "typed": "theirs"});
        compaction::append_records(&scratch, &id, &[("asked", theirs)]);
        let steering = Cell::new(Some(steering));
        let sink = Listen::new(|event| {
            if let Event::Text(_) = event
                && let Some(prompt) = steering.take()
            {
                thread.steer(prompt).map_err(|_| "no turn").unwrap();
            }
        });
        // The steering message arrived first and is logged last.
        thread.turn(waiting, &sink).await.result.unwrap();
        let history = <History>::load(&scratch.home(), &id, |_| unreachable!()).unwrap();
        let mut asked: Vec<_> = (history.entries().iter())
            .filter_map(|entry| match &entry.record {
                Record::Asked(asked) => Some((asked.order, asked.typed.as_deref().unwrap())),
                _ => None,
            })
            .collect();
        asked.sort();
        let texts: Vec<_> = asked.into_iter().map(|(_, text)| text).collect();
        assert_eq!(texts, ["first", "theirs", "mine 1", "mine 2"]);
    });
}

#[test]
fn reasoning_whose_answer_broke_off_never_reaches_a_request() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [],
            "encrypted_content": "x"});
        let server = FakeServer::start(vec![
            text_answer("o", "k"),
            cut_off(
                &[message("Half"), reasoning.to_string()],
                "max_output_tokens",
            ),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        turn(&thread, "first").await.0.unwrap();
        thread.close().await.unwrap();
        // A crash after the first line of an answer.
        compaction::append_records(&scratch, thread.id(), &[("thinking", reasoning)]);

        let thread = engine.resume(thread.id(), settings(None)).await.unwrap();
        for text in ["second", "third"] {
            turn(&thread, text).await.0.unwrap();
        }
        for index in [1, 2] {
            let items = input(&server, index);
            assert!(items.iter().all(|item| item["type"] != "reasoning"));
        }
        assert!(
            String::from_utf8(body(&server, 2))
                .unwrap()
                .contains("Half")
        );
    });
}

#[test]
fn propose_plan_outside_plan_mode_fails_and_the_turn_goes_on() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "propose_plan", json!({"plan": "# Plan"}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread_with(&engine, &scratch, None, in_mode(Mode::Ask)).await;
        let (result, _) = turn(&thread, "plan it").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        let output = output_of(&input(&server, 1), "call_1");
        assert_eq!(
            output["output"],
            "propose_plan works only in Plan mode. Carry on with the task."
        );
    });
}

#[test]
fn a_steering_message_waiting_when_propose_plan_ends_keeps_the_turn_going() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "propose_plan", json!({"plan": "# Plan"}))]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread_with(&engine, &scratch, None, in_mode(Mode::Plan)).await;
        let ended = thread
            .turn(
                prompt(1, "plan it"),
                &Listen::new(|event| {
                    if let Event::ToolRunning { call_id: "call_1" } = event {
                        thread.steer(prompt(2, "and add tests")).unwrap();
                    }
                }),
            )
            .await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let second = input(&server, 1);
        assert_eq!(
            second[second.len() - 1]["content"][0]["text"],
            "and add tests"
        );
    });
}

#[test]
fn bad_questions_and_an_empty_plan_fail_and_the_turn_goes_on() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let five = vec![json!({"question": "Why?", "header": "Why"}); 5];
        let one_option = json!({"question": "Which?", "header": "Which",
            "options": [{"label": "A", "value": "a"}]});
        let labels = |labels: [&str; 2]| {
            let options = labels.map(|label| json!({"label": label, "value": "v"}));
            json!({"questions": [{"question": "Which?", "header": "Which", "options": options}]})
        };
        let server = FakeServer::start(vec![
            answer(&[
                call("call_4", "ask_user", labels(["Push", "Push "])),
                call("call_5", "ask_user", labels(["Push", "\u{feff}"])),
                call("call_1", "ask_user", json!({"questions": five})),
                call("call_2", "ask_user", json!({"questions": [one_option]})),
                call("call_3", "propose_plan", json!({"plan": " \n"})),
            ]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread_with(&engine, &scratch, None, in_mode(Mode::Plan)).await;
        let (result, _) = turn(&thread, "ask me").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        let second = input(&server, 1);
        assert_eq!(
            output_of(&second, "call_1")["output"],
            "ask_user takes 1 to 4 questions, not 5."
        );
        assert_eq!(
            output_of(&second, "call_2")["output"],
            "Question 1 has 1 options. Give it 2 to 4, or none for a free-text question."
        );
        for id in ["call_4", "call_5"] {
            assert_eq!(
                output_of(&second, id)["output"],
                "Question 1 has a blank label or 2 options with the same label. Give each option its own label."
            );
        }
        assert_eq!(output_of(&second, "call_3")["output"], "The plan is empty.");
    });
}

#[test]
fn answers_that_come_with_a_cancel_reach_the_model_as_not_answered() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let question = json!({"question": "Which?", "header": "Framework",
            "options": [{"label": "Jest", "value": "jest"}, {"label": "Vitest", "value": "vitest"}]});
        let server = FakeServer::start(vec![answer(&[call(
            "call_1",
            "ask_user",
            json!({"questions": [question]}),
        )])])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Answering::new(&thread, true);
        let ended = thread.turn(prompt(1, "ask me"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        assert_eq!(sink.results.borrow()["call_1"], "The user did not answer.");
        assert_eq!(server.seen().len(), 1);
    });
}

#[test]
fn calls_after_a_proposed_plan_in_the_same_answer_fail_without_running_or_asking() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[
            call("call_1", "propose_plan", json!({"plan": "# Plan"})),
            call("call_2", "bash", json!({"command": "touch ran"})),
            call("call_3", "ls", json!({})),
        ])])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread_with(&engine, &scratch, None, in_mode(Mode::Plan)).await;
        let sink = Answering::new(&thread, false);
        let ended = thread.turn(prompt(1, "plan it"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert_eq!(*sink.asked.borrow(), ["call_1"]);
        let seen = sink.seen.into_inner();
        for later in ["call_2", "call_3"] {
            assert!(!seen.contains(&Seen::Running(later.into())), "{seen:?}");
            assert_eq!(
                sink.results.borrow()[later],
                "The plan was proposed, so this call did not run."
            );
        }
        assert!(!scratch.file("ran").exists());
        assert_eq!(server.seen().len(), 1);
    });
}
