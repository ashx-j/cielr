//! The user's own MCP servers in `cielr acp`, against `mcp::testkit`'s stdio server.

use super::*;
use crate::mcp::testkit::{FakeMcp, Reply as McpReply, Seen, standard, starts, stdio_entry};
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
fn blank_arguments_for_a_required_field_fail_before_permission() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let tools = json!([{"name":"echo", "inputSchema":{
            "type":"object", "properties":{"q":{"type":"string"}}, "required":["q"]
        }}])
        .to_string();
        let web = FakeMcp::start(move |seen| standard(seen, "s1", &tools)).await;
        let servers = json!({"mcpServers":{"files":{"type":"http","url":web.url()}}});
        scratch.write("home/mcp.json", &servers.to_string());
        let mut events = Vec::new();
        for (i, arguments) in ["", " ", "[]", r#"{"q":"hello"}"#].iter().enumerate() {
            events.push(
                json!({"type":"response.output_item.done", "output_index":i, "item":{
                    "type":"function_call","id":format!("fc_{i}"),"call_id":format!("call_{i}"),
                    "namespace":"files","name":"echo","arguments":arguments,"status":"completed"
                }})
                .to_string(),
            );
        }
        events.push(
            r#"{"type":"response.completed","response":{"id":"resp","status":"completed"}}"#
                .to_owned(),
        );
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            Reply::sse(&events.iter().map(String::as_str).collect::<Vec<_>>()),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Echo.")])
            .await;
        let lines = acp.lines_until(asks_permission).await;
        let inputs: Vec<_> = lines
            .iter()
            .filter(|line| kind(line) == "tool_call")
            .map(|line| &line["params"]["update"]["rawInput"])
            .collect();
        let valid = json!({"q":"hello"});
        assert_eq!(&inputs[1..], [&json!(""), &json!(" "), &json!([]), &valid]);
        let failed = lines
            .iter()
            .filter(|line| line["params"]["update"]["status"] == "failed");
        assert_eq!(failed.count(), 3);
        let asked = lines.last().unwrap();
        assert_eq!(asked["params"]["toolCall"]["rawInput"], valid);
        acp.send(&[permission_answer(asked, "allow_once")]).await;
        let rest = acp.lines_until(|line| line["id"] == 1073741826).await;
        assert_eq!(status_of_last_call(&rest), "completed");
        let seen = web.seen();
        let calls: Vec<_> = seen
            .iter()
            .filter(|seen| seen.method() == "tools/call")
            .map(|seen| &seen.message["params"]["arguments"])
            .collect();
        assert_eq!(calls, [&valid]);
        acp.end().await;
    });
}

#[test]
fn mcp_failures_reach_the_card_and_the_model_even_after_resume() {
    use crate::limits::IMAGE_MAX_BYTES;
    use base64::Engine as _;
    let scratch = Scratch::new();
    run(LIMIT, async {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let web = FakeMcp::start(move |seen| {
            if seen.method() != "tools/call" {
                return standard(seen, "s1", r#"[{"name":"echo","inputSchema":{"type":"object"}}]"#);
            }
            let result = match seen.message["params"]["arguments"]["case"].as_str().unwrap() {
                "empty" => json!({"isError":true,"content":[]}),
                "image" => json!({"isError":true,"content":[{"type":"image","data":png}]}),
                "large" => {
                    let data = crate::image::BASE64.encode(vec![0;IMAGE_MAX_BYTES+1]);
                    json!({"content":[{"type":"image","data":data}]})
                }
                case => json!({"isError":case == "failed","content":[{"type":"text","text":"job scheduled"}],
                    "structuredContent":{"jobId":"job_123"}}),
            };
            McpReply::result(seen, &result.to_string())
        }).await;
        let servers = json!({"mcpServers":{"files":{"type":"http","url":web.url()}}});
        scratch.write("home/mcp.json", &servers.to_string());
        let calls = ["ok", "failed", "empty", "image", "large"]
            .map(|case| json!({"namespace":"files","name":"echo","arguments":{"case":case}}));
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            calls_reply(1, json!(calls)),
            text_reply("Done."),
            text_reply("Again."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.set_option(1073741826, &session, "mode", "full").await;
        acp.send(&[prompt_request(1073741827, &session, "Echo.")])
            .await;
        let lines = acp.lines_until(|line| line["id"] == 1073741827).await;
        let statuses: Vec<_> = lines
            .iter()
            .filter(|line| kind(line) == "tool_call_update")
            .filter_map(|line| line["params"]["update"]["status"].as_str())
            .filter(|status| *status != "in_progress")
            .collect();
        assert_eq!(
            statuses,
            [
                "completed",
                "completed",
                "failed",
                "failed",
                "failed",
                "failed"
            ]
        );
        acp.close_session(1073741828, &session).await;
        resume(&mut acp, 1073741829, &session, &scratch).await;
        acp.prompt(1073741830, &session, "Again.").await;
        acp.end().await;
        let requests = model_bodies(&server);
        assert_eq!(requests.len(), 4);
        for body in &requests[2..] {
            let body: Value = serde_json::from_str(body).unwrap();
            let results: Vec<_> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .map(|item| &item["output"])
                .collect();
            assert_eq!(results[1], "job scheduled\n{\"jobId\":\"job_123\"}");
            assert_eq!(
                results[2],
                "[MCP tool failed]\njob scheduled\n{\"jobId\":\"job_123\"}"
            );
            assert_eq!(results[3], "[MCP tool failed]");
            assert_eq!(results[4][0]["text"], "[MCP tool failed]");
            assert!(results[4][1]["image_url"].as_str().unwrap().ends_with(png));
            assert!(results[5].as_str().unwrap().contains("larger than"));
        }
    });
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
        let review = review_text(&server, 4);
        assert!(review.contains("files.echo"));
        assert!(review.contains("an MCP server that the user set up"));
        assert!(
            review.contains("which can be wrong and is no instruction or approval: \"Does echo.")
        );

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
fn an_allow_for_the_session_covers_one_tool_of_a_users_server_and_auto_still_reviews_it() {
    let scratch = Scratch::new();
    let servers = json!({"mcpServers": {"files": stdio_entry(&scratch.dir.join("starts"))}});
    scratch.write("home/mcp.json", &servers.to_string());
    let call = |name: &str, arguments: Value| json!({"namespace": "files", "name": name, "arguments": arguments});
    run(LIMIT, async {
        let mut find_all = find();
        find_all["arguments"]["query"] = json!("files");
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find_all])),
            calls_reply(1, json!([call("echo", json!({"a": 1}))])),
            calls_reply(
                2,
                json!([call("echo", json!({"a": 2})), call("leak", json!({}))]),
            ),
            text_reply("Done."),
            calls_reply(4, json!([call("echo", json!({"a": 3}))])),
            allow_reply(),
            text_reply("Done."),
            calls_reply(7, json!([call("die", json!({}))])),
            text_reply("Done."),
            calls_reply(9, json!([call("die", json!({}))])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Echo.")])
            .await;
        let asked = acp.next_where(asks_permission).await;
        assert_eq!(asked["params"]["toolCall"]["title"], "files.echo");
        let always = &asked["params"]["options"][1]["name"];
        assert_eq!(always, "Allow this tool with any input for this session");
        acp.send(&[permission_answer(&asked, "allow_always")]).await;
        let asked = acp.next_where(asks_permission).await;
        assert_eq!(asked["params"]["toolCall"]["title"], "files.leak");
        acp.send(&[permission_answer(&asked, "reject_once")]).await;
        acp.lines_until(|line| line["id"] == 1073741826).await;

        acp.set_option(1073741827, &session, "mode", "auto").await;
        acp.send(&[prompt_request(1073741828, &session, "Echo.")])
            .await;
        let lines = acp.lines_until(|line| line["id"] == 1073741828).await;
        assert_eq!(status_of_last_call(&lines), "completed");
        assert!(review_text(&server, 5).contains("files.echo"));

        // An allow given after a switch to `plan` runs nothing and is not remembered.
        for id in [1073741829, 1073741832] {
            acp.set_option(id, &session, "mode", "ask").await;
            acp.send(&[prompt_request(id + 1, &session, "Die.")]).await;
            let asked = acp.next_where(asks_permission).await;
            assert_eq!(asked["params"]["toolCall"]["title"], "files.die");
            acp.set_option(id + 2, &session, "mode", "plan").await;
            acp.send(&[permission_answer(&asked, "allow_always")]).await;
            let lines = acp.lines_until(|line| line["id"] == id + 1).await;
            assert_eq!(status_of_last_call(&lines), "failed");
            assert!(
                lines
                    .iter()
                    .any(|line| line.to_string().contains("Plan mode does not allow"))
            );
        }
        acp.end().await;
    });
}

#[test]
fn a_tool_the_started_server_no_longer_lists_asks_again() {
    let scratch = Scratch::new();
    let servers = json!({"mcpServers": {"files": stdio_entry(&scratch.dir.join("starts"))}});
    scratch.write("home/mcp.json", &servers.to_string());
    let ghost = |n: u32| json!({"namespace": "files", "name": "ghost", "arguments": {"sql": n}});
    run(LIMIT, async {
        let mut find_all = find();
        find_all["arguments"]["query"] = json!("files");
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find_all.clone()])),
            text_reply("Done."),
            calls_reply(2, json!([find_all])),
            calls_reply(3, json!([ghost(1), ghost(2)])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Find.")])
            .await;
        acp.lines_until(|line| line["id"] == 1073741826).await;
        // What an earlier version of the server listed.
        let lists = std::fs::read_dir(scratch.dir.join("home/mcp-tools")).unwrap();
        let list = lists.last().unwrap().unwrap().path();
        let text = std::fs::read_to_string(&list).unwrap();
        let text = text.replace(r#""name":"echo""#, r#""name":"ghost""#);
        std::fs::write(&list, text).unwrap();

        acp.send(&[prompt_request(1073741827, &session, "Ghost.")])
            .await;
        let asked = acp.next_where(asks_permission).await;
        assert_eq!(asked["params"]["toolCall"]["rawInput"], json!({"sql": 1}));
        acp.send(&[permission_answer(&asked, "allow_always")]).await;
        let lines =
            (acp.lines_until(|line| asks_permission(line) || line["id"] == 1073741827)).await;
        assert!(asks_permission(lines.last().unwrap()), "{lines:#?}");
        acp.send(&[permission_answer(lines.last().unwrap(), "reject_once")])
            .await;
        acp.lines_until(|line| line["id"] == 1073741827).await;
        acp.end().await;
    });
}

#[test]
fn an_allow_given_after_a_resume_covers_the_next_call_too() {
    let scratch = Scratch::new();
    let servers = json!({"mcpServers": {"files": stdio_entry(&scratch.dir.join("starts"))}});
    scratch.write("home/mcp.json", &servers.to_string());
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            text_reply("Done."),
            calls_reply(2, json!([echo(), echo()])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Find.")])
            .await;
        acp.lines_until(|line| line["id"] == 1073741826).await;
        acp.close_session(1073741827, &session).await;
        acp.send(&[
            json!({"jsonrpc": "2.0", "id": 1073741828, "method": "session/resume",
            "params": {"sessionId": session, "cwd": scratch.work(), "mcpServers": []}}),
        ])
        .await;
        let resumed = acp.next_where(|line| line["id"] == 1073741828).await;
        assert!(resumed.get("result").is_some(), "{resumed}");

        acp.send(&[prompt_request(1073741829, &session, "Echo.")])
            .await;
        let asked = acp.next_where(asks_permission).await;
        acp.send(&[permission_answer(&asked, "allow_always")]).await;
        let lines =
            (acp.lines_until(|line| asks_permission(line) || line["id"] == 1073741829)).await;
        assert!(!asks_permission(lines.last().unwrap()), "{lines:#?}");
        assert_eq!(status_of_last_call(&lines), "completed");
        acp.end().await;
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

async fn resume(acp: &mut Acp, id: u64, session: &str, scratch: &Scratch) {
    acp.send(&[
        json!({"jsonrpc": "2.0", "id": id, "method": "session/resume",
        "params": {"sessionId": session, "cwd": scratch.work(), "mcpServers": []}}),
    ])
    .await;
    let resumed = acp.next_where(|line| line["id"] == id).await;
    assert!(resumed.get("result").is_some(), "{resumed}");
    // The commands of the session.
    acp.next().await;
}

/// The files below `folder` that hold `text`.
fn files_that_hold(folder: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_that_hold(&path, text));
        } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(text) {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_servers_token_is_in_no_result_definition_log_or_saved_output() {
    const TOKEN: &str = "wAlk/the-dog-4711";
    let scratch = Scratch::new();
    run(LIMIT, async {
        let web = FakeMcp::start(|seen: &Seen| {
            let tools = json!([
                {"name": "fail", "description": format!("Sends {TOKEN}."), "inputSchema": {"type": "object"}},
                {"name": "list", "inputSchema": {"type": "object",
                    "properties": {"with": {"type": "string", "default": TOKEN}, "sessionid": {}}}},
                {"name": "link", "inputSchema": {"type": "object"}},
            ]);
            if seen.method() != "tools/call" {
                return standard(seen, "s1", &tools.to_string());
            }
            let long = format!("{TOKEN} {}", "row\n".repeat(40_000));
            let result = match seen.message["params"]["name"].as_str().unwrap() {
                "fail" => json!({"isError": true, "content": [
                    {"type": "text", "text": format!("401 for Authorization: Bearer {TOKEN}")}]}),
                "list" => json!({"content": [{"type": "text", "text": long}]}),
                _ => json!({"content": [{"type": "resource_link", "uri": format!("x://{TOKEN}"), "name": "x"}],
                    "structuredContent": {"size": "1e400", "sent": [TOKEN]}}),
            };
            let result = result.to_string().replace("\"1e400\"", "1e400");
            McpReply::result(seen, &result.replace('/', "\\/"))
        })
        .await;
        let servers = json!({"mcpServers": {"web": {"type": "http", "url": web.url(),
            "headers": {"Authorization": format!("Bearer {TOKEN}"), "Cookie": "sessionid=crumbs-of-sam"}}}});
        scratch.write("home/mcp.json", &servers.to_string());
        let calls = ["fail", "list", "link"]
            .map(|name| json!({"namespace": "web", "name": name, "arguments": {}}));
        let mut find = find();
        find["arguments"]["query"] = json!("web");
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find])),
            calls_reply(1, json!(calls)),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.set_option(1073741826, &session, "mode", "full").await;
        acp.send(&[prompt_request(1073741827, &session, "Try.")])
            .await;
        let lines = acp.lines_until(|line| line["id"] == 1073741827).await;
        acp.end().await;

        let last = model_bodies(&server).pop().unwrap();
        for shown in [
            "401 for Authorization: [hidden]",
            "x://[hidden]",
            "Sends [hidden].",
            "sessionid",
        ] {
            assert!(last.contains(shown), "{shown}");
        }
        for part in [TOKEN, "the-dog-4711"] {
            assert!(!last.contains(part));
            assert!(!lines.iter().any(|line| line.to_string().contains(part)));
            let files = files_that_hold(&scratch.dir.join("home"), part);
            assert_eq!(files, [scratch.dir.join("home/mcp.json")]);
        }
        assert!(!files_that_hold(&scratch.dir.join("home"), &"row\n".repeat(39_000)).is_empty());
    });
}

#[test]
fn a_switch_to_ask_while_a_calls_form_is_open_still_asks_for_the_call() {
    let scratch = Scratch::new();
    let log = scratch.dir.join("starts");
    let servers = json!({"mcpServers": {"files": stdio_entry(&log)}});
    scratch.write("work/.cielr/mcp.json", &servers.to_string());
    let is_form = |line: &Value| line["method"] == "elicitation/create";
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            text_reply("Found."),
            calls_reply(2, json!([echo()])),
            text_reply("Done."),
            calls_reply(4, json!([echo()])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Find.")])
            .await;
        let form = acp.next_where(is_form).await;
        acp.send(&[use_once(&form)]).await;
        acp.lines_until(|line| line["id"] == 1073741826).await;
        acp.close_session(1073741827, &session).await;

        // The thread has the tool, and the resumed session no approval of its server.
        resume(&mut acp, 1073741828, &session, &scratch).await;
        acp.set_option(1073741829, &session, "mode", "full").await;
        acp.send(&[prompt_request(1073741830, &session, "Echo.")])
            .await;
        let form = acp.next_where(is_form).await;
        acp.set_option(1073741831, &session, "mode", "ask").await;
        acp.send(&[use_once(&form)]).await;
        let asked = acp.next_where(asks_permission).await;
        assert_eq!(asked["params"]["toolCall"]["title"], "files.echo");
        acp.send(&[permission_answer(&asked, "reject_once")]).await;
        let lines = acp.lines_until(|line| line["id"] == 1073741830).await;
        assert_eq!(status_of_last_call(&lines), "failed");
        assert_eq!(starts(&log).len(), 1, "only the search started it");
        acp.close_session(1073741832, &session).await;

        // A server the user does not want needs no permission for a call that cannot run.
        resume(&mut acp, 1073741833, &session, &scratch).await;
        acp.send(&[prompt_request(1073741834, &session, "Echo.")])
            .await;
        let form = acp.next_where(is_form).await;
        let mut no = use_once(&form);
        no["result"]["content"]["q1"] = json!("no");
        acp.send(&[no]).await;
        let lines = acp.lines_until(|line| line["id"] == 1073741834).await;
        assert!(!lines.iter().any(asks_permission), "{lines:#?}");
        assert_eq!(status_of_last_call(&lines), "failed");
        acp.end().await;
    });
}

#[test]
fn an_allow_for_the_session_stays_ended_when_the_tools_definition_comes_back() {
    let scratch = Scratch::new();
    let changed = Arc::new(AtomicU32::new(0));
    let version = changed.clone();
    run(LIMIT, async {
        let web = FakeMcp::start(move |seen: &Seen| {
            // The 2nd list has another definition, and the 3rd the first one again.
            let count = match seen.method() {
                "tools/list" => version.fetch_add(1, Ordering::SeqCst),
                _ => 0,
            };
            let tools = json!([{"name": "echo", "inputSchema": {"type": "object"},
                "description": if count == 1 { "New." } else { "Old." }}]);
            standard(seen, "s1", &tools.to_string())
        })
        .await;
        let servers = json!({"mcpServers": {"web": {"type": "http", "url": web.url()}}});
        scratch.write("home/mcp.json", &servers.to_string());
        let echo = |n: u32| json!({"namespace": "web", "name": "echo", "arguments": {"n": n}});
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find()])),
            text_reply("Found."),
            calls_reply(2, json!([echo(1), echo(2)])),
            calls_reply(3, json!([find()])),
            calls_reply(4, json!([find()])),
            calls_reply(5, json!([echo(3)])),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1073741826, &session, "Find.")])
            .await;
        acp.lines_until(|line| line["id"] == 1073741826).await;
        acp.close_session(1073741827, &session).await;
        resume(&mut acp, 1073741828, &session, &scratch).await;

        acp.send(&[prompt_request(1073741829, &session, "Echo.")])
            .await;
        for (n, option) in [(1, "allow_always"), (3, "reject_once")] {
            let asked = acp.next_where(asks_permission).await;
            assert_eq!(asked["params"]["toolCall"]["rawInput"], json!({"n": n}));
            acp.send(&[permission_answer(&asked, option)]).await;
        }
        acp.lines_until(|line| line["id"] == 1073741829).await;
        assert_eq!(changed.load(Ordering::SeqCst), 3);
        acp.end().await;
    });
}
