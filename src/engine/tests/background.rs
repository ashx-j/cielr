//! What decides whether the end of a background command starts a turn that sends a request.

use super::*;
use crate::limits::BACKGROUND_WAKES_IN_A_ROW;

#[test]
fn past_the_last_turn_in_a_row_the_user_reads_why_and_no_request_goes_out() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let start = json!({"command": "sleep 0.5; exit 7", "background": true});
        let server = FakeServer::start(vec![
            answer(&[call("call_1", "bash", start.clone())]),
            text_answer("It ", "runs."),
            text_answer("It ", "failed."),
            answer(&[call("call_2", "bash", start)]),
            text_answer("It ", "runs again."),
        ])
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        turn(&thread, "Start it.").await.0.unwrap();
        thread.wakes.set_row(BACKGROUND_WAKES_IN_A_ROW);

        thread.wake_due().await;
        let seen = RefCell::new(Vec::new());
        let exits = Cell::new(0);
        let sink = Listen::new(|event| {
            exits.set(exits.get() + usize::from(matches!(event, Event::BackgroundExited(_))));
            record(&seen, &event);
        });
        assert_eq!(thread.wake(&sink).await.result.unwrap(), Stop::EndTurn);
        let seen = seen.into_inner();
        assert_eq!(exits.get(), 1);
        assert!(
            matches!(&seen[..], [Seen::Started, Seen::Text(text)] if text.contains("50 times")),
            "{seen:?}"
        );
        assert!(!thread.wakes());
        assert_eq!(server.seen().len(), 2);

        turn(&thread, "Go on.").await.0.unwrap();
        let told = String::from_utf8(body(&server, 2)).unwrap();
        assert!(told.contains("exited with code 7"), "{told}");
        // The message lets commands start turns again.
        turn(&thread, "Once more.").await.0.unwrap();
        thread.wake_due().await;
        assert!(thread.wakes());
    });
}

/// The client has the id of each turn that it saw an update of, and may fork from it.
#[test]
fn a_turn_that_showed_an_exit_and_failed_can_be_forked_from() {
    for wakes in [false, true] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let command = "while [ ! -e go ]; do sleep 0.05; done; exit 7";
            let start = json!({"command": command, "background": true});
            let refused = || Reply::status(400, &[], r#"{"error":{"message":"No."}}"#);
            let server = FakeServer::start(vec![
                answer(&[call("call_1", "bash", start)]),
                text_answer("It ", "runs."),
                refused(),
                text_answer("Forked", "."),
            ])
            .await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            let commands = &thread.context.commands;
            turn(&thread, "Start it.").await.0.unwrap();
            std::fs::write(scratch.file("go"), "").unwrap();
            while !commands.running().is_empty() {
                commands.changed().await;
            }
            let sink = Listen::new(|_| {});
            let failed = match wakes {
                true => {
                    thread.wake_due().await;
                    thread.wake(&sink).await
                }
                false => thread.turn(prompt(2, "Go on."), &sink).await,
            };
            assert!(failed.result.is_err());

            let new = NewThread {
                id: super::super::new_id(),
                cwd: scratch.cwd().to_string_lossy().into_owned(),
                registration: None,
                settings: settings(Some("medium")),
            };
            let failed = failed.turn_id.unwrap();
            let fork = engine.fork(thread.id(), Some(&failed), new).await.unwrap();
            assert_eq!(turn(&fork, "Hello.").await.0, Ok(Stop::EndTurn));
        });
    }
}

#[test]
fn a_steer_into_a_wake_whose_answer_broke_is_not_kept_unless_the_model_got_it() {
    for api in [Api::ChatGpt, Api::Anthropic] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let start = json!({"command": "sleep 0.5", "background": true});
            let (started, runs, end, model) = match api {
                Api::Anthropic => {
                    let start = json!({"type": "tool_use", "id": "toolu_1", "name": "bash",
                        "input": start});
                    let says = |words: &str| {
                        Reply::blocks(&[json!({"type": "text", "text": words})], "end_turn")
                    };
                    let started = Reply::blocks(&[start], "tool_use");
                    (started, says("It runs."), says("Hi."), "claude-opus-5-6")
                }
                _ => (
                    answer(&[call("call_1", "bash", start)]),
                    text_answer("It ", "runs."),
                    text_answer("H", "i."),
                    "gpt-6.2",
                ),
            };
            let refused = Reply::status(400, &[], "{}");
            let replies = vec![started, runs, broken_answer(api), refused, end];
            let server = FakeServer::start(replies).await;
            let engine = engine_on(&scratch, server.url(), api);
            let settings = Settings {
                model: model.to_owned(),
                ..settings(Some("medium"))
            };
            let thread = new_thread_with(&engine, &scratch, None, settings).await;
            turn(&thread, "Start it.").await.0.unwrap();
            thread.wake_due().await;
            let seen = RefCell::new(Vec::new());
            let sink = Listen::new(|event| {
                if let Event::Text(_) = event {
                    assert!(thread.steer(prompt(2, "in French")).is_ok());
                }
                record(&seen, &event);
            });
            assert!(thread.wake(&sink).await.result.is_err());
            assert_eq!(server.seen().len(), 4);
            assert!(!seen.borrow().contains(&Seen::Kept(2)), "{api:?}");

            turn(&thread, "Go on.").await.0.unwrap();
            let sent = String::from_utf8(body(&server, 4)).unwrap();
            assert!(!sent.contains("in French"), "{sent}");
            assert_eq!(sent.matches("Background command ").count(), 1, "{sent}");
        });
    }
}

#[test]
fn a_hold_for_a_command_the_user_then_stops_does_not_hold_the_next_one() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let start = |command| json!({"command": command, "background": true});
        let server = FakeServer::start(vec![
            answer(&[
                call("call_1", "bash", start("sleep 0.3")),
                call("call_2", "bash", start("sleep 2")),
            ]),
            text_answer("Both ", "run."),
            text_answer("One ", "ended."),
        ])
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        turn(&thread, "Start both.").await.0.unwrap();
        while thread.context.commands.running().len() > 1 {
            thread.context.commands.changed().await;
        }
        let first = thread.context.commands.unlogged().remove(0).command_id;
        thread.interrupt();
        let exit = thread.stop_command(&first).await.unwrap();
        assert!(exit.is_some() && !thread.wakes());

        thread.wake_due().await;
        thread.wake(&Listen::new(|_| {})).await.result.unwrap();
        assert_eq!(server.seen().len(), 3);
    });
}

#[test]
fn a_command_the_user_stops_as_its_turn_starts_gets_no_request() {
    for stops_turn_too in [false, true] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let start = json!({"command": "sleep 0.5", "background": true});
            let server = FakeServer::start(vec![
                answer(&[call("call_1", "bash", start)]),
                text_answer("It ", "runs."),
                text_answer("It ", "ended."),
            ])
            .await;
            let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
            turn(&thread, "Start it.").await.0.unwrap();
            let task = thread.context.commands.running().remove(0).0;
            thread.wake_due().await;
            if stops_turn_too {
                thread.interrupt();
            }
            assert!(thread.stop_command(&task).await.unwrap().is_some());
            let ended = thread.wake(&Listen::new(|_| {})).await;
            assert_eq!(ended.result.unwrap(), Stop::EndTurn);
            assert_eq!(server.seen().len(), 2);

            turn(&thread, "And now?").await.0.unwrap();
            let told = String::from_utf8(body(&server, 2)).unwrap();
            assert_eq!(told.matches("Background command ").count(), 1, "{told}");
        });
    }
}

/// The close syncs once more, and that sync works, because Linux reports a lost line only once.
#[test]
fn a_close_fails_when_the_sync_of_a_commands_exit_did() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call(
                "call_1",
                "bash",
                json!({"command": "sleep 300", "background": true}),
            )]),
            text_answer("It ", "runs."),
        ])
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        turn(&thread, "Start it.").await.0.unwrap();
        thread.fail_next_sync();
        assert_eq!(thread.stop_commands().await.len(), 1);
        assert!(thread.close().await.is_err());
        assert!(thread.close().await.is_err(), "a second close");
    });
}

#[test]
fn a_close_leaves_the_exit_to_the_stop_that_waits_for_it() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call(
                "call_1",
                "bash",
                json!({"command": "sleep 300", "background": true}),
            )]),
            text_answer("It ", "runs."),
        ])
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        turn(&thread, "Start it.").await.0.unwrap();
        let task = thread.context.commands.running().remove(0).0;
        let (closed, exit) = join2(thread.close(), thread.stop_command(&task)).await;
        closed.unwrap();
        assert!(exit.unwrap().is_some());
    });
}
