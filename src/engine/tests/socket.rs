//! Turns of route `chatgpt` over a WebSocket.

use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::compaction::{log_path, write_png};
use super::{LIMIT, Scratch, answer, call, engine_over, message, new_thread, prompt, turn};
use crate::engine::{Listen, Part, Stop, Thread};
use crate::model::testkit::{
    Came::{self, New, OverHttp, Whole},
    FakeServer, Reply, run,
};

fn reads(id: &str, path: &str) -> Reply {
    answer(&[call(id, "read", json!({"path": path}))])
}

fn says(text: &str) -> Reply {
    answer(&[message(text)])
}

/// 2 turns with results, images and a new thinking level. Gives how each request came and its body.
fn conversation(scratch: &Scratch, websocket: bool) -> Vec<(Came, String)> {
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            reads("call_1", "a.txt"),
            reads("call_2", "a.png"),
            says("Seen."),
            answer(&[
                call("call_3", "read", json!({"path": "a.txt"})),
                call("call_4", "read", json!({"path": "missing"})),
            ]),
            says("Done."),
            reads("call_5", "a.txt"),
            says("Higher."),
        ])
        .await;
        server.compares(websocket);
        let engine = engine_over(scratch, server.url(), websocket);
        let thread = new_thread(&engine, scratch, None).await;
        let mut look = prompt(1, "look \"here\"");
        look.parts.push(Part::Image {
            data: fs::read(scratch.file("a.png")).unwrap(),
            mime: "image/png",
        });
        let looked = thread.turn(look, &Listen::new(|_| {})).await;
        assert_eq!(looked.result, Ok(Stop::EndTurn));
        assert_eq!(turn(&thread, "and again").await.0, Ok(Stop::EndTurn));
        thread.set_effort(Some("high"));
        assert_eq!(turn(&thread, "higher").await.0, Ok(Stop::EndTurn));
        assert_eq!(server.handshakes(), usize::from(websocket));
        let seen = server.seen().into_iter();
        seen.map(|seen| (seen.came, String::from_utf8(seen.body).unwrap()))
            .collect()
    })
}

#[test]
fn a_thread_sends_1_whole_request_on_its_socket_until_a_setting_changes_and_the_history_of_http() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a.txt"), "some text").unwrap();
    write_png(&scratch, "a.png");
    let over_http = conversation(&scratch, false);
    let over_socket = conversation(&scratch, true);
    let came: Vec<Came> = over_socket.iter().map(|(came, _)| *came).collect();
    assert_eq!(came, [OverHttp, Whole, New, New, New, Whole, New]);
    for ((_, one), (_, other)) in over_socket.iter().zip(&over_http) {
        assert_eq!(one, other);
    }
}

/// Changes the first `Hi.` of the file to `Ho.` in its place, later than the step of the file system's
/// clock in which cielR last wrote to it.
fn edit(log: &Path) {
    std::thread::sleep(Duration::from_millis(50));
    let text = fs::read_to_string(log).unwrap();
    fs::write(log, text.replacen("Hi.", "Ho.", 1)).unwrap();
}

#[test]
fn a_log_that_something_else_changed_fails_the_turn_also_when_only_new_items_would_go_out() {
    let scratch = Scratch::new();
    fs::write(scratch.file("a.txt"), "some text").unwrap();
    run(LIMIT, async {
        // Between 2 turns, and in a turn right before cielR writes to the log itself.
        for within in [false, true] {
            let server = FakeServer::start((0..4).map(|_| says("Hi.")).collect()).await;
            server.compares(true);
            let engine = engine_over(&scratch, server.url(), true);
            let thread = new_thread(&engine, &scratch, None).await;
            assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            assert_eq!(server.came(), [OverHttp, Whole, New]);
            let log = log_path(&scratch, thread.id());
            if within {
                server.answer_first(move |seen| {
                    (seen.len() == 4).then(|| {
                        edit(&log);
                        reads("call_1", "a.txt")
                    })
                });
            } else {
                edit(&log);
            }
            let failure = turn(&thread, "and on").await.0.unwrap_err();
            let why = "something else changed it, resume the thread to read it again";
            assert!(failure.message.contains(why), "{failure:?}");
            assert_eq!(server.seen().len(), 3 + usize::from(within));
        }
    });
}

#[test]
fn a_log_that_only_looks_changed_costs_1_whole_request() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start((0..5).map(|_| says("Hi.")).collect()).await;
        server.compares(true);
        let engine = engine_over(&scratch, server.url(), true);
        let thread = new_thread(&engine, &scratch, None).await;
        let ask = async || assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
        ask().await;
        ask().await;
        // Long enough for a system that notes the time of a write later.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        ask().await;
        let log = File::options()
            .write(true)
            .open(log_path(&scratch, thread.id()));
        let later = SystemTime::now() + Duration::from_secs(5);
        log.unwrap().set_modified(later).unwrap();
        ask().await;
        ask().await;
        assert_eq!(server.came(), [OverHttp, Whole, New, Whole, New]);
    });
}
