//! What decides whether the end of a background command starts a turn that sends a request.

use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::task::Poll;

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

/// Runs `turn` until `reached`, and leaves it there.
async fn until(mut turn: Pin<&mut impl Future>, reached: impl Fn() -> bool) {
    poll_fn(|context| {
        if reached() {
            return Poll::Ready(());
        }
        assert!(turn.as_mut().poll(context).is_pending(), "the turn ended");
        Poll::Pending
    })
    .await;
}

#[test]
fn commands_that_end_one_after_another_are_not_told_again_after_a_compaction() {
    // At random the turn told of the last one before it logged that exit, and the compaction could
    // cut between the 2 lines.
    for _ in 0..8 {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let waits = |name| format!("until [ -e {name} ]; do sleep 0.01; done");
            let starts = ["one", "two", "three"].map(|name| {
                let start = json!({"command": waits(name), "background": true});
                call(name, "bash", start)
            });
            let server = FakeServer::start(vec![
                answer(&starts),
                answer(&[call("round", "bash", json!({"command": waits("round")}))]),
                text_answer("All ", "ended."),
                text_answer("SUM", "MARY"),
                text_answer("I ", "know."),
            ])
            .await;
            let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
            let commands = &thread.context.commands;
            let end = |name: &str| fs::write(thread.cwd().join(name), "").unwrap();
            let ended = async |task: &str| {
                while commands.runs(task) {
                    commands.changed().await;
                }
            };
            let log = scratch
                .home()
                .join(format!("sessions/{}.jsonl", thread.id()));
            let logged = |task: &str| {
                let exit = format!("{{\"commandId\":\"{task}\",\"exitCode\"");
                fs::read_to_string(&log).unwrap().contains(&exit)
            };

            {
                let mut telling = pin!(turn(&thread, "Start them."));
                until(telling.as_mut(), || server.seen().len() == 2).await;
                let tasks: Vec<String> = (commands.running().into_iter())
                    .map(|(task, _)| task)
                    .collect();
                // Each ends while the turn waits for the log to take the one before it.
                end("one");
                until(telling.as_mut(), || logged(&tasks[0])).await;
                end("two");
                ended(&tasks[1]).await;
                end("round");
                until(telling.as_mut(), || logged(&tasks[1])).await;
                end("three");
                ended(&tasks[2]).await;
                telling.await.0.unwrap();
            }
            let compacted = thread.compact(None, &Listen::new(|_| {})).await;
            compacted.result.unwrap();
            turn(&thread, "Go on.").await.0.unwrap();

            let notices = |index: usize| {
                let request = String::from_utf8(body(&server, index)).unwrap();
                request.matches("Background command ").count()
            };
            assert_eq!((notices(2), notices(4)), (3, 0));
        });
    }
}
