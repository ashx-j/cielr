//! What a native thread does when its context does not fit, or looks as if it does not: the
//! rules of `Turn::make_room`, each on its own and then together over long random series.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::compaction::{Recorder, answer, compactions, log_path, overflow, say, summary_request};
use super::{
    Account, CREATED, Chunk, LIMIT, Scratch, call, done, engine, message, new_thread, prompt,
    settings, sse_body,
};
use crate::acp::ErrorClass;
use crate::engine::native::{Native, NativeThread};
use crate::engine::{CompactionState, Ended, Engine, Event, NewThread, Stop, Thread, new_id};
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
    /// The bodies of the summary requests it wrote something for, or may have.
    paid: HashSet<Vec<u8>>,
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
            true => self.random.pick(&[
                Fate::Overloaded,
                Fate::Rejected,
                Fate::Refused,
                Fate::Broken,
                Fate::CutOff,
                Fate::Hangs,
            ]),
            false => Fate::Answered,
        };
        self.requests.push(Request { summary, fate });
        let free = matches!(fate, Fate::Overflow | Fate::Overloaded | Fate::Rejected);
        if summary && !free && !self.paid.insert(seen.body.clone()) {
            self.wrong.push("a summary was paid for twice".to_owned());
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

    /// Notes a reasoning item without the item it led to, and a call without its one result.
    fn check_items(&mut self, body: &str) {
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
        paid: HashSet::new(),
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
        let text = format!("{step} {}", "ab".repeat(random.below(size) as usize / 2));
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
                false => thread.turn(prompt(1, &text), &sink).await,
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
        ..
    } = coverage;
    let least = [completed, failed, overflow_errors, kills, second_tries];
    assert!(least.iter().all(|count| *count >= 5), "{coverage:?}");
}
