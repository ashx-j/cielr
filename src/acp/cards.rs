//! Tool cards: the `tool_call` and `tool_call_update` a call shows as, by the table of "Tool
//! calls" in `reference/contract.md`. Each borrows the engine's event, so a card copies only its
//! title.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::agent::{
    CommandOutput, RawOutput, ToolCall, ToolCallContent, ToolCallLocation, ToolCallStatus,
    ToolCallUpdate, ToolKind,
};
use super::common::{ContentBlock, ToolCallId};
use crate::engine;
use crate::tools::{Content, ToolId, ToolOutput};

/// The `tool_call` of a call the model made, which is also the `toolCall` of its permission
/// request. With the call's `target`, the title says when it is outside the project or hidden.
pub fn tool_call<'a>(call: &engine::ToolCall<'a>) -> ToolCall<'a> {
    ToolCall {
        tool_call_id: ToolCallId(Cow::Borrowed(call.call_id)),
        title: Cow::Owned(title(call) + &target_note(call)),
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
        raw_input: raw_input(call.arguments),
    }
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

/// The `tool_call_update` that ends a call: the file change of a `write` or `edit`, else the
/// result's content, and a `bash` call's exit code.
pub fn done<'a>(call_id: &'a str, output: &'a ToolOutput) -> ToolCallUpdate<'a> {
    let content = match &output.diff {
        Some(diff) => vec![ToolCallContent::diff(
            &diff.path,
            diff.old_text.as_deref(),
            &diff.new_text,
        )],
        None => output
            .content
            .iter()
            .map(|content| ToolCallContent::Content {
                content: match content {
                    Content::Text(text) => ContentBlock::Text {
                        text: Cow::Borrowed(text),
                    },
                    Content::Image { mime_type, data } => ContentBlock::Image {
                        data: Cow::Borrowed(data),
                        mime_type: Cow::Borrowed(mime_type),
                    },
                },
            })
            .collect(),
    };
    ToolCallUpdate {
        tool_call_id: ToolCallId(Cow::Borrowed(call_id)),
        status: Some(match output.is_error {
            true => ToolCallStatus::Failed,
            false => ToolCallStatus::Completed,
        }),
        content: Some(content),
        raw_output: output.raw_output.as_ref().map(command_output),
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

/// The model's arguments as they came. Arguments that are not JSON become a JSON string.
fn raw_input(arguments: &str) -> Cow<'_, RawValue> {
    match serde_json::from_str::<&RawValue>(arguments) {
        Ok(raw) => Cow::Borrowed(raw),
        Err(_) => Cow::Owned(serde_json::value::to_raw_value(arguments).expect("a string is JSON")),
    }
}

/// What a card says the call does: `Read <path>`, `Write <path>`, `Edit <path>`, the command
/// of `bash`, `<tool> <path or pattern>` for the search tools, a fixed title for the tools that
/// talk to the user, and the name of a tool cielR does not offer.
fn title(call: &engine::ToolCall<'_>) -> String {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Args {
        path: Option<String>,
        pattern: Option<String>,
        command: Option<String>,
    }
    let Some(tool) = call.tool else {
        return match call.namespace {
            Some(namespace) => format!("{namespace}.{}", call.name),
            None => call.name.to_owned(),
        };
    };
    let args: Args = serde_json::from_str(call.arguments).unwrap_or_default();
    let path = args.path.unwrap_or_default();
    let joined = |words: &[&str]| {
        words
            .iter()
            .filter(|w| !w.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ")
    };
    match tool.id {
        ToolId::Read => joined(&["Read", &path]),
        ToolId::Write => joined(&["Write", &path]),
        ToolId::Edit => joined(&["Edit", &path]),
        ToolId::Bash => args.command.unwrap_or_else(|| tool.name.to_owned()),
        ToolId::Ls => joined(&["ls", &path]),
        ToolId::AskUser => "Ask the user".to_owned(),
        ToolId::TodoWrite => "Update the todo list".to_owned(),
        ToolId::ProposePlan => "Propose plan".to_owned(),
        ToolId::Grep | ToolId::Find => {
            joined(&[tool.name, args.pattern.as_deref().unwrap_or_default()])
        }
    }
}

/// ` (outside the project)`, with the resolved path when a symlink or `..` leads there.
fn target_note(call: &engine::ToolCall<'_>) -> String {
    let Some(target) = call.target else {
        return String::new();
    };
    match target.place.warning() {
        None => String::new(),
        Some(warning) if call.location == Some(&target.path) => format!(" ({warning})"),
        Some(warning) => format!(" (resolves to {}, {warning})", target.path.display()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{title, tool_call};
    use crate::engine::ToolCall;
    use crate::tools::find;

    fn call<'a>(name: &'a str, arguments: &'a str) -> ToolCall<'a> {
        ToolCall {
            call_id: "call_1",
            namespace: Some("cielr"),
            name,
            arguments,
            tool: find(name),
            location: None,
            target: None,
        }
    }

    #[test]
    fn titles_name_what_the_call_does() {
        assert_eq!(title(&call("read", r#"{"path":"a.rs"}"#)), "Read a.rs");
        assert_eq!(title(&call("ls", "{}")), "ls");
        assert_eq!(
            title(&call("bash", r#"{"command":"cargo test"}"#)),
            "cargo test"
        );
        assert_eq!(
            title(&call("grep", r#"{"pattern":"fn main"}"#)),
            "grep fn main"
        );
        assert_eq!(title(&call("web", "{}")), "cielr.web");
    }

    #[test]
    fn arguments_that_are_not_json_become_a_string() {
        let mut card_call = call("read", "{\"path\":");
        let path = Path::new("/w/a.rs");
        card_call.location = Some(path);
        let card = serde_json::to_value(tool_call(&card_call)).unwrap();
        assert_eq!(card["rawInput"], "{\"path\":");
        assert_eq!(card["locations"][0]["path"], "/w/a.rs");
    }
}
