//! The session log tests of `PLAN.md` phases 1 and 2. Each runs under its own time limit.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use serde_json::value::{RawValue, to_raw_value};

use super::fork::{ForkCopy, fork};
use super::history::{History, LogWriter};
use super::prune::{delete, prune, prune_if_due};
use super::record::*;
use super::{Error, Paths};
use crate::limits;

/// Runs `test` on its own thread and fails when it takes longer than `limit`.
fn within(limit: Duration, test: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let handle = thread::spawn(move || {
        test();
        let _ = done.send(());
    });
    match finished.recv_timeout(limit) {
        Ok(()) => handle.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(handle.join().unwrap_err())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("test ran longer than {limit:?}"),
    }
}

/// A cielR home folder of its own, removed when dropped.
struct TempHome(PathBuf);

impl TempHome {
    fn new() -> TempHome {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cielr-session-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        TempHome(dir)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for TempHome {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

/// The Responses route's result for an interrupted call.
fn interrupted(call: &ToolCall) -> Box<RawValue> {
    raw(json!({"type": "function_call_output", "call_id": call.call_id, "output": INTERRUPTED}))
}

fn raw(value: serde_json::Value) -> Box<RawValue> {
    to_raw_value(&value).unwrap()
}

fn header(id: &str) -> Header {
    Header {
        version: LOG_VERSION,
        session_id: id.to_owned(),
        cwd: "/work".to_owned(),
        route: "chatgpt".to_owned(),
        registration: Some("reg-1".to_owned()),
        parent: None,
    }
}

fn user(text: &str) -> Record {
    Record::User(raw(json!({"role": "user", "content": text})))
}

fn turn_end(id: &str) -> Record {
    Record::TurnEnd(TurnEnd {
        turn_id: id.to_owned(),
        claude: None,
    })
}

fn write_call(id: &str) -> Record {
    Record::ToolCall(ToolCall {
        call_id: id.to_owned(),
        name: "write".to_owned(),
        item: raw(json!({"type": "function_call", "call_id": id, "name": "write"})),
    })
}

/// A new locked session with `records` written and synced.
fn session(home: &Path, id: &str, records: Vec<Record>) -> (History, LogWriter) {
    let mut history = History::create(home, header(id), interrupted).unwrap();
    let mut writer = history.lock().unwrap();
    for record in records {
        writer.write(&history.push(record)).unwrap();
    }
    writer.sync().unwrap();
    (history, writer)
}

fn append_raw(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

/// The texts of the user messages and the ids of the turn ends, in order.
fn summary(history: &History) -> Vec<String> {
    history
        .entries()
        .iter()
        .filter_map(|entry| match &entry.record {
            Record::User(item) => {
                let value: serde_json::Value = serde_json::from_str(item.get()).unwrap();
                Some(value["content"].as_str().unwrap().to_owned())
            }
            Record::TurnEnd(end) => Some(format!("end {}", end.turn_id)),
            _ => None,
        })
        .collect()
}

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn partial_last_line_is_cut_before_the_next_append() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (history, writer) = session(&home, "s1", vec![user("one"), turn_end("t1")]);
        drop((history, writer));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, br#"{"seq":3,"user":{"role":"us"#);

        let mut history = History::load(&home, "s1", interrupted).unwrap();
        assert_eq!(summary(&history), ["one", "end t1"]);
        let mut writer = history.lock().unwrap();
        writer.write(&history.push(user("two"))).unwrap();
        drop(writer);

        let text = fs::read_to_string(&log).unwrap();
        assert!(text.ends_with('\n'));
        assert!(!text.contains(r#""role":"us""#));
        let history = History::load(&home, "s1", interrupted).unwrap();
        assert_eq!(summary(&history), ["one", "end t1", "two"]);
    });
}

#[test]
fn a_call_without_a_result_is_interrupted_and_never_run_again() {
    within(LIMIT, || {
        let home = TempHome::new();
        // cielR was killed right after the write ran: the call line is synced, no result.
        let (history, writer) = session(&home, "s1", vec![user("edit"), write_call("c1")]);
        drop((history, writer));

        let mut history = History::load(&home, "s1", interrupted).unwrap();
        let Some(Record::ToolResult(result)) = history.entries().last().map(|e| &e.record) else {
            panic!("the call has no result");
        };
        assert!(result.interrupted);
        assert_eq!(result.call_id, "c1");
        assert!(result.item.get().contains(INTERRUPTED));
        drop(history.lock().unwrap());

        // The made result is now in the log, so the next load makes no second one.
        let history = History::load(&home, "s1", interrupted).unwrap();
        let results: Vec<_> = history
            .entries()
            .iter()
            .filter(|e| matches!(&e.record, Record::ToolResult(r) if r.call_id == "c1"))
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(history.entries().len(), 3);
    });
}

#[test]
fn a_held_lock_fails_session_busy_after_3_s_and_leaves_the_log_untouched() {
    within(limits::SESSION_LOCK_WAIT + LIMIT, || {
        let home = TempHome::new();
        let (_history, _held) = session(&home, "s1", vec![user("one"), write_call("c1")]);
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, br#"{"seq":3,"#);
        let before = fs::read(&log).unwrap();

        let mut second = History::load(&home, "s1", interrupted).unwrap();
        let started = Instant::now();
        assert!(matches!(second.lock(), Err(Error::Busy)));
        let waited = started.elapsed();
        assert!(waited >= limits::SESSION_LOCK_WAIT, "waited {waited:?}");
        assert!(waited < limits::SESSION_LOCK_WAIT + Duration::from_secs(1));
        assert_eq!(fs::read(&log).unwrap(), before);
    });
}

#[test]
fn another_process_appending_since_load_is_read_again_under_the_lock() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (mut history, mut writer) = session(&home, "s1", vec![user("one")]);
        let mut stale = History::load(&home, "s1", interrupted).unwrap();
        writer.write(&history.push(user("two"))).unwrap();
        drop(writer);

        drop(stale.lock().unwrap());
        assert_eq!(summary(&stale), ["one", "two"]);
    });
}

#[test]
fn a_repeated_sequence_number_is_dropped() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (history, writer) = session(&home, "s1", vec![user("one")]);
        drop((history, writer));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(
            &log,
            b"{\"seq\":1,\"user\":{\"role\":\"user\",\"content\":\"again\"}}\n",
        );

        let history = History::load(&home, "s1", interrupted).unwrap();
        assert_eq!(summary(&history), ["one"]);
    });
}

#[test]
fn a_bad_line_before_the_last_fails_session_missing_naming_the_file() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (history, writer) = session(&home, "s1", vec![user("one")]);
        drop((history, writer));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, b"not json\n{\"seq\":3,\"user\":{}}\n");

        let Err(Error::Missing(message)) = History::load(&home, "s1", interrupted) else {
            panic!("a bad line loaded");
        };
        assert!(message.contains(&log.display().to_string()), "{message}");
    });
}

#[test]
fn provider_items_keep_their_bytes() {
    within(LIMIT, || {
        let home = TempHome::new();
        let item = r#"{"type":"reasoning", "encrypted_content":"xéy" ,"summary":[ ]}"#;
        let record = Record::Thinking(RawValue::from_string(item.to_owned()).unwrap());
        drop(session(&home, "s1", vec![record]));

        let history = History::load(&home, "s1", interrupted).unwrap();
        let Record::Thinking(loaded) = &history.entries()[0].record else {
            panic!("not a thinking item");
        };
        assert_eq!(loaded.get(), item);
    });
}

#[test]
fn a_compaction_starts_the_history_a_load_keeps() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![
            Record::Prefix(raw(json!({"instructions": "old"}))),
            user("before"),
            Record::Compaction(raw(json!({}))),
            Record::Prefix(raw(json!({"instructions": "new"}))),
            user("after"),
        ];
        let (history, writer) = session(&home, "s1", records);
        assert_eq!(summary(&history), ["after"]);
        drop((history, writer));

        let history = History::load(&home, "s1", interrupted).unwrap();
        assert_eq!(summary(&history), ["after"]);
        assert_eq!(history.prefix().unwrap().get(), r#"{"instructions":"new"}"#);
    });
}

#[test]
fn a_fork_of_a_running_source_stops_at_its_last_finished_turn() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![user("one"), turn_end("t1"), user("two"), write_call("c1")];
        // The source stays open and locked, in the middle of its second turn.
        let (_source, _writer) = session(&home, "src", records);
        append_raw(&Paths::new(&home, "src").unwrap().log(), br#"{"seq":5,"#);

        let mut fork_header = header("fk");
        fork_header.parent = Some("src".to_owned());
        let forked = fork(
            &home,
            "src",
            fork_header,
            None,
            ForkCopy::History,
            interrupted,
        )
        .unwrap();
        assert_eq!(summary(&forked), ["one", "end t1"]);
        assert_eq!(forked.header().parent.as_deref(), Some("src"));
    });
}

#[test]
fn a_fork_from_an_earlier_turn_stops_at_that_turn() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![user("one"), turn_end("t1"), user("two"), turn_end("t2")];
        drop(session(&home, "src", records));

        let forked = fork(
            &home,
            "src",
            header("fk"),
            Some("t1"),
            ForkCopy::History,
            interrupted,
        )
        .unwrap();
        assert_eq!(summary(&forked), ["one", "end t1"]);

        let gone = fork(
            &home,
            "src",
            header("fk2"),
            Some("t9"),
            ForkCopy::History,
            interrupted,
        );
        assert!(matches!(gone, Err(Error::Missing(_))));
        assert!(!Paths::new(&home, "fk2").unwrap().log().exists());
    });
}

#[test]
fn a_fork_of_a_fork_starts_from_an_inherited_turn() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![user("one"), turn_end("t1"), user("two"), turn_end("t2")];
        drop(session(&home, "src", records));
        let mut first = fork(
            &home,
            "src",
            header("f1"),
            None,
            ForkCopy::History,
            interrupted,
        )
        .unwrap();
        let mut writer = first.lock().unwrap();
        writer.write(&first.push(user("three"))).unwrap();
        writer.write(&first.push(turn_end("t3"))).unwrap();
        drop(writer);

        let second = fork(
            &home,
            "f1",
            header("f2"),
            Some("t1"),
            ForkCopy::History,
            interrupted,
        )
        .unwrap();
        assert_eq!(summary(&second), ["one", "end t1"]);
    });
}

#[test]
fn a_claude_fork_copies_only_turn_ends() {
    within(LIMIT, || {
        let home = TempHome::new();
        let end = Record::TurnEnd(TurnEnd {
            turn_id: "t1".to_owned(),
            claude: Some(ClaudeTurn {
                last_assistant_uuid: "a1".to_owned(),
                claude_session_id: "cc1".to_owned(),
            }),
        });
        drop(session(&home, "src", vec![user("one"), end]));

        let forked = fork(
            &home,
            "src",
            header("fk"),
            None,
            ForkCopy::TurnEnds,
            interrupted,
        )
        .unwrap();
        let [
            Entry {
                record: Record::TurnEnd(end),
                ..
            },
        ] = forked.entries()
        else {
            panic!("the fork holds more than the turn end");
        };
        assert_eq!(end.claude.as_ref().unwrap().claude_session_id, "cc1");
    });
}

#[test]
fn a_fork_hard_links_the_source_images() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (_source, mut writer) = session(&home, "src", vec![user("one"), turn_end("t1")]);
        let name = writer.write_blob(b"png bytes", "png").unwrap();

        let forked = fork(
            &home,
            "src",
            header("fk"),
            None,
            ForkCopy::History,
            interrupted,
        )
        .unwrap();
        let linked = forked.paths().blobs().join(&name);
        assert_eq!(fs::read(&linked).unwrap(), b"png bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let source = Paths::new(&home, "src").unwrap().blobs().join(&name);
            assert_eq!(
                fs::metadata(linked).unwrap().ino(),
                fs::metadata(source).unwrap().ino()
            );
        }
    });
}

#[cfg(unix)]
#[test]
fn session_files_have_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    within(LIMIT, || {
        let home = TempHome::new();
        let (_history, mut writer) = session(&home, "s1", vec![user("one")]);
        let blob = writer.write_blob(b"x", "png").unwrap();
        let paths = Paths::new(&home, "s1").unwrap();
        for file in [paths.log(), paths.lock(), paths.blobs().join(blob)] {
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", file.display());
        }
    });
}

/// Sets the modified time of a session's log.
fn age(home: &Path, id: &str, idle: Duration) {
    let log = Paths::new(home, id).unwrap().log();
    File::options()
        .write(true)
        .open(log)
        .unwrap()
        .set_modified(SystemTime::now() - idle)
        .unwrap();
}

#[test]
fn pruning_keeps_newer_and_locked_sessions() {
    within(LIMIT, || {
        let home = TempHome::new();
        let day = Duration::from_secs(24 * 60 * 60);
        let (_held, _held_writer) = session(&home, "held", vec![user("one")]);
        for (id, idle) in [
            ("old", limits::SESSION_MAX_IDLE + day),
            ("new", limits::SESSION_MAX_IDLE - day),
            ("held", limits::SESSION_MAX_IDLE + day),
        ] {
            if id != "held" {
                let (_history, mut writer) = session(&home, id, vec![user("one")]);
                writer.write_blob(b"x", "png").unwrap();
            }
            age(&home, id, idle);
        }

        let pruned = prune(&home, SystemTime::now()).unwrap();
        assert_eq!(pruned.deleted, ["old"]);
        assert_eq!(pruned.skipped, ["held"]);
        let old = Paths::new(&home, "old").unwrap();
        assert!(!old.log().exists() && !old.blobs().exists() && !old.lock().exists());
        assert!(Paths::new(&home, "new").unwrap().log().exists());
        assert!(Paths::new(&home, "held").unwrap().log().exists());
    });
}

#[test]
fn pruning_runs_at_most_once_a_day() {
    within(LIMIT, || {
        let home = TempHome::new();
        let now = SystemTime::now();
        assert!(prune_if_due(&home, now).unwrap().is_some());
        assert!(
            prune_if_due(&home, now + Duration::from_secs(60))
                .unwrap()
                .is_none()
        );
        let next_day = now + limits::SESSION_PRUNE_EVERY;
        assert!(prune_if_due(&home, next_day).unwrap().is_some());
    });
}

#[test]
fn delete_removes_one_session_now() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        drop(session(&home, "s2", vec![user("one")]));

        delete(&home, "s1").unwrap();
        assert!(!Paths::new(&home, "s1").unwrap().log().exists());
        assert!(Paths::new(&home, "s2").unwrap().log().exists());
        assert!(matches!(delete(&home, "s1"), Err(Error::Missing(_))));
        assert!(matches!(delete(&home, "../s2"), Err(Error::Missing(_))));
    });
}
