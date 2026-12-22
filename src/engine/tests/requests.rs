//! The exact requests of the native routes, against the fake Responses server.

use std::time::SystemTime;

use serde_json::json;

use super::mcp::{ciel, connect};
use super::{
    LIMIT, Scratch, answer, body, call_in, engine, message, new_thread_with, settings, turn,
};
use crate::engine::{Listen, Settings, Stop, Thread, ToolSet};
use crate::model::testkit::{FakeServer, run};
use crate::prompt::SystemPrompt;
use crate::prompt::environment::environment;
use crate::tools;

/// The requests of a turn that finds a tool, a turn at another thinking level, and `/compact`,
/// next to the plan route's in `chatgpt_requests.txt`. That file ends its last one before the
/// input, whose words are `engine::compaction`'s.
fn conversation() -> (Vec<String>, Vec<String>) {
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
        let engine = engine(&scratch, &server);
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
    let (sent, plan) = conversation();
    assert_eq!(sent[..3], plan[..3]);
    assert!(sent[3].starts_with(&plan[3]), "{}", sent[3]);
}
