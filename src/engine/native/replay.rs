//! `Thread::replay` of a native thread: its whole log, also what lies before a compaction, as the
//! events its turns reported. The log holds what the model read, so this puts the user's messages in
//! and leaves cielR's own notes to the model out.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::bodies::{IMAGE_TYPES, PartBody, StoredMessage};
use super::images::LEFT_OUT;
use super::{Call, Callee, NativeThread, event_call, named};
use crate::engine::log::blocking;
use crate::engine::{CompactionState, Event, Failure, Sink, background, compaction};
use crate::limits::{IMAGE_MAX_BYTES, REPLAY_READ_BYTES};
use crate::model::Credentials;
use crate::model::responses::{self, ItemView};
use crate::prompt::environment;
use crate::session::history::Records;
use crate::session::lock;
use crate::session::record::{
    Asked, Compaction, Entry, ExitReason, INTERRUPTED, Record, ToolResult,
};
use crate::tasks;
use crate::tools::background::Exit;
use crate::tools::{Content, FileDiff, Input, ToolOutput, failure};
use crate::unread;

/// Reports the thread to `sink`, a part of the log at a time. The next part waits until the client
/// has read most of the last one. Returns the size of the context as the log tells it, or 0.
pub(super) async fn run<C: Credentials>(
    thread: &NativeThread<C>,
    sink: &impl Sink,
) -> Result<u64, Failure> {
    let holds_lock = thread.with_log(|log| log.writer.is_some()).await;
    let lock = thread.paths.lock();
    let runs_elsewhere = move || Ok(!holds_lock && lock::is_held(&lock));
    let ran_elsewhere = blocking(runs_elsewhere.clone()).await?;
    let paths = thread.paths.clone();
    let opened = blocking(move || Ok((Records::old_turns(&paths)?, Records::open(&paths)?)));
    let (old_turns, mut records) = opened.await?;
    let mut replay = Replay {
        sink,
        old_turns,
        cwd: thread.context.cwd.clone(),
        blobs: thread.paths.blobs(),
        message: None,
        calls: Vec::new(),
        shown: 0,
        started: None,
        running: Vec::new(),
    };
    let mut context = Context::default();
    loop {
        let (rest, read) = blocking(move || {
            let read = records.read(REPLAY_READ_BYTES, kept)?;
            Ok((records, read))
        })
        .await?;
        records = rest;
        if read.is_empty() {
            break;
        }
        for entry in read {
            context.add(&entry);
            replay.record(entry.record).await;
            unread::CLIENT.few().await;
        }
    }
    let runs_elsewhere = ran_elsewhere || blocking(runs_elsewhere).await?;
    let commands = &thread.context.commands;
    replay
        .end(runs_elsewhere, |task| {
            commands.runs(task) || commands.exit(task).is_some()
        })
        .await;
    Ok(context.size())
}

/// How full the context is after the entries read so far.
#[derive(Default)]
struct Context {
    /// What the last `turn_end` says, or 0 before one and after a compaction.
    used: u64,
    /// The sequence number and the estimate of each record that `used` does not count.
    since: Vec<(u64, u64)>,
}

impl Context {
    fn add(&mut self, entry: &Entry) {
        match &entry.record {
            Record::TurnEnd(end) => {
                // 0 is a turn that ended before its first answer.
                if let Some(used) = end.used.filter(|used| *used > 0) {
                    let used_seq = end.used_seq.unwrap_or(entry.seq);
                    self.used = used;
                    self.since.retain(|(seq, _)| *seq > used_seq);
                }
            }
            Record::Compaction(_) => *self = Context::default(),
            record => self.since.push((entry.seq, compaction::estimate(record))),
        }
    }

    fn size(&self) -> u64 {
        match self.used {
            0 => 0,
            used => used + self.since.iter().map(|(_, tokens)| tokens).sum::<u64>(),
        }
    }
}

/// What a replay reads of a record. Of a compaction that is the summary: the rest of its `start` was
/// in the log before.
fn kept(record: Record<&RawValue>) -> Option<Record> {
    match record {
        Record::User(_)
        | Record::Asked(_)
        | Record::Assistant(_)
        | Record::Thinking(_)
        | Record::ToolCall(_)
        | Record::ToolResult(_)
        | Record::TurnEnd(_)
        | Record::BackgroundStart(_)
        | Record::BackgroundExit(_) => Some(record.map(|_, item| item.to_owned())),
        Record::Compaction(Compaction { info, start }) => {
            let is_message = |record: &Record<&RawValue>| matches!(record, Record::User(_));
            let summary = start.into_iter().find(is_message);
            Some(Record::Compaction(Compaction {
                info,
                start: (summary.into_iter())
                    .map(|message| message.map(|_, item| item.to_owned()))
                    .collect(),
            }))
        }
        _ => None,
    }
}

/// A part of a message of the user.
enum MessagePart {
    Text(String),
    Image(Image),
}

/// An image in the thread's folder, by the names the log has for it.
struct Image {
    blob: String,
    mime: String,
}

/// A background command that the log has not ended yet.
struct Running {
    call_id: String,
    task_id: String,
    command: String,
}

struct Replay<'r, S> {
    sink: &'r S,
    /// `Records::old_turns` that are still to come.
    old_turns: usize,
    /// Where the thread works at this place of the log. A fork starts in the folder of its source.
    cwd: PathBuf,
    blobs: PathBuf,
    /// The user's message, until its `Asked` record or another one comes.
    message: Option<Vec<MessagePart>>,
    /// The calls without a result. Those of an answer show once all of it did, as in a turn.
    calls: Vec<Call>,
    /// How many of `calls` were reported.
    shown: usize,
    /// The call of a background command and its result, which ends the call only when no
    /// `BackgroundStart` follows.
    started: Option<(Call, Ended)>,
    running: Vec<Running>,
}

impl<S: Sink> Replay<'_, S> {
    async fn record(&mut self, record: Record) {
        match record {
            Record::Asked(asked) if asked.answers.is_empty() => {
                self.tell_message(Some(&asked)).await;
            }
            Record::BackgroundStart(start) => {
                let Some((call, _)) = self.started.take() else {
                    return;
                };
                self.sink.event(Event::BackgroundStarted {
                    call_id: &call.call_id,
                    task_id: &start.command_id,
                });
                self.running.push(Running {
                    call_id: call.call_id,
                    task_id: start.command_id,
                    command: start.command,
                });
            }
            record => {
                self.tell_waiting().await;
                match record {
                    Record::Assistant(item) => {
                        if let Ok(ItemView::Message { text, .. }) = responses::view(&item) {
                            self.sink.event(Event::Text(&text));
                        }
                    }
                    Record::Thinking(item) => self.thinking(&item),
                    Record::ToolCall(call) => self.calls.extend(Call::of(&call.item)),
                    record => {
                        self.show_calls();
                        self.input(record).await;
                    }
                }
            }
        }
    }

    /// A record that no answer of the model holds.
    async fn input(&mut self, record: Record) {
        match record {
            Record::User(item) => self.message = self.message(&item),
            Record::ToolResult(result) => self.result(result).await,
            Record::BackgroundExit(exit) => {
                self.exited(&exit.command_id, exit.exit_code, exit.reason);
            }
            Record::Compaction(compaction) => {
                #[derive(Deserialize)]
                struct Info<'a> {
                    id: &'a str,
                }
                let summary = match compaction.start.first() {
                    Some(Record::User(item)) => compaction::summary_in(item),
                    _ => None,
                };
                if let Ok(Info { id }) = serde_json::from_str(compaction.info.get()) {
                    let summary = summary.and_then(|(summary, _)| summary);
                    let summary = summary.as_deref().unwrap_or(compaction::NO_SUMMARY);
                    let state = CompactionState::Completed { summary };
                    self.sink.event(Event::Compaction { id, state });
                }
            }
            Record::TurnEnd(_) => self.old_turns = self.old_turns.saturating_sub(1),
            _ => {}
        }
    }

    /// Reports what waited for the next record.
    async fn tell_waiting(&mut self) {
        self.tell_message(None).await;
        if let Some((call, ended)) = self.started.take() {
            self.done(&call, &ended);
        }
    }

    /// Holds 1 image at a time.
    async fn tell_message(&mut self, asked: Option<&Asked>) {
        let Some(parts) = self.message.take() else {
            return;
        };
        let texts = parts.iter().map(|part| match part {
            MessagePart::Text(text) => Some(text.as_str()),
            MessagePart::Image(_) => None,
        });
        self.sink.event(Event::UserMessage {
            parts: &texts.collect::<Vec<_>>(),
            asked,
            old: self.old_turns > 0,
        });
        for part in parts {
            if let MessagePart::Image(image) = part {
                let image = self.image(image).await;
                self.sink.event(Event::UserImage(&image));
                unread::CLIENT.few().await;
            }
        }
    }

    fn show_calls(&mut self) {
        for call in &self.calls[self.shown..] {
            let callee = match call.tool() {
                Some(tool) => Callee::Own {
                    tool,
                    location: call.input.location(&self.cwd),
                },
                None => Callee::Unknown,
            };
            self.sink.event(Event::ToolCall(event_call(call, &callee)));
        }
        self.shown = self.calls.len();
    }

    /// As the provider streamed it: a part ends with an empty line.
    fn thinking(&self, item: &RawValue) {
        #[derive(Deserialize)]
        struct Reasoning {
            summary: Vec<Part>,
        }
        #[derive(Deserialize)]
        struct Part {
            text: String,
        }
        let parts = match serde_json::from_str::<Reasoning>(item.get()) {
            Ok(reasoning) => reasoning
                .summary
                .into_iter()
                .map(|part| part.text.into())
                .collect(),
            Err(_) => match responses::view(item) {
                Ok(ItemView::Reasoning { summary }) => vec![summary],
                _ => Vec::new(),
            },
        };
        for part in parts.iter().filter(|part| !part.is_empty()) {
            self.sink.event(Event::Thinking(part));
            self.sink.event(Event::Thinking("\n\n"));
        }
    }

    /// The parts of a message, or `None` for one that is not the user's.
    fn message(&mut self, item: &RawValue) -> Option<Vec<MessagePart>> {
        #[derive(Deserialize)]
        struct Role<'a> {
            role: &'a str,
        }
        let Role { role } = serde_json::from_str(item.get()).ok()?;
        let StoredMessage { content } = serde_json::from_str(item.get()).ok()?;
        let first = match content.first() {
            Some(PartBody::InputText { text }) => text,
            _ => "",
        };
        if role == "developer" {
            if let Some(cwd) = environment::cwd_in(first) {
                self.cwd = cwd.to_owned();
            }
            return None;
        }
        if background::is_notice(first) {
            return None;
        }
        let parts = content.into_iter().map(|part| match part {
            PartBody::InputText { text } => MessagePart::Text(text.into_owned()),
            PartBody::InputImage { blob, mime } => MessagePart::Image(Image {
                blob: blob.into_owned(),
                mime: mime.into_owned(),
            }),
        });
        Some(parts.collect())
    }

    async fn image(&self, Image { blob, mime }: Image) -> Content {
        let mime_type = IMAGE_TYPES.into_iter().find(|known| *known == mime);
        let folder = self.blobs.clone();
        let read = move || read_image(&folder, &blob).map(|bytes| Arc::new(bytes.into()));
        match (mime_type, tasks::spawn_blocking(read).await) {
            (Some(mime_type), Ok(Ok(data))) => Content::Image { mime_type, data },
            _ => Content::Text(LEFT_OUT.to_owned()),
        }
    }

    async fn contents(&self, parts: Vec<PartBody<'_>>) -> Vec<Content> {
        let mut contents = Vec::with_capacity(parts.len());
        for part in parts {
            contents.push(match part {
                PartBody::InputText { text } => Content::Text(text.into_owned()),
                PartBody::InputImage { blob, mime } => {
                    let (blob, mime) = (blob.into_owned(), mime.into_owned());
                    self.image(Image { blob, mime }).await
                }
            });
        }
        contents
    }

    async fn result(&mut self, result: ToolResult) {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Output<'a> {
            Text(String),
            #[serde(borrow)]
            Parts(Vec<PartBody<'a>>),
        }
        #[derive(Deserialize)]
        struct Stored<'a> {
            #[serde(borrow)]
            output: Output<'a>,
        }
        let is_its = |call: &Call| call.call_id == result.call_id;
        let Some(index) = self.calls.iter().position(is_its) else {
            return;
        };
        let call = self.calls.remove(index);
        self.shown = self.calls.len();
        let content = match serde_json::from_str::<Stored>(result.item.get()) {
            Ok(Stored {
                output: Output::Text(text),
            }) => vec![Content::Text(text)],
            Ok(Stored {
                output: Output::Parts(parts),
            }) => self.contents(parts).await,
            Err(_) => Vec::new(),
        };
        let failed = result.failed.or(result.interrupted.then_some(true));
        let mut output = ToolOutput {
            content,
            is_error: failed == Some(true),
            raw_output: (result.raw_output)
                .and_then(|output| serde_json::from_str(output.get()).ok()),
            ..ToolOutput::default()
        };
        if failed == Some(false) {
            output.diffs = diffs(&call.input, &self.cwd);
        }
        let ended = Ended {
            output,
            known: failed.is_some(),
        };
        match call.input.is_background() {
            true => self.started = Some((call, ended)),
            false => self.done(&call, &ended),
        }
    }

    /// A call that ended, after what it showed the user.
    fn done(&self, call: &Call, Ended { output, known }: &Ended) {
        let call_id = &call.call_id;
        if !known {
            return self.sink.event(Event::ToolResult { call_id, output });
        }
        match &call.input {
            _ if output.is_error => {}
            Input::TodoWrite(args) => self.sink.event(Event::Todos(&args.todos)),
            Input::ProposePlan(args) => self.sink.event(Event::PlanProposed { plan: &args.plan }),
            _ => {}
        }
        self.sink.event(Event::ToolDone { call_id, output });
    }

    fn exited(&mut self, task_id: &str, exit_code: Option<i32>, reason: ExitReason) {
        let Some(index) = (self.running.iter()).position(|running| running.task_id == task_id)
        else {
            return;
        };
        let running = self.running.remove(index);
        self.sink.event(Event::BackgroundExited(&Exit {
            task_id: running.task_id,
            call_id: running.call_id,
            command: running.command,
            exit_code,
            reason,
            output: String::new(),
        }));
    }

    /// Ends what the log left open: a call that cielR did not survive, and a background command, but
    /// for those of which `reports` says that a turn of this process will. Another process that has
    /// the thread may still run them.
    async fn end(mut self, runs_elsewhere: bool, reports: impl Fn(&str) -> bool) {
        self.tell_waiting().await;
        self.show_calls();
        if runs_elsewhere {
            for call in &self.calls {
                let call_id = &call.call_id;
                self.sink.event(Event::ToolRunning { call_id });
            }
            return;
        }
        for call in &self.calls {
            let output = failure(INTERRUPTED.to_owned());
            self.done(
                call,
                &Ended {
                    output,
                    known: true,
                },
            );
        }
        let lost: Vec<String> = (self.running.iter())
            .filter(|running| !reports(&running.task_id))
            .map(|running| running.task_id.clone())
            .collect();
        for task_id in lost {
            self.exited(&task_id, None, ExitReason::Lost);
        }
    }
}

impl Call {
    fn of(item: &RawValue) -> Option<Call> {
        let Ok(ItemView::FunctionCall {
            call_id,
            namespace,
            name,
            arguments,
        }) = responses::view(item)
        else {
            return None;
        };
        let tool = named(namespace.as_deref(), &name);
        Some(Call {
            call_id: call_id.into_owned(),
            namespace: namespace.map(Into::into),
            name: name.into_owned(),
            input: Input::parse(tool, &arguments),
        })
    }
}

/// A call's output, and whether the log says how the call ended.
struct Ended {
    output: ToolOutput,
    known: bool,
}

/// What a `write` or `edit` that worked changed, as far as its arguments tell.
fn diffs(input: &Input, cwd: &Path) -> Vec<FileDiff> {
    let Some(path) = input.location(cwd) else {
        return Vec::new();
    };
    let diff = |old_text, new_text: &str| FileDiff {
        path: path.clone(),
        old_text,
        new_text: new_text.to_owned(),
    };
    match input {
        Input::Write(args) => vec![diff(None, &args.content)],
        Input::Edit(args) => (args.edits.iter())
            .map(|edit| diff(Some(edit.old_text.clone()), &edit.new_text))
            .collect(),
        _ => Vec::new(),
    }
}

/// The image `blob` of the thread whose images are in `folder`. A changed log or folder may lead to
/// any other file, so it takes only a plain file there, no larger than an image may be.
fn read_image(folder: &Path, blob: &str) -> io::Result<Vec<u8>> {
    let refused = || io::Error::from(io::ErrorKind::InvalidInput);
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'.';
    if !blob.bytes().all(is_name) || !fs::symlink_metadata(folder)?.is_dir() {
        return Err(refused());
    }
    let mut options = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let file = options.read(true).open(folder.join(blob))?;
    if !file.metadata()?.is_file() {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    (file.take(IMAGE_MAX_BYTES as u64 + 1)).read_to_end(&mut bytes)?;
    match bytes.len() > IMAGE_MAX_BYTES {
        true => Err(refused()),
        false => Ok(bytes),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::read_image;
    use crate::limits::IMAGE_MAX_BYTES;
    use crate::tools::test_support::{Scratch, link_folder};

    #[test]
    fn a_stored_image_is_only_read_as_a_plain_file_in_the_threads_own_folder() {
        let scratch = Scratch::new();
        let folder = scratch.path("s1.blobs");
        fs::create_dir_all(folder.join("folder")).unwrap();
        fs::write(folder.join("1.png"), "image").unwrap();
        fs::write(scratch.path("secret"), "secret").unwrap();
        fs::write(folder.join("large.png"), vec![0; IMAGE_MAX_BYTES + 1]).unwrap();
        assert_eq!(read_image(&folder, "1.png").unwrap(), b"image");
        let outside = scratch.path("secret");
        let mut refused = vec![
            "../secret",
            outside.to_str().unwrap(),
            "folder",
            "..",
            "large.png",
        ];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, folder.join("link.png")).unwrap();
            let fifo = std::process::Command::new("mkfifo")
                .arg(folder.join("fifo.png"))
                .status();
            assert!(fifo.unwrap().success());
            refused.extend(["link.png", "fifo.png"]);
        }
        for name in refused.drain(..) {
            assert!(read_image(&folder, name).is_err(), "{name}");
        }
        let link = scratch.path("s2.blobs");
        link_folder(&folder, &link);
        assert!(read_image(&link, "1.png").is_err());
    }
}
