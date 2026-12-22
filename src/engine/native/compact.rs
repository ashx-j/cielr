//! A turn's compactions: the summary request and the `compaction` record that replaces the
//! history. `engine::compaction` decides when and where to cut.

use std::borrow::Cow;
use std::cell::Cell;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::bodies::{
    ConfigBody, Front, PartBody, encode_front, message_body, output_body, prefix_body,
};
use super::review::acted_before;
use super::{Logged, State, Turn, blocking, held_blocks, last_seq, lock, log_failure, raw};
use crate::acp::ErrorClass;
use crate::approvals::{LastAsked, Mode, Rejections, files};
use crate::engine::compaction::{self, Plan};
use crate::engine::{CompactionState, Event, Failure, Settings, Sink, Stop, ToolSet, new_id};
use crate::limits::{
    COMPACTION_SUMMARY_ITEM_MIN_CHARS, COMPACTION_SUMMARY_RESULT_MAX_CHARS,
    COMPACTION_TAIL_RESULT_MAX_BYTES,
};
use crate::model::responses::{self, Content, Finished, InputItem, ItemView, Request, Status};
use crate::model::{Credentials, Usage};
use crate::prompt::SystemPrompt;
use crate::prompt::environment::environment;
use crate::session::history::History;
use crate::session::record::{self, Entry, Record, ToolResult, TurnEnd};
use crate::tools;

/// How a compaction ended, when it did not fail.
pub(super) enum Compacted {
    /// The history is replaced. The turn's requests use this front from now on.
    Done(Front),
    Cancelled,
    /// The history holds nothing a summary could replace, or `compact_if_due` had no reason to.
    Nothing,
    /// No summary could be had, so the thread keeps its old history.
    Failed(Failure),
}

/// A history `replace_history` replaced.
struct Replaced {
    summary: String,
    front: Front,
    /// The sync of the `compaction` record. The record counts also when it failed: a resume
    /// reads it.
    synced: Result<(), Failure>,
}

/// Why `replace_history` left the old history.
enum Unreplaced {
    NoSummary(Failure),
    /// The `compaction` record could not be written.
    Log(Failure),
}

/// The engine's own JSON about a compaction, in its record's `info`.
#[derive(Serialize)]
struct CompactionInfo<'a> {
    id: &'a str,
    /// `auto`, `overflow` or `request`.
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// The turn of `/compact`: logs a changed setting as a turn does, then compacts.
    pub(super) async fn run_compact(&self, instructions: Option<&str>) -> Result<Stop, Failure> {
        let thread = self.thread;
        thread.lock_log().await?;
        if lock(&thread.log).history.prefix().is_none() {
            return Err(nothing_to_compact());
        }
        self.answer_open_calls().await?;
        self.front().await?;
        match self.compact("request", instructions).await? {
            Compacted::Done(_) if !self.cancel.is_cancelled() => Ok(Stop::EndTurn),
            Compacted::Done(_) | Compacted::Cancelled => Ok(Stop::Cancelled),
            Compacted::Nothing => Err(nothing_to_compact()),
            Compacted::Failed(failure) => Err(failure),
        }
    }

    /// Compacts when the context and `extra` pass a limit of the turn's model. `Failed` only
    /// when the next request still fits the model's window. Then the next try waits until the
    /// context grew by `Due::retry_after`, or no longer fits.
    pub(super) async fn compact_if_due(&self, extra: u64) -> Result<Compacted, Failure> {
        let context = self.context(extra);
        let Some(due) = compaction::due(context, self.sink.window()) else {
            return Ok(Compacted::Nothing);
        };
        let failed = self.thread.state.borrow().summary_failed;
        if due.fits && failed.is_some_and(|at| context < at + due.retry_after) {
            return Ok(Compacted::Nothing);
        }
        let compacted = self.compact("auto", None).await?;
        if let Compacted::Failed(failure) = compacted {
            if !due.fits {
                return Err(failure);
            }
            self.thread.state.borrow_mut().summary_failed = Some(context);
            return Ok(Compacted::Failed(failure));
        }
        Ok(compacted)
    }

    /// The tokens of the next request: the last request's reported usage, the estimate of the
    /// records written and staged since, and `extra`.
    fn context(&self, extra: u64) -> u64 {
        let (used, used_seq) = {
            let state = self.thread.state.borrow();
            (state.used, state.used_seq)
        };
        let since: u64 = (lock(&self.thread.log).history.entries().iter())
            .filter(|entry| entry.seq > used_seq)
            .map(|entry| compaction::estimate(&entry.record))
            .sum();
        let staged: u64 = (self.pending.borrow().iter())
            .map(|pending| compaction::estimate(&pending.record))
            .sum();
        used + since + staged + extra
    }

    /// Replaces the history before a cut with a summary, and reports it with
    /// `Event::Compaction`. The new input the turn staged stays staged. `reason` goes into the
    /// record.
    pub(super) async fn compact(
        &self,
        reason: &str,
        instructions: Option<&str>,
    ) -> Result<Compacted, Failure> {
        let keep = compaction::budget(self.sink.window()).keep;
        let plan = compaction::plan(lock(&self.thread.log).history.entries(), keep);
        let Some(plan) = plan else {
            return Ok(Compacted::Nothing);
        };
        let id = new_id();
        let state = CompactionState::InProgress;
        self.emit(Event::Compaction { id: &id, state });
        let usage = Cell::new(None);
        let info = CompactionInfo {
            id: &id,
            reason,
            instructions,
        };
        let result = self.replace_history(plan, info, &usage).await;
        if let Some(usage) = usage.get() {
            let used = self.thread.state.borrow().used;
            self.emit(Event::Usage {
                usage,
                used,
                turn_end: false,
            });
        }
        let state = match &result {
            Ok(Some(Replaced { summary, .. })) => CompactionState::Completed { summary },
            Ok(None) => CompactionState::Cancelled,
            Err(Unreplaced::NoSummary(failure) | Unreplaced::Log(failure)) => {
                CompactionState::Failed {
                    error: &failure.message,
                }
            }
        };
        self.emit(Event::Compaction { id: &id, state });
        match result {
            Ok(Some(replaced)) => {
                replaced.synced?;
                self.restore_staged()?;
                Ok(Compacted::Done(replaced.front))
            }
            Ok(None) => Ok(Compacted::Cancelled),
            Err(Unreplaced::NoSummary(failure)) => Ok(Compacted::Failed(failure)),
            Err(Unreplaced::Log(failure)) => Err(failure),
        }
    }

    /// Summarizes the history before `plan.cut`, then writes the `compaction` record: the
    /// rebuilt prefix with the instruction files read again, the found tools, the summary, a new
    /// environment item, the mode, and the kept tail. `None` when the user interrupted. Adds the
    /// summary requests' usage to `usage`.
    async fn replace_history(
        &self,
        plan: Plan,
        info: CompactionInfo<'_>,
        usage: &Cell<Option<Usage>>,
    ) -> Result<Option<Replaced>, Unreplaced> {
        let thread = self.thread;
        let settings = {
            let state = thread.state.borrow();
            Settings {
                mode: state.logged.mode,
                ..state.turn_settings()
            }
        };
        let (mode, tools) = (settings.mode, settings.tools);
        let summary = self
            .summarize(&plan, &settings, info.instructions, usage)
            .await
            .map_err(Unreplaced::NoSummary)?;
        let Some(summary) = summary else {
            return Ok(None);
        };
        let (cwd, homes) = (
            thread.context.cwd.clone(),
            thread.shared.config.homes.clone(),
        );
        let (system_prompt, environment) = blocking(move || {
            let prompt = match tools {
                ToolSet::None => SystemPrompt::plain(),
                ToolSet::All | ToolSet::ReadOnly => SystemPrompt::read(&cwd, &homes),
            };
            Ok((prompt, environment(&cwd, tools::shell(), SystemTime::now())))
        })
        .await
        .map_err(Unreplaced::NoSummary)?;
        let prefix = prefix_body(&settings, system_prompt.as_str(), thread.paths.id());
        let summary_text = compaction::summary_message(&summary);
        let summary_item = message_body("user", &[PartBody::text(&summary_text)]);
        let environment_item = message_body("developer", &[PartBody::text(&environment)]);
        let mode_record = (mode != Mode::default()).then(|| {
            Record::Config(raw(&ConfigBody {
                model: None,
                reasoning: None,
                mode: Some(mode),
            }))
        });
        let info = raw(&info);
        let cut = plan.cut;
        let synced = thread
            .with_log(move |log| {
                let entries = log.history.entries();
                let mut start = vec![Record::Prefix(prefix)];
                start.extend(compaction::offered_tools(entries).map(Record::ToolsOffered));
                start.push(Record::User(summary_item));
                start.push(Record::User(environment_item));
                start.extend(mode_record);
                start.extend(asked_before(entries, cut));
                let rejections = Rejections::read(&entries[..cut]).into_records();
                start.extend(rejections.into_iter().map(Record::Rejection));
                start.extend(acted_before(entries, cut));
                let changed = files::latest(&entries[..cut]).into_iter().cloned();
                start.extend(changed.map(Record::Changed));
                start.extend(
                    entries[cut..]
                        .iter()
                        .filter_map(|entry| kept(&entry.record)),
                );
                let compaction = record::Compaction { info, start };
                log.append(vec![Record::Compaction(compaction)], false)?;
                Ok(log.writer()?.sync())
            })
            .await
            .map_err(|error| Unreplaced::Log(log_failure(error)))?;
        self.wrote.set(true);

        let (logged, latest) = {
            let log = lock(&thread.log);
            (Logged::read(&log.history), held_blocks(&log.history))
        };
        let state = &mut *thread.state.borrow_mut();
        state.logged = logged;
        state.latest = latest;
        state.summary_failed = None;
        let front = self.refront(state).map_err(Unreplaced::Log)?;
        let log = lock(&thread.log);
        state.used = estimated(&log.history, &front);
        state.used_seq = last_seq(&log.history);
        Ok(Some(Replaced {
            summary,
            front,
            synced: synced.map_err(log_failure),
        }))
    }

    /// The summary of `plan`'s items, in one request on the turn's model with no tools. When a
    /// request overflows, its older half is summarized first and the newer half updates that
    /// summary. An item that overflows alone is shortened by half, down to
    /// `COMPACTION_SUMMARY_ITEM_MIN_CHARS`. `None` when the user interrupted.
    async fn summarize(
        &self,
        plan: &Plan,
        settings: &Settings,
        instructions: Option<&str>,
        usage: &Cell<Option<Usage>>,
    ) -> Result<Option<String>, Failure> {
        let front = responses::encode_prefix(&responses::Prefix {
            model: &settings.model,
            effort: settings.effort.as_deref(),
            prompt_cache_key: None,
            system_prompt: compaction::SYSTEM_PROMPT,
            tools: &[],
        });
        if !self.warmed().await {
            return Ok(None);
        }
        let mut previous = plan.previous.clone();
        // Each with the most characters its items may have. The next one to summarize is the last.
        let mut chunks = vec![(&plan.parts[..], usize::MAX)];
        while let Some((chunk, max)) = chunks.pop() {
            let parts: Vec<Cow<str>> = (chunk.iter())
                .map(|part| compaction::cut_middle(part, max))
                .collect();
            let text = compaction::request_text(&parts, previous.as_deref(), instructions);
            let items = [InputItem::Message {
                role: responses::Role::User,
                content: vec![Content::Text(text.into())],
            }];
            let request = Request {
                prefix: &front,
                items: &items,
            };
            let result = tokio::select! {
                result = self.thread.client.send(&request, |_| {}) => result,
                () = self.cancel.cancelled() => return Ok(None),
            };
            match result {
                Ok(finished) => {
                    usage.set(Some(add(usage.get().unwrap_or_default(), finished.usage)));
                    previous = Some(answer_text(&finished)?);
                }
                Err(error) if error.class == ErrorClass::ContextOverflow && chunk.len() > 1 => {
                    let (older, newer) = chunk.split_at(chunk.len() / 2);
                    chunks.extend([(newer, max), (older, max)]);
                }
                Err(error) if error.class == ErrorClass::ContextOverflow => {
                    let sent = max.min(chunk[0].chars().count());
                    if sent <= COMPACTION_SUMMARY_ITEM_MIN_CHARS {
                        return Err(error.into());
                    }
                    let max = (sent / 2).max(COMPACTION_SUMMARY_ITEM_MIN_CHARS);
                    chunks.push((chunk, max));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(previous)
    }

    /// The front of the turn's requests from the history's prefix, with the turn's model.
    fn refront(&self, state: &State) -> Result<Front, Failure> {
        let log = lock(&self.thread.log);
        let prefix = log.history.prefix().expect("a compaction writes a prefix");
        encode_front(prefix, &state.turn_settings())
    }
}

/// The tokens of a request with `front` and the whole `history`, for a history whose size no
/// provider reported yet.
pub(super) fn estimated(history: &History, front: &Front) -> u64 {
    let items = history.entries().iter();
    let items: u64 = items.map(|entry| compaction::estimate(&entry.record)).sum();
    front.bytes.len() as u64 / 4 + items
}

/// The `Asked` records before `cut` that the Auto reviewer still reads, oldest first.
fn asked_before(entries: &[Entry], cut: usize) -> Vec<Record> {
    let mut last = LastAsked::default();
    let mut asked: Vec<Record> = (entries.iter().enumerate().rev())
        .filter_map(|(index, entry)| match &entry.record {
            Record::Asked(asked) if last.takes(asked) => Some((index, asked)),
            _ => None,
        })
        .filter(|(index, _)| *index < cut)
        .map(|(_, asked)| Record::Asked(asked.clone()))
        .collect();
    asked.reverse();
    asked
}

/// A record of the tail a compaction keeps, as it keeps it. A tool result past
/// `COMPACTION_TAIL_RESULT_MAX_BYTES` keeps the start and end of each of its texts. The prefix
/// environment item and offered tools are written anew in front of the tail.
fn kept(record: &Record) -> Option<Record> {
    match record {
        Record::Prefix(_) | Record::Compaction(_) | Record::ToolsOffered(_) => None,
        // The Auto reviewer finds the turn's first call by it. Its token counts are of the
        // history before the compaction.
        Record::TurnEnd(end) => Some(Record::TurnEnd(TurnEnd {
            used: None,
            used_seq: None,
            summary_failed: None,
            ..end.clone()
        })),
        Record::User(body) if compaction::is_environment(body) => None,
        Record::ToolResult(result)
            if result.item.get().len() > COMPACTION_TAIL_RESULT_MAX_BYTES =>
        {
            let item = shortened(&result.item).unwrap_or_else(|| result.item.clone());
            Some(Record::ToolResult(ToolResult {
                item,
                ..result.clone()
            }))
        }
        record => Some(record.clone()),
    }
}

/// A stored tool result whose texts keep only their first and last
/// `COMPACTION_SUMMARY_RESULT_MAX_CHARS / 2` characters.
fn shortened(item: &RawValue) -> Option<Box<RawValue>> {
    #[derive(Deserialize)]
    struct Stored<'a> {
        #[serde(borrow)]
        call_id: Cow<'a, str>,
        #[serde(default, borrow)]
        namespace: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        name: Cow<'a, str>,
        #[serde(borrow)]
        output: StoredOutput<'a>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredOutput<'a> {
        Text(String),
        Parts(#[serde(borrow)] Vec<PartBody<'a>>),
    }
    let cut = |text: &str| {
        let text = compaction::cut_middle(text, COMPACTION_SUMMARY_RESULT_MAX_CHARS);
        PartBody::InputText {
            text: Cow::Owned(text.into_owned()),
        }
    };
    let stored: Stored = serde_json::from_str(item.get()).ok()?;
    let parts: Vec<PartBody> = match stored.output {
        StoredOutput::Text(text) => vec![cut(&text)],
        StoredOutput::Parts(parts) => (parts.into_iter())
            .map(|part| match part {
                PartBody::InputText { text } => cut(&text),
                image => image,
            })
            .collect(),
    };
    Some(output_body(
        &stored.call_id,
        stored.namespace.as_deref(),
        &stored.name,
        &parts,
    ))
}

/// The text of a finished answer's messages, which must have some, be complete and hold no
/// refusal.
fn answer_text(finished: &Finished) -> Result<String, Failure> {
    if finished.status != Status::Completed {
        return Err(Failure::internal("The summary request ended incomplete."));
    }
    let mut texts = Vec::new();
    for item in &finished.items {
        if let ItemView::Message { text, refused } = responses::view(item)? {
            if refused {
                return Err(Failure::internal("The model refused to write the summary."));
            }
            texts.push(text);
        }
    }
    let text = texts.join("\n");
    match text.trim().is_empty() {
        true => Err(Failure::internal("The summary request returned no text.")),
        false => Ok(text),
    }
}

fn add(a: Usage, b: Usage) -> Usage {
    Usage {
        uncached_input: a.uncached_input + b.uncached_input,
        cached_input: a.cached_input + b.cached_input,
        output: a.output + b.output,
        reasoning: a.reasoning + b.reasoning,
    }
}

fn nothing_to_compact() -> Failure {
    Failure::internal("The thread has nothing to compact yet.")
}
