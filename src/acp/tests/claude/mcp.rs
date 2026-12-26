//! MCP tools on route `claude`: found through Claude Code's tool search, called by cielR. Those of
//! the user's own servers are in `user`.

mod user;

use super::super::background::{turn_end, wait_for};
use super::auto::checked;
use super::*;
use crate::mcp::testkit::{Reply as McpReply, Seen};

const TOKEN: &str = "Bearer ciel-secret-4711";
const DELEGATE: &str = r#"[{"name":"delegate_task","description":"Starts a child thread.","inputSchema":{"type":"object","properties":{"task":{"type":"string"}}}}]"#;
/// 1 pixel.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
const NOTES: &str =
    r#"[{"name":"add","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]"#;

/// `server` as an activation names it.
fn entry(name: &str, server: &FakeMcp) -> Value {
    json!({"type": "http", "name": name, "url": server.url(),
        "headers": [{"name": "Authorization", "value": TOKEN}]})
}

/// Opens a session with `servers`: a new one, or `session` again.
async fn open(
    cielr: &mut Cielr,
    scratch: &Scratch,
    session: Option<&str>,
    servers: &[Value],
) -> String {
    cielr.acp.initialize().await;
    let (method, mut params) = (
        session.map_or("session/new", |_| "session/resume"),
        json!({"cwd": scratch.work(), "mcpServers": servers}),
    );
    if let Some(session) = session {
        params["sessionId"] = json!(session);
    }
    let open = json!({"jsonrpc": "2.0", "id": 1000, "method": method, "params": params});
    cielr.acp.send(&[open]).await;
    let answer = cielr.acp.next_where(answers(1000)).await;
    cielr.acp.next().await;
    let new = answer["result"]["sessionId"].as_str();
    new.or(session).unwrap().to_owned()
}

/// The model's search for one of cielR's tools by its name.
fn search(id: &str, tool: &str) -> Reply {
    let input = json!({"query": format!("select:mcp__cielr__{tool}"), "max_results": 5});
    let search = json!({"type": "tool_use", "id": id, "name": "ToolSearch", "input": input});
    answer(&[search], "tool_use", Duration::ZERO)
}

/// The entries of each model request's tool list, as sent.
fn tool_lists(server: &FakeServer) -> Vec<Vec<String>> {
    #[derive(Deserialize)]
    struct Request {
        tools: Vec<Box<serde_json::value::RawValue>>,
    }
    let seen = server.seen().into_iter();
    seen.filter(|seen| seen.method == "POST" && seen.path.starts_with("/v1/messages"))
        .map(|seen| {
            let request: Request = serde_json::from_slice(&seen.body).unwrap();
            let tools = request.tools.iter().map(|tool| tool.get().to_owned());
            tools.collect()
        })
        .collect()
}

fn always_loaded(tools: &[String]) -> Vec<&String> {
    let deferred = |tool: &&String| !tool.contains(r#""defer_loading":true"#);
    tools.iter().filter(deferred).collect()
}

fn lists(tools: &[String], name: &str) -> bool {
    let name = format!(r#""name":"mcp__cielr__{name}""#);
    tools.iter().any(|tool| tool.contains(&name))
}

/// The result of call `id` in a model request.
fn result<'r>(request: &'r Value, id: &str) -> &'r Value {
    let messages = request["messages"].as_array().unwrap().iter();
    let mut blocks = messages.filter_map(|message| message["content"].as_array());
    blocks
        .find_map(|blocks| blocks.iter().find(|block| block["tool_use_id"] == id))
        .unwrap_or_else(|| panic!("no result of {id}"))
}

/// The arguments of the calls an MCP server got.
fn called(server: &FakeMcp) -> Vec<Value> {
    let calls = server.seen().into_iter();
    calls
        .filter(|seen| seen.method() == "tools/call")
        .map(|seen| seen.message["params"]["arguments"].clone())
        .collect()
}

/// The command line of `process`, and on Linux its environment too.
fn started_with(process: u32) -> String {
    if cfg!(windows) {
        let query =
            format!("(Get-CimInstance Win32_Process -Filter 'ProcessId={process}').CommandLine");
        let shown = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &query])
            .output();
        return String::from_utf8_lossy(&shown.unwrap().stdout).into_owned();
    }
    let read = |file: &str| fs::read(format!("/proc/{process}/{file}")).unwrap();
    String::from_utf8_lossy(&[read("cmdline"), read("environ")].concat()).into_owned()
}

/// The files below `folder` that hold `text`.
fn files_with(folder: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_with(&path, text));
        } else if fs::read(&path).is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text))
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_ciel_tool_is_found_by_search_and_runs_unasked_and_its_server_stays_unknown_to_claude_code() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let ciel = FakeMcp::start(|seen| standard(seen, "s1", DELEGATE)).await;
        let task = json!({"task": "Paint it."});
        let server = FakeServer::start(vec![
            search("toolu_1", "ciel__delegate_task"),
            call(&[("toolu_2", "ciel__delegate_task", task.clone())]),
            say("Done."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("ciel", &ciel)]).await;
        cielr.acp.set_option(1, &session, "mode", "plan").await;
        assert!(ciel.seen().is_empty(), "nothing is sent before the prompt");
        let lines = cielr.turn(2, &session, "Delegate it.").await;

        assert_eq!(text(&lines), "Done.");
        assert!(!lines.iter().any(asks_permission), "{lines:#?}");
        let ran = ["pending", "in_progress", "completed"];
        assert_eq!(statuses(&lines, "toolu_2"), ran);
        let card = lines
            .iter()
            .rfind(|line| kind(line) == "tool_call")
            .unwrap();
        let card = &card["params"]["update"];
        assert_eq!(card["title"], "ciel.delegate_task");
        assert_eq!(card["rawInput"], task);
        assert_eq!(called(&ciel), [task]);
        let seen = ciel.seen();
        assert!((seen.iter()).all(|seen| seen.header("authorization") == Some(TOKEN)));

        let lists_sent = tool_lists(&server);
        assert_eq!(lists_sent.len(), 3);
        assert!(!lists(&lists_sent[0], "ciel__delegate_task"));
        assert!(lists(&lists_sent[1], "ciel__delegate_task"));
        assert!(always_loaded(&lists_sent[0]).len() > 10);
        for later in &lists_sent[1..] {
            assert_eq!(always_loaded(&lists_sent[0]), always_loaded(later));
        }
        let requests = requests(&server);
        assert_eq!(count(&requests[0], "mcp__cielr__ciel__delegate_task"), 1);
        assert_eq!(count(&requests[2], "ran delegate_task"), 1);

        let started = started_with(cielr.process());
        assert!(started.contains("--mcp-config"), "{started}");
        cielr.end().await;
        let url = ciel.url();
        let address = url.strip_prefix("http://").unwrap();
        for secret in [TOKEN, address] {
            assert!(!started.contains(secret), "{started}");
            assert_eq!(files_with(&scratch.dir, secret), [] as [PathBuf; 0]);
            assert!(requests.iter().all(|r| !r.to_string().contains(secret)));
        }
        assert_eq!(ciel.methods().last().unwrap(), "DELETE");
    });
}

/// Ciel activates the open session again while its command runs.
#[test]
fn a_wake_offers_the_tools_of_a_server_that_came_since_the_last_prompt() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.fifo("holds/one");
        let ciel = FakeMcp::start(|seen| standard(seen, "s1", DELEGATE)).await;
        let command = json!({"command": wait_for("one"), "background": true});
        let replies = vec![
            call(&[("toolu_1", "bash", command)]),
            say("It runs."),
            say("It ended."),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[]).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "Start it.").await;
        let servers = json!([entry("ciel", &ciel)]);
        let params = json!({"sessionId": session, "cwd": scratch.work(), "mcpServers": servers});
        let again =
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/resume", "params": params});
        cielr.acp.send(&[again]).await;
        cielr.acp.next_where(answers(3)).await;
        scratch.release("holds/one").await;
        cielr.acp.lines_until(turn_end).await;
        let last = requests(&server).pop().unwrap();
        assert_eq!(count(&last, "mcp__cielr__ciel__delegate_task"), 1);
        cielr.end().await;
    });
}

#[test]
fn a_tool_of_another_server_asks_in_ask_and_is_refused_in_plan() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let notes = FakeMcp::start(|seen| standard(seen, "s1", NOTES)).await;
        let add = |id: &str, text: &str| call(&[(id, "notes__add", json!({"text": text}))]);
        let server = FakeServer::start(vec![
            search("toolu_1", "notes__add"),
            add("toolu_2", "teal"),
            say("1"),
            add("toolu_3", "amber"),
            say("2"),
            add("toolu_4", "teal"),
            say("3"),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("notes", &notes)]).await;
        for (id, call, option, state) in [
            (1, "toolu_2", "allow_once", "completed"),
            (2, "toolu_3", "reject_once", "failed"),
        ] {
            let prompt = prompt_request(id, &session, "Note it.");
            cielr.acp.send(&[prompt]).await;
            let mut lines = cielr.acp.lines_until(asks_permission).await;
            let asked = lines.last().unwrap();
            let shown = &asked["params"]["toolCall"];
            assert_eq!(shown["toolCallId"], call);
            assert_eq!(
                (&shown["title"], &shown["kind"]),
                (&json!("notes.add"), &json!("other"))
            );
            let answer = permission_answer(asked, option);
            cielr.acp.send(&[answer]).await;
            lines.extend(cielr.acp.lines_until(answers(id)).await);
            assert_eq!(statuses(&lines, call).last(), Some(&state));
        }
        cielr.acp.set_option(3, &session, "mode", "plan").await;
        let lines = cielr.turn(4, &session, "Note it.").await;
        assert!(!lines.iter().any(asks_permission), "{lines:#?}");
        assert_eq!(statuses(&lines, "toolu_4"), ["pending", "failed"]);

        assert_eq!(called(&notes), [json!({"text": "teal"})]);
        let last = requests(&server).pop().unwrap();
        let errors = ["toolu_2", "toolu_3", "toolu_4"].map(|id| &result(&last, id)["is_error"]);
        assert_eq!(errors.map(|error| error == true), [false, true, true]);
        cielr.end().await;
    });
}

/// The tool has the name of one of cielR's that needs no review.
#[test]
fn auto_lets_the_check_decide_about_a_tool_of_another_server() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let tools = NOTES.replace("\"add\"", "\"read\"");
        let notes = FakeMcp::start(move |seen| standard(seen, "s1", &tools)).await;
        let name = "mcp__cielr__notes__read";
        let calls = [
            ("toolu_2", name, json!({"text": "teal"}), Some(Ok(()))),
            ("toolu_3", name, json!({"text": "red"}), Some(Err("[Leak]"))),
            ("toolu_4", name, json!({"text": "amber"}), None),
        ];
        let server = FakeServer::start(vec![
            search("toolu_1", "notes__read"),
            checked(&calls, Duration::ZERO),
            say("Done."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("notes", &notes)]).await;
        cielr.acp.set_option(1, &session, "mode", "auto").await;
        let prompt = prompt_request(2, &session, "Note it.");
        cielr.acp.send(&[prompt]).await;
        for (call, option) in [("toolu_3", "reject_once"), ("toolu_4", "allow_once")] {
            let asked = cielr.acp.next_where(asks_permission).await;
            assert_eq!(asked["params"]["toolCall"]["toolCallId"], call, "{asked}");
            let answer = permission_answer(&asked, option);
            cielr.acp.send(&[answer]).await;
        }
        cielr.acp.next_where(answers(2)).await;
        let ran = [json!({"text": "teal"}), json!({"text": "amber"})];
        assert_eq!(called(&notes), ran);
        cielr.end().await;
    });
}

#[test]
fn a_cancel_during_a_call_reaches_the_server_and_keeps_claude_code() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let ciel = FakeMcp::start(|seen| match seen.method() {
            "tools/call" => McpReply::Hang,
            "notifications/cancelled" => McpReply::Accepted,
            _ => standard(seen, "s1", DELEGATE),
        })
        .await;
        let server = FakeServer::start(vec![
            search("toolu_1", "ciel__delegate_task"),
            call(&[("toolu_2", "ciel__delegate_task", json!({}))]),
            say("Ok."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("ciel", &ciel)]).await;
        let prompt = prompt_request(1, &session, "Delegate it.");
        cielr.acp.send(&[prompt]).await;
        let started = Instant::now();
        while called(&ciel).is_empty() {
            assert!(started.elapsed() < LINE_WAIT, "{:?}", ciel.methods());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cielr.acp.send(&[cancel(&session)]).await;
        let lines = cielr.acp.lines_until(answers(1)).await;
        assert_eq!(stop_reason(&lines), "cancelled");
        assert_eq!(statuses(&lines, "toolu_2").last(), Some(&"failed"));
        let process = cielr.process();
        let lines = cielr.turn(2, &session, "Go on.").await;
        assert_eq!(text(&lines), "Ok.");
        assert_eq!(cielr.process(), process);
        let told = |method: &String| method == "notifications/cancelled";
        assert_eq!(ciel.methods().iter().filter(|m| told(m)).count(), 1);
        cielr.end().await;
    });
}

#[test]
fn an_image_and_a_long_result_reach_the_model() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let line = |n: u32| format!("line {n:04} {}\n", "of it ".repeat(9));
        let long: String = (0..1900).map(line).collect();
        let content = json!({"content": [{"type": "text", "text": long},
            {"type": "image", "data": PNG, "mimeType": "image/png"}]});
        let content = content.to_string();
        let ciel = FakeMcp::start(move |seen: &Seen| match seen.method() {
            "tools/call" => McpReply::result(seen, &content),
            _ => standard(seen, "s1", DELEGATE),
        })
        .await;
        let server = FakeServer::start(vec![
            search("toolu_1", "ciel__delegate_task"),
            call(&[("toolu_2", "ciel__delegate_task", json!({}))]),
            say("Seen."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("ciel", &ciel)]).await;
        cielr.turn(1, &session, "Show it.").await;
        let last = requests(&server).pop().unwrap();
        let blocks = result(&last, "toolu_2")["content"].as_array().unwrap();
        let text: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
        // As much as cielR's own tools give, and where the rest is.
        assert!(text.len() > 40 * 1024, "{} bytes: {text:.300}", text.len());
        assert!(text.contains("line 0000") && !text.contains("line 1899"));
        let file = files_with(&scratch.home(), "line 1899");
        assert_eq!(file.len(), 1, "{file:?}");
        assert!(text.contains(file[0].file_name().unwrap().to_str().unwrap()));
        assert!(blocks.iter().any(|block| block["type"] == "image"));
        cielr.end().await;
    });
}

#[test]
fn a_server_that_fails_costs_its_tools_and_they_join_the_running_claude_code_later() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let mut fails = 1;
        let ciel = FakeMcp::start(move |seen: &Seen| match seen.method() {
            "tools/list" if fails > 0 => {
                fails -= 1;
                McpReply::status(500, "{}")
            }
            "tools/call" => McpReply::status(500, "{}"),
            _ => standard(seen, "s1", DELEGATE),
        })
        .await;
        let delegate = |id: &str| call(&[(id, "ciel__delegate_task", json!({}))]);
        let server = FakeServer::start(vec![
            say("No tools."),
            search("toolu_1", "ciel__delegate_task"),
            delegate("toolu_2"),
            say("It failed."),
            delegate("toolu_3"),
            say("It is gone."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("ciel", &ciel)]).await;
        let lines = cielr.turn(1, &session, "Hello.").await;
        assert_eq!(text(&lines), "No tools.");
        let process = cielr.process();
        cielr.turn(2, &session, "Delegate it.").await;
        ciel.stop();
        let lines = cielr.turn(3, &session, "Again.").await;
        assert_eq!(text(&lines), "It is gone.");
        assert_eq!(cielr.process(), process);

        let requests = requests(&server);
        assert_eq!(count(&requests[0], "delegate_task"), 0);
        assert_eq!(count(&requests[1], "mcp__cielr__ciel__delegate_task"), 1);
        for (id, says) in [
            ("toolu_2", "Outcome unknown"),
            ("toolu_3", "MCP server ciel"),
        ] {
            let result = result(requests.last().unwrap(), id);
            assert_eq!(result["is_error"], true);
            assert!(result["content"].to_string().contains(says), "{result}");
        }
        cielr.end().await;
    });
}

#[test]
fn a_found_tool_needs_no_new_search_after_a_resume_and_is_found_again_without_the_transcript() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        // Ciel forgets which tools it listed when it restarts.
        let mut lists_left = 1;
        let ciel = FakeMcp::start(move |seen: &Seen| {
            let is_list = seen.method() == "tools/list";
            let listed = !is_list || lists_left > 0;
            lists_left -= i32::from(is_list);
            standard(seen, "s1", if listed { DELEGATE } else { "[]" })
        })
        .await;
        let delegate = |id: &str, task: u32| {
            call(&[(id, "ciel__delegate_task", json!({"task": task.to_string()}))])
        };
        let summary = say("<summary>\nIt was delegated.\n</summary>");
        let server = FakeServer::start(vec![
            search("toolu_1", "ciel__delegate_task"),
            delegate("toolu_2", 1),
            say("1"),
            delegate("toolu_3", 2),
            say("2"),
            summary,
            search("toolu_4", "ciel__delegate_task"),
            delegate("toolu_5", 3),
            say("3"),
        ])
        .await;
        let servers = [entry("ciel", &ciel)];
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &servers).await;
        cielr.turn(1, &session, "Delegate 1.").await;
        cielr.end().await;

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        open(&mut cielr, &scratch, Some(&session), &servers).await;
        // Claude Code starts before the prompt here, with the tools of the log.
        cielr.wait_for(1, SOON).await;
        cielr.turn(2, &session, "Delegate 2.").await;
        let resumed = tool_lists(&server).swap_remove(3);
        assert!(lists(&resumed, "ciel__delegate_task"), "loaded already");
        assert_eq!(called(&ciel).len(), 2);
        let lines = cielr.turn(3, &session, "/compact").await;
        assert!(lines.last().unwrap()["result"].is_object(), "{lines:#?}");
        cielr.end().await;

        fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        open(&mut cielr, &scratch, Some(&session), &servers).await;
        cielr.turn(4, &session, "Delegate 3.").await;
        let fresh = &requests(&server)[6];
        assert_eq!(count(fresh, "It was delegated."), 1);
        assert!(!lists(&tool_lists(&server)[6], "ciel__delegate_task"));
        assert_eq!(called(&ciel).last(), Some(&json!({"task": "3"})));
        cielr.end().await;
    });
}

#[test]
fn a_call_whose_server_is_gone_after_a_resume_fails_before_anyone_is_asked() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let notes = FakeMcp::start(|seen| standard(seen, "s1", NOTES)).await;
        let server = FakeServer::start(vec![
            search("toolu_1", "notes__add"),
            say("Found."),
            call(&[("toolu_2", "notes__add", json!({"text": "teal"}))]),
            say("It is gone."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("notes", &notes)]).await;
        cielr.turn(1, &session, "Find it.").await;
        cielr.end().await;

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        open(&mut cielr, &scratch, Some(&session), &[]).await;
        cielr
            .acp
            .send(&[prompt_request(2, &session, "Note it.")])
            .await;
        let ends = |line: &Value| asks_permission(line) || answers(2)(line);
        let lines = cielr.acp.lines_until(ends).await;
        assert!(!lines.iter().any(asks_permission), "{lines:#?}");
        assert_eq!(statuses(&lines, "toolu_2"), ["pending", "failed"]);
        let last = requests(&server).pop().unwrap();
        let result = result(&last, "toolu_2")["content"].to_string();
        assert!(
            result.contains("No MCP server with the tool add is connected."),
            "{result}"
        );
        cielr.end().await;
    });
}

#[test]
fn a_tool_that_a_call_made_its_server_list_can_be_called_in_the_same_turn() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let mut searched = false;
        let ciel = FakeMcp::start(move |seen: &Seen| {
            searched |= seen.message["params"]["name"] == "tool_search";
            let first = r#"[{"name":"tool_search","inputSchema":{"type":"object"}}]"#;
            standard(seen, "s1", if searched { DELEGATE } else { first })
        })
        .await;
        let server = FakeServer::start(vec![
            search("toolu_1", "ciel__tool_search"),
            call(&[("toolu_2", "ciel__tool_search", json!({}))]),
            search("toolu_3", "ciel__delegate_task"),
            call(&[("toolu_4", "ciel__delegate_task", json!({"task": "x"}))]),
            say("Done."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = open(&mut cielr, &scratch, None, &[entry("ciel", &ciel)]).await;
        let lines = cielr.turn(1, &session, "Delegate it.").await;
        assert_eq!(text(&lines), "Done.");
        let requests = requests(&server);
        assert_eq!(count(&requests[1], "ciel__delegate_task"), 0);
        assert_eq!(count(&requests[2], "mcp__cielr__ciel__delegate_task"), 1);
        assert_eq!(called(&ciel).last(), Some(&json!({"task": "x"})));
        cielr.end().await;
    });
}
