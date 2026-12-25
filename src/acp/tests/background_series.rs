//! Random series of prompts, steers, cancels, stops of a command, compactions, closes, kills, resumes and forks
//! while background commands end at random moments. The fake model starts, reads and stops them
//! and fails at random. After each step and at the end the rules of `reference/contract.md`,
//! "ACP: background commands", are checked:
//!
//! - no request holds 2 notices of one command, or a notice after a result that told of its end,
//! - the log says of each command once that the model was told, and at the end of all,
//! - each command gets 1 final update, and nothing it started is left,
//! - a stop of a command is answered after its final update,
//! - each prompt is answered once, each turn ends with 1 marker and sends nothing after it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::model::testkit::Seen;
use crate::tools::test_support::dead;

const SERIES: u64 = 8;
/// How each command of the fake model starts, before its number.
const START: &str = ": ";
const STEPS: usize = 30;
const SERIES_LIMIT: Duration = Duration::from_secs(60);

/// A SplitMix64 generator, so a seed always gives the same choices.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn percent(&mut self, chance: u64) -> bool {
        self.below(100) < chance
    }
}

/// The fake model, and what no request of its may hold.
struct Model {
    random: Random,
    replies: usize,
    commands: usize,
    /// Its last answer never ends, so only a cancel ends the turn.
    hangs: bool,
    /// It answers with text only and never fails.
    calm: bool,
    wrong: Vec<String>,
}

impl Model {
    fn answer(&mut self, seen: &Seen) -> Reply {
        self.replies += 1;
        self.hangs = false;
        let text = String::from_utf8_lossy(&seen.body).into_owned();
        if text.contains("You are a context summarization assistant.") {
            return text_reply("SUMMARY");
        }
        let body: Value = serde_json::from_str(&text).unwrap();
        self.check(body["input"].as_array().unwrap());
        if self.calm {
            return text_reply("Fine.");
        }
        let started =
            r#"{"type":"response.created","response":{"id":"resp","status":"in_progress"}}"#;
        let delta = r#"{"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Wo"}"#;
        match self.random.below(100) {
            0..4 => {
                let body = json!({"error": {"code": "usage_limit_reached"}});
                Reply::status(429, &[], &body.to_string())
            }
            4..7 => Reply::status(400, &[], r#"{"error":{"message":"Bad field."}}"#),
            7..11 => Reply::Sse(vec![Part::Bytes(sse_body(&[started, delta])), Part::Cut]),
            11..15 => {
                self.hangs = true;
                Reply::Sse(vec![Part::Bytes(sse_body(&[started])), Part::Hang])
            }
            15..19 => {
                self.hangs = true;
                Reply::Sse(vec![Part::Bytes(sse_body(&[started, delta])), Part::Hang])
            }
            // The turn ends with this answer's marker, then fails its call.
            19..24 => {
                let call = json!({"type": "response.output_item.done", "output_index": 0, "item":
                    {"type": "function_call", "id": "fc", "call_id": format!("cut_{}", self.replies),
                    "namespace": "cielr", "name": "ls", "arguments": "{}", "status": "completed"}});
                let end = json!({"type": "response.incomplete", "response": {"id": "resp",
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "usage": {"input_tokens": 10, "output_tokens": 1}}});
                Reply::sse(&[started, &call.to_string(), &end.to_string()])
            }
            24..62 => {
                let calls = 1 + self.random.below(3);
                let calls: Vec<Value> = (0..calls).map(|_| self.call(&text)).collect();
                calls_reply(self.replies, calls.into())
            }
            62..72 => after(
                Duration::from_millis(self.random.below(400)),
                text_reply("Slow."),
            ),
            _ => text_reply("Done."),
        }
    }

    fn call(&mut self, body: &str) -> Value {
        let tasks: Vec<&str> = started_tasks(body).collect();
        let picked = match tasks.len() {
            0 => None,
            count => Some(tasks[self.random.below(count as u64) as usize].to_owned()),
        };
        match (self.random.below(10), picked) {
            (0, Some(task)) => json!({"name": "bash_output", "arguments": {"taskId": task}}),
            (1..4, Some(task)) => json!({"name": "bash_stop", "arguments": {"taskId": task}}),
            (4, _) => json!({"name": "ls", "arguments": {}}),
            (5, _) => bash("sleep 0.05"),
            _ => self.command(),
        }
    }

    /// A command that writes its process ids to `pids/<n>` and ends by itself soon, or never.
    fn command(&mut self) -> Value {
        let n = self.commands;
        self.commands += 1;
        let mut script = format!("{START}{n}; echo {} >> ../pids/{n}; ", os_pid("$$"));
        if self.random.percent(50) {
            script.push_str(&format!(
                "sleep 300 & echo {} >> ../pids/{n}; ",
                os_pid("$!")
            ));
        }
        if self.random.percent(20) {
            script.push_str("head -c 200000 /dev/zero | tr '\\0' 'x'; ");
        }
        let time = match self.random.percent(25) {
            true => "300".to_owned(),
            false => format!("0.{:03}", self.random.below(700)),
        };
        script.push_str(&format!("sleep {time}; exit {}", self.random.below(2)));
        json!({"name": "bash", "arguments": {"command": script, "background": true}})
    }

    /// Notes a command that a request tells of twice.
    fn check(&mut self, input: &[Value]) {
        let mut told: HashSet<&str> = HashSet::new();
        let mut asked: HashMap<&str, String> = HashMap::new();
        for item in input {
            let call_id = item["call_id"].as_str().unwrap_or_default();
            if let Some(arguments) = item["arguments"].as_str()
                && let Ok(arguments) = serde_json::from_str::<Value>(arguments)
                && let Some(task) = arguments["taskId"].as_str()
            {
                asked.insert(call_id, task.to_owned());
            }
            if let Some(text) = item["content"][0]["text"].as_str()
                && text.starts_with("<background_commands>")
            {
                for id in text.split("\nBackground command ").skip(1) {
                    if !told.insert(&id[..8]) {
                        self.wrong.push(format!("{} was told twice", &id[..8]));
                    }
                }
            }
            if let (Some(task), Some(output)) = (asked.get(call_id), item["output"].as_str())
                && ["[The command ", "Stopped.", "It was no longer running"]
                    .iter()
                    .any(|says| output.contains(says))
                && let Some(task) = started_task(input, task)
            {
                told.insert(task);
            }
        }
    }
}

/// `task` as the request's own text holds it, when it holds its start.
fn started_task<'i>(input: &'i [Value], task: &str) -> Option<&'i str> {
    let outputs = input.iter().filter_map(|item| item["output"].as_str());
    outputs.flat_map(started_tasks).find(|id| *id == task)
}

/// How often each thing the series are about happened, so the test cannot pass without them.
#[derive(Default, Debug)]
struct Coverage {
    wakes: usize,
    notices: usize,
    stops: usize,
    kills: usize,
    forks: usize,
    compactions: usize,
    cancels: usize,
    user_stops: usize,
}

/// The client's side of one cielR process: what it still waits for.
struct Client {
    acp: Acp,
    session: String,
    next_id: u64,
    /// The prompts not answered yet.
    open: HashSet<u64>,
    /// The commands the user stopped, by request, until each is answered.
    stopping: HashMap<u64, String>,
    /// The turns that sent an update and no marker yet, and those that ended.
    turns: HashSet<String>,
    ended: HashSet<String>,
    /// The turns a prompt's answer named.
    prompted: HashSet<String>,
    /// The command number of each `bash` call, and of each running background command.
    calls: HashMap<String, usize>,
    running: HashMap<String, usize>,
}

impl Client {
    fn new(acp: Acp, session: String) -> Client {
        Client {
            acp,
            session,
            next_id: 100,
            open: HashSet::new(),
            stopping: HashMap::new(),
            turns: HashSet::new(),
            ended: HashSet::new(),
            prompted: HashSet::new(),
            calls: HashMap::new(),
            running: HashMap::new(),
        }
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    async fn prompt(&mut self, text: &str) {
        let id = self.id();
        self.open.insert(id);
        let request = prompt_request(id, &self.session, text);
        self.acp.send(&[request]).await;
    }

    async fn cancel(&mut self) {
        self.acp.send(&[cancel(&self.session)]).await;
    }

    /// Stops one of the commands that run. Returns whether there is one.
    async fn stop_command(&mut self, random: &mut Random) -> bool {
        let mut tasks: Vec<String> = self.running.keys().cloned().collect();
        tasks.sort();
        if tasks.is_empty() {
            return false;
        }
        let task = tasks.swap_remove(random.below(tasks.len() as u64) as usize);
        let id = self.id();
        let request = json!({"jsonrpc": "2.0", "id": id, "method": "_cielr/background_stop",
            "params": {"sessionId": self.session, "taskId": task}});
        self.stopping.insert(id, task);
        self.acp.send(&[request]).await;
        true
    }

    /// Reads a line that comes within `wait`, and checks it.
    async fn read(&mut self, wait: Duration, scratch: &Scratch) -> Option<Value> {
        let line = tokio::time::timeout(wait, self.acp.stdout.next_line()).await;
        let line = line.ok()?.unwrap().expect("cielR's stdout is open");
        let line: Value = serde_json::from_str(&line).unwrap();
        self.take(&line, scratch).await;
        Some(line)
    }

    async fn take(&mut self, line: &Value, scratch: &Scratch) {
        if let Some(id) = line["id"].as_u64() {
            self.open.remove(&id);
            if let Some(task) = self.stopping.remove(&id) {
                assert!(!self.running.contains_key(&task), "{task} runs: {line}");
                // It may have ended by itself before the stop came.
                let answered = line["result"] == json!({}) || line["error"]["code"] == -32602;
                assert!(answered, "{line}");
            }
            let meta = [&line["result"]["_meta"]["cielr"], &line["error"]["data"]];
            let turns = meta.iter().filter_map(|meta| meta["turnId"].as_str());
            self.prompted.extend(turns.map(str::to_owned));
            return;
        }
        let update = &line["params"]["update"];
        let meta = &line["params"]["_meta"]["cielr"];
        if let Some(turn) = meta["turnId"].as_str() {
            assert!(!self.ended.contains(turn), "after its turn ended: {line}");
            match meta["turnEnd"] == true {
                true => {
                    self.turns.remove(turn);
                    self.ended.insert(turn.to_owned());
                }
                false => {
                    self.turns.insert(turn.to_owned());
                }
            }
        }
        let call = update["toolCallId"].as_str().unwrap_or_default();
        if let Some(command) = update["rawInput"]["command"].as_str()
            && let Some(rest) = command.strip_prefix(START)
        {
            let number = rest.split(';').next().unwrap().parse().unwrap();
            self.calls.insert(call.to_owned(), number);
        }
        let raw = &update["rawOutput"];
        let task = raw["taskId"].as_str().unwrap_or_default().to_owned();
        match raw["type"].as_str() {
            Some("background_started") => {
                let started = self.running.insert(task, self.calls[call]);
                assert!(started.is_none(), "started twice: {line}");
            }
            Some("background_exited") => {
                let number = self.running.remove(&task);
                let number = number.unwrap_or_else(|| panic!("no such command runs: {line}"));
                all_gone(scratch, number).await;
            }
            _ => {}
        }
    }

    /// Reads until no prompt is open and no turn runs. Cancels a turn whose request hangs.
    async fn settle(&mut self, model: &Mutex<Model>, scratch: &Scratch) {
        let started = Instant::now();
        while !(self.open.is_empty() && self.turns.is_empty() && self.stopping.is_empty()) {
            if self
                .read(Duration::from_millis(50), scratch)
                .await
                .is_some()
            {
                continue;
            }
            if model.lock().unwrap().hangs {
                self.cancel().await;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "a turn hangs: open {:?}, turns {:?}",
                self.open,
                self.turns
            );
        }
    }

    /// Reads what comes for `wait`.
    async fn drain(&mut self, wait: Duration, scratch: &Scratch) {
        let until = Instant::now() + wait;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            self.read(left, scratch).await;
        }
    }

    /// `session/close`, whose answer comes after every command's final update.
    async fn close(&mut self, scratch: &Scratch) {
        let id = self.id();
        self.open.insert(id);
        self.acp
            .send(&[
                json!({"jsonrpc": "2.0", "id": id, "method": "session/close",
            "params": {"sessionId": self.session}}),
            ])
            .await;
        while self.open.contains(&id) || !self.stopping.is_empty() {
            let line = self.read(LINE_WAIT, scratch).await;
            assert!(line.is_some(), "the close is not answered");
        }
        assert!(self.open.is_empty(), "prompts left open: {:?}", self.open);
        assert!(
            self.turns.is_empty(),
            "turns without a marker: {:?}",
            self.turns
        );
        assert!(
            self.running.is_empty(),
            "no final update: {:?}",
            self.running
        );
    }

    async fn set_full(&mut self) {
        let session = self.session.clone();
        self.acp.set_option(50, &session, "mode", "full").await;
    }

    /// Reads until the log says once of each command that ended, and of no other, that the model
    /// was told. The wake after an answer tells of a command that ended during it.
    async fn hear_all(&mut self, model: &Mutex<Model>, scratch: &Scratch, seed: u64) {
        let started = Instant::now();
        loop {
            // Before the lines, so they hold the final update of each command it says was told.
            let told = told(scratch, &self.session);
            self.drain(Duration::from_millis(50), scratch).await;
            self.settle(model, scratch).await;
            let wrong = (told.iter())
                .find(|(id, times)| **times != usize::from(!self.running.contains_key(*id)));
            let Some((id, times)) = wrong else {
                return;
            };
            assert!(
                started.elapsed() < LINE_WAIT,
                "seed {seed}: {id} was told {times} times"
            );
        }
    }

    /// The turns no prompt started.
    fn wakes(&self) -> usize {
        self.ended.difference(&self.prompted).count()
    }
}

fn pids(scratch: &Scratch, number: usize) -> Vec<u32> {
    let pids = fs::read_to_string(scratch.dir.join(format!("pids/{number}"))).unwrap_or_default();
    pids.lines().filter_map(|pid| pid.parse().ok()).collect()
}

/// Whether `pid` belongs to a process that started after `file` got its last pid. Windows gives a
/// pid to another process soon after its own one ended.
#[cfg(windows)]
fn reused(pid: u32, file: &Path) -> bool {
    let written = fs::metadata(file).unwrap().modified().unwrap();
    // 100 ns steps from 1601 to 1970.
    let written = written.duration_since(UNIX_EPOCH).unwrap().as_nanos() / 100;
    let written = written as u64 + 116_444_736_000_000_000;
    crate::tools::test_support::created(pid).is_none_or(|created| created > written)
}

#[cfg(unix)]
fn reused(_pid: u32, _file: &Path) -> bool {
    false
}

/// Waits until command `number` and everything it started are gone.
async fn all_gone(scratch: &Scratch, number: usize) {
    let started = Instant::now();
    let file = scratch.dir.join(format!("pids/{number}"));
    let left = |pid: &u32| !dead(*pid) && !reused(*pid, &file);
    while let Some(pid) = pids(scratch, number).into_iter().find(left) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{pid} of command {number} is left"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The lines of the session's log. A kill may leave a partial last one, which is left out.
fn log_lines(scratch: &Scratch, session: &str) -> Vec<Value> {
    let log = fs::read_to_string(scratch.home().join(format!("sessions/{session}.jsonl")));
    let lines = log.unwrap_or_default();
    (lines.lines())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The log's commands that ended, as the log or a final update says.
fn ended(scratch: &Scratch, client: &Client) -> Vec<String> {
    let lines = log_lines(scratch, &client.session);
    let logged: HashSet<&str> = (lines.iter())
        .filter_map(|line| line["background_exit"]["commandId"].as_str())
        .collect();
    (told(scratch, &client.session).into_keys())
        .filter(|id| logged.contains(id.as_str()) || !client.running.contains_key(id))
        .collect()
}

/// The log's commands, and how often it says of each that the model was told.
fn told(scratch: &Scratch, session: &str) -> HashMap<String, usize> {
    let mut told = HashMap::new();
    for line in log_lines(scratch, session) {
        if let Some(id) = line["background_start"]["commandId"].as_str() {
            told.entry(id.to_owned()).or_default();
        }
        if line["background_exit"]["told"] == true {
            let id = line["background_exit"]["commandId"].as_str().unwrap();
            *told.entry(id.to_owned()).or_default() += 1;
        }
    }
    told
}

/// SIGKILLs the process. Children of its commands may survive that, as `PLAN.md` says, so the
/// test ends them.
async fn kill(client: &mut Client, scratch: &Scratch) {
    client.acp.child.kill().await.unwrap();
    for entry in fs::read_dir(scratch.dir.join("pids")).unwrap() {
        let number = entry
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        #[cfg(unix)]
        for pid in pids(scratch, number)
            .iter()
            .skip(1)
            .filter(|pid| !dead(**pid))
        {
            // SAFETY: kill only sends a signal, to a process this test's command started.
            unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
        }
        all_gone(scratch, number).await;
    }
}

async fn resume(scratch: &Scratch, server: &FakeServer, session: &str) -> Client {
    let mut acp = Acp::start(scratch, server).await;
    let answer = acp.resume(60, session).await;
    assert!(answer.get("result").is_some(), "{answer}");
    let mut client = Client::new(acp, session.to_owned());
    client.set_full().await;
    client
}

async fn series(seed: u64) -> Coverage {
    let scratch = Scratch::new();
    fs::create_dir_all(scratch.dir.join("pids")).unwrap();
    let mut random = Random(seed);
    let mut coverage = Coverage::default();
    let model = Arc::new(Mutex::new(Model {
        random: Random(seed ^ 0xff),
        replies: 0,
        commands: 0,
        hangs: false,
        calm: false,
        wrong: Vec::new(),
    }));
    let answering = model.clone();
    let server = FakeServer::answering(move |seen| answering.lock().unwrap().answer(seen)).await;
    let mut acp = Acp::start(&scratch, &server).await;
    let session = acp.new_session(&scratch).await;
    let mut client = Client::new(acp, session);
    client.set_full().await;
    // The first turn is whole, so there is a thread to resume and fork.
    model.lock().unwrap().calm = true;
    client.prompt("Hello.").await;
    client.settle(&model, &scratch).await;
    model.lock().unwrap().calm = false;

    for step in 0..STEPS {
        match random.below(100) {
            0..40 => client.prompt(&format!("Prompt {step}.")).await,
            45..55 => {
                coverage.cancels += 1;
                client.cancel().await;
            }
            55..63 => {
                coverage.compactions += 1;
                client.prompt("/compact").await;
            }
            63..68 => {
                client.close(&scratch).await;
                coverage.wakes += client.wakes();
                client.acp.end().await;
                client = resume(&scratch, &server, &client.session).await;
            }
            68..75 => {
                coverage.kills += 1;
                coverage.wakes += client.wakes();
                kill(&mut client, &scratch).await;
                client = resume(&scratch, &server, &client.session).await;
            }
            75..79 => {
                coverage.forks += 1;
                let mut acp = Acp::start(&scratch, &server).await;
                let answer = acp
                    .fork(&scratch, &client.session, &scratch.work(), None)
                    .await;
                let fork = answer["result"]["sessionId"].as_str().unwrap().to_owned();
                client.close(&scratch).await;
                coverage.wakes += client.wakes();
                client.acp.end().await;
                client = Client::new(acp, fork);
                client.set_full().await;
            }
            // Long enough for a wake to start, if a command ended before.
            79..95 => {
                client.settle(&model, &scratch).await;
                let wait = Duration::from_millis(1100 + random.below(700));
                client.drain(wait, &scratch).await;
            }
            // 40..45 and 95..100.
            _ => {
                let stopped = client.stop_command(&mut random).await;
                coverage.user_stops += usize::from(stopped);
            }
        }
        let wait = Duration::from_millis(random.below(200));
        client.drain(wait, &scratch).await;
        let wrong = std::mem::take(&mut model.lock().unwrap().wrong);
        assert!(wrong.is_empty(), "seed {seed} step {step}: {wrong:?}");
        for (id, times) in told(&scratch, &client.session) {
            assert!(
                times <= 1,
                "seed {seed} step {step}: {id} was told {times} times"
            );
        }
    }

    // Most commands that can end by themselves have ended by the time of the last prompt.
    model.lock().unwrap().calm = true;
    client.settle(&model, &scratch).await;
    client.drain(Duration::from_secs(2), &scratch).await;
    client.settle(&model, &scratch).await;
    // It stays set after a kill, and `settle` would cancel this prompt if its request is slow.
    model.lock().unwrap().hangs = false;
    let ended = ended(&scratch, &client);
    client.prompt("And now?").await;
    client.settle(&model, &scratch).await;
    let counts = told(&scratch, &client.session);
    for id in ended {
        assert_eq!(counts[&id], 1, "seed {seed}: {id} ended before the prompt");
    }
    client.hear_all(&model, &scratch, seed).await;
    // The ones that never end are stopped by the close, and the resumed thread hears of them.
    client.close(&scratch).await;
    coverage.wakes += client.wakes();
    client.acp.end().await;
    let mut client = resume(&scratch, &server, &client.session).await;
    client.prompt("Still there?").await;
    client.settle(&model, &scratch).await;
    for (id, times) in told(&scratch, &client.session) {
        assert_eq!(times, 1, "seed {seed}: {id}");
    }
    client.close(&scratch).await;
    client.acp.end().await;
    let wrong = std::mem::take(&mut model.lock().unwrap().wrong);
    assert!(wrong.is_empty(), "seed {seed}: {wrong:?}");
    let bodies = model_bodies(&server);
    let holds = |text: &str| bodies.iter().filter(|body| body.contains(text)).count();
    coverage.notices = holds("<background_commands>");
    coverage.stops = holds("\"output\":\"Stopped.\"");
    coverage
}

/// The series wait far more than they work, so they run at once.
#[test]
fn random_series_tell_each_exit_once_and_leave_no_process_and_no_turn() {
    let first = std::env::var("CIELR_TEST_SEED").map_or(0, |seed| seed.parse().unwrap());
    let coverage: Vec<Coverage> = std::thread::scope(|scope| {
        let series: Vec<_> = (first..first + SERIES)
            .map(|seed| scope.spawn(move || run(SERIES_LIMIT, series(seed))))
            .collect();
        (series.into_iter())
            .map(|series| series.join().expect("the series passed"))
            .collect()
    });
    let sum = |count: fn(&Coverage) -> usize| coverage.iter().map(count).sum::<usize>();
    let least = [
        sum(|c| c.notices),
        sum(|c| c.stops),
        sum(|c| c.kills),
        sum(|c| c.forks),
        sum(|c| c.compactions),
        sum(|c| c.cancels),
    ];
    // The wait between wakes in a row leaves time for few of them.
    let wakes = sum(|c| c.wakes);
    // Few steps find a command that runs.
    let user_stops = sum(|c| c.user_stops);
    eprintln!("coverage {least:?}, {wakes} wakes, {user_stops} stops by the user");
    assert!(
        wakes > 0 && user_stops > 0 && least.iter().all(|count| *count >= 3),
        "{coverage:?}"
    );
}
