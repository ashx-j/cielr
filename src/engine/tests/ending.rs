//! The end of a turn whose last answer has no calls: the log gets both in 1 write.

use super::*;

fn text_answer() -> Reply {
    Reply::sse(&[CREATED, &delta("ok"), &done(&message("ok")), COMPLETED])
}

fn since_first_prompt(scratch: &Scratch, thread: &str) -> Vec<Value> {
    let log = fs::read_to_string(log_path(scratch, thread)).unwrap();
    let lines = log.lines().map(|line| serde_json::from_str(line).unwrap());
    lines
        .skip_while(|line: &Value| line.get("user").is_none())
        .collect()
}

#[test]
fn the_last_answer_and_the_end_of_the_turn_are_1_write() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer()]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let used_now = Cell::new(0);
        let sink = Listen::new(|event| match event {
            Event::Text(_) => thread.break_log_after(1),
            Event::Usage { used, turn_end, .. } => {
                assert!(turn_end);
                used_now.set(used);
            }
            _ => {}
        });
        let ended = thread.turn(prompt(1, "hi"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let lines = since_first_prompt(&scratch, thread.id());
        let [.., answer, end] = &lines[..] else {
            panic!("{lines:?}");
        };
        assert!(answer.get("assistant").is_some(), "{lines:?}");
        let end_of_turn = &end["turn_end"];
        assert_eq!(end_of_turn["turnId"], json!(ended.turn_id));
        assert_eq!(end_of_turn["used"], used_now.get());
        assert_eq!(end_of_turn["usedSeq"], answer["seq"]);
    });
}

#[test]
fn a_failed_sync_leaves_a_write_unexecuted_and_recovery_only_interrupts_it() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let write = call("c1", "write", json!({"path":"a.txt","content":"x"}));
        let answer = Reply::sse(&[CREATED, &delta("ok"), &done(&write), COMPLETED]);
        let server = FakeServer::start(vec![answer, text_answer()]).await;
        let engine = engine(&scratch, &server);
        let mut want = settings(None);
        want.mode = Mode::Full;
        let thread = new_thread_with(&engine, &scratch, None, want).await;
        let id = thread.id().to_owned();
        let seen = RefCell::new(Vec::new());
        let sink = Listen::new(|event| {
            if let Event::Text(_) = event {
                thread.fail_next_sync();
            }
            record(&seen, &event);
        });
        let failure = thread
            .turn(prompt(1, "write"), &sink)
            .await
            .result
            .unwrap_err();
        assert_eq!(failure.class, ErrorClass::Internal);
        assert_eq!(seen.into_inner()[1..], [Seen::Text("ok".to_owned())]);
        drop(thread);
        let resumed = engine.resume(&id, settings(None)).await.unwrap();
        assert_eq!(turn(&resumed, "continue").await.0, Ok(Stop::EndTurn));
        assert_eq!(output_of(&input(&server, 1), "c1")["output"], INTERRUPTED);
        assert!(!scratch.file("a.txt").exists());
    });
}

#[test]
fn a_prompt_is_not_kept_when_the_sync_of_its_only_answer_fails() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer()]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let sink = Listen::new(|event| {
            if let Event::Text(_) = event {
                thread.fail_next_sync();
            }
            record(&seen, &event);
        });
        let failure = thread.turn(prompt(1, "hi"), &sink).await.result;
        assert_eq!(failure.unwrap_err().class, ErrorClass::Internal);
        assert_eq!(seen.into_inner()[1..], [Seen::Text("ok".to_owned())]);
    });
}

/// The client may hear of the failure right after, and then the power goes.
#[test]
fn a_turn_that_fails_after_its_first_text_is_on_the_disk_when_it_ends() {
    let failed = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"busy"}}}"#;
    let text = delta("ok");
    for replies in [
        vec![Reply::Sse(vec![
            Chunk::Bytes(sse_body(&[CREATED, &text])),
            Chunk::Cut,
        ])],
        vec![Reply::sse(&[CREATED, &text, failed])],
        vec![
            answer(&[call("call_1", "ls", json!({}))]),
            Reply::sse(&[CREATED, &text, failed]),
        ],
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(replies).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let (result, seen) = turn(&thread, "hi").await;
            assert!(result.is_err());
            assert!(seen.contains(&Seen::Text("ok".to_owned())), "{seen:?}");
            assert_eq!(thread.unsynced(), 0);
            let lines = since_first_prompt(&scratch, thread.id());
            assert_eq!(lines[0]["user"]["content"][0]["text"], "hi", "{lines:?}");
            assert!(lines.last().unwrap().get("turn_end").is_some(), "{lines:?}");
        });
    }
}

#[test]
fn an_interrupt_while_the_last_answer_is_logged_ends_the_turn_cancelled() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer()]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let seen = RefCell::new(Vec::new());
        let sink = Listen::new(|event| {
            if let Event::Kept { .. } = event {
                thread.interrupt();
            }
            record(&seen, &event);
        });
        let ended = thread.turn(prompt(1, "hi"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::Cancelled));
        assert!(seen.into_inner().contains(&Seen::Usage { turn_end: true }));
        let lines = since_first_prompt(&scratch, thread.id());
        let ends = lines.iter().filter(|line| line.get("turn_end").is_some());
        assert_eq!(ends.count(), 1, "{lines:?}");
    });
}

#[test]
fn a_steer_while_the_last_answer_is_logged_starts_a_new_turn() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer(), text_answer()]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (held, busy) = (RefCell::new(None), tokio::sync::Notify::new());
        let sink = Listen::new(|event| {
            if let Event::Text(_) = event {
                *held.borrow_mut() = Some(thread.hold_log());
                busy.notify_one();
            }
        });
        let steer = async {
            busy.notified().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let Err(Steer::NoTurn(prompt)) = thread.steer(prompt(2, "more")) else {
                panic!("the turn took the message");
            };
            drop(held.take());
            thread.turn(*prompt, &Listen::new(|_| {})).await
        };
        let (first, second) = join2(thread.turn(prompt(1, "hi"), &sink), steer).await;
        assert_eq!(first.result, Ok(Stop::EndTurn));
        assert_eq!(second.result, Ok(Stop::EndTurn));
        assert!(first.turn_id.is_some() && first.turn_id != second.turn_id);
        assert_eq!(server.seen().len(), 2);
    });
}

#[test]
fn a_kill_in_the_last_write_leaves_the_answer_whole_or_not_at_all() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer()]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        assert_eq!(turn(&thread, "hi").await.0, Ok(Stop::EndTurn));
        drop(thread);
        let path = log_path(&scratch, &id);
        let log = fs::read(&path).unwrap();
        let ends: Vec<usize> = (log.iter().enumerate())
            .filter(|(_, byte)| **byte == b'\n')
            .map(|(at, _)| at + 1)
            .collect();
        let [.., prompt, answer, _] = ends[..] else {
            panic!("the log is too short");
        };
        for len in prompt..log.len() {
            fs::write(&path, &log[..len]).unwrap();
            let history: History = History::load(&scratch.home(), &id, LOG_FORMAT).unwrap();
            let last = &history.entries().last().unwrap().record;
            let is_answer = matches!(last, Record::Assistant(_));
            assert_eq!(is_answer, len >= answer, "{len}");
            assert!(!matches!(last, Record::TurnEnd(_)), "{len}");
        }
    });
}
