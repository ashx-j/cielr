//! Ciel's MCP tools on the native route (`PLAN.md` phase 2), against `mcp::testkit`'s fake MCP
//! server and the fake Responses server.

use serde_json::{Value, json};

use super::{
    Account, LIMIT, Scratch, Seen, answer, body, call_in, engine, input, message, new_thread,
    output_of, settings, text_answer, turn,
};
use crate::engine::native::NativeThread;
use crate::engine::{Engine, Listen, NewThread, Stop, Thread, new_id};
use crate::mcp::testkit::{FakeMcp, Reply, standard};
use crate::mcp::toolbox::HttpServer;
use crate::model::testkit::{FakeServer, run};

const START: &str =
    r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}}]"#;
const FOUND: &str = r#"[{"name":"tool_search","description":"Finds tools.","inputSchema":{"type":"object"}},{"name":"open_pr","description":"Opens a PR.","inputSchema":{"type":"object","additionalProperties":false},"annotations":{"readOnlyHint":true}},{"name":"bad","inputSchema":{"type":"string"}}]"#;

/// A server that lists `open_pr` once `tool_search` ran, as Ciel's does.
async fn ciel() -> FakeMcp {
    let mut tools = START;
    FakeMcp::start(move |seen| {
        if seen.message["params"]["name"] == "tool_search" {
            tools = FOUND;
        }
        standard(seen, "s1", tools)
    })
    .await
}

fn connect(thread: &NativeThread<Account>, server: &FakeMcp) {
    thread.set_mcp_servers(vec![HttpServer {
        name: "ciel".to_owned(),
        url: server.url(),
        headers: Vec::new(),
    }]);
}

fn calls(id: &str, name: &str) -> crate::model::testkit::Reply {
    answer(&[call_in("ciel", id, name, json!({}))])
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
fn a_found_tool_is_callable_in_the_same_turn_and_after_a_resume_without_it_listed() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls("call_1", "tool_search"),
            calls("call_2", "open_pr"),
            text_answer("Do", "ne"),
            answer(&[
                call_in("ciel", "call_3", "open_pr", json!({})),
                call_in("ciel", "call_4", "open_pr", json!({})),
            ]),
            text_answer("Ag", "ain"),
        ])
        .await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        let id = thread.id().to_owned();
        let mcp = ciel().await;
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
        let restarted = FakeMcp::start(|seen| standard(seen, "s2", START)).await;
        connect(&thread, &restarted);
        let (result, seen) = turn(&thread, "another").await;
        assert_eq!(result, Ok(Stop::EndTurn));
        let first_done = seen.iter().position(|seen| matches!(seen, Seen::Done(_)));
        let last_start = seen
            .iter()
            .rposition(|seen| matches!(seen, Seen::Running(_)));
        assert!(last_start < first_done, "it is still read-only: {seen:?}");
        assert_eq!(front(&server, 3), ["tool_search"]);
        assert_eq!(additional(&server, 3), [["open_pr"]]);
        let result = output_of(&input(&server, 4), "call_3");
        assert_eq!(result["output"], "ran open_pr");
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
fn offered_tools_stay_after_a_compaction_and_in_a_fork() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls("call_1", "tool_search"),
            text_answer("Fo", "und"),
            answer(&[message("SUMMARY")]),
            calls("call_2", "open_pr"),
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

        assert_eq!(turn(&thread, "open a PR").await.0, Ok(Stop::EndTurn));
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
