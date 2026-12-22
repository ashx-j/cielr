//! Random turns that break off, against the rule all of the recovery serves: the next model
//! request holds every kept message, every answer and every finished tool result exactly once,
//! in order, or the summary of a compaction that read it.
//!
//! Each step runs a turn with some rounds of calls that ends as `End` says, then a plain turn
//! whose request is checked, and cielR's log too. Compactions run in between, by request and
//! because an answer fills the context. `CIELR_RECOVERY_SEEDS=<from>..<to>` runs other threads
//! than the suite's, and a failure prints its seed and steps.

use std::mem;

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

/// The text of the summary number `n`.
fn summary(n: usize) -> String {
    format!("summary-{n}.")
}

/// Answers a summary request, so that the script holds only the turns' own answers.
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
}

/// One call of a turn: its texts are `command`, and `output` in the result.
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
        server.answer_first(summarize);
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
        }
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

    /// The turns' own model requests so far.
    fn requests(&self) -> usize {
        let requests = requests(&self.server);
        let own = requests.iter().filter(|request| !asks_for_summary(request));
        own.count()
    }

    /// Resumes the thread in a new cielR, without Claude Code's transcripts when these are `lost`.
    /// The old one is ended first when it still runs.
    async fn restart(&mut self, lost: bool) {
        let new = Cielr::start(&self.scratch, &self.server, &self.binary, None).await;
        let old = mem::replace(&mut self.cielr, new);
        if old.acp.child.id().is_some() {
            old.end().await;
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
        mem::replace(&mut self.cielr, new).end().await;
        let (id, session) = (self.id(), self.session.clone());
        self.cielr
            .acp
            .set_option(id, &session, "mode", "full")
            .await;
    }

    /// Kills Claude Code, and gives cielR the time to see it when no turn runs.
    async fn kill_claude(&self) {
        self.cielr.processes().into_iter().for_each(kill);
        tokio::time::sleep(Duration::from_millis(50)).await;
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
        ]);
        println!("  idle: {what}");
        match what {
            "kill Claude Code" => self.kill_claude().await,
            "restart cielR" => self.restart(false).await,
            "compact" => self.compact().await,
            "lose the transcripts" => self.restart(true).await,
            "fork" => self.fork().await,
            "another model" => {
                let model = self.random.pick(&["claude-opus-5-5", "claude-sonnet-5-5"]);
                let id = self.id();
                let session = self.session.clone();
                self.cielr
                    .acp
                    .set_option(id, &session, "model", model)
                    .await;
            }
            _ => {}
        }
    }

    /// `/compact`, during which Claude Code may be killed.
    async fn compact(&mut self) {
        let (id, session) = (self.id(), self.session.clone());
        let compact = prompt_request(id, &session, "/compact");
        self.cielr.acp.send(&[compact]).await;
        if self.random.below(3) == 0 {
            let delay = self.random.pick(&[1, 30, 100, 400]);
            println!("  killed after {delay} ms");
            tokio::time::sleep(Duration::from_millis(delay)).await;
            self.kill_claude().await;
        }
        let lines = self.cielr.acp.lines_until(answers(id)).await;
        let answer = lines.last().unwrap();
        println!("  {}", answer["error"]["message"]);
        self.since_full = 0;
    }

    /// The replies of a turn with these rounds of calls, and the calls.
    fn rounds(&mut self, count: usize, held: bool) -> (Vec<Reply>, Vec<Call>) {
        let mut calls = Vec::new();
        let mut replies = Vec::new();
        for round in 0..count {
            let parallel = 1 + self.random.below(3) as usize;
            let mut blocks = Vec::new();
            for index in 0..parallel {
                let n = self.id();
                let last = round + 1 == count && index + 1 == parallel;
                let (tool, command, input) = if last && held {
                    let command = format!("sleep 60; echo {n}c");
                    ("bash", format!("{n}c"), json!({"command": command}))
                } else if self.random.below(2) == 0 {
                    self.scratch
                        .write(&format!("work/{n}c"), &format!("out-{n}"));
                    ("read", format!("{n}c"), json!({"path": format!("{n}c")}))
                } else {
                    let command = format!("sleep 0.0{}; echo out-$(({n}))#{n}c", n % 9);
                    let command = command.replace('#', " #");
                    ("bash", format!("{n}c"), json!({"command": command}))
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

        let before = self.requests();
        let session = self.session.clone();
        let first = self.id();
        let mut prompts = vec![(first, format!("prompt-{first}."))];
        let prompt = prompt_request(first, &session, &prompts[0].1);
        self.cielr.acp.send(&[prompt]).await;
        let mut lines = Vec::new();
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
                    while self.requests() < before + count + 1 {
                        if started.elapsed() > SOON {
                            let read = self.cielr.acp.lines_until(answers(first)).await;
                            panic!("no request {}: {read:#?}", count + 1);
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            }
            tokio::time::sleep(delay).await;
            match end {
                End::Cancel => self.cielr.acp.send(&[cancel(&session)]).await,
                End::KillClaude => self.kill_claude().await,
                _ => {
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
        let killed = breaks && end == End::KillCielr;
        for (id, _) in &prompts {
            if !killed && !lines.iter().any(answers(*id)) {
                let read = self.cielr.acp.lines_until(answers(*id)).await;
                lines.extend(read);
            }
        }
        if killed {
            self.restart(false).await;
        }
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

    /// Checks the messages and calls in cielR's log, which stand in for a lost transcript.
    fn check_log(&self) {
        let log = format!("home/sessions/{}.jsonl", self.session);
        let log = fs::read_to_string(self.scratch.dir.join(log)).unwrap();
        let mut entries: Vec<Value> = Vec::new();
        let mut summary = Value::Null;
        for line in log.lines() {
            let mut entry: Value = serde_json::from_str(line).unwrap();
            if let Some(compaction) = entry.get_mut("compaction") {
                summary = compaction["info"]["summary"].take();
                entries = compaction["start"].as_array().unwrap().clone();
            } else {
                entries.push(entry);
            }
        }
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
        let lines = self.cielr.turn(id, &session, &prompt).await;
        assert_eq!(stop_reason(&lines), "end_turn");
        let request = requests(&self.server).pop().unwrap();
        self.order.extend([prompt.clone(), answer.clone()]);
        self.texts.push((prompt, Times::Exactly(1)));
        let mut wrong = Vec::new();
        let summarized = self.summarized(&request);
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
    for seed in seeds {
        with_claude(2, async |binary| {
            let mut thread = Thread::start(seed, &binary).await;
            println!("seed {seed}");
            thread.check().await;
            for step in 0..STEPS {
                println!("step {step}");
                thread.pause().await;
                thread.broken_turn().await;
                thread.check().await;
            }
            thread.cielr.end().await;
        });
    }
}
