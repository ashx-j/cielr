//! Types that travel in both directions: ids, content blocks and cielR's `_meta`.

use serde::{Deserialize, Serialize};

/// A session id: a UUID that stays the same across release and `session/resume`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct SessionId(pub String);

/// A turn id: a point in a thread that a fork can start from.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct TurnId(pub String);

/// A tool call's id, the same for every update of the call.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct ToolCallId(pub String);

/// `{}`: the answer to `session/close`, and a capability that is set.
#[derive(Serialize, Deserialize, Default)]
pub struct Empty {}

/// A block of a prompt, of streamed text, of a tool result or of a compaction summary.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ContentBlock {
    Text {
        text: String,
    },
    /// Base64 image data.
    Image {
        data: String,
        mime_type: String,
    },
    /// Reaches the model as its URI in text.
    ResourceLink {
        uri: String,
        name: String,
    },
}

/// cielR's `_meta`, `{"cielr": {"turnId": "<id>"}}`: on every `session/update` of a turn.
#[derive(Serialize, Deserialize)]
pub struct TurnMeta {
    pub cielr: TurnRef,
}

/// The turn a `session/update` belongs to, or that a `session/fork` starts from.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRef {
    pub turn_id: TurnId,
}
