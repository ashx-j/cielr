//! What cielR sends the client: answers, `session/update` notifications, and its own requests
//! for permission and for answers to questions. Exact: each type writes the fields of
//! `reference/contract.md` and nothing else.
//!
//! cielR only writes these types. `Deserialize` is derived for the fixture test alone, which
//! reads cielR's lines back. The hot types (`SessionNotification`, `ContentBlock`, `ToolCall`
//! and its updates) borrow their strings and JSON, so writing a chunk copies nothing.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "later slices of phase 2 send compactions and background commands"
    )
)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

#[cfg(test)]
use serde::Deserialize;
use serde::Serialize;
use serde_json::value::RawValue;

use super::common::{CielrMeta, ContentBlock, Empty, SessionId, ToolCallId, TurnId};
use super::json::{ImageBytes, Long, LongText};

/// JSON cielR passes on untouched, such as a tool call's `rawInput`, which is the model's own
/// input. Borrowed when cielR writes it.
pub type RawJson<'a> = Cow<'a, RawValue>;

/// Reads a `RawJson` through `serde_json::Value`, because serde cannot read a `RawValue` inside
/// the tagged enums that hold it. Only the fixture test reads these types.
#[cfg(test)]
fn raw_json<'de, 'a, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<RawJson<'a>, D::Error> {
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(deserializer)?;
    serde_json::value::to_raw_value(&value)
        .map(Cow::Owned)
        .map_err(D::Error::custom)
}

/// Requests cielR sends, tagged by method. Each goes in a `Request` with cielR's next id.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(tag = "method", content = "params")]
pub enum AgentRequest<'a> {
    #[serde(rename = "session/request_permission")]
    RequestPermission(RequestPermissionRequest<'a>),
    #[serde(rename = "elicitation/create")]
    Elicitation(ElicitationRequest<'a>),
}

/// Notifications cielR sends, tagged by method. Each goes in a `Notification`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(tag = "method", content = "params")]
pub enum AgentNotification<'a> {
    #[serde(rename = "session/update")]
    SessionUpdate(SessionNotification<'a>),
}

/// The answer to `initialize`, always in the version 1 shape.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    /// Always 1, whatever version the client asked for.
    pub protocol_version: u16,
    pub agent_capabilities: AgentCapabilities,
    /// The sign-in of the route, for a client that can open a terminal for it.
    pub auth_methods: Vec<AuthMethod>,
    pub agent_info: Implementation,
    #[serde(rename = "_meta")]
    pub meta: CielrMeta<WireMark>,
}

/// A sign-in the client offers its user.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthMethod {
    /// The client starts cielR once more in a terminal, with `args` after its own arguments.
    Terminal {
        id: String,
        name: String,
        args: Vec<String>,
    },
}

/// `_meta.cielr` of the `initialize` answer.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct WireMark {
    pub wire_version: u32,
}

/// What cielR offers, in the `initialize` answer. See "ACP: initialize".
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// Always false, so Ciel reactivates a released thread with `session/resume`.
    pub load_session: bool,
    pub prompt_capabilities: PromptCapabilities,
    pub mcp_capabilities: McpCapabilities,
    pub session_capabilities: SessionCapabilities,
}

/// The prompt content cielR reads beyond text and links.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    pub image: bool,
    pub audio: bool,
    /// False for Ciel, which puts what the user attached into its text.
    pub embedded_context: bool,
}

/// The MCP transports cielR uses from an activation's `mcpServers`: HTTP only.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct McpCapabilities {
    pub http: bool,
    pub sse: bool,
}

/// The session methods cielR offers next to `session/new` and `session/prompt`.
#[derive(Serialize, Default)]
#[cfg_attr(test, derive(Deserialize))]
pub struct SessionCapabilities {
    pub resume: Empty,
    pub fork: Empty,
    pub close: Empty,
    /// Not for Ciel, which keeps its own list of threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<Empty>,
    /// As `list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<Empty>,
}

/// `agentInfo` of the `initialize` answer, from `identity.rs`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Implementation {
    pub name: String,
    pub title: String,
    pub version: String,
}

/// The answer to `session/new` and `session/fork`. A fork's `session_id` is the new thread's.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct NewSessionResponse<'a> {
    pub session_id: SessionId<'a>,
    pub config_options: Vec<ConfigOption>,
    /// Not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<SessionModes>,
}

/// The answer to `session/list`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsResponse {
    pub sessions: Vec<SessionInfo>,
    /// Left out on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub session_id: SessionId<'static>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// ISO 8601.
    pub updated_at: String,
}

/// The answer to `session/resume`, `session/load` and `session/set_config_option`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionsResponse {
    pub config_options: Vec<ConfigOption>,
    /// Only after an activation, and not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<SessionModes>,
}

/// The mode option as ACP's session modes, for a client that does not know config options.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct SessionModes {
    pub current_mode_id: String,
    pub available_modes: Vec<SessionMode>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct SessionMode {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// One option of "ACP: config options", in activation answers, `session/set_config_option`
/// answers and `config_option_update`.
#[derive(Serialize, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    /// `None` for an option of the route's own, such as a service tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<ConfigCategory>,
    #[serde(rename = "type")]
    pub kind: ConfigKind,
    pub current_value: String,
    pub options: Vec<ConfigValue>,
}

/// The category of the 3 options every route has.
#[derive(Serialize, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ConfigCategory {
    Model,
    ThoughtLevel,
    Mode,
}

/// Every option is a select.
#[derive(Serialize, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ConfigKind {
    Select,
}

/// One choice of a select option.
#[derive(Serialize, PartialEq)]
#[cfg_attr(test, derive(Deserialize))]
pub struct ConfigValue {
    pub value: String,
    pub name: String,
    /// Of a mode, and not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The answer to `session/prompt` that ended without an error.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct PromptResponse {
    pub stop_reason: StopReason,
    pub usage: Usage,
    #[serde(rename = "_meta")]
    pub meta: CielrMeta<PromptMark>,
}

/// cielR's `_meta` on a prompt's answer. `kept` says whether the prompt's message is now in
/// the model's history: Ciel records its instructions as delivered exactly when it is true.
/// `turn_id` names the turn the prompt started or joined. It is unset when the prompt failed
/// or was cancelled before its turn sent any update and no earlier answer named the turn.
/// Ciel tells its prompt's turn from a wake turn by it.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct PromptMark {
    pub kept: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId<'static>>,
}

/// Why a prompt's answer ended it.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    Refusal,
}

/// Tokens of the model requests since the previous answer of the same turn, in a prompt's
/// answer. Ciel adds up the answers of a steered turn.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub total_tokens: u64,
    /// Cached reads included.
    pub input_tokens: u64,
    pub cached_read_tokens: u64,
    /// Thought tokens included.
    pub output_tokens: u64,
    pub thought_tokens: u64,
}

/// `data` of `RpcError::Failed` and `RpcError::Coded`, and `error` of a `TurnMark`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ErrorData {
    pub class: ErrorClass,
    /// One sentence. Also the error's `message`.
    pub message: String,
    /// `message` again, where ACP's SDK for TypeScript puts it and clients such as Toad read it. Not
    /// for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    pub retryable: bool,
    /// Set on a failed `session/prompt` only: whether its message is in the history anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<bool>,
    /// Set on a failed `session/prompt` only: the turn it started or joined, as in
    /// `PromptMark`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId<'static>>,
    /// ISO 8601. Only when the provider gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    /// `reset_at` under ACP's name. Not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// The session of the request, when it is not there or not open. Not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// The error classes of "ACP: errors". Model clients fail with them too (`model::ModelError`).
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    SessionMissing,
    SessionBusy,
    UsageLimit,
    Auth,
    RateLimit,
    Overloaded,
    ContextOverflow,
    ClaudeUnavailable,
    Internal,
}

/// `session/update` params: one update of a session.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct SessionNotification<'a> {
    pub session_id: SessionId<'a>,
    pub update: SessionUpdate<'a>,
    /// Set on every update of a turn, and on no update outside one.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<CielrMeta<TurnMark<'a>>>,
}

/// The turn an update belongs to. `turn_end` is set on the turn's last update only, which is
/// always a `usage_update`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct TurnMark<'a> {
    pub turn_id: TurnId<'a>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turn_end: bool,
    /// Why the turn failed. Only on the last update of a turn no prompt started, without `kept`
    /// and `turn_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorData>,
}

/// The updates of "ACP: a turn".
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(
    tag = "sessionUpdate",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionUpdate<'a> {
    /// Only in the answer to `session/load`. The parts of 1 message have the same id.
    UserMessageChunk {
        message_id: Cow<'a, str>,
        content: ResultBlock<'a>,
    },
    AgentMessageChunk {
        content: ContentBlock<'a>,
    },
    AgentThoughtChunk {
        content: ContentBlock<'a>,
    },
    ToolCall(ToolCall<'a>),
    ToolCallUpdate(ToolCallUpdate<'a>),
    /// The todo list, which `todo_write` replaces.
    Plan {
        entries: Vec<PlanEntry>,
    },
    /// A proposed plan, in mode `plan`.
    PlanUpdate {
        plan: ProposedPlan,
    },
    /// `used` is the tokens now in the context window, `size` the model's window or 0.
    UsageUpdate {
        used: u64,
        size: u64,
    },
    /// Only for a change cielR made itself or that came with `session/set_mode`.
    ConfigOptionUpdate {
        config_options: Vec<ConfigOption>,
    },
    /// Only for a change of the mode option, and not for Ciel.
    CurrentModeUpdate {
        current_mode_id: String,
    },
    CompactionUpdate {
        compaction_id: String,
        status: CompactionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<Vec<ContentBlock<'a>>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Something the user has to know, as ACP's session notices have it.
    Notice {
        severity: NoticeSeverity,
        title: Cow<'a, str>,
        description: Cow<'a, str>,
    },
    /// Once per activation, outside any turn.
    AvailableCommandsUpdate {
        available_commands: Vec<AvailableCommand>,
    },
}

/// The start of a tool call, always `pending`, and the `toolCall` of a permission request.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ToolCall<'a> {
    pub tool_call_id: ToolCallId<'a>,
    pub title: Cow<'a, str>,
    /// Not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Cow<'a, str>>,
    pub kind: ToolKind,
    pub status: ToolCallStatus,
    /// The absolute path, for tools that read, search or change a file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<ToolCallLocation<'a>>,
    #[cfg_attr(test, serde(deserialize_with = "raw_json"))]
    pub raw_input: RawJson<'a>,
    /// Only in a permission request, and not for Ciel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolCallContent<'a>>,
}

/// A tool call's `kind`, by tool as the contract's table gives it.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Search,
    Edit,
    Execute,
    Think,
    Fetch,
    Other,
}

/// `pending` at the start, `in_progress` once it runs, then `completed` or `failed`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// A file a tool call reads, searches or changes. Paths in these types are text, converted
/// lossily by the constructors, so a path that is not UTF-8 still writes.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct ToolCallLocation<'a> {
    pub path: Cow<'a, str>,
    /// The line a `read` starts at. Not for Ciel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

impl<'a> ToolCallLocation<'a> {
    pub fn new(path: &'a Path) -> Self {
        Self {
            path: path.to_string_lossy(),
            line: None,
        }
    }
}

/// A change to a tool call. Fields left out are unchanged.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdate<'a> {
    pub tool_call_id: ToolCallId<'a>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolCallStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ToolCallContent<'a>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<RawOutput<'a>>,
}

/// What a tool call shows: its output, or a file change.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ToolCallContent<'a> {
    Content {
        content: ResultBlock<'a>,
    },
    /// The file's full old and new text. `old_text` is null for a new file.
    Diff {
        path: Cow<'a, str>,
        old_text: Option<LongText<'a>>,
        new_text: LongText<'a>,
    },
}

/// A `ContentBlock` of a tool's result, or of a message in a replay.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ResultBlock<'a> {
    Text {
        text: LongText<'a>,
    },
    Image {
        data: ImageBytes<'a>,
        mime_type: Cow<'a, str>,
    },
}

impl SessionUpdate<'_> {
    /// The texts and images of a tool's result, or of a message in a replay.
    pub fn long(&self) -> Long<'_> {
        let mut long = Long::default();
        let content = match self {
            Self::ToolCallUpdate(ToolCallUpdate { content, .. }) => content,
            Self::UserMessageChunk { content, .. } => {
                content.add_to(&mut long);
                return long;
            }
            _ => return long,
        };
        for content in content.iter().flatten() {
            match content {
                ToolCallContent::Diff {
                    old_text, new_text, ..
                } => {
                    long.texts += old_text.as_ref().map_or(0, |text| text.0.len());
                    long.texts += new_text.0.len();
                }
                ToolCallContent::Content { content } => content.add_to(&mut long),
            }
        }
        long
    }
}

impl ResultBlock<'_> {
    fn add_to<'b>(&'b self, long: &mut Long<'b>) {
        match self {
            Self::Text { text } => long.texts += text.0.len(),
            Self::Image { data, .. } => long.images.push(&data.0),
        }
    }
}

impl<'a> ToolCallContent<'a> {
    /// The change a `write` or `edit` made to the file at `path`.
    pub fn diff(path: &'a Path, old_text: Option<&'a str>, new_text: &'a str) -> Self {
        Self::Diff {
            path: path.to_string_lossy(),
            old_text: old_text.map(LongText::from),
            new_text: new_text.into(),
        }
    }
}

/// A `bash` call's `rawOutput`. The 2 kinds have no shared field, so each reads strictly.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(untagged)]
pub enum RawOutput<'a> {
    Background(BackgroundOutput<'a>),
    Command(CommandOutput<'a>),
}

/// The end of a `bash` call that ran in the turn.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandOutput<'a> {
    /// Null when cielR killed the command for a timeout or a cancel.
    pub exit_code: Option<i32>,
    /// The file with the full output, only when the result was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<Cow<'a, str>>,
}

/// The `rawOutput` of a `bash` call with `background: true`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BackgroundOutput<'a> {
    /// On the `in_progress` update. The call stays `in_progress` while the command runs.
    BackgroundStarted { task_id: Cow<'a, str> },
    /// On the call's final update, when the command ends for any reason.
    BackgroundExited {
        task_id: Cow<'a, str>,
        exit_code: Option<i32>,
        reason: ExitReason,
    },
}

/// Why a background command ended.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Exited,
    /// By `bash_stop` or `session/close`.
    Stopped,
    TimedOut,
}

/// One item of the todo list, in a `plan` update.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanPriority,
    pub status: PlanEntryStatus,
}

/// Always `medium`: the schema requires a priority and `todo_write` has none.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    Medium,
}

/// A todo's status, as `todo_write` gave it.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    Pending,
    InProgress,
    Completed,
}

/// The plan of a `plan_update`, from `propose_plan`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProposedPlan {
    Markdown { plan_id: String, content: String },
}

/// How much a `notice` matters.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    Warning,
}

/// The state of a compaction, in `compaction_update`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

/// A skill or command of the thread, such as `compact`, in `available_commands_update`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<CommandInput>,
}

/// Says that the command takes text after its name.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct CommandInput {
    pub hint: String,
}

/// `session/request_permission`, sent before a tool call that needs the user's yes.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionRequest<'a> {
    pub session_id: SessionId<'a>,
    pub tool_call: ToolCall<'a>,
    pub options: Vec<PermissionOption>,
}

/// An option of a permission request. Its id is its kind.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: PermissionOptionKind,
    pub name: String,
    pub kind: PermissionOptionKind,
}

/// The 3 options of every permission request, and the client's choice in its answer.
#[derive(Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    /// For the rest of the session.
    AllowAlways,
    RejectOnce,
}

/// `elicitation/create`: the questions of an `ask_user` call, as one form.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ElicitationRequest<'a> {
    pub session_id: SessionId<'a>,
    pub tool_call_id: ToolCallId<'a>,
    pub mode: ElicitationMode,
    pub message: String,
    pub requested_schema: FormSchema,
    /// Set when any question allows free text.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<FormMeta>,
}

/// Always `form`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum ElicitationMode {
    Form,
}

/// The form: one field per question, named `q1` to `q4`. Choice fields are `required`,
/// free-text fields are not.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct FormSchema {
    #[serde(rename = "type")]
    pub kind: SchemaKind,
    pub properties: BTreeMap<String, FormField>,
    pub required: Vec<String>,
}

/// Always `object`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "snake_case")]
pub enum SchemaKind {
    Object,
}

/// One question. `title` is its header and `description` the question.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FormField {
    /// One answer from `one_of`, or free text when `one_of` is left out.
    String {
        title: String,
        description: String,
        #[serde(rename = "oneOf", default, skip_serializing_if = "Option::is_none")]
        one_of: Option<Vec<Choice>>,
    },
    /// Several answers.
    Array {
        title: String,
        description: String,
        items: Choices,
    },
}

/// The choices of a several-answers field, with no `type`.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Choices {
    #[serde(rename = "anyOf")]
    pub any_of: Vec<Choice>,
}

/// One choice of a question: the value the answer carries, and its label.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Choice {
    #[serde(rename = "const")]
    pub value: String,
    pub title: String,
}

/// Lets the user type their own answer to every single-choice field of the form.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct FormMeta {
    #[serde(rename = "cognition.ai/allowOther")]
    pub allow_other: bool,
}
