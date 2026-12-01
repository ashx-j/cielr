//! What cielR sends the client: answers, `session/update` notifications, and its own requests
//! for permission and for answers to questions. Exact: each type writes the fields of
//! `reference/contract.md` and nothing else.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use super::common::{ContentBlock, Empty, SessionId, ToolCallId, TurnMeta};

/// JSON cielR passes on untouched, such as a tool call's `rawInput`, which is the model's own
/// input. Reading one back goes through `serde_json::Value`, because a `RawValue` cannot be read
/// inside the tagged enums that hold it. Only the fixture tests read these types.
#[derive(Serialize)]
#[serde(transparent)]
pub struct RawJson(pub Box<RawValue>);

impl<'de> Deserialize<'de> for RawJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        serde_json::value::to_raw_value(&value)
            .map(Self)
            .map_err(D::Error::custom)
    }
}

/// Requests cielR sends, tagged by method.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum AgentRequest {
    #[serde(rename = "session/request_permission")]
    RequestPermission(RequestPermissionRequest),
    #[serde(rename = "elicitation/create")]
    Elicitation(ElicitationRequest),
}

/// Notifications cielR sends, tagged by method.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum AgentNotification {
    #[serde(rename = "session/update")]
    SessionUpdate(SessionNotification),
}

/// The answer to `initialize`, always in the version 1 shape.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    /// Always 1, whatever version the client asked for.
    pub protocol_version: u16,
    pub agent_capabilities: AgentCapabilities,
    /// Always empty: sign-in happens in a terminal.
    pub auth_methods: [(); 0],
    pub agent_info: Implementation,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// Always false, so Ciel reactivates a released thread with `session/resume`.
    pub load_session: bool,
    pub prompt_capabilities: PromptCapabilities,
    pub mcp_capabilities: McpCapabilities,
    pub session_capabilities: SessionCapabilities,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    pub image: bool,
    pub audio: bool,
    pub embedded_context: bool,
}

#[derive(Serialize, Deserialize)]
pub struct McpCapabilities {
    pub http: bool,
    pub sse: bool,
}

/// `session/resume`, `session/fork` and `session/close`, which cielR always offers.
#[derive(Serialize, Deserialize, Default)]
pub struct SessionCapabilities {
    pub resume: Empty,
    pub fork: Empty,
    pub close: Empty,
}

/// `agentInfo`.
#[derive(Serialize, Deserialize)]
pub struct Implementation {
    pub name: String,
    pub title: String,
    pub version: String,
}

/// The answer to `session/new` and `session/fork`. A fork's `session_id` is the new thread's.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionResponse {
    pub session_id: SessionId,
    pub config_options: Vec<ConfigOption>,
}

/// The answer to `session/resume` and `session/set_config_option`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionsResponse {
    pub config_options: Vec<ConfigOption>,
}

/// One option of "ACP: config options".
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    pub category: ConfigCategory,
    #[serde(rename = "type")]
    pub kind: ConfigKind,
    pub current_value: String,
    pub options: Vec<ConfigValue>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigCategory {
    Model,
    ThoughtLevel,
    Mode,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigKind {
    Select,
}

#[derive(Serialize, Deserialize)]
pub struct ConfigValue {
    pub value: String,
    pub name: String,
}

/// The answer to `session/prompt`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptResponse {
    pub stop_reason: StopReason,
    pub usage: Usage,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    Refusal,
}

/// Tokens of the model requests since the previous answer of the same turn.
#[derive(Serialize, Deserialize)]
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

/// `data` of a failed request.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorData {
    pub class: ErrorClass,
    /// One sentence.
    pub message: String,
    pub retryable: bool,
    /// ISO 8601. Only when the provider gave one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
}

/// The error classes of "ACP: errors".
#[derive(Serialize, Deserialize)]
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

/// `session/update` params.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNotification {
    pub session_id: SessionId,
    pub update: SessionUpdate,
    /// The turn's id. Every update of a turn has it, `available_commands_update` none.
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<TurnMeta>,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "sessionUpdate",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionUpdate {
    AgentMessageChunk {
        content: ContentBlock,
    },
    AgentThoughtChunk {
        content: ContentBlock,
    },
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCallUpdate),
    /// The todo list.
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
    /// Only for a change cielR made itself.
    ConfigOptionUpdate {
        config_options: Vec<ConfigOption>,
    },
    CompactionUpdate {
        compaction_id: String,
        status: CompactionStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<Vec<ContentBlock>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    AvailableCommandsUpdate {
        available_commands: Vec<AvailableCommand>,
    },
}

/// The start of a tool call, and the `toolCall` of a permission request.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub tool_call_id: ToolCallId,
    pub title: String,
    pub kind: ToolKind,
    pub status: ToolCallStatus,
    /// The absolute path, for tools that read or change a file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<ToolCallLocation>,
    pub raw_input: RawJson,
}

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Serialize, Deserialize)]
pub struct ToolCallLocation {
    pub path: PathBuf,
}

/// A change to a tool call. Fields left out are unchanged.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdate {
    pub tool_call_id: ToolCallId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolCallStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ToolCallContent>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<RawOutput>,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ToolCallContent {
    Content {
        content: ContentBlock,
    },
    /// A file change. `old_text` is null for a new file.
    Diff {
        path: PathBuf,
        old_text: Option<String>,
        new_text: String,
    },
}

/// A tool call's `rawOutput`.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawOutput {
    Background(BackgroundOutput),
    /// A command that ran in the turn. `exit_code` is null when it was stopped.
    Command {
        #[serde(rename = "exitCode")]
        exit_code: Option<i32>,
    },
}

/// The `rawOutput` of a `bash` call with `background: true`.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum BackgroundOutput {
    /// While the command runs. The call stays `in_progress`.
    BackgroundStarted { task_id: String },
    /// The final update of the call.
    BackgroundExited {
        task_id: String,
        exit_code: Option<i32>,
        reason: ExitReason,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Exited,
    /// By `bash_stop` or `session/close`.
    Stopped,
    TimedOut,
}

/// One item of the todo list.
#[derive(Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanPriority,
    pub status: PlanEntryStatus,
}

/// Always `medium`: the schema requires a priority and `todo_write` has none.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    Medium,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProposedPlan {
    Markdown { plan_id: String, content: String },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

/// A skill or command of the thread, such as `compact`.
#[derive(Serialize, Deserialize)]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<CommandInput>,
}

/// Says that the command takes text after its name.
#[derive(Serialize, Deserialize)]
pub struct CommandInput {
    pub hint: String,
}

/// `session/request_permission`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionRequest {
    pub session_id: SessionId,
    pub tool_call: ToolCall,
    pub options: Vec<PermissionOption>,
}

/// An option of a permission request. Its id is its kind.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: PermissionOptionKind,
    pub name: String,
    pub kind: PermissionOptionKind,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    /// For the rest of the session.
    AllowAlways,
    RejectOnce,
}

/// `elicitation/create`: the questions of an `ask_user` call, as one form.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationRequest {
    pub session_id: SessionId,
    pub tool_call_id: ToolCallId,
    pub mode: ElicitationMode,
    pub message: String,
    pub requested_schema: FormSchema,
    /// Set when any question allows free text.
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<FormMeta>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationMode {
    Form,
}

/// The form: one field per question, named `q1` to `q4`, every one of them required.
#[derive(Serialize, Deserialize)]
pub struct FormSchema {
    #[serde(rename = "type")]
    pub kind: SchemaKind,
    pub properties: BTreeMap<String, FormField>,
    pub required: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaKind {
    Object,
}

/// One question. `title` is its header and `description` the question.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FormField {
    /// One answer from `one_of`, or free text when `one_of` is left out.
    String {
        title: String,
        description: String,
        #[serde(rename = "oneOf", skip_serializing_if = "Option::is_none")]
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
#[derive(Serialize, Deserialize)]
pub struct Choices {
    #[serde(rename = "anyOf")]
    pub any_of: Vec<Choice>,
}

#[derive(Serialize, Deserialize)]
pub struct Choice {
    #[serde(rename = "const")]
    pub value: String,
    pub title: String,
}

/// Lets the user type their own answer to every single-choice field of the form.
#[derive(Serialize, Deserialize)]
pub struct FormMeta {
    #[serde(rename = "cognition.ai/allowOther")]
    pub allow_other: bool,
}
