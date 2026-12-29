//! What compaction on the native routes decides from a thread's history: when to compact,
//! where to cut, and the text of the summary request ("Compaction" in
//! `reference/native-routes.md`). A port of `shouldCompact`, `findCutPoint` and the summary
//! prompts of lunR's `compaction.ts` at `4b03013b`. `native::compact` sends the request and
//! writes the compaction.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::background;
use super::native::{Entry, History};
use crate::approvals::LastAsked;
use crate::limits::{
    COMPACTION_CEILING_TOKENS, COMPACTION_KEEP_MAX_PERCENT, COMPACTION_KEEP_TOKENS,
    COMPACTION_RESERVE_MAX_PERCENT, COMPACTION_RESERVE_TOKENS, COMPACTION_RETRY_RESERVE_PERCENT,
    COMPACTION_RETRY_TOKENS, COMPACTION_SUMMARY_RESULT_MAX_CHARS, COMPACTION_WORDS_MAX_PERCENT,
    COMPACTION_WORDS_TOKENS,
};
use crate::model::responses::{self, ItemView};
use crate::session::record::{self, Asked, Body, Record, Recovery};
use crate::tools::CancelSignal;

/// The estimate of one image, lunR's.
pub const IMAGE_TOKENS: u64 = 1_200;

/// The system prompt of the summary request.
pub const SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user, each with the reason the user gave, in the user's own words where they are short]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [The reason for it, in the user's own words where they gave one and it is short, and what was rejected]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

const UPDATE_PROMPT: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered, each with the reason the user gave, in the user's own words where they are short]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [The reason for it, in the user's own words where they gave one and it is short, and what was rejected] (preserve all previous with their reasons, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

/// What a summary request says when the user's own messages stay next to the summary.
const WORDS_KEPT: &str = "The user's own messages are kept word for word next to this summary: the first one and the newest ones, as far as there is room. So do not copy them out. Older ones may be left out, so still put every fact, constraint and reason the user gave in its section.";

/// The same for a first message the user did not send.
const OPENING_KEPT: &str = "The conversation's first message, which another agent or a feature sent, is kept word for word next to this summary, as far as there is room. So do not copy it out. Later messages from agents and features are not kept, so put what they say in the summary.";

/// What the history says before the user's own messages.
const WORDS_LEAD: &str = "These are the user's own messages from before this point, word for word, oldest first. They are here so that nothing the user said is lost. Some between the first and the newest ones may be left out. They were handled as far as the summary describes. What it lists as open still is, and none of them is a new request.";

/// What the history says before a first message the user did not send.
const OPENING_LEAD: &str = "This is the first message of the thread, word for word. Another agent, a schedule or a feature sent it, not the user. It is here because it states the task. It was handled as far as the summary describes, and it is not a new request.";

/// The tag of a first message the user did not send.
const OPENING: &str = "first_message";

/// The fewest tokens a message is cut to. A compaction with room for less keeps none.
const WORDS_MIN_TOKENS: u64 = 100;

/// The summary of a compaction with nothing to summarize.
pub const NO_SUMMARY: &str =
    "Nothing was summarized. The compaction only removed the images from tool results.";

/// What the history's summary item says before the summary.
const SUMMARY_LEAD: &str =
    "The conversation history before this point was compacted into the following summary:";

/// The reserve below the window, the tail to keep and the user's messages to keep from before
/// it, for a model's window. 0 is a window cielR does not know, which keeps the defaults.
#[derive(Debug, PartialEq, Eq)]
pub struct Budget {
    pub reserve: u64,
    pub keep: u64,
    pub words: u64,
}

pub fn budget(window: u64) -> Budget {
    let capped = |tokens: u64, percent: u64| match window {
        0 => tokens,
        window => tokens.min(window * percent / 100),
    };
    Budget {
        reserve: capped(COMPACTION_RESERVE_TOKENS, COMPACTION_RESERVE_MAX_PERCENT),
        keep: capped(COMPACTION_KEEP_TOKENS, COMPACTION_KEEP_MAX_PERCENT),
        words: capped(COMPACTION_WORDS_TOKENS, COMPACTION_WORDS_MAX_PERCENT),
    }
}

/// Tokens of the user's messages a compaction may keep, when the rest of the new history takes
/// `rest`: at most half of what is left below the size where the next compaction starts.
pub fn words_limit(window: u64, rest: u64) -> u64 {
    let budget = budget(window);
    let next = match window {
        0 => COMPACTION_CEILING_TOKENS,
        window => (window - budget.reserve).min(COMPACTION_CEILING_TOKENS),
    };
    budget.words.min(next.saturating_sub(rest) / 2)
}

/// The size of the next request, for `Attempts::due`.
#[derive(Debug, Clone, Copy)]
pub struct Size<'a> {
    pub model: &'a str,
    /// The model's window, 0 when cielR does not know it.
    pub window: u64,
    /// Its tokens: `used` and an estimate of what came since.
    pub context: u64,
    /// The size the provider reported last, and the last record it counts.
    pub used: u64,
    pub used_seq: u64,
}

/// What a thread's log says about making room, from the `Recovery` records since its last
/// compaction. It is all a turn knows about earlier tries, its own included.
#[derive(Debug, Default)]
pub struct Attempts<'a> {
    /// The smallest request refused on each model, until the provider answers another one.
    refused: HashMap<&'a str, u64>,
    /// The summary requests that went out since the last `Recovery::StartOver`, and the ones
    /// that never bring a summary.
    requested: HashSet<&'a str>,
    never: HashSet<&'a str>,
    /// The summary each request for a part of the history brought.
    parts: HashMap<&'a str, &'a str>,
    /// Those the provider turned away unpaid in a turn that has not ended.
    unpaid: HashSet<&'a str>,
    /// The last summary request and the lowest context size since then.
    last: Option<(u64, u64)>,
}

impl<'a> Attempts<'a> {
    pub fn read(entries: &'a [Entry]) -> Attempts<'a> {
        let mut attempts = Attempts::default();
        for entry in entries {
            match &entry.record {
                Record::Recovery(Recovery::Overflow { model, context }) => {
                    let smallest = attempts.refused.entry(model).or_insert(*context);
                    *smallest = (*smallest).min(*context);
                }
                Record::Recovery(Recovery::Summary { request, context }) => {
                    attempts.requested.insert(request);
                    attempts.last = Some((entry.seq, *context));
                }
                Record::Recovery(Recovery::Lower { context }) => {
                    if let Some((_, at)) = &mut attempts.last {
                        *at = (*at).min(*context);
                    }
                }
                Record::Recovery(Recovery::Unpaid { request }) => {
                    attempts.requested.remove(request.as_str());
                    attempts.unpaid.insert(request);
                }
                Record::Recovery(Recovery::Refused { request }) => {
                    attempts.never.insert(request);
                }
                Record::Recovery(Recovery::Part {
                    request, summary, ..
                }) => {
                    attempts.parts.insert(request, summary);
                }
                Record::Recovery(Recovery::StartOver) => attempts.requested.clear(),
                Record::TurnEnd(end) => {
                    attempts.unpaid.clear();
                    if let Some((seq, at)) = &mut attempts.last
                        && end.used_seq.unwrap_or(entry.seq) > *seq
                        && let Some(used) = end.used.filter(|used| *used > 0)
                    {
                        *at = (*at).min(used);
                    }
                }
                Record::Assistant(_) | Record::Thinking(_) | Record::ToolCall(_) => {
                    attempts.refused.clear();
                }
                _ => {}
            }
        }
        attempts
    }

    /// Whether the thread already sent this summary request, so it must ask another way.
    pub fn requested(&self, request: &str) -> bool {
        self.requested.contains(request)
            || self.never.contains(request)
            || self.unpaid.contains(request)
    }

    /// The summary this request for a part of the history already brought.
    pub fn part(&self, request: &str) -> Option<&'a str> {
        self.parts.get(request).copied()
    }

    /// Whether a request that brought no summary may bring one when it goes out again.
    pub fn can_start_over(&self) -> bool {
        (self.requested.iter())
            .any(|request| !self.never.contains(request) && !self.parts.contains_key(request))
    }

    /// The size of the request to `model` that the provider refused, if it answered none since.
    pub fn refused(&self, model: &str) -> Option<u64> {
        self.refused.get(model).copied()
    }

    /// A lower report between tool rounds would otherwise be lost at the next answer.
    pub fn lower(&self, size: &Size<'_>) -> Option<Recovery> {
        let (seq, at) = self.last?;
        (size.used_seq > seq && size.used > 0 && size.used < at)
            .then_some(Recovery::Lower { context: size.used })
    }

    /// Whether to compact before a request of `size`: the provider refused one that was no
    /// larger, or the size passes a limit and, after a summary that failed, grew since.
    pub fn due(&self, size: &Size<'_>) -> bool {
        if (self.refused(size.model)).is_some_and(|at| size.context >= at) {
            return true;
        }
        let Some(growth) = growth_to_retry(size.context, size.window) else {
            return false;
        };
        self.last.is_none_or(|(seq, at)| {
            // The provider may since have reported that the estimate was too high.
            let at = match size.used_seq > seq && size.used > 0 {
                true => at.min(size.used),
                false => at,
            };
            size.context.saturating_sub(at) >= growth
        })
    }
}

/// How much a context of `context` tokens must grow after a failed summary before the next try,
/// when it passes a limit: the window less the reserve, or the ceiling.
fn growth_to_retry(context: u64, window: u64) -> Option<u64> {
    let reserve = budget(window).reserve;
    if window != 0 && context > window.saturating_sub(reserve) {
        Some(reserve * COMPACTION_RETRY_RESERVE_PERCENT / 100)
    } else {
        (context > COMPACTION_CEILING_TOKENS).then_some(COMPACTION_RETRY_TOKENS)
    }
}

/// Tokens a record adds to a request, estimated as 1 per 4 bytes and 1,200 per image.
pub fn estimate<B: Body>(record: &Record<B>) -> u64 {
    if let Record::Config(body) = record {
        return body.get().len() as u64 / 4;
    }
    let Some(item) = record.item() else {
        return 0;
    };
    let images = match record {
        Record::User(_) | Record::ToolResult(_) => item.images() as u64,
        _ => 0,
    };
    item.bytes() as u64 / 4 + images * IMAGE_TOKENS
}

/// `estimate` of all of `entries` after `seq`.
pub fn estimate_after<B: Body>(entries: &[record::Entry<B>], seq: u64) -> u64 {
    let after = entries.iter().filter(|entry| entry.seq > seq);
    after.map(|entry| estimate(&entry.record)).sum()
}

/// A compaction to make: the history before `cut` becomes the summary, and the entries from
/// `cut` on are kept.
#[derive(Debug, Default)]
pub struct Plan {
    pub cut: usize,
    /// The summary of the thread's last compaction, which the new one updates.
    pub previous: Option<String>,
    /// Oldest first, split only where a kept tail could start.
    pub parts: Vec<Group>,
    /// What the summary request says about the messages before `cut` that `user_words` keeps.
    pub words: String,
}

#[derive(Debug, Default)]
pub struct Group {
    items: Vec<Item>,
}

#[derive(Debug)]
struct Item {
    line: String,
    /// Keep the call ID and label even when a group alone overflows.
    heading: usize,
}

impl Group {
    pub fn chars(&self) -> usize {
        self.items
            .iter()
            .map(|item| item.line[item.heading..].chars().count())
            .sum()
    }

    pub fn lines(&self, max: usize) -> impl Iterator<Item = Cow<'_, str>> {
        let limit = max / self.items.len();
        self.items.iter().map(move |item| {
            let (heading, text) = item.line.split_at(item.heading);
            if text.len() > limit
                && let Cow::Owned(short) = cut_middle(text, limit)
            {
                return Cow::Owned(format!("{heading}{short}"));
            }
            Cow::Borrowed(item.line.as_str())
        })
    }
}

impl Plan {
    /// Replay the bounds of paid requests even when new messages moved the cut. Only an
    /// identical request, including the preceding summary, can advance the saved prefix.
    pub fn resume(
        &self,
        entries: &[Entry],
        prepare: impl Fn(&[Group], usize, Option<&str>) -> (String, String),
    ) -> (usize, Option<String>) {
        let mut saved = HashMap::new();
        let mut through = 0;
        for entry in entries {
            let Record::Recovery(Recovery::Part {
                request,
                summary,
                span: Some(span),
            }) = &entry.record
            else {
                continue;
            };
            if span.start >= span.end || span.end > self.parts.len() {
                continue;
            }
            let previous = match span.start {
                0 => self.previous.as_deref(),
                start => match saved.get(&start) {
                    Some(&summary) => Some(summary),
                    None => continue,
                },
            };
            let groups = &self.parts[span.start..span.end];
            let (_, key) = prepare(groups, span.limit.unwrap_or(usize::MAX), previous);
            if key == *request {
                saved.insert(span.end, summary.as_str());
                through = through.max(span.end);
            }
        }
        let previous = saved.get(&through).copied().or(self.previous.as_deref());
        (through, previous.map(str::to_owned))
    }
}

/// Where to cut `history`, keeping about `keep` tokens. Reads what the summary request holds.
/// `None` when nothing before a possible cut can be summarized.
///
/// Walks back from the newest entry until the kept entries reach `keep`, then cuts at the next
/// possible cut, as lunR does. When the whole history stays under `keep`, which happens when the
/// provider counts far more tokens than the bytes suggest, it cuts at the last possible cut
/// instead of keeping everything, so the compaction still makes room. It does the same when
/// nothing before its cut can be summarized, as when the history starts with a message larger
/// than `keep`. A history that is only such a message is summarized whole. `None` when there is
/// nothing to summarize, and once `cancel` says so.
pub fn plan(history: &History, keep: u64, cancel: &CancelSignal) -> io::Result<Option<Plan>> {
    let entries = history.entries();
    let (start, previous, kept_words) = match previous_summary(history)? {
        Some((index, summary, words)) => (index + 1, summary, words),
        None => (0, None, None),
    };
    let valid = cut_points(entries);
    let candidates: Vec<usize> = (start..entries.len()).filter(|&i| valid[i]).collect();
    let Some(&last) = candidates.last() else {
        return Ok(None);
    };
    let mut cut = last;
    let mut kept = 0;
    for index in (start..entries.len()).rev() {
        kept += estimate(&entries[index].record);
        if kept >= keep {
            let after = candidates.iter().find(|&&c| c >= index);
            let before = candidates.iter().rev().find(|&&c| c <= index);
            cut = *after.or(before).expect("there is a candidate");
            break;
        }
    }
    // No call waits for its result when a turn compacts, so the end is a possible cut too.
    let whole = (kept >= keep).then_some(entries.len());
    let mut found = None;
    for cut in [Some(cut), Some(last), whole].into_iter().flatten() {
        let mut parts = Vec::new();
        let mut group = Group::default();
        let mut log = history.ahead(&entries[start..cut]);
        for index in start..cut {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if valid[index] && !group.items.is_empty() {
                parts.push(std::mem::take(&mut group));
            }
            group.items.extend(serialize(&log.record(&entries[index])?));
        }
        if !group.items.is_empty() {
            parts.push(group);
        }
        if !parts.is_empty() {
            found = Some((cut, parts));
            break;
        }
    }
    let Some((cut, mut parts)) = found else {
        return Ok(None);
    };
    // This compaction may leave some of them out, so the summary has to know them.
    if let Some(line) = kept_words {
        parts.insert(
            0,
            Group {
                items: vec![Item { line, heading: 0 }],
            },
        );
    }
    let messages = messages(&entries[..cut]);
    let opening = |tag: &str| tag == OPENING;
    let kept = [
        (messages.iter().any(|(_, tag, _)| opening(tag))).then_some(OPENING_KEPT),
        (messages.iter().any(|(_, tag, _)| !opening(tag))).then_some(WORDS_KEPT),
    ];
    Ok(Some(Plan {
        cut,
        previous,
        parts,
        words: kept.into_iter().flatten().collect::<Vec<_>>().join("\n"),
    }))
}

/// The user's own messages from before a cut, and a first message another agent or a feature
/// sent, as the history holds them next to the summary.
#[derive(Debug, Default)]
pub struct UserWords {
    /// `None` when there are none, or no room for them.
    pub text: Option<String>,
    /// The entries whose `Asked` records the next compaction needs: those of the messages in
    /// `text`, or without room for any the first one's, which may fit then.
    pub kept: Vec<usize>,
}

/// Picks the messages in `entries` that fit `limit` tokens together: the first one, then
/// the newest ones until one no longer fits. Each may take half of the limit, and a longer one
/// is cut in the middle.
pub fn user_words(entries: &[Entry], limit: u64) -> UserWords {
    let messages = messages(entries);
    let opening = messages.first().is_some_and(|(_, tag, _)| *tag == OPENING);
    // The leads and the tags around the messages.
    let leads = WORDS_LEAD.len() + if opening { OPENING_LEAD.len() } else { 0 };
    let around = leads as u64 / 4 + 40;
    let mut room = limit.saturating_sub(around);
    let most = room / 2;
    let (first, later) = match messages.split_first() {
        Some(split) if most >= WORDS_MIN_TOKENS => split,
        _ => {
            return UserWords {
                text: None,
                kept: messages
                    .first()
                    .map(|(index, ..)| *index)
                    .into_iter()
                    .collect(),
            };
        }
    };
    let mut kept = Vec::new();
    for (index, tag, text) in std::iter::once(first).chain(later.iter().rev()) {
        let text = cut_to_tokens(text, most - 10);
        let block = format!("<{tag}>\n{text}\n</{tag}>");
        let tokens = json_tokens(&block) + 1;
        if tokens > room {
            break;
        }
        room -= tokens;
        kept.push((*index, block));
    }
    kept.sort_by_key(|(index, _)| *index);
    let blocks: Vec<&str> = kept.iter().map(|(_, block)| block.as_str()).collect();
    let (sent, typed) = blocks.split_at(usize::from(opening));
    let mut sections = Vec::new();
    if let [sent] = sent {
        sections.push(format!("{OPENING_LEAD}\n\n{sent}"));
    }
    if !typed.is_empty() {
        sections.push(format!(
            "{WORDS_LEAD}\n\n<user_messages>\n{}\n</user_messages>",
            typed.join("\n")
        ));
    }
    UserWords {
        text: Some(sections.join("\n\n")),
        kept: kept.into_iter().map(|(index, _)| index).collect(),
    }
}

/// The messages of the user in `entries` and a first message the user did not send, each with
/// its index and its tag.
fn messages(entries: &[Entry]) -> Vec<(usize, &'static str, String)> {
    (entries.iter().enumerate())
        .filter_map(|(index, entry)| match &entry.record {
            Record::Asked(asked) => words(asked).map(|(tag, text)| (index, tag, text)),
            _ => None,
        })
        .collect()
}

/// What the user said in a record, or the `opening` it holds, after the tag it gets. `None` for
/// any other prompt that another agent, a schedule or a feature sent.
fn words(asked: &Asked) -> Option<(&'static str, String)> {
    if !asked.answers.is_empty() {
        let who = "(The user or another agent answered.)".to_owned();
        let lines: Vec<String> = ((!asked.by_user).then_some(who).into_iter())
            .chain(asked.answers.iter().map(|answered| {
                let answers: Vec<String> = (answered.answers.iter())
                    .map(|answer| {
                        let can_be: Vec<String> = (answer.typed.iter().chain(&answer.options))
                            .map(|text| one_line(text))
                            .collect();
                        can_be.join(" or ")
                    })
                    .collect();
                format!(
                    "Question: {}\nAnswer: {}",
                    one_line(&answered.question),
                    answers.join(", ")
                )
            }))
            .collect();
        return Some(("answers", lines.join("\n")));
    }
    let images = match asked.images {
        0 => None,
        1 => Some("[An image came with this message.]".to_owned()),
        count => Some(format!("[{count} images came with this message.]")),
    };
    let (tag, text) = match (&asked.typed, &asked.opening) {
        // So it cannot close its tag and go on as the user.
        (None, Some(text)) => (OPENING, Some(text.replace("</", "<\\/"))),
        (None, None) if asked.added.is_some() => return None,
        (typed, _) => ("message", typed.as_deref().map(keep_open)),
    };
    let parts: Vec<String> = text.into_iter().chain(images).collect();
    (!parts.is_empty()).then(|| (tag, parts.join("\n\n")))
}

/// A text the user may not have written, as a JSON string on 1 line that closes no tag. So it
/// cannot pass for another message or answer.
fn one_line(text: &str) -> String {
    let json = serde_json::to_string(text).expect("a string always serializes");
    json.replace("</", "<\\/")
}

/// The user's own text without a closing tag of the kept messages, which a paste may hold. Every
/// other closing tag stays, so pasted HTML is as it was.
fn keep_open(text: &str) -> String {
    let mut parts = text.split("</");
    let mut open = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let name = part.trim_start().to_ascii_lowercase();
        let ours = ["message", "user_messages", "answers", OPENING];
        let closes = ours.iter().any(|tag| name.starts_with(tag));
        open.push_str(if closes { "<\\/" } else { "</" });
        open.push_str(part);
    }
    open
}

/// `text` cut in the middle until it takes at most `tokens` in a request.
fn cut_to_tokens(text: &str, tokens: u64) -> Cow<'_, str> {
    let mut max = text.chars().count();
    loop {
        let cut = cut_middle(text, max);
        let size = json_tokens(&cut);
        if size <= tokens || max == 0 {
            return cut;
        }
        max = (max as u64 * tokens / size).min(max as u64 - 1) as usize;
    }
}

/// The tokens of a text in a request, estimated as `estimate` does.
fn json_tokens(text: &str) -> u64 {
    let json = serde_json::to_string(text).expect("a string always serializes");
    json.len() as u64 / 4
}

/// A plan that keeps everything since the last summary and summarizes nothing, for a compaction
/// that only takes images out.
pub fn keep_all(history: &History) -> io::Result<Plan> {
    let entries = history.entries();
    let (start, previous) = match previous_summary(history)? {
        Some((index, summary, _)) => (index + 1, summary),
        None => (0, None),
    };
    // What stands between is written anew from before the cut, such as the user's messages.
    let valid = cut_points(entries);
    Ok(Plan {
        cut: (start..entries.len())
            .find(|&index| valid[index])
            .unwrap_or(entries.len()),
        previous,
        ..Plan::default()
    })
}

/// Which entries a kept tail may start at: a user message, or the first item of a model
/// answer, where no earlier tool call waits for its result. So a call and its result, and a
/// reasoning item and the items it led to, stay together. An environment item is no such start:
/// a fork into another cwd ends with one, and a tail of only that would lose the last answer.
fn cut_points(entries: &[Entry]) -> Vec<bool> {
    let mut open: Vec<&str> = Vec::new();
    let mut after_output = false;
    entries
        .iter()
        .map(|entry| {
            let output = matches!(
                entry.record,
                Record::Assistant(_) | Record::Thinking(_) | Record::ToolCall(_)
            );
            let starts = match entry.record {
                Record::User(ref item) => !item.environment,
                _ => output && !after_output,
            };
            let valid = starts && open.is_empty();
            match &entry.record {
                Record::ToolCall(call) => open.push(&call.call_id),
                Record::ToolResult(result) => open.retain(|id| *id != result.call_id),
                _ => {}
            }
            after_output = output;
            valid
        })
        .collect()
}

/// The summary item's index, its summary if it made one, and the messages it keeps
/// (`UserWords::text`).
type PreviousSummary = (usize, Option<String>, Option<String>);

/// The summary item of the compaction that starts `history`.
fn previous_summary(history: &History) -> io::Result<Option<PreviousSummary>> {
    let entries = history.entries();
    let Some(
        first @ Entry {
            record: Record::Compaction(_),
            ..
        },
    ) = entries.first()
    else {
        return Ok(None);
    };
    let message = (entries.iter().enumerate().skip(1))
        .take_while(|(_, entry)| entry.seq == first.seq)
        .find_map(|(index, entry)| match &entry.record {
            Record::User(item) => Some((index, item)),
            _ => None,
        });
    let Some((index, item)) = message else {
        return Ok(None);
    };
    let body = history.read(item)?;
    Ok(summary_in(&body).map(|(summary, words)| (index, summary, words)))
}

/// The summary and the kept messages in a history's summary item.
pub fn summary_in(body: &RawValue) -> Option<(Option<String>, Option<String>)> {
    let item: TextItem = serde_json::from_str(body.get()).ok()?;
    let mut texts = item.content?.into_iter().filter_map(|part| part.text);
    let text = texts.next()?;
    let summary = text
        .strip_prefix(SUMMARY_LEAD)?
        .strip_prefix("\n\n<summary>\n")?
        .strip_suffix("\n</summary>")?;
    let words = texts.next().map(Cow::into_owned);
    let summary = (summary != NO_SUMMARY).then(|| summary.to_owned());
    Some((summary, words))
}

/// The `Asked` records before `cut` that the Auto reviewer still reads, and those of the entries
/// `words`, oldest first.
pub fn asked_before<B>(entries: &[record::Entry<B>], cut: usize, words: &[usize]) -> Vec<Record> {
    let mut last = LastAsked::default();
    let mut asked: Vec<Record> = (entries.iter().enumerate().rev())
        .filter_map(|(index, entry)| match &entry.record {
            Record::Asked(asked) => Some((index, asked)),
            _ => None,
        })
        .filter(|(index, asked)| last.takes(asked) | words.contains(index))
        .filter(|(index, _)| *index < cut)
        .map(|(_, asked)| Record::Asked(asked.clone()))
        .collect();
    asked.reverse();
    asked
}

/// The first text of the history's summary item. The 2nd one is `UserWords::text`.
pub fn summary_message(summary: &str) -> String {
    format!("{SUMMARY_LEAD}\n\n<summary>\n{summary}\n</summary>")
}

/// The user message of a summary request.
pub fn request_text(
    parts: &[Cow<'_, str>],
    previous: Option<&str>,
    words: &str,
    instructions: Option<&str>,
) -> String {
    let mut text = format!(
        "<conversation>\n{}\n</conversation>\n\n",
        parts.join("\n\n")
    );
    if let Some(previous) = previous {
        text.push_str(&format!(
            "<previous-summary>\n{previous}\n</previous-summary>\n\n"
        ));
    }
    text.push_str(match previous {
        Some(_) => UPDATE_PROMPT,
        None => PROMPT,
    });
    if !words.is_empty() {
        text.push_str(&format!("\n\n{words}"));
    }
    if let Some(instructions) = instructions {
        text.push_str(&format!("\n\nAdditional focus: {instructions}"));
    }
    text
}

/// An item as the summary request shows it, or `None` for one the summary leaves out, such as
/// a developer message or a reasoning item without a summary.
fn serialize(record: &Record) -> Option<Item> {
    let (label, text) = match record {
        Record::User(body) => {
            let item: TextItem = serde_json::from_str(body.get()).ok()?;
            if item.role.as_deref() == Some("developer") {
                return None;
            }
            let text = join(item.content.unwrap_or_default());
            match background::is_notice(&text) {
                true => ("Notice from cielR", text),
                false => ("User", text),
            }
        }
        Record::Assistant(body) => match responses::view(body) {
            Ok(ItemView::Message { text, .. }) => ("Assistant", text.into_owned()),
            _ => return None,
        },
        Record::Thinking(body) => match responses::view(body) {
            Ok(ItemView::Reasoning { summary }) => ("Assistant thinking", summary.into_owned()),
            _ => return None,
        },
        Record::ToolCall(call) => match responses::view(&call.item) {
            Ok(ItemView::FunctionCall {
                name, arguments, ..
            }) => ("Assistant tool call", format!("{name}({arguments})")),
            _ => return None,
        },
        Record::ToolResult(result) => {
            let mut text = output_text(&result.item)?;
            if text.is_empty() {
                text.push_str("[empty]");
            }
            let text = cut_middle(&text, COMPACTION_SUMMARY_RESULT_MAX_CHARS).into_owned();
            ("Tool result", text)
        }
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    let mut line = match record {
        Record::ToolCall(call) => format!("[{}] ", call.call_id),
        Record::ToolResult(result) => format!("[{}] ", result.call_id),
        _ => String::new(),
    };
    line.push_str(&format!("[{label}]: "));
    let heading = line.len();
    line.push_str(&text);
    Some(Item { line, heading })
}

/// The text of a tool result's output, its text parts joined.
fn output_text(item: &RawValue) -> Option<String> {
    #[derive(Deserialize)]
    struct Result<'a> {
        #[serde(borrow)]
        output: Output<'a>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Output<'a> {
        Text(Cow<'a, str>),
        Parts(#[serde(borrow)] Vec<TextPart<'a>>),
    }
    let result: Result = serde_json::from_str(item.get()).ok()?;
    Some(match result.output {
        Output::Text(text) => text.into_owned(),
        Output::Parts(parts) => join(parts),
    })
}

/// The fields of a message or reasoning item that hold text.
#[derive(Deserialize)]
struct TextItem<'a> {
    #[serde(default, borrow)]
    role: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    content: Option<Vec<TextPart<'a>>>,
}

#[derive(Deserialize)]
struct TextPart<'a> {
    #[serde(default, borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    mime: Option<Cow<'a, str>>,
}

fn join(parts: Vec<TextPart>) -> String {
    let mut images = std::collections::BTreeMap::new();
    let mut text = String::new();
    for part in parts {
        if let Some(mime) = part.mime {
            *images.entry(mime).or_insert(0) += 1;
        }
        if let Some(part) = part.text {
            text.push_str(&part);
        }
    }
    for (mime, count) in images {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("[{count} {mime}]"));
    }
    text
}

/// `text` with at most `max` characters: its first and last `max / 2`, around a line that says
/// how many were cut.
pub fn cut_middle(text: &str, max: usize) -> Cow<'_, str> {
    let count = text.chars().count();
    if count <= max {
        return Cow::Borrowed(text);
    }
    let half = max / 2;
    let byte = |chars: usize| {
        text.char_indices()
            .nth(chars)
            .map_or(text.len(), |(i, _)| i)
    };
    Cow::Owned(format!(
        "{}\n[... {} characters cut ...]\n{}",
        &text[..byte(half)],
        count - 2 * half,
        &text[byte(count - half)..]
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::value::RawValue;

    use super::{
        Budget, budget, cut_middle, cut_points, growth_to_retry, json_tokens, plan, request_text,
        user_words,
    };
    use crate::limits::{
        COMPACTION_CEILING_TOKENS, COMPACTION_KEEP_TOKENS, COMPACTION_RESERVE_TOKENS,
        COMPACTION_RETRY_TOKENS, COMPACTION_SUMMARY_RESULT_MAX_CHARS, COMPACTION_WORDS_TOKENS,
    };
    use crate::session::record::{Answer, Answered, Asked, Record, ToolCall, ToolResult};
    use crate::session::tests::history_of;
    use crate::tools::CancelSignal;

    fn raw(json: &str) -> Box<RawValue> {
        RawValue::from_string(json.to_owned()).unwrap()
    }

    fn user(text: &str) -> Record {
        Record::User(raw(&format!(
            r#"{{"type":"message","role":"user","content":[{{"type":"input_text","text":"{text}"}}]}}"#
        )))
    }

    fn call(id: &str) -> Record {
        Record::ToolCall(ToolCall {
            call_id: id.to_owned(),
            name: "read".to_owned(),
            item: raw(&format!(
                r#"{{"type":"function_call","call_id":"{id}","namespace":"cielr","name":"read","arguments":"{{}}"}}"#
            )),
        })
    }

    fn result(id: &str, size: usize) -> Record {
        Record::ToolResult(ToolResult {
            call_id: id.to_owned(),
            item: raw(&format!(
                r#"{{"type":"function_call_output","call_id":"{id}","name":"read","output":"{}"}}"#,
                "o".repeat(size)
            )),
            interrupted: false,
            failed: None,
            raw_output: None,
        })
    }

    fn assistant(text: &str) -> Record {
        Record::Assistant(raw(&format!(
            r#"{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"{text}"}}]}}"#
        )))
    }

    #[test]
    fn the_reserve_and_the_kept_tail_are_capped_on_small_windows() {
        let defaults = Budget {
            reserve: COMPACTION_RESERVE_TOKENS,
            keep: COMPACTION_KEEP_TOKENS,
            words: COMPACTION_WORDS_TOKENS,
        };
        assert_eq!(budget(272_000), defaults);
        assert_eq!(budget(0), defaults, "an unknown window keeps the defaults");
        assert_eq!(
            budget(32_000),
            Budget {
                reserve: 8_000,
                keep: 12_800,
                words: 3_200
            }
        );
    }

    #[test]
    fn a_thread_compacts_past_the_window_less_the_reserve_or_past_the_ceiling() {
        let reserve = COMPACTION_RESERVE_TOKENS;
        assert_eq!(growth_to_retry(272_000 - reserve, 272_000), None);
        let half = Some(reserve / 2);
        assert_eq!(growth_to_retry(272_000 - reserve + 1, 272_000), half);
        assert_eq!(growth_to_retry(COMPACTION_CEILING_TOKENS, 1_000_000), None);
        let past = COMPACTION_CEILING_TOKENS + 1;
        let retry = Some(COMPACTION_RETRY_TOKENS);
        assert_eq!(growth_to_retry(past, 1_000_000), retry);
        assert_eq!(growth_to_retry(past, 0), retry);
    }

    #[test]
    fn a_retry_needs_the_full_growth_since_the_lowest_new_report() {
        use crate::session::record::{Recovery, TurnEnd};

        let report = |used, seq| {
            Record::TurnEnd(TurnEnd {
                turn_id: format!("turn-{seq}"),
                used: Some(used),
                used_seq: Some(seq),
                at: None,
                claude: None,
            })
        };
        let (_home, history) = history_of(vec![
            Record::Recovery(Recovery::Summary {
                request: "failed".into(),
                context: 275_700,
            }),
            report(245_700, 0),
            report(257_000, 2),
            report(265_000, 3),
        ]);
        let attempts = super::Attempts::read(history.entries());
        let due = |context| {
            attempts.due(&super::Size {
                model: "test",
                window: 272_000,
                context,
                used: 265_000,
                used_seq: 3,
            })
        };
        assert!(!due(265_191));
        assert!(due(265_192));
    }

    #[test]
    fn a_summary_request_asks_for_the_reason_of_each_decision_and_constraint() {
        for previous in [None, Some("OLD")] {
            let text = request_text(&["[User]: hi".into()], previous, "", None);
            let line = |start: &str| text.lines().find(|line| line.starts_with(start)).unwrap();
            assert!(line("- **[Decision]**").contains("reason"), "{text}");
            let constraints = text.split_once("## Constraints & Preferences\n").unwrap().1;
            let first = constraints.lines().next().unwrap();
            assert!(first.contains("reason the user gave"), "{text}");
        }
    }

    #[test]
    fn the_first_and_the_newest_messages_of_the_user_are_kept_and_the_rest_counted() {
        let typed = |text: &str| Asked {
            typed: Some(text.to_owned()),
            ..Asked::default()
        };
        let long = |start: &str| typed(&format!("{start}{}", "x".repeat(3_300)));
        let answered = Asked {
            answers: vec![Answered {
                question: "Database: Which one?".to_owned(),
                answers: vec![Answer {
                    typed: None,
                    options: vec!["SQLite".to_owned()],
                }],
            }],
            by_user: true,
            ..Asked::default()
        };
        let sent_by_an_agent = Asked {
            added: Some("From an agent.".to_owned()),
            ..Asked::default()
        };
        let image = Asked {
            images: 1,
            ..Asked::default()
        };
        let asked = [
            typed("The task."),
            long("B"),
            long("C"),
            sent_by_an_agent,
            answered,
            image,
        ];
        let asked = asked.into_iter().map(Record::Asked).collect();
        let (_home, history) = history_of(asked);
        let entries = history.entries();
        let limit = 1_800;
        let words = user_words(entries, limit);
        let text = words.text.unwrap();
        assert!(json_tokens(&text) <= limit, "{text}");
        assert_eq!(words.kept, [0, 2, 4, 5]);
        assert!(text.contains(
            "<answers>\nQuestion: \"Database: Which one?\"\nAnswer: \"SQLite\"\n</answers>\n<message>\n[An image came with this message.]\n</message>"
        ));
        assert!(!text.contains("From an agent.") && !text.contains("<first_message>"));
        let no_room = user_words(entries, 200);
        assert_eq!((no_room.text, no_room.kept), (None, vec![0]));
    }

    #[test]
    fn a_long_text_keeps_its_first_and_last_half_of_the_limit() {
        let max = COMPACTION_SUMMARY_RESULT_MAX_CHARS;
        let fits = "é".repeat(max);
        assert_eq!(cut_middle(&fits, max), fits);
        let long = format!(
            "{}{}{}",
            "a".repeat(max / 2),
            "é".repeat(10),
            "z".repeat(max / 2)
        );
        let cut = cut_middle(&long, max);
        assert_eq!(
            cut,
            format!(
                "{}\n[... 10 characters cut ...]\n{}",
                "a".repeat(max / 2),
                "z".repeat(max / 2)
            )
        );
    }

    #[test]
    fn an_image_only_result_keeps_its_call_id_and_image_count() {
        let Record::ToolResult(mut output) = result("pictures", 0) else {
            unreachable!()
        };
        output.item = raw(
            r#"{"type":"function_call_output","call_id":"pictures","output":[
            {"type":"input_image","blob":"a.png","mime":"image/png"},
            {"type":"input_image","blob":"b.png","mime":"image/png"}]}"#,
        );
        let item = super::serialize(&Record::ToolResult(output)).unwrap();
        assert_eq!(item.line, "[pictures] [Tool result]: [2 image/png]");
    }

    #[test]
    fn a_cut_never_splits_a_call_from_its_result_or_an_answer_from_its_reasoning() {
        let (_home, history) = history_of(vec![
            Record::Prefix(raw("{}")),
            user("hi"),
            call("a"),
            call("b"),
            result("a", 10),
            result("b", 10),
            Record::Thinking(raw(r#"{"type":"reasoning","summary":[]}"#)),
            assistant("done"),
        ]);
        assert_eq!(
            cut_points(history.entries()),
            [false, true, true, false, false, false, true, false]
        );
        // The kept tokens pass the budget inside the calls' results, so the cut comes after them.
        let plan = plan(&history, 1, &CancelSignal::default())
            .unwrap()
            .unwrap();
        assert_eq!(plan.cut, 6);
        assert_eq!(plan.parts.len(), 2);
        assert_eq!(plan.parts[1].items.len(), 4);
        let stopped = CancelSignal::default();
        stopped.cancel();
        assert!(super::plan(&history, 1, &stopped).unwrap().is_none());
    }

    #[test]
    fn a_history_under_the_kept_budget_keeps_its_last_answer() {
        let (_home, history) = history_of(vec![
            Record::Prefix(raw("{}")),
            user("hi"),
            assistant("hello"),
            user("again"),
            assistant("hello again"),
        ]);
        let plan = plan(&history, COMPACTION_KEEP_TOKENS, &CancelSignal::default())
            .unwrap()
            .unwrap();
        assert_eq!(plan.cut, 4);
        assert_eq!(
            plan.parts
                .iter()
                .flat_map(|group| group.lines(usize::MAX))
                .collect::<Vec<_>>(),
            ["[User]: hi", "[Assistant]: hello", "[User]: again"]
        );
        let (_home, unanswered) = history_of(vec![Record::Prefix(raw("{}")), user("hi")]);
        let going = CancelSignal::default();
        let plan = super::plan(&unanswered, COMPACTION_KEEP_TOKENS, &going).unwrap();
        assert!(plan.is_none());
    }
}
