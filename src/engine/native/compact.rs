//! A turn's compactions: the summary request and the `compaction` record that replaces the
//! history. `engine::compaction` decides when and where to cut.

use std::borrow::Cow;
use std::cell::Cell;
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::bodies::{
    ConfigBody, Front, PartBody, encode_front, message_body, output_body, prefix_body,
    prefix_offers, stored_offers, tools_offered,
};
use super::images::{images_of, left_out};
use super::review::acted_before;
use super::{Entry, History, Logged, Turn, held_blocks, last_seq, lock, log_failure, raw};
use crate::acp::ErrorClass;
use crate::approvals::{Mode, Rejections, files};
use crate::engine::background;
use crate::engine::compaction::{self, Attempts, Group, Plan, Size};
use crate::engine::log::read_failure;
use crate::engine::{CompactionState, Event, Failure, Settings, Sink, Stop, new_id};
use crate::limits::{
    COMPACTION_SUMMARY_ITEM_MIN_CHARS, COMPACTION_SUMMARY_RESULT_MAX_CHARS,
    COMPACTION_TAIL_RESULT_MAX_BYTES,
};
use crate::mcp::toolbox::Offers;
use crate::model::responses::{self, Content, Finished, InputItem, ItemView, Request, Status};
use crate::model::{Credentials, ModelError, Unsent, Usage};
use crate::prompt::repeats::hash;
use crate::session::history::Ahead;
use crate::session::record::{self, Body, Record, Recovery, SummarySpan, ToolResult, TurnEnd};

/// What takes the place of an image a compaction takes out of a tool result.
const IMAGE_REMOVED: &str = "[An image was here. A compaction removed it.]";

/// What a turn did so far to make its next request fit. An answered request starts over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fit {
    Unchecked,
    /// The request may go out, compacted or not. Only the provider can say that it is too large.
    Checked,
    /// The provider refused it and the thread was compacted. A 2nd refusal is final.
    Retried,
}

/// What `make_room` leaves a turn to do.
pub(super) enum Room {
    Send,
    /// Take the steering messages that came meanwhile, and ask again. After a compaction with the
    /// front that the turn's requests use from now on.
    Again(Option<Front>),
    Cancelled,
}

/// How a compaction ended, when the log could be written.
enum Compacted {
    Done(Front),
    Cancelled,
    /// No summary could be had, so the thread keeps its old history.
    Failed(Failure),
}

/// What a compaction's summary requests did.
#[derive(Default)]
struct Requests {
    /// At least one went out, so the client was told of the compaction.
    sent: Cell<bool>,
    usage: Cell<Option<Usage>>,
}

/// A history `replace_history` replaced.
struct Replaced {
    summary: String,
    /// `None` when the user interrupted the read of the new prefix. The record counts then too, and
    /// when the read failed.
    front: Result<Option<Front>, Failure>,
    /// The sync of the `compaction` record. The record counts also when it failed: a resume
    /// reads it.
    synced: Result<(), Failure>,
}

/// Why `replace_history` left the old history.
enum Unreplaced {
    /// There is no summary, or none that fits the history.
    NoSummary(Failure),
    /// The `compaction` record could not be written.
    Log(Failure),
}

/// What a compaction keeps of the history from its cut on. It is read before the summary request,
/// so a log that cannot be read costs no request.
struct Rest {
    tail: Vec<Record>,
    /// `acted_before`.
    acted: Vec<Record>,
    /// The files the agent changed before the cut.
    changed: Vec<Record>,
    /// The MCP tools the prefix offers.
    in_prefix: Offers,
    /// How many entries the history had then.
    read: usize,
    ends: Option<Ends>,
}

/// The `seq` of the first entry a compaction keeps and of the last one it read. When they are at
/// other places in the history, so is all that the compaction planned.
type Ends = [Option<u64>; 2];

fn ends(entries: &[Entry], cut: usize, read: usize) -> Option<Ends> {
    let entries = entries.get(..read)?;
    Some([entries.get(cut), entries.last()].map(|entry| entry.map(|entry| entry.seq)))
}

impl Rest {
    fn read(history: &History, cut: usize, all_images: bool) -> io::Result<Rest> {
        let entries = history.entries();
        let last_round = match all_images {
            true => entries.len(),
            false => last_round(entries),
        };
        let mut items = history.ahead(&entries[cut..]);
        let tail = (entries.iter().enumerate().skip(cut))
            .filter_map(|(index, entry)| kept(&mut items, entry, index >= last_round).transpose())
            .collect::<io::Result<Vec<Record>>>()?;
        let changed = (files::latest(&entries[..cut]).into_iter())
            .map(|changed| changed.clone().try_map(|lines| history.read(&lines)))
            .map(|changed| changed.map(Record::Changed))
            .collect::<io::Result<Vec<Record>>>()?;
        Ok(Rest {
            tail,
            acted: acted_before(history, cut)?,
            changed,
            in_prefix: prefix_offers(history.read_prefix()?.as_deref()),
            read: entries.len(),
            ends: ends(entries, cut, entries.len()),
        })
    }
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
    /// A failed request's error for the user. When the thread sends images of tool results and
    /// the provider refused the request for good, one of them may be why, and it would be in every
    /// later request too. So would one whose file cannot be read. A log that cannot be read stops `/compact` as well.
    pub(super) fn name_way_out(&self, error: ModelError) -> Failure {
        let no_way = error.unsent == Some(Unsent::Way);
        let refused = error.class == ErrorClass::Internal && !error.retryable && !no_way;
        let log = self.thread.paths.log();
        let in_log = error.message.contains(&*log.to_string_lossy());
        let failure = Failure::from(error);
        if !refused || in_log || !has_result_images(lock(&self.thread.log).history.entries()) {
            return failure;
        }
        let message = format!(
            "{}. If an image in a tool result is the cause, /compact removes those images.",
            failure.message.trim_end_matches('.')
        );
        Failure { message, ..failure }
    }

    /// The turn of `/compact`: logs a changed setting as a turn does, then compacts.
    pub(super) async fn run_compact(&self, instructions: Option<&str>) -> Result<Stop, Failure> {
        let thread = self.thread;
        if !self.lock_log().await? {
            return Ok(Stop::Cancelled);
        }
        if lock(&thread.log).history.prefix().is_none() {
            return Err(nothing_to_compact());
        }
        self.show_exits().await?;
        let Some(prefix) = self.catch_up().await? else {
            return Ok(Stop::Cancelled);
        };
        self.front(prefix, Offers::default()).await?;
        match self.compact("request", instructions).await? {
            Compacted::Done(_) if !self.cancel.is_cancelled() => Ok(Stop::EndTurn),
            Compacted::Done(_) | Compacted::Cancelled => Ok(Stop::Cancelled),
            Compacted::Failed(failure) => Err(failure),
        }
    }

    /// Decides whether the thread compacts before its next request, and does it. `refusal` is the
    /// provider's answer that the last try of the request does not fit.
    ///
    /// An estimate compacts at most once per request, and the request goes out whatever came of
    /// it. A refusal compacts once too. When that makes no room, the turn fails with the refusal.
    pub(super) async fn make_room(
        &self,
        fit: &mut Fit,
        refusal: Option<Failure>,
    ) -> Result<Room, Failure> {
        let thread = self.thread;
        let model = thread.state.borrow().turn_settings().model;
        let context = self.context();
        let reason = match (&refusal, *fit) {
            (Some(_), _) => {
                let overflow = Recovery::Overflow { model, context };
                self.recovery(overflow).await?;
                "overflow"
            }
            (None, Fit::Unchecked) => {
                let (used, used_seq) = {
                    let state = thread.state.borrow();
                    (state.used, state.used_seq)
                };
                let size = Size {
                    model: &model,
                    window: self.window(),
                    context,
                    used,
                    used_seq,
                };
                let (due, lower) = {
                    let log = lock(&thread.log);
                    let attempts = Attempts::read(log.history.entries());
                    (attempts.due(&size), attempts.lower(&size))
                };
                if let Some(lower) = lower {
                    self.recovery(lower).await?;
                }
                if !due {
                    return Ok(Room::Send);
                }
                "auto"
            }
            (None, _) => return Ok(Room::Send),
        };
        if let (Some(refusal), Fit::Retried) = (&refusal, *fit) {
            return Err(refusal.clone());
        }
        *fit = match refusal {
            Some(_) => Fit::Retried,
            None => Fit::Checked,
        };
        match (self.compact(reason, None).await?, refusal) {
            (Compacted::Done(front), _) => Ok(Room::Again(Some(front))),
            (Compacted::Cancelled, _) => Ok(Room::Cancelled),
            (Compacted::Failed(failure), Some(refusal)) => Err(Failure {
                message: format!(
                    "{}. Compacting the thread failed too: {}",
                    refusal.message.trim_end_matches('.'),
                    failure.message
                ),
                ..refusal
            }),
            (Compacted::Failed(_), None) => Ok(Room::Again(None)),
        }
    }

    /// The model's context window, or the route's own limit when the model's is unknown.
    fn window(&self) -> u64 {
        match self.sink.window() {
            0 => self.thread.shared.config.api.unknown_window(),
            window => window,
        }
    }

    /// The tokens of the next request: the last request's reported usage and the estimate of the
    /// records written and staged since.
    fn context(&self) -> u64 {
        let (used, used_seq) = {
            let state = self.thread.state.borrow();
            (state.used, state.used_seq)
        };
        let since = compaction::estimate_after(lock(&self.thread.log).history.entries(), used_seq);
        let staged: u64 = (self.pending.borrow().iter())
            .map(|pending| compaction::estimate(&pending.record))
            .sum();
        used + since + staged
    }

    /// Replaces the history before a cut with a summary, and reports it with
    /// `Event::Compaction`. The new input the turn staged stays staged. `reason` goes into the
    /// record.
    async fn compact(
        &self,
        reason: &str,
        instructions: Option<&str>,
    ) -> Result<Compacted, Failure> {
        let keep = compaction::budget(self.window()).keep;
        let asked = reason == "request";
        let cancel = self.cancel.clone();
        let plan = move |history: &History| {
            let plan = match compaction::plan(history, keep, &cancel)? {
                None if asked && has_result_images(history.entries()) => {
                    compaction::keep_all(history).map(Some)
                }
                plan => Ok(plan),
            }?;
            plan.map(|plan| Ok((Rest::read(history, plan.cut, asked)?, plan)))
                .transpose()
        };
        let plan = self.uninterrupted(self.thread.read_log(plan)).await;
        if self.cancel.is_cancelled() {
            return Ok(Compacted::Cancelled);
        }
        let Some((rest, plan)) = plan.transpose()?.flatten() else {
            return Ok(Compacted::Failed(nothing_to_compact()));
        };
        let id = new_id();
        let requests = Requests::default();
        let info = CompactionInfo {
            id: &id,
            reason,
            instructions,
        };
        let result = self.replace_history(plan, rest, info, &requests).await;
        if let Some(usage) = requests.usage.get() {
            self.summary_usage(usage);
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
        let completed = matches!(state, CompactionState::Completed { .. });
        // Parts that earlier tries paid for can make a summary without a request.
        if completed && !requests.sent.replace(true) {
            let state = CompactionState::InProgress;
            self.emit(Event::Compaction { id: &id, state });
        }
        if requests.sent.get() {
            self.emit(Event::Compaction { id: &id, state });
        }
        match result {
            Ok(Some(Replaced { front, synced, .. })) => {
                if !matches!(front, Ok(Some(_))) {
                    // The next turn then estimates it, where the old size could compact again.
                    self.thread.state.borrow_mut().used = 0;
                }
                synced?;
                let Some(front) = front? else {
                    return Ok(Compacted::Cancelled);
                };
                self.restore_staged()?;
                Ok(Compacted::Done(front))
            }
            Ok(None) => Ok(Compacted::Cancelled),
            Err(Unreplaced::NoSummary(failure)) => Ok(Compacted::Failed(failure)),
            Err(Unreplaced::Log(failure)) => Err(failure),
        }
    }

    fn summary_usage(&self, usage: Usage) {
        let used = self.thread.state.borrow().used;
        self.emit(Event::Usage {
            usage,
            used,
            turn_end: false,
        });
    }

    /// Summarizes the history before `plan.cut`, unless it has nothing to summarize, then writes
    /// the `compaction` record: the rebuilt prefix with the instruction files read again and the
    /// MCP tools the old one had, the MCP tools offered since, the summary with the user's own
    /// messages, a new environment item, the mode, the open background commands, and the kept tail
    /// without the images `kept` takes out. `None` when the user interrupted.
    async fn replace_history(
        &self,
        plan: Plan,
        rest: Rest,
        info: CompactionInfo<'_>,
        requests: &Requests,
    ) -> Result<Option<Replaced>, Unreplaced> {
        let thread = self.thread;
        let settings = thread.state.borrow().turn_settings();
        let tools = settings.tools;
        let summary = match plan.parts.is_empty() {
            true => {
                Some((plan.previous.clone()).unwrap_or_else(|| compaction::NO_SUMMARY.to_owned()))
            }
            false => (self.summarize(&plan, &settings, &info, requests).await)
                .map_err(Unreplaced::NoSummary)?,
        };
        let Some(summary) = summary else {
            return Ok(None);
        };
        let (system_prompt, environment) = thread.read_front(tools);
        let Some(environment) = self.uninterrupted(environment).await else {
            return Ok(None);
        };
        let system_prompt = system_prompt.await.expect("the prompt's reader sends it");
        let environment = background::with_running(environment, &thread.context.commands.running());
        let (prefix, found) = {
            let in_prefix =
                |namespace: &str, name: &str| rest.in_prefix.get(namespace, name).is_some();
            thread.mcp.with_offers(|offers| {
                let kept = stored_offers(offers, in_prefix);
                let found = stored_offers(offers, |namespace, name| !in_prefix(namespace, name));
                let id = thread.paths.id();
                let t3_code = thread.context.commands.t3_code();
                let prefix = prefix_body(&settings, &system_prompt, id, kept, t3_code);
                (prefix, tools_offered(&found))
            })
        };
        let summary_text = compaction::summary_message(&summary);
        let environment_item = message_body("developer", &[PartBody::text(&environment)]);
        let info = raw(&info);
        let cut = plan.cut;
        let window = {
            let log = lock(&thread.log);
            let refused = Attempts::read(log.history.entries()).refused(&settings.model);
            match (self.sink.window(), refused) {
                (0, Some(refused)) => refused,
                (window, refused) => window.min(refused.unwrap_or(window)),
            }
        };
        let known = thread.state.borrow().logged.prefix.clone();
        let read = |history: &History| {
            let prefix = history.read_prefix()?;
            let prefix = prefix.expect("a compaction writes a prefix");
            Ok((prefix, Logged::read(history, None)?, held_blocks(history)))
        };
        let (synced, read) = thread
            .read_after(read, move |log| {
                let entries = log.history.entries();
                let Rest {
                    mut tail,
                    acted,
                    changed,
                    read,
                    ends: planned,
                    ..
                } = rest;
                if ends(entries, cut, read) != planned {
                    let changed = "the thread's history changed during the compaction";
                    return Err(Unreplaced::NoSummary(Failure::internal(changed)));
                }
                // What the thread logged since has no request items, so this reads no file.
                let mut items = log.history.ahead(&entries[read..]);
                for entry in &entries[read..] {
                    let kept = kept(&mut items, entry, true).map_err(read_failure);
                    tail.extend(kept.map_err(Unreplaced::Log)?);
                }
                // The turn does not know of a change `log_settings` wrote since it started.
                let logged = Logged::read(&log.history, known)
                    .map_err(|error| Unreplaced::Log(read_failure(error)))?;
                let mut around = vec![Record::User(environment_item)];
                around.extend((logged.mode != Mode::default()).then(|| {
                    Record::Config(raw(&ConfigBody {
                        mode: Some(logged.mode),
                        ..ConfigBody::default()
                    }))
                }));
                around.extend(logged.told_record());
                let rest: u64 = (found.iter().chain(&around).chain(&tail))
                    .map(compaction::estimate)
                    .sum();
                let texts = (prefix.get().len() + summary_text.len()) as u64 / 4;
                let limit = compaction::words_limit(window, rest + texts);
                let words = compaction::user_words(&entries[..cut], limit);
                let mut parts = vec![PartBody::text(&summary_text)];
                parts.extend(words.text.as_deref().map(PartBody::text));

                let mut start = vec![Record::Prefix(prefix)];
                start.extend(found);
                start.push(Record::User(message_body("user", &parts)));
                start.extend(around);
                start.extend(compaction::asked_before(entries, cut, &words.kept));
                let rejections = Rejections::read(&entries[..cut]).into_records();
                start.extend(rejections.into_iter().map(Record::Rejection));
                start.extend(background::carried(entries, cut));
                let left_out = left_out(entries);
                if !left_out.is_empty() {
                    let mut names: Vec<String> = left_out.into_iter().collect();
                    names.sort();
                    start.push(Record::ImagesLeftOut(names));
                }
                start.extend(acted);
                start.extend(changed);
                start.extend(tail);
                let compaction = record::Compaction { info, start };
                log.append(vec![Record::Compaction(compaction)], false)
                    .and_then(|()| Ok(log.writer()?.sync()))
                    .map_err(|error| Unreplaced::Log(log_failure(error)))
            })
            .await?;
        self.wrote.set(true);

        let front = self.read_in_time(read).await.and_then(|read| {
            let Some((prefix, logged, latest)) = read else {
                return Ok(None);
            };
            let state = &mut *thread.state.borrow_mut();
            state.logged = logged;
            state.latest = latest;
            let api = thread.shared.config.api;
            let front = encode_front(&prefix, &state.turn_settings(), self.sink.efforts(), api)?;
            let log = lock(&thread.log);
            state.used = estimated(&log.history, &front);
            state.used_seq = last_seq(&log.history);
            Ok(Some(front))
        });
        Ok(Some(Replaced {
            summary,
            front,
            synced: synced.map_err(log_failure),
        }))
    }

    /// The summary of `plan`'s items, in one request on the turn's model with no tools. A request
    /// that overflows, or that the thread already sent, is asked for in smaller parts: its older
    /// half first, and the newer half updates that summary. A group alone is shortened by half,
    /// down to `COMPACTION_SUMMARY_ITEM_MIN_CHARS`. When all of that was sent before, it starts
    /// over once with the requests that got no answer. `None` when the user interrupted.
    async fn summarize(
        &self,
        plan: &Plan,
        settings: &Settings,
        info: &CompactionInfo<'_>,
        requests: &Requests,
    ) -> Result<Option<String>, Failure> {
        let effort = settings.effort.as_deref();
        let front = self.thread.client.encode_prefix(&responses::Prefix {
            model: &settings.model,
            effort,
            prompt_cache_key: None,
            system_prompt: compaction::SYSTEM_PROMPT,
            tools: &[],
            uncached: self.thread.client.can_skip_cache(&settings.model),
        });
        let context = self.context();
        let prepare = |chunk: &[Group], max, previous: Option<&str>| {
            let parts: Vec<Cow<str>> = (chunk.iter()).flat_map(|group| group.lines(max)).collect();
            let text = compaction::request_text(&parts, previous, &plan.words, info.instructions);
            let request = hash(&[&settings.model, effort.unwrap_or_default(), &text].join("\n"));
            (text, request)
        };
        let resume = || plan.resume(lock(&self.thread.log).history.entries(), prepare);
        let (mut through, mut previous) = resume();
        // The next group of items to summarize is last.
        let mut chunks = vec![(&plan.parts[through..], usize::MAX)];
        let mut started_over = false;
        while let Some((chunk, max)) = chunks.pop() {
            if chunk.is_empty() {
                break;
            }
            let (text, request) = prepare(chunk, max, previous.as_deref());
            let (sent_before, part) = {
                let log = lock(&self.thread.log);
                let attempts = Attempts::read(log.history.entries());
                let part = attempts.part(&request).map(str::to_owned);
                (attempts.requested(&request), part)
            };
            if part.is_some() {
                through += chunk.len();
                previous = part;
                continue;
            }
            let overflow = if sent_before {
                None
            } else {
                if !self.warmed().await || self.cancel.is_cancelled() {
                    return Ok(None);
                }
                self.recovery(Recovery::Summary {
                    request: request.clone(),
                    context,
                })
                .await?;
                // After the record, so the log has a turn for every compaction the client saw.
                if !requests.sent.replace(true) {
                    let state = CompactionState::InProgress;
                    self.emit(Event::Compaction { id: info.id, state });
                }
                let items = [InputItem::Message {
                    role: responses::Role::User,
                    content: vec![Content::Text(text.into())],
                }];
                // Set also when it only thinks and shows nothing, because that costs tokens too.
                let model_began = Cell::new(false);
                let sent = Request {
                    prefix: &front,
                    items: &items,
                };
                let result = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return Ok(None),
                    result = self.thread.client.send(&sent, |_| model_began.set(true)) => result,
                };
                match result {
                    Ok(finished) => {
                        if chunks.is_empty() {
                            requests.usage.set(Some(finished.usage));
                        } else {
                            self.summary_usage(finished.usage);
                        }
                        let summary = match answer_text(&finished) {
                            Ok(summary) => summary,
                            Err(failure) => {
                                self.recovery(Recovery::Refused { request }).await?;
                                return Err(failure);
                            }
                        };
                        if !chunks.is_empty() {
                            let summary = summary.clone();
                            let span = SummarySpan {
                                start: through,
                                end: through + chunk.len(),
                                limit: (max != usize::MAX).then_some(max),
                            };
                            self.recovery(Recovery::Part {
                                request,
                                summary,
                                span: Some(span),
                            })
                            .await?;
                        }
                        through += chunk.len();
                        previous = Some(summary);
                        continue;
                    }
                    Err(error) if error.class == ErrorClass::ContextOverflow => {
                        self.recovery(Recovery::Refused { request }).await?;
                        Some(error)
                    }
                    Err(error) => {
                        if unpaid(&error, model_began.get()) {
                            self.recovery(Recovery::Unpaid { request }).await?;
                        }
                        return Err(error.into());
                    }
                }
            };
            if chunk.len() > 1 {
                let (older, newer) = chunk.split_at(chunk.len() / 2);
                chunks.extend([(newer, max), (older, max)]);
                continue;
            }
            let sent = max.min(chunk[0].chars());
            if sent <= COMPACTION_SUMMARY_ITEM_MIN_CHARS {
                let can_start_over =
                    Attempts::read(lock(&self.thread.log).history.entries()).can_start_over();
                if overflow.is_none() && can_start_over && !started_over {
                    self.recovery(Recovery::StartOver).await?;
                    started_over = true;
                    (through, previous) = resume();
                    chunks = vec![(&plan.parts[through..], usize::MAX)];
                    continue;
                }
                return Err(overflow.map_or_else(already_asked, Failure::from));
            }
            chunks.push((chunk, (sent / 2).max(COMPACTION_SUMMARY_ITEM_MIN_CHARS)));
        }
        Ok(previous)
    }

    async fn recovery(&self, recovery: Recovery) -> Result<(), Failure> {
        self.append(vec![Record::Recovery(recovery)], false).await
    }
}

/// The tokens of a request with `front` and the whole `history`, for a history whose size no
/// provider reported yet.
pub(super) fn estimated(history: &History, front: &Front) -> u64 {
    let items = history.entries().iter();
    let items: u64 = items.map(|entry| compaction::estimate(&entry.record)).sum();
    front.bytes.len() as u64 / 4 + items
}

/// Whether requests send an image of a tool result.
fn has_result_images(entries: &[Entry]) -> bool {
    let left_out = left_out(entries);
    let results = (entries.iter()).filter(|e| matches!(e.record, Record::ToolResult(_)));
    (results.flat_map(images_of)).any(|name| !left_out.contains(name))
}

/// Where the results of the last round of tool calls start. The model may not have seen them yet.
fn last_round(entries: &[Entry]) -> usize {
    let last_call = (entries.iter()).rposition(|e| matches!(e.record, Record::ToolCall(_)));
    last_call.map_or(0, |index| index + 1)
}

/// A record of the tail a compaction keeps, as it keeps it. A tool result past
/// `COMPACTION_TAIL_RESULT_MAX_BYTES` keeps the start and end of each of its texts, and one
/// without `images` holds a line of text for each image. So an image the provider refuses does
/// not stay in the thread. The prefix environment item, offered tools and images left out are
/// written anew in front of the tail.
fn kept(log: &mut Ahead, entry: &Entry, images: bool) -> io::Result<Option<Record>> {
    Ok(match &entry.record {
        Record::Prefix(_)
        | Record::Compaction(_)
        | Record::ToolsOffered(_)
        | Record::Recovery(_)
        | Record::ImagesLeftOut(_) => None,
        // The Auto reviewer finds the turn's first call by it. Its token counts are of the
        // history before the compaction.
        Record::TurnEnd(end) => Some(Record::TurnEnd(TurnEnd {
            used: None,
            used_seq: None,
            ..end.clone()
        })),
        Record::User(item) if item.environment => None,
        Record::ToolResult(result) => {
            let long = result.item.bytes() > COMPACTION_TAIL_RESULT_MAX_BYTES;
            let item = log.item(&result.item)?;
            let short = match long || !(images || result.item.image_files().is_empty()) {
                true => shortened(&item, long, images),
                false => None,
            };
            Some(Record::ToolResult(ToolResult {
                call_id: result.call_id.clone(),
                item: short.unwrap_or(item),
                interrupted: result.interrupted,
                failed: result.failed,
                raw_output: None,
            }))
        }
        _ => Some(log.record(entry)?),
    })
}

/// A stored tool result whose texts keep only their first and last
/// `COMPACTION_SUMMARY_RESULT_MAX_CHARS / 2` characters if it is `long`, and which keeps its
/// images only with `images`.
fn shortened(item: &RawValue, long: bool, images: bool) -> Option<Box<RawValue>> {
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
        let max = match long {
            true => COMPACTION_SUMMARY_RESULT_MAX_CHARS,
            false => usize::MAX,
        };
        let text = compaction::cut_middle(text, max);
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
                PartBody::InputImage { .. } if !images => PartBody::text(IMAGE_REMOVED),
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

/// Whether a failed request cost nothing and may work later as it is: the provider got no
/// request, or turned it away before it wrote anything because of the account or its own load.
fn unpaid(error: &ModelError, model_began: bool) -> bool {
    let turned_away = matches!(
        error.class,
        ErrorClass::Auth | ErrorClass::UsageLimit | ErrorClass::RateLimit | ErrorClass::Overloaded
    );
    let not_answered = error.before_stream && (error.retryable || error.unsent.is_some());
    !model_began && (turned_away || not_answered)
}

fn already_asked() -> Failure {
    Failure::internal(
        "Every way to summarize this thread was tried and failed. Run /compact with instructions for another summary.",
    )
}

fn nothing_to_compact() -> Failure {
    Failure::internal("The thread has nothing to compact yet.")
}
