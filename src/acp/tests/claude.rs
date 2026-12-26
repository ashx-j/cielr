//! Route `claude` as a process: `cielr acp --route claude` runs the installed Claude Code,
//! which talks to `model::testkit`'s fake server in place of Anthropic. Its config folder, with
//! a made-up sign-in, and its home are in the test's scratch folder, so nothing here reads or
//! writes the user's own.
//!
//! `CIELR_CLAUDE_PATH` names the real binary, not a wrapper. Unset, it is the target of
//! `~/.local/bin/claude`. A machine without Claude Code sets `CIELR_SKIP_CLAUDE_TESTS=1`.
//!
//! At most `AT_ONCE` Claude Code processes run at a time. Tests find them as the children of
//! their own `cielr`, never by name, and `Cielr::end` checks that none is left.

mod auto;
mod background;
mod commands;
mod compaction;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

use super::others::printed;
use super::*;
use crate::identity::{
    CLAUDE_CONFIG_DIR_ENV, CLAUDE_PATH_ENV, TEST_ANTHROPIC_URL_ENV, TEST_CLAUDE_WARM_ENV,
};
use crate::prompt::instructions::without_verbatim_prefix;
use crate::tools::test_support::os_pid;

mod faults;
mod forks;
mod mcp;
mod processes;
mod recovery;

use processes::{children, freeze, group, kill, runs};

const LIMIT: Duration = Duration::from_secs(90);
const AT_ONCE: usize = 3;
const SKIP_ENV: &str = "CIELR_SKIP_CLAUDE_TESTS";
/// How long a process may take to start or to be gone on a busy machine.
const SOON: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------------------------
// Running Claude Code
// ---------------------------------------------------------------------------------------------

/// The real Claude Code binary. `None` when the tests that need it are to be skipped.
fn binary() -> Option<PathBuf> {
    if std::env::var_os(SKIP_ENV).is_some_and(|skip| skip == "1") {
        return None;
    }
    let named = std::env::var_os(CLAUDE_PATH_ENV).filter(|path| !path.is_empty());
    let path = named.map(PathBuf::from).or_else(|| {
        let home = std::env::home_dir()?;
        let program = format!("claude{}", std::env::consts::EXE_SUFFIX);
        Some(home.join(".local/bin").join(program))
    });
    let found = path.and_then(|path| fs::canonicalize(path).ok());
    let found = found.map(without_verbatim_prefix);
    Some(found.unwrap_or_else(|| {
        panic!("these tests need Claude Code: set {CLAUDE_PATH_ENV}, or {SKIP_ENV}=1")
    }))
}

/// The Claude Code processes a test may run at once, given back when dropped.
struct Permits(usize);

static FREE: (Mutex<usize>, Condvar) = (Mutex::new(AT_ONCE), Condvar::new());

impl Permits {
    fn take(count: usize) -> Permits {
        let free = FREE.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut free = (FREE.1)
            .wait_while(free, |free| *free < count)
            .unwrap_or_else(PoisonError::into_inner);
        *free -= count;
        Permits(count)
    }
}

impl Drop for Permits {
    fn drop(&mut self) {
        *FREE.0.lock().unwrap_or_else(PoisonError::into_inner) += self.0;
        FREE.1.notify_all();
    }
}

/// Runs `test`, which has at most `processes` Claude Code processes at once, with the binary.
fn with_claude(processes: usize, test: impl AsyncFnOnce(PathBuf)) {
    if let Some(binary) = binary() {
        let _permits = Permits::take(processes);
        run(LIMIT, test(binary));
    }
}

/// Signs the scratch Claude Code in. It reads the file, cielR never does.
fn sign_in(scratch: &Scratch) {
    let expires = SystemTime::now() + Duration::from_secs(6 * 60 * 60);
    let expires = expires.duration_since(UNIX_EPOCH).unwrap().as_millis();
    let sign_in = json!({"claudeAiOauth": {
        "accessToken": "sk-ant-oat01-fake", "refreshToken": "sk-ant-ort01-fake",
        "expiresAt": expires as u64, "scopes": ["user:inference", "user:profile"],
        "subscriptionType": "max",
    }});
    scratch.write("claude/.credentials.json", &sign_in.to_string());
}

/// This test binary with the environment of a cielR whose Claude Code is `binary`.
fn command(scratch: &Scratch, server: &FakeServer, binary: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        // The tests may run under a Claude Code, whose variables must not get in.
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("TMPDIR", &scratch.dir)
        .envs(windows_env(scratch))
        .env(CLAUDE_PATH_ENV, binary)
        .env(CLAUDE_CONFIG_DIR_ENV, scratch.dir.join("claude"))
        .env(TEST_ANTHROPIC_URL_ENV, server.base_url());
    command
}

/// A running `cielr acp --route claude`.
struct Cielr {
    acp: Acp,
    binary: PathBuf,
}

impl Cielr {
    /// `warm` replaces the 2 minutes a warm process waits.
    async fn start(
        scratch: &Scratch,
        server: &FakeServer,
        binary: &Path,
        warm: Option<Duration>,
    ) -> Cielr {
        sign_in(scratch);
        let mut command = command(scratch, server, binary);
        if let Some(warm) = warm {
            command.env(TEST_CLAUDE_WARM_ENV, warm.as_millis().to_string());
        }
        let mut acp = Acp::launch(scratch, "claude", command).await;
        acp.compactions = true;
        Cielr {
            acp,
            binary: binary.to_owned(),
        }
    }

    /// The ids of this cielR's Claude Code processes.
    fn processes(&self) -> Vec<u32> {
        children(self.acp.child.id().expect("cielr runs"), &self.binary)
    }

    /// The id of its only Claude Code process.
    fn process(&self) -> u32 {
        let ids = self.processes();
        assert_eq!(ids.len(), 1, "{ids:?}");
        ids[0]
    }

    /// Waits until `count` Claude Code processes run, and returns how long it took.
    async fn wait_for(&self, count: usize, limit: Duration) -> Duration {
        let started = Instant::now();
        loop {
            let ids = self.processes();
            if ids.len() == count {
                return started.elapsed();
            }
            assert!(started.elapsed() < limit, "{ids:?}, not {count}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Runs a turn of `text` and returns its lines, the prompt's answer last.
    async fn turn(&mut self, id: u64, session: &str, text: &str) -> Vec<Value> {
        self.acp.send(&[prompt_request(id, session, text)]).await;
        self.acp.lines_until(answers(id)).await
    }

    /// Closes stdin and checks that cielR is gone, with its Claude Code processes and all they
    /// started.
    async fn end(self) {
        let rest = self.rest().await;
        assert!(rest.is_empty(), "lines after the exchange: {rest:?}");
    }

    /// `end`, for a thread that may start turns by itself. Returns the lines not read before.
    async fn rest(self) -> Vec<String> {
        let claude = self.processes();
        let mut ids: Vec<u32> = claude.iter().copied().flat_map(group).collect();
        let rest = self.acp.rest().await;
        if cfg!(unix) {
            ids.extend(claude.into_iter().flat_map(group));
        }
        for id in ids {
            wait_until_gone(id).await;
        }
        rest
    }
}

/// What a program needs to run on Windows, with the user's folders in `scratch`.
fn windows_env(scratch: &Scratch) -> Vec<(&'static str, std::ffi::OsString)> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let machine = [
        "SYSTEMROOT",
        "SYSTEMDRIVE",
        "COMSPEC",
        "PATHEXT",
        "ProgramFiles",
    ];
    let kept = machine.map(|name| (name, std::env::var_os(name).unwrap_or_default()));
    let own = [
        ("APPDATA", "user/AppData/Roaming"),
        ("LOCALAPPDATA", "user/AppData/Local"),
        ("PROGRAMDATA", "user/ProgramData"),
        ("TEMP", "temp"),
        ("TMP", "temp"),
    ];
    let own = own.map(|(name, folder)| {
        let folder = scratch.dir.join(folder);
        fs::create_dir_all(&folder).unwrap();
        (name, folder.into_os_string())
    });
    kept.into_iter().chain(own).collect()
}

/// The kernel takes a moment to end a killed process.
async fn wait_until_gone(process: u32) {
    let started = Instant::now();
    while runs(process) {
        assert!(started.elapsed() < SOON, "{process} outlived cielr");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------------------------
// The fake model
// ---------------------------------------------------------------------------------------------

/// A message id no other answer has. Claude Code takes answers with the same id for one.
fn message_id() -> String {
    static LAST: AtomicUsize = AtomicUsize::new(0);
    format!("msg_{}", LAST.fetch_add(1, Ordering::Relaxed))
}

/// A streamed answer with these content blocks. It pauses before its end for `pause`.
fn answer(blocks: &[Value], stop_reason: &str, pause: Duration) -> Reply {
    answer_at(100, blocks, stop_reason, pause)
}

/// `answer` to a request that read `cached` tokens from the cache.
fn answer_at(cached: u64, blocks: &[Value], stop_reason: &str, pause: Duration) -> Reply {
    answer_ending(cached, blocks, json!({"stop_reason": stop_reason}), pause)
}

/// `answer_at` with this `delta` in its last `message_delta`.
fn answer_ending(cached: u64, blocks: &[Value], delta: Value, pause: Duration) -> Reply {
    let mut events = vec![json!({"type": "message_start", "message": {
        "id": message_id(), "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "content": [], "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 1,
        "cache_read_input_tokens": cached, "cache_creation_input_tokens": 5}}})];
    for (index, block) in blocks.iter().enumerate() {
        let (start, delta) = match block["type"].as_str() {
            Some("text") => (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": block["text"]}),
            ),
            _ => (
                json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}),
            ),
        };
        events.extend([
            json!({"type": "content_block_start", "index": index, "content_block": start}),
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
            json!({"type": "content_block_stop", "index": index}),
        ]);
    }
    let end = [
        json!({"type": "message_delta", "delta": delta, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ];
    let body = |events: &[Value]| {
        let events = events.iter().map(|event| {
            let kind = event["type"].as_str().unwrap();
            format!("event: {kind}\ndata: {event}\n\n")
        });
        Part::Bytes(events.collect::<String>().into_bytes())
    };
    Reply::Sse(vec![body(&events), Part::Delay(pause), body(&end)])
}

fn say(text: &str) -> Reply {
    say_slowly(text, Duration::ZERO)
}

fn say_slowly(text: &str, pause: Duration) -> Reply {
    answer(&[json!({"type": "text", "text": text})], "end_turn", pause)
}

/// An answer that calls cielR's tools: each call's id, tool and input.
fn call(calls: &[(&str, &str, Value)]) -> Reply {
    call_at(100, calls)
}

fn call_at(cached: u64, calls: &[(&str, &str, Value)]) -> Reply {
    let calls = calls.iter().map(|(id, tool, input)| {
        json!({"type": "tool_use", "id": id, "name": format!("mcp__cielr__{tool}"), "input": input})
    });
    let calls: Vec<Value> = calls.collect();
    answer_at(cached, &calls, "tool_use", Duration::ZERO)
}

/// A call of `bash` with id `toolu_1`.
fn bash(command: &str) -> Reply {
    call(&[("toolu_1", "bash", json!({"command": command}))])
}

/// The refusal of a request, in Anthropic's shape.
fn refuse(status: u16, kind: &str, message: &str, headers: &[(&str, &str)]) -> Reply {
    let body = json!({"type": "error", "error": {"type": kind, "message": message}});
    Reply::status(status, headers, &body.to_string())
}

/// The model requests the server got.
fn requests(server: &FakeServer) -> Vec<Value> {
    let seen = server.seen().into_iter();
    seen.filter(|seen| seen.method == "POST" && seen.path.starts_with("/v1/messages"))
        .map(|seen| serde_json::from_slice(&seen.body).unwrap())
        .collect()
}

/// Waits until the server got `count` model requests.
async fn wait_for_requests(server: &FakeServer, count: usize) {
    let started = Instant::now();
    while requests(server).len() < count {
        assert!(started.elapsed() < SOON, "no request {count}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// How often the messages of a model request hold `text`.
fn count(request: &Value, text: &str) -> usize {
    request["messages"].to_string().matches(text).count()
}

// ---------------------------------------------------------------------------------------------
// Reading cielR's lines
// ---------------------------------------------------------------------------------------------

/// The text of the model's answers in `lines`.
fn text(lines: &[Value]) -> String {
    let chunks = (lines.iter()).filter(|line| kind(line) == "agent_message_chunk");
    chunks
        .filter_map(|line| line["params"]["update"]["content"]["text"].as_str())
        .collect()
}

/// The statuses call `id` went through, from its `tool_call` on.
fn statuses<'l>(lines: &'l [Value], id: &str) -> Vec<&'l str> {
    let updates = lines.iter().map(|line| &line["params"]["update"]);
    updates
        .filter(|update| update["toolCallId"] == id)
        .filter_map(|update| update["status"].as_str())
        .collect()
}

/// Checks a turn's lines: every update and answer has the same turn id, and the last update,
/// and only that one, ends the turn. Returns the id.
fn turn_id(lines: &[Value]) -> &str {
    let metas: Vec<&Value> = (lines.iter())
        .filter(|line| line["method"] == "session/update")
        .map(|line| &line["params"]["_meta"]["cielr"])
        .collect();
    let id = &metas.last().expect("the turn has updates")["turnId"];
    let named = lines.iter().filter_map(|line| line.get("result"));
    let named = named.map(|result| &result["_meta"]["cielr"]);
    for meta in metas.iter().copied().chain(named) {
        assert_eq!(&meta["turnId"], id, "{lines:#?}");
    }
    let ends = metas.iter().filter(|meta| meta["turnEnd"] == true).count();
    assert_eq!((ends, &metas.last().unwrap()["turnEnd"]), (1, &json!(true)));
    id.as_str().unwrap()
}

/// The ids of the requests `lines` answer.
fn answered(lines: &[Value]) -> Vec<u64> {
    let answers = (lines.iter()).filter(|line| line.get("method").is_none());
    answers.map(|line| line["id"].as_u64().unwrap()).collect()
}

fn answers(id: u64) -> impl Fn(&Value) -> bool {
    move |line| line["id"] == id && line.get("method").is_none()
}

fn has_status(call: &str, status: &str) -> impl Fn(&Value) -> bool {
    move |line| {
        let update = &line["params"]["update"];
        update["toolCallId"] == call && update["status"] == status
    }
}

fn is_text(line: &Value) -> bool {
    kind(line) == "agent_message_chunk"
}

fn set_mode(id: u64, session: &str, mode: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "session/set_config_option",
        "params": {"sessionId": session, "configId": "mode", "value": mode}})
}

/// Whether a prompt's answer says the prompt is in the history.
fn kept(answer: &Value) -> bool {
    let meta = &answer["result"]["_meta"]["cielr"]["kept"];
    let data = &answer["error"]["data"]["kept"];
    meta.as_bool().or(data.as_bool()).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Turns
// ---------------------------------------------------------------------------------------------

#[test]
fn a_tool_turn_with_a_granted_permission_runs_to_its_end() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/AGENTS.md", "Answer in Dutch.");
        let write = json!({"path": "a.txt", "content": "hello\n"});
        let replies = vec![call(&[("toolu_1", "write", write)]), say("Written.")];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let prompt = prompt_request(1, &session, "Write a.txt.");
        cielr.acp.send(&[prompt]).await;
        let mut lines = cielr.acp.lines_until(asks_permission).await;
        let file = scratch.work().join("a.txt");
        assert!(!file.exists());
        let allow = permission_answer(lines.last().unwrap(), "allow_once");
        cielr.acp.send(&[allow]).await;
        lines.extend(cielr.acp.lines_until(answers(1)).await);

        assert_eq!(fs::read_to_string(file).unwrap(), "hello\n");
        assert_eq!(
            statuses(&lines, "toolu_1"),
            ["pending", "in_progress", "completed"]
        );
        let place = |wanted: &dyn Fn(&Value) -> bool| lines.iter().position(wanted).unwrap();
        let card = &lines[place(&|line| kind(line) == "tool_call")]["params"]["update"];
        assert_eq!(card["title"], "Write a.txt");
        let first_usage = place(&|line| kind(line) == "usage_update");
        assert!(first_usage < place(&has_status("toolu_1", "in_progress")));
        assert_eq!(text(&lines), "Written.");
        let turn = turn_id(&lines);
        let result = &lines.last().unwrap()["result"];
        assert_eq!(result["stopReason"], "end_turn");
        assert_eq!(
            result["_meta"]["cielr"],
            json!({"kept": true, "turnId": turn})
        );
        assert_eq!(
            result["usage"],
            json!({"totalTokens": 244, "inputTokens": 230, "cachedReadTokens": 200,
                "outputTokens": 14, "thoughtTokens": 0})
        );

        let requests = requests(&server);
        assert_eq!(requests.len(), 2);
        assert!((requests[0]["system"].to_string()).contains("Answer in Dutch."));
        assert_eq!(count(&requests[0], "Write a.txt."), 1);
        assert_eq!(count(&requests[1], "tool_result"), 1);
        cielr.end().await;
    });
}

#[test]
fn a_running_command_shows_the_end_of_its_output_to_another_client_only() {
    with_claude(1, async |binary| {
        let shown = "```\nlistening\n```";
        for (client, expected) in [("zed", &[shown][..]), ("t3-code", &[])] {
            let scratch = Scratch::new();
            let replies = vec![bash("echo listening; sleep 1.5"), say("Done.")];
            let server = FakeServer::start(replies).await;
            let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
            cielr.acp.client = client;
            let session = cielr.acp.new_session(&scratch).await;
            cielr.acp.set_option(1, &session, "mode", "full").await;
            let lines = cielr.turn(2, &session, "Run it.").await;
            assert_eq!(printed(&lines), expected, "{client}");
            cielr.end().await;
        }
    });
}

#[test]
fn a_rejected_write_asks_again_after_a_compaction_and_under_a_wider_allow() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let write = |id: &str, path: &str| {
            let input = json!({"path": path, "content": "hello\n"});
            call(&[(id, "write", input)])
        };
        let summary = say("<summary>\nNothing yet.\n</summary>");
        let replies = vec![write("toolu_1", "a.txt"), say("Hm."), summary];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let prompt = prompt_request(1, &session, "Write a.txt.");
        cielr.acp.send(&[prompt]).await;
        let asked = cielr.acp.next_where(asks_permission).await;
        cielr
            .acp
            .send(&[permission_answer(&asked, "reject_once")])
            .await;
        cielr.acp.next_where(answers(1)).await;
        let lines = cielr.turn(2, &session, "/compact").await;
        assert!(lines.last().unwrap()["result"].is_object(), "{lines:#?}");
        cielr.end().await;

        server.script(vec![
            write("toolu_2", "b.txt"),
            write("toolu_3", "c.txt"),
            write("toolu_4", "a.txt"),
            say("Done."),
        ]);
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(3, &session).await;
        let prompt = prompt_request(4, &session, "Write all 3.");
        cielr.acp.send(&[prompt]).await;
        for call in ["toolu_2", "toolu_4"] {
            let asked = cielr.acp.next_where(asks_permission).await;
            assert_eq!(asked["params"]["toolCall"]["toolCallId"], call);
            let allow = permission_answer(&asked, "allow_always");
            cielr.acp.send(&[allow]).await;
        }
        cielr.acp.next_where(answers(4)).await;
        assert!(scratch.work().join("a.txt").exists());
        cielr.end().await;
    });
}

// `ls` can only be held by a FIFO.
#[cfg(unix)]
#[test]
fn two_read_only_calls_overlap() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        // `ls` reads the folder's ignore file, so a FIFO holds it. Claude Code scans the project
        // for files, and would take the release of a FIFO in there.
        for folder in ["a", "b"] {
            scratch.fifo(&format!("{folder}/.ignore"));
        }
        let calls = call(&[
            ("toolu_a", "ls", json!({"path": "../a"})),
            ("toolu_b", "ls", json!({"path": "../b"})),
        ]);
        let server = FakeServer::start(vec![calls, say("Empty.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let prompt = prompt_request(1, &session, "List both.");
        cielr.acp.send(&[prompt]).await;
        let started = std::cell::Cell::new(0);
        let both_run = |line: &Value| {
            let calls = ["toolu_a", "toolu_b"];
            let starts = calls
                .iter()
                .any(|call| has_status(call, "in_progress")(line));
            started.set(started.get() + u32::from(starts));
            started.get() == 2
        };
        cielr.acp.next_where(both_run).await;
        scratch.release("b/.ignore").await;
        let done = has_status("toolu_b", "completed");
        cielr.acp.next_where(done).await;
        scratch.release("a/.ignore").await;
        cielr.acp.next_where(answers(1)).await;
        cielr.end().await;
    });
}

#[test]
fn a_prompt_that_starts_with_clear_reaches_the_model_and_the_history_survives() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), say("What?")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Remember 4711.").await;
        let lines = cielr.turn(2, &session, "/clear").await;
        assert_eq!(text(&lines), "What?");
        let requests = requests(&server);
        assert_eq!(count(&requests[1], "Remember 4711."), 1);
        assert_eq!(count(&requests[1], "/clear"), 1);
        cielr.end().await;
    });
}

#[test]
fn a_long_result_reaches_the_model_whole() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        // 45 KB, which Claude Code would put in a file by its own limits.
        let lines = "seq -f '%04.0f-3f9a1c7e5b2d8046af13ce9b7d5820641e7c' 1 1000";
        let server = FakeServer::start(vec![bash(lines), say("Done.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "Count.").await;
        let request = &requests(&server)[1];
        for line in ["0001-3f9a", "0500-3f9a", "1000-3f9a"] {
            assert_eq!(count(request, line), 1, "{line}");
        }
        cielr.end().await;
    });
}

#[test]
fn questions_and_todo_lists_reach_the_client() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let ask = json!({"questions": [question("Color", &["red", "blue"], false, false)]});
        let todos = json!({"todos": [{"content": "Paint", "status": "in_progress"}]});
        let replies = vec![
            call(&[
                ("toolu_1", "ask_user", ask),
                ("toolu_2", "todo_write", todos),
            ]),
            say("Painting."),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let prompt = prompt_request(1, &session, "Paint it.");
        cielr.acp.send(&[prompt]).await;
        let asked = |line: &Value| line["method"] == "elicitation/create";
        let form = cielr.acp.next_where(asked).await;
        let content = json!({"action": "accept", "content": {"q1": "blue"}});
        let answer = json!({"jsonrpc": "2.0", "id": form["id"], "result": content});
        cielr.acp.send(&[answer]).await;
        let lines = cielr.acp.lines_until(answers(1)).await;
        let plan = lines.iter().find(|line| kind(line) == "plan").unwrap();
        let entry = &plan["params"]["update"]["entries"][0];
        assert_eq!(entry["content"], "Paint");
        assert_eq!(text(&lines), "Painting.");
        assert_eq!(
            count(&requests(&server)[1], "blue"),
            2,
            "the option and the answer"
        );
        cielr.end().await;
    });
}

#[test]
fn a_proposed_plan_ends_the_turn_and_the_thread_goes_on_from_it() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let write = json!({"path": "late.txt", "content": "x\n"});
        let server = FakeServer::start(vec![
            call(&[("toolu_1", "propose_plan", json!({"plan": "Check."}))]),
            call(&[
                ("toolu_2", "propose_plan", json!({"plan": "Check twice."})),
                ("toolu_3", "write", write),
            ]),
            say("Checked."),
            call(&[("toolu_4", "propose_plan", json!({"plan": "Check thrice."}))]),
            say("Resumed."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "plan").await;
        let lines = cielr.turn(2, &session, "Plan it.").await;
        assert_eq!(stop_reason(&lines), "end_turn");
        assert_eq!(statuses(&lines, "toolu_1").last(), Some(&"completed"));
        turn_id(&lines);
        let process = cielr.process();

        let prompt = prompt_request(3, &session, "Plan more.");
        cielr.acp.send(&[prompt]).await;
        let mut lines = (cielr.acp.lines_until(|line| kind(line) == "plan_update")).await;
        // The user accepts the plan as soon as it shows.
        cielr.acp.send(&[set_mode(4, &session, "full")]).await;
        lines.extend(cielr.acp.lines_until(answers(3)).await);
        assert_eq!(stop_reason(&lines), "end_turn");
        assert_eq!(statuses(&lines, "toolu_3"), ["pending", "failed"]);
        assert!(!scratch.work().join("late.txt").exists());

        let lines = cielr.turn(5, &session, "Do it.").await;
        assert_eq!(text(&lines), "Checked.");
        assert_eq!(cielr.process(), process);
        cielr.acp.set_option(6, &session, "mode", "plan").await;
        cielr.turn(7, &session, "Plan again.").await;
        cielr.end().await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(8, &session).await;
        let lines = cielr.turn(9, &session, "Go on.").await;
        assert_eq!(text(&lines), "Resumed.");
        cielr.end().await;
        let requests = requests(&server);
        assert_eq!(requests.len(), 5);
        let cached: Vec<Value> = requests.iter().cloned().map(as_cached).collect();
        for pair in cached.windows(2) {
            assert_extends(&pair[0], &pair[1]);
        }
        let last = &requests[2];
        assert_eq!(count(last, "The plan is shown to the user."), 2);
        assert_eq!(
            count(last, "The plan was proposed, so this call did not run."),
            1
        );
        assert_eq!(count(last, "interrupted by user"), 0);
    });
}

#[test]
fn a_steer_that_waits_when_a_plan_is_proposed_keeps_the_turn_going() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.fifo("holds/test");
        let plan = call(&[
            ("toolu_1", "bash", json!({"command": "cargo test"})),
            ("toolu_2", "propose_plan", json!({"plan": "Check."})),
            ("toolu_3", "todo_write", json!({"todos": []})),
        ]);
        let todos = call(&[("toolu_4", "todo_write", json!({"todos": []}))]);
        let server = FakeServer::start(vec![plan, todos, say("Changed.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "plan").await;
        let prompt = prompt_request(2, &session, "Plan it.");
        cielr.acp.send(&[prompt]).await;
        let asked = cielr.acp.next_where(asks_permission).await;
        let allow = permission_answer(&asked, "allow_once");
        let steer = prompt_request(3, &session, "Also the docs.");
        cielr.acp.send(&[allow, steer]).await;
        let running = has_status("toolu_1", "in_progress");
        cielr.acp.lines_until(running).await;
        scratch.release("holds/test").await;
        let lines = cielr.acp.lines_until(answers(3)).await;
        cielr.end().await;

        assert_eq!(statuses(&lines, "toolu_3").last(), Some(&"failed"));
        assert_eq!(statuses(&lines, "toolu_4").last(), Some(&"completed"));
        assert_eq!(text(&lines), "Changed.");
        assert_eq!(count(&requests(&server)[1], "Also the docs."), 1);
    });
}

// ---------------------------------------------------------------------------------------------
// Steering and interrupting
// ---------------------------------------------------------------------------------------------

#[test]
fn a_steer_during_a_tool_call_reaches_the_next_request() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.fifo("holds/test");
        let server = FakeServer::start(vec![bash("cargo test"), say("Done.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        let prompt = prompt_request(2, &session, "Wait for it.");
        cielr.acp.send(&[prompt]).await;
        let running = has_status("toolu_1", "in_progress");
        let mut lines = cielr.acp.lines_until(running).await;
        let steer = prompt_request(3, &session, "Then stop.");
        cielr.acp.send(&[steer]).await;
        lines.extend(cielr.acp.lines_until(answers(2)).await);
        scratch.release("holds/test").await;
        lines.extend(cielr.acp.lines_until(answers(3)).await);

        assert_eq!(answered(&lines), [2, 3]);
        assert!(kept(lines.last().unwrap()));
        turn_id(&lines);
        let requests = requests(&server);
        assert_eq!(requests.len(), 2);
        assert_eq!(count(&requests[1], "Then stop."), 1);
        cielr.end().await;
    });
}

#[test]
fn a_steer_during_the_final_answer_continues_the_same_turn() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let slow = say_slowly("First.", Duration::from_secs(1));
        let server = FakeServer::start(vec![slow, say("Second.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        // The same text twice, so only the ids tell the two apart.
        let prompt = |id| prompt_request(id, &session, "Again.");
        cielr.acp.send(&[prompt(1)]).await;
        let mut lines = cielr.acp.lines_until(is_text).await;
        cielr.acp.send(&[prompt(2)]).await;
        lines.extend(cielr.acp.lines_until(answers(2)).await);

        assert_eq!(answered(&lines), [1, 2]);
        assert_eq!(text(&lines), "First.Second.");
        turn_id(&lines);
        let requests = requests(&server);
        assert_eq!(requests.len(), 2);
        assert_eq!(count(&requests[1], "Again."), 2);
        cielr.end().await;
    });
}

#[test]
fn two_steers_in_one_turn_are_each_answered_once() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.fifo("holds/test");
        let slow = say_slowly("First.", Duration::from_secs(1));
        let server = FakeServer::start(vec![bash("cargo test"), slow, say("Second.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        let prompt = prompt_request(2, &session, "Wait for it.");
        cielr.acp.send(&[prompt]).await;
        let running = has_status("toolu_1", "in_progress");
        let mut lines = cielr.acp.lines_until(running).await;
        let steer = prompt_request(3, &session, "Be brief.");
        cielr.acp.send(&[steer]).await;
        lines.extend(cielr.acp.lines_until(answers(2)).await);
        scratch.release("holds/test").await;
        lines.extend(cielr.acp.lines_until(is_text).await);
        let steer = prompt_request(4, &session, "And polite.");
        cielr.acp.send(&[steer]).await;
        lines.extend(cielr.acp.lines_until(answers(4)).await);

        assert_eq!(answered(&lines), [2, 3, 4]);
        assert!(
            lines
                .iter()
                .filter(|line| line.get("result").is_some())
                .all(kept)
        );
        turn_id(&lines);
        let requests = requests(&server);
        assert_eq!(requests.len(), 3);
        assert_eq!(count(&requests[2], "Be brief."), 1);
        assert_eq!(count(&requests[2], "And polite."), 1);
        cielr.end().await;
    });
}

#[test]
fn a_cancel_before_claude_code_took_the_prompt_up_ends_the_turn() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = (0..4).map(|_| say("Yes."));
        let server = FakeServer::start(replies.collect()).await;
        // An answer could come before the cancel.
        server.answer_first(|seen| {
            let body = String::from_utf8_lossy(&seen.last()?.body);
            (body.rfind("Cancelled ") > body.rfind("Go on.")).then_some(Reply::Hang)
        });
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Hello.").await;
        for (id, delay) in [(10, 0), (20, 2), (30, 10)] {
            let text = format!("Cancelled {id}.");
            let prompt = prompt_request(id, &session, &text);
            if delay == 0 {
                cielr.acp.send(&[prompt, cancel(&session)]).await;
            } else {
                cielr.acp.send(&[prompt]).await;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                cielr.acp.send(&[cancel(&session)]).await;
            }
            let answer = cielr.acp.next_where(answers(id)).await;
            assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
            let lines = cielr.turn(id + 1, &session, "Go on.").await;
            assert_eq!(stop_reason(&lines), "end_turn");
            let last = requests(&server).pop().unwrap();
            assert_eq!(
                count(&last, &text),
                usize::from(kept(&answer)),
                "{delay} ms"
            );
        }
        cielr.end().await;
    });
}

#[test]
fn a_cancel_while_another_process_holds_the_thread_is_no_busy_error() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lock = scratch.home().join(format!("sessions/{session}.lock"));
        let holder = fs::File::create(lock).unwrap();
        holder.lock().unwrap();
        let prompt = prompt_request(1, &session, "Never mind.");
        cielr.acp.send(&[prompt]).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        cielr.acp.send(&[cancel(&session)]).await;
        let answer = cielr.acp.next_where(answers(1)).await;
        assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
        assert!(!kept(&answer));
        drop(holder);
        let lines = cielr.turn(2, &session, "Hello.").await;
        assert_eq!(text(&lines), "Yes.");
        assert_eq!(count(&requests(&server)[0], "Never mind."), 0);
        cielr.end().await;
    });
}

fn stop_reason(lines: &[Value]) -> &str {
    let answer = lines.last().unwrap();
    (answer["result"]["stopReason"].as_str()).unwrap_or_else(|| panic!("{answer}"))
}

#[test]
fn an_interrupt_during_a_tool_call_stops_its_command() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![
            bash(&format!("echo {} > pid; sleep 60", os_pid("$$"))),
            say("Ok."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        let prompt = prompt_request(2, &session, "Sleep.");
        cielr.acp.send(&[prompt]).await;
        let file = scratch.work().join("pid");
        let command: u32 = loop {
            match fs::read_to_string(&file).unwrap_or_default().trim().parse() {
                Ok(id) => break id,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        cielr.acp.send(&[cancel(&session)]).await;
        let lines = cielr.acp.lines_until(answers(2)).await;
        assert!(!runs(command));
        assert_eq!(statuses(&lines, "toolu_1").last(), Some(&"failed"));
        assert_eq!(stop_reason(&lines), "cancelled");
        turn_id(&lines);
        let process = cielr.process();
        let lines = cielr.turn(3, &session, "Go on.").await;
        assert_eq!(text(&lines), "Ok.");
        assert_eq!(cielr.process(), process, "an interrupt keeps the process");
        cielr.end().await;
    });
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

#[test]
fn a_mode_changed_during_a_turn_survives_a_kill_right_after_its_answer() {
    with_claude(2, async |binary| {
        let scratch = Scratch::new();
        let slow = Duration::from_secs(60);
        let server = FakeServer::start(vec![say_slowly("One.", slow)]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        let prompt = prompt_request(2, &session, "Go.");
        cielr.acp.send(&[prompt]).await;
        wait_for_requests(&server, 1).await;
        cielr.acp.send(&[set_mode(3, &session, "plan")]).await;
        cielr.acp.lines_until(answers(3)).await;
        cielr.acp.child.kill().await.unwrap();

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        assert_eq!(mode_of(&cielr.acp.resume(4, &session).await), "plan");
        cielr.end().await;
    });
}

#[test]
fn a_thread_resumed_after_a_crash_has_a_size_with_what_the_crashed_turn_logged() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), bash("sleep 30")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.client = "zed";
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Hello.").await;
        let long = prompt_request(2, &session, &"x".repeat(40_000));
        cielr.acp.send(&[long]).await;
        cielr.acp.next_where(asks_permission).await;
        cielr.acp.child.kill().await.unwrap();

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.client = "zed";
        cielr.acp.resume(3, &session).await;
        let usage = cielr.acp.next_where(|line| kind(line) == "usage_update");
        let used = usage.await["params"]["update"]["used"].as_u64().unwrap();
        assert!((10_100..10_700).contains(&used), "{used}");
        cielr.end().await;
    });
}

#[test]
fn an_effort_change_keeps_the_process_and_a_model_change_restarts_it() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("1"), say("2"), say("3")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "One.").await;
        let first = cielr.process();
        let effort = "reasoningEffort";
        cielr.acp.set_option(2, &session, effort, "low").await;
        cielr.turn(3, &session, "Two.").await;
        assert_eq!(cielr.process(), first);
        let model = "claude-sonnet-5-5";
        cielr.acp.set_option(4, &session, "model", model).await;
        cielr.turn(5, &session, "Three.").await;
        assert_ne!(cielr.process(), first);
        let requests = requests(&server);
        let used = |index: usize| {
            let request = &requests[index];
            let effort = &request["output_config"]["effort"];
            (request["model"].as_str().unwrap(), effort.as_str().unwrap())
        };
        assert_eq!(used(0), ("claude-opus-5-5", "medium"));
        assert_eq!(used(1), ("claude-opus-5-5", "low"));
        assert_eq!(used(2), (model, "low"));
        assert_eq!(count(&requests[2], "One."), 1);
        cielr.end().await;
    });
}

// ---------------------------------------------------------------------------------------------
// Resuming, and Claude Code dying
// ---------------------------------------------------------------------------------------------

#[test]
fn a_resume_in_a_new_process_starts_claude_code_once_with_the_model_set_right_after() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), say("4711.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Remember 4711.").await;
        cielr.end().await;

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let answer = cielr.acp.resume(2, &session).await;
        assert!(answer.get("result").is_some(), "{answer}");
        let model = "claude-haiku-5-5";
        cielr.acp.set_option(3, &session, "model", model).await;
        let mut ids = BTreeSet::new();
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(1500) {
            ids.extend(cielr.processes());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cielr.turn(4, &session, "Which number?").await;
        ids.extend(cielr.processes());
        assert_eq!(ids.len(), 1, "started once: {ids:?}");
        let last = requests(&server).pop().unwrap();
        assert_eq!(last["model"], model);
        assert_eq!(count(&last, "Remember 4711."), 1);
        cielr.end().await;
    });
}

/// `value` as the provider's cache compares it: without the marks up to where it caches, one of
/// which also turns a message's text into a block.
fn as_cached(mut value: Value) -> Value {
    match &mut value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| *item = as_cached(item.take())),
        Value::Object(fields) => {
            fields.remove("cache_control");
            fields
                .values_mut()
                .for_each(|field| *field = as_cached(field.take()));
            if let Some(content @ Value::String(_)) = fields.get_mut("content") {
                *content = json!([{"type": "text", "text": content.take()}]);
            }
        }
        _ => {}
    }
    value
}

/// Checks that the provider's cache of request `before` serves the front of `after`.
fn assert_extends(before: &Value, after: &Value) {
    for part in ["system", "tools"] {
        assert_eq!(before[part], after[part]);
    }
    let messages = |request: &Value| request["messages"].as_array().unwrap().clone();
    let sent = messages(before);
    assert_eq!(messages(after)[..sent.len()], sent);
}

#[test]
fn a_resume_sends_what_the_last_request_of_the_earlier_process_did_so_the_cache_holds() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![say("Yes."), bash("echo hi"), say("Hi."), say("4711.")];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "Remember 4711.").await;
        cielr.turn(3, &session, "Say hi.").await;
        cielr.end().await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(4, &session).await;
        cielr.turn(5, &session, "Which number?").await;
        cielr.end().await;
        let requests = requests(&server).into_iter().map(as_cached);
        let [.., before, after] = &requests.collect::<Vec<_>>()[..] else {
            panic!("no 2 requests");
        };
        assert_extends(before, after);
    });
}

#[test]
fn a_turn_another_process_ran_reaches_the_model_after_a_mode_change_took_the_lock() {
    with_claude(2, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), say("Fine."), say("Both.")]).await;
        let mut first = Cielr::start(&scratch, &server, &binary, None).await;
        let session = first.acp.new_session(&scratch).await;
        first.turn(1, &session, "Remember 4711.").await;
        first.end().await;

        let mut waiting = Cielr::start(&scratch, &server, &binary, None).await;
        waiting.acp.resume(2, &session).await;
        // Claude Code starts ahead of the prompt and reads the transcript as it is now.
        waiting.wait_for(1, SOON).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut other = Cielr::start(&scratch, &server, &binary, None).await;
        other.acp.resume(3, &session).await;
        other.turn(4, &session, "Remember teal.").await;
        other.end().await;

        waiting.acp.set_option(5, &session, "mode", "full").await;
        waiting.turn(6, &session, "Which two?").await;
        let last = requests(&server).pop().unwrap();
        for prompt in ["Remember 4711.", "Remember teal.", "Which two?"] {
            assert_eq!(count(&last, prompt), 1, "{prompt}");
        }
        waiting.end().await;
    });
}

#[test]
fn a_new_session_starts_claude_code_at_its_first_prompt_and_a_close_stops_it() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Hi.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(cielr.processes().is_empty());
        cielr.turn(1, &session, "Hello.").await;
        let process = cielr.process();
        cielr.acp.close_session(2, &session).await;
        assert!(!runs(process));
        cielr.end().await;
    });
}

#[test]
fn claude_code_killed_while_a_new_thread_starts_fails_the_prompt_and_the_next_one_works() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), say("Yes.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let prompt = prompt_request(1, &session, "Hello.");
        cielr.acp.send(&[prompt]).await;
        cielr.wait_for(1, SOON).await;
        // A fast PC takes the prompt after 125 ms.
        tokio::time::sleep(Duration::from_millis(50)).await;
        kill(cielr.process());
        let answer = cielr.acp.next_where(answers(1)).await;
        assert_eq!(answer["error"]["data"]["class"], "claude_unavailable");
        assert!(!kept(&answer));
        let lines = cielr.turn(2, &session, "Again.").await;
        assert_eq!(text(&lines), "Yes.");
        cielr.end().await;
    });
}

#[test]
fn a_thread_whose_transcript_is_gone_goes_on_with_its_logged_messages() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = ["Noted.", "Long.", "4711.", "Yes."].map(say);
        let replies = [bash("echo hi")].into_iter().chain(replies).collect();
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "Remember 4711.").await;
        // Alone over what the recovered text may hold.
        let paste = "x".repeat(300 * 1024);
        cielr.turn(6, &session, &paste).await;
        cielr.end().await;
        fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(3, &session).await;
        let lines = cielr.turn(4, &session, "Which number?").await;
        assert_eq!(text(&lines), "4711.");
        cielr.turn(5, &session, "Sure?").await;
        let requests = requests(&server);
        for logged in ["Remember 4711.", "Noted.", "echo hi", "Which number?"] {
            assert_eq!(count(&requests[3], logged), 1, "{logged}");
            assert_eq!(count(&requests[4], logged), 1, "{logged}");
        }
        cielr.end().await;
    });
}

#[test]
fn failures_arrive_in_the_contracts_classes() {
    let limit = [
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour",
        ),
        ("anthropic-ratelimit-unified-reset", "1893456000"),
    ];
    let too_long = "prompt is too long: 250000 tokens > 200000 maximum";
    let cases: [(&str, bool, Value, &dyn Fn() -> Reply); 10] = [
        ("rate_limit", true, Value::Null, &|| {
            refuse(429, "rate_limit_error", "Slow down.", &[])
        }),
        ("overloaded", true, Value::Null, &|| {
            refuse(529, "overloaded_error", "Overloaded", &[])
        }),
        ("overloaded", true, Value::Null, &|| {
            refuse(500, "api_error", "Internal server error", &[])
        }),
        ("overloaded", true, Value::Null, &|| {
            refuse(502, "api_error", "Bad gateway", &[])
        }),
        ("overloaded", true, Value::Null, &|| {
            refuse(504, "timeout_error", "Timed out", &[])
        }),
        ("internal", false, Value::Null, &|| {
            refuse(400, "invalid_request_error", "No such field.", &[])
        }),
        ("internal", false, Value::Null, &|| {
            refuse(404, "not_found_error", "No such model.", &[])
        }),
        ("usage_limit", false, json!("2030-01-01T00:00:00Z"), &|| {
            refuse(429, "rate_limit_error", "Over the limit.", &limit)
        }),
        ("context_overflow", false, Value::Null, &|| {
            refuse(400, "invalid_request_error", too_long, &[])
        }),
        ("auth", false, Value::Null, &|| {
            refuse(401, "authentication_error", "The token expired.", &[])
        }),
    ];
    with_claude(1, async |binary| {
        for (class, retryable, reset_at, refusal) in cases {
            let scratch = Scratch::new();
            // Claude Code asks again after some refusals, whatever its retry setting.
            let replies = (0..10).map(|_| refusal());
            let server = FakeServer::start(replies.collect()).await;
            let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            let lines = cielr.turn(1, &session, "Go.").await;
            let data = &lines.last().unwrap()["error"]["data"];
            assert_eq!(data["class"], class, "{data}");
            assert_eq!(data["retryable"], retryable, "{data}");
            assert_eq!(data["resetAt"], reset_at, "{data}");
            cielr.end().await;
        }
    });
}

// ---------------------------------------------------------------------------------------------
// When the process runs
// ---------------------------------------------------------------------------------------------

#[test]
fn two_processes_stay_warm_the_third_goes_after_5_s_and_a_prewarm_starts_one() {
    with_claude(3, async |binary| {
        let scratch = Scratch::new();
        let replies = (0..4).map(|_| say("Yes."));
        let server = FakeServer::start(replies.collect()).await;
        let warm = Duration::from_secs(12);
        let mut cielr = Cielr::start(&scratch, &server, &binary, Some(warm)).await;
        let mut sessions = vec![cielr.acp.new_session(&scratch).await];
        for id in [1, 2] {
            let params = json!({"cwd": scratch.work(), "mcpServers": []});
            let new =
                json!({"jsonrpc": "2.0", "id": id, "method": "session/new", "params": params});
            cielr.acp.send(&[new]).await;
            let answer = cielr.acp.next_where(answers(id)).await;
            cielr.acp.next().await;
            sessions.push(answer["result"]["sessionId"].as_str().unwrap().to_owned());
        }
        for (id, session) in (10..).zip(&sessions) {
            cielr.turn(id, session, "Hello.").await;
        }
        let ended = Instant::now();
        assert_eq!(cielr.processes().len(), 3);
        cielr.wait_for(2, SOON).await;
        assert!(
            ended.elapsed() > Duration::from_millis(4500),
            "{:?}",
            ended.elapsed()
        );
        cielr.wait_for(0, warm).await;

        let prewarm = json!({"jsonrpc": "2.0", "method": "_cielr/prewarm",
            "params": {"sessionId": sessions[0]}});
        cielr.acp.send(&[prewarm]).await;
        cielr.wait_for(1, SOON).await;
        let process = cielr.process();
        cielr.turn(20, &sessions[0], "Hello again.").await;
        assert_eq!(cielr.process(), process);
        cielr.end().await;
    });
}
