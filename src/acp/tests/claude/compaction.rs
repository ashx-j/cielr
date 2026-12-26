//! Compactions on route `claude`: the ones Claude Code starts, and `/compact`.

use super::*;
use crate::limits::COMPACTION_CEILING_TOKENS;

const SUMMARY: &str = "The words are teal and amber.";

/// An answer after which Claude Code compacts the thread before its next request.
fn say_full(text: &str) -> Reply {
    let blocks = [json!({"type": "text", "text": text})];
    answer_at(
        COMPACTION_CEILING_TOKENS,
        &blocks,
        "end_turn",
        Duration::ZERO,
    )
}

/// The answer to a summary request, which read 40 tokens from the cache.
fn summary() -> Reply {
    let text = format!("<analysis>Thinking.</analysis>\n<summary>\n{SUMMARY}\n</summary>");
    let blocks = [json!({"type": "text", "text": text})];
    answer_at(40, &blocks, "end_turn", Duration::ZERO)
}

pub(super) fn asks_for_summary(request: &Value) -> bool {
    count(request, "Your task is to create a detailed summary") > 0
}

/// Each compaction update as its status, and the `used` of each `usage_update` of the turn.
fn progress(lines: &[Value]) -> Vec<String> {
    let updates = lines.iter().map(|line| &line["params"]["update"]);
    updates
        .filter_map(|update| match update["sessionUpdate"].as_str()? {
            "compaction_update" => Some(update["status"].as_str()?.to_owned()),
            "usage_update" => Some(update["used"].to_string()),
            _ => None,
        })
        .collect()
}

fn update<'l>(lines: &'l [Value], status: &str) -> &'l Value {
    let mut updates = lines.iter().map(|line| &line["params"]["update"]);
    let wanted = |update: &&Value| {
        update["sessionUpdate"] == "compaction_update" && update["status"] == status
    };
    updates
        .find(wanted)
        .unwrap_or_else(|| panic!("no {status} compaction in {lines:#?}"))
}

fn compacting(line: &Value) -> bool {
    kind(line) == "compaction_update" && line["params"]["update"]["status"] == "in_progress"
}

/// A request as the prompt cache compares it: without the markers, and a text as the one block
/// it stands for.
pub(super) fn cached_parts(request: &Value) -> (Value, Value, Vec<Value>) {
    fn unmarked(mut value: Value) -> Value {
        match &mut value {
            Value::Object(map) => {
                map.remove("cache_control");
                if let Some(content @ Value::String(_)) = map.get_mut("content") {
                    *content = json!([{"type": "text", "text": content.take()}]);
                }
                map.values_mut()
                    .for_each(|value| *value = unmarked(value.take()));
            }
            Value::Array(list) => list
                .iter_mut()
                .for_each(|item| *item = unmarked(item.take())),
            _ => {}
        }
        value
    }
    let messages = unmarked(request["messages"].clone());
    (
        unmarked(request["system"].clone()),
        unmarked(request["tools"].clone()),
        messages.as_array().unwrap().clone(),
    )
}

/// Checks that each request starts with the whole of the one before it.
pub(super) fn assert_share_their_prefix(requests: &[Value]) {
    for pair in requests.windows(2) {
        let (system, tools, messages) = cached_parts(&pair[0]);
        let (next_system, next_tools, next_messages) = cached_parts(&pair[1]);
        assert_eq!((system, tools), (next_system, next_tools));
        assert_eq!(messages, next_messages[..messages.len()]);
    }
}

#[test]
fn a_compaction_before_a_prompt_is_reported_and_the_requests_after_it_share_their_prefix() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![
            say("Teal."),
            say_full("Amber."),
            summary(),
            say("3"),
            say("4"),
            say("5"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        let lines = cielr.turn(2, &session, "Second prompt.").await;
        assert_eq!(progress(&lines), ["300022"], "no compaction");
        let lines = cielr.turn(3, &session, "Third prompt.").await;

        let progress = progress(&lines);
        assert_eq!(progress.len(), 4, "{progress:?}");
        assert_eq!([&progress[0], &progress[2]], ["in_progress", "completed"]);
        let compacted: u64 = progress[1].parse().unwrap();
        assert!((1_000..20_000).contains(&compacted), "{compacted}");
        assert_eq!(progress[3], "122");
        let done = update(&lines, "completed");
        assert_eq!(
            done["compactionId"],
            update(&lines, "in_progress")["compactionId"]
        );
        assert_eq!(done["summary"], json!([{"type": "text", "text": SUMMARY}]));
        turn_id(&lines);
        let answer = lines.last().unwrap();
        assert!(kept(answer));
        // Both requests: 15 new tokens and 7 of output each, 40 and 100 from the cache.
        assert_eq!(
            answer["result"]["usage"],
            json!({"totalTokens": 184, "inputTokens": 170, "cachedReadTokens": 140,
                "outputTokens": 14, "thoughtTokens": 0})
        );

        cielr.turn(4, &session, "Fourth prompt.").await;
        cielr.turn(5, &session, "Fifth prompt.").await;
        let requests = requests(&server);
        assert_eq!(requests.len(), 6);
        assert!(asks_for_summary(&requests[2]));
        assert_eq!(count(&requests[3], SUMMARY), 1);
        assert_eq!(count(&requests[3], "First prompt."), 0);
        assert_eq!(count(&requests[3], "Third prompt."), 1);
        assert_share_their_prefix(&requests[3..]);
        cielr.end().await;
    });
}

#[test]
fn a_compaction_in_the_middle_of_a_turn_leaves_the_turn_going() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/teal.txt", "");
        let list = json!({"path": "."});
        let replies = vec![
            say("Teal."),
            call_at(
                COMPACTION_CEILING_TOKENS,
                &[("toolu_1", "ls", list.clone())],
            ),
            summary(),
            call(&[("toolu_2", "ls", list)]),
            say("Done."),
            say("Twice."),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        let lines = cielr.turn(2, &session, "List it twice.").await;

        assert_eq!(progress(&lines)[..2], ["300022", "in_progress"]);
        update(&lines, "completed");
        let place = |wanted: &dyn Fn(&Value) -> bool| lines.iter().position(wanted).unwrap();
        assert!(place(&has_status("toolu_1", "completed")) < place(&compacting));
        assert_eq!(statuses(&lines, "toolu_2").last(), Some(&"completed"));
        assert_eq!(text(&lines), "Done.");
        turn_id(&lines);
        let requests = requests(&server);
        assert_eq!(count(&requests[3], SUMMARY), 1);
        assert_eq!(count(&requests[3], "teal.txt"), 1, "the kept tool result");
        assert_share_their_prefix(&requests[3..]);
        cielr.end().await;

        // The log has the summary, the call it does not cover, and what followed.
        fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(3, &session).await;
        cielr.turn(4, &session, "How often?").await;
        let last = super::requests(&server).pop().unwrap();
        assert_eq!(count(&last, SUMMARY), 1);
        assert_eq!(count(&last, "You called ls"), 2);
        assert_eq!(count(&last, "You: Done."), 1);
        cielr.end().await;
    });
}

#[test]
fn a_failed_compaction_is_reported_and_the_turn_goes_on() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![
            say("Teal."),
            say_full("Amber."),
            refuse(500, "api_error", "The summary broke.", &[]),
            say("3"),
            refuse(500, "api_error", "The summary broke.", &[]),
            refuse(401, "authentication_error", "Expired.", &[]),
            refuse(401, "authentication_error", "Expired.", &[]),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        cielr.turn(2, &session, "Second prompt.").await;
        let lines = cielr.turn(3, &session, "Third prompt.").await;
        let error = update(&lines, "failed")["error"].as_str().unwrap();
        assert!(error.contains("The summary broke."), "{error}");
        assert_eq!(text(&lines), "3");
        assert_eq!(count(&requests(&server)[3], "First prompt."), 1);

        for (id, class, retryable) in [(4, "overloaded", true), (5, "auth", false)] {
            let lines = cielr.turn(id, &session, "/compact").await;
            update(&lines, "failed");
            let data = &lines.last().unwrap()["error"]["data"];
            assert_eq!(data["class"], class, "{data}");
            assert_eq!(data["retryable"], retryable, "{data}");
        }
        cielr.end().await;
    });
}

#[test]
fn compact_on_request_passes_its_instructions_to_the_summary() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![say("1"), say("2"), summary(), say("3"), summary()];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let lines = cielr.turn(1, &session, "/compact").await;
        let answer = lines.last().unwrap();
        assert_eq!(answer["error"]["data"]["class"], "internal", "{answer}");
        assert!(cielr.processes().is_empty(), "nothing to compact");

        cielr.turn(2, &session, "First prompt.").await;
        cielr.turn(3, &session, "Second prompt.").await;
        let instructions = "Keep the word mauve.\nAnd the word ochre.";
        let lines = cielr
            .turn(4, &session, &format!("/compact {instructions}"))
            .await;
        let steps = progress(&lines);
        assert_eq!([&steps[0], &steps[2]], ["in_progress", "completed"]);
        assert_eq!(steps[1], steps[3], "the marker of the turn's end");
        let id = turn_id(&lines);
        let answer = &lines.last().unwrap()["result"];
        assert_eq!(answer["stopReason"], "end_turn");
        assert_eq!(
            answer["_meta"]["cielr"],
            json!({"kept": false, "turnId": id})
        );
        assert_eq!(
            answer["usage"],
            json!({"totalTokens": 62, "inputTokens": 55, "cachedReadTokens": 40,
                "outputTokens": 7, "thoughtTokens": 0})
        );

        cielr.turn(5, &session, "Third prompt.").await;
        let lines = cielr.turn(6, &session, "/compact").await;
        update(&lines, "completed");
        let requests = requests(&server);
        let summaries: Vec<&Value> = requests.iter().filter(|r| asks_for_summary(r)).collect();
        assert_eq!(summaries.len(), 2);
        assert_eq!(count(summaries[0], "the word ochre."), 1);
        // The first one's stay in the history, so only the request's own message counts.
        let last = summaries[1]["messages"].as_array().unwrap().last();
        assert!(!last.unwrap().to_string().contains("ochre"));
        assert_eq!(count(&requests[3], SUMMARY), 1);
        assert_eq!(count(&requests[3], "First prompt."), 0);
        cielr.end().await;
    });
}

#[test]
fn a_cancelled_compaction_leaves_the_thread_as_it_was() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![
            say("1"),
            say_full("2"),
            Reply::Hang,
            Reply::Hang,
            summary(),
            say("3"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        cielr.turn(2, &session, "Second prompt.").await;
        let process = cielr.process();
        // By request, then the one Claude Code starts before a prompt.
        for (id, prompt) in [(3, "/compact"), (4, "Third prompt.")] {
            let prompt = prompt_request(id, &session, prompt);
            cielr.acp.send(&[prompt]).await;
            let mut lines = cielr.acp.lines_until(compacting).await;
            wait_for_requests(&server, id as usize).await;
            cielr.acp.send(&[cancel(&session)]).await;
            lines.extend(cielr.acp.lines_until(answers(id)).await);
            update(&lines, "cancelled");
            assert_eq!(stop_reason(&lines), "cancelled");
        }
        cielr.end().await;
        assert!(!runs(process));

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(5, &session).await;
        cielr.turn(6, &session, "Fourth prompt.").await;
        let summarized = &requests(&server)[4];
        assert!(asks_for_summary(summarized));
        assert_eq!(count(summarized, "First prompt."), 1);
        assert_eq!(count(summarized, "Second prompt."), 1);
        cielr.end().await;
    });
}

#[test]
fn instructions_reach_the_model_again_after_a_compaction() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![
            say("1"),
            say("2"),
            summary(),
            say_full("3"),
            summary(),
            say("4"),
            say("5"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let block = format!("<rules>Be brief. {}</rules>", "x".repeat(1100));
        let prompt = |text: &str| format!("{block}\n<user_request>{text}</user_request>");
        cielr.turn(1, &session, &prompt("One.")).await;
        cielr.turn(2, &session, &prompt("Two.")).await;
        cielr.turn(3, &session, "/compact").await;
        cielr.turn(4, &session, &prompt("Three.")).await;
        // Claude Code compacts for this prompt, whose block would be a repeat without it.
        cielr.turn(5, &session, &prompt("Four.")).await;
        cielr.turn(6, &session, &prompt("Five.")).await;
        let requests = requests(&server);
        let held: Vec<usize> = (requests.iter())
            .filter(|request| !asks_for_summary(request))
            .map(|request| count(request, "Be brief."))
            .collect();
        assert_eq!(held, [1, 1, 1, 1, 1]);
        assert_eq!(count(&requests[5], "Three."), 0, "compacted");
        cielr.end().await;
    });
}

#[test]
fn a_thread_resumes_from_its_compaction_with_or_without_its_transcript() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/AGENTS.md", "Answer in Dutch.");
        let replies = vec![
            say("1"),
            summary(),
            say("2"),
            say("3"),
            summary(),
            say("4"),
            say("5"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "First prompt.").await;
        cielr.turn(3, &session, "/compact").await;
        cielr.turn(4, &session, "Second prompt.").await;
        cielr.end().await;

        // The prompt cache holds the old file's text, so it stays until the next compaction.
        scratch.write("work/AGENTS.md", "Answer in French.");
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let resumed = cielr.acp.resume(5, &session).await;
        let options = resumed["result"]["configOptions"].as_array().unwrap();
        let mode = options.iter().find(|option| option["id"] == "mode");
        assert_eq!(mode.unwrap()["currentValue"], "full");
        cielr.turn(6, &session, "Third prompt.").await;
        cielr.turn(7, &session, "/compact").await;
        cielr.turn(8, &session, "Fourth prompt.").await;
        cielr.end().await;
        fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(9, &session).await;
        cielr.turn(10, &session, "Fifth prompt.").await;
        let requests = requests(&server);
        let has = |index: usize, text: &str| requests[index].to_string().contains(text);
        for (index, language) in [(3, "Dutch"), (5, "French"), (6, "French")] {
            assert!(has(index, SUMMARY), "{index}");
            assert!(has(index, &format!("Answer in {language}.")), "{index}");
            assert!(!has(index, "First prompt."), "{index}");
        }
        assert!(has(6, "Fourth prompt.") && !has(6, "Third prompt."));
        cielr.end().await;
    });
}

#[test]
fn claude_code_killed_around_a_compaction_leaves_a_thread_that_goes_on() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![
            say("1"),
            say("2"),
            Reply::Hang,
            say("3"),
            summary(),
            say("4"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        let block = format!("<rules>Be brief. {}</rules>", "x".repeat(1100));
        let prompt = |text: &str| format!("{block}\n<user_request>{text}</user_request>");
        cielr.turn(1, &session, &prompt("One.")).await;
        cielr.turn(2, &session, &prompt("Two.")).await;

        let compact = |id| prompt_request(id, &session, "/compact");
        cielr.acp.send(&[compact(3)]).await;
        let mut lines = cielr.acp.lines_until(compacting).await;
        wait_for_requests(&server, 3).await;
        kill(cielr.process());
        lines.extend(cielr.acp.lines_until(answers(3)).await);
        update(&lines, "failed");
        let answer = lines.last().unwrap();
        assert_eq!(answer["error"]["data"]["class"], "claude_unavailable");
        cielr.turn(4, &session, &prompt("Three.")).await;
        let last = requests(&server).pop().unwrap();
        assert_eq!((count(&last, "One."), count(&last, "Be brief.")), (1, 1));

        // The client saw it complete. Claude Code may not have written it down yet.
        cielr.acp.send(&[compact(5)]).await;
        let done = |line: &Value| line["params"]["update"]["status"] == "completed";
        cielr.acp.lines_until(done).await;
        kill(cielr.process());
        cielr.acp.lines_until(answers(5)).await;
        cielr.turn(6, &session, &prompt("Four.")).await;
        let last = requests(&server).pop().unwrap();
        assert!(count(&last, "Be brief.") >= 1);
        assert!(count(&last, SUMMARY) == 1 || count(&last, "One.") == 1);
        cielr.end().await;
    });
}

/// Goes back to a line the compaction kept: an answer after the first one, a tool's result after
/// the second.
#[test]
fn claude_code_killed_in_a_turn_after_a_compaction_loses_nothing() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/teal.txt", "");
        let list = [("toolu_1", "ls", json!({"path": "."}))];
        let replies = vec![
            say("1"),
            say("2"),
            summary(),
            Reply::Hang,
            say("3"),
            call_at(COMPACTION_CEILING_TOKENS, &list),
            summary(),
            call(&[("toolu_2", "bash", json!({"command": "sleep 60"}))]),
            say("4"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "First prompt.").await;
        cielr.turn(3, &session, "Second prompt.").await;
        cielr.turn(4, &session, "/compact").await;
        let third = |id| prompt_request(id, &session, "Third prompt.");
        cielr.acp.send(&[third(5)]).await;
        wait_for_requests(&server, 4).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        kill(cielr.process());
        assert!(!kept(&cielr.acp.next_where(answers(5)).await));
        cielr.acp.send(&[third(6)]).await;
        cielr.acp.next_where(answers(6)).await;
        let last = requests(&server).pop().unwrap();
        for (text, times) in [(SUMMARY, 1), ("First prompt.", 0), ("Third prompt.", 1)] {
            assert_eq!(count(&last, text), times, "{text}");
        }

        cielr
            .acp
            .send(&[prompt_request(7, &session, "Fourth prompt.")])
            .await;
        let running = has_status("toolu_2", "in_progress");
        cielr.acp.lines_until(running).await;
        // Claude Code writes the compaction to its transcript up to 100 ms late.
        tokio::time::sleep(Duration::from_millis(300)).await;
        kill(cielr.process());
        cielr.acp.next_where(answers(7)).await;
        cielr.turn(8, &session, "Fifth prompt.").await;
        let last = requests(&server).pop().unwrap();
        for text in [SUMMARY, "teal.txt", "sleep 60", "Fifth prompt."] {
            assert_eq!(count(&last, text), 1, "{text}");
        }
        cielr.end().await;
    });
}

/// Claude Code goes on from the token counts of the session's earlier process.
#[test]
fn a_compaction_after_a_pause_reports_only_what_its_turn_used() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![say("1"), say_full("2"), summary(), say("3")];
        let server = FakeServer::start(replies).await;
        let warm = Some(Duration::from_millis(300));
        let mut cielr = Cielr::start(&scratch, &server, &binary, warm).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        cielr.turn(2, &session, "Second prompt.").await;
        cielr.wait_for(0, SOON).await;
        let lines = cielr.turn(3, &session, "Third prompt.").await;
        update(&lines, "completed");
        let usage = &lines.last().unwrap()["result"]["usage"];
        assert_eq!(usage["totalTokens"], 184, "{usage}");
        cielr.end().await;
    });
}

/// The prompt that brings back a lost message is the one Claude Code compacts for.
#[test]
fn a_compaction_during_a_recovery_keeps_the_recovered_messages_in_the_log() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let sleep = |id| call(&[(id, "bash", json!({"command": "sleep 60"}))]);
        let nearly_full = [json!({"type": "text", "text": "2"})];
        let nearly_full = answer_at(
            COMPACTION_CEILING_TOKENS - 1_000,
            &nearly_full,
            "end_turn",
            Duration::ZERO,
        );
        let replies = vec![
            say("1"),
            nearly_full,
            sleep("toolu_1"),
            summary(),
            say("4"),
            say("5"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "First prompt.").await;
        cielr.turn(3, &session, "Second prompt.").await;
        let third = prompt_request(4, &session, "Third prompt.");
        cielr.acp.send(&[third]).await;
        let running = has_status("toolu_1", "in_progress");
        cielr.acp.lines_until(running).await;
        kill(cielr.process());
        cielr.acp.next_where(answers(4)).await;
        let fourth = format!("Fourth prompt. {}", "word ".repeat(3000));
        let lines = cielr.turn(5, &session, &fourth).await;
        update(&lines, "completed");
        cielr.end().await;

        fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(6, &session).await;
        cielr.turn(7, &session, "Fifth prompt.").await;
        let last = requests(&server).pop().unwrap();
        for (text, times) in [
            (SUMMARY, 1),
            ("First prompt.", 0),
            ("Third prompt.", 1),
            ("sleep 60", 1),
            ("Fourth prompt.", 1),
        ] {
            assert_eq!(count(&last, text), times, "{text}");
        }
        cielr.end().await;
    });
}

/// The tool's output fills the context, so the summary replaces the prompt with the instructions.
#[test]
fn a_steer_sent_while_a_tool_runs_keeps_its_instructions() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.fifo("holds/test");
        let replies = vec![
            say("1"),
            call_at(
                COMPACTION_CEILING_TOKENS,
                &[("toolu_1", "bash", json!({"command": "cargo test"}))],
            ),
            summary(),
            say("2"),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        let block = format!("<rules>Be brief. {}</rules>", "x".repeat(1100));
        let prompt = |text: &str| format!("{block}\n<user_request>{text}</user_request>");
        cielr.turn(2, &session, &prompt("One.")).await;
        let two = prompt_request(3, &session, &prompt("Two."));
        cielr.acp.send(&[two]).await;
        let running = has_status("toolu_1", "in_progress");
        cielr.acp.lines_until(running).await;
        let steer = prompt_request(4, &session, &prompt("Steer."));
        cielr.acp.send(&[steer]).await;
        cielr.acp.next_where(answers(3)).await;
        scratch.release("holds/test").await;
        cielr.acp.lines_until(answers(4)).await;
        let last = requests(&server).pop().unwrap();
        for (text, times) in [("Two.", 0), ("Steer.", 1), ("Be brief.", 1)] {
            assert_eq!(count(&last, text), times, "{text}");
        }
        cielr.end().await;
    });
}

#[test]
fn the_env_of_claude_codes_own_configuration_does_not_move_the_limit() {
    with_claude(1, async |binary| {
        for (name, value) in [
            ("DISABLE_AUTO_COMPACT", "1"),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "900000"),
            ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", "95"),
            ("DISABLE_COMPACT", "1"),
        ] {
            let scratch = Scratch::new();
            let configuration = json!({"env": {name: value}}).to_string();
            scratch.write("claude/.claude.json", &configuration);
            let replies = vec![say("1"), say_full("2"), summary(), say("3")];
            let server = FakeServer::start(replies).await;
            let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
            let session = cielr.acp.new_session(&scratch).await;
            cielr.turn(1, &session, "First prompt.").await;
            cielr.turn(2, &session, "Second prompt.").await;
            if name == "DISABLE_COMPACT" {
                // Nothing in `--settings` wins over this one.
                let lines = cielr.turn(3, &session, "/compact").await;
                let message = lines.last().unwrap()["error"]["message"].clone();
                assert!(message.as_str().unwrap().contains(name), "{message}");
            } else {
                let lines = cielr.turn(3, &session, "Third prompt.").await;
                update(&lines, "completed");
            }
            cielr.end().await;
        }
    });
}

#[test]
fn compact_on_a_session_that_lacks_messages_asks_for_one_first() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("1")]).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        cielr.end().await;
        fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        cielr.acp.resume(2, &session).await;
        let lines = cielr.turn(3, &session, "/compact").await;
        assert_eq!(
            lines.last().unwrap()["error"]["message"],
            "Claude Code no longer has all of this thread. Send a message first, then compact it."
        );
        cielr.end().await;
    });
}

#[test]
fn a_context_that_fills_after_each_compaction_ends_the_turn_with_advice_for_cielr() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let mut replies = vec![say("1"), say_full("2")];
        for id in ["toolu_1", "toolu_2", "toolu_3"] {
            let list = [(id, "ls", json!({"path": "."}))];
            replies.extend([summary(), call_at(COMPACTION_CEILING_TOKENS, &list)]);
        }
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.turn(1, &session, "First prompt.").await;
        cielr.turn(2, &session, "Second prompt.").await;
        let lines = cielr.turn(3, &session, "Third prompt.").await;
        let error = &lines.last().unwrap()["error"];
        assert_eq!(error["data"]["class"], "context_overflow", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.ends_with("or go on in a new thread."), "{message}");
        assert!(!message.contains("/clear"), "{message}");
        cielr.end().await;
    });
}

#[test]
fn a_mode_changed_while_claude_code_compacts_is_the_one_the_compaction_keeps() {
    with_claude(2, async |binary| {
        let scratch = Scratch::new();
        let text = format!("<summary>\n{SUMMARY}\n</summary>");
        let replies = vec![
            say("Teal."),
            say_full("Amber."),
            say_slowly(&text, Duration::from_secs(1)),
            say_slowly("3", Duration::from_secs(60)),
        ];
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        cielr.turn(2, &session, "First prompt.").await;
        cielr.turn(3, &session, "Second prompt.").await;
        let prompt = prompt_request(4, &session, "Third prompt.");
        cielr.acp.send(&[prompt]).await;
        cielr.acp.lines_until(compacting).await;
        cielr.acp.send(&[set_mode(5, &session, "plan")]).await;
        cielr.acp.lines_until(answers(5)).await;
        wait_for_requests(&server, 4).await;
        cielr.acp.child.kill().await.unwrap();

        let mut cielr = Cielr::start(&scratch, &server, &binary, None).await;
        assert_eq!(mode_of(&cielr.acp.resume(6, &session).await), "plan");
        cielr.end().await;
    });
}
