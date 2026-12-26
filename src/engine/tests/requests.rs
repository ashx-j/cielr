//! The exact requests of the native routes, against the fake model server.

use std::cell::RefCell;
use std::fs;
use std::mem;
use std::net::TcpListener;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::compaction::{image_prompt, log_path};
use super::mcp::{ciel, connect};
use super::{
    Accounts, DUE_SIGN_IN, LIMIT, SLOW_SIGN_IN, Scratch, answer, body, broken_answer, call_in,
    engine, engine_on, engine_with, hold_files, kinds, message, new_thread, new_thread_with,
    prompt, run_on_one_blocking_thread, settings, text_answer, turn,
};
use crate::acp::ErrorClass;
use crate::approvals::Mode;
use crate::engine::native::History;
use crate::engine::{Engine, Event, Listen, Prompt, Settings, Stop, Thread, ToolSet};
use crate::limits::ANTHROPIC_PAUSES_MAX;
use crate::mcp::testkit::{FakeMcp, standard};
use crate::model::Api;
use crate::model::testkit::{FakeServer, Reply, join2, run};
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

#[test]
fn a_log_cut_short_or_changed_fails_the_turn_and_sends_no_whole_request() {
    fn cut(bytes: &[u8]) -> Vec<u8> {
        bytes[..bytes.len() / 2].to_vec()
    }
    fn moved(bytes: &[u8]) -> Vec<u8> {
        [b"    ", bytes].concat()
    }
    // In the middle of an item, of the same length, and no UTF-8.
    fn overwritten(bytes: &[u8]) -> Vec<u8> {
        let at = bytes.windows(3).position(|text| text == b"Hi.").unwrap();
        [&bytes[..at], b"ab\xff", &bytes[at + 3..]].concat()
    }
    const PATH: &str = "cannot read the session log: ";
    const REQUEST: &str = "Could not read ";
    // The first message is most of the log, so the request breaks off in the middle of it.
    let damages = [
        (cut as fn(&[u8]) -> Vec<u8>, REQUEST),
        (moved, PATH),
        (overwritten, REQUEST),
    ];
    let cases = [Api::ChatGpt, Api::Anthropic].map(|api| damages.map(|damage| (api, damage)));
    for (api, (damage, lead)) in cases.into_iter().flatten() {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let (first, settings) = match api {
                Api::Anthropic => (Reply::blocks(&[text("Hi.")], "end_turn"), claude("medium")),
                _ => (answer(&[message("Hi.")]), settings(None)),
            };
            let server = FakeServer::start(vec![first]).await;
            let engine = engine_on(&scratch, server.url(), api);
            let thread = new_thread_with(&engine, &scratch, None, settings).await;
            let long = "hello ".repeat(50_000);
            assert_eq!(turn(&thread, &long).await.0, Ok(Stop::EndTurn));
            let log = log_path(&scratch, thread.id());
            let bytes = std::fs::read(&log).unwrap();
            std::fs::write(&log, damage(&bytes)).unwrap();

            let failure = turn(&thread, "go on").await.0.unwrap_err();
            assert_eq!(failure.class, ErrorClass::Internal);
            assert!(!failure.retryable);
            let named = format!("{lead}{}", log.display());
            assert!(failure.message.starts_with(&named), "{failure:?}");
            let why = "something else changed it, resume the thread to read it again";
            assert!(failure.message.contains(why), "{failure:?}");
            assert_eq!(server.seen().len(), 1);
        });
    }
}

#[test]
fn a_prompt_changed_in_the_log_fails_the_turn_and_a_resume_reads_it_again() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(["Hi.", "Yes."].map(|text| text_answer(text, "")).into());
        let server = server.await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
        let log = log_path(&scratch, thread.id());
        let before = std::fs::read_to_string(&log).unwrap();
        let after = before.replacen("cielR's own tools.", "cielR's own Tools.", 1);
        assert_ne!(before, after);
        std::fs::write(&log, &after).unwrap();

        let failure = turn(&thread, "go on").await.0.unwrap_err();
        assert_eq!(
            failure.message,
            format!(
                "cannot read the session log: {}: something else changed it, resume the thread to \
                 read it again",
                log.display()
            )
        );
        assert_eq!(server.seen().len(), 1);

        thread.resumed();
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let sent = String::from_utf8(body(&server, 1)).unwrap();
        assert!(sent.contains("cielR's own Tools."), "{sent}");
    });
}

#[test]
fn settings_the_log_did_not_take_are_logged_by_the_next_try() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
        let log = log_path(&scratch, thread.id());
        let bytes = std::fs::read(&log).unwrap();
        // cielR adds nothing to a log that something else cut.
        std::fs::write(&log, &bytes[..bytes.len() - 1]).unwrap();
        thread.set_mode(Mode::Plan);
        assert!(thread.log_settings().await.is_err());
        std::fs::write(&log, &bytes).unwrap();
        assert_eq!(thread.log_settings().await, Ok(()));
        let resumed = engine.resume(thread.id(), settings(None)).await.unwrap();
        assert_eq!(resumed.settings().mode, Mode::Plan);
    });
}

#[test]
fn settings_the_log_has_are_not_looked_up_in_it() {
    let scratch = Scratch::new();
    run_on_one_blocking_thread(async {
        let server = FakeServer::start(vec![text_answer("o", "k")]).await;
        let engine = engine(&scratch, &server);
        let thread = new_thread(&engine, &scratch, None).await;
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
        thread.set_effort(Some("low"));
        assert_eq!(thread.log_settings().await, Ok(()));
        let _held = hold_files(LIMIT);
        assert_eq!(thread.log_settings().await, Ok(()));
    });
}

#[test]
fn a_log_that_something_else_changed_is_read_again_at_a_resume_or_the_first_turn() {
    let edited = |log: String| log.replace("Hi.", "Ho.");
    let appended = |log: String| {
        let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        let line = json!({"seq": last["seq"].as_u64().unwrap() + 1, "user": message("Ho.")});
        format!("{log}{line}\n")
    };
    // The turns that fail before the resume, or `None` for a thread that is not open.
    for (change, failing) in [
        (&edited as &dyn Fn(String) -> String, Some(2)),
        (&edited, Some(0)),
        (&edited, None),
        (&appended, Some(0)),
        (&appended, None),
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let replies = ["Hi.", "Yes."].map(|text| answer(&[message(text)]));
            let server = FakeServer::start(replies.into()).await;
            let engine = engine_on(&scratch, server.url(), Api::ChatGpt);
            let made = new_thread_with(&engine, &scratch, None, settings(None)).await;
            assert_eq!(turn(&made, "hello").await.0, Ok(Stop::EndTurn));
            let log = log_path(&scratch, made.id());
            let thread = match failing {
                Some(_) => made,
                None => {
                    made.close().await.unwrap();
                    engine.resume(made.id(), settings(None)).await.unwrap()
                }
            };
            let changed = change(std::fs::read_to_string(&log).unwrap());
            std::fs::write(&log, &changed).unwrap();

            if let Some(turns) = failing {
                for _ in 0..turns {
                    assert!(turn(&thread, "go on").await.0.is_err());
                }
                thread.resumed();
            }
            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            let sent = String::from_utf8(body(&server, 1)).unwrap();
            assert!(sent.contains("Ho."), "{sent}");
            assert_eq!(sent.contains("Hi."), changed.contains("Hi."), "{sent}");
            assert!(std::fs::read_to_string(&log).unwrap().starts_with(&changed));
        });
    }
}

/// An editor saves a file by replacing it. The turns after that are only in the old file, which the
/// thread still has open.
#[cfg(unix)]
#[test]
fn a_resume_keeps_the_turns_that_a_replaced_log_lacks() {
    let edit = |log: &str| log.replace("Hi.", "Ho.");
    for (replaced, turns) in [
        (str::to_owned as fn(&str) -> String, 1),
        (edit, 1),
        (edit, 0),
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let replies = ["Hi.", "Yes.", "Bye."].map(|text| answer(&[message(text)]));
            let server = FakeServer::start(replies.into()).await;
            let engine = engine_on(&scratch, server.url(), Api::ChatGpt);
            let thread = new_thread_with(&engine, &scratch, None, settings(None)).await;
            assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
            let log = log_path(&scratch, thread.id());
            let copy = log.with_extension("copy");
            std::fs::write(&copy, replaced(&std::fs::read_to_string(&log).unwrap())).unwrap();
            std::fs::rename(&copy, &log).unwrap();
            for _ in 0..turns {
                assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            }

            thread.resumed();
            assert_eq!(turn(&thread, "and on").await.0, Ok(Stop::EndTurn));
            let sent = String::from_utf8(body(&server, 1 + turns)).unwrap();
            let has = ["Hi.", "Ho.", "go on", "Yes."].map(|text| sent.contains(text));
            assert_eq!(
                has,
                [turns == 1, turns == 0, turns == 1, turns == 1],
                "{sent}"
            );
        });
    }
}

#[cfg(unix)]
#[test]
fn a_turn_says_once_that_something_else_took_the_place_of_the_log() {
    for deleted in [false, true] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let replies = ["Hi.", "Yes.", "Bye."].map(|text| answer(&[message(text)]));
            let server = FakeServer::start(replies.into()).await;
            let engine = engine_on(&scratch, server.url(), Api::ChatGpt);
            let thread = new_thread_with(&engine, &scratch, None, settings(None)).await;
            let notices = std::cell::RefCell::new(Vec::new());
            let sink = Listen::new(|event| {
                if let Event::Notice { description, .. } = event {
                    notices.borrow_mut().push(description.to_owned());
                }
            });
            let say = async |text| thread.turn(prompt(1, text), &sink).await.result;
            assert_eq!(say("one").await, Ok(Stop::EndTurn));
            assert!(notices.borrow().is_empty());
            let log = log_path(&scratch, thread.id());
            if deleted {
                std::fs::remove_file(&log).unwrap();
            } else {
                let copy = log.with_extension("copy");
                std::fs::write(&copy, std::fs::read(&log).unwrap()).unwrap();
                std::fs::rename(&copy, &log).unwrap();
            }
            for text in ["two", "three"] {
                assert_eq!(say(text).await, Ok(Stop::EndTurn));
            }
            let notices = notices.borrow();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(notices[0].contains(&*log.to_string_lossy()), "{notices:?}");
        });
    }
}

/// As in the release, which never read the log of an open thread again.
#[test]
fn an_open_thread_goes_on_after_a_resume_when_something_added_a_broken_line_to_its_log() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let replies = ["Hi.", "Yes."].map(|text| answer(&[message(text)]));
        let server = FakeServer::start(replies.into()).await;
        let engine = engine_on(&scratch, server.url(), Api::ChatGpt);
        let thread = new_thread_with(&engine, &scratch, None, settings(None)).await;
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
        let log = log_path(&scratch, thread.id());
        let whole = std::fs::read_to_string(&log).unwrap();
        std::fs::write(&log, format!("{whole}no record\n")).unwrap();

        thread.resumed();
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let sent = String::from_utf8(body(&server, 1)).unwrap();
        assert!(sent.contains("Hi."), "{sent}");
        let after = std::fs::read_to_string(&log).unwrap();
        assert!(after.starts_with(&whole) && !after.contains("no record"));
    });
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
        let own = &tools[..deferred - 1];
        assert!(own.iter().all(|tool| tool["strict"] == true), "{own:?}");
        assert!(
            tools[deferred..]
                .iter()
                .all(|tool| tool["strict"].is_null())
        );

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
fn an_anthropic_thread_sees_a_users_tools_without_the_apis_own_search() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let web = FakeMcp::start(|seen| {
            standard(
                seen,
                "s1",
                r#"[{"name":"echo","inputSchema":{"type":"object"}}]"#,
            )
        })
        .await;
        // The API's name for a tool of the 2nd would lead back to a server `my`.
        let servers = json!({"web": {"url": web.url()}, "my__web": {"url": web.url()}});
        std::fs::create_dir_all(scratch.home()).unwrap();
        let file = scratch.home().join("mcp.json");
        std::fs::write(file, json!({"mcpServers": servers}).to_string()).unwrap();
        let find = json!({"type": "tool_use", "id": "toolu_1", "name": "mcp__mcp__find_tools",
            "input": {"query": "echo"}});
        let server = FakeServer::start(vec![
            Reply::blocks(&[find], "tool_use"),
            Reply::blocks(&[text("Found.")], "end_turn"),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        connect(&thread, &ciel().await);
        assert_eq!(turn(&thread, "echo").await.0, Ok(Stop::EndTurn));

        let front: Value = serde_json::from_slice(&body(&server, 1)).unwrap();
        let deferred = |name: &str| {
            let mut tools = front["tools"].as_array().unwrap().iter();
            tools.find(|tool| tool["name"] == name).unwrap()["defer_loading"] == true
        };
        assert!(deferred("mcp__ciel__tool_search"));
        assert!(!deferred("mcp__mcp__find_tools"));
        let sent = messages(&server, 1);
        let added = sent.last().unwrap()["content"].as_array().unwrap();
        assert_eq!(added.len(), 1, "{added:?}");
        let tool = &added[0]["tool"]["definition"];
        assert_eq!(tool["name"], "mcp__web__echo");
        assert!(tool["defer_loading"].is_null());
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

/// Anthropic refuses every later request that still holds the refused turn.
#[test]
fn a_refused_prompt_and_its_partial_answer_leave_the_thread() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let part = json!({"type": "text", "text": "Half an ans"});
        let cut = json!({"type": "tool_use", "id": "toolu_9", "name": "read", "input": {}});
        let server = FakeServer::start(vec![
            Reply::blocks(&[text("Hi.")], "end_turn"),
            Reply::blocks(&[part, cut], "refusal"),
            Reply::blocks(&[text("Sure.")], "end_turn"),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
        let (result, seen) = turn(&thread, "a forbidden thing").await;
        assert_eq!(result, Ok(Stop::Refusal));
        let kept = seen
            .iter()
            .any(|event| matches!(event, super::Seen::Kept(_)));
        assert!(!kept, "{seen:?}");
        assert_eq!(turn(&thread, "something else").await.0, Ok(Stop::EndTurn));
        let sent = json!(messages(&server, 2)).to_string();
        assert!(!sent.contains("forbidden"), "{sent}");
        assert!(!sent.contains("Half an ans"), "{sent}");
        assert!(sent.contains("something else"), "{sent}");
    });
}

#[test]
fn a_steer_the_model_never_got_after_a_broken_answer_leaves_the_thread() {
    for (api, in_wait, stopped) in [
        (Api::ChatGpt, false, false),
        (Api::ChatGpt, true, false),
        (Api::ChatGpt, true, true),
        (Api::Anthropic, false, false),
        (Api::Anthropic, true, false),
        (Api::Anthropic, true, true),
    ] {
        let scratch = Scratch::new();
        run(LIMIT, async {
            let (end, settings) = match api {
                Api::Anthropic => (Reply::blocks(&[text("Hi.")], "end_turn"), claude("medium")),
                _ => (text_answer("Hi", "."), settings(None)),
            };
            let next = match stopped {
                true => Reply::Hang,
                false => Reply::status(400, &[], "{}"),
            };
            let server = FakeServer::start(vec![broken_answer(api), next, end]).await;
            let engine = engine_on(&scratch, server.url(), api);
            let thread = new_thread_with(&engine, &scratch, None, settings).await;
            let kept = RefCell::new(Vec::new());
            let steer = || {
                let steer = image_prompt("in French");
                assert!(thread.steer(Prompt { id: 2, ..steer }).is_ok());
            };
            let sink = Listen::new(|event| match event {
                Event::Text(_) if !in_wait => steer(),
                Event::AnswerLost { .. } if in_wait => steer(),
                Event::Kept { prompt } => kept.borrow_mut().push(prompt),
                _ => {}
            });
            let stop = async {
                while stopped && server.seen().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if stopped {
                    thread.interrupt();
                }
            };
            let (ended, ()) = join2(thread.turn(prompt(1, "greet me"), &sink), stop).await;
            assert_eq!(ended.result.ok(), stopped.then_some(Stop::Cancelled));
            assert_eq!(server.seen().len(), 2);
            assert_eq!(*kept.borrow(), [1], "{api:?}, {in_wait}, {stopped}");
            let blobs = log_path(&scratch, thread.id()).with_extension("blobs");
            assert_eq!(fs::read_dir(blobs).unwrap().count(), 0);

            assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
            let sent = String::from_utf8(body(&server, 2)).unwrap();
            assert!(sent.contains("greet me"), "{sent}");
            assert!(!sent.contains("in French"), "{sent}");
        });
    }
}

#[test]
fn a_refusal_after_a_broken_answer_leaves_no_folder_item_alone_in_the_log() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            broken_answer(Api::Anthropic),
            Reply::blocks(&[text("Half.")], "refusal"),
            Reply::status(400, &[], "{}"),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        let mut steered = false;
        let sink = Listen::new(|event| {
            let is_second = matches!(event, Event::Text(_)) && server.seen().len() == 2;
            if is_second && !mem::replace(&mut steered, true) {
                assert!(thread.steer(prompt(2, "something else")).is_ok());
            }
        });
        let ended = thread.turn(prompt(1, "a forbidden thing"), &sink).await;
        assert!(ended.result.is_err());
        assert_eq!(server.seen().len(), 3);
        assert_eq!(kinds(&scratch, thread.id()), ["prefix", "turn_end"]);
    });
}

#[test]
fn a_steering_prompt_after_a_refused_first_one_goes_out_with_the_folder() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![
            Reply::blocks(&[text("Half.")], "refusal"),
            Reply::blocks(&[text("Sure.")], "end_turn"),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        let mut steered = false;
        let sink = Listen::new(|event| {
            if matches!(event, Event::Text(_)) && !mem::replace(&mut steered, true) {
                assert!(thread.steer(prompt(2, "something else")).is_ok());
            }
        });
        let ended = thread.turn(prompt(1, "a forbidden thing"), &sink).await;
        assert_eq!(ended.result, Ok(Stop::EndTurn));
        let sent = json!(messages(&server, 1)).to_string();
        assert!(!sent.contains("forbidden"), "{sent}");
        assert!(sent.contains("something else"), "{sent}");
        assert_eq!(sent.matches("<environment>").count(), 1, "{sent}");
    });
}

#[test]
fn a_prompt_fails_while_the_folder_of_the_thread_is_gone() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[message("Hi.")])]).await;
        let engine = engine_on(&scratch, server.url(), Api::ChatGpt);
        let thread = new_thread_with(&engine, &scratch, None, settings(None)).await;
        std::fs::remove_dir_all(scratch.cwd()).unwrap();
        let failure = turn(&thread, "hello").await.0.unwrap_err();
        let missing = format!(
            "The thread's folder {} is missing.",
            scratch.cwd().display()
        );
        assert_eq!(failure.message, missing);
        assert!(server.seen().is_empty() && !scratch.cwd().exists());

        std::fs::create_dir(scratch.cwd()).unwrap();
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
    });
}

/// A search next to a call of cielR's is answered at the start of the next answer, where a
/// compaction may cut.
#[test]
fn a_compaction_between_a_search_and_its_answer_leaves_the_answer_out() {
    let scratch = Scratch::new();
    std::fs::write(scratch.file("a.txt"), "one").unwrap();
    run(LIMIT, async {
        let search = json!({"type": "server_tool_use", "id": "srvtoolu_1",
            "name": "tool_search_tool_bm25", "input": {"query": "pr"}});
        let found = json!({"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_1",
            "content": {"type": "tool_search_tool_search_result", "tool_references": []}});
        let read = json!({"type": "tool_use", "id": "toolu_1", "name": "read",
            "input": {"path": "a.txt"}});
        let server = FakeServer::start(vec![
            Reply::blocks(&[read, search], "tool_use"),
            Reply::blocks(&[found, text("Nothing found.")], "end_turn"),
            Reply::blocks(&[text("A summary.")], "end_turn"),
            Reply::blocks(&[text("Sure.")], "end_turn"),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        assert_eq!(turn(&thread, "look").await.0, Ok(Stop::EndTurn));
        let compacted = thread.compact(None, &Listen::new(|_| {})).await;
        assert_eq!(compacted.result, Ok(Stop::EndTurn));
        assert_eq!(turn(&thread, "go on").await.0, Ok(Stop::EndTurn));
        let sent = json!(messages(&server, 3)).to_string();
        assert!(sent.contains("Nothing found."), "{sent}");
        assert!(!sent.contains("srvtoolu_1"), "{sent}");
    });
}

/// Each request after a pause is paid.
#[test]
fn an_answer_that_only_pauses_fails_the_turn() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let paused = || Reply::blocks(&[text("Still at it.")], "pause_turn");
        let replies = (0..=ANTHROPIC_PAUSES_MAX).map(|_| paused());
        let server = FakeServer::start(replies.collect()).await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        let failure = turn(&thread, "write").await.0.unwrap_err();
        assert!(failure.message.contains("paused"), "{failure:?}");
        assert_eq!(server.seen().len(), ANTHROPIC_PAUSES_MAX as usize + 1);
    });
}

/// The calls that fit can still be in such an answer, but none may run.
#[test]
fn an_answer_that_does_not_fit_a_strict_tool_is_asked_for_once_more() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let write = [json!({"type": "tool_use", "id": "toolu_1", "name": "write",
            "input": {"path": "a.txt", "content": "x"}})];
        let failed = || Reply::blocks(&write, "schema_enforcement_failed");
        let server = FakeServer::start(vec![
            failed(),
            Reply::blocks(&[text("Done.")], "end_turn"),
            failed(),
            failed(),
        ])
        .await;
        let engine = engine_on(&scratch, server.url(), Api::Anthropic);
        let thread = new_thread_with(&engine, &scratch, None, claude("medium")).await;
        assert_eq!(turn(&thread, "write").await.0, Ok(Stop::EndTurn));
        assert_eq!(body(&server, 0), body(&server, 1));
        let failure = turn(&thread, "again").await.0.unwrap_err();
        assert!(failure.message.contains("does not fit"), "{failure:?}");
        assert_eq!(server.seen().len(), 4);
        assert!(!scratch.file("a.txt").exists());
    });
}

/// The connection of a first request opens while the turn still prepares it.
#[test]
fn a_turn_connects_only_with_its_log_locked_and_a_usable_sign_in() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        provider.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", provider.local_addr().unwrap());
        let accounts = Accounts::default();
        let engine = engine_with(&scratch, url, Rc::clone(&accounts));
        let failure = async |thread| turn(thread, "hi").await.0.unwrap_err();

        let thread = new_thread(&engine, &scratch, Some("1")).await;
        let signed_out = failure(&thread).await;
        assert_eq!(signed_out.class, ErrorClass::Auth);
        let message = "1 is signed out. Run cielr login chatgpt.";
        assert_eq!(signed_out.message, message);
        assert!(provider.accept().is_err(), "connected without a sign-in");

        accounts.borrow_mut().insert("1".into(), "token".into());
        let thread = new_thread(&engine, &scratch, Some("1")).await;
        let other = History::load(&scratch.home(), thread.id(), |_| unreachable!());
        let lock = other.unwrap().lock().unwrap();
        let busy = failure(&thread).await;
        assert_eq!(busy.class, ErrorClass::SessionBusy);
        assert_eq!(busy.message, "another cielr process holds the session");
        assert!(provider.accept().is_err(), "connected without the lock");

        drop(lock);
        // It goes on without the user's MCP servers when it cannot read their files.
        std::fs::write(scratch.home().join("mcp.json"), "{").unwrap();
        std::fs::create_dir_all(scratch.file(".cielr")).unwrap();
        std::fs::write(scratch.file(".cielr/mcp.json"), "{").unwrap();
        let connected = async {
            while provider.accept().is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            ended = turn(&thread, "hi") => panic!("the turn ended: {ended:?}"),
            () = connected => {}
        }
    });
}

#[test]
fn a_turn_does_not_wait_for_a_look_at_the_sign_in_that_hangs() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[message("Hi.")])]).await;
        let accounts = Accounts::default();
        (accounts.borrow_mut()).insert(SLOW_SIGN_IN.into(), "token".into());
        let engine = engine_with(&scratch, server.url(), accounts);
        let thread = new_thread(&engine, &scratch, Some(SLOW_SIGN_IN)).await;
        assert_eq!(turn(&thread, "hello").await.0, Ok(Stop::EndTurn));
    });
}

#[test]
fn a_turn_connects_while_its_sign_in_is_refreshed() {
    let scratch = Scratch::new();
    run(LIMIT, async {
        let server = FakeServer::start(vec![answer(&[message("Hi.")])]).await;
        let accounts = Accounts::default();
        let engine = engine_with(&scratch, server.url(), accounts.clone());
        let thread = new_thread(&engine, &scratch, Some(DUE_SIGN_IN)).await;
        let refresh = async {
            while server.connections() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            (accounts.borrow_mut()).insert(DUE_SIGN_IN.into(), "token".into());
        };
        let ((stop, ..), ()) = tokio::join!(turn(&thread, "hello"), refresh);
        assert_eq!(stop, Ok(Stop::EndTurn));
        assert_eq!(server.connections(), 1);
    });
}
