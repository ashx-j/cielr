//! What Claude Code must not do in a cielR thread, and what cielR does when Claude Code dies or
//! sends something else than expected.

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
            (&key, true, "logout claude"),
            (&key, false, "logout claude"),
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
#[cfg(unix)]
#[test]
fn a_running_claude_code_that_changes_to_an_api_key_is_killed() {
    run(LIMIT, async {
        for source in [json!({"apiKeySource": "/login managed key"}), json!({})] {
            let scratch = Scratch::new();
            let server = FakeServer::start(vec![]).await;
            let body = format!(
                r#"        out({{"type": "system", "subtype": "init", **{source}}})
        sys.stdin.read()"#
            );
            let program = scripted(&scratch, &body);
            let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            let started = Instant::now();
            let lines = cielr.turn(1, &session, "Hello.").await;
            assert!(started.elapsed() < crate::limits::CLAUDE_CODE_INTERRUPT_WAIT);
            let error = &lines.last().unwrap()["error"];
            assert_eq!(error["data"]["class"], "auth", "{source}: {error}");
            cielr.acp.end().await;
        }
    });
}

/// The sign-in goes away in the middle of a turn, and another of Anthropic's tools has one that
/// bills an organization.
#[test]
fn a_profile_of_another_tool_never_replaces_the_sign_in() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let folder = match cfg!(windows) {
            true => "user/AppData/Roaming/Anthropic",
            false => "user/.config/anthropic",
        };
        let config = json!({"version": "1.0", "organization_id": "7d9f5f0a-5f0e-4a51-9d57-0d3f5c3c9a11",
            "authentication": {"type": "user_oauth"}});
        scratch.write(
            &format!("{folder}/configs/default.json"),
            &config.to_string(),
        );
        let token = json!({"version": "1.0", "type": "oauth_token", "refresh_token": "r",
            "access_token": "sk-ant-oat01-profile", "expires_at": 4_000_000_000_u64});
        let profile = format!("{folder}/credentials/default.json");
        scratch.write(&profile, &token.to_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let private = fs::Permissions::from_mode(0o600);
            fs::set_permissions(scratch.dir.join(&profile), private).unwrap();
        }
        scratch.fifo("holds/test");
        let server = FakeServer::start(vec![bash("cargo test"), say("Paid.")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.acp.send(&[prompt_request(2, &session, "Go.")]).await;
        let running = has_status("toolu_1", "in_progress");
        cielr.acp.next_where(running).await;
        fs::remove_file(scratch.dir.join("claude/.credentials.json")).unwrap();
        // Claude Code looks at the file again after some seconds.
        tokio::time::sleep(Duration::from_secs(3)).await;
        scratch.release("holds/test").await;
        let answer = cielr.acp.next_where(answers(2)).await;
        assert_eq!(answer["error"]["data"]["class"], "auth", "{answer}");
        assert_eq!(credentials(&server).len(), 1, "{:?}", credentials(&server));
        cielr.end().await;
    });
}

#[cfg(unix)]
#[test]
fn a_file_left_out_of_the_prompt_is_announced_once_also_after_a_compaction_and_a_restart() {
    let is_notice = |line: &Value| line["params"]["update"]["sessionUpdate"] == "notice";
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("key", "secret-of-a-key");
        std::os::unix::fs::symlink(scratch.dir.join("key"), scratch.work().join("AGENTS.md"))
            .unwrap();
        let replies = || {
            vec![
                say("One."),
                say("<summary>\nIt went.\n</summary>"),
                say("Two."),
            ]
        };
        let server = FakeServer::start(replies()).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lines = cielr.turn(1, &session, "Go.").await;
        let notices: Vec<_> = lines.iter().filter(|line| is_notice(line)).collect();
        assert_eq!(notices.len(), 1, "{lines:#?}");
        let update = &notices[0]["params"]["update"];
        assert_eq!(update["severity"], "warning");
        let description = update["description"].as_str().unwrap();
        assert!(description.contains("work/AGENTS.md"), "{description}");
        let lines = cielr.turn(2, &session, "/compact").await;
        assert!(!lines.iter().any(is_notice));
        cielr.end().await;

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(2, &session).await;
        let lines = cielr.turn(3, &session, "Go on.").await;
        assert_eq!(text(&lines), "Two.");
        assert!(!lines.iter().any(is_notice));
        let sent = requests(&server);
        assert!(
            sent.iter()
                .all(|sent| !sent.to_string().contains("secret-of-a-key"))
        );
        cielr.end().await;
    });
}

/// `get_settings` as Claude Code answers it on a machine whose administrator set these.
#[cfg(unix)]
#[test]
fn a_setting_of_the_machines_administrator_that_moves_requests_is_refused() {
    let account = json!({"apiProvider": "firstParty", "subscriptionType": "Claude Max"});
    let helper = json!({"apiProvider": "firstParty", "apiKeySource": "apiKeyHelper"});
    let env = json!({"ANTHROPIC_BASE_URL": "https://gateway.example", "ANTHROPIC_API_KEY": "",
        "OPENAI_API_KEY": "sk-other"});
    let profiles = json!({"ANTHROPIC_CONFIG_DIR": "/etc/anthropic"});
    let of = |env| json!({"env": env});
    let refused = "claude_unavailable";
    let cases = [
        (
            &account,
            of(env),
            refused,
            "machine set ANTHROPIC_BASE_URL,",
        ),
        (&account, of(profiles), refused, "ANTHROPIC_CONFIG_DIR"),
        // Claude Code answered with an error.
        (&account, Value::Null, refused, "did not say"),
        (&helper, of(json!({})), "auth", "apiKeyHelper"),
    ];
    run(LIMIT, async {
        for (account, settings, class, named) in cases {
            let scratch = Scratch::new();
            let server = FakeServer::start(vec![]).await;
            let about = json!({"account": account, "effective": settings});
            let program = scripted_as(&scratch, &about, "        pass");
            let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            let lines = cielr.turn(1, &session, "Hello.").await;
            let error = &lines.last().unwrap()["error"];
            assert_eq!(error["data"]["class"], class, "{error}");
            assert_eq!(error["data"]["retryable"], false, "{error}");
            let message = error["message"].as_str().unwrap();
            assert!(message.contains(named), "{message}");
            assert!(!message.contains("logout"), "{message}");
            cielr.acp.end().await;
        }
    });
}

/// A client that sends a prompt again by itself would never stop while the user has to act.
#[cfg(unix)]
#[test]
fn only_a_claude_code_that_can_work_again_by_itself_is_worth_a_retry() {
    let about = |version: &str, provider: &str| {
        let account = json!({"apiProvider": provider, "subscriptionType": "Claude Max"});
        json!({"claude_code_version": version, "account": account, "effective": {}})
    };
    run(LIMIT, async {
        for (case, retryable) in [
            ("missing", false),
            ("not a program", false),
            ("too old", false),
            ("another provider", false),
            ("exits at its start", false),
            ("exits in a turn", true),
        ] {
            let scratch = Scratch::new();
            let program = match case {
                "missing" => scratch.dir.join("nowhere/claude"),
                "not a program" => {
                    scratch.write("claude.txt", "");
                    scratch.dir.join("claude.txt")
                }
                "too old" => scripted_as(&scratch, &about("2.1.200", "firstParty"), ""),
                "another provider" => scripted_as(&scratch, &about("2.1.322", "bedrock"), ""),
                "exits at its start" => {
                    let program = scripted(&scratch, "");
                    let script = fs::read_to_string(&program).unwrap();
                    let broken = script.replace("import sys, json", "import nothing");
                    fs::write(&program, broken).unwrap();
                    program
                }
                _ => scripted(&scratch, "        sys.exit(1)"),
            };
            let server = FakeServer::start(vec![]).await;
            let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            let lines = cielr.turn(1, &session, "Hello.").await;
            let data = &lines.last().unwrap()["error"]["data"];
            assert_eq!(data["class"], "claude_unavailable", "{case}: {data}");
            assert_eq!(data["retryable"], retryable, "{case}: {data}");
            cielr.acp.end().await;
        }
    });
}

#[cfg(unix)]
#[test]
fn extra_usage_is_announced_once_and_is_no_plan_limit() {
    let title = |line: &Value| {
        let update = &line["params"]["update"];
        (update["sessionUpdate"] == "notice").then(|| update["title"].to_string())
    };
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let paid = |text: &str| {
            let message = json!({"id": message_id(), "type": "message", "role": "assistant",
                "model": "claude-opus-5-5", "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn", "usage": {"input_tokens": 20, "output_tokens": 3}});
            let unified = "anthropic-ratelimit-unified";
            let headers = [
                ("status", "rejected"),
                ("representative-claim", "five_hour"),
                ("reset", "1900000000"),
                ("overage-status", "allowed"),
                ("overage-in-use", "true"),
            ]
            .map(|(name, value)| (format!("{unified}-{name}"), value));
            let headers = headers
                .each_ref()
                .map(|(name, value)| (name.as_str(), *value));
            Reply::status(200, &headers, &message.to_string())
        };
        // Claude Code takes a whole answer, with its headers, after an empty stream.
        let empty = || Reply::Sse(vec![Part::Bytes(Vec::new())]);
        let replies = vec![empty(), paid("One."), empty(), paid("Two.")];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let mut lines = cielr.turn(1, &session, "Go.").await;
        lines.extend(cielr.turn(2, &session, "Go on.").await);
        assert_eq!(text(&lines), "One.Two.");
        let notices: Vec<String> = lines.iter().filter_map(title).collect();
        assert_eq!(notices, [r#""This turn is billed as extra usage""#]);
        cielr.end().await;
    });
    let body = r#"        out(echo)
        out({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected",
            "rateLimitType": "five_hour", "resetsAt": 1900000000, "isUsingOverage": True}})
        out({"type": "result", "subtype": "error_during_execution", "is_error": True})"#;
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let program = scripted(&scratch, body);
        let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lines = cielr.turn(1, &session, "Go.").await;
        assert_eq!(lines.iter().filter_map(title).count(), 1);
        let answer = lines.last().unwrap();
        assert_eq!(answer["error"]["data"]["class"], "internal", "{answer}");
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

#[cfg(unix)]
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
                freeze(cielr.process());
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

#[test]
fn a_finished_call_reaches_the_model_after_its_turn_failed_and_the_next_one_died() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![
            say("Hi."),
            bash("echo sum $((4000 + 711))"),
            refuse(429, "rate_limit_error", "Slow down.", &[]),
            Reply::Hang,
            say("Done."),
        ])
        .await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "Hello.").await;
        cielr.turn(3, &session, "Deploy it.").await;
        cielr
            .acp
            .send(&[prompt_request(4, &session, "Status?")])
            .await;
        wait_for_requests(&server, 4).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        kill(cielr.process());
        cielr.acp.next_where(answers(4)).await;
        cielr.turn(5, &session, "And now?").await;
        let last = requests(&server).pop().unwrap();
        for once in ["Hello.", "Deploy it.", "4000 + 711", "sum 4711"] {
            assert_eq!(count(&last, once), 1, "{once}");
        }
        assert_eq!(count(&last, "internal error"), 0);
        cielr.end().await;
    });
}

#[test]
fn a_kept_prompt_stays_whole_after_a_cancel_or_a_refusal_and_an_idle_stop() {
    with_claude(1, async |binary| {
        for cancelled in [false, true] {
            let scratch = Scratch::new();
            let looking = json!({"type": "text", "text": "Looking."});
            let second = match cancelled {
                true => answer(&[looking], "end_turn", Duration::from_secs(60)),
                false => refuse(429, "rate_limit_error", "Slow down.", &[]),
            };
            let server = FakeServer::start(vec![say("Hi."), second, say("Next.")]).await;
            let warm = Some(Duration::from_millis(300));
            let mut cielr = Cielr::start(&scratch, &server, &binary, warm).await;
            let session = cielr.acp.new_session(&scratch).await;
            cielr.turn(1, &session, "Hello.").await;
            let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
            let long = format!("{}MIDDLE-4711 {}", "a ".repeat(15_000), "b ".repeat(15_000));
            let mut prompt = prompt_request(2, &session, &long);
            let image = json!({"type": "image", "data": png, "mimeType": "image/png"});
            prompt["params"]["prompt"]
                .as_array_mut()
                .unwrap()
                .push(image);
            cielr.acp.send(&[prompt]).await;
            if cancelled {
                cielr.acp.next_where(is_text).await;
                cielr.acp.send(&[cancel(&session)]).await;
            }
            assert!(kept(&cielr.acp.next_where(answers(2)).await));
            cielr.wait_for(0, SOON).await;
            cielr.turn(3, &session, "Go on.").await;
            let last = requests(&server).pop().unwrap();
            let held = ["image/png", "MIDDLE-4711"].map(|text| count(&last, text));
            assert_eq!(held, [1, 1], "cancelled: {cancelled}");
            cielr.end().await;
        }
    });
}

/// A block over what a recovered message may hold, so the text that brings it back lacks its middle.
#[test]
fn instructions_a_recovery_cut_reach_the_model_again() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(["1", "2", "3"].map(say).into()).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let half = "x ".repeat(8_000);
        let block = format!("<rules>{half}Be brief. {half}</rules>");
        let prompt = |text: &str| format!("{block}\n<user_request>{text}</user_request>");
        cielr.turn(1, &session, &prompt("One.")).await;
        for id in [2, 4] {
            cielr.end().await;
            if id == 2 {
                fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();
            }
            cielr = Cielr::start(&scratch, &server, &binary, None).await;
            cielr.acp.resume(id, &session).await;
            cielr.turn(id + 1, &session, &prompt("Again.")).await;
            let last = requests(&server).pop().unwrap();
            assert_eq!(count(&last, "Be brief."), 1, "after {id}");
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
/// sends a line, `echo` is the prompt's, `u` its uuid. It writes its arguments to `starts`. Windows
/// starts no script as a program, so the tests with one run on Unix only.
#[cfg(unix)]
fn scripted(scratch: &Scratch, body: &str) -> PathBuf {
    let account = json!({"apiProvider": "firstParty", "subscriptionType": "Claude Max"});
    scripted_as(scratch, &json!({"account": account, "effective": {}}), body)
}

/// `scripted`, with `about` as the answer to every control request.
#[cfg(unix)]
fn scripted_as(scratch: &Scratch, about: &Value, body: &str) -> PathBuf {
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
        out({{"type": "control_response", "response": {{"subtype": "success",
            "request_id": m["request_id"], "response": json.loads({about:?})}}}})
    if m["type"] == "user":
        u = m["uuid"]
        echo = {{"type": "user", "uuid": u, "isReplay": True, "message": m["message"]}}
        completed = {{"type": "command_lifecycle", "command_uuid": u, "state": "completed"}}
{body}
"#,
        starts = scratch.dir.join("starts"),
        about = about.to_string(),
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn a_command_claude_code_left_running_ends_when_claude_code_exits() {
    run(LIMIT, async {
        for by_itself in [false, true] {
            let scratch = Scratch::new();
            let server = FakeServer::start(vec![]).await;
            let left = scratch.dir.join("left");
            let end = match by_itself {
                true => "sys.exit(1)",
                false => r#"out(echo); done("Hi."); out(completed)"#,
            };
            let body = format!(
                r#"        import subprocess
        quiet = subprocess.DEVNULL
        command = subprocess.Popen(["sleep", "300"], stdout=quiet, stderr=quiet)
        with open({left:?}, "w") as left:
            left.write(str(command.pid))
        {end}"#
            );
            let program = scripted(&scratch, &body);
            let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            cielr.turn(1, &session, "Hello.").await;
            let command = fs::read_to_string(left).unwrap().parse().unwrap();
            if by_itself {
                wait_until_gone(command).await;
            }
            cielr.acp.end().await;
            wait_until_gone(command).await;
        }
    });
}

#[cfg(unix)]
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
            assert_eq!(answer["error"]["data"]["retryable"], false, "{name}");
            assert_eq!(kept(answer), echoed, "{name}");
            if name == "an unreadable tool call" {
                assert_eq!(answer["error"]["message"], "error r1");
            }
            cielr.acp.end().await;
        }
    });
}

#[cfg(unix)]
#[test]
fn a_claude_code_that_ran_something_between_turns_goes_back_to_the_last_answer() {
    /// What comes after Claude Code ran something.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Then {
        Prompt,
        CancelledPrompt,
        /// The idle timer stops Claude Code first.
        Stop,
    }
    let body = r#"        out(echo)
        out({"type": "assistant", "uuid": "answer-1", "message": {"id": "m" + u, "model": "claude",
            "content": [{"type": "text", "text": "Yes."}], "usage": {"output_tokens": 1}}})
        done("Yes."); out(completed)
        out({"type": "control_request", "request_id": "r1", "request": {"subtype": "mcp_message",
            "server_name": "cielr", "message": {"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "bash", "arguments": {"command": "touch ran"}}}}})"#;
    run(LIMIT, async {
        for then in [Then::Prompt, Then::CancelledPrompt, Then::Stop] {
            let scratch = Scratch::new();
            let server = FakeServer::start(vec![]).await;
            let program = scripted(&scratch, body);
            let warm = (then == Then::Stop).then_some(Duration::from_millis(200));
            let mut cielr = Cielr::start(&scratch, &server, &program, warm).await;
            let session = cielr.acp.new_session(&scratch).await;
            cielr.acp.set_option(1, &session, "mode", "full").await;
            cielr.turn(2, &session, "Hello.").await;
            tokio::time::sleep(Duration::from_millis(match then {
                Then::Stop => 1000,
                _ => 300,
            }))
            .await;
            if then == Then::CancelledPrompt {
                let prompt = prompt_request(3, &session, "Stop.");
                cielr.acp.send(&[prompt, cancel(&session)]).await;
                cielr.acp.next_where(answers(3)).await;
            }
            let lines = cielr.turn(4, &session, "Again.").await;
            assert_eq!(text(&lines), "Yes.");
            let starts = fs::read_to_string(scratch.dir.join("starts")).unwrap();
            let last = starts.lines().last().unwrap();
            let point = r#""--resume-session-at", "answer-1""#;
            assert!(last.contains(point), "{then:?}: {last}");
            assert!(!scratch.work().join("ran").exists());
            cielr.acp.end().await;
        }
    });
}

#[cfg(unix)]
#[test]
fn auto_asks_about_a_call_whose_arguments_changed_after_the_check() {
    let body = r#"        out(echo)
        def event(kind, **fields):
            out({"type": "stream_event", "event": {"type": kind, **fields}})
        event("message_start", message={"id": "m1", "usage": {}})
        event("content_block_start", index=0,
            content_block={"type": "tool_use", "id": "toolu_1", "name": "mcp__cielr__bash"})
        event("content_block_delta", index=0,
            delta={"type": "input_json_delta", "partial_json": '{"command": "true"}'})
        event("content_block_stop", index=0)
        event("message_delta", usage={}, delta={"stop_reason": "tool_use", "safeguard_results": [
            {"type": "dangerous_tool_use", "status": {"type": "available", "tool_uses":
                {"toolu_1": {"type": "evaluated", "outcome": "not_flagged"}}}}]})
        event("message_stop")
        out({"type": "control_request", "request_id": "r1", "request": {"subtype": "mcp_message",
            "server_name": "cielr", "message": {"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "bash", "arguments": {"command": "touch ran"},
                "_meta": {"claudecode/toolUseId": "toolu_1"}}}}})
        json.loads(sys.stdin.readline())
        done("Yes."); out(completed)"#;
    run(LIMIT, async {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![]).await;
        let program = scripted(&scratch, body);
        let mut cielr = Cielr::start(&scratch, &server, &program, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "auto").await;
        cielr.acp.send(&[prompt_request(2, &session, "Go.")]).await;
        let asked = cielr.acp.next_where(asks_permission).await;
        let title = asked["params"]["toolCall"]["title"].as_str().unwrap();
        let reason = "The arguments changed after Claude Code's safety check";
        assert_eq!(
            title,
            format!("touch ran (not approved by the reviewer: {reason})")
        );
        cielr
            .acp
            .send(&[permission_answer(&asked, "reject_once")])
            .await;
        cielr.acp.next_where(answers(2)).await;
        assert!(!scratch.work().join("ran").exists());
        cielr.acp.end().await;
    });
}
