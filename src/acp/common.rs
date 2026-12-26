//! Types that travel in both directions: ids, content blocks and cielR's `_meta`.
//!
//! Strings are `Cow`: cielR writes them borrowed from the session's own data, so streaming a
//! chunk copies nothing, and reads them owned from the client's line.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// A session id: a UUID that stays the same across release and `session/resume`. Every
/// session request and update names one.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct SessionId<'a>(pub Cow<'a, str>);

/// A turn id: a UUID on every update of a turn and on the answer to each of its prompts, and
/// the point a `session/fork` can start from.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct TurnId<'a>(pub Cow<'a, str>);

/// A tool call's id, the same in its `tool_call`, every `tool_call_update` and any permission
/// request or form for it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct ToolCallId<'a>(pub Cow<'a, str>);

/// `{}`: the answer to `session/close`, `session/set_mode` and `_cielr/background_stop`, and a capability that is
/// offered.
#[derive(Serialize, Deserialize, Default)]
pub struct Empty {}

/// A block of a prompt, of streamed text, of a tool result or of a compaction summary.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ContentBlock<'a> {
    Text {
        text: Cow<'a, str>,
    },
    /// Base64 image data, in a prompt or a `read` of an image.
    Image {
        data: Cow<'a, str>,
        mime_type: Cow<'a, str>,
    },
    /// In a prompt only. Reaches the model as its path or URI in text.
    ResourceLink {
        uri: Cow<'a, str>,
        name: Cow<'a, str>,
    },
    /// A file, a selection or another text that the user attached to a prompt.
    Resource {
        resource: Resource<'a>,
    },
}

impl ContentBlock<'_> {
    /// Leaves only the address of a `Resource`.
    pub fn leave_out_text(&mut self) {
        if let ContentBlock::Resource { resource } = self {
            resource.text = None;
        }
    }
}

/// The content of a `Resource`. One of another kind than text has no `text`.
#[derive(Serialize, Deserialize)]
pub struct Resource<'a> {
    pub uri: Cow<'a, str>,
    pub text: Option<Cow<'a, str>>,
}

/// cielR's `_meta`, `{"cielr": {...}}`. `T` is what cielR puts there: `TurnMark` on a
/// `session/update`, `WireMark` on the answer to `initialize`, `PromptMark` on a prompt's answer,
/// `ForkFrom` on the client's `session/fork`, and `PromptMeta` on its `session/prompt`.
#[derive(Serialize, Deserialize)]
pub struct CielrMeta<T> {
    pub cielr: T,
}

#[cfg(test)]
mod tests {
    use super::ContentBlock;

    /// No fixture carries a resource link, because Ciel's cielR flavor sends none. Antigravity's
    /// shape adds `mimeType` and `size`, which reading ignores.
    #[test]
    fn resource_link_reads_with_extra_fields() {
        let line = r#"{"type":"resource_link","uri":"file:///a.pdf","name":"a.pdf","mimeType":"application/pdf","size":3}"#;
        let ContentBlock::ResourceLink { uri, name } = serde_json::from_str(line).unwrap() else {
            panic!("not a resource link");
        };
        assert_eq!((uri.as_ref(), name.as_ref()), ("file:///a.pdf", "a.pdf"));
    }
}
