//! The user's own MCP servers in `cielr acp`, against `mcp::testkit`'s stdio server.

use super::*;
use crate::mcp::testkit::{starts, stdio_entry};
use crate::tools::test_support::dead;

fn find() -> Value {
    json!({"namespace": "mcp", "name": "find_tools", "arguments": {"query": "echo"}})
}

fn echo() -> Value {
    json!({"namespace": "files", "name": "echo", "arguments": {}})
}

/// The user's "Use it in this session".
fn use_once(form: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": form["id"], "result": {
        "action": "accept", "content": {"q1": "once"},
        "_meta": {"cielr": {"answer": {"from": "user"}}}}})
}

fn status_of_last_call(lines: &[Value]) -> &Value {
    let last = lines.iter().rfind(|line| kind(line) == "tool_call_update");
    &last.unwrap()["params"]["update"]["status"]
}

#[test]
fn a_users_stdio_server_asks_in_ask_is_reviewed_in_auto_refused_in_plan_and_gone_after_close() {
    let scratch = Scratch::new();
    let log = scratch.dir.join("starts");
    let servers = json!({"mcpServers": {"files": stdio_entry(&log)}});
    scratch.write("home/mcp.json", &servers.to_string());
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            calls_reply(1, json!([echo()])),
            text_reply("Done."),
            calls_reply(3, json!([echo()])),
            allow_reply(),
            text_reply("Done."),
            calls_reply(6, json!([echo(), find()])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Echo.")])
            .await;
        let asked = acp.next_where(asks_permission).await;
        assert_eq!(asked["params"]["toolCall"]["title"], "files.echo");
        assert_eq!(starts(&log).len(), 1, "only the search started it, to list");
        acp.send(&[permission_answer(&asked, "allow_once")]).await;
        let lines = acp.lines_until(|line| line["id"] == 1073741826).await;
        assert_eq!(status_of_last_call(&lines), "completed");
        let child = *starts(&log).last().unwrap();
        assert!(!dead(child));

        acp.set_option(1073741827, &session, "mode", "auto").await;
        acp.send(&[prompt_request(1073741828, &session, "Echo.")])
            .await;
        let lines = acp.lines_until(|line| line["id"] == 1073741828).await;
        assert!(!lines.iter().any(asks_permission), "{lines:?}");
        assert!(review_text(&server, 4).contains("files.echo"));

        acp.set_option(1073741829, &session, "mode", "plan").await;
        acp.send(&[prompt_request(1073741830, &session, "Echo.")])
            .await;
        let lines = acp.lines_until(|line| line["id"] == 1073741830).await;
        assert!(!lines.iter().any(asks_permission), "{lines:?}");
        let ends = lines.iter().filter(|line| kind(line) == "tool_call_update");
        let ends: Vec<_> = ends
            .map(|line| &line["params"]["update"]["status"])
            .collect();
        assert_eq!(ends, ["failed", "failed"]);

        acp.close_session(1073741831, &session).await;
        assert!(dead(child), "the child ended with the session");
        assert_eq!(starts(&log).len(), 2);
        acp.end().await;

        let bodies = model_bodies(&server);
        let front = |index: usize| {
            let body: Value = serde_json::from_str(&bodies[index]).unwrap();
            body["tools"].to_string()
        };
        assert!(front(0).contains("find_tools") && !front(0).contains("echo"));
        assert!(
            [1, 2, 3, 5, 6, 7]
                .iter()
                .all(|index| front(*index) == front(0))
        );
        assert!(!bodies.iter().any(|body| body.contains("token-very-secret")));
    });
}

#[test]
fn a_projects_server_waits_for_the_users_answer_also_in_full_access() {
    let scratch = Scratch::new();
    let log = scratch.dir.join("starts");
    let servers = json!({"mcpServers": {"files": stdio_entry(&log)}});
    scratch.write("work/.cielr/mcp.json", &servers.to_string());
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            calls_reply(1, json!([echo()])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.set_option(1073741826, &session, "mode", "full").await;
        acp.send(&[prompt_request(1073741827, &session, "Echo.")])
            .await;
        let form = (acp.next_where(|line| line["method"] == "elicitation/create")).await;
        let question = &form["params"]["requestedSchema"]["properties"]["q1"]["description"];
        let question = question.as_str().unwrap();
        assert!(question.contains("mcp::testkit::stdio_child --exact"));
        assert!(question.contains("CIELR_TEST_MCP_SECRET=token-very-secret"));
        assert!(starts(&log).is_empty(), "it waits for the answer");
        acp.send(&[use_once(&form)]).await;
        let lines = acp.lines_until(|line| line["id"] == 1073741827).await;
        assert!(!lines.iter().any(asks_permission), "{lines:?}");
        assert_eq!(status_of_last_call(&lines), "completed");
        assert_eq!(starts(&log).len(), 2);
        acp.end().await;
        assert!(starts(&log).into_iter().all(dead));
    });
}

#[test]
fn a_switch_to_plan_while_the_form_is_open_starts_nothing() {
    let scratch = Scratch::new();
    let log = scratch.dir.join("starts");
    let servers = json!({"mcpServers": {"files": stdio_entry(&log)}});
    scratch.write("work/.cielr/mcp.json", &servers.to_string());
    run(LIMIT, async {
        let replies = vec![calls_reply(0, json!([find()])), text_reply("Done.")];
        let server = FakeServer::start(replies).await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Echo.")])
            .await;
        let form = (acp.next_where(|line| line["method"] == "elicitation/create")).await;
        acp.set_option(1073741827, &session, "mode", "plan").await;
        acp.send(&[use_once(&form)]).await;
        let lines = acp.lines_until(|line| line["id"] == 1073741826).await;
        assert_eq!(status_of_last_call(&lines), "failed");
        assert!(starts(&log).is_empty());
        acp.end().await;
    });
}
