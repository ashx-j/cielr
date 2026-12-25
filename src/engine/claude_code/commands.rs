//! The thread's background commands in a turn (`tools::background`, `engine::background`): their
//! exits go to the log and to Ciel while the turn runs, and the model hears of them in notices.
//!
//! A notice is a user frame of its own, marked as not from the user (`wire::notice_frame`):
//!
//! - in front of a prompt, without a model request of its own (`Turn::tell_with_prompt`),
//! - while the calls of an answer run, just before the last of cielR's own gets its result, so it
//!   reaches the next model request (`Turn::tell_with_results`),
//! - as the only input of a wake (`Turn::tell_alone`).
//!
//! The log says that the model was told once Claude Code has the frame in the history
//! (`Turn::take_started`). A notice that Claude Code dropped is written again.

use std::convert::Infallible;
use std::mem;

use super::process::Process;
use super::record::Recovered;
use super::turn::{Frame, Live, Turn};
use super::{Inner, record, wire};
use crate::engine::background::{self, Untold};
use crate::engine::log::{lock, log_failure};
use crate::engine::{Event, Failure, Sink, new_id};
use crate::session::record::Record;
use crate::tools::Input;

impl Inner {
    /// Writes the exits of background commands the log does not hold yet, and those that come
    /// meanwhile, because the caller then tells of every command that ended.
    pub(super) async fn log_exits(&self) -> Result<(), Failure> {
        let _alone = self.logging_exits.lock().await;
        let commands = &self.context.commands;
        loop {
            let exits = commands.unlogged();
            if exits.is_empty() {
                return Ok(());
            }
            let ids: Vec<String> = exits.iter().map(|exit| exit.command_id.clone()).collect();
            let records = exits.into_iter().map(Record::BackgroundExit).collect();
            self.with_log(move |log| log.append(records, true))
                .await
                .map_err(log_failure)?;
            commands.logged(&ids);
        }
    }

    /// Stops the background commands and logs their exits. A resume takes a command without a
    /// logged exit for lost, and says so.
    pub(super) async fn end_commands(&self) {
        self.context.commands.stop_all().await;
        let _ = self.log_exits().await;
    }

    fn untold(&self) -> Vec<Untold> {
        let log = lock(&self.log);
        background::untold(log.history.entries(), &self.context.commands)
    }
}

impl<S: Sink> Turn<'_, S> {
    /// Logs and reports the exits of background commands while the turn runs.
    pub async fn follow_exits(&self) -> Infallible {
        let commands = &self.thread.context.commands;
        loop {
            let changed = commands.changed();
            if commands.has_unshown() {
                // A log that takes no more lines fails the turn at its next append.
                let _ = self.show_exits().await;
                // `follow` may have to tell the model.
                self.wake.notify_one();
            }
            changed.await;
        }
    }

    /// Logs the exits of background commands and reports each once.
    pub async fn show_exits(&self) -> Result<(), Failure> {
        self.thread.log_exits().await?;
        if !self.closed.get() {
            for exit in self.thread.context.commands.unshown() {
                self.emit(Event::BackgroundExited(&exit));
            }
        }
        Ok(())
    }

    /// Whether the wake with the number `wake` (`Wakes::begin`) ends without a model request.
    /// Then it told the user what there is to tell.
    pub async fn ends_silently(&self, wake: Option<u32>) -> Result<bool, Failure> {
        self.show_exits().await?;
        let (thread, commands) = (self.thread, &self.thread.context.commands);
        let nothing = thread.untold().is_empty();
        // The user stopped the command this wake was for after the wake was due.
        let called_off = wake.is_some() && commands.waking().is_none();
        let silent = nothing || wake.is_none() || called_off;
        if !silent || !thread.close_if_no_steering() {
            return Ok(false);
        }
        commands.quiet();
        if !nothing {
            if !called_off && thread.wakes.used_up() {
                self.emit(Event::Text(&background::paused()));
            }
            // So the log has the end of a turn the user saw.
            self.wrote.set(true);
        }
        Ok(true)
    }

    /// The text for the model and its log records, when there is something it has not been told
    /// and no frame on its way says it. `wake` is as in `background::notice`.
    async fn notice(
        &self,
        live: &Live,
        wake: Option<u32>,
    ) -> Result<Option<(String, Vec<Record>)>, Failure> {
        self.show_exits().await?;
        let on_its_way = |id: &str| {
            let records = live
                .frames
                .iter()
                .filter_map(|frame| frame.unlogged.as_ref());
            told_in(records.flatten()).any(|told| told == id)
        };
        let mut untold = self.thread.untold();
        untold.retain(|command| !on_its_way(command.id()));
        let mut texts = Vec::new();
        if self.thread.forgot_running.take() {
            texts.extend(background::still_running(
                &self.thread.context.commands.running(),
            ));
        }
        if !untold.is_empty() {
            texts.push(background::notice(&untold, wake));
        }
        if texts.is_empty() {
            return Ok(None);
        }
        let text = texts.join("\n\n");
        let mut records = vec![record::notice(&text)];
        records.extend(untold.into_iter().map(Untold::told));
        Ok(Some((text, records)))
    }

    /// Tells the model before a prompt that is sent right after this. Not while a `bash_output` or
    /// `bash_stop` may still tell it in its result: `tell_with_results` comes after those.
    /// The notice then brings `before`, what the session lacks, with its `records`: Claude Code can
    /// take the notice and drop the prompt, and the session must hold what the log does. Returns
    /// what is left for the prompt to bring.
    pub async fn tell_with_prompt(
        &self,
        before: Option<Recovered>,
        records: &mut Vec<Record>,
        live: &mut Live,
        process: &Process,
    ) -> Result<Option<Recovered>, Failure> {
        if live.own_calls_open() {
            return Ok(before);
        }
        let Some((notice, told)) = self.notice(live, None).await? else {
            return Ok(before);
        };
        let text = after(before, &notice);
        let mut records = mem::take(records);
        records.extend(told);
        self.send_notice(&text, records, true, live, process);
        Ok(None)
    }

    /// Tells the model while an answer's calls run, once none of cielR's own can tell it any more.
    /// Not after a proposed plan, which ends the turn: a notice would start one more request, so
    /// the wake tells it.
    pub async fn tell_with_results(
        &self,
        live: &mut Live,
        process: &Process,
    ) -> Result<(), Failure> {
        if live.ending.is_some() || !live.awaits_results() || live.own_calls_open() {
            return Ok(());
        }
        if self.proposed.get() && !live.frame_waits() {
            return Ok(());
        }
        if let Some((text, records)) = self.notice(live, None).await? {
            self.send_notice(&text, records, false, live, process);
        }
        Ok(())
    }

    /// The one frame of wake number `wake`, with what the session lacks in front.
    pub async fn tell_alone(
        &self,
        wake: Option<u32>,
        before: Option<Recovered>,
        live: &mut Live,
        process: &Process,
    ) -> Result<(), Failure> {
        let mut records = Vec::new();
        if let Some(before) = &before {
            self.recovering(before, &mut records);
        }
        let (notice, told) = self.notice(live, wake).await?.unwrap_or_default();
        records.extend(told);
        let text = after(before, &notice);
        self.send_notice(&text, records, false, live, process);
        Ok(())
    }

    fn send_notice(
        &self,
        text: &str,
        records: Vec<Record>,
        with_prompt: bool,
        live: &mut Live,
        process: &Process,
    ) {
        let uuid = new_id();
        process.send(wire::notice_frame(&uuid, text, with_prompt));
        live.frames.push(Frame::notice(uuid, records));
    }

    /// Notes each notice that started a turn of Claude Code's as taken into the history. Claude
    /// Code echoes only the other ones, so this runs at the first line that shows it: the model's
    /// answer, or the turn's `result`.
    pub async fn take_started(
        &self,
        live: &mut Live,
        process: &mut Process,
    ) -> Result<(), Failure> {
        let started = |frame: &&Frame| frame.started && frame.is_untaken_notice();
        while let Some(uuid) = live.frames.iter().find(started).map(|f| f.uuid.clone()) {
            self.taken(&uuid, live, process).await?;
        }
        Ok(())
    }

    /// The records of a taken frame, without what the log says already: a `bash_output` may have
    /// told of an exit while the notice was on its way.
    pub fn still_new(&self, records: &mut Vec<Record>) {
        let commands = &self.thread.context.commands;
        records.retain(|record| match record {
            Record::BackgroundExit(exit) => {
                let id = &exit.command_id;
                commands.exit(id).is_none() || commands.told_record(id).is_some()
            }
            _ => true,
        });
    }

    /// The model has what `ids` name.
    pub fn told(&self, ids: &[String]) {
        for id in ids {
            self.thread.context.commands.told(id);
        }
    }

    /// The command a `bash_stop` stops, for the permission request.
    pub fn stopped_by(&self, input: &Input) -> Option<String> {
        let Input::BashStop(args) = input else {
            return None;
        };
        let started = self.thread.context.commands.started(&args.task_id)?;
        Some(started.command)
    }
}

/// `notice` with what the session lacks in front.
fn after(before: Option<Recovered>, notice: &str) -> String {
    before.map_or_else(String::new, |before| before.text + "\n\n") + notice
}

/// The commands `records` say the model was told of.
pub(super) fn told_in<'r>(
    records: impl Iterator<Item = &'r Record>,
) -> impl Iterator<Item = &'r str> {
    records.filter_map(|record| match record {
        Record::BackgroundExit(exit) if exit.told => Some(exit.command_id.as_str()),
        _ => None,
    })
}

/// Wakes that send no request, so they need no Claude Code.
#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::{ClaudeCode, ClaudeThread, Config, Timing};
    use super::*;
    use crate::approvals::Mode;
    use crate::engine::{Engine, Listen, NewThread, Settings, Stop, Thread, ToolSet};
    use crate::limits::BACKGROUND_WAKES_IN_A_ROW;
    use crate::prompt::instructions::Homes;
    use crate::tools::{self, CancelSignal};

    /// A thread of a cielR whose files are in `dir`, and the id of its background command, which
    /// fails after half a second.
    async fn thread(dir: &Path) -> (ClaudeThread, String) {
        let engine = ClaudeCode::new(Config {
            home: dir.join("home"),
            homes: Homes {
                cielr: dir.join("home"),
                user: None,
            },
            timing: Timing::default(),
            status: None,
            transcripts: true,
        });
        let settings = Settings {
            model: "claude-opus-5-5".to_owned(),
            effort: None,
            tools: ToolSet::All,
            mode: Mode::Full,
        };
        let new = NewThread {
            id: new_id(),
            cwd: dir.to_string_lossy().into_owned(),
            registration: None,
            settings,
        };
        let thread = engine.create(new).await.unwrap();
        let context = &thread.0.context;
        let start = r#"{"command": "sleep 0.5; exit 7", "background": true}"#;
        let input = Input::parse(tools::find("bash"), start);
        tools::run(input, "call_1", context, &CancelSignal::default()).await;
        let task = context.commands.running().remove(0).0;
        let started = Record::BackgroundStart(context.commands.started(&task).unwrap());
        thread.0.lock_log().await.unwrap();
        let logged = thread.0.with_log(|log| log.append(vec![started], false));
        logged.await.unwrap();
        (thread, task)
    }

    /// Runs `test` in an empty folder.
    fn run(name: &str, test: impl AsyncFnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!("cielr-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, test(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs a wake that must start no Claude Code, and returns its exits and its text.
    async fn wake(thread: &ClaudeThread) -> (usize, String) {
        let (mut exits, mut text) = (0, String::new());
        let ended = thread
            .wake(&Listen::new(|event| match event {
                Event::BackgroundExited(_) => exits += 1,
                Event::Text(new) => text.push_str(new),
                _ => {}
            }))
            .await;
        assert_eq!(ended.result.unwrap(), Stop::EndTurn);
        assert!(thread.0.process.lock().await.is_none());
        assert!(!thread.wakes());
        (exits, text)
    }

    #[test]
    fn past_the_last_turn_in_a_row_the_user_reads_why_and_no_request_goes_out() {
        run("last-wake", async |dir| {
            let (thread, _) = thread(dir).await;
            thread.0.wakes.set_row(BACKGROUND_WAKES_IN_A_ROW);
            thread.wake_due().await;
            let (exits, text) = wake(&thread).await;
            assert!(exits == 1 && text.contains("50 times"), "{exits}: {text}");
            assert_eq!(thread.0.untold().len(), 1);
        });
    }

    #[test]
    fn a_command_the_user_stops_as_its_turn_starts_gets_no_request() {
        for stops_turn_too in [false, true] {
            run("called-off", async |dir| {
                let (thread, task) = thread(dir).await;
                thread.wake_due().await;
                if stops_turn_too {
                    thread.interrupt();
                }
                assert!(thread.stop_command(&task).await.unwrap().is_some());
                assert_eq!(wake(&thread).await, (0, String::new()));
                assert_eq!(thread.0.untold().len(), 1);
            });
        }
    }
}
