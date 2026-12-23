//! The lines cielR and Claude Code exchange on stdio, one JSON object each ("The control
//! channel" and "Verified" in `reference/claude-route.md`). `read` keeps only the fields cielR
//! uses, and a line of a type it does not know is `Line::Other`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::{Add, Not};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::engine::Part;
use crate::mcp::sdk_server::{self, Reply};
use crate::model::Usage;

/// A line of Claude Code's stdout.
#[derive(Debug)]
pub enum Line {
    /// The start of one of Claude Code's own turns. `api_key` names the API key it would use in
    /// place of the subscription, and is `NO_API_KEY` without one.
    Init {
        api_key: Option<String>,
    },
    /// An event of the model's answer.
    Stream(StreamEvent),
    Assistant(AssistantLine),
    /// The echo of a user frame, or a tool's result.
    User(UserLine),
    /// The end of one of Claude Code's own turns.
    Result(ResultLine),
    /// What became of a user frame.
    Lifecycle {
        frame: String,
        state: Lifecycle,
    },
    RateLimit(RateLimit),
    /// Claude Code started to summarize the thread.
    Compacting,
    /// The summary request ended. A `Compacted` and the summary follow one without `error`.
    CompactingEnded {
        error: Option<String>,
    },
    /// Claude Code replaced the history before `Compacted::kept` with a summary, which comes as
    /// the next `UserLine::synthetic`.
    Compacted(Compacted),
    /// A message for cielR's MCP server.
    Mcp {
        request_id: String,
        message: sdk_server::Message,
    },
    /// A call of one of cielR's tools, read from `Mcp`.
    Call {
        request_id: String,
        call: sdk_server::Call,
    },
    /// Claude Code asks whether a call of the model's may run, and waits for `hook_answer`.
    Hook {
        request_id: String,
        call: HookCall,
    },
    /// Claude Code gave up on the call with this JSON-RPC id, read from `Mcp`.
    CallCancelled {
        rpc_id: String,
    },
    /// A `propose_plan` call ended. Claude Code waits for `after_plan_answer`.
    AfterPlan {
        request_id: String,
    },
    /// A control request cielR has no answer for.
    UnknownRequest {
        request_id: String,
    },
    /// A control request without a field cielR needs. Claude Code waits for an answer to it.
    UnreadableRequest {
        request_id: String,
    },
    /// The answer to a control request of cielR's.
    ControlAnswer {
        request_id: String,
        error: Option<String>,
        answer: Box<Answer>,
    },
    Other,
}

/// A call of a tool that `HOOKED_TOOLS` matches.
#[derive(Deserialize, Debug)]
pub struct HookCall {
    #[serde(rename = "tool_use_id")]
    pub id: String,
    #[serde(rename = "tool_name")]
    pub name: String,
    #[serde(rename = "tool_input")]
    pub input: Box<RawValue>,
}

/// The `Line::Init::api_key` of a Claude Code without an API key.
pub const NO_API_KEY: &str = "none";

/// The answers to `Control::Initialize`, `GetUsage` and `GetSettings`, each with its own fields.
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct Answer {
    pub account: Option<Account>,
    #[serde(rename = "claude_code_version")]
    pub version: Option<String>,
    /// The rows of `models::listed`.
    pub models: Option<Box<RawValue>>,
    /// The plan's usage. `None` when Claude Code could not read it.
    pub rate_limits: Option<Box<RawValue>>,
    pub applied: Applied,
    pub effective: Option<EffectiveSettings>,
}

/// The settings a model request would go out with.
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct Applied {
    pub effort: Option<String>,
}

/// The settings Claude Code runs with, from all of its sources.
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct EffectiveSettings {
    pub env: HashMap<String, serde_json::Value>,
}

/// How Claude Code signs its requests in.
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Account {
    /// `firstParty` for Anthropic itself.
    pub api_provider: Option<String>,
    /// The plan, such as `Claude Max`. Absent when requests go out with something else than a
    /// subscription's sign-in.
    pub subscription_type: Option<String>,
    /// Where an API key comes from, if Claude Code has one.
    pub api_key_source: Option<String>,
}

/// The states of a user frame. `Completed` and `Cancelled` are final, and every frame Claude
/// Code read reaches one of them.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    /// It runs as a turn, or joined the running one.
    Started,
    Completed,
    /// Its turn was interrupted, or an interrupt dropped it before its turn started.
    Cancelled,
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart {
        message: MessageStart,
    },
    ContentBlockStart {
        content_block: BlockStart,
    },
    ContentBlockDelta {
        delta: Delta,
    },
    ContentBlockStop,
    MessageDelta {
        delta: StopDelta,
        #[serde(default)]
        usage: MessageUsage,
    },
    /// `cut` when the connection broke off: Claude Code drops the unfinished blocks and asks
    /// the model again.
    MessageStop {
        #[serde(skip)]
        cut: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Debug)]
pub struct MessageStart {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub usage: MessageUsage,
}

/// Token counts of one model request. `message_delta` repeats those that changed.
#[derive(Deserialize, Debug, Default, Clone, Copy)]
#[serde(default)]
pub struct MessageUsage {
    pub input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub output_tokens_details: Option<OutputDetails>,
}

#[derive(Deserialize, Debug, Default, Clone, Copy)]
#[serde(default)]
pub struct OutputDetails {
    pub thinking_tokens: Option<u64>,
}

impl MessageUsage {
    /// Takes over each count `later` has.
    pub fn update(&mut self, later: MessageUsage) {
        self.input_tokens = later.input_tokens.or(self.input_tokens);
        self.cache_read_input_tokens =
            (later.cache_read_input_tokens).or(self.cache_read_input_tokens);
        self.cache_creation_input_tokens =
            (later.cache_creation_input_tokens).or(self.cache_creation_input_tokens);
        self.output_tokens = later.output_tokens.or(self.output_tokens);
        self.output_tokens_details = later.output_tokens_details.or(self.output_tokens_details);
    }
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BlockStart {
    ToolUse {
        id: String,
        name: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type")]
pub enum Delta {
    #[serde(rename = "text_delta")]
    Text { text: String },
    #[serde(rename = "thinking_delta")]
    Thinking { thinking: String },
    #[serde(rename = "input_json_delta")]
    Input { partial_json: String },
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Debug)]
pub struct StopDelta {
    #[serde(default)]
    pub stop_reason: Option<String>,
    /// What Anthropic's checks say about the answer.
    #[serde(default)]
    safeguard_results: serde_json::Value,
}

/// What the safety check of Claude Code's auto mode says about one call: that it may run, or why
/// it did not approve it.
pub type Check = Result<(), String>;

/// Why a call is not approved that the check left out.
pub const UNCHECKED: &str = "Claude Code's safety check did not run for this call";
/// Why a call is not approved whose arguments are not those in the model's answer, such as after
/// a hook of the machine's administrator.
pub const REWRITTEN: &str = "The arguments changed after Claude Code's safety check";
/// Why a command is not approved that names a file whose changes the conversation no longer has.
pub const SUMMARIZED: &str = "Claude Code's safety check no longer sees all of the agent's changes to a file this command names";
/// Why a file change is not approved that a symlink leads elsewhere.
pub const LED_ELSEWHERE: &str = "Claude Code's safety check did not see where this path leads";

impl StopDelta {
    /// The check of each of the answer's calls, by the call's id. It runs at Anthropic when Claude
    /// Code's permission mode is `auto`, and its result comes with the end of the answer.
    pub fn checks(&self) -> HashMap<String, Check> {
        #[derive(Deserialize)]
        struct Safeguard {
            r#type: String,
            status: Status,
        }
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Status {
            Available {
                tool_uses: HashMap<String, ToolUse>,
            },
            #[serde(other)]
            Other,
        }
        #[derive(Deserialize)]
        struct ToolUse {
            r#type: String,
            #[serde(default)]
            outcome: Option<String>,
            #[serde(default)]
            explanation: Option<String>,
        }
        let read = |result: &serde_json::Value| Safeguard::deserialize(result).ok();
        let results = self.safeguard_results.as_array().into_iter().flatten();
        let mut found = results
            .filter_map(read)
            .filter(|safeguard| safeguard.r#type == "dangerous_tool_use");
        // 2 results for the same calls could contradict each other.
        let (Some(only), None) = (found.next(), found.next()) else {
            return HashMap::new();
        };
        let Status::Available { tool_uses } = only.status else {
            return HashMap::new();
        };
        let check =
            |tool_use: ToolUse| match (tool_use.r#type.as_str(), tool_use.outcome.as_deref()) {
                ("evaluated", Some("not_flagged")) => Ok(()),
                ("evaluated", Some("flagged")) => {
                    let reason = tool_use.explanation.unwrap_or_default();
                    Err(match reason.trim().trim_matches(['[', ']']) {
                        "" => "Claude Code's safety check gave no reason".to_owned(),
                        reason => reason.to_owned(),
                    })
                }
                _ => Err(UNCHECKED.to_owned()),
            };
        (tool_uses.into_iter())
            .map(|(id, tool_use)| (id, check(tool_use)))
            .collect()
    }
}

/// A finished block of an assistant message, which is in the history from here on, or Claude
/// Code's own text about a failure.
#[derive(Deserialize, Debug)]
pub struct AssistantLine {
    pub uuid: String,
    pub message: AssistantMessage,
    /// The kind of a failure, such as `authentication_failed`. Then the message is Claude
    /// Code's, not the model's.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct AssistantMessage {
    pub id: String,
    /// `SYNTHETIC` for a message Claude Code wrote.
    pub model: String,
    pub content: Vec<AssistantBlock>,
    /// The same in each line of one message.
    pub usage: MessageUsage,
}

/// The `model` of a message no model wrote.
pub const SYNTHETIC: &str = "<synthetic>";

/// A block of an assistant message, with the fields of its `type`.
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct AssistantBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
    pub thinking: String,
    pub id: String,
    pub name: String,
    pub input: Option<Box<RawValue>>,
}

#[derive(Debug)]
pub struct UserLine {
    pub uuid: Option<String>,
    pub is_replay: bool,
    /// Empty when the content is a plain text.
    pub blocks: Vec<UserBlock>,
    /// The text of a message Claude Code wrote itself, such as a compaction's summary.
    pub synthetic: Option<String>,
}

/// What a compaction left, from its `compact_boundary` line.
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct Compacted {
    /// The size of the context before it.
    pub pre_tokens: u64,
    /// The estimated size of the messages after it, without the system prompt and the tools.
    pub post_tokens: u64,
    #[serde(rename = "preserved_messages")]
    pub kept: Option<KeptMessages>,
}

/// The messages of the last exchange, which a compaction keeps as they were.
#[derive(Deserialize, Debug)]
pub struct KeptMessages {
    /// The uuids of their lines. A user frame has the uuid cielR gave it.
    #[serde(rename = "all_uuids", default)]
    pub uuids: Vec<String>,
}

/// A block of a user line. Only tool results are kept: an echoed image is megabytes long.
#[derive(Deserialize, Debug)]
pub struct UserBlock {
    #[serde(default)]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub is_error: bool,
    /// The result: a text, or a list of blocks.
    #[serde(default)]
    pub content: Option<Box<RawValue>>,
}

impl UserBlock {
    /// The text of the result. A tool that a search loaded shows as its name.
    pub fn text(&self) -> String {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Content<'a> {
            Text(#[serde(borrow)] Cow<'a, str>),
            Blocks(Vec<Block>),
        }
        #[derive(Deserialize)]
        struct Block {
            #[serde(default)]
            text: Option<String>,
            #[serde(default)]
            tool_name: Option<String>,
        }
        let content = self.content.as_deref().map_or("\"\"", RawValue::get);
        match serde_json::from_str(content) {
            Ok(Content::Text(text)) => text.into_owned(),
            Ok(Content::Blocks(blocks)) => {
                let texts = blocks.into_iter().filter_map(|b| b.text.or(b.tool_name));
                texts.collect::<Vec<_>>().join("\n")
            }
            Err(_) => String::new(),
        }
    }
}

#[derive(Deserialize, Debug)]
pub struct ResultLine {
    pub subtype: String,
    #[serde(default)]
    pub is_error: bool,
    /// What Claude Code says about a failure.
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    /// The provider's HTTP status of a failure.
    #[serde(default)]
    pub api_error_status: Option<u16>,
    /// Why the turn ended, such as `prompt_too_long`.
    #[serde(default)]
    pub terminal_reason: Option<String>,
    /// By model, what the process has used since its start. Unlike the line's `usage`, it
    /// counts summary requests.
    #[serde(default, rename = "modelUsage")]
    model_usage: HashMap<String, ModelUsage>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
struct ModelUsage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
    thinking_tokens: u64,
    context_window: Option<u64>,
}

impl ResultLine {
    /// The context window of `model`, one of the turn's.
    pub fn context_window(&self, model: &str) -> Option<u64> {
        // Claude Code names a model here without the mark of its long variant.
        let model = model.strip_suffix(super::models::LONG).unwrap_or(model);
        self.model_usage.get(model)?.context_window
    }

    /// What the process has used since its start.
    pub fn used_so_far(&self) -> Usage {
        let models = self.model_usage.values().map(|model| Usage {
            uncached_input: model.input_tokens + model.cache_creation_input_tokens,
            cached_input: model.cache_read_input_tokens,
            output: model.output_tokens,
            reasoning: model.thinking_tokens,
        });
        models.fold(Usage::default(), Usage::add)
    }
}

impl ResultLine {
    fn failed(message: String) -> ResultLine {
        ResultLine {
            subtype: "unreadable".to_owned(),
            is_error: true,
            result: Some(message),
            stop_reason: None,
            api_error_status: None,
            terminal_reason: None,
            model_usage: Default::default(),
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RateLimit {
    /// `rejected` when the plan's limit is reached.
    pub status: String,
    /// The limit's window, such as `five_hour`. Absent for a refusal that is no plan limit.
    #[serde(default)]
    pub rate_limit_type: Option<String>,
    /// Unix seconds.
    #[serde(default)]
    pub resets_at: Option<i64>,
    /// The request ran past the plan's limit and is billed on top of the plan.
    #[serde(default)]
    pub is_using_overage: bool,
    /// How much of the plan is used.
    #[serde(default)]
    pub unified_windows: Option<PlanUsage>,
}

#[derive(Deserialize, Debug, Clone, Copy, Default)]
#[serde(default)]
pub struct PlanUsage {
    pub five_hour: Option<Used>,
    pub seven_day: Option<Used>,
}

#[derive(Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub struct Used {
    /// From 0 to 1.
    #[serde(default)]
    pub utilization: Option<f64>,
    /// In Unix seconds.
    #[serde(default)]
    pub resets_at: Option<i64>,
}

/// The content of a message Claude Code wrote itself.
#[derive(Deserialize)]
#[serde(untagged)]
enum SyntheticContent {
    Text(String),
    Blocks(Vec<TextBlock>),
}

#[derive(Deserialize)]
struct TextBlock {
    #[serde(default)]
    text: Option<String>,
}

impl SyntheticContent {
    fn text(self) -> Option<String> {
        match self {
            SyntheticContent::Text(text) => Some(text),
            SyntheticContent::Blocks(blocks) => blocks.into_iter().find_map(|block| block.text),
        }
    }
}

/// Reads one line of stdout. A line that is not JSON, or lacks a field cielR needs, is `Other`.
pub fn read(line: &[u8]) -> Line {
    try_read(line).unwrap_or(Line::Other)
}

fn try_read(line: &[u8]) -> serde_json::Result<Line> {
    #[derive(Deserialize)]
    struct Kind<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
        /// Set on a line of a tool that runs a model of its own, such as `WebFetch`.
        #[serde(borrow, default)]
        parent_tool_use_id: Option<Cow<'a, str>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct User<'a> {
        #[serde(default)]
        uuid: Option<String>,
        #[serde(default)]
        is_replay: bool,
        #[serde(default)]
        is_synthetic: bool,
        #[serde(borrow)]
        message: UserMessage<'a>,
    }
    #[derive(Deserialize)]
    struct UserMessage<'a> {
        #[serde(borrow)]
        content: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Stream {
        event: StreamEvent,
        #[serde(default)]
        abandoned_blocks: Option<serde::de::IgnoredAny>,
    }
    #[derive(Deserialize)]
    struct CommandLifecycle {
        command_uuid: String,
        state: Lifecycle,
    }
    #[derive(Deserialize)]
    struct System<'a> {
        #[serde(borrow)]
        subtype: Cow<'a, str>,
        #[serde(borrow, default)]
        status: Option<Cow<'a, str>>,
        #[serde(borrow, default)]
        compact_result: Option<Cow<'a, str>>,
        #[serde(default)]
        compact_error: Option<String>,
        #[serde(default)]
        compact_metadata: Compacted,
        #[serde(default, rename = "apiKeySource")]
        api_key_source: Option<String>,
    }
    #[derive(Deserialize)]
    struct RateLimitEvent {
        rate_limit_info: RateLimit,
    }
    #[derive(Deserialize)]
    struct ControlRequest<'a> {
        request_id: String,
        #[serde(borrow, default)]
        request: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Request {
        #[serde(default)]
        message: Option<sdk_server::Message>,
        /// Of a `hook_callback`.
        #[serde(default)]
        callback_id: Option<String>,
        #[serde(default, rename = "input")]
        hooked: Option<HookCall>,
    }
    #[derive(Deserialize)]
    struct ControlResponse {
        response: Response,
    }
    #[derive(Deserialize)]
    struct Response {
        request_id: String,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        response: Option<Box<Answer>>,
    }
    let kind: Kind = serde_json::from_slice(line)?;
    if kind.parent_tool_use_id.is_some() {
        return Ok(Line::Other);
    }
    Ok(match &*kind.kind {
        "stream_event" => {
            let line: Stream = serde_json::from_slice(line)?;
            Line::Stream(match line.event {
                StreamEvent::MessageStop { .. } => StreamEvent::MessageStop {
                    cut: line.abandoned_blocks.is_some(),
                },
                event => event,
            })
        }
        "assistant" => Line::Assistant(serde_json::from_slice(line)?),
        "user" => {
            let line: User = serde_json::from_slice(line)?;
            let content = line.message.content.get();
            Line::User(UserLine {
                uuid: line.uuid,
                is_replay: line.is_replay,
                blocks: serde_json::from_str(content).unwrap_or_default(),
                synthetic: match line.is_synthetic {
                    true => serde_json::from_str::<SyntheticContent>(content)?.text(),
                    false => None,
                },
            })
        }
        // The turn waits for it, so an unreadable one ends the turn too.
        "result" => Line::Result(serde_json::from_slice(line).unwrap_or_else(|error| {
            ResultLine::failed(format!(
                "Claude Code sent a result cielR cannot read: {error}."
            ))
        })),
        "system" => {
            let line: System = serde_json::from_slice(line)?;
            match (&*line.subtype, line.status.as_deref(), line.compact_result) {
                ("init", ..) => Line::Init {
                    api_key: line.api_key_source,
                },
                ("status", Some("compacting"), _) => Line::Compacting,
                ("status", _, Some(result)) => Line::CompactingEnded {
                    error: (result != "success")
                        .then(|| line.compact_error.unwrap_or_else(|| result.into_owned())),
                },
                ("compact_boundary", ..) => Line::Compacted(line.compact_metadata),
                _ => Line::Other,
            }
        }
        "command_lifecycle" => {
            let line: CommandLifecycle = serde_json::from_slice(line)?;
            Line::Lifecycle {
                frame: line.command_uuid,
                state: line.state,
            }
        }
        "rate_limit_event" => {
            Line::RateLimit(serde_json::from_slice::<RateLimitEvent>(line)?.rate_limit_info)
        }
        "control_request" => {
            let ControlRequest {
                request_id,
                request,
            } = serde_json::from_slice(line)?;
            let request = request.map_or("{}", RawValue::get);
            match serde_json::from_str::<Request>(request) {
                Ok(Request {
                    message: Some(message),
                    ..
                }) => Line::Mcp {
                    request_id,
                    message,
                },
                Ok(Request {
                    callback_id: Some(id),
                    ..
                }) if id == AFTER_PLAN => Line::AfterPlan { request_id },
                Ok(Request {
                    hooked: Some(call), ..
                }) => Line::Hook { request_id, call },
                Ok(_) => Line::UnknownRequest { request_id },
                Err(_) => Line::UnreadableRequest { request_id },
            }
        }
        "control_response" => {
            let line: ControlResponse = serde_json::from_slice(line)?;
            Line::ControlAnswer {
                request_id: line.response.request_id,
                error: line.response.error,
                answer: line.response.response.unwrap_or_default(),
            }
        }
        _ => Line::Other,
    })
}

/// A control request of cielR's.
#[derive(Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum Control<'a> {
    #[serde(rename_all = "camelCase")]
    Initialize {
        sdk_mcp_servers: [&'a str; 1],
        system_prompt: &'a str,
        hooks: Hooks,
    },
    /// Ends the running turn. `cancel_queued` also drops the frames whose turn has not
    /// started, which Claude Code would run next otherwise.
    Interrupt {
        cancel_queued: bool,
    },
    ApplyFlagSettings {
        settings: FlagSettings<'a>,
    },
    /// `auto` has each model request ask for the check that `StopDelta::checks` reads.
    SetPermissionMode {
        mode: &'a str,
    },
    /// Reads the plan's usage. `skip_behaviors` leaves out a scan of a week of transcripts.
    GetUsage {
        skip_behaviors: bool,
    },
    GetSettings,
    /// A message of cielR's MCP server `server_name` to Claude Code.
    McpMessage {
        server_name: &'a str,
        message: sdk_server::ListChanged,
    },
}

/// The settings that change. Claude Code keeps the others.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FlagSettings<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_mode: Option<AutoMode<'a>>,
}

#[derive(Serialize)]
pub struct AutoMode<'a> {
    /// What the safety check does not approve unless the user asked for it, in sentences.
    /// `$defaults` stands for Claude Code's own list.
    pub soft_deny: Vec<&'a str>,
}

/// The tools whose calls Claude Code asks about: cielR's, which it then runs without a check of its
/// own, and `WebFetch`.
const HOOKED_TOOLS: &str = "mcp__cielr__.*|WebFetch";

/// Registers the hooks behind `Line::Hook` and `Line::AfterPlan`.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Hooks {
    pre_tool_use: [Matcher; 1],
    post_tool_use: [Matcher; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Matcher {
    matcher: &'static str,
    hook_callback_ids: [&'static str; 1],
    /// In seconds. The answer of `may_run` can wait for the user.
    timeout: u32,
}

impl Hooks {
    pub fn new() -> Hooks {
        Hooks {
            pre_tool_use: [Matcher {
                matcher: HOOKED_TOOLS,
                hook_callback_ids: ["may_run"],
                timeout: 24 * 60 * 60,
            }],
            post_tool_use: [Matcher {
                matcher: "mcp__cielr__propose_plan",
                hook_callback_ids: [AFTER_PLAN],
                timeout: 60,
            }],
        }
    }
}

/// The id of the hook behind `Line::AfterPlan`.
const AFTER_PLAN: &str = "after_plan";

/// A control request as a line.
pub fn control(request_id: &str, request: &Control<'_>) -> Vec<u8> {
    #[derive(Serialize)]
    struct ControlRequest<'a> {
        r#type: &'static str,
        request_id: &'a str,
        request: &'a Control<'a>,
    }
    line(&ControlRequest {
        r#type: "control_request",
        request_id,
        request,
    })
}

/// The answer to Claude Code's MCP message `request_id`, as a line.
pub fn mcp_answer(request_id: &str, reply: &Reply) -> Vec<u8> {
    #[derive(Serialize)]
    struct Answer<'a> {
        mcp_response: &'a Reply,
    }
    control_answer(
        request_id,
        &Answer {
            mcp_response: reply,
        },
    )
}

/// The answer to `Line::Hook`, as a line: the call runs, or fails with `refused`.
pub fn hook_answer(request_id: &str, refused: Option<&str>) -> Vec<u8> {
    let decision = match refused {
        None => serde_json::json!({"permissionDecision": "allow"}),
        Some(reason) => serde_json::json!({
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }),
    };
    let mut answer = serde_json::json!({"hookSpecificOutput": decision});
    answer["hookSpecificOutput"]["hookEventName"] = "PreToolUse".into();
    control_answer(request_id, &answer)
}

/// The answer to `Line::AfterPlan`, as a line. With `ends`, Claude Code ends its turn once the
/// answer's other calls have their results, with a `result` as after a final answer.
pub fn after_plan_answer(request_id: &str, ends: bool) -> Vec<u8> {
    // The model reads the reason after the user's next message.
    let answer =
        serde_json::json!({"continue": !ends, "stopReason": "The turn ended with the plan."});
    control_answer(request_id, &answer)
}

/// An empty answer to a control request cielR does not know, as a line.
pub fn empty_answer(request_id: &str) -> Vec<u8> {
    control_answer(request_id, &serde_json::json!({}))
}

/// Tells Claude Code that its control request `request_id` failed, as a line. A tool call
/// becomes a failed one.
pub fn failed_answer(request_id: &str, error: &str) -> Vec<u8> {
    line(&serde_json::json!({
        "type": "control_response",
        "response": {"subtype": "error", "request_id": request_id, "error": error},
    }))
}

fn control_answer(request_id: &str, response: &impl Serialize) -> Vec<u8> {
    #[derive(Serialize)]
    struct ControlResponse<'a, R> {
        r#type: &'static str,
        response: Response<'a, R>,
    }
    #[derive(Serialize)]
    struct Response<'a, R> {
        subtype: &'static str,
        request_id: &'a str,
        response: &'a R,
    }
    line(&ControlResponse {
        r#type: "control_response",
        response: Response {
            subtype: "success",
            request_id,
            response,
        },
    })
}

#[derive(Serialize)]
struct Frame<'a, C> {
    r#type: &'static str,
    uuid: &'a str,
    #[serde(rename = "isSynthetic", skip_serializing_if = "Not::not")]
    synthetic: bool,
    #[serde(rename = "shouldQuery", skip_serializing_if = "Option::is_none")]
    query: Option<bool>,
    message: FrameMessage<C>,
}

#[derive(Serialize)]
struct FrameMessage<C> {
    role: &'static str,
    content: C,
}

fn frame(uuid: &str, content: impl Serialize) -> Vec<u8> {
    line(&frame_of(uuid, content))
}

fn frame_of<C>(uuid: &str, content: C) -> Frame<'_, C> {
    Frame {
        r#type: "user",
        uuid,
        synthetic: false,
        query: None,
        message: FrameMessage {
            role: "user",
            content,
        },
    }
}

/// A user frame with text of cielR's own. Claude Code marks it for the model as not from the user.
/// With `silent` it asks the model nothing and waits in the history for the next frame.
pub fn notice_frame(uuid: &str, text: &str, silent: bool) -> Vec<u8> {
    line(&Frame {
        synthetic: true,
        query: silent.then_some(false),
        ..frame_of(uuid, text)
    })
}

/// The user frame that runs Claude Code's `/compact`, with `instructions` for the summary.
pub fn compact_frame(uuid: &str, instructions: Option<&str>) -> Vec<u8> {
    let instructions = instructions.unwrap_or_default();
    frame(uuid, format!("/compact {instructions}").trim_end())
}

/// A user frame as a line. `before` is text of cielR's own that goes in front of the prompt's
/// `parts`. A text that starts with `/` gets a space in front, because Claude Code would run it
/// as one of its own commands: `/clear` wipes the thread.
pub fn user_frame(uuid: &str, before: Option<&str>, parts: &[Part]) -> Vec<u8> {
    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Block<'a> {
        Text { text: Cow<'a, str> },
        Image { source: Source<'a> },
    }
    #[derive(Serialize)]
    struct Source<'a> {
        r#type: &'static str,
        media_type: &'a str,
        data: String,
    }
    let before = before.map(|text| Block::Text { text: text.into() });
    let parts = parts.iter().map(|part| match part {
        Part::Text(text) if text.starts_with('/') => Block::Text {
            text: format!(" {text}").into(),
        },
        Part::Text(text) => Block::Text { text: text.into() },
        Part::Image { data, mime } => Block::Image {
            source: Source {
                r#type: "base64",
                media_type: mime,
                data: base64::engine::general_purpose::STANDARD.encode(data),
            },
        },
    });
    let blocks: Vec<Block> = before.into_iter().chain(parts).collect();
    frame(uuid, blocks)
}

fn line(message: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).expect("cielR's messages serialize");
    line.push(b'\n');
    line
}
