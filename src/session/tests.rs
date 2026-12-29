//! The session log tests of `PLAN.md` phases 1 and 2. Each runs under its own time limit.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use serde_json::value::{RawValue, to_raw_value};

use super::fork::{self, ForkCopy, source_compacted};
#[cfg(any(target_os = "linux", windows))]
use super::history::LogFile;
use super::history::{History, LogFormat, LogReader, LogWriter};
use super::list::{Cursor, list};
use super::prune::{delete, prune, prune_if_due};
use super::record::*;
use super::{Error, Paths};
#[cfg(target_os = "linux")]
use crate::cached;
use crate::limits::{self, LOG_ENTRIES_IN_VAIN};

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
pub struct TempHome(PathBuf);

impl TempHome {
    pub fn new() -> TempHome {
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

const FORMAT: &LogFormat = &LogFormat {
    valid_prefix: |_| true,
    valid_config: |_| true,
    interrupted,
};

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
        cache_session: None,
    }
}

fn user(text: &str) -> Record {
    Record::User(raw(json!({"role": "user", "content": text})))
}

fn image(file: &str) -> Record {
    let image = json!({"type": "input_image", "blob": file, "mime": "image/png"});
    Record::User(raw(json!({"role": "user", "content": [image]})))
}

fn turn_end(id: &str) -> Record {
    Record::TurnEnd(TurnEnd {
        turn_id: id.to_owned(),
        used: None,
        used_seq: None,
        at: None,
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
    let mut history = History::create(home, header(id), FORMAT).unwrap();
    let mut writer = history.lock().unwrap();
    for record in records {
        writer.append(&mut history, record).unwrap();
    }
    writer.sync().unwrap();
    (history, writer)
}

fn fork(
    home: &Path,
    source: &str,
    header: Header,
    turn: Option<&str>,
    copy: ForkCopy<'_>,
    format: &'static LogFormat,
) -> Result<History, Error> {
    fork::fork(home, source, header, turn, copy, format)
}

/// Loads a session both ways, with its request items in memory and in the log, checks that they hold
/// the same, and returns the first.
fn load(home: &Path, id: &str) -> Result<History, Error> {
    fn records<B: Body + Clone>(history: &History<B>) -> Vec<String> {
        let entries = history.entries().iter();
        let read = |entry: &Entry<B>| {
            let record = entry.record.clone();
            record.try_map(&mut |_, item| history.read(&item)).unwrap()
        };
        entries
            .map(|entry| format!("{} {:?}", entry.seq, read(entry)))
            .collect()
    }
    let in_memory = History::load(home, id, FORMAT);
    let in_log = History::<LogItem>::load(home, id, FORMAT);
    match (&in_memory, &in_log) {
        (Ok(in_memory), Ok(in_log)) => assert_eq!(records(in_memory), records(in_log)),
        (Err(in_memory), Err(in_log)) => {
            assert_eq!(format!("{in_memory:?}"), format!("{in_log:?}"));
        }
        _ => panic!("only one of the two loads failed"),
    }
    in_memory
}

/// The history of a native thread with `records`, for tests of what the engine reads from one.
pub fn history_of(records: Vec<Record>) -> (TempHome, History<LogItem>) {
    let home = TempHome::new();
    session(&home, "s1", records);
    let mut history = History::load(&home, "s1", FORMAT).unwrap();
    history.lock().unwrap();
    (home, history)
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
        drop(session(&home, "s1", vec![user("one"), turn_end("t1")]));
        let log = Paths::new(&home, "s1").unwrap().log();
        let whole = fs::read(&log).unwrap();
        // Longer than the next line, so a line written over it in place leaves its tail.
        let mut partial = br#"{"seq":3,"user":{"role":"us"#.to_vec();
        partial.resize(200, b'x');
        append_raw(&log, &partial);

        let mut history = load(&home, "s1").unwrap();
        assert_eq!(summary(&history), ["one", "end t1"]);
        let mut writer = history.lock().unwrap();
        writer.append(&mut history, user("two")).unwrap();
        drop(writer);

        let mut expected = whole;
        expected.extend_from_slice(&Line::encode(3, &mut user("two")).0);
        assert_eq!(fs::read(&log).unwrap(), expected);
    });
}

#[test]
fn a_call_without_a_result_is_interrupted_and_never_run_again() {
    within(LIMIT, || {
        let home = TempHome::new();
        // cielR was killed right after the write ran: the call line is synced, no result.
        let (history, writer) = session(&home, "s1", vec![user("edit"), write_call("c1")]);
        drop((history, writer));

        let mut history = load(&home, "s1").unwrap();
        let Some(Record::ToolResult(result)) = history.entries().last().map(|e| &e.record) else {
            panic!("the call has no result");
        };
        assert!(result.interrupted);
        assert_eq!(result.call_id, "c1");
        assert!(result.item.get().contains(INTERRUPTED));
        drop(history.lock().unwrap());
        let log = fs::read_to_string(Paths::new(&home, "s1").unwrap().log()).unwrap();
        let last: Entry = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        let Record::ToolResult(written) = last.record else {
            panic!("lock wrote no result");
        };
        assert!(written.interrupted && written.call_id == "c1");

        // The made result is now in the log, so the next load makes no second one.
        let history = load(&home, "s1").unwrap();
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
fn interrupted_results_keep_call_order_after_a_batch_and_a_reused_id() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (mut history, mut writer) = session(&home, "s1", Vec::new());
        let missing = [3, 107, 2000];
        let mut batch: Vec<_> = (0..4096).map(|id| write_call(&id.to_string())).collect();
        for id in (0..4096).rev().filter(|id| !missing.contains(id)) {
            batch.push(Record::ToolResult(ToolResult {
                call_id: id.to_string(),
                item: raw(json!({})),
                interrupted: false,
                failed: None,
                raw_output: None,
            }));
        }
        batch.push(write_call("100"));
        writer.append_all(&mut history, batch).unwrap();
        drop(writer);
        let loaded = load(&home, "s1").unwrap();
        let repaired: Vec<_> = loaded
            .entries()
            .iter()
            .filter_map(|entry| match &entry.record {
                Record::ToolResult(result) if result.interrupted => Some(result.call_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(repaired, ["3", "107", "2000", "100"]);
        assert!(!loaded.has_open_calls());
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

        let mut second = load(&home, "s1").unwrap();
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
        let mut stale = load(&home, "s1").unwrap();
        writer.append(&mut history, user("two")).unwrap();
        drop(writer);

        drop(stale.lock().unwrap());
        assert_eq!(summary(&stale), ["one", "two"]);
    });
}

#[test]
fn a_log_replaced_since_load_is_read_and_written_through_the_new_file() {
    within(LIMIT, || {
        let home = TempHome::new();
        // The copy has the time of the log, another time, and another text of the same length.
        for (id, same_time, second) in [
            ("s1", true, "two"),
            ("s2", false, "two"),
            ("s3", false, "six"),
        ] {
            drop(session(&home, id, vec![user("one"), user("two")]));
            let mut history = History::<LogItem>::load(&home, id, FORMAT).unwrap();
            let log = Paths::new(&home, id).unwrap().log();
            let copy = log.with_extension("copy");
            let bytes = fs::read_to_string(&log).unwrap().replace("two", second);
            fs::write(&copy, bytes).unwrap();
            let time = match same_time {
                true => fs::metadata(&log).unwrap().modified().unwrap(),
                false => SystemTime::now() + Duration::from_secs(1),
            };
            let file = OpenOptions::new().write(true).open(&copy).unwrap();
            file.set_modified(time).unwrap();
            drop(file);
            fs::rename(&copy, &log).unwrap();

            let mut writer = history.lock().unwrap();
            writer.append(&mut history, user("three")).unwrap();
            let read = |entry: &Entry<LogItem>| {
                let item = history.read(entry.record.item().unwrap()).unwrap();
                let value: serde_json::Value = serde_json::from_str(item.get()).unwrap();
                value["content"].as_str().unwrap().to_owned()
            };
            let texts: Vec<String> = history.entries().iter().map(read).collect();
            assert_eq!(texts, ["one", second, "three"], "{id}");
            drop(writer);
            assert_eq!(summary(&load(&home, id).unwrap()), texts, "{id}");
        }
    });
}

#[test]
fn an_item_changed_in_the_log_is_never_read() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(
            &home,
            "s1",
            vec![user("one"), user("two"), user("three")],
        ));
        let mut history = History::<LogItem>::load(&home, "s1", FORMAT).unwrap();
        let _writer = history.lock().unwrap();
        let log = Paths::new(&home, "s1").unwrap().log();
        let bytes = fs::read_to_string(&log).unwrap().replace("two", "six");
        fs::write(&log, bytes).unwrap();

        let entries = history.entries();
        let mut ahead = history.ahead(entries);
        for (entry, whole) in entries.iter().zip([true, false, true]) {
            let item = entry.record.item().unwrap();
            let slice = history.slice(item);
            assert_eq!(history.read(item).is_ok(), whole);
            assert_eq!(slice.read().is_ok(), whole);
            assert_eq!(ahead.item(item).is_ok(), whole);
        }
    });
}

/// Else the history would keep hashes that no review and no compaction can read.
#[test]
fn a_log_with_broken_line_hashes_does_not_load_and_ends_an_open_thread() {
    // The quote before the hashes, which leaves no JSON, or the first character of their base64.
    for (at, broken) in [(0, b'x'), (1, b'*')] {
        within(LIMIT, move || {
            let home = TempHome::new();
            let changed = Record::Changed(Changed {
                path: "/a".into(),
                state: ChangeState::Unseen {
                    before: Some(Lines::of("a\n").to_json()),
                },
            });
            drop(session(&home, "s1", vec![user("one"), changed]));
            let load = || History::<LogItem>::load(&home, "s1", FORMAT);
            let mut history = load().unwrap();
            let writer = history.lock().unwrap();
            let log = Paths::new(&home, "s1").unwrap().log();
            let mut bytes = fs::read(&log).unwrap();
            let key = br#""before":"#;
            let hashes = bytes.windows(key.len()).position(|part| part == key);
            bytes[hashes.unwrap() + key.len() + at] = broken;
            fs::write(&log, bytes).unwrap();
            assert!(history.read_again(writer).is_err());
            assert!(load().is_err());
        });
    }
}

/// Windows renames no folder with an open file in it.
#[test]
fn a_thread_without_a_prompt_holds_no_file_open() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        let new = History::<LogItem>::create(&home, header("s2"), FORMAT).unwrap();
        let loaded = History::<LogItem>::load(&home, "s1", FORMAT).unwrap();
        let (sessions, moved) = (home.join("sessions"), home.join("moved"));
        fs::rename(&sessions, &moved).unwrap();
        fs::rename(&moved, &sessions).unwrap();
        for mut history in [new, loaded] {
            history.lock().unwrap();
        }
    });
}

/// A backup or a virus scanner does that for moments.
#[cfg(windows)]
#[test]
fn a_read_waits_for_a_lock_of_another_program_on_the_log() {
    let home = TempHome::new();
    fs::create_dir_all(&*home).unwrap();
    let path = home.join("log");
    fs::write(&path, "a line").unwrap();
    let log = LogFile::open(path.clone()).unwrap();
    let other = File::open(&path).unwrap();
    let mut read = [0; 6];

    other.lock().unwrap();
    let error = log.read_exact_at(&mut read, 0).unwrap_err();
    assert_eq!(error.to_string(), "another program keeps it locked");

    let held = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        drop(other);
    });
    log.read_exact_at(&mut read, 0).unwrap();
    held.join().unwrap();
    assert_eq!(&read, b"a line");
}

#[cfg(windows)]
#[test]
fn a_resume_waits_for_a_program_that_has_the_log_for_itself() {
    use std::os::windows::fs::OpenOptionsExt;

    let home = TempHome::new();
    // The end of a long log is read first.
    let records = (0..2000).map(|index| user(&format!("message {index}")));
    drop(session(&home, "s1", records.collect()));
    let log = Paths::new(&home, "s1").unwrap().log();
    let locks = || {
        let file = File::open(&log).unwrap();
        file.lock().unwrap();
        file
    };
    let alone = || {
        OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&log)
            .unwrap()
    };
    for hold in [&locks as &dyn Fn() -> File, &alone] {
        let held_for_a_while = || {
            let file = hold();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                drop(file);
            })
        };
        let held = held_for_a_while();
        let mut history = History::<LogItem>::load(&home, "s1", FORMAT).unwrap();
        held.join().unwrap();
        assert_eq!(history.entries().len(), 2000);
        // As the first prompt after the resume does.
        let held = held_for_a_while();
        drop(history.lock().unwrap());
        held.join().unwrap();
    }
}

/// Memory pressure takes a log out of the page cache at any time, so also in the middle of a request.
#[cfg(target_os = "linux")]
#[test]
fn a_missing_piece_loads_all_that_a_request_goes_on_to_read() {
    use std::os::fd::AsRawFd;

    const STEP: usize = 256 * 1024;
    let home = TempHome::new();
    fs::create_dir_all(&*home).unwrap();
    let path = home.join("log");
    fs::write(&path, vec![b'x'; 9 * STEP]).unwrap();
    let file = File::open(&path).unwrap();
    file.sync_all().unwrap();
    let log = LogFile::open(path).unwrap();
    let evict = || {
        // SAFETY: the call takes no pointer.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    };
    let is_cached = |at: usize| cached::read_now(&file, &mut [0], at as u64);

    evict();
    if !is_cached(0).is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock) {
        // A file system that cannot tell, or one that keeps its files in memory.
        return;
    }
    for first in [true, false] {
        // Linux keeps a page that it still loads, as it may after the last look.
        let asked = (0..50).any(|_| {
            thread::sleep(Duration::from_millis(20));
            evict();
            log.read_ahead(&mut [0; 4096], 0, 9 * STEP, first).unwrap()
        });
        assert!(asked, "first: {first}");
        // A look at a missing page loads some that follow it, so each look is further to the front.
        let loaded = (1..9).rev().any(|step| {
            thread::sleep(Duration::from_millis(100));
            is_cached(step * STEP).is_ok()
        });
        assert!(loaded, "first: {first}");
    }
}

#[test]
fn an_environment_item_is_known_by_its_words_and_not_by_their_spelling() {
    let items = [
        (
            r#"{"role":"developer","content":[{"text":"<environment>\ncwd: /"}]}"#,
            true,
        ),
        (
            r#"{"role":"developer","content":[{"text":"\u003cenvironment>"}]}"#,
            true,
        ),
        (
            r#"{"role":"developer","content":[{"text":"x <environment>"}]}"#,
            false,
        ),
        (
            r#"{"role":"user","content":[{"text":"<environment> \"developer\""}]}"#,
            false,
        ),
    ];
    let records =
        items.map(|(item, _)| Record::User(RawValue::from_string(item.to_owned()).unwrap()));
    let (_home, history) = history_of(records.into());
    for (entry, (item, environment)) in history.entries().iter().zip(items) {
        assert_eq!(
            entry.record.item().unwrap().environment,
            environment,
            "{item}"
        );
    }
}

#[test]
fn resume_and_fork_reject_a_log_under_another_sessions_name() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "a", vec![turn_end("t1")]));
        let a = Paths::new(&home, "a").unwrap().log();
        let b = Paths::new(&home, "b").unwrap().log();
        let bytes = fs::read(&a).unwrap();
        fs::copy(&a, &b).unwrap();
        for result in [
            load(&home, "b"),
            fork(
                &home,
                "b",
                header("fk"),
                Some("t1"),
                ForkCopy::History,
                FORMAT,
            ),
        ] {
            assert!(
                matches!(result, Err(Error::Missing(message)) if message.contains(&b.display().to_string()))
            );
        }
        assert_eq!(fs::read(a).unwrap(), bytes);
        assert_eq!(fs::read(b).unwrap(), bytes);
        assert!(!Paths::new(&home, "fk").unwrap().log().exists());
    });
}

#[test]
fn only_seen_numbers_can_repeat_across_a_compaction() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "src", vec![user("one")]));
        let log = Paths::new(&home, "src").unwrap().log();
        for (seq, mut record) in [
            (3, compaction(vec![user("summary")])),
            (4, turn_end("t1")),
            (1, user("duplicate")),
            (3, user("another duplicate")),
        ] {
            append_raw(&log, &Line::encode(seq, &mut record).0);
        }
        assert_eq!(summary(&load(&home, "src").unwrap()), ["summary", "end t1"]);
        append_raw(&log, &Line::encode(2, &mut user("unseen")).0);
        let copy = |turn| fork(&home, "src", header("fk"), turn, ForkCopy::History, FORMAT);
        for result in [load(&home, "src"), copy(None), copy(Some("t1"))] {
            let Err(Error::Missing(message)) = result else {
                panic!("an unseen lower number was silently dropped");
            };
            assert!(
                message.contains("line 7 ") && message.contains(&log.display().to_string()),
                "{message}"
            );
        }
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

        let history = load(&home, "s1").unwrap();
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

        let Err(Error::Missing(message)) = load(&home, "s1") else {
            panic!("a bad line loaded");
        };
        assert!(message.contains(&log.display().to_string()), "{message}");
    });
}

#[test]
fn a_record_this_version_does_not_know_names_the_reason() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, b"{\"seq\":2,\"hologram\":{}}\n");
        let Err(Error::Missing(message)) = load(&home, "s1") else {
            panic!("an unknown record loaded");
        };
        assert!(
            message.ends_with("was written by a newer cielR"),
            "{message}"
        );
    });
}

#[test]
fn provider_items_keep_their_bytes() {
    within(LIMIT, || {
        let home = TempHome::new();
        let item = r#"{"type":"reasoning", "encrypted_content":"xéy" ,"summary":[ ]}"#;
        let record = Record::Thinking(RawValue::from_string(item.to_owned()).unwrap());
        // Loading drops a reasoning item that no answer follows.
        let answer = Record::Assistant(raw(json!({"type": "message"})));
        drop(session(&home, "s1", vec![record, answer]));

        let history = load(&home, "s1").unwrap();
        let Record::Thinking(loaded) = &history.entries()[0].record else {
            panic!("not a thinking item");
        };
        assert_eq!(loaded.get(), item);
    });
}

fn compaction(start: Vec<Record>) -> Record {
    Record::Compaction(Compaction {
        info: raw(json!({"id": "k1"})),
        start,
    })
}

#[test]
fn a_compaction_line_holds_the_whole_new_start() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![
            Record::Prefix(raw(json!({"instructions": "old"}))),
            user("before"),
            turn_end("t1"),
            compaction(vec![
                Record::Prefix(raw(json!({"instructions": "new"}))),
                user("summary"),
                user("kept"),
                Record::Held(Held {
                    blocks: vec![HeldBlock {
                        name: "mode".to_owned(),
                        hash: "h1".to_owned(),
                    }],
                }),
                Record::BackgroundExit(BackgroundExit {
                    command_id: "b1".to_owned(),
                    exit_code: Some(0),
                    reason: ExitReason::Exited,
                    told: false,
                }),
            ]),
        ];
        // Killed right after the compaction line.
        let (history, writer) = session(&home, "s1", records);
        assert_eq!(summary(&history), ["summary", "kept"]);
        drop((history, writer));

        let history = load(&home, "s1").unwrap();
        assert_eq!(summary(&history), ["summary", "kept"]);
        assert_eq!(history.prefix().unwrap().get(), r#"{"instructions":"new"}"#);
        let kinds: Vec<_> = history
            .entries()
            .iter()
            .map(|entry| match &entry.record {
                Record::Compaction(compaction) => {
                    assert!(compaction.start.is_empty());
                    "compaction"
                }
                Record::Held(_) => "held",
                Record::BackgroundExit(exit) => {
                    assert!(!exit.told);
                    "exit"
                }
                _ => "item",
            })
            .collect();
        assert_eq!(
            kinds,
            ["compaction", "item", "item", "item", "held", "exit"]
        );
    });
}

#[test]
fn a_kill_while_the_compaction_line_is_written_keeps_the_old_history() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (history, writer) = session(&home, "s1", vec![user("one"), turn_end("t1")]);
        drop((history, writer));
        let line = Line::encode(3, &mut compaction(vec![user("summary")]));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, &line.0[..line.0.len() - 2]);

        let history = load(&home, "s1").unwrap();
        assert_eq!(summary(&history), ["one", "end t1"]);
    });
}

#[test]
fn a_malformed_record_fails_on_either_side_of_a_compaction() {
    within(LIMIT, || {
        let home = TempHome::new();
        for (id, before) in [("before", true), ("after", false)] {
            drop(session(&home, id, vec![]));
            let log = Paths::new(&home, id).unwrap().log();
            let bad = |seq| format!(r#"{{"seq":{seq},"tool_call":{{}}}}"#) + "\n";
            let compact = |seq| Line::encode(seq, &mut compaction(vec![user("summary")])).0;
            if before {
                append_raw(&log, bad(1).as_bytes());
                append_raw(&log, &compact(2));
            } else {
                append_raw(&log, &compact(1));
                append_raw(&log, bad(2).as_bytes());
            }
            let Err(Error::Missing(message)) = load(&home, id) else {
                panic!("malformed call loaded");
            };
            assert!(
                message.contains(if before { "line 2 " } else { "line 3 " }),
                "{message}"
            );
        }
    });
}

/// Loading looks for the compaction from the log's end, in pieces.
#[test]
fn load_finds_the_last_compaction_wherever_a_piece_starts() {
    within(LIMIT, || {
        let home = TempHome::new();
        let piece = 64 * 1024;
        let records = |after: usize| {
            vec![
                user("one"),
                compaction(vec![user("first")]),
                user("two"),
                // Longer than the first pieces together.
                compaction(vec![user(&"s".repeat(5 * piece))]),
                user(&"a".repeat(after)),
            ]
        };
        // The compaction starts right before, at and right after the start of the third piece.
        let lines = records(0).into_iter().zip(1..).skip(3);
        let kept: usize = lines
            .map(|(mut record, seq)| Line::encode(seq, &mut record).0.len())
            .sum();
        let third = (1 + 2 + 4) * piece - kept;
        for (index, after) in [0, piece, third - 1, third, third + 1]
            .into_iter()
            .enumerate()
        {
            let id = format!("s{index}");
            drop(session(&home, &id, records(after)));

            let history = History::load(&home, &id, FORMAT).unwrap();
            let sizes: Vec<usize> = summary(&history).iter().map(String::len).collect();
            assert_eq!(sizes, [5 * piece, after]);
        }
    });
}

#[test]
fn a_compaction_line_with_a_repeated_number_is_dropped() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![user("one"), compaction(vec![user("first")]), user("two")];
        drop(session(&home, "s1", records));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(
            &log,
            &Line::encode(3, &mut compaction(vec![user("second")])).0,
        );
        append_raw(&log, &Line::encode(4, &mut user("three")).0);

        let history = History::load(&home, "s1", FORMAT).unwrap();
        assert_eq!(summary(&history), ["first", "two", "three"]);
    });
}

#[test]
fn a_bad_line_before_the_last_compaction_fails_the_load() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, b"{\"seq\":2,\"user\":{\"role\":}\n");
        append_raw(
            &log,
            &Line::encode(3, &mut compaction(vec![user("summary")])).0,
        );

        assert!(matches!(
            load(&home, "s1"),
            Err(Error::Missing(message)) if message.contains("line 3 ")
        ));
    });
}

#[test]
fn a_line_whose_kind_has_an_escape_fails_the_load() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, b"{\"seq\":2,\"\\u0075ser\":{\"role\":\"user\"}}\n");
        assert!(matches!(
            load(&home, "s1"),
            Err(Error::Missing(message)) if message.contains("line 3 ")
        ));
    });
}

#[test]
fn a_long_history_ends_at_a_later_compaction_that_counts() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", Vec::new()));
        let log = Paths::new(&home, "s1").unwrap().log();
        let line = |seq: usize, mut record: Record| Line::encode(seq as u64, &mut record).0;
        let old = (1..=LOG_ENTRIES_IN_VAIN + 10).flat_map(|seq| line(seq, user("old")));
        let many = [fs::read(&log).unwrap(), old.collect()].concat();
        let next = LOG_ENTRIES_IN_VAIN + 11;
        let compacts = |seq: usize, text: &str| line(seq, compaction(vec![user(text)]));
        let last = compacts(next, "last");
        let cases = [
            (vec![compacts(next, "new")], vec!["new"]),
            (
                vec![
                    compacts(next, "new"),
                    line(next + 1, user("more")),
                    compacts(next + 2, "newer"),
                ],
                vec!["newer"],
            ),
            (
                vec![
                    compacts(next, "new"),
                    line(next + 1, user("more")),
                    compacts(3, "no new number"),
                ],
                vec!["new", "more"],
            ),
            (vec![compacts(next, "new"), last.clone()], vec!["new"]),
            (
                vec![compacts(3, "no new number")],
                vec!["old"; LOG_ENTRIES_IN_VAIN + 10],
            ),
            (
                vec![last[..last.len() - 1].to_vec()],
                vec!["old"; LOG_ENTRIES_IN_VAIN + 10],
            ),
        ];
        for (lines, left) in cases {
            fs::write(&log, [many.clone(), lines.concat()].concat()).unwrap();
            assert_eq!(summary(&load(&home, "s1").unwrap()), left);
        }
    });
}

#[test]
fn the_last_compaction_is_found_wherever_it_is_in_the_pieces_read() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", Vec::new()));
        let paths = Paths::new(&home, "s1").unwrap();
        let header = fs::read(paths.log()).unwrap();
        let first = header.len() as u64;
        let line = |record: Record| Line::encode(1, &mut { record }).0;
        let old = [
            line(compaction(Vec::new())),
            line(user(&"x".repeat(70_000))),
        ]
        .concat();
        let short = line(user("\"compaction\":")).repeat(70);
        // The compaction starts near where the first piece from the end starts, and near where the
        // 2nd piece of the part before does.
        for from_end in (65_530..65_580).chain(131_070..131_145) {
            let compaction = line(compaction(Vec::new()));
            let rest = from_end - compaction.len() - short.len() - line(user("")).len();
            let after = [short.clone(), line(user(&"y".repeat(rest)))].concat();
            let log = [&header, &old, &compaction, &after]
                .map(Vec::as_slice)
                .concat();
            fs::write(paths.log(), &log).unwrap();
            let (mut reader, _) = LogReader::open(&paths).unwrap();
            let found = reader.last_compaction(first).unwrap();
            assert_eq!(found, Some((log.len() - from_end) as u64), "{from_end}");
        }
    });
}

#[test]
fn a_failed_write_leaves_memory_and_the_log_as_they_were() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (mut history, mut writer) = session(&home, "s1", vec![user("one")]);
        let log = Paths::new(&home, "s1").unwrap().log();
        let before = fs::read(&log).unwrap();
        // Torn after more bytes than the next line has, so a line written over it in place
        // leaves its tail.
        let failed = compaction(vec![user(&"summary ".repeat(30))]);
        assert!(writer.append_torn(&mut history, vec![failed], 150).is_err());
        assert_eq!(fs::read(&log).unwrap(), before);
        assert_eq!(summary(&history), ["one"]);

        let mut batch = Vec::new();
        for text in ["two", "three"] {
            batch.push(user(text));
            batch.push(Record::Held(Held { blocks: Vec::new() }));
            batch.push(Record::Asked(Asked {
                typed: Some(text.into()),
                ..Asked::default()
            }));
        }
        batch.push(Record::Assistant(raw(json!({"text":"answer"}))));
        let mut written = 0;
        for (seq, mut record) in (2..).zip(batch.clone()) {
            assert!(
                writer
                    .append_torn(&mut history, batch.clone(), written + 5)
                    .is_err()
            );
            assert_eq!(fs::read(&log).unwrap(), before);
            assert_eq!(history.entries().len(), 1);
            written += Line::encode(seq, &mut record).0.len();
        }

        writer.append(&mut history, user("three")).unwrap();
        drop(writer);
        let mut expected = before;
        expected.extend_from_slice(&Line::encode(2, &mut user("three")).0);
        assert_eq!(fs::read(&log).unwrap(), expected);
        let loaded = load(&home, "s1").unwrap();
        assert_eq!(summary(&history), ["one", "three"]);
        assert_eq!(summary(&loaded), summary(&history));
    });
}

#[test]
fn a_torn_turn_end_is_retried_before_a_later_turn_can_enter_its_fork() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (mut history, mut writer) = session(&home, "src", vec![user("one")]);
        assert!(
            writer
                .append_torn(&mut history, vec![turn_end("t1")], 5)
                .is_err()
        );
        writer.append(&mut history, user("two")).unwrap();
        for (id, turn) in [("head", None), ("named", Some("t1"))] {
            let forked = fork(&home, "src", header(id), turn, ForkCopy::History, FORMAT).unwrap();
            assert_eq!(summary(&forked), ["one", "end t1"]);
        }
        assert_eq!(
            summary(&load(&home, "src").unwrap()),
            ["one", "end t1", "two"]
        );
    });
}

#[test]
fn a_failed_sync_refuses_appends_also_after_the_log_was_read_again() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (mut history, mut writer) = session(&home, "s1", vec![user("one")]);
        writer.fail_next_sync();
        assert!(writer.sync().is_err());

        let mut writer = history.read_again(writer).unwrap();
        let log = Paths::new(&home, "s1").unwrap().log();
        let before = fs::read(&log).unwrap();
        assert!(writer.append(&mut history, user("two")).is_err());
        assert_eq!(fs::read(&log).unwrap(), before);
    });
}

#[test]
fn what_something_else_adds_to_an_open_log_is_cut_off() {
    within(LIMIT, || {
        let long = format!("{}\n", "junk ".repeat(2000));
        for (added, read_again) in [
            ("\n", false),
            ("no whole line", false),
            (&long, false),
            (&long, true),
        ] {
            let home = TempHome::new();
            let (mut history, mut writer) = session(&home, "s1", vec![user("one")]);
            let log = Paths::new(&home, "s1").unwrap().log();
            let mut expected = fs::read(&log).unwrap();
            append_raw(&log, added.as_bytes());
            if read_again {
                writer = history.read_again(writer).unwrap();
                assert_eq!(fs::read(&log).unwrap(), expected);
            }

            writer.append(&mut history, user("two")).unwrap();
            drop(writer);
            expected.extend_from_slice(&Line::encode(2, &mut user("two")).0);
            assert_eq!(fs::read(&log).unwrap(), expected);
            assert_eq!(summary(&load(&home, "s1").unwrap()), ["one", "two"]);
        }
    });
}

#[test]
fn nothing_is_written_to_a_log_whose_lines_something_else_cut_or_made_longer() {
    within(LIMIT, || {
        let home = TempHome::new();
        let edits: [fn(&str) -> String; 2] = [
            |log| log[..log.len() - 5].to_owned(),
            |log| log.replace("one", "one, and more"),
        ];
        for (id, edit) in ["s1", "s2"].into_iter().zip(edits) {
            let (mut history, mut writer) = session(&home, id, vec![user("one"), user("two")]);
            let log = Paths::new(&home, id).unwrap().log();
            let edited = edit(&fs::read_to_string(&log).unwrap());
            fs::write(&log, &edited).unwrap();

            let failed = writer.append(&mut history, user("three")).unwrap_err();
            assert!(failed.to_string().contains("resume the thread"), "{failed}");
            assert_eq!(fs::read_to_string(&log).unwrap(), edited);
            assert_eq!(summary(&history), ["one", "two"]);

            let mut writer = history.read_again(writer).unwrap();
            writer.append(&mut history, user("three")).unwrap();
            drop(writer);
            assert_eq!(summary(&load(&home, id).unwrap()), summary(&history));
        }
    });
}

#[test]
fn a_line_too_long_for_an_item_is_neither_written_nor_loaded() {
    within(LIMIT * 4, || {
        let home = TempHome::new();
        let (mut history, mut writer) = session(&home, "s1", vec![user("one")]);
        let long = "a".repeat(limits::LOG_LINE_MAX_BYTES);
        let failed = writer.append(&mut history, user(&long)).unwrap_err();
        assert!(failed.to_string().contains("too long"), "{failed}");
        writer.append(&mut history, user("two")).unwrap();
        drop(writer);
        assert_eq!(summary(&load(&home, "s1").unwrap()), ["one", "two"]);

        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, &Line::encode(3, &mut user(&long)).0);
        let Err(Error::Missing(message)) = load(&home, "s1") else {
            panic!("a line that is too long loaded");
        };
        assert!(message.contains("too long"), "{message}");
    });
}

#[test]
fn a_log_of_another_format_version_fails_session_missing() {
    within(LIMIT, || {
        let home = TempHome::new();
        let mut newer = header("s1");
        newer.version = LOG_VERSION + 1;
        drop(<History>::create(&home, newer, FORMAT).unwrap());

        let Err(Error::Missing(message)) = load(&home, "s1") else {
            panic!("a log of another version loaded");
        };
        assert!(message.contains("version"), "{message}");
    });
}

#[test]
fn a_stale_resume_never_cuts_lines_another_process_wrote() {
    // The second line ends far behind the first read that looks for its end.
    for theirs in ["from C".to_owned(), "C".repeat(3000)] {
        a_stale_resume_keeps(theirs);
    }
}

fn a_stale_resume_keeps(theirs: String) {
    within(LIMIT, move || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        // A partial line exactly as long as the line the other process writes next.
        let next = Line::encode(2, &mut user(&theirs));
        let log = Paths::new(&home, "s1").unwrap().log();
        append_raw(&log, &vec![b'x'; next.0.len()]);
        let mut stale = load(&home, "s1").unwrap();

        let mut other = load(&home, "s1").unwrap();
        let mut writer = other.lock().unwrap();
        writer.append(&mut other, user(&theirs)).unwrap();
        drop(writer);

        let mut writer = stale.lock().unwrap();
        writer.append(&mut stale, user("from B")).unwrap();
        drop(writer);
        let history = load(&home, "s1").unwrap();
        assert_eq!(summary(&history), ["one", theirs.as_str(), "from B"]);
    });
}

#[test]
fn memory_holds_the_bytes_the_log_does() {
    within(LIMIT, || {
        let home = TempHome::new();
        let item = RawValue::from_string("{\"a\":\r\n1}".to_owned()).unwrap();
        let (history, writer) = session(&home, "s1", vec![Record::Prefix(item.clone())]);
        drop(writer);

        let loaded = load(&home, "s1").unwrap();
        assert_eq!(
            history.prefix().unwrap().get(),
            loaded.prefix().unwrap().get()
        );
        assert_eq!(loaded.prefix().unwrap().get(), "{\"a\":  1}");

        // A native thread's first request reads it right after the append.
        let mut native = History::<LogItem>::create(&home, header("s2"), FORMAT).unwrap();
        let mut writer = native.lock().unwrap();
        writer.append(&mut native, Record::Prefix(item)).unwrap();
        assert_eq!(native.read_prefix().unwrap().unwrap().get(), "{\"a\":  1}");
    });
}

#[test]
fn a_log_that_cannot_be_read_fails_session_missing_naming_the_file() {
    within(LIMIT, || {
        let home = TempHome::new();
        let log = Paths::new(&home, "s1").unwrap().log();
        // A folder where the log should be: it opens, or not, but never reads.
        fs::create_dir_all(&log).unwrap();

        let Err(Error::Missing(message)) = load(&home, "s1") else {
            panic!("an unreadable log loaded");
        };
        assert!(message.contains(&log.display().to_string()), "{message}");
        let forked = fork(&home, "s1", header("fk"), None, ForkCopy::History, FORMAT);
        assert!(matches!(forked, Err(Error::Missing(_))));
    });
}

#[test]
fn a_fork_whose_images_cannot_be_linked_fails_session_missing() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "src", vec![image("odd"), turn_end("t1")]));
        let odd = Paths::new(&home, "src").unwrap().blobs().join("odd");
        // A folder neither links nor copies as a file.
        fs::create_dir_all(&odd).unwrap();

        let forked = fork(&home, "src", header("fk"), None, ForkCopy::History, FORMAT);
        let Err(Error::Missing(message)) = forked else {
            panic!("the fork did not fail session_missing");
        };
        assert!(message.contains(&odd.display().to_string()), "{message}");
        let fk = Paths::new(&home, "fk").unwrap();
        assert!(!fk.log().exists() && !fk.blobs().exists());
    });
}

#[test]
fn the_first_prompt_of_a_fork_does_not_read_its_log_again() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "src", vec![user("one"), turn_end("t1")]));
        let copy = ForkCopy::History;
        let forked = fork(&home, "src", header("fk"), None, copy, FORMAT).unwrap();
        let mut forked = fork::finish(&home, forked, Ok(vec![user("own")])).unwrap();
        let read = forked.entries().as_ptr();
        let mut writer = forked.lock().unwrap();
        assert_eq!(forked.entries().as_ptr(), read, "it made new entries");
        writer.append(&mut forked, user("two")).unwrap();
        drop(writer);

        let mut stale = load(&home, "fk").unwrap();
        assert_eq!(summary(&stale), ["one", "end t1", "own", "two"]);
        // What something else wrote since is still read.
        let mut writer = forked.lock().unwrap();
        writer.append(&mut forked, user("three")).unwrap();
        drop(writer);
        drop(stale.lock().unwrap());
        assert_eq!(summary(&stale), ["one", "end t1", "own", "two", "three"]);
    });
}

#[test]
fn a_fork_that_fails_to_load_leaves_no_files() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (history, mut writer) = session(&home, "src", vec![user("one")]);
        writer.write_blob(b"x", "png").unwrap();
        drop((history, writer));
        let log = Paths::new(&home, "src").unwrap().log();
        // The source no longer needs the newer record, but a fork before compaction does.
        append_raw(&log, b"{\"seq\":2,\"hologram\":{}}\n");
        append_raw(&log, &Line::encode(3, &mut turn_end("t1")).0);
        append_raw(
            &log,
            &Line::encode(4, &mut compaction(vec![user("summary")])).0,
        );
        assert!(load(&home, "src").is_ok());

        let forked = fork(
            &home,
            "src",
            header("fk"),
            Some("t1"),
            ForkCopy::History,
            FORMAT,
        );
        assert!(matches!(forked, Err(Error::Missing(_))));
        let fk = Paths::new(&home, "fk").unwrap();
        assert!(!fk.log().exists() && !fk.blobs().exists());
    });
}

#[test]
fn load_marks_the_session_used() {
    within(LIMIT, || {
        let home = TempHome::new();
        drop(session(&home, "s1", vec![user("one")]));
        age(
            &home,
            "s1",
            limits::SESSION_MAX_IDLE + Duration::from_secs(60),
        );

        drop(load(&home, "s1").unwrap());
        let log = Paths::new(&home, "s1").unwrap().log();
        let modified = fs::metadata(log).unwrap().modified().unwrap();
        let idle = SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        assert!(idle < Duration::from_secs(60), "idle for {idle:?}");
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
        let forked = fork(&home, "src", fork_header, None, ForkCopy::History, FORMAT).unwrap();
        assert_eq!(summary(&forked), ["one", "end t1"]);
        assert_eq!(forked.header().parent.as_deref(), Some("src"));
    });
}

#[test]
fn a_fork_of_the_whole_thread_has_the_settings_picked_after_its_last_turn() {
    within(LIMIT, || {
        let home = TempHome::new();
        let config = |model: &str| Record::Config(raw(json!({"model": model})));
        let records = vec![
            user("one"),
            turn_end("t1"),
            config("earlier"),
            user("two"),
            turn_end("t2"),
            config("picked"),
            user("three"),
        ];
        let (_source, _writer) = session(&home, "src", records);
        let models = |id: &str, turn: Option<&str>| {
            let copy = ForkCopy::History;
            let forked = fork(&home, "src", header(id), turn, copy, FORMAT).unwrap();
            let entries = forked.entries().iter();
            let bodies = entries.filter_map(|entry| match &entry.record {
                Record::Config(body) => Some(body.get().to_owned()),
                _ => None,
            });
            (summary(&forked), bodies.collect::<Vec<_>>())
        };
        let (earlier, picked) = (r#"{"model":"earlier"}"#, r#"{"model":"picked"}"#);
        let (texts, configs) = models("fk1", None);
        assert_eq!(texts, ["one", "end t1", "two", "end t2"]);
        assert_eq!(configs, [earlier, picked]);
        assert_eq!(models("fk2", Some("t2")).1, [earlier]);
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
            FORMAT,
        )
        .unwrap();
        assert_eq!(summary(&forked), ["one", "end t1"]);

        let gone = fork(
            &home,
            "src",
            header("fk2"),
            Some("t9"),
            ForkCopy::History,
            FORMAT,
        );
        assert!(matches!(gone, Err(Error::NoTurn(_))));
        assert!(!Paths::new(&home, "fk2").unwrap().log().exists());
    });
}

#[test]
fn a_fork_of_a_fork_starts_from_an_inherited_turn() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![user("one"), turn_end("t1"), user("two"), turn_end("t2")];
        drop(session(&home, "src", records));
        let mut first = fork(&home, "src", header("f1"), None, ForkCopy::History, FORMAT).unwrap();
        let mut writer = first.lock().unwrap();
        writer.append(&mut first, user("three")).unwrap();
        writer.append(&mut first, turn_end("t3")).unwrap();
        drop(writer);

        let second = fork(
            &home,
            "f1",
            header("f2"),
            Some("t1"),
            ForkCopy::History,
            FORMAT,
        )
        .unwrap();
        assert_eq!(summary(&second), ["one", "end t1"]);
    });
}

#[test]
fn a_claude_fork_hands_the_settings_after_its_turn_to_the_engine() {
    within(LIMIT, || {
        let home = TempHome::new();
        let config = |text: &str| Record::Config(to_raw_value(text).unwrap());
        let records = vec![
            config("before"),
            user("one"),
            claude_end("t1", "a1"),
            config("between"),
            user("two"),
            claude_end("t2", "a2"),
            config("after"),
            user("three"),
        ];
        drop(session(&home, "src", records));
        let claude_fork = |id: &str, turn: Option<&str>| {
            let mut later = Vec::new();
            let copy = ForkCopy::SinceCompaction(&mut later);
            let forked = fork(&home, "src", header(id), turn, copy, FORMAT).unwrap();
            let configs = forked.entries().iter();
            let configs = configs.filter(|entry| matches!(entry.record, Record::Config(_)));
            assert_eq!(configs.count(), 1 + usize::from(turn.is_none()));
            let later: Vec<String> = later.iter().map(|body| body.get().to_owned()).collect();
            (summary(&forked), later)
        };
        let (held, later) = claude_fork("f1", Some("t1"));
        assert_eq!(held, ["one", "end t1"]);
        assert_eq!(later, [r#""between""#, r#""after""#]);
        let (held, later) = claude_fork("f2", None);
        assert_eq!(held, ["one", "end t1", "two", "end t2"]);
        assert_eq!(later, [r#""after""#]);
    });
}

fn claude_end(turn: &str, uuid: &str) -> Record {
    Record::TurnEnd(TurnEnd {
        turn_id: turn.to_owned(),
        used: None,
        used_seq: None,
        at: None,
        claude: Some(ClaudeTurn {
            resume_at: uuid.to_owned(),
            claude_session_id: "cc1".to_owned(),
        }),
    })
}

#[test]
fn a_claude_fork_cannot_start_before_a_compaction() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![
            user("one"),
            claude_end("t1", "a1"),
            compaction(Vec::new()),
            user("two"),
            claude_end("t2", "a2"),
        ];
        drop(session(&home, "src", records));
        let claude_fork = |source: &str, id: &str, turn: Option<&str>| {
            fork(
                &home,
                source,
                header(id),
                turn,
                ForkCopy::SinceCompaction(&mut Vec::new()),
                FORMAT,
            )
        };

        assert!(matches!(
            claude_fork("src", "f0", Some("t1")),
            Err(Error::NoTurn(_))
        ));
        assert!(!Paths::new(&home, "f0").unwrap().log().exists());

        // The fork keeps the compaction, so a fork of it cannot start before it either.
        let first = claude_fork("src", "f1", None).unwrap();
        let kinds: Vec<_> = first
            .entries()
            .iter()
            .map(|entry| matches!(entry.record, Record::Compaction(_)))
            .collect();
        assert_eq!(kinds, [true, false, false]);
        assert!(matches!(
            claude_fork("f1", "f2", Some("t1")),
            Err(Error::NoTurn(_))
        ));
        let second = claude_fork("f1", "f3", Some("t2")).unwrap();
        assert_eq!(summary(&second), ["two", "end t2"]);
    });
}

#[test]
fn a_fork_sees_a_compaction_of_any_thread_it_came_from_after_the_last_turn_they_share() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![
            user("one"),
            claude_end("t1", "a1"),
            compaction(Vec::new()),
            user("two"),
            claude_end("t2", "a2"),
        ];
        let (mut source, mut writer) = session(&home, "src", records);
        let claude_fork = |source: &str, id: &str| {
            let header = Header {
                parent: Some(source.to_owned()),
                ..header(id)
            };
            let copy = ForkCopy::SinceCompaction(&mut Vec::new());
            fork(&home, source, header, None, copy, FORMAT).unwrap()
        };
        let mut first = claude_fork("src", "f1");
        let own = vec![user("three"), claude_end("t3", "a3")];
        first.lock().unwrap().append_all(&mut first, own).unwrap();
        let second = claude_fork("f1", "f2");
        assert!(!source_compacted(&home, &first) && !source_compacted(&home, &second));

        writer.append(&mut source, user("later")).unwrap();
        writer.append(&mut source, claude_end("t4", "a4")).unwrap();
        writer.append(&mut source, compaction(Vec::new())).unwrap();
        assert!(source_compacted(&home, &first) && source_compacted(&home, &second));
        assert!(!source_compacted(&home, &source));
    });
}

#[test]
fn a_claude_fork_fails_when_a_compaction_follows_the_last_finished_turn() {
    within(LIMIT, || {
        let home = TempHome::new();
        // The source compacted mid-turn, and the turn has not ended.
        let records = vec![
            user("one"),
            claude_end("t1", "a1"),
            user("two"),
            compaction(Vec::new()),
        ];
        drop(session(&home, "src", records));

        let forked = fork(
            &home,
            "src",
            header("fk"),
            None,
            ForkCopy::SinceCompaction(&mut Vec::new()),
            FORMAT,
        );
        assert!(matches!(forked, Err(Error::NoTurn(_))));
        assert!(!Paths::new(&home, "fk").unwrap().log().exists());
    });
}

#[test]
fn a_fork_links_the_source_images_and_numbers_new_ones_after_them() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![image("1.png"), turn_end("t1")];
        let (_source, mut writer) = session(&home, "src", records);
        let name = writer.write_blob(b"png bytes", "png").unwrap();

        let mut forked = fork(&home, "src", header("fk"), None, ForkCopy::History, FORMAT).unwrap();
        let linked = forked.paths().blobs().join(&name);
        assert_eq!(fs::read(&linked).unwrap(), b"png bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let source = Paths::new(&home, "src").unwrap().blobs().join(&name);
            assert_eq!(
                fs::metadata(&linked).unwrap().ino(),
                fs::metadata(source).unwrap().ino()
            );
        }

        let mut writer = forked.lock().unwrap();
        let own = writer.write_blob(b"fork bytes", "png").unwrap();
        assert_ne!(own, name);
        assert_eq!(fs::read(&linked).unwrap(), b"png bytes");
    });
}

#[test]
fn images_that_cannot_all_be_stored_leave_no_file() {
    within(LIMIT, || {
        let home = TempHome::new();
        let (history, writer) = session(&home, "s1", vec![user("one")]);
        let images = [(b"a".as_slice(), "png"), (b"b", "no/type")];
        assert!(writer.images().store(images.into_iter()).is_err());
        let blobs = history.paths().blobs();
        assert_eq!(fs::read_dir(blobs).unwrap().count(), 0);
    });
}

#[test]
fn a_fork_links_only_the_images_its_history_names() {
    within(LIMIT, || {
        let home = TempHome::new();
        let records = vec![
            image("1.png"),
            turn_end("t1"),
            compaction(vec![user("summary")]),
            image("2.png"),
            turn_end("t2"),
            image("3.png"),
            user(r#"A text with "blob":"4.png" in it."#),
        ];
        let (_source, mut writer) = session(&home, "src", records);
        for _ in 1..=5 {
            writer.write_blob(b"png bytes", "png").unwrap();
        }
        let images = |id: &str, turn| {
            let (from, to) = ("src", header(id));
            let forked = fork(&home, from, to, turn, ForkCopy::History, FORMAT).unwrap();
            let files = fs::read_dir(forked.paths().blobs()).unwrap();
            let mut names: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
            names.sort();
            names
        };
        assert_eq!(images("first", Some("t1")), ["1.png"]);
        // A fork of the fork may go back past the compaction.
        assert_eq!(images("last", None), ["1.png", "2.png"]);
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
        // An id that leaves the sessions folder names no session, even when a file matches it.
        let outside = home.join("s2.jsonl");
        fs::write(&outside, b"x").unwrap();
        assert!(matches!(delete(&home, "../s2"), Err(Error::Missing(_))));
        assert!(outside.exists());
    });
}

#[test]
fn delete_of_a_held_session_fails_session_busy_and_keeps_its_files() {
    within(limits::SESSION_LOCK_WAIT + LIMIT, || {
        let home = TempHome::new();
        let (_history, _held) = session(&home, "s1", vec![user("one")]);

        assert!(matches!(delete(&home, "s1"), Err(Error::Busy)));
        assert!(Paths::new(&home, "s1").unwrap().log().exists());
    });
}

#[test]
fn a_file_has_the_line_hashes_of_str_lines() {
    let hash = |line: &str| {
        let digest = ring::digest::digest(&ring::digest::SHA256, line.as_bytes());
        u64::from_le_bytes(digest.as_ref()[..8].try_into().unwrap())
    };
    let parts = ["", "a", "é", "\n", "\r\n", "\r"];
    for i in 0..parts.len().pow(4) {
        let part = |place| parts[i / parts.len().pow(place) % parts.len()];
        let text = [part(0), part(1), part(2), part(3)].concat();
        let hashes: Box<[u64]> = text.lines().map(hash).collect();
        assert_eq!(Lines::of(&text), Lines(hashes), "{text:?}");
    }
}

#[test]
fn the_list_pages_through_the_threads_with_a_message_by_the_end_of_their_last_turn() {
    within(LIMIT, || {
        const LAST: u64 = 1_800_000_000_000;
        let home = TempHome::new();
        let asked = |text: &str| Record::Asked(crate::approvals::asked(text, "").unwrap());
        let made = |id: &str, cwd: &str, route: &str, at: Option<u64>, records: Vec<Record>| {
            let (cwd, route) = (cwd.to_owned(), route.to_owned());
            let header = Header {
                cwd,
                route,
                ..header(id)
            };
            let mut history = History::<LogItem>::create(&home, header, FORMAT).unwrap();
            let mut writer = history.lock().unwrap();
            writer.append_all(&mut history, records).unwrap();
            let end = at.map(|at| {
                Record::TurnEnd(TurnEnd {
                    turn_id: "t".to_owned(),
                    used: None,
                    used_seq: None,
                    at: NonZeroU64::new(at),
                    claude: None,
                })
            });
            writer
                .append_all(&mut history, end.into_iter().collect())
                .unwrap();
        };
        // 2 end in the same millisecond, on both sides of a page's end.
        let pages = limits::SESSIONS_PAGE;
        for n in 0..pages + 2 {
            let records = vec![user("sent"), asked(&format!("\n Thread {n} \nmore"))];
            let at = LAST - n.min(pages) as u64 + u64::from(n >= pages);
            made(&format!("t-{n:02}"), "/work", "chatgpt", Some(at), records);
        }
        let long = "ü".repeat(limits::SESSION_TITLE_MAX_CHARS + 1);
        let sent = vec![user(&"x".repeat(300_000)), user("sent"), asked(&long)];
        made("long", "/other", "chatgpt", Some(LAST), sent);
        made(
            "image",
            "/other",
            "chatgpt",
            Some(LAST - 1),
            vec![image("1.png")],
        );
        let by_agent = crate::approvals::asked("", "sent").unwrap();
        let sent = vec![user("sent"), Record::Asked(by_agent)];
        made("agent", "/other", "chatgpt", Some(LAST - 2), sent);
        made("old", "/other", "chatgpt", None, vec![user("sent")]);
        let before_1970 = SystemTime::UNIX_EPOCH - Duration::from_secs(60);
        let log = Paths::new(&home, "old").unwrap().log();
        let log = File::options().write(true).open(log).unwrap();
        log.set_modified(before_1970).unwrap();
        // A long system prompt, and a first turn that kept no message.
        let prefix = Record::Prefix(raw(json!({"systemPrompt": "x".repeat(300_000)})));
        made("empty", "/other", "chatgpt", None, vec![prefix]);
        let sent = vec![user("sent"), asked("Hi.")];
        made("claude", "/other", "claude", Some(LAST), sent);
        // To open a thread does not move it.
        drop(load(&home, "t-07").unwrap());

        let ids = |cwd: &str, cursor: Option<&str>| {
            let cursor = cursor.map(|cursor| Cursor::parse(cursor).unwrap());
            let page = list(&home, "chatgpt", Some(Path::new(cwd)), cursor.as_ref()).unwrap();
            let rows = page.rows.into_iter().map(|row| (row.id, row.title));
            (rows.collect::<Vec<_>>(), page.next)
        };
        let (mut rows, next) = ids("/work/", None);
        assert_eq!(rows.len(), pages);
        let (second, end) = ids("/work", next.as_deref());
        assert_eq!(end, None);
        rows.extend(second);
        let row = |n: usize| (format!("t-{n:02}"), Some(format!("Thread {n}")));
        assert_eq!(rows, (0..pages + 2).map(row).collect::<Vec<_>>());

        let (others, _) = ids("/other", None);
        let title = format!("{}…", &long[..long.len() - "ü".len()]);
        let untitled = |id: &str| (id.to_owned(), None);
        let expected = [
            ("long".to_owned(), Some(title)),
            untitled("image"),
            untitled("agent"),
            untitled("old"),
        ];
        assert_eq!(others, expected);
        assert_eq!(ids("/other", Some("0-old")), (Vec::new(), None));
        assert_eq!(ids("/nowhere", None), (Vec::new(), None));
        for invalid in ["", "5", "x-t-1", "5-../a", "-t-1"] {
            assert!(Cursor::parse(invalid).is_none(), "{invalid}");
        }
    });
}
