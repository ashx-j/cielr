//! Forks on route `claude`: each runs in a cielR process of its own, as Ciel starts it.

use super::super::background::wait_for;
use super::compaction::assert_share_their_prefix;
use super::*;

const SUMMARY: &str = "The words are teal and amber.";

fn summary() -> Reply {
    say(&format!("<summary>\n{SUMMARY}\n</summary>"))
}

/// A cielR with a fork of `source`, from the end of `turn` or of its last finished turn, and the
/// fork's id.
async fn fork(
    scratch: &Scratch,
    server: &FakeServer,
    binary: &Path,
    source: &str,
    turn: Option<&str>,
) -> (Cielr, String) {
    fork_into(scratch, server, binary, source, turn, &scratch.work()).await
}

async fn fork_into(
    scratch: &Scratch,
    server: &FakeServer,
    binary: &Path,
    source: &str,
    turn: Option<&str>,
    cwd: &Path,
) -> (Cielr, String) {
    let mut cielr = Cielr::start(scratch, server, binary, None).await;
    let answer = cielr.acp.fork(scratch, source, cwd, turn).await;
    let id = answer["result"]["sessionId"].as_str();
    let id = id.unwrap_or_else(|| panic!("{answer}")).to_owned();
    (cielr, id)
}

/// Every transcript of the scratch Claude Code and every log of cielR, by path.
fn files(scratch: &Scratch) -> Vec<(PathBuf, Vec<u8>)> {
    let projects = fs::read_dir(scratch.dir.join("claude/projects")).unwrap();
    let mut folders: Vec<PathBuf> = projects.map(|entry| entry.unwrap().path()).collect();
    folders.push(scratch.home().join("sessions"));
    let files = folders.iter().flat_map(|folder| {
        let entries = fs::read_dir(folder).unwrap();
        entries.map(|entry| entry.unwrap().path())
    });
    let files = files.filter(|path| path.extension().is_some_and(|kind| kind == "jsonl"));
    files
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect()
}

/// Checks how often the last model request holds each text.
fn assert_last_holds(server: &FakeServer, texts: &[(&str, usize)]) {
    let last = requests(server).pop().unwrap();
    for (text, times) in texts {
        assert_eq!(count(&last, text), *times, "{text}: {last:#}");
    }
}

fn setting<'a>(activation: &'a Value, option: &str) -> &'a Value {
    let options = activation["result"]["configOptions"].as_array().unwrap();
    let option = options.iter().find(|found| found["id"] == option);
    &option.unwrap()["currentValue"]
}

#[test]
fn a_fork_while_the_source_runs_a_turn_holds_its_last_finished_turn_and_both_go_on() {
    with_claude(2, async |binary| {
        let scratch = Scratch::new();
        scratch.fifo("holds/tool");
        let replies = [
            "Teal.",
            "In the fork.",
            "Done.",
            "Amber.",
            "Still the fork.",
        ]
        .map(say);
        let mut replies = Vec::from(replies);
        replies.insert(1, bash(&wait_for("tool")));
        let server = FakeServer::start(replies).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        source.acp.set_option(1, &session, "mode", "full").await;
        let block = format!("<rules>Be brief. {}</rules>", "x".repeat(1100));
        let prompt = |text: &str| format!("{block}\n<user_request>{text}</user_request>");
        source.turn(2, &session, &prompt("Remember teal.")).await;
        let running = prompt_request(3, &session, "Run the tests.");
        source.acp.send(&[running]).await;
        let started = has_status("toolu_1", "in_progress");
        source.acp.lines_until(started).await;

        let (mut forked, fork) = fork(&scratch, &server, &binary, &session, None).await;
        let lines = forked.turn(4, &fork, &prompt("Which word?")).await;
        assert_eq!(text(&lines), "In the fork.");
        assert_last_holds(
            &server,
            &[
                ("Remember teal.", 1),
                ("Run the tests.", 0),
                ("Be brief.", 1),
            ],
        );

        scratch.release("holds/tool").await;
        let lines = source.acp.lines_until(answers(3)).await;
        assert_eq!(text(&lines), "Done.");
        source.turn(5, &session, "And now?").await;
        assert_last_holds(&server, &[("Run the tests.", 1), ("Which word?", 0)]);
        forked.turn(6, &fork, "Again?").await;
        assert_last_holds(
            &server,
            &[("Which word?", 1), ("Run the tests.", 0), ("And now?", 0)],
        );
        // The provider reads the source's part of the fork from the prompt cache.
        let requests = requests(&server);
        let of_fork = [0, 2, 5].map(|index: usize| requests[index].clone());
        assert_share_their_prefix(&of_fork);
        source.end().await;
        forked.end().await;
    });
}

/// The source is compacted before the second fork, so only the first fork's own Claude Code session
/// still has the turn that one starts from.
#[test]
fn a_fork_of_a_fork_starts_from_a_turn_the_first_one_inherited() {
    with_claude(2, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/teal.txt", "");
        let replies = vec![
            call(&[("toolu_1", "ls", json!({"path": "."}))]),
            say("1"),
            say("2"),
            say("3"),
            say("4"),
            summary(),
            say("5"),
            say("6"),
        ];
        let server = FakeServer::start(replies).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        let first = source.turn(1, &session, "First prompt.").await;
        let second = source.turn(2, &session, "Second prompt.").await;
        source.turn(3, &session, "Third prompt.").await;

        let from = Some(turn_id(&second));
        let (mut child, fork_id) = fork(&scratch, &server, &binary, &session, from).await;
        child.turn(4, &fork_id, "In the fork.").await;
        assert_last_holds(
            &server,
            &[
                ("First prompt.", 1),
                ("Second prompt.", 1),
                ("Third prompt.", 0),
            ],
        );
        child.end().await;
        source.turn(5, &session, "/compact").await;

        let from = Some(turn_id(&first));
        let (mut grandchild, fork_id) = fork(&scratch, &server, &binary, &fork_id, from).await;
        let texts = [
            ("First prompt.", 1),
            ("teal.txt", 1),
            ("Second prompt.", 0),
            ("In the fork.", 0),
            (SUMMARY, 0),
            ("recovered_thread", 0),
        ];
        grandchild.turn(6, &fork_id, "In the fork of it.").await;
        assert_last_holds(&server, &texts);
        source.end().await;
        grandchild.end().await;

        // On its next start it has a session of its own.
        let mut resumed = Cielr::start(&scratch, &server, &binary, None).await;
        resumed.acp.resume(7, &fork_id).await;
        resumed.turn(8, &fork_id, "Still there?").await;
        assert_last_holds(&server, &texts);
        assert_last_holds(&server, &[("In the fork of it.", 1)]);
        resumed.end().await;
    });
}

#[test]
fn a_fork_from_a_turn_before_the_last_compaction_fails() {
    with_claude(2, async |binary| {
        let scratch = Scratch::new();
        let replies = vec![say("1"), say("2"), summary(), say("3"), say("4")];
        let server = FakeServer::start(replies).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        source.turn(1, &session, "First prompt.").await;
        let before = source.turn(2, &session, "Second prompt.").await;
        let compaction = source.turn(3, &session, "/compact").await;
        source.turn(4, &session, "Third prompt.").await;

        let mut other = Cielr::start(&scratch, &server, &binary, None).await;
        let (work, old) = (scratch.work(), Some(turn_id(&before)));
        let failed = other.acp.fork(&scratch, &session, &work, old).await;
        assert_eq!(failed["error"]["data"]["class"], "session_missing");
        other.end().await;

        let from = Some(turn_id(&compaction));
        let (mut forked, fork) = fork(&scratch, &server, &binary, &session, from).await;
        forked.turn(5, &fork, "In the fork.").await;
        assert_last_holds(&server, &[(SUMMARY, 1), ("Third prompt.", 0)]);
        source.end().await;
        forked.end().await;
    });
}

/// Claude Code reads the source's session only when the fork starts. By then it holds the summary,
/// or the turn the fork starts from no longer.
#[test]
fn a_fork_whose_source_is_compacted_before_it_starts_goes_on_with_the_instruction_blocks() {
    with_claude(2, async |binary| {
        for turns_after in [0, 1] {
            let scratch = Scratch::new();
            let mut replies = vec![say("Teal."), say("Amber.")];
            replies.extend((0..turns_after).map(|_| say("Later.")));
            replies.extend([summary(), say("Yes."), say("No.")]);
            let server = FakeServer::start(replies).await;
            let mut source = Cielr::start(&scratch, &server, &binary, None).await;
            let session = source.acp.new_session(&scratch).await;
            let block = format!("<rules>Be brief. {}</rules>", "x".repeat(1100));
            let prompt = |text: &str| format!("{block}\n<user_request>{text}</user_request>");
            source.turn(1, &session, &prompt("Remember teal.")).await;
            let second = source.turn(2, &session, &prompt("And amber.")).await;
            for id in 0..turns_after {
                source.turn(3 + id, &session, &prompt("Later on.")).await;
            }
            let from = Some(turn_id(&second));
            let (forked, fork) = fork(&scratch, &server, &binary, &session, from).await;
            forked.end().await;
            source.turn(5, &session, "/compact").await;
            source.end().await;

            let mut resumed = Cielr::start(&scratch, &server, &binary, None).await;
            resumed.acp.resume(6, &fork).await;
            for (id, text) in [(7, "Which word?"), (8, "Again?")] {
                resumed.turn(id, &fork, &prompt(text)).await;
                let last = requests(&server).pop().unwrap();
                assert!(count(&last, "Be brief.") >= 1, "{last:#}");
                assert_eq!(count(&last, "Later on."), 0);
                let of_summary = 1 - turns_after as usize;
                assert_eq!(count(&last, SUMMARY), of_summary);
                assert_eq!(count(&last, "Remember teal."), 1 - of_summary);
            }
            // The second prompt does not repeat what the first one brought.
            let blocks = requests(&server).split_off(3 + turns_after as usize);
            let blocks: Vec<usize> = blocks.iter().map(|r| count(r, "Be brief.")).collect();
            assert_eq!(blocks[0], blocks[1]);
            resumed.end().await;
        }
    });
}

#[test]
fn a_fork_whose_process_exits_before_its_first_prompt_works_on_its_next_start() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Teal."), say("Yes.")]).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        source.turn(1, &session, "Remember teal.").await;
        source.end().await;

        let (forked, fork) = fork(&scratch, &server, &binary, &session, None).await;
        // Claude Code starts ahead of the prompt.
        forked.wait_for(1, SOON).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        forked.end().await;

        let mut resumed = Cielr::start(&scratch, &server, &binary, None).await;
        let answer = resumed.acp.resume(2, &fork).await;
        assert_eq!(setting(&answer, "mode"), "ask");
        let lines = resumed.turn(3, &fork, "Which word?").await;
        assert_eq!(text(&lines), "Yes.");
        assert_last_holds(&server, &[("Remember teal.", 1), ("recovered_thread", 0)]);
        resumed.end().await;
    });
}

#[test]
fn claude_code_killed_in_a_forks_first_turn_fails_the_prompt_and_the_next_one_works() {
    with_claude(1, async |binary| {
        // While the model is silent, at once and later, and after a round of calls.
        for (rounds, delay) in [(0, 0), (0, 300), (1, 300)] {
            let scratch = Scratch::new();
            let server = FakeServer::start(vec![say("Teal.")]).await;
            let mut source = Cielr::start(&scratch, &server, &binary, None).await;
            let session = source.acp.new_session(&scratch).await;
            source.turn(1, &session, "Remember teal.").await;
            source.end().await;

            let calls = (0..rounds).map(|_| bash("echo called"));
            server.script(calls.chain([Reply::Hang]).collect());
            let (mut forked, fork) = fork(&scratch, &server, &binary, &session, None).await;
            forked.acp.set_option(2, &fork, "mode", "full").await;
            let prompt = prompt_request(3, &fork, "Which word?");
            forked.acp.send(&[prompt]).await;
            wait_for_requests(&server, 2 + rounds).await;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            kill(forked.process());
            let failed = forked.acp.next_where(answers(3)).await;
            assert_eq!(failed["error"]["data"]["class"], "claude_unavailable");

            server.script(vec![say("Yes.")]);
            let lines = forked.turn(4, &fork, "Again?").await;
            assert_eq!(text(&lines), "Yes.", "{rounds} {delay}: {lines:#?}");
            let kept = usize::from(kept(&failed));
            assert_last_holds(
                &server,
                &[("Remember teal.", 1), ("Which word?", kept), ("Again?", 1)],
            );
            if rounds == 1 {
                assert!(count(&requests(&server).pop().unwrap(), "echo called") >= 1);
            }
            forked.end().await;
        }
    });
}

#[test]
fn a_fork_leaves_the_files_of_its_source_as_they_were() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("Teal."), say("Yes."), say("No.")]).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        source.turn(1, &session, "Remember teal.").await;
        source.end().await;
        let before = files(&scratch);
        assert_eq!(before.len(), 2);

        let (mut forked, fork) = fork(&scratch, &server, &binary, &session, None).await;
        forked.turn(2, &fork, "In the fork.").await;
        forked.end().await;
        let after = files(&scratch);
        assert_eq!(after.len(), 4);
        assert!(before.iter().all(|file| after.contains(file)));

        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        source.acp.resume(3, &session).await;
        source.turn(4, &session, "In the source.").await;
        assert_last_holds(&server, &[("Remember teal.", 1), ("In the fork.", 0)]);
        source.end().await;
    });
}

/// Claude Code would keep the system prompt of the source's folder.
#[test]
fn a_fork_into_another_folder_runs_there_with_the_instructions_of_that_folder() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        scratch.write("work/AGENTS.md", "Indent with tabs.");
        scratch.write("other/AGENTS.md", "Indent with spaces.");
        let other = scratch.dir.join("other");
        let replies = vec![
            say("1"),
            bash(if cfg!(windows) { "pwd -W" } else { "pwd" }),
            say("2"),
            say("3"),
            say("4"),
            summary(),
            say("5"),
        ];
        let server = FakeServer::start(replies).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        let first = source.turn(1, &session, "First prompt.").await;
        source.end().await;

        let (mut forked, fork) =
            fork_into(&scratch, &server, &binary, &session, None, &other).await;
        forked.acp.set_option(2, &fork, "mode", "full").await;
        forked.turn(3, &fork, "Second prompt.").await;
        forked.end().await;
        let of_fork = requests(&server).split_off(1);
        let folder = other.to_str().unwrap().replace('\\', "/");
        // Claude Code's own note of the folder, the call's result.
        assert!(count(&of_fork[1], &folder) > count(&of_fork[0], &folder));
        assert_eq!(count(&of_fork[0], "First prompt."), 1);

        // The prompt cache holds the old file's text, so it stays until the next compaction.
        scratch.write("other/AGENTS.md", "Indent with dots.");
        let mut resumed = Cielr::start(&scratch, &server, &binary, None).await;
        resumed.acp.resume(4, &fork).await;
        resumed.turn(5, &fork, "Third prompt.").await;
        resumed.end().await;
        assert_share_their_prefix(&requests(&server)[1..]);

        // A rollback of the fork to the turn it inherited, whose instructions are the source's.
        let from = Some(turn_id(&first));
        let (mut rolled_back, id) =
            fork_into(&scratch, &server, &binary, &fork, from, &other).await;
        rolled_back.turn(6, &id, "Fourth prompt.").await;
        assert_last_holds(&server, &[("First prompt.", 1), ("Second prompt.", 0)]);
        rolled_back.end().await;

        let mut resumed = Cielr::start(&scratch, &server, &binary, None).await;
        resumed.acp.resume(7, &fork).await;
        resumed.turn(8, &fork, "/compact").await;
        resumed.end().await;
        let mut resumed = Cielr::start(&scratch, &server, &binary, None).await;
        resumed.acp.resume(9, &fork).await;
        resumed.turn(10, &fork, "Fifth prompt.").await;
        resumed.end().await;

        let instructions = requests(&server).into_iter().map(|request| {
            let system = request["system"].to_string();
            let (_, rest) = system.split_once("Indent with ").unwrap();
            assert!(!rest.contains("Indent with "), "{rest}");
            rest.split_once('.').unwrap().0.to_owned()
        });
        assert_eq!(
            instructions.collect::<Vec<_>>(),
            [
                "tabs", "spaces", "spaces", "spaces", "dots", "spaces", "dots"
            ]
        );
    });
}

#[test]
fn a_fork_into_a_missing_folder_fails_its_prompt_and_works_once_the_folder_is_there() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let server = FakeServer::start(vec![say("1"), say("2")]).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        source.turn(1, &session, "First prompt.").await;
        source.end().await;

        let gone = scratch.dir.join("gone");
        let (mut forked, fork) = fork_into(&scratch, &server, &binary, &session, None, &gone).await;
        let lines = forked.turn(2, &fork, "Second prompt.").await;
        let error = &lines.last().unwrap()["error"]["data"];
        assert_eq!(error["class"], "claude_unavailable", "{error}");
        assert_eq!(error["retryable"], false, "{error}");
        fs::create_dir(&gone).unwrap();
        forked.turn(3, &fork, "Third prompt.").await;
        assert_last_holds(&server, &[("First prompt.", 1), ("Second prompt.", 0)]);
        forked.end().await;
    });
}

#[test]
fn a_fork_takes_the_sources_model_and_rejections_and_starts_in_ask_mode() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let write = |id: &str, path: &str| {
            let input = json!({"path": path, "content": "hello\n"});
            call(&[(id, "write", input)])
        };
        let server = FakeServer::start(vec![write("toolu_1", "a.txt"), say("Hm.")]).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        let prompt = prompt_request(1, &session, "Write a.txt.");
        source.acp.send(&[prompt]).await;
        let asked = source.acp.next_where(asks_permission).await;
        let reject = permission_answer(&asked, "reject_once");
        source.acp.send(&[reject]).await;
        let first = source.acp.lines_until(answers(1)).await;
        let model = "claude-haiku-5-5";
        source.acp.set_option(2, &session, "model", model).await;
        source.acp.set_option(3, &session, "mode", "full").await;
        source.end().await;

        let mut earlier = Cielr::start(&scratch, &server, &binary, None).await;
        let (work, from) = (scratch.work(), Some(turn_id(&first)));
        let answer = earlier.acp.fork(&scratch, &session, &work, from).await;
        assert_eq!(setting(&answer, "model"), "claude-opus-5-5");
        earlier.end().await;

        let mut forked = Cielr::start(&scratch, &server, &binary, None).await;
        let answer = forked.acp.fork(&scratch, &session, &work, None).await;
        assert_eq!(setting(&answer, "model"), model);
        assert_eq!(setting(&answer, "mode"), "ask");
        let fork = answer["result"]["sessionId"].as_str().unwrap().to_owned();
        server.script(vec![
            write("toolu_2", "b.txt"),
            write("toolu_3", "c.txt"),
            write("toolu_4", "a.txt"),
            say("Done."),
        ]);
        let prompt = prompt_request(4, &fork, "Write all 3.");
        forked.acp.send(&[prompt]).await;
        for call in ["toolu_2", "toolu_4"] {
            let asked = forked.acp.next_where(asks_permission).await;
            assert_eq!(asked["params"]["toolCall"]["toolCallId"], call);
            let allow = permission_answer(&asked, "allow_always");
            forked.acp.send(&[allow]).await;
        }
        forked.acp.next_where(answers(4)).await;
        assert_eq!(requests(&server).pop().unwrap()["model"], model);
        forked.end().await;
    });
}

/// The end of a turn that Claude Code did not live to see is only in cielR's log. So is all of the
/// thread once the transcripts are gone.
#[test]
fn a_fork_holds_what_only_the_log_of_its_source_has() {
    with_claude(1, async |binary| {
        let scratch = Scratch::new();
        let sleep = bash("sleep 60");
        let server = FakeServer::start(vec![say("Teal."), sleep]).await;
        let mut source = Cielr::start(&scratch, &server, &binary, None).await;
        let session = source.acp.new_session(&scratch).await;
        source.acp.set_option(1, &session, "mode", "full").await;
        source.turn(2, &session, "Remember teal.").await;
        let prompt = prompt_request(3, &session, "Sleep.");
        source.acp.send(&[prompt]).await;
        let running = has_status("toolu_1", "in_progress");
        source.acp.lines_until(running).await;
        kill(source.process());
        source.acp.next_where(answers(3)).await;
        source.end().await;

        for lost in [false, true] {
            if lost {
                fs::remove_dir_all(scratch.dir.join("claude/projects")).unwrap();
            }
            server.script(vec![say("Yes.")]);
            let (mut forked, fork) = fork(&scratch, &server, &binary, &session, None).await;
            let lines = forked.turn(4, &fork, "In the fork.").await;
            assert_eq!(text(&lines), "Yes.");
            let texts = [("Remember teal.", 1), ("Sleep.", 1), ("sleep 60", 1)];
            assert_last_holds(&server, &texts);
            forked.end().await;
        }
    });
}
