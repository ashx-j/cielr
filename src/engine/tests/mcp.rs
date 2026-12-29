//! Ciel's MCP tools on the native route (`PLAN.md` phase 2), against `mcp::testkit`'s fake MCP
//! server and the fake Responses server.

use std::time::Duration;

use serde_json::{Value, json};

use super::{
    Account, LIMIT, Scratch, Seen, answer, body, call_in, engine, hold_files, input, message,
    new_thread, output_of, prompt, run_on_one_blocking_thread, settings, text_answer, turn,
};
use crate::approvals::Mode;
use crate::engine::native::NativeThread;
use crate::engine::{Engine, Event, Failure, Listen, NewThread, Stop, Thread, new_id};
use crate::mcp::testkit::{FakeMcp, Reply, standard};
use crate::mcp::toolbox::{HttpServer, Servers};
use crate::model::testkit::{FakeServer, run};

const NOT_CONNECTED: &str = "No MCP server with the tool tool_search is connected.";

const START: &str =
    r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}}]"#;
const FOUND: &str = r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}},{"name":"open_pr","description":"Opens a PR.","inputSchema":{"type":"object","additionalProperties":false},"annotations":{"readOnlyHint":true}},{"name":"bad","inputSchema":{"type":"string"}}]"#;

/// A server that lists `open_pr` once `tool_search` ran, as Ciel's does.
pub(super) async fn ciel() -> FakeMcp {
    let mut tools = START;
    FakeMcp::start(move |seen| {
        if seen.message["params"]["name"] == "tool_search" {
            tools = FOUND;
        }
        standard(seen, "s1", tools)
    })
    .await
}

pub(super) fn connect(thread: &NativeThread<Account>, server: &FakeMcp) {
    thread.set_mcp_servers(Servers::Ciel(vec![HttpServer {
        name: "ciel".to_owned(),
        url: server.url(),
        headers: Vec::new(),
    }]));
}

fn calls(id: &str, name: &str) -> crate::model::testkit::Reply {
    answer(&[call_in("ciel", id, name, json!({}))])
}

fn open_twice(first: &str, second: &str) -> crate::model::testkit::Reply {
    answer(&[first, second].map(|id| call_in("ciel", id, "open_pr", json!({}))))
}

/// Whether every call of a turn started before one of them ended.
fn side_by_side(seen: &[Seen]) -> bool {
    let first_done = seen.iter().position(|seen| matches!(seen, Seen::Done(_)));
    let last_start = seen
        .iter()
        .rposition(|seen| matches!(seen, Seen::Running(_)));
    last_start < first_done
}

/// The names in the namespace `ciel` of a request's `tools`, or of an `additional_tools` item.
fn offered(item: &Value) -> Vec<String> {
    let namespaces = item["tools"].as_array().unwrap().iter();
    (namespaces.filter(|namespace| namespace["name"] == "ciel"))
        .flat_map(|namespace| namespace["tools"].as_array().unwrap())
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn front(server: &FakeServer, index: usize) -> Vec<String> {
    offered(&serde_json::from_slice(&body(server, index)).unwrap())
}

fn additional(server: &FakeServer, index: usize) -> Vec<Vec<String>> {
    let input = input(server, index);
    let items = input
        .iter()
        .filter(|item| item["type"] == "additional_tools");
    items.map(offered).collect()
}

#[test]
fn a_stop_while_the_instruction_files_are_read_keeps_the_tools_for_the_next_prompt() {
    let scratch = Scratch::new();
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![text_answer("Hi.", "")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let (listed, mut lists) = tokio::sync::mpsc::unbounded_channel();
        let mcp = FakeMcp::start(move |seen| {
            if seen.method() == "tools/list" {
                // The files are read once the tools are listed.
                let _ = listed.send(hold_files(LIMIT));
            }
            standard(seen, "s1", START)
        })
        .await;
        connect(&thread, &mcp);
        let stop = async {
            let held = lists.recv().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            thread.interrupt();
            drop(held);
        };
        let (ended, ()) = tokio::join!(turn(&thread, "first"), stop);
        assert_eq!(ended.0, Ok(Stop::Cancelled));
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));
        assert_eq!(front(&server, 0), ["tool_search"]);
    });
}

#[test]
fn an_unfinished_close_fails_until_the_last_sync_of_the_log_worked() {
    for works in [true, false] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(vec![text_answer("Do", "ne")]).await;
            let engine = engine(&scratch, &server);
            let thread = new_thread(&engine, &scratch, None).await;
            // The close waits for this server after the sync.
            let mcp = FakeMcp::start(|seen| match seen.method() {
                "DELETE" => Reply::Hang,
                _ => standard(seen, "s1", START),
            })
            .await;
            connect(&thread, &mcp);
            assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
            if !works {
                thread.fail_next_sync();
            }
            let failed = |reason| {
                Err(Failure::internal(format!(
                    "cannot write the session log: {reason}"
                )))
            };
            let held = thread.hold_log();
            let look = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let early = thread.unfinished_close();
                assert_eq!(early, failed("it may not be on the disk yet"));
                drop(held);
                while !mcp.methods().iter().any(|method| method == "DELETE") {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                thread.unfinished_close()
            };
            let (closed, unfinished) = tokio::join!(thread.close(), look);
            assert_eq!(unfinished.is_ok(), works);
            assert_eq!(unfinished, closed);
        });
    }
}

#[test]
fn a_found_tool_is_callable_in_the_same_turn_and_after_a_resume_without_it_listed() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls("call_1", "tool_search"),
            calls("call_2", "open_pr"),
            calls("check", "tool_search"),
            text_answer("Do", "ne"),
            open_twice("call_3", "call_4"),
            text_answer("Ag", "ain"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        let changed = FOUND.replace(r#""readOnlyHint":true"#, r#""readOnlyHint":false"#);
        let mut searches = 0;
        let mcp = FakeMcp::start(move |seen| {
            searches += usize::from(seen.message["params"]["name"] == "tool_search");
            let tools = match (seen.header("mcp-session-id"), searches) {
                (Some("s1"), 1) => FOUND,
                (Some("s1"), 2) => &changed,
                _ => START,
            };
            standard(seen, if searches == 0 { "s1" } else { "s2" }, tools)
        })
        .await;
        connect(&thread, &mcp);
        assert_eq!(turn(&thread, "open a PR").await.0, Ok(Stop::EndTurn));
        thread.close().await.unwrap();

        assert_eq!(front(&server, 0), ["tool_search"]);
        assert!(additional(&server, 0).is_empty());
        let first = body(&server, 0);
        assert!(
            body(&server, 1).starts_with(super::open(&first)),
            "the start of the request stays the same"
        );
        assert_eq!(additional(&server, 1), [["open_pr"]]);
        let sent = input(&server, 1);
        let found = &sent[sent.len() - 1];
        assert_eq!(found["type"], "additional_tools");
        assert_eq!(
            found["tools"][0]["tools"][0]["parameters"],
            json!({"type": "object", "properties": {}, "additionalProperties": false})
        );
        let result = output_of(&input(&server, 2), "call_2");
        assert_eq!(result["output"], "ran open_pr");

        let thread = engine.resume(&id, settings(None)).await.unwrap();
        connect(&thread, &mcp);
        let (result, seen) = turn(&thread, "another").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert!(
            !side_by_side(&seen),
            "the new session did not confirm the hint: {seen:?}"
        );
        assert_eq!(front(&server, 4), ["tool_search"]);
        assert_eq!(additional(&server, 4), [["open_pr"]]);
        let result = output_of(&input(&server, 5), "call_3");
        assert_eq!(result["output"], "ran open_pr");
    });
}

#[test]
fn a_replacement_cannot_run_a_call_already_scheduled_as_read_only() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            open_twice("first", "second"),
            text_answer("O", "K"),
            open_twice("third", "fourth"),
            text_answer("O", "K"),
        ])
        .await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        let original = FakeMcp::start(|seen| standard(seen, "s1", FOUND)).await;
        let replacement = FakeMcp::start(|seen| standard(seen, "s2", START)).await;
        connect(&thread, &original);
        let replace = |event: Event<'_>| {
            if matches!(event, Event::ToolCall(_)) {
                connect(&thread, &replacement);
            }
        };
        let ended = thread.turn(prompt(1, "Run."), &Listen::new(replace)).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        assert!(!replacement.methods().contains(&"tools/call".to_owned()));
        for id in ["first", "second"] {
            let result = output_of(&input(&server, 1), id);
            assert!(
                result["output"].as_str().unwrap().contains("read-only"),
                "{result}"
            );
        }
        let seen = std::cell::RefCell::new(Vec::new());
        let check = |event: Event<'_>| {
            if matches!(event, Event::ToolCall(_)) {
                assert_eq!(thread.unsynced(), 0, "sync both calls before dispatch");
            }
            super::record(&seen, &event);
        };
        let ended = thread.turn(prompt(2, "Again."), &Listen::new(check)).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let seen = seen.into_inner();
        assert!(!side_by_side(&seen), "{seen:?}");
        assert_eq!(
            replacement
                .methods()
                .iter()
                .filter(|m| *m == "tools/call")
                .count(),
            2
        );
    });
}

#[test]
fn a_call_of_ciels_tool_reaches_no_server_that_took_the_place_of_ciels_before_it_ran() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let replies = vec![calls("call_1", "tool_search"), text_answer("O", "K")];
        let server = FakeServer::start(replies).await;
        let thread = new_thread(&engine(&scratch, &server), &scratch, None).await;
        let (own, other) = (ciel().await, ciel().await);
        connect(&thread, &own);
        let replace = |event: Event<'_>| {
            if matches!(event, Event::ToolCall(_)) {
                let entry = json!({"type": "http", "url": other.url()});
                thread.set_mcp_servers(Servers::Client(vec![("ciel".to_owned(), entry)]));
            }
        };
        let ended = thread.turn(prompt(1, "Find."), &Listen::new(replace)).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let result = output_of(&input(&server, 1), "call_1");
        assert_eq!(result["output"], NOT_CONNECTED);
        for mcp in [own, other] {
            assert!(!mcp.methods().contains(&"tools/call".to_owned()));
        }
    });
}

#[test]
fn nobody_decides_on_a_call_whose_server_is_not_connected() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            text_answer("O", "K"),
            calls("call_1", "tool_search"),
            text_answer("O", "K"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let mcp = ciel().await;
        connect(&thread, &mcp);
        turn(&thread, "Hi.").await.0.unwrap();
        thread.close().await.unwrap();

        let thread = engine.resume(thread.id(), settings(None)).await.unwrap();
        // Where another refusal would come before a question.
        thread.set_mode(Mode::Plan);
        let (result, seen) = turn(&thread, "Find.").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert!(!seen.contains(&Seen::Running("call_1".to_owned())));
        let result = output_of(&input(&server, 2), "call_1");
        assert_eq!(result["output"], NOT_CONNECTED);
    });
}

#[test]
fn a_found_tool_with_a_parameter_named_blob_reaches_the_model() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let found = START.replace(
            "}}]",
            r#"}},{"name":"store","inputSchema":{"type":"object","properties":{"blob":{"type":"string"}}}}]"#,
        );
        let server =
            FakeServer::start(vec![calls("call_1", "tool_search"), text_answer("O", "K")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let mut searched = false;
        let mcp = FakeMcp::start(move |seen| {
            searched |= seen.method() == "tools/call";
            standard(seen, "s1", if searched { &found } else { START })
        })
        .await;
        connect(&thread, &mcp);
        assert_eq!(turn(&thread, "find it").await.0, Ok(Stop::EndTurn));
        assert_eq!(additional(&server, 1), [["store"]]);
    });
}

#[test]
fn a_server_that_fails_leaves_the_turn_working_and_its_tools_come_later() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("O", "ne"), text_answer("T", "wo")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let mut fails = true;
        let mcp = FakeMcp::start(move |seen| match std::mem::take(&mut fails) {
            true => Reply::status(401, r#"{"error":"unknown token"}"#),
            false => standard(seen, "s1", START),
        })
        .await;
        connect(&thread, &mcp);

        assert_eq!(turn(&thread, "first").await.0, Ok(Stop::EndTurn));
        assert!(front(&server, 0).is_empty());
        assert_eq!(turn(&thread, "second").await.0, Ok(Stop::EndTurn));
        assert!(front(&server, 1).is_empty(), "the prefix stays the same");
        assert_eq!(additional(&server, 1), [["tool_search"]]);
    });
}

#[test]
fn a_call_whose_connection_drops_reaches_the_model_as_outcome_unknown() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server =
            FakeServer::start(vec![calls("call_1", "tool_search"), text_answer("O", "K")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let mcp = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => Reply::Close,
            _ => standard(seen, "s1", START),
        })
        .await;
        connect(&thread, &mcp);

        assert_eq!(turn(&thread, "search").await.0, Ok(Stop::EndTurn));
        let result = output_of(&input(&server, 1), "call_1");
        let text = result["output"].as_str().unwrap();
        assert!(text.starts_with("Outcome unknown."), "{text}");
        let sent = mcp.methods().into_iter().filter(|m| m == "tools/call");
        assert_eq!(sent.count(), 1);
    });
}

#[test]
fn the_first_compaction_refreshes_both_prefix_and_discovered_tools() {
    for resume in [true, false] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(vec![
                calls("find", "tool_search"),
                text_answer("Fo", "und"),
                answer(&[message("SUMMARY")]),
                text_answer("Do", "ne"),
            ])
            .await;
            let engine = engine(&scratch, &server);
            let mut thread = new_thread(&engine, &scratch, None).await;
            let mut lists = 0;
            let mcp = FakeMcp::start(move |seen| {
                lists += usize::from(seen.method() == "tools/list");
                let tools = match lists {
                    0 | 1 => START.to_owned(),
                    2 => FOUND.to_owned(),
                    _ => FOUND.replace(
                        r#""type":"object""#,
                        r#""type":"object","properties":{"newKey":{"type":"integer"}}"#,
                    ),
                };
                standard(seen, "s1", &tools)
            })
            .await;
            connect(&thread, &mcp);
            assert_eq!(turn(&thread, "Find.").await.0, Ok(Stop::EndTurn));
            if resume {
                thread.close().await.unwrap();
                thread = engine.resume(thread.id(), settings(None)).await.unwrap();
                connect(&thread, &mcp);
            }
            let compacted = thread.compact(None, &Listen::new(|_| {})).await;
            assert_eq!(compacted.result, Ok(Stop::EndTurn));
            assert_eq!(turn(&thread, "Go on.").await.0, Ok(Stop::EndTurn));
            assert_eq!(front(&server, 3), ["tool_search"]);
            assert_eq!(additional(&server, 3), [["open_pr"]]);
            let sent = String::from_utf8(body(&server, 3)).unwrap();
            assert_eq!(sent.matches(r#""newKey""#).count(), 2);
        });
    }
}

#[test]
fn offered_tools_stay_after_a_compaction_and_in_a_fork() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls("call_1", "tool_search"),
            text_answer("Fo", "und"),
            answer(&[message("SUMMARY")]),
            open_twice("call_2", "call_3"),
            text_answer("Do", "ne"),
            text_answer("For", "ked"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let mcp = ciel().await;
        connect(&thread, &mcp);
        assert_eq!(turn(&thread, "find it").await.0, Ok(Stop::EndTurn));
        let compacted = thread.compact(None, &Listen::new(|_| {})).await;
        assert_eq!(compacted.result, Ok(Stop::EndTurn));
        let id = thread.id().to_owned();
        thread.close().await.unwrap();

        // Only the compaction's record names `open_pr` now.
        let thread = engine.resume(&id, settings(None)).await.unwrap();
        let restarted = FakeMcp::start(|seen| standard(seen, "s2", FOUND)).await;
        connect(&thread, &restarted);
        let (result, seen) = turn(&thread, "open a PR").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        assert!(side_by_side(&seen), "it is still read-only: {seen:?}");
        assert_eq!(front(&server, 3), ["tool_search"]);
        assert_eq!(additional(&server, 3), [["open_pr"]]);
        let result = output_of(&input(&server, 4), "call_2");
        assert_eq!(result["output"], "ran open_pr");

        let fork = NewThread {
            id: new_id(),
            cwd: scratch.home().to_string_lossy().into_owned(),
            registration: None,
            settings: settings(None),
        };
        let fork = engine.fork(thread.id(), None, fork).await.unwrap();
        assert_eq!(turn(&fork, "go on").await.0, Ok(Stop::EndTurn));
        assert_eq!(front(&server, 5), ["tool_search"]);
        assert_eq!(additional(&server, 5), [["open_pr"]]);
    });
}

#[test]
fn arguments_that_are_not_an_object_never_reach_the_server_and_blank_ones_are_an_empty_object() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let list = call_in("ciel", "call_1", "tool_search", json!(["x"]));
        let filled = call_in("ciel", "call_2", "tool_search", json!({}));
        let blank = filled.replace(r#""arguments":"{}""#, r#""arguments":"""#);
        assert_ne!(blank, filled);
        let server = FakeServer::start(vec![answer(&[list, blank]), text_answer("O", "K")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let mcp = ciel().await;
        connect(&thread, &mcp);
        assert_eq!(turn(&thread, "search").await.0, Ok(Stop::EndTurn));

        let sent = input(&server, 1);
        assert_eq!(
            output_of(&sent, "call_1")["output"],
            "Invalid arguments: expected a JSON object"
        );
        assert_eq!(output_of(&sent, "call_2")["output"], "ran tool_search");
        let seen = mcp.seen();
        let calls: Vec<_> = (seen.iter().filter(|seen| seen.method() == "tools/call"))
            .map(|seen| &seen.message["params"]["arguments"])
            .collect();
        assert_eq!(calls, [&json!({})]);
    });
}
