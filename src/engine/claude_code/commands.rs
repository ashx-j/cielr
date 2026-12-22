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
    /// Writes the exits of background commands the log does not hold yet.
    pub(super) async fn log_exits(&self) -> Result<(), Failure> {
        let _alone = self.logging_exits.lock().await;
        let commands = &self.context.commands;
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
        Ok(())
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
    pub async fn tell_with_prompt(
        &self,
        live: &mut Live,
        process: &Process,
    ) -> Result<(), Failure> {
        if live.own_calls_open() {
            return Ok(());
        }
        if let Some((text, records)) = self.notice(live, None).await? {
            self.send_notice(&text, records, true, live, process);
        }
        Ok(())
    }

    /// Tells the model while an answer's calls run, once none of cielR's own can tell it any more.
    pub async fn tell_with_results(
        &self,
        live: &mut Live,
        process: &Process,
    ) -> Result<(), Failure> {
        if live.ending.is_some() || !live.awaits_results() || live.own_calls_open() {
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
        let mut text = String::new();
        if let Some(before) = before {
            self.recovering(&before, &mut records);
            text = before.text + "\n\n";
        }
        if let Some((notice, told)) = self.notice(live, wake).await? {
            text.push_str(&notice);
            records.extend(told);
        }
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
        live.frames.push(Frame {
            uuid,
            unlogged: Some(records),
            with_prompt,
            ..Frame::default()
        });
    }

    /// Notes each notice that started a turn of Claude Code's as taken into the history. Claude
    /// Code echoes only the other ones, so this runs at the first line that shows it: the model's
    /// answer, or the turn's `result`.
    pub async fn take_started(
        &self,
        live: &mut Live,
        process: &mut Process,
    ) -> Result<(), Failure> {
        let started =
            |frame: &&Frame| frame.started && frame.prompt.is_none() && frame.unlogged.is_some();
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

/// The commands `records` say the model was told of.
pub(super) fn told_in<'r>(
    records: impl Iterator<Item = &'r Record>,
) -> impl Iterator<Item = &'r str> {
    records.filter_map(|record| match record {
        Record::BackgroundExit(exit) if exit.told => Some(exit.command_id.as_str()),
        _ => None,
    })
}
