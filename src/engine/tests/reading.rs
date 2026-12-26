//! Answers whose calls only read: what the log, the client and the model get when the user stops
//! one, the log breaks, or the process ends in the middle.

use super::*;
use crate::engine::log::blocking;

const RESULTS: [&str; 4] = ["call_1", "call_2", "call_3", "call_4"];

fn read(call_id: &str, path: &str) -> String {
    call(call_id, "read", json!({"path": path}))
}

/// Makes a file of zeros that takes long to read to its end, and no room on the disk.
#[cfg(unix)]
fn long_file(scratch: &Scratch, gib: u64) {
    let file = fs::File::create(scratch.file("long")).unwrap();
    file.set_len(gib << 30).unwrap();
}

/// The records of the thread's log after its last prompt, as their kind and the call they name.
fn since_prompt(scratch: &Scratch, thread: &str) -> Vec<String> {
    let log = fs::read_to_string(log_path(scratch, thread)).unwrap();
    let mut records = Vec::new();
    for line in log.lines() {
        let line: Value = serde_json::from_str(line).unwrap();
        for (kind, record) in line.as_object().unwrap() {
            match kind.as_str() {
                "user" => records.clear(),
                "tool_call" | "tool_result" => {
                    records.push(format!("{kind} {}", record["callId"].as_str().unwrap()));
                }
                "turn_end" | "background_exit" => records.push(kind.clone()),
                _ => {}
            }
        }
    }
    records
}

/// Starts to hold the blocking threads or stops the turn at the event a test names.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Text,
    Call,
    Running,
    /// Some time after the tool started.
    Reading,
    Done,
}

#[cfg(unix)]
#[test]
fn a_stop_ends_a_call_that_reads_with_1_result_wherever_it_comes() {
    for at in [At::Text, At::Call, At::Running, At::Reading, At::Done] {
        let scratch = Scratch::new();
        long_file(&scratch, 64);
        fs::write(scratch.file("short"), "short text").unwrap();
        run(LIMIT, async {
            let path = if at == At::Done { "short" } else { "long" };
            let items = [message("I look."), read("call_1", path)];
            let mut events = vec![CREATED.to_owned(), delta("I look.")];
            events.extend(items.iter().map(|item| done(item)));
            events.push(COMPLETED.to_owned());
            let events: Vec<&str> = events.iter().map(String::as_str).collect();
            let server = FakeServer::start(vec![Reply::sse(&events), text_answer("o", "k")]).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let (stopped, reading) = (Cell::new(None), tokio::sync::Notify::new());
            let ends = Cell::new(0);
            let stop = || {
                stopped.set(Some(Instant::now()));
                thread.interrupt();
            };
            let sink = Listen::new(|event| {
                let now = match event {
                    Event::Text(_) => At::Text,
                    Event::ToolCall(_) => At::Call,
                    Event::ToolRunning { .. } => {
                        reading.notify_one();
                        At::Running
                    }
                    Event::ToolDone { .. } => {
                        ends.set(ends.get() + 1);
                        At::Done
                    }
                    _ => return,
                };
                if now == at {
                    stop();
                }
            });
            let later = async {
                if at == At::Reading {
                    reading.notified().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    stop();
                }
            };
            let (ended, ()) = join2(thread.turn(prompt(1, "look"), &sink), later).await;
            assert_eq!(ended.result, Ok(Stop::Cancelled), "{at:?}");
            let took = stopped.get().unwrap().elapsed();
            assert!(took < Duration::from_secs(2), "{at:?}: {took:?}");
            let logged = since_prompt(&scratch, thread.id());
            let whole = ["tool_call call_1", "tool_result call_1", "turn_end"];
            // The answer may have ended before the stop at its text.
            let calls = usize::from(at != At::Text || logged == whole);
            if calls == 1 {
                assert_eq!(logged, whole, "{at:?}");
            }
            assert_eq!(ends.get(), calls, "{at:?}");

            // Whatever still runs from the first turn adds nothing to the log.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(since_prompt(&scratch, thread.id()), logged, "{at:?}");
            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            let sent = input(&server, 1);
            let results = sent
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .count();
            assert_eq!(results, calls, "{at:?}");
            if at != At::Text {
                let output = &output_of(&sent, "call_1")["output"];
                let expected = match at {
                    At::Done => "short text",
                    _ => "Operation aborted",
                };
                assert_eq!(output, expected, "{at:?}");
            }
        });
    }
}

#[test]
fn a_log_that_breaks_before_or_after_a_read_fails_the_turn() {
    // The writes of the turn that still work once its answer comes.
    for writes in [0, 1] {
        let scratch = Scratch::new();
        fs::write(scratch.file("a"), "text of a").unwrap();
        run(LIMIT, async {
            let reads = Reply::sse(&[CREATED, &delta("x"), &done(&read("call_1", "a")), COMPLETED]);
            let server = FakeServer::start(vec![reads, text_answer("o", "k")]).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let seen = RefCell::new(Vec::new());
            let sink = Listen::new(|event| {
                match &event {
                    Event::Text(_) => thread.break_log_after(writes),
                    Event::ToolDone { output, .. } => assert_eq!(output.is_error, writes == 0),
                    _ => {}
                }
                record(&seen, &event);
            });
            let ended = thread.turn(prompt(1, "look"), &sink).await;
            let failure = ended.result.expect_err("the turn fails");
            assert_eq!(failure.class, ErrorClass::Internal);
            assert_eq!(server.seen().len(), 1);
            let seen = seen.into_inner();
            let count = |wanted: &Seen| seen.iter().filter(|seen| *seen == wanted).count();
            let (running, ends) = (
                count(&Seen::Running("call_1".into())),
                count(&Seen::Done("call_1".into())),
            );
            assert_eq!(count(&Seen::Call("call_1".into())), ends, "{seen:?}");
            assert!(running <= ends && writes <= ends, "{seen:?}");
            assert_eq!(count(&Seen::Kept(1)), writes, "{seen:?}");
            drop(thread);

            // The log holds what was written before it broke, and the thread goes on from there.
            let id = fs::read_dir(scratch.home().join("sessions"))
                .unwrap()
                .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
                .find_map(|name| name.strip_suffix(".jsonl").map(str::to_owned))
                .unwrap();
            let thread = engine.resume(&id, settings(None)).await.unwrap();
            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            let sent = input(&server, 1);
            if writes == 1 {
                assert_eq!(output_of(&sent, "call_1")["output"], INTERRUPTED);
            } else {
                assert!(!sent.iter().any(|item| item["type"] == "function_call"));
            }
        });
    }
}

/// With 1 blocking thread none of the calls may wait for another one.
#[test]
fn the_results_of_4_reads_are_logged_in_order_and_1_that_fails_fails_alone() {
    let test = |scratch: Scratch| async move {
        for name in ["a", "c", "d"] {
            // The first one ends last.
            let lines = if name == "a" { 400_000 } else { 1 };
            fs::write(
                scratch.file(name),
                format!("line of {name}\n").repeat(lines),
            )
            .unwrap();
        }
        let paths = ["a", "missing", "c", "d"];
        let reads: Vec<String> = (RESULTS.iter().zip(paths))
            .map(|(id, path)| read(id, path))
            .collect();
        let server = FakeServer::start(vec![answer(&reads), text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (result, seen) = turn(&thread, "look").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        for id in RESULTS {
            let at = |wanted: Seen| seen.iter().position(|seen| *seen == wanted).unwrap();
            let steps = [
                at(Seen::Call(id.into())),
                at(Seen::Running(id.into())),
                at(Seen::Done(id.into())),
            ];
            assert!(steps.is_sorted(), "{seen:?}");
        }
        let mut whole: Vec<String> = RESULTS.map(|id| format!("tool_call {id}")).into();
        whole.extend(RESULTS.map(|id| format!("tool_result {id}")));
        whole.push("turn_end".to_owned());
        assert_eq!(since_prompt(&scratch, thread.id()), whole);
        let sent = input(&server, 1);
        for (id, path) in RESULTS.iter().zip(paths) {
            let output = output_of(&sent, id)["output"].as_str().unwrap().to_owned();
            let starts = match path {
                "missing" => "Could not read missing".to_owned(),
                _ => format!("line of {path}"),
            };
            assert!(output.starts_with(&starts), "{output}");
        }
    };
    run(LIMIT, test(Scratch::new()));
    run_on_one_blocking_thread(test(Scratch::new()));
}

#[cfg(unix)]
#[test]
fn a_call_that_reads_for_long_holds_up_nothing_else() {
    let scratch = Scratch::new();
    long_file(&scratch, 64);
    run(LIMIT, async {
        let wait = "while [ ! -e go ]; do sleep 0.01; done";
        let start = json!({"command": wait, "background": true});
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "bash", start)]),
            text_answer("It ", "runs."),
            answer(&[read("call_2", "long")]),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "start").await.0, Ok(Stop::EndTurn));

        let (seen, exited) = (RefCell::new(Vec::new()), tokio::sync::Notify::new());
        let sink = Listen::new(|event| {
            match event {
                Event::ToolRunning { .. } => fs::write(scratch.file("go"), "").unwrap(),
                Event::BackgroundExited(_) => {
                    let logged = since_prompt(&scratch, thread.id());
                    assert_eq!(logged, ["tool_call call_2", "background_exit"]);
                    assert!(seen.borrow().contains(&Seen::Kept(1)));
                    exited.notify_one();
                }
                _ => {}
            }
            record(&seen, &event);
        });
        let change_mode = async {
            exited.notified().await;
            thread.set_mode(Mode::Full);
            thread.log_settings().await.unwrap();
            let log = fs::read_to_string(log_path(&scratch, thread.id())).unwrap();
            assert!(log.lines().last().unwrap().contains("\"full\""));
            thread.interrupt();
        };
        let (ended, ()) = join2(thread.turn(prompt(1, "look"), &sink), change_mode).await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        let logged = since_prompt(&scratch, thread.id());
        let whole = [
            "tool_call call_2",
            "background_exit",
            "tool_result call_2",
            "turn_end",
        ];
        assert_eq!(logged, whole);
    });
}

#[test]
fn the_result_of_a_read_is_logged_once_when_the_log_is_busy_at_its_end() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a"), "text of a").unwrap();
    run(LIMIT, async {
        let server =
            FakeServer::start(vec![answer(&[read("call_1", "a")]), text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let sink = Listen::new(|event| {
            if let Event::ToolRunning { .. } = event {
                let busy = thread.hold_log();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    drop(busy);
                });
            }
        });
        let ended = thread.turn(prompt(1, "look"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let whole = ["tool_call call_1", "tool_result call_1", "turn_end"];
        assert_eq!(since_prompt(&scratch, thread.id()), whole);
        assert_eq!(
            output_of(&input(&server, 1), "call_1")["output"],
            "text of a"
        );
    });
}

#[cfg(unix)]
#[test]
fn a_read_of_a_dropped_turn_adds_nothing_to_the_log() {
    let scratch = Scratch::new();
    long_file(&scratch, 2);
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![
            answer(&[read("call_1", "long")]),
            text_answer("o", "k"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let reading = tokio::sync::Notify::new();
        let sink = Listen::new(|event| {
            if let Event::ToolRunning { .. } = event {
                reading.notify_one();
            }
        });
        let started = async {
            reading.notified().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        tokio::select! {
            _ = thread.turn(prompt(1, "look"), &sink) => panic!("the read ended"),
            () = started => {}
        }
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        assert_eq!(
            output_of(&input(&server, 1), "call_1")["output"],
            INTERRUPTED
        );

        let path = log_path(&scratch, thread.id());
        let log = fs::read_to_string(&path).unwrap();
        assert_eq!(log.matches("\"tool_result\"").count(), 1);
        // The pool has 1 thread, so the read has ended.
        blocking(|| Ok(())).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), log);
    });
}

/// Each write to the log is whole or missing after a kill, so the log a kill leaves is a start of the
/// one of a whole turn.
#[test]
fn a_thread_goes_on_from_every_line_a_kill_can_leave_last() {
    let scratch = Scratch::new();
    for name in ["a", "b"] {
        fs::write(scratch.file(name), format!("text of {name}")).unwrap();
    }
    run(LIMIT * 2, async {
        let reads = [read("call_1", "a"), read("call_2", "b")];
        let server = FakeServer::start(vec![answer(&reads), text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        assert_eq!(turn(&thread, "look").await.0, Ok(Stop::EndTurn));
        thread.close().await.unwrap();
        drop(thread);

        let path = log_path(&scratch, &id);
        let whole = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = whole.split_inclusive('\n').collect();
        let first_call = lines.iter().position(|line| line.contains("\"tool_call\""));
        for kept in first_call.unwrap() + 1..=lines.len() {
            fs::write(&path, lines[..kept].concat()).unwrap();
            let server = FakeServer::start(vec![text_answer("o", "k")]).await;
            let engine = self::engine(&scratch, &server);
            let thread = engine.resume(&id, settings(None)).await.unwrap();
            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            let sent = input(&server, 0);
            for (call_id, text) in [("call_1", "text of a"), ("call_2", "text of b")] {
                let is_logged = |kind: &str| {
                    let named = |line: &&&str| line.contains(kind) && line.contains(call_id);
                    lines[..kept].iter().filter(named).count() == 1
                };
                if !is_logged("\"tool_call\"") {
                    continue;
                }
                let output = &output_of(&sent, call_id)["output"];
                let expected = match is_logged("\"tool_result\"") {
                    true => text,
                    false => INTERRUPTED,
                };
                assert_eq!(output, expected, "{kept} lines");
            }
            thread.close().await.unwrap();
        }
    });
}

#[test]
fn a_read_without_a_free_thread_runs_later_and_a_stop_ends_it_once() {
    for (runs, stops) in [(false, false), (false, true), (true, false), (true, true)] {
        let scratch = Scratch::new();
        fs::write(scratch.file("a"), "text of a").unwrap();
        run_on_one_blocking_thread(async {
            let reads = Reply::sse(&[CREATED, &delta("x"), &done(&read("call_1", "a")), COMPLETED]);
            let server = FakeServer::start(vec![reads, text_answer("o", "k")]).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let held = tokio::sync::Notify::new();
            let sink = Listen::new(|event| {
                // The thread is held from before the call's line in the log, or from its start.
                let holds = match event {
                    Event::Text("x") => !runs,
                    Event::ToolRunning { .. } => runs,
                    _ => false,
                };
                if holds {
                    let release = hold_files(LIMIT);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        drop(release);
                    });
                    held.notify_one();
                }
            });
            let stop = async {
                held.notified().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                if stops {
                    thread.interrupt();
                }
            };
            let (ended, ()) = join2(thread.turn(prompt(1, "look"), &sink), stop).await;
            let expected = match stops {
                true => Stop::Cancelled,
                false => Stop::EndTurn,
            };
            assert_eq!(ended.result, Ok(expected), "{runs} {stops}");
            // Whatever still waited for the thread has run.
            blocking(|| Ok(())).await.unwrap();
            let whole = ["tool_call call_1", "tool_result call_1", "turn_end"];
            assert_eq!(since_prompt(&scratch, thread.id()), whole, "{runs} {stops}");
        });
    }
}
