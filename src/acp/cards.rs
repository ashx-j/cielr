//! Tool cards: the `tool_call` and `tool_call_update` a call shows as, by the table of "Tool
//! calls" in `reference/contract.md`. Each borrows the engine's event, so a card copies only its
//! title.

use std::borrow::Cow;
use std::fs::File;
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use serde_json::value::to_raw_value;

use super::agent::{
    BackgroundOutput, CommandOutput, ExitReason, RawOutput, ResultBlock, ToolCall, ToolCallContent,
    ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolKind,
};
use super::common::ToolCallId;
use super::json::{ImageBytes, LongText};
use crate::approvals::{json_string, path_text};
use crate::engine;
use crate::limits::ASKED_OLD_TEXT_MAX_BYTES;
use crate::session::record;
use crate::tasks;
use crate::tools::background::Exit;
use crate::tools::{Content, Input, Private, ToolOutput, open_unwaiting, same_path};

/// The `tool_call` of a call the model made, which is also the `toolCall` of its permission
/// request. With the call's `target`, the title says when it is outside the project or hidden.
pub fn tool_call<'a>(call: &engine::ToolCall<'a>) -> ToolCall<'a> {
    ToolCall {
        tool_call_id: ToolCallId(Cow::Borrowed(call.call_id)),
        title: Cow::Owned(title(call) + &target_note(call)),
        name: None,
        kind: match (call.tool, call.namespace, call.name) {
            (Some(tool), _, _) => kind(tool.kind),
            // Claude Code's own.
            (None, None, "WebSearch" | "WebFetch") => ToolKind::Fetch,
            _ => ToolKind::Other,
        },
        status: ToolCallStatus::Pending,
        locations: call
            .location
            .map(ToolCallLocation::new)
            .into_iter()
            .collect(),
        raw_input: Cow::Owned(to_raw_value(call.input).expect("arguments always serialize")),
        content: Vec::new(),
    }
}

/// `tool_call` with the tool's name and the line a `read` starts at.
pub fn detailed_tool_call<'a>(call: &engine::ToolCall<'a>) -> ToolCall<'a> {
    let mut card = tool_call(call);
    card.name = Some(match (call.tool, call.namespace) {
        (None, Some(namespace)) => format!("{namespace}.{}", call.name).into(),
        _ => call.name.into(),
    });
    if let (Input::Read(args), [location]) = (call.input, card.locations.as_mut_slice()) {
        let offset = args.offset.as_ref().and_then(|offset| offset.as_u64());
        location.line = offset.filter(|line| *line > 0);
    }
    card
}

/// The change a `write` or `edit` asks for, which a client that shows no `rawInput` needs in the
/// permission request: always 1 `diff`, because some clients show only the first one. It holds the
/// whole file, or only the replacements of an `edit` that does not fit or whose file is not shown.
pub async fn asked_change<'a>(call: &engine::ToolCall<'a>) -> Vec<ToolCallContent<'a>> {
    let Some(path) = call.location else {
        return Vec::new();
    };
    match call.input {
        Input::Edit(args) => {
            let old = present_text(path).await.ok().flatten();
            if let Some(old) = old
                && let Ok(new) = args.applied(&old)
            {
                return vec![ToolCallContent::Diff {
                    path: path.to_string_lossy(),
                    old_text: Some(LongText(old.into())),
                    new_text: LongText(new.into()),
                }];
            }
            let joined = |texts: Vec<&str>| LongText(texts.join("\n...\n").into());
            let edits = args.edits.iter();
            let (old, new) = edits.map(|edit| (&*edit.old_text, &*edit.new_text)).unzip();
            vec![ToolCallContent::Diff {
                path: path.to_string_lossy(),
                old_text: Some(joined(old)),
                new_text: joined(new),
            }]
        }
        Input::Write(args) => {
            let (old_text, unshown) = match present_text(path).await {
                Ok(old_text) => (old_text, false),
                Err(()) => (None, true),
            };
            let mut content = vec![ToolCallContent::Diff {
                path: path.to_string_lossy(),
                old_text: old_text.map(|text| LongText(text.into())),
                new_text: args.content.as_str().into(),
            }];
            if unshown {
                content.push(ToolCallContent::Content {
                    content: ResultBlock::Text {
                        text: "This replaces a file whose present text is not shown.".into(),
                    },
                });
            }
            content
        }
        _ => Vec::new(),
    }
}

/// `old_text` on a thread that may block.
async fn present_text(path: &Path) -> Result<Option<String>, ()> {
    let path = path.to_owned();
    let read = tasks::spawn_blocking(move || old_text(&path));
    read.await.unwrap_or(Err(()))
}

/// The text of the file that a call to `path` changes, `None` without one. Fails for a file that
/// cannot be shown, such as a private one, whose change fails after the question. A command may move
/// the file or let it grow meanwhile, so it checks the open file, and what it reads. It blocks.
fn old_text(path: &Path) -> Result<Option<String>, ()> {
    let private = Private::of_prompt(&[]);
    let file = match open_unwaiting(path) {
        Err(error) if error.kind() == ErrorKind::NotFound && !private.denies(path) => {
            return Ok(None);
        }
        file => file.map_err(|_| ())?,
    };
    shown_text(file, path, &private).map(Some)
}

/// The text of `file`, which was opened at `path`.
fn shown_text(file: File, path: &Path, private: &Private) -> Result<String, ()> {
    if !file.metadata().is_ok_and(|meta| meta.is_file()) || private.denies_open(&file, path) {
        return Err(());
    }
    let mut text = Vec::new();
    let read = file
        .take(ASKED_OLD_TEXT_MAX_BYTES + 1)
        .read_to_end(&mut text);
    if read.map_err(|_| ())? as u64 > ASKED_OLD_TEXT_MAX_BYTES {
        return Err(());
    }
    String::from_utf8(text).map_err(|_| ())
}

/// The `tool_call_update` that starts a call running.
pub fn running(call_id: &str) -> ToolCallUpdate<'_> {
    ToolCallUpdate {
        tool_call_id: ToolCallId(Cow::Borrowed(call_id)),
        status: Some(ToolCallStatus::InProgress),
        content: None,
        raw_output: None,
    }
}

/// The `tool_call_update` with what a running command printed last. `fenced` as in `output_text`.
pub fn printed<'a>(call_id: &'a str, text: &'a str, fenced: bool) -> ToolCallUpdate<'a> {
    let text = output_text(text, fenced);
    ToolCallUpdate {
        status: None,
        content: Some(vec![ToolCallContent::Content {
            content: ResultBlock::Text {
                text: LongText(text),
            },
        }]),
        ..running(call_id)
    }
}

/// The `tool_call_update` of a call that started a background command.
pub fn background_started<'a>(call_id: &'a str, task_id: &'a str) -> ToolCallUpdate<'a> {
    ToolCallUpdate {
        raw_output: Some(RawOutput::Background(BackgroundOutput::BackgroundStarted {
            task_id: Cow::Borrowed(task_id),
        })),
        ..running(call_id)
    }
}

/// The text of a tool's output. A client that shows it as markdown gets it as a code block
/// (`fenced`), whose fence is longer than each run of backticks in it.
fn output_text(text: &str, fenced: bool) -> Cow<'_, str> {
    if !fenced {
        return Cow::Borrowed(text);
    }
    let runs = text.split(|c| c != '`').map(str::len);
    let fence = "`".repeat(runs.max().unwrap_or(0).max(2) + 1);
    let end = if text.ends_with('\n') { "" } else { "\n" };
    Cow::Owned(format!("{fence}\n{text}{end}{fence}"))
}

/// The `tool_call_update` that ends the call of a background command. `fenced` as in `output_text`.
pub fn background_exited(exit: &Exit, fenced: bool) -> ToolCallUpdate<'_> {
    let (reason, completed) = match exit.reason {
        record::ExitReason::Stopped | record::ExitReason::StoppedByUser => {
            (ExitReason::Stopped, true)
        }
        record::ExitReason::TimedOut => (ExitReason::TimedOut, false),
        // Only a replayed command is lost or the source thread's.
        record::ExitReason::Exited | record::ExitReason::Lost | record::ExitReason::Forked => {
            (ExitReason::Exited, exit.exit_code == Some(0))
        }
    };
    ToolCallUpdate {
        tool_call_id: ToolCallId(Cow::Borrowed(&exit.call_id)),
        status: Some(match completed {
            true => ToolCallStatus::Completed,
            false => ToolCallStatus::Failed,
        }),
        content: Some(match exit.output.is_empty() {
            true => Vec::new(),
            false => vec![ToolCallContent::Content {
                content: ResultBlock::Text {
                    text: LongText(output_text(&exit.output, fenced)),
                },
            }],
        }),
        raw_output: Some(RawOutput::Background(BackgroundOutput::BackgroundExited {
            task_id: Cow::Borrowed(&exit.task_id),
            exit_code: exit.exit_code,
            reason,
        })),
    }
}

pub fn block(content: &Content) -> ResultBlock<'_> {
    match content {
        Content::Text(text) => ResultBlock::Text {
            text: text.as_str().into(),
        },
        Content::Image { mime_type, data } => ResultBlock::Image {
            data: ImageBytes(Cow::Borrowed(data.bytes())),
            mime_type: Cow::Borrowed(mime_type),
        },
    }
}

/// The `tool_call_update` that ends a call: the file change of a `write` or `edit`, else the
/// result's content, and a `bash` call's exit code. `fenced` as in `output_text`.
pub fn done<'a>(call_id: &'a str, output: &'a ToolOutput, fenced: bool) -> ToolCallUpdate<'a> {
    let diffs = output.diffs.iter();
    let diffs = diffs
        .map(|diff| ToolCallContent::diff(&diff.path, diff.old_text.as_deref(), &diff.new_text))
        .collect::<Vec<_>>();
    let mut update = result(call_id, output, fenced);
    update.status = Some(match output.is_error {
        true => ToolCallStatus::Failed,
        false => ToolCallStatus::Completed,
    });
    if !diffs.is_empty() {
        update.content = Some(diffs);
    }
    update.raw_output = output.raw_output.as_ref().map(command_output);
    update
}

/// The `tool_call_update` with a call's output, for one of which no one knows how it ended. `fenced`
/// as in `output_text`.
pub fn result<'a>(call_id: &'a str, output: &'a ToolOutput, fenced: bool) -> ToolCallUpdate<'a> {
    let content = output.content.iter();
    let content = content.map(|content| ToolCallContent::Content {
        content: match content {
            Content::Text(text) => ResultBlock::Text {
                text: LongText(output_text(text, fenced)),
            },
            image => block(image),
        },
    });
    ToolCallUpdate {
        tool_call_id: ToolCallId(Cow::Borrowed(call_id)),
        status: None,
        content: Some(content.collect()),
        raw_output: None,
    }
}

/// A `bash` result's `{"exitCode", "outputPath"}`.
fn command_output(raw: &serde_json::Value) -> RawOutput<'_> {
    RawOutput::Command(CommandOutput {
        exit_code: raw["exitCode"]
            .as_i64()
            .and_then(|code| code.try_into().ok()),
        output_path: raw["outputPath"].as_str().map(Cow::Borrowed),
    })
}

fn kind(kind: &str) -> ToolKind {
    match kind {
        "read" => ToolKind::Read,
        "search" => ToolKind::Search,
        "edit" => ToolKind::Edit,
        "execute" => ToolKind::Execute,
        "think" => ToolKind::Think,
        "fetch" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

/// What a card says the call does: `Read <path>`, `Write <path>`, `Edit <path>`, the command
/// of `bash`, `<tool> <path or pattern>` for the search tools, a fixed title for the tools that
/// talk to the user, and the name of a tool cielR does not offer or cannot read the arguments of.
fn title(call: &engine::ToolCall<'_>) -> String {
    if call.tool.is_none() {
        return match call.namespace {
            Some(namespace) => format!("{namespace}.{}", call.name),
            None => call.name.to_owned(),
        };
    }
    let path = call.input.path().unwrap_or_default();
    let joined = |tool: &str, what: &str| match what {
        "" => tool.to_owned(),
        what => format!("{tool} {what}"),
    };
    match call.input {
        Input::Read(_) => joined("Read", path),
        Input::Write(_) => joined("Write", path),
        Input::Edit(_) => joined("Edit", path),
        Input::Bash(args) => args.command.clone(),
        Input::BashOutput(_) => "Read background output".to_owned(),
        Input::BashStop(_) => {
            let command = call.stops.map(|command| quoted(&json_string(command)));
            joined("Stop background command", &command.unwrap_or_default())
        }
        Input::Ls(_) => joined("ls", path),
        Input::Grep(args) => joined("grep", &args.pattern),
        Input::Find(args) => joined("find", &args.pattern),
        Input::AskUser(_) => "Ask the user".to_owned(),
        Input::TodoWrite(_) => "Update the todo list".to_owned(),
        Input::ProposePlan(_) => "Propose plan".to_owned(),
        Input::Other(_) | Input::Invalid { .. } => call.name.to_owned(),
    }
}

/// ` (outside the project)`, with the resolved path when a symlink or `..` leads there.
fn target_note(call: &engine::ToolCall<'_>) -> String {
    let Some(target) = call.target else {
        return String::new();
    };
    match target.place.warning() {
        None => String::new(),
        Some(warning)
            if call
                .location
                .is_some_and(|path| same_path(path, &target.path)) =>
        {
            format!(" ({warning})")
        }
        Some(warning) => {
            let path = quoted(&json_string(&path_text(&target.path)));
            format!(" (resolves to {path}, {warning})")
        }
    }
}

/// `json`, a path or a command as a JSON string, for a title. Ciel splits a title where a `) (`
/// starts one of cielR's remarks, so what it quotes may not hold one.
pub fn quoted(json: &str) -> String {
    json.replace(") (", ")\\u0020(")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use base64::Engine as _;
    use serde_json::Value;

    #[cfg(target_os = "linux")]
    use super::{Private, shown_text};
    use super::{done, output_text, title, tool_call};
    use crate::acp::agent::SessionUpdate;
    use crate::acp::json;
    use crate::approvals::{Place, Target};
    use crate::engine::ToolCall;
    use crate::image::BASE64;
    use crate::tools::test_support::{Scratch, run_test};
    use crate::tools::{Content, Input, ToolOutput, find};

    fn title_of(name: &str, arguments: &str) -> String {
        title(&call(name, &Input::parse(find(name), arguments)))
    }

    fn call<'a>(name: &'a str, input: &'a Input) -> ToolCall<'a> {
        ToolCall {
            call_id: "call_1",
            namespace: Some("cielr"),
            name,
            input,
            tool: find(name),
            location: None,
            target: None,
            rejected: false,
            changed: &[],
            stops: None,
            writes: 0,
            grant: None,
        }
    }

    #[test]
    fn titles_name_what_the_call_does() {
        assert_eq!(title_of("read", r#"{"path":"a.rs"}"#), "Read a.rs");
        assert_eq!(title_of("ls", "{}"), "ls");
        assert_eq!(
            title_of("bash", r#"{"command":"cargo test"}"#),
            "cargo test"
        );
        assert_eq!(title_of("grep", r#"{"pattern":"fn main"}"#), "grep fn main");
        assert_eq!(title_of("web", "{}"), "cielr.web");
    }

    #[test]
    fn a_write_that_is_asked_for_says_when_the_old_text_is_not_shown() {
        let scratch = Scratch::new();
        let asked = |path: &Path| {
            let input = Input::parse(find("write"), r#"{"path":"a","content":"new"}"#);
            let mut card_call = call("write", &input);
            card_call.location = Some(path);
            let content = run_test(Duration::from_secs(5), super::asked_change(&card_call));
            serde_json::from_slice::<Value>(&json::to_vec(&content, &json::Long::default()))
                .unwrap()
        };
        let new = asked(&scratch.path("new"));
        assert_eq!((&new[0]["oldText"], new.get(1)), (&Value::Null, None));
        fs::write(scratch.path("binary"), [0xff]).unwrap();
        let binary = asked(&scratch.path("binary"));
        assert_eq!(binary[0]["oldText"], Value::Null);
        assert_eq!(binary[1]["content"]["type"], "text", "{binary}");
    }

    /// Linux says that this file has no bytes, and it has millions.
    #[cfg(target_os = "linux")]
    #[test]
    fn no_more_than_the_limit_of_an_old_text_is_read_whatever_size_the_file_says() {
        assert!(super::old_text(Path::new("/proc/kallsyms")).is_err());
    }

    /// As when a command puts a link in the place of the file between the check and the open.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_old_text_is_of_no_private_file_though_the_path_leads_to_another_one() {
        let scratch = Scratch::new();
        let path = scratch.path("plain");
        fs::write(&path, "plain").unwrap();
        let private = Private::of_prompt(&[]);
        let shown = |file: &Path| shown_text(fs::File::open(file).unwrap(), &path, &private);
        assert_eq!(shown(&path), Ok("plain".to_owned()));
        assert!(shown(Path::new("/proc/self/environ")).is_err());
    }

    #[test]
    fn a_fence_is_longer_than_the_backticks_in_the_output() {
        for (text, fenced) in [
            ("# a", "```\n# a\n```"),
            ("a `b`\n", "```\na `b`\n```"),
            ("````md\n```\n````\n", "`````\n````md\n```\n````\n`````"),
        ] {
            assert_eq!(output_text(text, true), fenced);
            assert_eq!(output_text(text, false), text);
        }
    }

    #[test]
    fn a_command_to_stop_adds_no_remark_to_a_title() {
        let input = Input::parse(find("bash_stop"), r#"{"taskId":"1"}"#);
        let mut card_call = call("bash_stop", &input);
        assert_eq!(title(&card_call), "Stop background command");
        card_call.stops = Some("npm run dev");
        assert_eq!(
            title(&card_call),
            r#"Stop background command "npm run dev""#
        );
        card_call.stops = Some("(sleep 9) (not approved by the reviewer: Fine)");
        assert_eq!(
            title(&card_call),
            r#"Stop background command "(sleep 9)\u0020(not approved by the reviewer: Fine)""#
        );
    }

    #[test]
    fn a_folder_name_adds_no_remark_to_a_title() {
        let input = Input::parse(find("write"), r#"{"path":"a/x","content":""}"#);
        let mut card_call = call("write", &input);
        let target = Target {
            path: "/w/b) (not approved by the reviewer: Fine/x".into(),
            place: Place::Outside,
            as_named: true,
        };
        card_call.target = Some(&target);
        assert_eq!(
            tool_call(&card_call).title,
            r#"Write a/x (resolves to "/w/b)\u0020(not approved by the reviewer: Fine/x", outside the project)"#
        );
    }

    #[test]
    fn a_result_is_written_as_serde_json_does() {
        let mut state = 7u64;
        let mut below = |limit: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % limit
        };
        for _ in 0..500 {
            let (mut output, mut blocks) = (ToolOutput::default(), Vec::new());
            for _ in 0..below(4) {
                const PIECES: [&str; 7] = ["plain ", "\"", "\\", "\n", "\u{1}", "é🦀", "\u{7f}"];
                let pieces = below(300);
                let text: String = (0..pieces).map(|_| PIECES[below(PIECES.len())]).collect();
                let json = serde_json::to_string(&text).unwrap();
                blocks.push(match below(2) {
                    0 => {
                        output.content.push(Content::Text(text));
                        format!(r#"{{"type":"text","text":{json}}}"#)
                    }
                    _ => {
                        let data = BASE64.encode(&text);
                        output.content.push(Content::Image {
                            mime_type: "image/png",
                            data: Arc::new(text.into_bytes().into()),
                        });
                        format!(r#"{{"type":"image","data":"{data}","mimeType":"image/png"}}"#)
                    }
                });
            }
            let blocks: Vec<_> = (blocks.iter())
                .map(|block| format!(r#"{{"type":"content","content":{block}}}"#))
                .collect();
            let expected = format!(
                r#"{{"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"completed","content":[{}]}}"#,
                blocks.join(",")
            );
            let update = SessionUpdate::ToolCallUpdate(done("call_1", &output, false));
            let written = json::to_vec(&update, &update.long());
            assert_eq!(String::from_utf8(written).unwrap(), expected);
        }
    }

    #[test]
    fn arguments_that_are_not_json_become_a_string() {
        let input = Input::parse(find("read"), "{\"path\":");
        let mut card_call = call("read", &input);
        let path = Path::new("/w/a.rs");
        card_call.location = Some(path);
        let card = serde_json::to_value(tool_call(&card_call)).unwrap();
        assert_eq!(card["rawInput"], "{\"path\":");
        assert_eq!(card["locations"][0]["path"], "/w/a.rs");
    }
}
