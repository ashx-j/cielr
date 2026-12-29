//! What a native thread does when its context does not fit, or looks as if it does not: the
//! rules of `Turn::make_room`, each on its own and then together over long random series.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::compaction::{
    Recorder, answer, compactions, log_path, overflow, say, summary_request, text_of,
};
use super::{
    Account, CREATED, Chunk, LIMIT, Scratch, call, done, engine, message, new_thread, prompt,
    settings, sse_body, turn,
};
use crate::acp::ErrorClass;
use crate::approvals;
use crate::engine::native::{Native, NativeThread};
use crate::engine::{
    CompactionState, Ended, Engine, Event, NewThread, Prompt, Stop, Thread, new_id,
};
use crate::model::testkit::{FakeServer, Reply, Seen, run};

const DELTA: &str =
    r#"{"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"x"}"#;

/// An answer whose connection breaks after its first words.
fn broken() -> Reply {
    let start = Chunk::Bytes(sse_body(&[CREATED, DELTA]));
    Reply::Sse(vec![start, Chunk::Cut])
}

fn refused() -> Reply {
    let refusal = json!({"type": "message", "id": "msg_1", "role": "assistant",
        "status": "completed", "content": [{"type": "refusal", "refusal": "No."}]});
    super::answer(&[refusal.to_string()])
}

fn rejected() -> Reply {
    let body = r#"{"error":{"code":"invalid_value","message":"no"}}"#;
    Reply::status(400, &[], body)
}

fn limited() -> Reply {
    Reply::status(
        429,
        &[],
        r#"{"error":{"code":"usage_limit_reached","message":"limit"}}"#,
    )
}

#[test]
fn an_unpaid_summary_waits_until_the_next_turn_even_after_an_overflow() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer("One.", 260_000),
            limited(),
            overflow(),
            answer("Summary.", 100),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Recorder::new(272_000);
        say(&thread, "one", &sink).await.unwrap();
        let failure = say(&thread, "two", &sink).await.unwrap_err();
        assert_eq!(failure.class, ErrorClass::ContextOverflow);
        assert_eq!(server.seen().len(), 3);
        thread.close().await.unwrap();
        let thread = engine.resume(thread.id(), settings(None)).await.unwrap();
        thread.compact(None, &sink).await.result.unwrap();
        assert_eq!(summary_request(&server, 1), summary_request(&server, 3));
    });
}

#[test]
fn the_smallest_overflow_of_each_model_still_compacts_first_after_resume() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer("One.", 120_000),
            overflow(),
            limited(),
            limited(),
            overflow(),
            overflow(),
            limited(),
            answer("Summary.", 100),
            answer("Done.", 200),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Recorder::new(272_000);
        say(&thread, "one", &sink).await.unwrap();
        for (model, text) in [
            ("gpt-6.2", "two"),
            ("gpt-6.2", &"x".repeat(80_000)),
            ("gpt-other", "two"),
        ] {
            thread.set_model(model);
            let failure = say(&thread, text, &sink).await.unwrap_err();
            assert_eq!(failure.class, ErrorClass::ContextOverflow);
        }
        thread.close().await.unwrap();
        let thread = engine.resume(thread.id(), settings(None)).await.unwrap();
        thread.set_model("gpt-6.2");
        say(&thread, "two", &sink).await.unwrap();
        assert!(summary_request(&server, 7).contains("[User]: one"));
        assert!(text_of(&server, 8).contains("Summary."));
    });
}

#[test]
fn a_paid_prefix_survives_a_larger_cut_and_a_resume() {
    for changed_focus in [false, true] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(vec![
                answer("One.", 100),
                answer("Two.", 100),
                overflow(),
                answer("Paid prefix.", 50),
                broken(),
                answer("Three.", 100),
                answer("Done.", 100),
            ])
            .await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let sink = Recorder::new(272_000);
            say(&thread, "first", &sink).await.unwrap();
            say(&thread, "second", &sink).await.unwrap();
            assert!(thread.compact(None, &sink).await.result.is_err());
            say(&thread, "third", &sink).await.unwrap();
            thread.close().await.unwrap();
            let thread = engine.resume(thread.id(), settings(None)).await.unwrap();
            let focus = changed_focus.then_some("Keep dates.");
            thread.compact(focus, &sink).await.result.unwrap();
            let request = summary_request(&server, 6);
            assert_eq!(
                request.contains("Paid prefix."),
                !changed_focus,
                "{request}"
            );
            assert_eq!(
                request.contains("[User]: first"),
                changed_focus,
                "{request}"
            );
            assert!(request.contains("[Assistant]: One.") && request.contains("[User]: third"));
        });
    }
}

#[test]
fn an_estimate_past_the_window_never_blocks_a_thread() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            broken(),
            refused(),
            answer("Two.", 140_000),
            answer("Three.", 140_100),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Recorder::new(272_000);
        // About 275,000 tokens by the estimate and half of that by the provider's count.
        let large = "ab".repeat(550_000);
        assert!(say(&thread, &large, &sink).await.is_err());
        for (text, expected) in [("second", &["failed"][..]), ("third", &[])] {
            assert_eq!(say(&thread, text, &sink).await, Ok(Stop::EndTurn), "{text}");
            assert_eq!(compactions(&sink.take()), expected, "{text}");
        }
    });
}

#[test]
fn a_thread_whose_environment_item_was_cut_off_by_a_crash_gets_a_new_one() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer("One.", 100), answer("Two.", 100)]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        assert_eq!(turn(&thread, "one").await.0, Ok(Stop::EndTurn));
        thread.close().await.unwrap();
        let path = log_path(&scratch, &id);
        let log = fs::read(&path).unwrap();
        let item = b"<environment>";
        let cut = log.windows(item.len()).position(|bytes| bytes == item);
        fs::write(&path, &log[..cut.unwrap()]).unwrap();
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        assert_eq!(turn(&thread, "two").await.0, Ok(Stop::EndTurn));
        let sent = text_of(&server, 1);
        assert!(sent.contains("one") && sent.contains("<environment>"));
    });
}

#[test]
fn a_failed_summary_counts_also_when_the_request_after_it_fails() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer("One.", 100),
            answer("Two.", 300_100),
            refused(),
            rejected(),
            answer("Four.", 300_200),
            answer("Forked.", 300_200),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Recorder::new(1_000_000);
        for text in ["first", "second"] {
            assert_eq!(say(&thread, text, &sink).await, Ok(Stop::EndTurn));
        }
        let ended = thread.turn(prompt(1, "third"), &sink).await;
        assert!(ended.result.is_err());
        assert_eq!(compactions(&sink.take()), ["failed"]);
        thread.close().await.unwrap();

        let new = NewThread {
            id: new_id(),
            cwd: scratch.cwd().to_string_lossy().into_owned(),
            registration: None,
            settings: settings(None),
        };
        let fork = engine
            .fork(thread.id(), ended.turn_id.as_deref(), new)
            .await;
        let resumed = engine.resume(thread.id(), settings(None)).await.unwrap();
        for thread in [resumed, fork.unwrap()] {
            assert_eq!(say(&thread, "fourth", &sink).await, Ok(Stop::EndTurn));
            assert!(compactions(&sink.take()).is_empty());
        }
    });
}

#[test]
fn an_overflow_after_a_failed_summary_asks_for_another_one_and_stays_the_error() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer("One.", 100),
            answer("Two.", 260_000),
            refused(),
            overflow(),
            refused(),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Recorder::new(272_000);
        for text in ["first", "second"] {
            assert_eq!(say(&thread, text, &sink).await, Ok(Stop::EndTurn));
        }
        let failure = say(&thread, "third", &sink).await.unwrap_err();
        assert_eq!(failure.class, ErrorClass::ContextOverflow);
        assert_eq!(compactions(&sink.take()), ["failed", "failed"]);
        let (whole, half) = (summary_request(&server, 2), summary_request(&server, 4));
        assert!(whole.contains("[User]: first") && whole.contains("[Assistant]: One."));
        assert!(half.contains("[User]: first") && !half.contains("[Assistant]: One."));
    });
}

/// Says "go on" until it works, and returns how many tries that took.
async fn tries(thread: &NativeThread<Account>) -> usize {
    let sink = Recorder::new(272_000);
    let mut tries = 1;
    while let Err(failure) = say(thread, "Go on.", &sink).await {
        assert!(tries < 8, "{failure:?}");
        tries += 1;
    }
    tries
}

/// Whether a request asks for a summary, and its body.
fn read(seen: &Seen) -> (bool, String) {
    let body = String::from_utf8(seen.body.clone()).unwrap();
    let summary = body.contains("You are a context summarization assistant.");
    (summary, body)
}

#[test]
fn a_page_that_blocked_the_provider_leaves_no_thread_stuck() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let requests = Mutex::new(0);
        let server = FakeServer::answering(move |seen| {
            let mut requests = requests.lock().unwrap();
            *requests += 1;
            let (summary, body) = read(seen);
            match *requests {
                1 => answer("One.", 100),
                2 => answer("Two.", 260_000),
                3..=16 => Reply::status(403, &[], "<html>Blocked</html>"),
                _ if summary => answer("Summary.", 50),
                _ if body.contains("Summary.") => answer("Done.", 200),
                _ => overflow(),
            }
        })
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        let sink = Recorder::new(272_000);
        for text in ["first", "second"] {
            assert_eq!(say(&thread, text, &sink).await, Ok(Stop::EndTurn));
        }
        while server.seen().len() < 16 {
            assert!(say(&thread, "third", &sink).await.is_err());
        }
        assert_eq!(tries(&thread).await, 1);
    });
}

#[test]
fn an_item_the_provider_never_takes_whole_is_shortened() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::answering(|seen| {
            let (summary, body) = read(seen);
            match (summary, body.contains("Summary.")) {
                (true, _) if body.contains(&"y".repeat(20_000)) => rejected(),
                (true, _) => answer("Summary.", 50),
                (false, true) => answer("Done.", 200),
                (false, false) if body.contains("yyy") => match body.contains("Two.") {
                    true => overflow(),
                    false => answer("Two.", 260_000),
                },
                (false, false) => answer("One.", 100),
            }
        })
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        let sink = Recorder::new(272_000);
        for text in ["first", &"y".repeat(30_000)] {
            assert_eq!(say(&thread, text, &sink).await, Ok(Stop::EndTurn));
        }
        assert!(tries(&thread).await <= 3);
    });
}

#[test]
fn a_part_that_has_its_summary_is_not_paid_for_again_when_the_rest_fails() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let summaries = Arc::new(Mutex::new(Vec::new()));
        let asked = summaries.clone();
        let server = FakeServer::answering(move |seen| {
            let (summary, body) = read(seen);
            if summary {
                asked.lock().unwrap().push(body.clone());
            }
            let has = |text: &str| body.contains(text);
            match (summary, has("One."), has("second"), has("third")) {
                (false, false, ..) => answer("One.", 100),
                (false, true, true, false) => answer("Two.", 260_000),
                (false, ..) => overflow(),
                (true, false, ..) => answer("Older half.", 50),
                // The whole does not fit, and the model refuses the newer half.
                (true, true, ..) if !has("Older half.") => overflow(),
                (true, ..) => refused(),
            }
        })
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        let sink = Recorder::new(272_000);
        for text in ["first", "second"] {
            assert_eq!(say(&thread, text, &sink).await, Ok(Stop::EndTurn));
        }
        for text in ["third", "third again"] {
            let failure = say(&thread, text, &sink).await.unwrap_err();
            assert_eq!(failure.class, ErrorClass::ContextOverflow);
            let cause = "Compacting the thread failed too: ";
            assert!(failure.message.contains(cause), "{failure:?}");
        }
        let summaries = summaries.lock().unwrap();
        let older = summaries.iter().filter(|body| !body.contains("One."));
        assert_eq!(older.count(), 1, "{summaries:#?}");
    });
}

/// The window of the random series, small so that a few prompts fill it.
const WINDOW: u64 = 40_000;

/// A SplitMix64 generator, so a seed always gives the same series.
#[derive(Clone)]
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

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// One request the provider of a random series read.
#[derive(Debug, Clone, PartialEq)]
struct Request {
    summary: bool,
    fate: Fate,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    Answered,
    Overflow,
    /// HTTP 503 before anything was written.
    Overloaded,
    /// HTTP 400.
    Rejected,
    Refused,
    Broken,
    /// Reasoning, and then the output limit.
    CutOff,
    Hangs,
}

/// The provider of a random series, and what it saw.
struct Provider {
    random: Random,
    /// Its tokens per 100 that cielR estimates.
    scale: u64,
    log: PathBuf,
    /// The length of the thread's log at the last request. A kill loses nothing before it.
    logged: u64,
    requests: Vec<Request>,
    /// How often it wrote something for a summary request, or may have, by its body.
    paid: HashMap<Vec<u8>, usize>,
    /// The summary requests it read and gave no summary for, which never go out again.
    denied: HashSet<Vec<u8>>,
    /// Nothing goes wrong any more except what does not fit.
    healthy: bool,
    last_denied: Option<Vec<u8>>,
    /// What a request did that none may.
    wrong: Vec<String>,
    calls: u64,
}

impl Provider {
    fn answer(&mut self, seen: &Seen) -> Reply {
        let text = std::str::from_utf8(&seen.body).unwrap();
        let summary = text.contains("You are a context summarization assistant.");
        self.logged = fs::metadata(&self.log).map_or(0, |meta| meta.len());
        if !summary {
            self.check_items(text);
        }
        let tokens = text.len() as u64 / 4 * self.scale / 100;
        let chance = if summary { 50 } else { 25 };
        let fate = match self.random.percent(chance) {
            _ if tokens > WINDOW => Fate::Overflow,
            true if !self.healthy => self.random.pick(&[
                Fate::Overloaded,
                Fate::Rejected,
                Fate::Refused,
                Fate::Broken,
                Fate::CutOff,
                Fate::Hangs,
            ]),
            _ => Fate::Answered,
        };
        self.requests.push(Request { summary, fate });
        let free = matches!(fate, Fate::Overflow | Fate::Overloaded | Fate::Rejected);
        if summary && self.denied.contains(&seen.body) {
            self.wrong
                .push("a denied summary was asked for again".to_owned());
        }
        if summary && !free {
            let paid = self.paid.entry(seen.body.clone()).or_default();
            *paid += 1;
            let log = fs::read_to_string(&self.log).unwrap_or_default();
            if *paid > 1 + log.matches(r#""recovery":"start_over""#).count() {
                self.wrong.push("a summary was paid for twice".to_owned());
            }
        }
        self.last_denied = None;
        if summary && matches!(fate, Fate::Overflow | Fate::Refused | Fate::CutOff) {
            self.denied.insert(seen.body.clone());
            self.last_denied = Some(seen.body.clone());
        }
        let events = |items: &[String], end: Value| {
            let mut events = vec![CREATED.to_owned()];
            events.extend(items.iter().map(|item| done(item)));
            events.push(end.to_string());
            Reply::sse(&events.iter().map(String::as_str).collect::<Vec<_>>())
        };
        let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [],
            "encrypted_content": "x"})
        .to_string();
        let completed = json!({"type": "response.completed", "response": {"id": "resp_1",
            "status": "completed", "usage": {"input_tokens": tokens, "output_tokens": 5}}});
        match fate {
            Fate::Answered if !summary && self.random.percent(25) => {
                self.calls += 1;
                let call = call(&format!("call_{}", self.calls), "ls", json!({}));
                events(&[reasoning, call], completed)
            }
            Fate::Answered => {
                self.calls += 1;
                let text = format!(
                    "{} {}",
                    self.calls,
                    "w".repeat(self.random.below(4_000) as usize)
                );
                events(&[reasoning, message(&text)], completed)
            }
            Fate::Overflow => overflow(),
            Fate::Overloaded => Reply::status(503, &[], r#"{"error":{"message":"busy"}}"#),
            Fate::Rejected => rejected(),
            Fate::Refused => refused(),
            Fate::Broken => broken(),
            Fate::CutOff => events(
                &[reasoning],
                json!({"type": "response.incomplete", "response": {"id": "resp_1",
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"}}}),
            ),
            Fate::Hangs => Reply::Sse(vec![Chunk::Bytes(sse_body(&[CREATED])), Chunk::Hang]),
        }
    }

    /// Notes a reasoning item without the item it led to, a call without its one result, and a
    /// prompt that is there twice.
    fn check_items(&mut self, body: &str) {
        let mut steps = HashSet::new();
        for step in body.split("[[").skip(1) {
            if !steps.insert(step.split_once("]]").unwrap().0) {
                self.wrong.push("a prompt was sent twice".to_owned());
            }
        }
        let body: Value = serde_json::from_str(body).unwrap();
        let items = body["input"].as_array().unwrap();
        let mut results: HashMap<&str, i32> = HashMap::new();
        for (index, item) in items.iter().enumerate() {
            let led = items
                .get(index + 1)
                .is_some_and(|next| next["role"] == "assistant" || next["type"] == "function_call");
            match item["type"].as_str().unwrap_or("message") {
                "reasoning" if !led => {
                    self.wrong.push("reasoning led to nothing".to_owned());
                }
                "function_call" => {
                    *results
                        .entry(item["call_id"].as_str().unwrap())
                        .or_default() += 1
                }
                "function_call_output" => {
                    *results
                        .entry(item["call_id"].as_str().unwrap())
                        .or_default() -= 1;
                }
                _ => {}
            }
        }
        if results.values().any(|open| *open != 0) {
            self.wrong
                .push("a call and its result were parted".to_owned());
        }
    }
}

/// Cuts a dead process's log where a kill may have: anywhere after the provider's last request.
fn cut_log(path: &std::path::Path, from: u64, random: &mut Random) {
    let len = fs::metadata(path).unwrap().len();
    let keep = from + random.below(len.saturating_sub(from) + 1);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(keep)
        .unwrap();
}

/// How often each thing the series is about happened, so the test cannot pass without them.
#[derive(Default, Debug)]
struct Coverage {
    prompts: usize,
    completed: usize,
    failed: usize,
    overflow_errors: usize,
    kills: usize,
    second_tries: usize,
    recovered: usize,
    /// Of those, the ones that needed a `/compact` with instructions.
    instructed: usize,
}

/// Runs one random series on one thread and checks the rules of `make_room` after each step.
async fn series(seed: u64, coverage: &mut Coverage) {
    let scratch = Scratch::new();
    let mut random = Random(seed);
    let provider = Arc::new(Mutex::new(Provider {
        random: Random(seed ^ 0xff),
        scale: random.pick(&[30, 60, 100, 150, 250]),
        log: PathBuf::new(),
        logged: 0,
        requests: Vec::new(),
        paid: HashMap::new(),
        denied: HashSet::new(),
        healthy: false,
        last_denied: None,
        wrong: Vec::new(),
        calls: 0,
    }));
    let answering = provider.clone();
    let server = FakeServer::answering(move |seen| answering.lock().unwrap().answer(seen)).await;
    // Each engine is a process with the thread open.
    let engines: [Native<Account>; 2] = [engine(&scratch, &server), engine(&scratch, &server)];
    let created = new_thread(&engines[0], &scratch, None).await;
    let id = created.id().to_owned();
    let log = log_path(&scratch, &id);
    provider.lock().unwrap().log = log.clone();
    let resume = async |process: usize| -> NativeThread<Account> {
        engines[process].resume(&id, settings(None)).await.unwrap()
    };
    let mut threads = [Some(created), None];
    let mut process = 0;

    for step in 0..60 {
        if random.percent(15) {
            if let Some(thread) = &threads[process] {
                thread.close().await.unwrap();
            }
            if random.percent(50) {
                threads[process] = None;
            }
            process = 1 - process;
        }
        // The log has no whole thread to resume before its first turn ended.
        let thread = match threads[process].take() {
            Some(thread) => thread,
            None => resume(process).await,
        };
        let size = random.pick(&[20, 2_000, 20_000, 60_000, 200_000]);
        let text = format!(
            "[[{step}]] {}",
            "ab".repeat(random.below(size) as usize / 2)
        );
        let compact = random.percent(10);
        let instructions = random.percent(50).then(|| format!("Keep {step}."));
        let interrupt_at = random.percent(10).then(|| random.below(6));
        let steer_at = random.percent(10).then(|| random.below(6));
        let kill = random.percent(15);

        let start = provider.lock().unwrap().requests.len();
        let ordinary = |from: usize| {
            let provider = provider.lock().unwrap();
            let sent = provider.requests[from..]
                .iter()
                .filter(|request| !request.summary);
            sent.count()
        };
        // The compactions that ended well before the step's first ordinary request.
        let early = Cell::new(0);
        let count = Cell::new(0);
        let sink = Recorder::with(WINDOW, |event| {
            let at = count.replace(count.get() + 1);
            if interrupt_at == Some(at) {
                thread.interrupt();
            }
            if steer_at == Some(at) {
                let _ = thread.steer(prompt(2, "Also this."));
            }
            if let Event::Compaction {
                state: CompactionState::Completed { .. },
                ..
            } = event
                && ordinary(start) == 0
            {
                early.set(early.get() + 1);
            }
        });
        let turn = async {
            match compact {
                true => thread.compact(instructions.as_deref(), &sink).await,
                false => {
                    let prompt = Prompt {
                        asked: approvals::asked(&text, ""),
                        ..prompt(1, &text)
                    };
                    thread.turn(prompt, &sink).await
                }
            }
        };
        // The user gives up on a request that hangs, or the process is killed there.
        let hangs = async {
            loop {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let last = provider.lock().unwrap().requests[start..].last().cloned();
                if last.is_some_and(|request| request.fate == Fate::Hangs) {
                    return;
                }
            }
        };
        let ended: Option<Ended> = {
            let mut turn = std::pin::pin!(turn);
            tokio::select! {
                ended = &mut turn => Some(ended),
                () = hangs => match kill {
                    true => None,
                    false => {
                        thread.interrupt();
                        Some(turn.await)
                    }
                },
            }
        };
        let events = sink.take();
        drop(sink);
        // cielR may have read nothing of the last answer.
        if ended
            .as_ref()
            .is_none_or(|ended| ended.result == Ok(Stop::Cancelled))
        {
            let provider = &mut *provider.lock().unwrap();
            if let Some(body) = provider.last_denied.take() {
                provider.denied.remove(&body);
            }
        }
        let (sent, wrong, logged) = {
            let provider = provider.lock().unwrap();
            let sent = provider.requests[start..].to_vec();
            (sent, provider.wrong.clone(), provider.logged)
        };
        let context = format!("seed {seed} step {step}: {ended:?} {sent:?}");
        assert!(wrong.is_empty(), "{wrong:?} {context}");
        assert!(
            early.get() <= 1,
            "{} summaries first, {context}",
            early.get()
        );
        if let Some(ended) = &ended {
            check(ended, compact, &sent, &context);
            let states = compactions(&events);
            coverage.completed += states.iter().filter(|state| *state == "completed").count();
            coverage.failed += states.iter().filter(|state| *state == "failed").count();
            if !states.is_empty() {
                let log = fs::read_to_string(&log).unwrap();
                let id = ended.turn_id.as_deref().unwrap();
                assert!(log.contains(&format!(r#""turnId":"{id}""#)), "{context}");
            }
            let failure = ended.result.as_ref().err();
            coverage.overflow_errors +=
                usize::from(failure.is_some_and(|f| f.class == ErrorClass::ContextOverflow));
        }
        coverage.prompts += usize::from(!compact);
        let kinds: Vec<bool> = sent.iter().map(|request| request.summary).collect();
        coverage.second_tries += usize::from(kinds.windows(3).any(|w| w == [true, false, true]));

        // A kill between 2 turns loses the end of the log too.
        if ended.is_none() || (kill && random.percent(50)) {
            coverage.kills += 1;
            drop(thread);
            threads = [None, None];
            // A write that was running when the turn was dropped ends first.
            tokio::task::spawn_blocking(|| {}).await.unwrap();
            if !sent.is_empty() {
                cut_log(&log, logged, &mut random);
            }
        } else {
            threads[process] = Some(thread);
        }
    }

    // Once nothing goes wrong any more, the thread works again without the user's help. A
    // provider that counts 2.5 times the estimate can find the kept tail alone too large for so
    // small a window.
    let scale = {
        let mut provider = provider.lock().unwrap();
        provider.healthy = true;
        provider.scale
    };
    if scale <= 150 {
        if let Some(thread) = threads[1 - process].take() {
            thread.close().await.unwrap();
        }
        let thread = match threads[process].take() {
            Some(thread) => thread,
            None => resume(process).await,
        };
        let sink = Recorder::with(WINDOW, |_| {});
        let mut ended = say(&thread, "Go on.", &sink).await;
        // The model itself refused every way to summarize, and the error says what helps.
        if let Err(failure) = &ended
            && failure.message.contains("Run /compact with instructions")
        {
            coverage.instructed += 1;
            let compacted = thread.compact(Some("Keep names."), &sink).await;
            assert_eq!(compacted.result, Ok(Stop::EndTurn), "seed {seed}");
            ended = say(&thread, "Go on.", &sink).await;
        }
        assert!(ended.is_ok(), "seed {seed} stays stuck: {ended:?}");
        coverage.recovered += 1;
        let wrong = provider.lock().unwrap().wrong.clone();
        assert!(wrong.is_empty(), "{wrong:?} seed {seed}, once healthy");
    }
}

/// Checks a finished step against what the provider saw of it.
fn check(ended: &Ended, compact: bool, sent: &[Request], context: &str) {
    let last = sent.iter().rfind(|request| !request.summary);
    if compact {
        assert!(last.is_none(), "{context}");
        return;
    }
    if ended.result == Ok(Stop::Cancelled) {
        return;
    }
    let last = last.unwrap_or_else(|| panic!("the prompt never went out, {context}"));
    let class = ended.result.as_ref().err().map(|failure| failure.class);
    let expected = match last.fate {
        Fate::Answered | Fate::Refused | Fate::CutOff => None,
        Fate::Overflow => Some(ErrorClass::ContextOverflow),
        Fate::Overloaded => Some(ErrorClass::Overloaded),
        Fate::Rejected | Fate::Broken => Some(ErrorClass::Internal),
        Fate::Hangs => panic!("a request that hangs ends in an interrupt, {context}"),
    };
    assert_eq!(class, expected, "{context}");
}

#[test]
fn random_series_of_failures_keep_every_rule_of_making_room() {
    let coverage = RefCell::new(Coverage::default());
    for seed in 0..6 {
        run(LIMIT, series(seed, &mut coverage.borrow_mut()));
    }
    let coverage = coverage.into_inner();
    let Coverage {
        completed,
        failed,
        overflow_errors,
        kills,
        second_tries,
        recovered,
        ..
    } = coverage;
    let least = [completed, failed, overflow_errors, kills, second_tries];
    assert!(
        least.iter().all(|count| *count >= 5) && recovered >= 3,
        "{coverage:?}"
    );
}
