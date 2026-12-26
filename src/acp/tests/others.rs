//! What cielR does only for clients other than Ciel.

use super::*;
use crate::mcp::testkit::{starts, stdio_entry};
use crate::tools::test_support::dead;

/// The content of each update of a running call without a status.
pub fn printed(lines: &[Value]) -> Vec<String> {
    let updates = lines.iter().map(|line| &line["params"]["update"]);
    updates
        .filter(|update| update["sessionUpdate"] == "tool_call_update")
        .filter(|update| update.get("status").is_none())
        .map(|update| {
            update["content"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn a_running_command_shows_the_end_of_its_output_but_not_to_ciel() {
    let line = "x".repeat(99);
    let command = format!(
        "i=0; while [ $i -lt 40 ]; do echo {line}; i=$((i+1)); done; echo half; sleep 1.5; echo last; sleep 1.5"
    );
    for (client, shows) in [("zed", true), ("t3-code", false)] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(vec![call_reply(&command), text_reply("Done.")]).await;
            let mut acp = Acp::start(&scratch, &server).await;
            acp.client = client;
            let session = acp.new_session(&scratch).await;
            acp.set_option(1, &session, "mode", "full").await;
            acp.send(&[prompt_request(2, &session, "Run it.")]).await;
            let lines = acp.lines_until(|line| line["id"] == 2).await;
            let printed = printed(&lines);
            if !shows {
                assert_eq!(printed, [""; 0]);
                return acp.end().await;
            }
            // The 2 silent waits bring none.
            assert_eq!(printed.len(), 2, "{printed:?}");
            assert!(printed[0].starts_with(&format!("```\n{line}\n")));
            assert!(printed[0].ends_with("\nhalf\n```") && printed[0].len() <= 2048 + 8);
            assert!(printed[1].ends_with("\nhalf\nlast\n```"));
            let done = lines
                .iter()
                .rposition(|line| line["params"]["update"]["status"] == "completed");
            let last = lines.iter().rposition(|line| {
                kind(line) == "tool_call_update" && line["params"]["update"].get("status").is_none()
            });
            assert!(last < done);
            acp.end().await;
        });
    }
}

#[test]
fn output_that_came_while_the_client_did_not_read_is_shown_later() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        // More than the pipe holds.
        let first = json!({"text": ["x".repeat(UNREAD_MAX_BYTES * 2)],
            "calls": [bash("echo listening; sleep 3")], "usage": [10, 0, 1, 0]});
        let first = reply(&serde_json::from_value(first).unwrap(), 0);
        let server = FakeServer::start(vec![first, text_reply("Done.")]).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        let session = acp.new_session(&scratch).await;
        acp.set_option(1, &session, "mode", "full").await;
        acp.send(&[prompt_request(2, &session, "Run it.")]).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let lines = acp.lines_until(|line| line["id"] == 2).await;
        assert_eq!(printed(&lines), ["```\nlistening\n```"]);
        acp.end().await;
    });
}

#[test]
fn a_clients_stdio_and_http_servers_are_like_the_users_own() {
    let scratch = Scratch::new();
    let log = scratch.dir.join("starts");
    let mut stdio = stdio_entry(&log);
    let variables = stdio["env"].as_object().unwrap().iter();
    let variables: Vec<Value> = variables
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    (stdio["name"], stdio["env"]) = (json!("files"), variables.into());
    run(LIMIT, async {
        let tools = r#"[{"name":"look","description":"Looks.","inputSchema":{"type":"object"}}]"#;
        let web = FakeMcp::start(move |seen| standard(seen, "s1", tools)).await;
        let http = json!({"type": "http", "name": "web", "url": web.url(), "headers": []});
        let call = |namespace: &str, name: &str, arguments: Value| json!({"namespace": namespace, "name": name, "arguments": arguments});
        let both = || {
            let calls = [("files", "echo"), ("web", "look")];
            json!(calls.map(|(server, tool)| call(server, tool, json!({}))))
        };
        let find = call("mcp", "find_tools", json!({"query": "echo look"}));
        let server = FakeServer::start(vec![
            calls_reply(0, json!([find])),
            calls_reply(1, both()),
            text_reply("Done."),
            calls_reply(3, both()),
            text_reply("Done."),
            calls_reply(5, both()),
            text_reply("Done."),
            text_reply("Done."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        acp.initialize().await;
        let new = json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": scratch.work(), "mcpServers": [stdio, http]}});
        acp.send(&[new]).await;
        let session = acp.next().await["result"]["sessionId"].clone();
        let session = session.as_str().unwrap();
        acp.next().await;

        acp.send(&[prompt_request(2, session, "Look.")]).await;
        for title in ["files.echo", "web.look"] {
            let asked = acp.next_where(asks_permission).await;
            assert_eq!(asked["params"]["toolCall"]["title"], title);
            acp.send(&[permission_answer(&asked, "allow_always")]).await;
        }
        acp.next_where(|line| line["id"] == 2).await;
        let child = *starts(&log).last().unwrap();

        // The allow holds, and the child runs on when the client sends the same servers again.
        let resume = |servers: Value| {
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/resume",
                "params": {"sessionId": session, "cwd": scratch.work(), "mcpServers": servers}})
        };
        acp.send(&[prompt_request(4, session, "Again.")]).await;
        let lines = acp.lines_until(|line| line["id"] == 4).await;
        assert!(!lines.iter().any(asks_permission), "{lines:?}");
        let calls = web
            .methods()
            .into_iter()
            .filter(|method| method == "tools/call");
        assert_eq!(calls.count(), 2);
        acp.send(&[resume(json!([stdio, http]))]).await;
        acp.next_where(|line| line["id"] == 3).await;
        acp.next().await;
        acp.send(&[prompt_request(5, session, "Again.")]).await;
        // The resume ended the allows.
        for _ in 0..2 {
            let asked = acp.next_where(asks_permission).await;
            acp.send(&[permission_answer(&asked, "allow_once")]).await;
        }
        acp.next_where(|line| line["id"] == 5).await;
        assert_eq!(starts(&log).last(), Some(&child));
        assert!(!dead(child));

        // One that the client still sends runs on when another is gone.
        acp.send(&[resume(json!([stdio]))]).await;
        acp.next_where(|line| line["id"] == 3).await;
        acp.prompt(7, session, "With 1.").await;
        assert_eq!(starts(&log).last(), Some(&child));
        assert!(!dead(child));

        acp.send(&[resume(json!([]))]).await;
        acp.next_where(|line| line["id"] == 3).await;
        acp.prompt(6, session, "Without them.").await;
        while !dead(child) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        acp.end().await;
    });
}

#[test]
fn a_tool_call_names_its_tool_and_line_and_no_unknown_window_is_shown_but_to_ciel() {
    for (client, details) in [("zed", true), ("t3-code", false)] {
        let scratch = Scratch::new();
        scratch.write("work/a.txt", "1\n2\n3\n");
        let mut cache = status_cache();
        cache["models"][0]["contextWindow"] = Value::Null;
        scratch.write("home/status/chatgpt.json", &cache.to_string());
        run(LIMIT, async {
            let read = json!({"name": "read", "arguments": {"path": "a.txt", "offset": 2}});
            let replies = vec![calls_reply(0, json!([read])), text_reply("Done.")];
            let server = FakeServer::start(replies).await;
            let mut acp = Acp::start(&scratch, &server).await;
            acp.client = client;
            let session = acp.new_session(&scratch).await;
            acp.send(&[prompt_request(2, &session, "Read it.")]).await;
            let lines = acp.lines_until(|line| line["id"] == 2).await;
            acp.end().await;
            let updates = |kind: &str| {
                let updates = lines.iter().map(|line| &line["params"]["update"]);
                let updates = updates.filter(|update| update["sessionUpdate"] == kind);
                updates.cloned().collect::<Vec<_>>()
            };
            let call = &updates("tool_call")[0];
            let shown = (call["name"].as_str(), call["locations"][0]["line"].as_u64());
            let expected = if details {
                (Some("read"), Some(2))
            } else {
                (None, None)
            };
            assert_eq!(shown, expected);
            assert_eq!(updates("usage_update").is_empty(), details);
        });
    }
}

#[test]
fn an_error_for_a_notification_gets_no_answer_but_from_ciel() {
    for (client, answered) in [("toad", false), ("t3-code", true)] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let server = FakeServer::start(Vec::new()).await;
            let mut acp = Acp::start(&scratch, &server).await;
            acp.client = client;
            acp.initialize().await;
            let error = json!({"code": -32602, "message": "Not a SessionUpdate."});
            acp.send(&[
                json!({"jsonrpc": "2.0", "id": null, "error": error}),
                json!({"jsonrpc": "2.0", "id": 1, "method": "session/close",
                    "params": {"sessionId": new_id()}}),
            ])
            .await;
            if answered {
                let message = "The line has no method and no id.";
                assert_eq!(
                    acp.next().await,
                    json!({"jsonrpc": "2.0", "id": null,
                        "error": {"code": -32600, "message": message}})
                );
            }
            assert_eq!(acp.next().await["id"], 1);
            acp.end().await;
        });
    }
}

#[test]
fn a_mode_set_in_either_way_shows_in_both_but_ciel_has_only_the_option() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_reply("Hi.")]).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        acp.initialize().await;
        let new = |id: u64| {
            json!({"jsonrpc": "2.0", "id": id, "method": "session/new",
                "params": {"cwd": scratch.work(), "mcpServers": []}})
        };
        acp.send(&[new(1)]).await;
        let opened = acp.next().await["result"].take();
        acp.next().await;
        let session = opened["sessionId"].as_str().unwrap();
        let options = opened["configOptions"].as_array().unwrap();
        let mode = options
            .iter()
            .find(|option| option["id"] == "mode")
            .unwrap();
        assert_eq!(opened["modes"]["currentModeId"], "ask");
        let mut offered = mode["options"].clone();
        for choice in offered.as_array_mut().unwrap() {
            let choice = choice.as_object_mut().unwrap();
            let id = choice.remove("value").unwrap();
            choice.insert("id".into(), id);
        }
        assert_eq!(opened["modes"]["availableModes"], offered);
        acp.prompt(2, session, "Hello.").await;

        acp.set_option(3, session, "mode", "plan").await;
        let update = acp.next().await["params"]["update"].take();
        let expected = json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"});
        assert_eq!(update, expected);
        acp.sets_modes = true;
        acp.set_option(4, session, "mode", "full").await;
        let update = acp.next().await["params"]["update"].take();
        assert_eq!(update["sessionUpdate"], "config_option_update");
        assert_eq!(mode_of(&json!({"result": update})), "full");
        // The mode it has already, and one that is not offered, change nothing.
        acp.set_option(5, session, "mode", "full").await;
        let unknown = acp.option_request(6, session, "mode", "yolo");
        acp.send(&[unknown]).await;
        let refused = acp.next().await;
        assert_eq!(refused["id"], 6, "{refused}");
        assert_eq!(refused["error"]["code"], -32602, "{refused}");

        // 2 changes at once: whatever the client is told last is the mode the thread has.
        let first = acp.option_request(7, session, "mode", "plan");
        let second = acp.option_request(8, session, "mode", "auto");
        acp.send(&[first, second]).await;
        let mut lines = acp.lines_until(|line| line["id"] == 8).await;
        lines.push(acp.next().await);
        let answered = lines.iter().filter(|line| line["result"] == json!({}));
        assert_eq!(answered.count(), 2, "{lines:?}");
        let updates = lines.iter().map(|line| &line["params"]["update"]);
        let updates = updates.filter(|update| update["sessionUpdate"] == "config_option_update");
        let told: Vec<_> = updates
            .map(|update| mode_of(&json!({"result": update})).to_owned())
            .collect();
        assert!(told.len() == 2 && told[1] == "auto", "{told:?}");

        let resumed = acp.resume(9, session).await;
        assert_eq!(resumed["result"]["modes"]["currentModeId"], "auto");
        acp.next_where(|line| kind(line) == "usage_update").await;
        // A fork starts in Ask.
        let fork = json!({"jsonrpc": "2.0", "id": 10, "method": "session/fork",
            "params": {"sessionId": session, "cwd": scratch.work(), "mcpServers": []}});
        acp.send(&[fork]).await;
        let forked = acp.next().await["result"].take();
        assert_eq!(forked["modes"], opened["modes"]);
        acp.next_where(|line| kind(line) == "usage_update").await;
        acp.end().await;

        let mut ciel = Acp::start(&scratch, &server).await;
        ciel.initialize().await;
        ciel.send(&[new(1)]).await;
        let opened = ciel.next().await["result"].take();
        ciel.next().await;
        assert!(opened.get("modes").is_none(), "{opened}");
        let session = opened["sessionId"].as_str().unwrap();
        ciel.set_option(2, session, "mode", "plan").await;
        ciel.sets_modes = true;
        let set = ciel.option_request(3, session, "mode", "full");
        ciel.send(&[set]).await;
        let refused = ciel.next().await;
        assert_eq!(refused["id"], 3, "{refused}");
        assert_eq!(refused["error"]["code"], -32601, "{refused}");
        ciel.end().await;
    });
}
