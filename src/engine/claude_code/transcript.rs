//! Which lines of a transcript cielR can go back to. When Claude Code starts a call of a tool that
//! may change something, it writes a `call-started` line at once, and the call's message up to
//! 100 ms later. After a kill in between, a resume and a fork give the model that call back,
//! with a result that says it was interrupted. cielR's log holds the call too, so the model would
//! read it twice, and maybe before an earlier one.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::record::ResumePoint;
use crate::status::ClaudeEnv;

/// The `points` in whose forks Claude Code brings a call back, from the last one on, up to the first
/// that is safe. One whose transcript cannot be read counts as safe, because the start then says
/// what is missing. Does file work.
pub fn reviving(claude: &ClaudeEnv, points: &[ResumePoint]) -> Vec<ResumePoint> {
    let folder = claude.config_dir.as_ref().map(PathBuf::from);
    let folder = folder.or_else(|| Some(std::env::home_dir()?.join(".claude")));
    let Some(projects) = folder.map(|folder| folder.join("projects")) else {
        return Vec::new();
    };
    let mut read: HashMap<&str, Option<Transcript>> = HashMap::new();
    let newest = points.iter().rev().take_while(|point| {
        let transcript = (read.entry(&point.session))
            .or_insert_with(|| Transcript::find(&projects, &point.session));
        (transcript.as_ref()).is_some_and(|transcript| transcript.revives_a_call(&point.line))
    });
    newest.cloned().collect()
}

/// A line of the transcript, as far as it matters here. The message stays raw: with a copy of each
/// text, musl's allocator still held 240 MB after a transcript of 100 MB was read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row<'a> {
    #[serde(rename = "type")]
    kind: String,
    subtype: Option<String>,
    uuid: Option<String>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    tool_use_id: Option<String>,
    prompt_uuid: Option<String>,
    last_row_uuid: Option<String>,
}

/// The message of an `assistant` line.
#[derive(Deserialize)]
struct Message {
    content: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
}

/// A `call-started` line.
struct Started {
    call: String,
    /// The `user` line of the prompt or the summary the call belongs to.
    prompt: String,
    /// The line before the call's message.
    last: Option<String>,
}

#[derive(Default)]
struct Transcript {
    /// The place of each line that has a uuid.
    places: HashMap<String, usize>,
    /// The place of the last compaction, and of its summary.
    compacted: Option<(usize, Option<usize>)>,
    /// The calls whose message is missing.
    open: Vec<Started>,
}

impl Transcript {
    /// The session's transcript, in the folder of whichever project holds it.
    fn find(projects: &Path, session: &str) -> Option<Transcript> {
        let name = format!("{session}.jsonl");
        let mut folders = fs::read_dir(projects).ok()?.flatten();
        let file = folders.find_map(|folder| File::open(folder.path().join(&name)).ok())?;
        Transcript::read(BufReader::new(file)).ok()
    }

    fn read(mut lines: impl BufRead) -> io::Result<Transcript> {
        let mut transcript = Transcript::default();
        let mut saved: HashSet<String> = HashSet::new();
        let mut line = Vec::new();
        for place in 0.. {
            line.clear();
            if lines.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            // A kill can cut the last line.
            let Ok(row) = serde_json::from_slice::<Row<'_>>(&line) else {
                continue;
            };
            match row.kind.as_str() {
                "system" if row.subtype.as_deref() == Some("compact_boundary") => {
                    transcript.compacted = Some((place, None));
                }
                "user" => {
                    if let Some((_, summary)) = &mut transcript.compacted {
                        summary.get_or_insert(place);
                    }
                }
                "assistant" => {
                    let message = row
                        .message
                        .map(|raw| serde_json::from_str::<Message>(raw.get()));
                    let blocks = message.into_iter().flatten().flat_map(|m| m.content);
                    let calls = blocks.filter(|block| block.kind == "tool_use");
                    saved.extend(calls.filter_map(|call| call.id));
                }
                "call-started" => {
                    if let (Some(call), Some(prompt)) = (row.tool_use_id, row.prompt_uuid) {
                        transcript.open.push(Started {
                            call,
                            prompt,
                            last: row.last_row_uuid,
                        });
                    }
                }
                _ => {}
            }
            if let Some(uuid) = row.uuid {
                transcript.places.insert(uuid, place);
            }
        }
        transcript
            .open
            .retain(|started| !saved.contains(&started.call));
        Ok(transcript)
    }

    /// Whether Claude Code adds a call to a history that ends at `line`: one of its prompt's, unless
    /// the file has the line before the call and the history does not reach it.
    fn revives_a_call(&self, line: &str) -> bool {
        let Some(end) = self.places.get(line) else {
            return false;
        };
        let place = |uuid: &String| self.places.get(uuid).copied();
        self.open.iter().any(|started| {
            let last = started.last.as_ref().and_then(place);
            place(&started.prompt).is_some_and(|prompt| self.reaches(*end, prompt))
                && last.is_none_or(|last| self.reaches(*end, last))
        })
    }

    /// Whether a history that ends at the line in the place `end` holds the one in `place`. The
    /// lines a compaction kept stand before it in the file, and after its summary in the history.
    fn reaches(&self, end: usize, place: usize) -> bool {
        match self.compacted {
            Some((at, summary)) if (end < at) != (place < at) => {
                place < at || Some(place) == summary
            }
            _ => place <= end,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn started(call: &str, prompt: &str, last: &str) -> serde_json::Value {
        json!({"type": "call-started", "toolUseId": call, "promptUuid": prompt, "lastRowUuid": last})
    }

    fn row(kind: &str, uuid: &str) -> serde_json::Value {
        json!({"type": kind, "uuid": uuid, "message": {"content": "text"}})
    }

    fn call(uuid: &str, id: &str) -> serde_json::Value {
        json!({"type": "assistant", "uuid": uuid,
            "message": {"content": [{"type": "tool_use", "id": id}]}})
    }

    /// The lines of `of` whose forks Claude Code 2.1.352 and 2.1.354 brought a call back in.
    fn revived<'l>(rows: &[serde_json::Value], of: &[&'l str]) -> Vec<&'l str> {
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        let transcript = Transcript::read(text.as_bytes()).unwrap();
        let lines = of.iter().copied();
        lines
            .filter(|line| transcript.revives_a_call(line))
            .collect()
    }

    #[test]
    fn a_call_without_its_message_comes_back_where_its_prompt_and_the_line_before_it_are() {
        let turn = |open: serde_json::Value| {
            vec![
                row("user", "p1"),
                row("assistant", "a1"),
                started("b", "p2", "p2"),
                open,
                row("user", "p2"),
                call("b", "b"),
                row("user", "rb"),
                call("c", "c"),
                row("user", "rc"),
            ]
        };
        let lines = ["a1", "rb", "rc"];
        assert_eq!(revived(&turn(started("d", "p2", "rc")), &lines), ["rc"]);
        let without_the_last = turn(started("d", "p2", "lost"));
        assert_eq!(revived(&without_the_last, &lines), ["rb", "rc"]);
        let without_the_prompt = turn(started("d", "lost", "rc"));
        assert!(revived(&without_the_prompt, &lines).is_empty());
        assert!(revived(&turn(started("c", "p2", "rb")), &lines).is_empty());
    }

    #[test]
    fn a_compaction_puts_its_summary_before_the_lines_it_kept() {
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "uuid": "b"});
        let thread = |rest: Vec<serde_json::Value>| {
            let kept = vec![row("user", "p1"), row("user", "kept"), boundary.clone()];
            [kept, vec![row("user", "summary")], rest].concat()
        };
        let lines = ["kept", "summary", "rc"];
        let open = started("d", "summary", "rc");
        assert_eq!(
            revived(&thread(vec![open.clone()]), &lines),
            ["kept", "summary"]
        );
        let saved = thread(vec![call("c", "c"), row("user", "rc"), open]);
        assert_eq!(revived(&saved, &lines), ["rc"]);
        let next = started("d", "p2", "lost");
        let next = thread(vec![row("user", "rc"), row("user", "p2"), next]);
        assert!(revived(&next, &lines).is_empty());
    }
}
