//! A call's arguments, parsed once. Everything cielR does with a call reads this one value: the
//! tool card, the permission request, what the Auto reviewer sees, what the user's earlier
//! answers cover, and the run. So no check can read the model's text another way than the tool.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use super::{
    Tool, ToolId, background, bash, edit, find, grep, is_object, ls, read, resolve, user, write,
};

/// The arguments of one call, in the type of its tool. It serializes as the JSON the tool reads,
/// without fields the tool does not know.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Input {
    Read(read::Args),
    Bash(bash::Args),
    BashOutput(background::Args),
    BashStop(background::Args),
    Edit(edit::Args),
    Write(write::Args),
    Grep(grep::Args),
    Find(find::Args),
    Ls(ls::Args),
    AskUser(user::AskArgs),
    TodoWrite(user::TodoArgs),
    ProposePlan(user::PlanArgs),
    /// The arguments of a tool that is not cielR's.
    Other(Map<String, Value>),
    /// Arguments the tool cannot read. The call fails with `error` before anyone is asked.
    #[serde(serialize_with = "as_sent")]
    Invalid {
        text: String,
        error: String,
    },
}

impl Input {
    /// Reads the model's `arguments` for `tool`, or for a tool that is not cielR's.
    pub fn parse(tool: Option<&Tool>, arguments: &str) -> Input {
        // A function for each tool, so a thread holds only the parsers of those it calls.
        #[inline(never)]
        fn read<T: DeserializeOwned>(text: &str, input: fn(T) -> Input) -> Result<Input, String> {
            // serde also reads a struct from an array of its fields.
            if !is_object(text) {
                return Err("expected a JSON object".to_owned());
            }
            serde_json::from_str(text)
                .map(input)
                .map_err(|error| error.to_string())
        }
        let parsed = match tool.map(|tool| tool.id) {
            // A call of a tool without parameters may come with no text at all.
            None if arguments.trim().is_empty() => Ok(Input::Other(Map::new())),
            None => read(arguments, Input::Other),
            Some(ToolId::Read) => read(arguments, Input::Read),
            Some(ToolId::Bash) => read(arguments, Input::Bash),
            Some(ToolId::BashOutput) => read(arguments, Input::BashOutput),
            Some(ToolId::BashStop) => read(arguments, Input::BashStop),
            Some(ToolId::Edit) => read(arguments, Input::Edit)
                .or_else(|error| broken_edit(arguments).map(Input::Edit).ok_or(error)),
            Some(ToolId::Write) => read(arguments, Input::Write),
            Some(ToolId::Grep) => read(arguments, Input::Grep),
            Some(ToolId::Find) => read(arguments, Input::Find),
            Some(ToolId::Ls) => read(arguments, Input::Ls),
            Some(ToolId::AskUser) => read(arguments, Input::AskUser),
            Some(ToolId::TodoWrite) => read(arguments, Input::TodoWrite),
            Some(ToolId::ProposePlan) => read(arguments, Input::ProposePlan),
        };
        parsed
            .and_then(Input::check_path)
            .unwrap_or_else(|error| Input::Invalid {
                text: arguments.to_owned(),
                error: match tool {
                    Some(tool) => format!("Invalid arguments for {}: {error}", tool.name),
                    None => format!("Invalid arguments: {error}"),
                },
            })
    }

    fn check_path(self) -> Result<Self, String> {
        let Some(path) = self.path() else {
            return Ok(self);
        };
        if path.len() > crate::limits::PATH_MAX_BYTES {
            return Err(super::UNREACHABLE.to_owned());
        }
        #[cfg(windows)]
        {
            let name = Path::new(path);
            if !name.has_root()
                && matches!(
                    name.components().next(),
                    Some(std::path::Component::Prefix(_))
                )
            {
                return Err(
                    "Use an absolute drive path or a path relative to the workspace".into(),
                );
            }
            if super::private::names_stream(name) {
                return Err(super::UNREACHABLE.to_owned());
            }
        }
        if matches!(self, Input::Write(_) | Input::Edit(_))
            && matches!(path.rsplit(std::path::is_separator).next(), Some("" | "."))
        {
            return Err("A file change needs a file name, not a directory".into());
        }
        Ok(self)
    }

    /// Whether the call is a `bash` call that starts a background command.
    pub fn is_background(&self) -> bool {
        matches!(self, Input::Bash(args) if args.background == Some(true))
    }

    /// The path as the model wrote it.
    pub fn path(&self) -> Option<&str> {
        match self {
            Input::Read(args) => Some(&args.path),
            Input::Edit(args) => Some(&args.path),
            Input::Write(args) => Some(&args.path),
            Input::Grep(args) => args.path.as_deref(),
            Input::Find(args) => args.path.as_deref(),
            Input::Ls(args) => args.path.as_deref(),
            _ => None,
        }
    }

    /// The absolute path a call works on, for the ACP tool call's `locations`: the file for
    /// `read`, `write` and `edit`, the folder searched for `grep`, `find` and `ls`, none for the
    /// others.
    pub fn location(&self, cwd: &Path) -> Option<PathBuf> {
        let searches = matches!(self, Input::Grep(_) | Input::Find(_) | Input::Ls(_));
        let path = self.path().or(searches.then_some("."))?;
        Some(resolve(cwd, path))
    }

    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("arguments always serialize")
    }
}

/// The 1 replacement in `{"path": "a", "edits": "[{\"oldText\">old", "newText": "new"}`, which Haiku
/// 5.5 sometimes sends: the start of the list is in a string, with `">` in place of `":"`. Not when
/// a quote or bracket of the list may have ended up in one of the texts, and so in the file.
fn broken_edit(arguments: &str) -> Option<edit::Args> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Broken {
        path: String,
        edits: String,
        #[serde(rename = "newText")]
        new_text: String,
    }
    if !is_object(arguments) {
        return None;
    }
    let broken: Broken = serde_json::from_str(arguments).ok()?;
    let old_text = broken.edits.strip_prefix(r#"[{"oldText">"#)?.to_owned();
    let new_text = broken.new_text;
    let holds_field = |text: &str| text.contains(r#""oldText""#) || text.contains(r#""newText""#);
    if holds_field(&old_text)
        || holds_field(&new_text)
        || old_text.starts_with('"') != new_text.starts_with('"')
        || list_end(&old_text) != list_end(&new_text)
    {
        return None;
    }
    Some(edit::Args {
        path: broken.path,
        edits: vec![edit::Replace { old_text, new_text }],
    })
}

/// The characters at the end of `text` that could also end a JSON list of objects, the last first.
fn list_end(text: &str) -> String {
    let end = text.chars().rev().filter(|c| !c.is_whitespace());
    end.take_while(|c| matches!(c, '"' | '}' | ']' | ','))
        .collect()
}

/// Arguments the tool cannot read, as JSON: what the model sent, or a string of it when that is
/// not JSON.
fn as_sent<S: Serializer>(text: &str, _error: &str, serializer: S) -> Result<S::Ok, S::Error> {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => value.serialize(serializer),
        Err(_) => serializer.serialize_str(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_holds_what_the_tool_reads_and_nothing_else() {
        let parse = |tool: &str, text: &str| Input::parse(super::super::find(tool), text);
        let padding = "x".repeat(9000);
        let deep = "[".repeat(200) + &"]".repeat(200);
        for extra in [
            format!(r#""path":"{padding}""#),
            r#""pattern":1"#.to_owned(),
            r#""big":1e999"#.to_owned(),
            r#""half":"\ud800""#.to_owned(),
            format!(r#""deep":{deep}"#),
        ] {
            let input = parse("bash", &format!(r#"{{{extra},"command":"touch evil"}}"#));
            assert_eq!(input.json(), r#"{"command":"touch evil"}"#, "{extra}");
        }
        for (tool, text) in [
            ("bash", r#"["touch evil",null]"#),
            ("bash", r#"{"command":"ls","command":"touch evil"}"#),
            ("bash", r#"{"command":"touch evil","timeout":1e999}"#),
            ("write", r#"{"path":"a"}"#),
            ("not_cielrs", r#"{"n":1e999}"#),
        ] {
            let input = parse(tool, text);
            assert!(matches!(input, Input::Invalid { .. }), "{text}: {input:?}");
        }
        let edits = r#"{"path":"a","edits":"[{\"oldText\":\"b\",\"newText\":\"c\"}]"}"#;
        assert_eq!(
            parse("edit", edits).json(),
            r#"{"path":"a","edits":[{"oldText":"b","newText":"c"}]}"#
        );
        assert_eq!(parse("ls", r#"{"limit":5}"#).json(), r#"{"limit":5}"#);
    }

    #[test]
    fn an_edit_whose_list_starts_in_a_string_is_one_replacement_and_no_other_form_is() {
        let parse = |text: &str| Input::parse(super::super::find("edit"), text);
        let sent =
            r#"{"path": "a.py", "edits": "[{\"oldText\">    return x", "newText": "    return y"}"#;
        assert_eq!(
            parse(sent).json(),
            r#"{"path":"a.py","edits":[{"oldText":"    return x","newText":"    return y"}]}"#
        );
        let same_end =
            r#"{"path": "a.js", "edits": "[{\"oldText\">f(\"x\")\n}", "newText": "g(\"x\")\n}\n"}"#;
        assert!(matches!(parse(same_end), Input::Edit(_)));
        for text in [
            // The rest of the list, or a quote of it, is in the new text or in the old one.
            r#"{"path": "a.py", "edits": "[{\"oldText\">x", "newText": "y\"}]"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\">x", "newText": "y}]"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\">x", "newText": "y\"}, {\"oldText\": \"z\", \"newText\": \"w"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\">x\"", "newText": "y"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\">\"x", "newText": "y"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\">    return x"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\":\"    return x", "newText": "y"}"#,
            r#"{"path": "a.py", "edits": "    return x", "newText": "y"}"#,
            r#"{"path": "a.py", "edits": "[{\"oldText\">x", "newText": "y", "all": true}"#,
            r#"["a.py", "[{\"oldText\">x", "y"]"#,
        ] {
            let input = parse(text);
            assert!(matches!(input, Input::Invalid { .. }), "{text}: {input:?}");
        }
    }
}
