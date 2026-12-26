//! `session/list`, `session/delete` and `session/load`, which clients other than Ciel use.

use super::*;

/// Sends `method` with `params` and returns cielR's lines up to the answer, which is the last one.
async fn ask(acp: &mut Acp, method: &str, params: Value) -> Vec<Value> {
    acp.send(&[json!({"jsonrpc": "2.0", "id": 77, "method": method, "params": params})])
        .await;
    acp.lines_until(|line| line["id"] == 77).await
}

async fn answer(acp: &mut Acp, method: &str, params: Value) -> Value {
    ask(acp, method, params).await.pop().unwrap()
}

/// The `used` of the `usage_update` after a thread was opened with `method`.
async fn used_after(acp: &mut Acp, method: &str, params: Value) -> u64 {
    let opened = answer(acp, method, params).await;
    assert!(opened["result"].is_object(), "{opened}");
    assert_eq!(kind(&acp.next().await), "available_commands_update");
    let usage = acp.next().await;
    assert_eq!(kind(&usage), "usage_update", "{usage}");
    usage["params"]["update"]["used"].as_u64().unwrap()
}

/// An answer to a request of `tokens`, whose own text is 1 more. With `waits` it runs a command.
fn used_reply(tokens: u64, waits: bool) -> Reply {
    let calls = if waits {
        json!([bash("sleep 30")])
    } else {
        json!([])
    };
    let spec = json!({"text": ["Yes."], "calls": calls, "usage": [tokens, 0, 1, 0]});
    reply(&serde_json::from_value(spec).unwrap(), 0)
}

/// Kills `acp` while the command of a turn runs whose message is about 10,000 tokens.
async fn killed_in_a_long_turn(mut acp: Acp, session: &str) {
    acp.set_option(90, session, "mode", "full").await;
    acp.send(&[prompt_request(91, session, &"x".repeat(40_000))])
        .await;
    let runs = |line: &Value| line["params"]["update"]["status"] == "in_progress";
    acp.next_where(runs).await;
    acp.child.kill().await.unwrap();
}

/// A new thread in `cwd`, after its commands.
async fn session_in(acp: &mut Acp, cwd: &Path) -> String {
    let new = answer(acp, "session/new", json!({"cwd": cwd, "mcpServers": []})).await;
    acp.next().await;
    new["result"]["sessionId"].as_str().unwrap().to_owned()
}

#[test]
fn replay_list_load_delete() {
    replay("plain/list-load-delete");
}

#[test]
fn a_client_lists_the_threads_of_a_folder_and_deletes_one_that_is_closed() {
    let scratch = Scratch::new();
    let other = scratch.dir.join("other");
    fs::create_dir_all(&other).unwrap();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_reply("Yes."), text_reply("Yes.")]).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        acp.initialize().await;
        let main = session_in(&mut acp, &scratch.work()).await;
        acp.prompt(1, &main, "Fix the parser.\nThen test it.").await;
        let second = session_in(&mut acp, &other).await;
        acp.prompt(2, &second, "Hello.").await;

        let all = answer(&mut acp, "session/list", json!({"cwd": null})).await;
        let ids = all["result"]["sessions"].as_array().unwrap().iter();
        let ids: Vec<&Value> = ids.map(|session| &session["sessionId"]).collect();
        assert_eq!(ids, [&second, &main]);
        let in_work = json!({"cwd": scratch.work()});
        let list = answer(&mut acp, "session/list", in_work.clone()).await;
        let sessions = &list["result"]["sessions"];
        assert_eq!(sessions.as_array().unwrap().len(), 1, "{list}");
        assert_eq!(sessions[0]["sessionId"], main);
        assert_eq!(sessions[0]["cwd"], in_work["cwd"]);
        assert_eq!(sessions[0]["title"], "Fix the parser.");
        let updated = sessions[0]["updatedAt"].as_str().unwrap();
        assert!(updated.starts_with("20") && updated.ends_with('Z'));
        let foreign = answer(&mut acp, "session/list", json!({"cursor": "x"})).await;
        assert_eq!(foreign["error"]["code"], -32602);

        let named = json!({"sessionId": main});
        let open = answer(&mut acp, "session/delete", named.clone()).await;
        assert_eq!(open["error"]["data"]["class"], "session_busy", "{open}");
        acp.close_session(3, &main).await;
        for _ in 0..2 {
            let deleted = answer(&mut acp, "session/delete", named.clone()).await;
            assert_eq!(deleted["result"], json!({}), "{deleted}");
            // Such as an earlier delete left that failed.
            let image = format!("home/sessions/{main}.blobs/1.png");
            assert!(!scratch.dir.join(&image).exists());
            scratch.write(&image, "image");
        }
        let list = answer(&mut acp, "session/list", in_work).await;
        assert_eq!(list["result"], json!({"sessions": []}));

        let log = format!("home/sessions/{}.jsonl", new_id());
        let id = log["home/sessions/".len()..].trim_end_matches(".jsonl");
        let header = json!({"version": 1, "sessionId": id, "cwd": "/", "route": "claude"});
        // A thread of another route, then one whose header is damaged.
        for text in [format!("{header}\n"), format!("{{{header}\n")] {
            scratch.write(&log, &text);
            let kept = answer(&mut acp, "session/delete", json!({"sessionId": id})).await;
            assert!(kept.get("error").is_some() && scratch.dir.join(&log).exists());
        }
        acp.end().await;
    });
}

/// The params of a load or a resume of `session` in `scratch`'s working folder.
fn named(scratch: &Scratch, session: &str) -> Value {
    json!({"sessionId": session, "cwd": scratch.work(), "mcpServers": []})
}

/// What a client keeps of `lines`: the updates without what a replay leaves out, and each text whole.
fn shown(lines: &[Value]) -> Vec<Value> {
    let mut shown: Vec<Value> = Vec::new();
    for line in lines {
        let mut update = line["params"]["update"].clone();
        let is_chunk = kind(line).ends_with("_chunk");
        // Of a call or a compaction.
        let runs = update["status"] == "in_progress" && update.get("rawOutput").is_none();
        let apart = [
            "",
            "usage_update",
            "available_commands_update",
            "current_mode_update",
        ];
        if runs || apart.contains(&kind(line)) {
            continue;
        }
        if let (true, Some(last)) = (is_chunk, shown.last_mut())
            && last["sessionUpdate"] == update["sessionUpdate"]
            && last["messageId"] == update["messageId"]
            && let (Some(text), Some(more)) = (
                last["content"]["text"].as_str(),
                update["content"]["text"].as_str(),
            )
        {
            last["content"]["text"] = format!("{text}{more}").into();
            continue;
        }
        shown.push(update.take());
    }
    shown
}

#[test]
fn a_loaded_thread_shows_what_its_turns_showed() {
    let scratch = Scratch::new();
    scratch.write("work/a.txt", "one\ntwo\n");
    scratch.write(
        "work/.claude/commands/fix.md",
        "Find the bug in $ARGUMENTS.\n",
    );
    let tool = |name: &str, arguments: Value| json!({"name": name, "arguments": arguments});
    // No 2 that run at once, whose ends would come in any order.
    let first = json!({
        "thinking": "I look first.",
        "text": ["I read ", "the file."],
        "calls": [
            tool("read", json!({"path": "a.txt"})),
            tool("edit", json!({"path": "a.txt",
                "edits": [{"oldText": "one", "newText": "1"}, {"oldText": "two", "newText": "2"}]})),
            tool("ls", json!({"path": "missing"})),
            tool("write", json!({"path": "b.txt", "content": "new\n"})),
            tool("todo_write", json!({"todos": [{"content": "Fix", "status": "in_progress"}]})),
            tool("edit", json!({"path": "a.txt", "edits": [{"oldText": "nine", "newText": "9"}]})),
            tool("bash", json!({"command": "echo out; exit 3"})),
            tool("bash", json!({"command": "echo fine"})),
            {"namespace": "files", "name": "gone", "arguments": {"a": 1}},
        ],
        "usage": [100, 0, 10, 0],
    });
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            reply(&serde_json::from_value(first).unwrap(), 0),
            text_reply("Done."),
            text_reply("A summary."),
            calls_reply(3, json!([tool("propose_plan", json!({"plan": "# Plan"}))])),
            calls_reply(
                4,
                json!([tool(
                    "bash",
                    json!({"command": "sleep 30", "background": true})
                )]),
            ),
            text_reply("It runs."),
        ])
        .await;
        let mut acp = Acp::start(&scratch, &server).await;
        (acp.client, acp.compactions) = ("zed", true);
        let session = acp.new_session(&scratch).await;
        let mut live = Vec::new();
        let mut context = Value::Null;
        for (id, mode, text) in [
            (10, "full", "/fix the parser"),
            (20, "full", "/compact"),
            (30, "plan", "Plan it."),
            (40, "full", "Start it."),
        ] {
            acp.set_option(id, &session, "mode", mode).await;
            let mut prompt = prompt_request(id + 1, &session, text);
            if id == 30 {
                let parts = prompt["params"]["prompt"].as_array_mut().unwrap();
                parts.push(
                    json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}),
                );
            }
            for content in prompt["params"]["prompt"].as_array().unwrap() {
                if text != "/compact" {
                    live.push(json!({"sessionUpdate": "user_message_chunk", "content": content}));
                }
            }
            acp.send(&[prompt]).await;
            let lines = acp.lines_until(|line| line["id"] == id + 1).await;
            assert_eq!(lines.last().unwrap()["result"]["stopReason"], "end_turn");
            let usage = lines.iter().rfind(|line| kind(line) == "usage_update");
            context = usage.unwrap()["params"]["update"].clone();
            live.extend(shown(&lines));
        }
        let started = (live.iter())
            .find(|line| line["rawOutput"]["type"] == "background_started")
            .expect("the background command started");
        let (call, task) = (&started["toolCallId"], &started["rawOutput"]["taskId"]);
        // It ends with the process, which no turn reports.
        let stopped = json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
            "status": "completed", "content": [], "rawOutput": {"type": "background_exited",
            "taskId": task, "exitCode": null, "reason": "stopped"}});
        acp.rest().await;
        live.push(stopped);
        // OpenAI ends each part of a thought with an event of its own, and the fake server does not.
        for thought in &mut live {
            if thought["sessionUpdate"] == "agent_thought_chunk" {
                let text = thought["content"]["text"].as_str().unwrap();
                thought["content"]["text"] = json!(format!("{text}\n\n"));
            }
        }
        // A replay knows the replacements of an edit and not the file it changed.
        let edited = (live.iter_mut())
            .find(|line| line["content"][0]["newText"] == "1\n2\n")
            .expect("the edit shows its change");
        let path = edited["content"][0]["path"].clone();
        edited["content"] = json!([{"type": "diff", "path": path,
            "oldText": "one\n...\ntwo", "newText": "1\n...\n2"}]);

        let mut acp = Acp::start(&scratch, &server).await;
        (acp.client, acp.compactions) = ("zed", true);
        acp.initialize().await;
        let named = named(&scratch, &session);
        let mut elsewhere = named.clone();
        elsewhere["cwd"] = json!(scratch.dir);
        let refused = answer(&mut acp, "session/load", elsewhere).await;
        let error = &refused["error"];
        assert_eq!(error["code"], -32602, "{refused}");
        assert_eq!(error["data"], json!({"details": error["message"]}));
        for folder in [&scratch.dir, &scratch.work()] {
            let folder = in_json(folder);
            assert!(refused.to_string().contains(&folder), "{refused}");
        }
        // Again in the process that has it open, as after a fork.
        for _ in 0..2 {
            let lines = ask(&mut acp, "session/load", named.clone()).await;
            let (answer, updates) = lines.split_last().unwrap();
            assert!(answer["result"]["configOptions"].is_array(), "{answer}");
            assert_eq!(kind(&acp.next().await), "available_commands_update");
            let usage = acp.next().await;
            assert_eq!(usage["params"]["update"], context, "{usage}");
            assert!(usage["params"].get("_meta").is_none());
            assert!(
                updates
                    .iter()
                    .all(|line| line["params"].get("_meta").is_none())
            );
            let mut loaded = shown(updates);
            let mut ids = Vec::new();
            for update in &mut loaded {
                if let Some(id) = update.as_object_mut().unwrap().remove("messageId") {
                    ids.push(id);
                }
            }
            assert_eq!(ids.len(), 4);
            assert!(ids[0] != ids[1] && ids[1] == ids[2] && ids[2] != ids[3]);
            for (loaded, live) in loaded.iter().zip(&live) {
                assert_eq!(loaded, live);
            }
            assert_eq!(loaded.len(), live.len());
        }
        acp.close_session(50, &session).await;

        // The log of an older cielR says of no call how it ended.
        let log = scratch.home().join(format!("sessions/{session}.jsonl"));
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains(",\"failed\":true") && text.contains(",\"failed\":false"));
        let text = text.replace(",\"failed\":true", "");
        fs::write(&log, text.replace(",\"failed\":false", "")).unwrap();
        let lines = ask(&mut acp, "session/load", named).await;
        acp.next_where(|line| kind(line) == "usage_update").await;
        let results = lines.iter().map(|line| &line["params"]["update"]);
        let results = results.filter(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && !update["rawOutput"]["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("background"))
        });
        let results: Vec<&Value> = results.collect();
        assert_eq!(results.len(), 10);
        for result in results {
            assert!(result["content"][0]["content"].is_object(), "{result}");
            assert!(result.get("status").is_none(), "{result}");
        }
        assert!(!lines.iter().any(|line| kind(line) == "plan"));
        acp.end().await;
    });
}

#[test]
fn a_call_that_another_process_runs_is_not_failed_until_that_process_is_gone() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let calls = json!([
            {"name": "bash", "arguments": {"command": "sleep 30", "background": true}},
            bash("sleep 30"),
        ]);
        let server = FakeServer::start(vec![calls_reply(0, calls)]).await;
        let mut runs = Acp::start(&scratch, &server).await;
        runs.client = "zed";
        let session = runs.new_session(&scratch).await;
        runs.set_option(1, &session, "mode", "full").await;
        runs.send(&[prompt_request(2, &session, "Wait.")]).await;
        let started = |line: &Value| line["params"]["update"]["rawOutput"]["type"].is_string();
        runs.next_where(started).await;

        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        acp.initialize().await;
        let mut last = async || {
            let lines = ask(&mut acp, "session/load", named(&scratch, &session)).await;
            acp.next_where(|line| kind(line) == "usage_update").await;
            assert_eq!(shown(&lines)[0]["content"]["text"], "Wait.");
            let mut last = BTreeMap::new();
            for update in lines.iter().map(|line| &line["params"]["update"]) {
                if let (Some(id), Some(status)) =
                    (update["toolCallId"].as_str(), update["status"].as_str())
                {
                    last.insert(id.to_owned(), (status.to_owned(), update.to_string()));
                }
            }
            let last = last.into_values().unzip::<_, _, Vec<_>, Vec<_>>();
            assert_eq!(last.0.len(), 2, "{last:?}");
            last
        };
        assert_eq!(last().await.0, ["in_progress"; 2]);
        runs.child.kill().await.unwrap();
        let (statuses, updates) = last().await;
        assert!(!statuses.contains(&"in_progress".to_owned()), "{updates:?}");
        let interrupted = |update: &String| update.contains("interrupted, outcome unknown");
        assert!(updates.iter().any(interrupted), "{updates:?}");
        acp.end().await;
    });
}

#[test]
fn a_thread_opened_after_a_crash_has_a_size_with_what_the_crashed_turn_logged() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let replies = vec![used_reply(10_000, false), used_reply(150_000, true)];
        let server = FakeServer::start(replies).await;
        let mut killed = Acp::start(&scratch, &server).await;
        killed.client = "zed";
        let session = killed.new_session(&scratch).await;
        killed.prompt(1, &session, "Hello.").await;
        killed_in_a_long_turn(killed, &session).await;

        let named = named(&scratch, &session);
        // A fork starts at the last turn that ended.
        for (method, sizes) in [
            ("session/resume", 20_001..20_500),
            ("session/load", 20_001..20_500),
            ("session/fork", 10_001..10_500),
        ] {
            for again in [false, true] {
                let mut acp = Acp::start(&scratch, &server).await;
                acp.client = "zed";
                acp.initialize().await;
                if again {
                    used_after(&mut acp, "session/resume", named.clone()).await;
                }
                let used = used_after(&mut acp, method, named.clone()).await;
                assert!(sizes.contains(&used), "{method} {again}: {used}");
                acp.end().await;
            }
        }
    });
}

#[test]
fn a_thread_another_process_went_on_with_has_the_size_of_its_log_or_none() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            used_reply(10_000, false),
            used_reply(100_000, false),
            used_reply(150_000, true),
        ])
        .await;
        let mut other = Acp::start(&scratch, &server).await;
        other.client = "zed";
        let session = other.new_session(&scratch).await;
        other.prompt(1, &session, "Hello.").await;
        let named = named(&scratch, &session);
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        acp.initialize().await;
        let used = used_after(&mut acp, "session/load", named.clone()).await;
        assert_eq!(used, 10_001);

        other.prompt(2, &session, "Go on.").await;
        // The resume reads nothing, so it does not know.
        let resumed = answer(&mut acp, "session/resume", named.clone()).await;
        assert!(resumed["result"].is_object(), "{resumed}");
        assert_eq!(kind(&acp.next().await), "available_commands_update");
        let next = ask(&mut acp, "session/list", json!({})).await;
        assert_eq!(next.len(), 1, "{next:?}");
        let used = used_after(&mut acp, "session/load", named.clone()).await;
        assert_eq!(used, 100_001);

        // The mode waits 3 s for the other process, and the resume not for the mode.
        let mode = json!({"jsonrpc": "2.0", "id": 3, "method": "session/set_config_option",
            "params": {"sessionId": session, "configId": "mode", "value": "plan"}});
        let resume =
            json!({"jsonrpc": "2.0", "id": 4, "method": "session/resume", "params": named});
        acp.send(&[mode, resume]).await;
        let first = acp.next_where(|line| line.get("id").is_some()).await;
        assert_eq!(first["id"], 4, "{first}");
        acp.next_where(|line| line["id"] == 3).await;

        killed_in_a_long_turn(other, &session).await;
        let used = used_after(&mut acp, "session/load", named).await;
        assert!((110_001..110_500).contains(&used), "{used}");
        acp.end().await;
    });
}

#[test]
fn a_load_during_a_turn_fails_and_keeps_what_the_user_allowed() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let call = || calls_reply(0, json!([bash("echo a > a.txt")]));
        let server = FakeServer::start(vec![call(), Reply::Hang, call(), text_reply("Done.")]);
        let server = server.await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        let session = acp.new_session(&scratch).await;
        acp.send(&[prompt_request(1, &session, "Go.")]).await;
        let asked = acp.next_where(asks_permission).await;
        acp.send(&[permission_answer(&asked, "allow_always")]).await;
        wait_for_requests(&server, 2).await;
        let busy = answer(&mut acp, "session/load", named(&scratch, &session)).await;
        assert_eq!(busy["error"]["data"]["class"], "session_busy", "{busy}");
        acp.send(&[cancel(&session)]).await;
        acp.next_where(|line| line["id"] == 1).await;
        let titles = asked_titles(&mut acp, 2, &session, &["reject_once"]).await;
        assert!(titles.is_empty(), "{titles:?}");
        acp.end().await;
    });
}

#[test]
fn a_thread_whose_first_prompt_failed_is_listed_after_the_next_one() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let failed = json!({"status": 400, "body": {"error": {"message": "Bad field."}}});
        let failed = reply(&serde_json::from_value(failed).unwrap(), 0);
        let server = FakeServer::start(vec![failed, text_reply("Done.")]).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        let session = acp.new_session(&scratch).await;
        let answered = acp.prompt(1, &session, "Fix it.").await;
        assert!(answered.get("error").is_some(), "{answered}");
        let list = answer(&mut acp, "session/list", json!({})).await;
        assert_eq!(list["result"], json!({"sessions": []}));
        acp.prompt(2, &session, "Fix it now.").await;
        let list = answer(&mut acp, "session/list", json!({})).await;
        assert_eq!(list["result"]["sessions"][0]["title"], "Fix it now.");
        acp.end().await;
    });
}

#[test]
fn a_delete_waits_for_the_load_or_resume_before_it() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_reply("Yes.")]).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        let session = acp.new_session(&scratch).await;
        acp.prompt(1, &session, "Hello.").await;
        for method in ["session/resume", "session/load"] {
            acp.close_session(2, &session).await;
            let request = |id: u64, method: &str| {
                json!({"jsonrpc": "2.0", "id": id, "method": method,
                    "params": named(&scratch, &session)})
            };
            acp.send(&[request(3, method), request(4, "session/delete")])
                .await;
            let mut answers = BTreeMap::new();
            while answers.len() < 2 {
                let line = acp.next().await;
                if let Some(id) = line["id"].as_u64() {
                    answers.insert(id, line);
                }
            }
            assert!(answers[&3].get("result").is_some(), "{answers:?}");
            let class = &answers[&4]["error"]["data"]["class"];
            assert_eq!(class, "session_busy", "{method}: {answers:?}");
        }
        acp.rest().await;
    });
}

#[test]
fn a_cancel_and_a_close_end_a_load_at_any_time() {
    let scratch = Scratch::new();
    let id = new_id();
    let header = json!({"version": 1, "sessionId": id, "cwd": scratch.work(), "route": "chatgpt"});
    let mut log = format!("{header}\n");
    let text = "x".repeat(UNREAD_MAX_BYTES / 16);
    for seq in 1..=64 {
        let item = json!({"role": "user", "content": [{"type": "input_text", "text": text}]});
        log.push_str(&format!("{{\"seq\":{seq},\"user\":{item}}}\n"));
    }
    scratch.write(&format!("home/sessions/{id}.jsonl"), &log);
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        acp.initialize().await;
        let load = json!({"jsonrpc": "2.0", "id": 1, "method": "session/load",
            "params": named(&scratch, &id)});
        // While the client does not read, and before cielR opened the thread.
        for replays in [true, false] {
            for end in ["session/cancel", "session/close"] {
                let mut request =
                    json!({"jsonrpc": "2.0", "method": end, "params": {"sessionId": id}});
                if end == "session/close" {
                    request["id"] = json!(2);
                }
                if replays {
                    acp.send(std::slice::from_ref(&load)).await;
                    acp.next().await;
                    acp.send(&[request]).await;
                } else {
                    acp.send(&[load.clone(), request]).await;
                }
                let mut open = 1 + usize::from(end == "session/close");
                while open > 0 {
                    let line = acp.next().await;
                    match line["id"].as_u64() {
                        Some(1) => {
                            assert_eq!(line["error"]["data"]["retryable"], true, "{end}: {line}");
                        }
                        Some(_) => assert_eq!(line["result"], json!({})),
                        None => continue,
                    }
                    open -= 1;
                }
            }
        }
        // It is not open.
        let deleted = answer(&mut acp, "session/delete", json!({"sessionId": id})).await;
        assert_eq!(deleted["result"], json!({}), "{deleted}");
        acp.end().await;
    });
}

#[test]
fn a_fork_in_another_folder_shows_each_file_in_the_folder_of_its_turn() {
    let scratch = Scratch::new();
    let other = scratch.dir.join("other");
    scratch.write("work/a.txt", "a");
    scratch.write("other/a.txt", "b");
    run(LIMIT, async {
        let read = |n| calls_reply(n, json!([{"name": "read", "arguments": {"path": "a.txt"}}]));
        let replies = vec![read(0), text_reply("A."), read(1), text_reply("B.")];
        let server = FakeServer::start(replies).await;
        let mut acp = Acp::start(&scratch, &server).await;
        acp.client = "zed";
        let source = acp.new_session(&scratch).await;
        acp.prompt(1, &source, "Read it.").await;
        let params = json!({"sessionId": source, "cwd": other, "mcpServers": []});
        let forked = answer(&mut acp, "session/fork", params.clone()).await;
        acp.next().await;
        let fork = &forked["result"]["sessionId"];
        acp.prompt(2, fork.as_str().unwrap(), "Read it here.").await;
        let load = json!({"sessionId": fork, "cwd": other, "mcpServers": []});
        let lines = ask(&mut acp, "session/load", load).await;
        let paths = lines.iter().filter(|line| kind(line) == "tool_call");
        let paths: Vec<_> = paths
            .map(|line| &line["params"]["update"]["locations"][0]["path"])
            .collect();
        assert_eq!(
            paths,
            [
                &json!(scratch.work().join("a.txt")),
                &json!(other.join("a.txt"))
            ]
        );
        acp.rest().await;
    });
}

#[test]
fn ciel_and_the_claude_route_get_no_session_load() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(Vec::new()).await;
        for (route, client, others) in [
            ("chatgpt", "t3-code", false),
            ("chatgpt", "zed", true),
            ("claude", "zed", true),
        ] {
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command.env(TEST_RESPONSES_URL_ENV, server.url());
            let mut acp = Acp::launch(&scratch, route, command).await;
            let info = json!({"protocolVersion": 1, "clientInfo": {"name": client}});
            let initialized = answer(&mut acp, "initialize", info).await;
            let capabilities = &initialized["result"]["agentCapabilities"];
            let loads = others && route == "chatgpt";
            assert_eq!(capabilities["loadSession"], loads);
            for method in ["list", "delete"] {
                let offered = capabilities["sessionCapabilities"].get(method).is_some();
                assert_eq!(offered, others, "{method}");
            }
            let params = json!({"sessionId": new_id(), "cwd": "/", "mcpServers": []});
            for (method, offered) in [("list", others), ("delete", others), ("load", loads)] {
                let answer = answer(&mut acp, &format!("session/{method}"), params.clone()).await;
                let error = &answer["error"];
                assert_eq!(error["code"] != -32601, offered, "{method}: {answer}");
                if !offered {
                    let details = others.then(|| json!({"details": error["message"]}));
                    assert_eq!(error.get("data"), details.as_ref());
                }
            }
            acp.end().await;
        }
    });
}
