//! Random turns that break off, against the rule all of the recovery serves: the next model
//! request holds every kept message, every answer and every finished tool result exactly once,
//! in order, or the summary of a compaction that read it.
//!
//! Each step runs a turn with some rounds of calls that ends as `End` says, then a plain turn
//! whose request is checked, and cielR's log too. Compactions run in between, by request and
//! because an answer fills the context, and a requested one can break off too. Some turns propose a
//! plan, and the mode may change during a turn: a restart brings back the mode cielR confirmed.
//!
//! Background commands run through all of it, and end at any moment. The model hears of each end
//! exactly once, by the next request after it at the latest.
//!
//! `CIELR_RECOVERY_SEEDS=<from>..<to>` runs other threads than the suite's, and a failure prints
//! its seed and steps.

use std::cell::Cell;
use std::mem;

use super::super::background::stop_request;
use super::compaction::asks_for_summary;
use super::*;
use crate::limits::COMPACTION_CEILING_TOKENS;
use crate::model::testkit::Seen;

const SEEDS_ENV: &str = "CIELR_RECOVERY_SEEDS";
const SEEDS: [u64; 2] = [20, 21];
const STEPS: usize = 9;

/// Claude Code writes its transcript up to 100 ms late, and this machine may be busy.
const WRITTEN: Duration = Duration::from_millis(400);

/// Claude Code gives up when compactions follow each other sooner, in model answers.
const BETWEEN_COMPACTIONS: usize = 5;

/// A context with room for a prompt of these tests, and none for a recovered thread.
const NEARLY_FULL: u64 = COMPACTION_CEILING_TOKENS - 60;

/// Records in a log that a debug build of cielR takes longer to read than Claude Code to exit.
const LONG_LOG: u64 = 400_000;

/// The text of the summary number `n`.
fn summary(n: usize) -> String {
    format!("summary-{n}.")
}

/// Whether nothing but a notice of cielR's asks for the answer: a background command that ended
/// started the turn.
fn is_wake(request: &Value) -> bool {
    let mut messages = request["messages"].as_array().into_iter().flatten();
    let last = messages.rfind(|message| message["role"] == "user");
    let blocks = last.and_then(|message| message["content"].as_array()?.last());
    let text = blocks.and_then(|block| block["text"].as_str());
    text.is_some_and(|text| text.trim_end().ends_with("</background_commands>"))
}

/// Answers a wake and a summary request, so that the script holds only the turns' own answers.
fn answer_others(seen: &[Seen]) -> Option<Reply> {
    let last = serde_json::from_slice(&seen.last()?.body).ok()?;
    if !asks_for_summary(&last) && is_wake(&last) {
        return Some(say_slowly("I see.", Duration::from_millis(100)));
    }
    summarize(seen)
}

fn summarize(seen: &[Seen]) -> Option<Reply> {
    let asks = |seen: &Seen| {
        let body = serde_json::from_slice(&seen.body);
        body.is_ok_and(|body| asks_for_summary(&body))
    };
    let (last, earlier) = seen.split_last()?;
    if !asks(last) {
        return None;
    }
    let n = earlier.iter().filter(|seen| asks(seen)).count();
    let text = format!("<summary>\n{}\n</summary>", summary(n));
    let pause = Duration::from_millis([0, 0, 100][n % 3]);
    Some(say_slowly(&text, pause))
}

/// SplitMix64.
struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % end
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Answer,
    /// The provider refuses the last request.
    Refusal,
    Cancel,
    KillClaude,
    KillCielr,
}

/// When the turn is broken off.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    /// After the prompt was sent.
    Start,
    /// While the last call runs.
    Call,
    /// While the model is silent after its last round.
    Request,
}

/// How often a request must hold a text.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Times {
    Exactly(usize),
    /// 0 or 1, and from then on what the next request showed.
    Unsure,
}

struct Thread {
    scratch: Scratch,
    server: FakeServer,
    binary: PathBuf,
    cielr: Cielr,
    session: String,
    random: Random,
    next: u64,
    /// The texts of the thread, in order.
    texts: Vec<(String, Times)>,
    /// Those only the transcript holds: what calls returned, and calls that may not have run.
    unlogged: Vec<String>,
    /// Those that stand in this order when a request holds them.
    order: Vec<String>,
    /// The model answers since one that filled the context.
    since_full: usize,
    /// How often a checked request told of a command that ended.
    told: usize,
    /// The mode cielR last confirmed, and one it was asked for since. The log holds one of them.
    modes: Vec<&'static str>,
}

/// One call of a turn: its texts are `command`, and `output` in the result. No hexadecimal id holds one by chance.
struct Call {
    id: String,
    command: String,
    output: String,
    /// The round it is in.
    round: usize,
}

impl Thread {
    async fn start(seed: u64, binary: &Path) -> Thread {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        server.answer_first(answer_others);
        let mut cielr = Cielr::start(&scratch, &server, binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        Thread {
            scratch,
            server,
            binary: binary.to_owned(),
            cielr,
            session,
            random: Random(seed),
            next: 1000,
            texts: Vec::new(),
            unlogged: Vec::new(),
            order: Vec::new(),
            since_full: 0,
            told: 0,
            modes: vec!["full"],
        }
    }

    async fn set_mode(&mut self, mode: &'static str) {
        let id = self.id();
        let set = set_mode(id, &self.session, mode);
        self.cielr.acp.send(&[set]).await;
        // A turn that a command started may still send its lines.
        let answer = self.cielr.acp.next_where(answers(id)).await;
        assert!(answer.get("result").is_some(), "{answer}");
        self.modes = vec![mode];
    }

    /// The tokens an answer says it read, sometimes as many as make Claude Code compact.
    fn cached(&mut self) -> u64 {
        self.since_full += 1;
        if self.since_full > BETWEEN_COMPACTIONS && self.random.below(4) == 0 {
            self.since_full = 0;
            let tokens = self.random.pick(&[COMPACTION_CEILING_TOKENS, NEARLY_FULL]);
            println!("  an answer fills the context to {tokens}");
            return tokens;
        }
        100
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The model requests of the turns that prompts started, so far.
    fn requests(&self) -> Vec<Value> {
        let mut requests = requests(&self.server);
        requests.retain(|request| !asks_for_summary(request) && !is_wake(request));
        requests
    }

    /// The records of cielR's log, from the last compaction on.
    fn log(&self) -> (Vec<Value>, Value) {
        let log = format!("home/sessions/{}.jsonl", self.session);
        let log = fs::read_to_string(self.scratch.dir.join(log)).unwrap();
        let mut entries: Vec<Value> = Vec::new();
        let mut summary = Value::Null;
        for line in log.lines() {
            // cielR may write the last one now.
            let Ok(mut entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(compaction) = entry.get_mut("compaction") {
                summary = compaction["info"]["summary"].take();
                entries = compaction["start"].as_array().unwrap().clone();
            } else {
                entries.push(entry);
            }
        }
        (entries, summary)
    }

    /// The background commands the log names, and those of them it holds an exit of.
    fn commands(&self) -> [Vec<String>; 2] {
        let entries = self.log().0;
        ["background_start", "background_exit"].map(|kind| {
            let ids = entries
                .iter()
                .filter_map(|entry| entry[kind]["commandId"].as_str());
            let mut ids: Vec<String> = ids.map(str::to_owned).collect();
            ids.sort();
            ids.dedup();
            ids
        })
    }

    /// `_cielr/background_stop` for a command that may run.
    async fn stop_command(&mut self) {
        let [started, ended] = self.commands();
        let Some(task) = started.into_iter().find(|id| !ended.contains(id)) else {
            return;
        };
        let id = self.id();
        let stop = stop_request(id, &self.session, &task);
        self.cielr.acp.send(&[stop]).await;
        let lines = self.cielr.acp.lines_until(answers(id)).await;
        println!("  {}", lines.last().unwrap());
    }

    /// Resumes the thread in a new cielR, without Claude Code's transcripts when these are `lost`.
    /// The old one is ended first when it still runs.
    async fn restart(&mut self, lost: bool) {
        let new = Cielr::start(&self.scratch, &self.server, &self.binary, None).await;
        let old = mem::replace(&mut self.cielr, new);
        if old.acp.child.id().is_some() {
            old.rest().await;
        }
        if lost {
            fs::remove_dir_all(self.scratch.dir.join("claude/projects")).unwrap();
            for (text, times) in &mut self.texts {
                if self.unlogged.contains(text) {
                    *times = Times::Unsure;
                }
            }
        }
        let id = self.id();
        let answer = self.cielr.acp.resume(id, &self.session).await;
        assert!(answer.get("result").is_some(), "{answer}");
        let mode = mode_of(&answer);
        assert!(self.modes.contains(&mode), "{mode}, not {:?}", self.modes);
        self.modes.retain(|held| *held == mode);
    }

    /// Goes on in a fork of the thread, in a new cielR.
    async fn fork(&mut self) {
        let mut new = Cielr::start(&self.scratch, &self.server, &self.binary, None).await;
        let work = self.scratch.work();
        let fork = new
            .acp
            .fork(&self.scratch, &self.session, &work, None)
            .await;
        self.session = fork["result"]["sessionId"].as_str().unwrap().to_owned();
        mem::replace(&mut self.cielr, new).rest().await;
        self.set_mode("full").await;
    }

    /// Kills Claude Code, and gives cielR the time to see it when no turn runs. A prompt before that fails.
    async fn kill_claude(&self) {
        self.cielr.processes().into_iter().for_each(kill);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    /// Something that may happen while the thread is idle.
    async fn pause(&mut self) {
        let what = self.random.pick(&[
            "nothing",
            "nothing",
            "kill Claude Code",
            "restart cielR",
            "another model",
            "compact",
            "compact",
            "lose the transcripts",
            "fork",
            "fork",
            "wait",
            "wait",
            "stop a command",
        ]);
        println!("  idle: {what}");
        match what {
            "kill Claude Code" => self.kill_claude().await,
            "restart cielR" => self.restart(false).await,
            "compact" => self.compact().await,
            "lose the transcripts" => self.restart(true).await,
            "fork" => self.fork().await,
            "wait" => self.wait_for_wake().await,
            "stop a command" => self.stop_command().await,
            "another model" => {
                let model = self.random.pick(&["claude-fable-5-2", "claude-haiku-5-5"]);
                let (id, session) = (self.id(), self.session.clone());
                // Not every version of Claude Code offers both, and then the model stays.
                let set = json!({"jsonrpc": "2.0", "id": id, "method": "session/set_config_option",
                    "params": {"sessionId": session, "configId": "model", "value": model}});
                self.cielr.acp.send(&[set]).await;
                self.cielr.acp.next_where(answers(id)).await;
            }
            _ => {}
        }
    }

    /// Starts a short command and waits for the turn its end starts. The mode may change in that turn,
    /// and it may break off.
    async fn wait_for_wake(&mut self) {
        let (id, session) = (self.id(), self.session.clone());
        let (call, prompt) = (format!("toolu_{id}"), format!("prompt-{id}."));
        let input = json!({"command": "sleep 0.7", "background": true});
        let started = call_at(self.cached(), &[(&call, "bash", input)]);
        self.server.script(vec![started, say("It runs.")]);
        self.cielr.turn(id, &session, &prompt).await;
        self.order.push(prompt.clone());
        self.texts.push((prompt, Times::Exactly(1)));
        let wakes = || requests(&self.server).iter().filter(|r| is_wake(r)).count();
        let (before, started) = (wakes(), Instant::now());
        while wakes() == before {
            // A compaction can take so long that the turn itself told of the end.
            if started.elapsed() > Duration::from_secs(3) {
                println!("  no wake");
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let ends = [End::Answer, End::KillClaude, End::Cancel, End::KillCielr];
        let end = self.random.pick(&ends);
        let delay = self.random.pick(&[0, 20, 90, 110, 300]);
        println!("  a wake, {end:?} after {delay} ms");
        let mut lines = Vec::new();
        let mut switch = None;
        if self.random.below(2) == 0 {
            switch = Some(self.switch("plan", &mut lines).await);
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        self.break_off(end, &mut lines).await;
        let killed = end == End::KillCielr;
        (self.finish(killed, std::iter::empty(), switch, &mut lines)).await;
    }

    async fn kill_cielr(&mut self) {
        let claude = self.cielr.processes();
        self.cielr.acp.child.kill().await.unwrap();
        for process in claude {
            wait_until_gone(process).await;
        }
        self.restart(false).await;
    }

    /// `/compact`, during which Claude Code may be killed.
    async fn compact(&mut self) {
        let (id, session) = (self.id(), self.session.clone());
        let compact = prompt_request(id, &session, "/compact");
        self.cielr.acp.send(&[compact]).await;
        let what = (self.random).pick(&["", "", "kill Claude Code", "cancel", "kill cielR"]);
        if !what.is_empty() {
            let delay = self.random.pick(&[1, 30, 100, 300, 500, 800]);
            println!("  {what} after {delay} ms");
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        match what {
            "kill Claude Code" => self.kill_claude().await,
            "cancel" => self.cielr.acp.send(&[cancel(&session)]).await,
            "kill cielR" => {
                self.kill_cielr().await;
                self.since_full = 0;
                return;
            }
            _ => {}
        }
        let lines = self.cielr.acp.lines_until(answers(id)).await;
        let states: Vec<&str> = (lines.iter())
            .filter(|line| kind(line) == "compaction_update")
            .filter_map(|line| line["params"]["update"]["status"].as_str())
            .collect();
        // A turn that a command started may compact by itself before.
        let whole = |states: &[&str]| matches!(states, ["in_progress", _]);
        assert!(states.chunks(2).all(whole), "{states:?}");
        let answer = lines.last().unwrap();
        println!("  {states:?} {}", answer["error"]["message"]);
        self.since_full = 0;
    }

    /// The replies of a turn with these rounds of calls, and the calls.
    fn rounds(&mut self, count: usize, held: bool) -> (Vec<Reply>, Vec<Call>) {
        let mut calls = Vec::new();
        let mut replies = Vec::new();
        for round in 0..count {
            let parallel = 1 + self.random.below(3) as usize;
            let mut blocks = Vec::new();
            if self.random.below(3) == 0 {
                let n = self.id();
                let time = self.random.pick(&["0", "0.1", "0.4", "1", "3", "300"]);
                let input = json!({"command": format!("sleep {time}"), "background": true});
                blocks.push((format!("toolu_{n}"), "bash", input));
            }
            for index in 0..parallel {
                let n = self.id();
                let last = round + 1 == count && index + 1 == parallel;
                let (tool, command, input) = if last && held {
                    let command = format!("sleep 60; echo {n}x");
                    ("bash", format!("{n}x"), json!({"command": command}))
                } else if self.random.below(2) == 0 {
                    self.scratch
                        .write(&format!("work/{n}x"), &format!("out-{n}"));
                    ("read", format!("{n}x"), json!({"path": format!("{n}x")}))
                } else {
                    let command = format!("sleep 0.0{}; echo out-$(({n}))#{n}x", n % 9);
                    let command = command.replace('#', " #");
                    ("bash", format!("{n}x"), json!({"command": command}))
                };
                let id = format!("toolu_{n}");
                blocks.push((id.clone(), tool, input));
                calls.push(Call {
                    id,
                    command,
                    output: format!("out-{n}"),
                    round,
                });
            }
            let blocks: Vec<(&str, &str, Value)> = (blocks.iter())
                .map(|(id, tool, input)| (id.as_str(), *tool, input.clone()))
                .collect();
            replies.push(call_at(self.cached(), &blocks));
        }
        (replies, calls)
    }

    /// A turn that ends as `End` says.
    async fn broken_turn(&mut self) {
        let end = self.random.pick(&[
            End::Answer,
            End::Refusal,
            End::Cancel,
            End::KillClaude,
            End::KillClaude,
            End::KillCielr,
        ]);
        let count = self.random.below(4) as usize;
        let mut at = self
            .random
            .pick(&[At::Start, At::Call, At::Request, At::Request]);
        if at == At::Call && count == 0 {
            at = At::Request;
        }
        let delay = Duration::from_millis(match at {
            At::Start => self.random.pick(&[0, 2, 10, 100, 400, 700]),
            _ => self.random.pick(&[0, 5, 30, 100, 500, 500]),
        });
        let breaks = matches!(end, End::Cancel | End::KillClaude | End::KillCielr);
        let steers = self.random.below(3) == 0;
        println!("  turn: {end:?} at {at:?} after {delay:?}, {count} rounds, steer {steers}");

        let (mut replies, calls) = self.rounds(count, breaks && at == At::Call);
        let answer = format!("answer-{}.", self.id());
        let late = format!("answer-{}.", self.id());
        match end {
            End::Refusal => replies.push(refuse(429, "rate_limit_error", "Slow down.", &[])),
            _ if breaks && at == At::Request => replies.push(Reply::Hang),
            _ => {
                let pause = Duration::from_millis(self.random.pick(&[0, 150]));
                let text = json!({"type": "text", "text": answer});
                replies.push(answer_at(self.cached(), &[text], "end_turn", pause));
            }
        }
        // For a steer that comes too late for the turn's last request.
        replies.push(say(&late));
        self.server.script(replies);

        let before = self.requests().len();
        let session = self.session.clone();
        let first = self.id();
        let mut prompts = vec![(first, format!("prompt-{first}."))];
        let prompt = prompt_request(first, &session, &prompts[0].1);
        self.cielr.acp.send(&[prompt]).await;
        let mut lines = Vec::new();
        let mut switch = None;
        if steers {
            tokio::time::sleep(Duration::from_millis(self.random.pick(&[1, 50, 400, 600]))).await;
            let id = self.id();
            prompts.push((id, format!("prompt-{id}.")));
            let steer = prompt_request(id, &session, &prompts[1].1);
            self.cielr.acp.send(&[steer]).await;
        }
        if breaks {
            match at {
                At::Start => {}
                At::Call => {
                    let held = &calls.last().unwrap().id;
                    let running = has_status(held, "in_progress");
                    let read = self.cielr.acp.lines_until(running).await;
                    lines.extend(read);
                }
                At::Request => {
                    let started = Instant::now();
                    while self.requests().len() < before + count + 1 {
                        if started.elapsed() > SOON {
                            let read = self.cielr.acp.lines_until(answers(first)).await;
                            panic!("no request {}: {read:#?}", count + 1);
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            }
            // No call that would ask starts from here on.
            if at != At::Start && self.random.below(2) == 0 {
                switch = Some(self.switch("plan", &mut lines).await);
            }
            tokio::time::sleep(delay).await;
            self.break_off(end, &mut lines).await;
        }
        let open = prompts.iter().map(|(id, _)| *id);
        (self.finish(breaks && end == End::KillCielr, open, switch, &mut lines)).await;
        let died = matches!(end, End::KillClaude | End::KillCielr);
        // A round that ended this shortly before the end may lack in the transcript, and so may
        // the finished calls of the round that was not.
        let written = |call: &Call| {
            !died
                || (at != At::Start
                    && delay > WRITTEN
                    && (at != At::Call || call.round + 1 < count))
        };
        self.order.push(prompts[0].1.clone());
        for round in 0..count {
            let first = calls.iter().find(|call| call.round == round).unwrap();
            self.order.push(first.command.clone());
        }
        self.order.push(answer.clone());
        for (id, text) in prompts {
            let answer = lines.iter().find(|line| answers(id)(line));
            let times = answer.map_or(Times::Unsure, |line| Times::Exactly(kept(line).into()));
            self.texts.push((text, times));
        }
        for call in calls {
            let done = lines.iter().any(has_status(&call.id, "completed"));
            let result = match done {
                true if written(&call) => Times::Exactly(1),
                _ => Times::Unsure,
            };
            let made = if done {
                Times::Exactly(1)
            } else {
                Times::Unsure
            };
            if !done {
                self.unlogged.push(call.command.clone());
            }
            self.unlogged.push(call.output.clone());
            self.texts.push((call.command, made));
            self.texts.push((call.output, result));
        }
        let shown = text(&lines);
        for answer in [answer, late] {
            let whole = shown.contains(&answer) && !died && end != End::Cancel;
            let times = if whole {
                Times::Exactly(1)
            } else {
                Times::Unsure
            };
            self.texts.push((answer, times));
        }
    }

    /// Asks for `mode` during a turn, and maybe waits for the answer. Returns the request's id.
    async fn switch(&mut self, mode: &'static str, lines: &mut Vec<Value>) -> u64 {
        let id = self.id();
        println!("  switch to {mode}");
        let set = set_mode(id, &self.session, mode);
        self.cielr.acp.send(&[set]).await;
        self.modes.push(mode);
        if self.random.below(2) == 0 {
            lines.extend(self.cielr.acp.lines_until(answers(id)).await);
        }
        id
    }

    async fn break_off(&mut self, end: End, lines: &mut Vec<Value>) {
        match end {
            End::Answer | End::Refusal => {}
            End::Cancel => self.cielr.acp.send(&[cancel(&self.session)]).await,
            End::KillClaude => self.kill_claude().await,
            End::KillCielr => {
                let claude = self.cielr.processes();
                self.cielr.acp.child.kill().await.unwrap();
                for process in claude {
                    wait_until_gone(process).await;
                }
                while let Ok(Some(line)) = self.cielr.acp.stdout.next_line().await {
                    // The last line can be cut.
                    lines.extend(serde_json::from_str::<Value>(&line));
                }
            }
        }
    }

    /// Reads the answers to the `prompts` and to the `switch` of the mode, or restarts a cielR that
    /// was `killed`. The mode is `full` after it.
    async fn finish(
        &mut self,
        killed: bool,
        prompts: impl Iterator<Item = u64>,
        switch: Option<u64>,
        lines: &mut Vec<Value>,
    ) {
        for id in prompts.chain(switch) {
            if !killed && !lines.iter().any(answers(id)) {
                lines.extend(self.cielr.acp.lines_until(answers(id)).await);
            }
        }
        if switch.is_some_and(|id| lines.iter().any(answers(id))) {
            self.modes.drain(..self.modes.len() - 1);
        }
        if killed {
            self.restart(false).await;
        }
        if self.modes != ["full"] {
            self.set_mode("full").await;
        }
    }

    /// A turn in mode `plan` that proposes one, and what may happen as soon as the user sees it.
    async fn plan_turn(&mut self) {
        let end = self.random.pick(&[
            End::Answer,
            End::Answer,
            End::Cancel,
            End::KillClaude,
            End::KillCielr,
        ]);
        let delay = Duration::from_millis(self.random.pick(&[0, 1, 3, 10, 40, 500]));
        let steers = self.random.below(3) == 0;
        println!("  plan: {end:?} after {delay:?}, steer {steers}");
        self.set_mode("plan").await;
        let (first, call, late) = (self.id(), self.id(), self.id());
        let (plan, late) = (format!("plan-{call}."), format!("answer-{late}."));
        let (call, beside) = (format!("toolu_{call}"), format!("toolu_{call}b"));
        let mut calls = vec![(&*call, "propose_plan", json!({"plan": plan}))];
        if self.random.below(2) == 0 {
            calls.push((&beside, "bash", json!({"command": "echo ran > beside"})));
        }
        let reply = call_at(self.cached(), &calls);
        self.server.script(vec![reply, say(&late)]);
        let before = self.requests().len();
        let session = self.session.clone();
        let mut prompts = vec![(first, format!("prompt-{first}."))];
        let prompt = prompt_request(first, &session, &prompts[0].1);
        self.cielr.acp.send(&[prompt]).await;
        let shown = |line: &Value| kind(line) == "plan_update";
        let mut lines = self.cielr.acp.lines_until(shown).await;
        let mut switch = None;
        if self.random.below(2) == 0 {
            switch = Some(self.switch("full", &mut lines).await);
        }
        if steers {
            let id = self.id();
            prompts.push((id, format!("prompt-{id}.")));
            let steer = prompt_request(id, &session, &prompts[1].1);
            self.cielr.acp.send(&[steer]).await;
        }
        tokio::time::sleep(delay).await;
        self.break_off(end, &mut lines).await;
        let open = prompts.iter().map(|(id, _)| *id);
        (self.finish(end == End::KillCielr, open, switch, &mut lines)).await;

        if end == End::Answer {
            let answer = lines.iter().find(|line| answers(first)(line)).unwrap();
            assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
            let turns = 1 + usize::from(steers);
            assert_eq!(self.requests().len(), before + turns, "{lines:#?}");
        }
        assert!(!self.scratch.work().join("beside").exists());
        self.order.extend([prompts[0].1.clone(), plan.clone()]);
        for (id, text) in prompts {
            let answer = lines.iter().find(|line| answers(id)(line));
            let times = answer.map_or(Times::Unsure, |line| Times::Exactly(kept(line).into()));
            self.texts.push((text, times));
        }
        self.texts.push((plan, Times::Exactly(1)));
        let whole = text(&lines).contains(&late) && end == End::Answer;
        let times = if whole {
            Times::Exactly(1)
        } else {
            Times::Unsure
        };
        self.texts.push((late, times));
    }

    /// Checks the messages and calls in cielR's log, which stand in for a lost transcript.
    fn check_log(&self) {
        let (mut entries, summary) = self.log();
        entries.retain(|entry| {
            let kinds = ["user", "assistant", "tool_call"];
            kinds.iter().any(|kind| entry.get(kind).is_some())
        });
        // `count` reads messages.
        let entries = json!({"messages": entries});
        let summarized = self.summarized(&json!({"messages": summary}));
        for (text, times) in &self.texts {
            if *times == Times::Exactly(1) && !self.unlogged.contains(text) {
                let found = count(&entries, text);
                let in_summary = summarized.iter().any(|request| count(request, text) > 0);
                assert!(
                    found == 1 || found == 0 && in_summary,
                    "{text} is {found} times in the log: {entries:#}"
                );
            }
        }
    }

    /// The summary requests whose summaries `request` holds, and those these hold in turn.
    fn summarized(&self, request: &Value) -> Vec<Value> {
        let requests = requests(&self.server).into_iter();
        let summaries: Vec<Value> = requests.filter(asks_for_summary).collect();
        let mut held: Vec<Value> = Vec::new();
        for (n, summarized) in summaries.into_iter().enumerate().rev() {
            let holds = |request: &Value| count(request, &summary(n)) > 0;
            if holds(request) || held.iter().any(holds) {
                held.push(summarized);
            }
        }
        held
    }

    /// Runs a plain turn and checks the texts its request holds.
    async fn check(&mut self) {
        let (id, answer) = (self.id(), self.id());
        let (prompt, answer) = (format!("prompt-{id}."), format!("answer-{answer}."));
        let text = json!({"type": "text", "text": answer});
        let reply = answer_at(self.cached(), &[text], "end_turn", Duration::ZERO);
        self.server.script(vec![reply]);
        let session = self.session.clone();
        let [started, ended] = self.commands();
        let lines = self.cielr.turn(id, &session, &prompt).await;
        assert_eq!(stop_reason(&lines), "end_turn");
        let request = self.requests().pop().unwrap();
        self.order.extend([prompt.clone(), answer.clone()]);
        self.texts.push((prompt, Times::Exactly(1)));
        let mut wrong = Vec::new();
        let summarized = self.summarized(&request);
        for id in &started {
            let notice = format!("Background command {id} ");
            let told = count(&request, &notice);
            let in_summary = summarized.iter().any(|request| count(request, &notice) > 0);
            if told > 1 || (told == 0 && ended.contains(id) && !in_summary) {
                wrong.push(format!("the end of command {id} is told {told} times"));
            }
            self.told += told;
        }
        for (text, times) in &mut self.texts {
            let found = count(&request, text);
            let in_summary = || summarized.iter().any(|request| count(request, text) > 0);
            match *times {
                _ if found > 1 => wrong.push(format!("{text}: {found}")),
                // A crash can bring the history from before the compaction back.
                _ if found == 0 && in_summary() => {}
                Times::Exactly(wanted) if found != wanted => {
                    wrong.push(format!("{text}: {found}, not {wanted}"));
                }
                _ => *times = Times::Exactly(found),
            }
        }
        let all = request["messages"].to_string();
        let place = |text: &String| all.find(text.as_str()).map(|at| (at, text.clone()));
        let places: Vec<(usize, String)> = self.order.iter().filter_map(place).collect();
        for pair in places.windows(2) {
            if pair[0].0 > pair[1].0 {
                wrong.push(format!("{} comes after {}", pair[0].1, pair[1].1));
            }
        }
        if count(&request, "internal error") > 0 {
            wrong.push("a call without its result".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}\n{:#}", request["messages"]);
        self.texts.push((answer, Times::Exactly(1)));
        self.check_log();
    }
}

#[test]
fn the_history_survives_random_crashes_and_cancels() {
    let seeds: Vec<u64> = match std::env::var(SEEDS_ENV) {
        Ok(range) => {
            let (from, to) = range.split_once("..").expect("<from>..<to>");
            (from.parse().unwrap()..to.parse().unwrap()).collect()
        }
        Err(_) => SEEDS.into(),
    };
    // Over all threads, since one may start no command. `None` without Claude Code.
    let told = Cell::new(None);
    for seed in seeds {
        with_claude(2, async |binary| {
            let mut thread = Thread::start(seed, &binary).await;
            println!("seed {seed}");
            thread.check().await;
            for step in 0..STEPS {
                println!("step {step}");
                thread.pause().await;
                match thread.random.below(3) {
                    0 => thread.plan_turn().await,
                    _ => thread.broken_turn().await,
                }
                thread.check().await;
            }
            // The commands that end by themselves have ended by then.
            tokio::time::sleep(Duration::from_secs(3)).await;
            thread.restart(false).await;
            thread.check().await;
            let [started, ended] = thread.commands();
            assert!(started.iter().all(|id| ended.contains(id)));
            let commands = started.len();
            println!(
                "{} ends in checked requests, {commands} commands in the log",
                thread.told
            );
            told.set(Some(told.get().unwrap_or(0) + thread.told));
            thread.cielr.rest().await;
        });
    }
    assert_ne!(told.get(), Some(0));
}

/// The transcript of the newest Claude Code session.
fn transcript(scratch: &Scratch) -> PathBuf {
    let projects = fs::read_dir(scratch.dir.join("claude/projects")).unwrap();
    let files = projects.flat_map(|project| fs::read_dir(project.unwrap().path()).unwrap());
    let files = files.map(|file| file.unwrap().path());
    let files = files.filter(|file| file.extension().is_some_and(|end| end == "jsonl"));
    let changed = |file: &PathBuf| fs::metadata(file).unwrap().modified().unwrap();
    files.max_by_key(changed).unwrap()
}

/// Makes the transcript what a kill right after the start of the bash call `call` leaves: the
/// call's `call-started` line without its message, and without the lines `lost` names.
fn cut_at_the_start_of(call: &str, lost: &[&str], scratch: &Scratch) {
    let file = transcript(scratch);
    let text = fs::read_to_string(&file).unwrap();
    let mut rows: Vec<Value> = (text.lines())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let holds = |row: &Value, text: &str| row["message"].to_string().contains(text);
    let is_user = |row: &&Value| row["type"] == "user";
    let result = |row: &&Value| is_user(row) && holds(row, "tool_result");
    let last = rows.iter().rfind(result).unwrap()["uuid"].clone();
    let prompt = rows
        .iter()
        .rfind(|row| is_user(row) && !result(row))
        .unwrap();
    let started = json!({"type": "call-started", "sessionId": prompt["sessionId"],
        "timestamp": prompt["timestamp"], "toolUseId": call, "name": "mcp__cielr__bash",
        "input": {"command": "sleep 60"}, "promptUuid": prompt["uuid"], "lastRowUuid": last});
    rows.retain(|row| {
        let gone = |text: &&str| row["uuid"].is_string() && holds(row, text);
        row["toolUseId"] != call && !gone(&call) && !lost.iter().any(gone)
    });
    rows.push(started);
    let lines: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(file, lines).unwrap();
}

/// Kills Claude Code during the turn's third round, cuts its transcript there without the lines
/// `lost` names, and returns the next request. With `full` the second answer fills the context.
async fn after_a_cut(binary: &Path, full: bool, lost: &[&str]) -> Value {
    let scratch = Scratch::new();
    let bash = |cached: u64, id: &str, command: &str| {
        call_at(cached, &[(id, "bash", json!({"command": command}))])
    };
    let second = if full { COMPACTION_CEILING_TOKENS } else { 0 };
    let replies = vec![
        say("Noted."),
        bash(0, "toolu_1", "echo first"),
        bash(second, "toolu_2", "echo second"),
        bash(0, "toolu_3", "echo third"),
        bash(0, "toolu_4", "sleep 60"),
        say("Done."),
    ];
    let server = FakeServer::start(replies).await;
    server.answer_first(summarize);
    let mut cielr = Cielr::start(&scratch, &server, binary, None).await;
    let session = cielr.acp.new_session(&scratch).await;
    cielr.acp.set_option(1, &session, "mode", "full").await;
    cielr.turn(2, &session, "One.").await;
    let prompt = prompt_request(3, &session, "Two.");
    cielr.acp.send(&[prompt]).await;
    let running = has_status("toolu_4", "in_progress");
    cielr.acp.lines_until(running).await;
    // Longer than Claude Code takes to write its lines.
    tokio::time::sleep(WRITTEN).await;
    kill(cielr.process());
    cielr.acp.next_where(answers(3)).await;
    cut_at_the_start_of("toolu_4", lost, &scratch);
    cielr.turn(4, &session, "Three.").await;
    let last = requests(&server).pop().unwrap();
    cielr.end().await;
    last
}

/// Checks that `request` holds each of `texts` once, in this order.
fn assert_in_order(request: &Value, texts: &[&str]) {
    let all = request["messages"].to_string();
    let places = texts.iter().map(|text| {
        assert_eq!(count(request, text), 1, "{text}: {all}");
        all.find(text)
    });
    let places: Vec<_> = places.collect();
    assert!(places.is_sorted(), "{places:?}: {all}");
}

#[test]
fn a_call_claude_code_only_noted_the_start_of_reaches_the_model_once() {
    with_claude(1, async |binary| {
        // The fork starts one round earlier, so the results before it stay.
        let request = after_a_cut(&binary, false, &[]).await;
        let calls = ["echo first", "echo second", "echo third", "sleep 60"];
        assert_in_order(&request, &[&["Two."], &calls[..], &["Three."]].concat());
        assert_eq!(count(&request, "The end of this thread was lost"), 1);
        assert_eq!(count(&request, "toolu_4"), 0);
        assert!(count(&request, "toolu_2") > 0);

        // Without the line before the call, only the end of the last turn is left.
        let request = after_a_cut(&binary, false, &["toolu_3"]).await;
        assert_in_order(&request, &[&["Noted.", "Two."], &calls[..]].concat());
        assert_eq!(count(&request, "The end of this thread was lost"), 1);
        assert_eq!(count(&request, "toolu_"), 0);

        // A compaction took that place too, so the thread goes on in a new session.
        let request = after_a_cut(&binary, true, &["toolu_3"]).await;
        assert_in_order(
            &request,
            &["summary-0.", "echo third", "sleep 60", "Three."],
        );
        assert_eq!(count(&request, "The history of this thread was lost"), 1);
        assert_eq!(count(&request, "toolu_"), 0);
    });
}

/// The next turn starts while cielR stops the idle Claude Code. It reads a log so long that the
/// record of a settled session comes after that.
#[test]
fn a_turn_that_starts_while_claude_code_stops_leaves_no_trace_when_it_dies() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![say("Alpha."), say("Beta."), Reply::Hang, say("Gamma.")];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First.").await;
        cielr.end().await;
        let log = scratch.dir.join(format!("home/sessions/{session}.jsonl"));
        let mut lines = fs::read_to_string(&log).unwrap();
        let last: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        let next = last["seq"].as_u64().unwrap() + 1;
        for seq in next..next + LONG_LOG {
            lines += &format!("{{\"seq\":{seq},\"config\":{{}}}}\n");
        }
        fs::write(&log, lines).unwrap();

        let warm = Duration::from_millis(500);
        let mut cielr = Cielr::start(&scratch, &server, &binary, Some(warm)).await;
        cielr.acp.resume(2, &session).await;
        cielr.turn(3, &session, "Second.").await;
        // The log's read takes some 160 ms, and the stop 30.
        tokio::time::sleep(warm - Duration::from_millis(150)).await;
        let prompt = prompt_request(4, &session, "Third.");
        cielr.acp.send(&[prompt]).await;
        wait_for_requests(&server, 3).await;
        // By then the transcript holds the prompt.
        tokio::time::sleep(WRITTEN).await;
        kill(cielr.process());
        let answer = cielr.acp.next_where(answers(4)).await;
        assert!(!kept(&answer));
        cielr.turn(5, &session, "Fourth.").await;
        let last = requests(&server).pop().unwrap();
        assert_in_order(&last, &["First.", "Alpha.", "Second.", "Beta.", "Fourth."]);
        assert_eq!(count(&last, "Third."), 0);
        cielr.end().await;
    });
}
