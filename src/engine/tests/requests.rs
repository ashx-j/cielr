//! The exact requests of the native routes, against the fake model server.

use std::time::SystemTime;

use serde_json::{Value, json};

use super::mcp::{ciel, connect};
use super::{
    LIMIT, Scratch, answer, body, call_in, engine_on, message, new_thread_with, settings, turn,
};
use crate::engine::{Listen, Settings, Stop, Thread, ToolSet};
use crate::model::Api;
use crate::model::testkit::{FakeServer, Reply, run};
use crate::prompt::SystemPrompt;
use crate::prompt::environment::environment;
use crate::tools;

/// The requests of a turn that finds a tool, a turn at another thinking level, and `/compact`,
/// next to the plan route's in `chatgpt_requests.txt`. That file ends its last one before the
/// input, whose words are `engine::compaction`'s.
fn conversation(api: Api) -> (Vec<String>, Vec<String>) {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            answer(&[call_in("ciel", "call_1", "tool_search", json!({}))]),
            answer(&[message("Found.")]),
            answer(&[message("Done.")]),
            answer(&[message("A summary.")]),
        ])
        .await;
        let ciel = ciel().await;
        let engine = engine_on(&scratch, server.url(), api);
        let settings = Settings {
            tools: ToolSet::None,
            ..settings(Some("medium"))
        };
        let thread = new_thread_with(&engine, &scratch, None, settings).await;
        connect(&thread, &ciel);
        assert_eq!(turn(&thread, "find \"it\"").await.0, Ok(Stop::EndTurn));
        thread.set_effort(Some("high"));
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let compacted = thread.compact(None, &Listen::new(|_| {})).await;
        assert_eq!(compacted.result, Ok(Stop::EndTurn));

        let text = |text: &str| serde_json::to_string(text).unwrap();
        let environment = environment(&scratch.cwd(), tools::shell(), SystemTime::now());
        let plan = include_str!("chatgpt_requests.txt")
            .replace("$SYSTEM", &text(SystemPrompt::plain().as_str()))
            .replace("$ENVIRONMENT", &text(&environment));
        let sent = (0..4).map(|index| String::from_utf8(body(&server, index)).unwrap());
        (sent.collect(), plan.lines().map(str::to_owned).collect())
    })
}

#[test]
fn chatgpt_requests_keep_their_bytes() {
    let (sent, plan) = conversation(Api::ChatGpt);
    assert_eq!(sent[..3], plan[..3]);
    assert!(sent[3].starts_with(&plan[3]), "{}", sent[3]);
}

#[test]
fn a_key_sends_the_plans_requests_and_leaves_its_summary_out_of_the_cache() {
    let (sent, plan) = conversation(Api::OpenAi);
    assert_eq!(sent[..3], plan[..3]);
    let summary = plan[3].replace(
        r#","input":["#,
        r#","prompt_cache_options":{"mode":"explicit"},"input":["#,
    );
    assert!(sent[3].starts_with(&summary), "{}", sent[3]);

    // The cached start: each request holds all of the one before, also across the discovery.
    for pair in sent[..3].windows(2) {
        let before = pair[0].strip_suffix("]}").unwrap();
        assert!(pair[1].starts_with(before), "{}", pair[1]);
    }
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn claude(effort: &str) -> Settings {
    Settings {
        model: "claude-opus-5-6".to_owned(),
        tools: ToolSet::ReadOnly,
        ..settings(Some(effort))
    }
}

fn messages(server: &FakeServer, index: usize) -> Vec<Value> {
    let body: Value = serde_json::from_slice(&body(server, index)).unwrap();
    body["messages"].as_array().unwrap().clone()
}

#[test]
fn an_anthropic_thread_only_adds_to_its_request_until_a_compaction() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let thinking = json!({"type": "thinking", "thinking": "I need a tool.",
            "signature": "c2lnbmVk"});
        let call = |id: &str, name: &str| {
            json!({"type": "tool_use", "id": id, "name": name,
            "input": {}})
        };
        let search = json!({"type": "server_tool_use", "id": "srvtoolu_1",
            "name": "tool_search_tool_bm25", "input": {"query": "pull request"}});
        let found = json!({"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_1",
            "content": {"type": "tool_search_tool_search_result", "tool_references": [
                {"type": "tool_reference", "tool_name": "mcp__ciel__open_pr"}]}});
        let first = [thinking.clone(), call("toolu_1", "mcp__ciel__tool_search")];
        let second = [search, found, call("toolu_2", "mcp__ciel__open_pr")];
        let server = FakeServer::start(vec![
            Reply::blocks(&first, "tool_use"),
            Reply::blocks(&second, "tool_use"),
            Reply::blocks(&[text("Opened.")], "end_turn"),
            Reply::blocks(&[thinking.clone(), text("Done.")], "end_turn"),
            Reply::blocks(&[text("A summary.")], "end_turn"),
            Reply::blocks(&[text("Sure.")], "end_turn"),
        ])
        .await;
        let ciel = ciel().await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        connect(&thread, &ciel);
        assert_eq!(turn(&thread, "open a PR").await.0, Ok(Stop::EndTurn));
        thread.set_effort(Some("high"));
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let compacted = thread.compact(None, &Listen::new(|_| {})).await;
        assert_eq!(compacted.result, Ok(Stop::EndTurn));
        assert_eq!(turn(&thread, "and now?").await.0, Ok(Stop::EndTurn));

        for index in 0..3 {
            let (before, after) = (body(&server, index), body(&server, index + 1));
            let after = String::from_utf8(after).unwrap();
            let before = String::from_utf8(before).unwrap();
            assert!(
                after.starts_with(before.strip_suffix("]}").unwrap()),
                "{after}"
            );
        }

        let front: Value = serde_json::from_slice(&body(&server, 3)).unwrap();
        let cached = json!({"type": "ephemeral"});
        assert_eq!(front["cache_control"], cached);
        assert_eq!(front["system"][0]["cache_control"], cached);
        assert_eq!(front["output_config"], json!({"effort": "medium"}));
        let tools = front["tools"].as_array().unwrap();
        let deferred = tools
            .iter()
            .position(|tool| tool["defer_loading"] == true)
            .unwrap();
        assert_eq!(tools[deferred]["name"], "mcp__ciel__tool_search");
        assert_eq!(tools[deferred - 1]["name"], "tool_search_tool_bm25");
        assert!(tools[..deferred].iter().any(|tool| tool["name"] == "read"));

        let environment = environment(&scratch.cwd(), tools::shell(), SystemTime::now());
        let result = |id: &str, output: &str| {
            json!({"type": "tool_result", "tool_use_id": id,
            "content": [text(output)]})
        };
        assert_eq!(
            json!(messages(&server, 3)),
            json!([
                {"role": "user", "content": [text("open a PR"), text(&environment)]},
                {"role": "assistant", "content": first},
                {"role": "user", "content": [result("toolu_1", "ran tool_search")]},
                {"role": "system", "content": [{"type": "tool_addition", "tool": {
                    "type": "tool_definition", "definition": {"name": "mcp__ciel__open_pr",
                        "description": "Opens a PR.", "defer_loading": true,
                        "input_schema": {"type": "object", "properties": {},
                            "additionalProperties": false}}}}]},
                {"role": "assistant", "content": second},
                {"role": "user", "content": [result("toolu_2", "ran open_pr")]},
                {"role": "assistant", "content": [text("Opened.")]},
                {"role": "user", "content": [text("go on")]},
                {"role": "system", "content": [], "output_config": {"effort": "high"}},
            ])
        );

        let summary = String::from_utf8(body(&server, 4)).unwrap();
        assert!(!summary.contains("cache_control"), "{summary}");
        assert!(
            summary.contains("[Assistant thinking]: I need a tool."),
            "{summary}"
        );
        let after = messages(&server, 5);
        assert_eq!(after[0]["role"], "user");
        assert!(after[0].to_string().contains("A summary."), "{after:?}");
        assert_eq!(after.last().unwrap()["content"], json!([text("and now?")]));
    });
}

#[test]
fn an_anthropic_turn_goes_on_after_a_pause_and_ends_at_a_refusal() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            Reply::blocks(&[text("Part 1.")], "pause_turn"),
            Reply::blocks(&[text("Part 2.")], "end_turn"),
            Reply::blocks(&[], "refusal"),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        assert_eq!(turn(&thread, "write").await.0, Ok(Stop::EndTurn));
        let last = messages(&server, 1).pop().unwrap();
        assert_eq!(
            last,
            json!({"role": "assistant", "content": [text("Part 1.")]})
        );
        assert_eq!(turn(&thread, "more").await.0, Ok(Stop::Refusal));
        assert_eq!(server.seen().len(), 3);
    });
}
