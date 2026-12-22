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
