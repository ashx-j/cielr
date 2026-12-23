//! Background commands on route `claude`: the cases of `acp::tests::background` that the engine
//! decides, against the real Claude Code. A command here waits on a FIFO in `holds/` until the
//! test releases it.

use super::super::background::{
    exited, next_task, stays_quiet, stop_request, turn_end, wait_for, wait_for_exits,
};
use super::compaction::{asks_for_summary, assert_share_their_prefix};
use super::*;
use crate::limits::COMPACTION_CEILING_TOKENS;
use crate::tools::test_support::dead;

/// What Claude Code puts in front of a notice.
const NOT_THE_USER: &str = "NOT USER INPUT]\\n<background_commands>";

/// A call `id` that starts `command` in the background.
fn start<'c>(id: &'c str, command: &str) -> (&'c str, &'c str, Value) {
    (id, "bash", json!({"command": command, "background": true}))
}

/// `start` of a command that waits for `holds/<name>`, then prints `<name>`.
fn held<'c>(id: &'c str, name: &str) -> (&'c str, &'c str, Value) {
    start(id, &format!("{}; echo {name}", wait_for(name)))
}

fn now<'c>(id: &'c str, command: &str) -> (&'c str, &'c str, Value) {
    (id, "bash", json!({"command": command}))
}

struct Case {
    scratch: Scratch,
    server: FakeServer,
    cielr: Cielr,
    session: String,
}

impl Case {
    /// A session in mode `full`, with a FIFO for each of `holds`.
    async fn new(
        binary: &Path,
        holds: &[&str],
        warm: Option<Duration>,
        replies: Vec<Reply>,
    ) -> Case {
        let scratch = Scratch::new();
        for hold in holds {
            scratch.fifo(&format!("holds/{hold}"));
        }
        let server = FakeServer::start(replies).await;
        let mut cielr = Cielr::start(&scratch, &server, binary, warm).await;
        let session = cielr.acp.new_session(&scratch).await;
        cielr.acp.set_option(1, &session, "mode", "full").await;
        Case {
            scratch,
            server,
            cielr,
            session,
        }
    }

    async fn turn(&mut self, id: u64, text: &str) -> Vec<Value> {
        self.cielr.turn(id, &self.session, text).await
    }

    async fn send(&mut self, id: u64, text: &str) {
        let prompt = prompt_request(id, &self.session, text);
        self.cielr.acp.send(&[prompt]).await;
    }

    async fn release(&self, name: &str) {
        self.scratch.release(&format!("holds/{name}")).await;
    }

    /// The lines of the turn cielR starts next.
    async fn wake(&mut self) -> Vec<Value> {
        self.cielr.acp.lines_until(turn_end).await
    }

    /// Goes on with the thread in a new cielR.
    async fn resume(&mut self, id: u64) {
        let binary = self.cielr.binary.clone();
        self.cielr = Cielr::start(&self.scratch, &self.server, &binary, None).await;
        self.cielr.acp.resume(id, &self.session).await;
    }

    /// The last request, after a check that each one starts with the whole of the one before it.
    fn last(&self) -> Value {
        let mut requests = requests(&self.server);
        assert_share_their_prefix(&requests);
        requests.pop().unwrap()
    }
}

/// How many exits the messages of a request tell of.
fn notices(request: &Value) -> usize {
    count(request, "Background command ")
}

#[test]
fn a_wake_starts_the_stopped_claude_code_again_and_reads_the_prompt_cache() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one"), held("toolu_2", "two")]),
            say("Both run."),
            say("Both ended."),
            say("Yes."),
        ];
        let warm = Some(Duration::from_millis(200));
        let mut case = Case::new(&binary, &["one", "two"], warm, replies).await;
        let lines = case.turn(2, "Start both.").await;
        assert_eq!(statuses(&lines, "toolu_1"), ["pending", "in_progress"]);
        turn_id(&lines);
        case.cielr.wait_for(0, SOON).await;
        stays_quiet(&mut case.cielr.acp).await;

        case.release("one").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        case.release("two").await;
        let lines = case.wake().await;
        assert!(exited(&lines[0]) && exited(&lines[1]), "{lines:#?}");
        assert_eq!(statuses(&lines, "toolu_1"), ["completed"]);
        assert_eq!(text(&lines), "Both ended.");
        turn_id(&lines);
        let request = case.last();
        assert_eq!((notices(&request), count(&request, NOT_THE_USER)), (2, 1));

        case.cielr.wait_for(0, SOON).await;
        case.turn(3, "Sure?").await;
        assert_eq!(
            (notices(&case.last()), requests(&case.server).len()),
            (2, 4)
        );
        case.cielr.end().await;
    });
}

#[test]
fn an_exit_during_a_turn_reaches_its_next_request_after_the_results() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one"), now("toolu_2", &wait_for("round"))]),
            say("It ended."),
        ];
        let mut case = Case::new(&binary, &["one", "round"], None, replies).await;
        case.send(2, "Start it.").await;
        let running = has_status("toolu_2", "in_progress");
        let mut lines = case.cielr.acp.lines_until(running).await;
        case.release("one").await;
        lines.extend(case.cielr.acp.lines_until(exited).await);
        case.release("round").await;
        lines.extend(case.cielr.acp.lines_until(answers(2)).await);
        turn_id(&lines);
        assert_eq!(answered(&lines), [2]);
        stays_quiet(&mut case.cielr.acp).await;
        let request = case.last();
        assert_eq!((notices(&request), requests(&case.server).len()), (1, 2));
        let messages = request["messages"].to_string();
        assert!(messages.rfind("tool_result") < messages.find(NOT_THE_USER));
        case.cielr.end().await;
    });
}

#[test]
fn an_exit_while_claude_code_searches_the_web_reaches_the_request_after_the_search() {
    with_claude(1, async |binary| {
        let own = |name: &str, input: Value| {
            let call = json!({"type": "tool_use", "id": name, "name": name, "input": input});
            answer(&[call], "tool_use", Duration::ZERO)
        };
        let load = json!({"query": "select:WebSearch", "max_results": 1});
        let replies = vec![
            call(&[held("toolu_1", "one")]),
            own("ToolSearch", load),
            own("WebSearch", json!({"query": "rust 2.0"})),
            // The search is a model request of its own.
            say_slowly("Nothing.", Duration::from_millis(1500)),
            say("It ended."),
        ];
        let mut case = Case::new(&binary, &["one"], None, replies).await;
        case.send(2, "Start it, then search.").await;
        let running = has_status("WebSearch", "in_progress");
        case.cielr.acp.lines_until(running).await;
        case.release("one").await;
        case.cielr.acp.next_where(exited).await;
        case.cielr.acp.next_where(answers(2)).await;
        stays_quiet(&mut case.cielr.acp).await;
        let requests = requests(&case.server);
        assert_eq!((notices(&requests[4]), requests.len()), (1, 5));
        case.cielr.end().await;
    });
}

#[test]
fn an_exit_during_the_final_answer_starts_a_wake_unless_a_message_comes_first() {
    with_claude(1, async |binary| {
        for steered in [false, true] {
            let pause = Duration::from_millis(1500);
            let replies = vec![
                call(&[held("toolu_1", "one")]),
                say_slowly("It runs.", pause),
                say("It ended."),
            ];
            let mut case = Case::new(&binary, &["one"], None, replies).await;
            case.send(2, "Start it.").await;
            let mut lines = case.cielr.acp.lines_until(is_text).await;
            case.release("one").await;
            lines.extend(case.cielr.acp.lines_until(exited).await);
            if steered {
                case.send(3, "And now?").await;
                lines.extend(case.cielr.acp.lines_until(answers(3)).await);
                turn_id(&lines);
            } else {
                lines.extend(case.cielr.acp.lines_until(answers(2)).await);
                let wake = case.wake().await;
                assert_ne!(turn_id(&lines), turn_id(&wake));
                assert_eq!(text(&wake), "It ended.");
            }
            stays_quiet(&mut case.cielr.acp).await;
            let request = case.last();
            assert_eq!((notices(&request), requests(&case.server).len()), (1, 3));
            assert_eq!(count(&request, NOT_THE_USER), 1);
            case.cielr.end().await;
        }
    });
}

#[test]
fn a_result_that_says_how_a_command_ended_is_the_only_one_that_tells_it() {
    with_claude(1, async |binary| {
        let mut case = Case::new(&binary, &["one", "round"], None, vec![]).await;
        case.server.script(vec![
            call(&[start("toolu_1", &format!("{}; exit 7", wait_for("one")))]),
            say("It failed."),
        ]);
        case.server.answer_first(|seen| {
            let body = String::from_utf8_lossy(&seen.last()?.body).into_owned();
            let task = started_tasks(&body).next()?;
            let output = ("toolu_3", "bash_output", json!({"taskId": task}));
            (!body.contains("toolu_3")).then(|| call(&[now("toolu_2", &wait_for("round")), output]))
        });
        case.send(2, "Start it.").await;
        let running = has_status("toolu_2", "in_progress");
        case.cielr.acp.lines_until(running).await;
        case.release("one").await;
        let line = case.cielr.acp.next_where(exited).await;
        let update = &line["params"]["update"];
        assert_eq!(
            (&update["status"], &update["rawOutput"]["exitCode"]),
            (&json!("failed"), &json!(7))
        );
        case.release("round").await;
        case.cielr.acp.next_where(answers(2)).await;
        stays_quiet(&mut case.cielr.acp).await;
        let request = case.last();
        assert_eq!(count(&request, "[The command exited with code 7.]"), 1);
        assert_eq!(notices(&request), 0);
        case.cielr.end().await;
    });
}

#[test]
fn a_cancel_leaves_a_command_running_and_its_later_exit_wakes_the_agent() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one"), now("toolu_2", "sleep 30")]),
            say("It ended."),
        ];
        let mut case = Case::new(&binary, &["one"], None, replies).await;
        case.send(2, "Start it.").await;
        let running = has_status("toolu_2", "in_progress");
        case.cielr.acp.lines_until(running).await;
        case.cielr.acp.send(&[cancel(&case.session)]).await;
        let lines = case.cielr.acp.lines_until(answers(2)).await;
        assert!(!lines.iter().any(exited), "{lines:#?}");
        assert_eq!(stop_reason(&lines), "cancelled");
        case.release("one").await;
        let lines = case.wake().await;
        assert!(exited(&lines[0]), "{lines:#?}");
        assert_eq!(text(&lines), "It ended.");
        assert_eq!(notices(&case.last()), 1);
        case.cielr.end().await;
    });
}

#[test]
fn an_exit_known_when_a_turn_is_stopped_or_fails_waits_for_the_next_prompt() {
    with_claude(1, async |binary| {
        for stopped in [true, false] {
            let broken = match stopped {
                true => Reply::Hang,
                false => refuse(429, "rate_limit_error", "Slow down.", &[]),
            };
            let replies = vec![
                call(&[held("toolu_1", "one")]),
                say("It runs."),
                broken,
                say("It ended."),
            ];
            let mut case = Case::new(&binary, &["one"], None, replies).await;
            case.turn(2, "Start it.").await;
            if stopped {
                case.send(3, "Go on.").await;
                wait_for_requests(&case.server, 3).await;
                case.release("one").await;
                case.cielr.acp.next_where(exited).await;
                case.cielr.acp.send(&[cancel(&case.session)]).await;
                case.cielr.acp.next_where(answers(3)).await;
            } else {
                // The wake itself fails.
                case.release("one").await;
                let lines = case.wake().await;
                let error = &lines.last().unwrap()["params"]["_meta"]["cielr"]["error"];
                assert_eq!(error["class"], "rate_limit", "{lines:#?}");
            }
            stays_quiet(&mut case.cielr.acp).await;
            case.turn(4, "And now?").await;
            stays_quiet(&mut case.cielr.acp).await;
            // Not `last`: Claude Code joins a prompt without an answer with the next one.
            let requests = requests(&case.server);
            assert_eq!((notices(&requests[3]), requests.len()), (1, 4));
            case.cielr.end().await;
        }
    });
}

#[test]
fn a_close_stops_the_commands_and_the_resumed_thread_hears_of_it_once() {
    with_claude(1, async |binary| {
        let command = format!("echo {} > shell; sleep 300", os_pid("$$"));
        let replies = vec![
            call(&[start("toolu_1", &command)]),
            say("It runs."),
            say("It is gone."),
            say("Yes."),
        ];
        let mut case = Case::new(&binary, &[], None, replies).await;
        case.turn(2, "Start it.").await;
        let shell = read_pid(&case.scratch.work().join("shell")).await;
        let close = json!({"jsonrpc": "2.0", "id": 3, "method": "session/close",
            "params": {"sessionId": case.session}});
        case.cielr.acp.send(&[close]).await;
        let lines = case.cielr.acp.lines_until(answers(3)).await;
        assert!(exited(&lines[0]) && lines.len() == 2, "{lines:#?}");
        assert!(lines[0]["params"].get("_meta").is_none(), "{lines:#?}");
        while !dead(shell) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let binary = case.cielr.binary.clone();
        let new = Cielr::start(&case.scratch, &case.server, &binary, None).await;
        std::mem::replace(&mut case.cielr, new).end().await;
        case.cielr.acp.resume(4, &case.session).await;
        stays_quiet(&mut case.cielr.acp).await;
        case.turn(5, "Is it up?").await;
        assert_eq!(count(&case.last(), " was stopped. It was started as "), 1);
        case.turn(6, "Sure?").await;
        assert_eq!(notices(&case.last()), 1);
        case.cielr.end().await;
    });
}

#[test]
fn a_kill_of_cielr_before_the_wake_tells_the_exits_once_after_the_resume() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one"), start("toolu_2", "sleep 300")]),
            say("They run."),
            say("I see."),
            say("Yes."),
        ];
        let mut case = Case::new(&binary, &["one"], None, replies).await;
        case.turn(2, "Start them.").await;
        case.release("one").await;
        wait_for_exits(&case.scratch, &case.session, 1).await;
        case.cielr.acp.child.kill().await.unwrap();
        assert_eq!(requests(&case.server).len(), 2, "no wake yet");

        case.resume(3).await;
        stays_quiet(&mut case.cielr.acp).await;
        case.turn(4, "Go on.").await;
        let request = requests(&case.server).pop().unwrap();
        assert_eq!(count(&request, "You may have been told this before."), 1);
        assert_eq!(
            count(&request, " was lost, because cielR ended while it ran."),
            1
        );
        case.turn(5, "And?").await;
        assert_eq!(notices(&requests(&case.server).pop().unwrap()), 2);
        case.cielr.end().await;
    });
}

/// Claude Code dies while the command runs, and in the request of the wake. cielR stays.
#[test]
fn claude_code_killed_before_and_during_a_wake_neither_loses_nor_repeats_an_exit() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one"), held("toolu_2", "two")]),
            say("They run."),
            say("One ended."),
            Reply::Hang,
            say("Two ended."),
            say("Yes."),
        ];
        let mut case = Case::new(&binary, &["one", "two"], None, replies).await;
        case.turn(2, "Start them.").await;
        kill(case.cielr.process());
        case.release("one").await;
        let lines = case.wake().await;
        assert_eq!(text(&lines), "One ended.");
        let request = requests(&case.server).pop().unwrap();
        assert_eq!(notices(&request), 1);

        case.release("two").await;
        wait_for_requests(&case.server, 4).await;
        kill(case.cielr.process());
        let lines = case.wake().await;
        let error = &lines.last().unwrap()["params"]["_meta"]["cielr"]["error"];
        assert_eq!(error["class"], "claude_unavailable", "{lines:#?}");
        stays_quiet(&mut case.cielr.acp).await;
        case.turn(3, "And now?").await;
        assert_eq!(notices(&requests(&case.server).pop().unwrap()), 2);
        case.turn(4, "Sure?").await;
        let requests = requests(&case.server);
        assert_share_their_prefix(&requests[4..]);
        assert_eq!((notices(&requests[5]), requests.len()), (2, 6));
        case.cielr.end().await;
    });
}

/// The result with the end is in no transcript yet when Claude Code dies, since the call beside
/// it still runs, and the log keeps no results.
#[test]
fn an_end_told_in_a_result_that_a_crash_took_is_in_the_recovered_text() {
    with_claude(1, async |binary| {
        let fails = format!("{}; exit 7", wait_for("one"));
        let replies = vec![call(&[start("toolu_1", &fails)]), say("It runs.")];
        let mut case = Case::new(&binary, &["one"], None, replies).await;
        case.turn(2, "Start it.").await;
        case.server.answer_first(|seen| {
            let body = String::from_utf8_lossy(&seen.last()?.body).into_owned();
            let task = started_tasks(&body).next()?;
            let look = ("toolu_2", "bash_output", json!({"taskId": task}));
            let calls = [
                now("toolu_3", "sleep 0.5"),
                look,
                now("toolu_4", "sleep 30"),
            ];
            (seen.len() == 3).then(|| call(&calls))
        });
        case.send(3, "Look.").await;
        case.release("one").await;
        let running = has_status("toolu_4", "in_progress");
        case.cielr.acp.lines_until(running).await;
        kill(case.cielr.process());
        case.cielr.acp.next_where(answers(3)).await;
        case.server.script(vec![say("It failed.")]);
        case.turn(4, "And?").await;
        let request = requests(&case.server).pop().unwrap();
        assert_eq!(count(&request, "exited with code 7."), 1);
        assert_eq!(notices(&request), 1);
        case.cielr.end().await;
    });
}

#[test]
fn a_recovered_notice_too_long_to_keep_whole_still_tells_every_end() {
    with_claude(1, async |binary| {
        let ids: Vec<String> = (0..8).map(|n| format!("toolu_{n}")).collect();
        let calls: Vec<_> = (ids.iter())
            .map(|id| start(id, &format!("{}; yes | head -c 4000", wait_for(id))))
            .collect();
        let replies = vec![call(&calls), say("They run."), say("Ended."), say("Yes.")];
        let holds: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut case = Case::new(&binary, &holds, None, replies).await;
        case.turn(2, "Start them.").await;
        for id in &ids {
            case.release(id).await;
        }
        case.wake().await;
        assert_eq!(notices(&case.last()), 8);
        let binary = case.cielr.binary.clone();
        let new = Cielr::start(&case.scratch, &case.server, &binary, None).await;
        std::mem::replace(&mut case.cielr, new).end().await;
        fs::remove_dir_all(case.scratch.dir.join("claude/projects")).unwrap();
        case.cielr.acp.resume(3, &case.session).await;
        case.turn(4, "Did they end?").await;
        assert_eq!(notices(&requests(&case.server).pop().unwrap()), 8);
        case.cielr.end().await;
    });
}

#[test]
fn a_fork_has_no_command_of_its_source_and_says_so() {
    with_claude(2, async |binary| {
        let replies = vec![
            call(&[start("toolu_1", "sleep 300")]),
            say("It runs."),
            say("Not here."),
        ];
        let mut case = Case::new(&binary, &[], None, replies).await;
        case.turn(2, "Start it.").await;
        let mut fork = Cielr::start(&case.scratch, &case.server, &binary, None).await;
        let work = case.scratch.work();
        let answer = fork
            .acp
            .fork(&case.scratch, &case.session, &work, None)
            .await;
        let forked = answer["result"]["sessionId"].as_str().unwrap().to_owned();
        fork.turn(3, &forked, "Is it up?").await;
        let request = case.last();
        let says = "belongs to the thread this one was forked from";
        assert_eq!((count(&request, says), notices(&request)), (1, 1));
        fork.end().await;
        case.cielr.end().await;
    });
}

#[test]
fn a_compaction_keeps_what_the_model_was_not_told_and_the_ids_that_run() {
    with_claude(1, async |binary| {
        let replies = vec![
            say("Hello."),
            call(&[held("toolu_1", "one"), held("toolu_2", "two")]),
            say("They run."),
            say("<summary>\nSUMMARY\n</summary>"),
            say("One ended."),
            say("Two ended."),
        ];
        let mut case = Case::new(&binary, &["one", "two"], None, replies).await;
        case.turn(2, "Hi.").await;
        case.turn(3, "Start them.").await;
        // Its wake is due 1 s later, and the 2 prompts come before that.
        case.release("one").await;
        wait_for_exits(&case.scratch, &case.session, 1).await;
        case.turn(4, "/compact").await;
        case.turn(5, "And now?").await;
        let request = requests(&case.server).pop().unwrap();
        assert_eq!((count(&request, "SUMMARY"), notices(&request)), (1, 1));
        assert_eq!(count(&request, "run now, by task id:"), 1);
        case.release("two").await;
        assert_eq!(text(&case.wake().await), "Two ended.");
        let request = requests(&case.server).pop().unwrap();
        assert_eq!(notices(&request), 2);
        assert_eq!(count(&request, "run now, by task id:"), 1);
        case.cielr.end().await;
    });
}

/// The answer that starts the commands fills the context, so Claude Code compacts before the
/// request that follows, and the request after the next calls names what runs.
#[test]
fn a_compaction_in_a_turn_gives_the_model_the_ids_that_run_with_the_next_results() {
    with_claude(1, async |binary| {
        let long = "sleep 300 # the dev server";
        let replies = vec![
            say("Hello."),
            call_at(COMPACTION_CEILING_TOKENS, &[start("toolu_1", long)]),
            call(&[now("toolu_2", "echo hi")]),
            say("It runs."),
            say("Yes."),
        ];
        let mut case = Case::new(&binary, &[], None, replies).await;
        case.server.answer_first(|seen| {
            let request = serde_json::from_slice(&seen.last()?.body).ok()?;
            asks_for_summary(&request).then(|| say("<summary>\nSUMMARY\n</summary>"))
        });
        case.turn(2, "Hi.").await;
        case.turn(3, "Start it.").await;
        let request = requests(&case.server).pop().unwrap();
        let named = "These background commands run now, by task id:";
        assert_eq!((count(&request, "SUMMARY"), count(&request, named)), (1, 1));
        case.turn(4, "Sure?").await;
        let request = requests(&case.server).pop().unwrap();
        assert_eq!(count(&request, named), 1);
        case.cielr.end().await;
    });
}

#[test]
fn each_mode_treats_the_background_tools_as_the_contract_says() {
    with_claude(1, async |binary| {
        for mode in ["ask", "plan"] {
            let replies = vec![call(&[start("toolu_1", "sleep 300")]), say("It runs.")];
            let mut case = Case::new(&binary, &[], None, replies).await;
            let session = case.session.clone();
            case.turn(2, "Start it.").await;
            case.cielr.acp.set_option(3, &session, "mode", mode).await;
            let first = case.server.seen().len();
            case.server.answer_first(move |seen| {
                let body = String::from_utf8_lossy(&seen.last()?.body).into_owned();
                let task = started_tasks(&body).next()?;
                Some(match seen.len() - first {
                    1 => call(&[
                        ("toolu_2", "bash_output", json!({"taskId": task})),
                        start("toolu_3", "true"),
                        ("toolu_4", "bash_stop", json!({"taskId": task})),
                    ]),
                    _ => say("Done."),
                })
            });
            case.send(4, "Go.").await;
            let mut titles = Vec::new();
            let lines = loop {
                let ends = |line: &Value| asks_permission(line) || answers(4)(line);
                let lines = case.cielr.acp.lines_until(ends).await;
                let last = lines.last().unwrap();
                if !asks_permission(last) {
                    break lines;
                }
                let title = last["params"]["toolCall"]["title"].as_str().unwrap();
                titles.push(title.to_owned());
                let reject = permission_answer(last, "reject_once");
                case.cielr.acp.send(&[reject]).await;
            };
            let asked: &[&str] = match mode {
                "ask" => &["true", "Stop background command \"sleep 300\""],
                _ => &[],
            };
            assert_eq!(titles.len(), asked.len(), "{mode}: {titles:?}");
            for (title, asked) in titles.iter().zip(asked) {
                assert!(title.contains(asked), "{title}");
            }
            assert_eq!(statuses(&lines, "toolu_4").last(), Some(&"failed"));
            let refused = count(&case.last(), "Plan mode does not allow this tool");
            assert_eq!(refused, if mode == "plan" { 2 } else { 0 });
            case.cielr.end().await;
        }
    });
}

/// A model that starts a failing command again each time it hears of its end, until the user
/// stops the thread while it waits.
#[test]
fn a_stop_between_turns_in_a_row_holds_the_next_one_until_the_user_writes() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one")]),
            say("It runs."),
            call(&[held("toolu_2", "two")]),
            say("It runs again."),
            call(&[held("toolu_3", "three")]),
            say("Once more."),
            say("It ended."),
        ];
        let holds = ["one", "two", "three"];
        let mut case = Case::new(&binary, &holds, None, replies).await;
        case.turn(2, "Keep it up.").await;
        case.release("one").await;
        case.wake().await;
        // The next turn would begin 4 s after the one before it, and send a request.
        case.release("two").await;
        wait_for_exits(&case.scratch, &case.session, 2).await;
        case.cielr.acp.send(&[cancel(&case.session)]).await;
        let lines = case.wake().await;
        assert!(lines.len() == 2 && exited(&lines[0]), "{lines:#?}");
        turn_id(&lines);
        let next = case.cielr.acp.stdout.next_line();
        let line = tokio::time::timeout(Duration::from_secs(4), next).await;
        assert!(line.is_err(), "a line came: {line:?}");
        assert_eq!(requests(&case.server).len(), 4);

        case.turn(3, "Try it again.").await;
        assert_eq!(notices(&requests(&case.server)[4]), 2);
        case.release("three").await;
        case.wake().await;
        assert_eq!(notices(&case.last()), 3);
        case.cielr.end().await;
    });
}

#[test]
fn a_command_the_user_stops_wakes_nobody_and_is_told_with_the_next_request() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[start("toolu_1", "sleep 300")]),
            call(&[now("toolu_2", &wait_for("gate"))]),
            say("You stopped it."),
            call(&[held("toolu_3", "one")]),
            say("It runs."),
            say("It ended."),
        ];
        let mut case = Case::new(&binary, &["gate", "one"], None, replies).await;
        case.send(2, "Start it.").await;
        let task = next_task(&mut case.cielr.acp).await;
        let running = has_status("toolu_2", "in_progress");
        case.cielr.acp.lines_until(running).await;
        // 2 stops at once, as from 2 clicks.
        let stops = [3, 4].map(|id| stop_request(id, &case.session, &task));
        case.cielr.acp.send(&stops).await;
        let lines = case.cielr.acp.lines_until(answers(4)).await;
        assert!(exited(&lines[0]), "{lines:#?}");
        let sent = &lines[0]["params"];
        assert_eq!(sent["update"]["rawOutput"]["reason"], "stopped");
        assert!(sent["_meta"]["cielr"]["turnId"].is_string());
        assert_eq!(answered(&lines[1..]), [3, 4]);
        assert!(lines[1..].iter().all(|line| line["result"] == json!({})));
        case.release("gate").await;
        case.cielr.acp.next_where(answers(2)).await;
        stays_quiet(&mut case.cielr.acp).await;
        assert_eq!(count(&case.last(), "was stopped by the user"), 1);

        // It ended by itself, and still shows as running.
        case.send(5, "Another one.").await;
        let task = next_task(&mut case.cielr.acp).await;
        case.cielr.acp.next_where(answers(5)).await;
        case.release("one").await;
        wait_for_exits(&case.scratch, &case.session, 2).await;
        let stop = stop_request(6, &case.session, &task);
        case.cielr.acp.send(&[stop]).await;
        let line = case.cielr.acp.next().await;
        assert_eq!(line["params"]["update"]["rawOutput"]["reason"], "exited");
        assert!(line["params"].get("_meta").is_none(), "{line}");
        assert_eq!(case.cielr.acp.next().await["result"], json!({}));
        stays_quiet(&mut case.cielr.acp).await;
        case.turn(7, "And now?").await;
        assert_eq!(notices(&case.last()), 2);
        case.cielr.end().await;
    });
}

/// The exit in the round of the plan does not keep the turn going. The mode changes while the next
/// wake runs, and the thread, a fork of it and a resume after a kill go on from there.
#[test]
fn a_plan_proposed_in_a_wake_ends_it_and_a_mode_change_in_the_next_one_holds() {
    with_claude(2, async |binary| {
        let plan = ("toolu_5", "propose_plan", json!({"plan": "Check."}));
        let replies = vec![
            call(&[
                held("toolu_1", "one"),
                held("toolu_2", "two"),
                start("toolu_3", "sleep 300"),
            ]),
            say("They run."),
            call(&[now("toolu_4", &wait_for("round")), plan]),
            say_slowly("Two ended.", Duration::from_millis(500)),
            say("Not here."),
            say("It is lost."),
        ];
        let mut case = Case::new(&binary, &["one", "two", "round"], None, replies).await;
        let session = case.session.clone();
        case.turn(2, "Start them.").await;
        case.cielr.acp.set_option(3, &session, "mode", "plan").await;
        case.release("one").await;
        let asked = case.cielr.acp.next_where(asks_permission).await;
        let allow = permission_answer(&asked, "allow_once");
        case.cielr.acp.send(&[allow]).await;
        let running = has_status("toolu_4", "in_progress");
        case.cielr.acp.lines_until(running).await;
        case.release("two").await;
        case.cielr.acp.next_where(exited).await;
        case.release("round").await;
        let lines = case.wake().await;
        assert_eq!(statuses(&lines, "toolu_5").last(), Some(&"completed"));
        assert_eq!(requests(&case.server).len(), 3);

        wait_for_requests(&case.server, 4).await;
        case.cielr.acp.send(&[set_mode(4, &session, "full")]).await;
        let mut lines = case.cielr.acp.lines_until(answers(4)).await;
        assert!(!lines.iter().any(turn_end), "{lines:#?}");
        lines.extend(case.wake().await);
        assert_eq!(text(&lines), "Two ended.");
        assert_eq!(notices(&case.last()), 2);

        let mut fork = Cielr::start(&case.scratch, &case.server, &binary, None).await;
        let work = case.scratch.work();
        let answer = fork.acp.fork(&case.scratch, &session, &work, None).await;
        let forked = answer["result"]["sessionId"].as_str().unwrap().to_owned();
        fork.turn(5, &forked, "Is it up?").await;
        let request = case.last();
        let says = "belongs to the thread this one was forked from";
        assert_eq!((count(&request, says), notices(&request)), (1, 3));
        fork.end().await;

        case.cielr.acp.child.kill().await.unwrap();
        case.cielr = Cielr::start(&case.scratch, &case.server, &binary, None).await;
        let resumed = case.cielr.acp.resume(6, &session).await;
        assert_eq!(mode_of(&resumed), "full");
        case.turn(7, "Is it up?").await;
        let request = requests(&case.server).pop().unwrap();
        assert_eq!((count(&request, " was lost,"), notices(&request)), (1, 3));
        case.cielr.end().await;
    });
}

/// The thread is open in 2 cielR processes, and its command runs in the first. The second has a
/// Claude Code from before the command, and a mode change is what takes the lock there.
#[test]
fn a_mode_change_that_takes_the_lock_first_keeps_the_exits_of_the_other_process() {
    with_claude(2, async |binary| {
        for killed in [false, true] {
            let replies = vec![
                say("Hello."),
                call(&[start("toolu_1", "sleep 300")]),
                say("It runs."),
                say("It is gone."),
                say("Yes."),
            ];
            let mut case = Case::new(&binary, &[], None, replies).await;
            let session = case.session.clone();
            case.turn(2, "Hi.").await;
            let mut other = Cielr::start(&case.scratch, &case.server, &binary, None).await;
            other.acp.resume(3, &session).await;
            other.wait_for(1, SOON).await;
            case.turn(4, "Start it.").await;
            // The first process holds the lock, so this one cannot log it yet.
            other.acp.set_option(5, &session, "mode", "plan").await;
            let first = std::mem::replace(&mut case.cielr, other);
            let how = if killed {
                let mut acp = first.acp;
                acp.child.kill().await.unwrap();
                " was lost,"
            } else {
                first.rest().await;
                " was stopped."
            };
            case.cielr.acp.set_option(6, &session, "mode", "ask").await;
            stays_quiet(&mut case.cielr.acp).await;
            case.turn(7, "Is it up?").await;
            let request = requests(&case.server).pop().unwrap();
            assert_eq!((count(&request, how), notices(&request)), (1, 1));
            assert_eq!(count(&request, "It runs."), 1);
            case.turn(8, "Sure?").await;
            assert_eq!(notices(&requests(&case.server).pop().unwrap()), 1);
            case.cielr.end().await;
        }
    });
}

/// Claude Code can take the notice and drop the prompt behind it on a cancel, so what the session
/// lacks has to come with the notice.
#[test]
fn a_notice_before_a_prompt_brings_what_the_session_lost() {
    with_claude(1, async |binary| {
        let replies = vec![
            call(&[held("toolu_1", "one")]),
            say("It runs."),
            Reply::Hang,
            say("It ended."),
            say("Yes."),
        ];
        let mut case = Case::new(&binary, &["one"], None, replies).await;
        case.turn(2, "Start it.").await;
        case.send(3, "Go on.").await;
        wait_for_requests(&case.server, 3).await;
        case.release("one").await;
        case.cielr.acp.next_where(exited).await;
        fs::remove_dir_all(case.scratch.dir.join("claude/projects")).unwrap();
        kill(case.cielr.process());
        case.cielr.acp.next_where(answers(3)).await;
        case.turn(4, "And now?").await;
        let request = requests(&case.server).pop().unwrap();
        assert_eq!(count(&request, "NOT USER INPUT]\\n<recovered_thread>"), 1);
        assert_eq!(count(&request, "Start it."), 1);
        assert_eq!(notices(&request), 1);
        case.turn(5, "Sure?").await;
        let requests = requests(&case.server);
        assert_share_their_prefix(&requests[3..]);
        assert_eq!(notices(&requests[4]), 1);
        case.cielr.end().await;
    });
}
