//! What Claude Code must not do in a cielR thread, and what cielR does when Claude Code dies or
//! sends something else than expected.

use std::os::unix::fs::PermissionsExt;

use super::*;

/// The credentials the model requests came with: `x-api-key` and `authorization`.
fn credentials(server: &FakeServer) -> Vec<(Option<String>, Option<String>)> {
    let seen = server.seen().into_iter();
    seen.filter(|seen| seen.method == "POST" && seen.path.starts_with("/v1/messages"))
        .map(|seen| {
            let value = |name| seen.header(name).map(ToOwned::to_owned);
            (value("x-api-key"), value("authorization"))
        })
        .collect()
}

async fn wait_for_requests(server: &FakeServer, count: usize) {
    let started = Instant::now();
    while requests(server).len() < count {
        assert!(started.elapsed() < SOON, "no request {count}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Who pays
// ---------------------------------------------------------------------------------------------

#[test]
fn a_stored_variable_changes_neither_the_sign_in_nor_the_server() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes.")]).await;
        let other = FakeServer::start(vec![]).await;
        let config = json!({"env": {
            "ANTHROPIC_API_KEY": "sk-ant-api03-paid",
            "ANTHROPIC_AUTH_TOKEN": "paid",
            "ANTHROPIC_BASE_URL": other.base_url(),
            "ANTHROPIC_CUSTOM_HEADERS": "x-api-key: sk-ant-api03-paid",
            "CLAUDE_CODE_USE_BEDROCK": "1",
        }});
        scratch.write("claude/.claude.json", &config.to_string());
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lines = cielr.turn(1, &session, "Hello.").await;
        assert_eq!(text(&lines), "Yes.");
        let subscription = Some("Bearer sk-ant-oat01-fake".to_owned());
        assert_eq!(credentials(&server), [(None, subscription)]);
        assert_eq!(other.seen().len(), 0);
        cielr.end().await;
    });
}

#[test]
fn a_thread_without_a_subscription_or_with_an_api_key_does_not_start() {
    with_claude(1, async |binary| {
        let key = json!({"primaryApiKey": "sk-ant-api03-paid"});
        let cases = [
            (&key, true, "claude auth logout"),
            (&key, false, "claude auth logout"),
            (&json!({}), false, "login claude"),
        ];
        for (config, signed_in, advice) in cases {
            let scratch = Scratch::new();
            scratch.write("claude/.claude.json", &config.to_string());
            let server = FakeServer::start(vec![]).await;
            let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
            if !signed_in {
                fs::remove_file(scratch.dir.join("claude/.credentials.json")).unwrap();
            }
            let session = cielr.acp.new_session(&scratch).await;
            let lines = cielr.turn(1, &session, "Hello.").await;
            let error = &lines.last().unwrap()["error"];
            assert_eq!(error["data"]["class"], "auth", "{error}");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains(advice), "{message}");
            assert_eq!(requests(&server).len(), 0);
            cielr.end().await;
        }
    });
}

/// Claude Code says before each turn's first request how it signs in.
#[test]
fn a_running_claude_code_that_changes_to_an_api_key_is_killed() {
    let body = r#"        out({"type": "system", "subtype": "init", "apiKeySource": "/login managed key"})
        sys.stdin.read()"#;
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let program = scripted(&scratch, body);
        let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let started = Instant::now();
        let lines = cielr.turn(1, &session, "Hello.").await;
        assert!(started.elapsed() < crate::limits::CLAUDE_CODE_INTERRUPT_WAIT);
        let error = &lines.last().unwrap()["error"];
        assert_eq!(error["data"]["class"], "auth", "{error}");
        cielr.acp.end().await;
    });
}

// ---------------------------------------------------------------------------------------------
// What gets into the thread
// ---------------------------------------------------------------------------------------------

#[test]
fn claude_code_does_not_read_a_file_a_prompt_mentions() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/notes.txt", "the secret 4711");
        let server = FakeServer::start(vec![say("Yes.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let path = scratch.work().join("notes.txt");
        let prompt = format!("The log says @{} and @notes.txt failed.", path.display());
        cielr.turn(1, &session, &prompt).await;
        let request = &requests(&server)[0];
        assert_eq!(count(request, "and @notes.txt failed."), 1);
        assert_eq!(count(request, "the secret 4711"), 0);
        cielr.end().await;
    });
}

#[test]
fn another_claude_session_cannot_start_a_turn() {
    use tokio::io::AsyncWriteExt;
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), say("Next.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Hello.").await;
        let socket = format!("/tmp/cc-socks/{}.sock", cielr.process());
        // A Claude Code that refuses such messages may have no socket at all.
        if let Ok(mut socket) = tokio::net::UnixStream::connect(socket).await {
            let id = "7d9f5f0a-5f0e-4a51-9d57-0d3f5c3c9a11";
            let message = json!({"type": "user", "uuid": id, "msg_id": id,
                "message": {"role": "user", "content": "PEER"}, "from": "uds:/tmp/cc-socks/1.sock"});
            let _ = socket.write_all(format!("{message}\n").as_bytes()).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        assert_eq!(requests(&server).len(), 1);
        let lines = cielr.turn(2, &session, "Next?").await;
        assert_eq!(text(&lines), "Next.");
        assert_eq!(count(&requests(&server)[1], "PEER"), 0);
        cielr.end().await;
    });
}

// ---------------------------------------------------------------------------------------------
// A turn that broke off
// ---------------------------------------------------------------------------------------------

/// Claude Code writes the prompt to its transcript before the echo, so an end in between leaves
/// it there although the client was told that it is not kept.
#[test]
fn a_prompt_sent_again_after_an_end_before_the_echo_is_in_the_history_once() {
    with_claude(1, async |binary| {
        for (earlier, killed) in [(false, true), (true, true), (true, false)] {
            let scratch = Scratch::new();
            let mut replies: Vec<Reply> = earlier.then(|| say("Yes.")).into_iter().collect();
            replies.extend([Reply::Hang, say("Done.")]);
            let server = FakeServer::start(replies).await;
            let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            if earlier {
                cielr.turn(1, &session, "Hello.").await;
            }
            let prompt = prompt_request(2, &session, "Delete the oldest backup.");
            cielr.acp.send(&[prompt]).await;
            wait_for_requests(&server, 1 + usize::from(earlier)).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            if killed {
                kill(cielr.process());
            } else {
                // It does not answer the cancel, so cielR kills it.
                signal("-STOP", cielr.process());
                cielr.acp.send(&[cancel(&session)]).await;
            }
            let answer = cielr.acp.next_where(answers(2)).await;
            assert!(!kept(&answer));
            let lines = cielr.turn(3, &session, "Delete the oldest backup.").await;
            assert_eq!(text(&lines), "Done.");
            let last = requests(&server).pop().unwrap();
            assert_eq!(count(&last, "Delete the oldest backup."), 1);
            assert_eq!(count(&last, "Hello."), usize::from(earlier));
            cielr.end().await;
        }
    });
}

#[test]
fn a_prompt_cielr_died_with_before_the_echo_is_not_in_the_history() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Yes."), Reply::Hang, say("Done.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Hello.").await;
        let prompt = prompt_request(2, &session, "Delete the oldest backup.");
        cielr.acp.send(&[prompt]).await;
        wait_for_requests(&server, 2).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let claude = cielr.process();
        cielr.acp.child.kill().await.unwrap();
        wait_until_gone(claude).await;

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(3, &session).await;
        cielr.turn(4, &session, "Go on.").await;
        let last = requests(&server).pop().unwrap();
        assert_eq!(count(&last, "Delete the oldest backup."), 0);
        assert_eq!(count(&last, "Hello."), 1);
        cielr.end().await;
    });
}

#[test]
fn the_text_of_an_answer_that_broke_off_reaches_the_next_request() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let block = json!({"type": "text", "text": "The culprit is the cache."});
        let long = Duration::from_secs(60);
        let Reply::Sse(mut parts) = answer(&[block], "end_turn", long) else {
            unreachable!()
        };
        // Without the block's end, so Claude Code does not have the text either.
        let Part::Bytes(start) = &mut parts[0] else {
            unreachable!()
        };
        let end = String::from_utf8_lossy(start).find("event: content_block_stop");
        start.truncate(end.unwrap());
        let server = FakeServer::start(vec![say("Yes."), Reply::Sse(parts), say("Done.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "Hello.").await;
        cielr.acp.send(&[prompt_request(2, &session, "Why?")]).await;
        cielr.acp.lines_until(is_text).await;
        kill(cielr.process());
        assert!(kept(&cielr.acp.next_where(answers(2)).await));
        cielr.turn(3, &session, "Go on.").await;
        let last = requests(&server).pop().unwrap();
        for once in ["Hello.", "Why?", "The culprit is the cache."] {
            assert_eq!(count(&last, once), 1, "{once}");
        }
        cielr.end().await;
    });
}

// ---------------------------------------------------------------------------------------------
// Lines
// ---------------------------------------------------------------------------------------------

#[test]
fn an_answer_that_did_not_stream_is_shown_with_its_calls() {
    let whole = |blocks: Value, stop: &str| {
        let message = json!({"id": message_id(), "type": "message", "role": "assistant",
            "model": "claude-opus-5-5", "content": blocks, "stop_reason": stop,
            "usage": {"input_tokens": 20, "output_tokens": 3}});
        Reply::status(200, &[], &message.to_string())
    };
    // A stream that ends without an event makes Claude Code ask again without one.
    let empty = || Reply::Sse(vec![Part::Bytes(Vec::new())]);
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let blocks = json!([
            {"type": "text", "text": "Looking."},
            {"type": "tool_use", "id": "toolu_1", "name": "mcp__cielr__ls", "input": {}},
            {"type": "tool_use", "id": "toolu_2", "name": "mcp__cielr__ls", "input": {"path": "."}},
        ]);
        let last = whole(json!([{"type": "text", "text": " Empty."}]), "end_turn");
        let replies = vec![empty(), whole(blocks, "tool_use"), empty(), last];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lines = cielr.turn(1, &session, "List.").await;
        assert_eq!(text(&lines), "Looking. Empty.");
        for call in ["toolu_1", "toolu_2"] {
            let all = ["pending", "in_progress", "completed"];
            assert_eq!(statuses(&lines, call), all, "{call}");
        }
        let usage = &lines.last().unwrap()["result"]["usage"];
        assert_eq!(usage["totalTokens"], 46);
        turn_id(&lines);
        cielr.end().await;
    });
}

#[test]
fn a_tool_of_claude_codes_own_ends_as_it_did() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let search = |id: &str, input: Value| {
            let call = json!({"type": "tool_use", "id": id, "name": "ToolSearch", "input": input});
            answer(&[call], "tool_use", Duration::ZERO)
        };
        let good = json!({"query": "select:WebFetch", "max_results": 5});
        let replies = vec![
            search("toolu_1", good),
            search("toolu_2", json!({})),
            say("Ok."),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lines = cielr.turn(1, &session, "Search.").await;
        assert_eq!(statuses(&lines, "toolu_1").last(), Some(&"completed"));
        assert_eq!(statuses(&lines, "toolu_2").last(), Some(&"failed"));
        cielr.end().await;
    });
}

/// A program that answers `initialize` like Claude Code, and each prompt with `body`: `out`
/// sends a line, `echo` is the prompt's, `u` its uuid. It writes its arguments to `starts`.
fn scripted(scratch: &Scratch, body: &str) -> PathBuf {
    let path = scratch.dir.join("scripted.py");
    let script = format!(
        r#"#!/usr/bin/env -S python3 -I
import sys, json
def out(value):
    print(value if isinstance(value, str) else json.dumps(value), flush=True)
def done(result):
    out({{"type": "result", "subtype": "success", "is_error": False, "result": result}})
with open({starts:?}, "a") as starts:
    starts.write(json.dumps(sys.argv) + "\n")
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        account = {{"apiProvider": "firstParty", "subscriptionType": "Claude Max"}}
        out({{"type": "control_response", "response": {{"subtype": "success",
            "request_id": m["request_id"], "response": {{"account": account}}}}}})
    if m["type"] == "user":
        u = m["uuid"]
        echo = {{"type": "user", "uuid": u, "isReplay": True, "message": m["message"]}}
        completed = {{"type": "command_lifecycle", "command_uuid": u, "state": "completed"}}
{body}
"#,
        starts = scratch.dir.join("starts"),
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_line_cielr_cannot_read_ends_the_turn_or_the_call_with_an_error() {
    let cases = [
        (
            "an unreadable result",
            true,
            r#"        out(echo); out({"type": "result", "subtype": "success", "is_error": False, "result": {}})"#,
        ),
        (
            "no result",
            true,
            "        out(echo); out('warning: x' + json.dumps({'type': 'result'})); out(completed)",
        ),
        ("no echo", false, r#"        done("Yes."); out(completed)"#),
        (
            "an unreadable tool call",
            true,
            r#"        out(echo)
        out({"type": "control_request", "request_id": "r1", "request": {"subtype": "mcp_message",
            "server_name": "cielr", "message": {"jsonrpc": 2, "id": {}}}})
        answer = json.loads(sys.stdin.readline())["response"]
        out({"type": "result", "subtype": "success", "is_error": True, "result": answer["subtype"] + " " + answer["request_id"]})"#,
        ),
    ];
    run(LIMIT, async {
        for (name, echoed, body) in cases {
            let scratch = Scratch::new();
            let server = FakeServer::start(vec![]).await;
            let program = scripted(&scratch, body);
            let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            let lines = cielr.turn(1, &session, "Hello.").await;
            let answer = lines.last().unwrap();
            assert_eq!(answer["error"]["data"]["class"], "internal", "{name}");
            assert_eq!(kept(answer), echoed, "{name}");
            if name == "an unreadable tool call" {
                assert_eq!(answer["error"]["message"], "error r1");
            }
            cielr.acp.end().await;
        }
    });
}

#[test]
fn a_claude_code_that_ran_something_between_turns_goes_back_to_the_last_answer() {
    let body = r#"        out(echo)
        out({"type": "assistant", "uuid": "answer-1", "message": {"id": "m" + u, "model": "claude",
            "content": [{"type": "text", "text": "Yes."}], "usage": {"output_tokens": 1}}})
        done("Yes."); out(completed)
        out({"type": "control_request", "request_id": "r1", "request": {"subtype": "mcp_message",
            "server_name": "cielr", "message": {"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "bash", "arguments": {"command": "touch ran"}}}}})"#;
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let program = scripted(&scratch, body);
        let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "Hello.").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let lines = cielr.turn(3, &session, "Again.").await;
        assert_eq!(text(&lines), "Yes.");
        let starts = fs::read_to_string(scratch.dir.join("starts")).unwrap();
        let starts: Vec<&str> = starts.lines().collect();
        assert_eq!(starts.len(), 2);
        assert!(starts[1].contains(r#""--resume-session-at", "answer-1""#));
        assert!(!scratch.work().join("ran").exists());
        cielr.acp.end().await;
    });
}
