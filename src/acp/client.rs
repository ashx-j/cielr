//! What the client sends cielR: the requests and notifications of "ACP: initialize" in
//! `reference/contract.md`, and the answers to cielR's own requests. Read leniently: a field
//! cielR does not use is ignored.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;

use super::agent::PermissionOptionKind;
use super::common::{ContentBlock, SessionId, TurnId, TurnRef};

/// A request from the client, read by its method.
pub enum ClientRequest {
    Initialize(InitializeRequest),
    NewSession(NewSessionRequest),
    ResumeSession(ResumeSessionRequest),
    ForkSession(ForkSessionRequest),
    CloseSession(SessionRef),
    Prompt(PromptRequest),
    SetConfigOption(SetConfigOptionRequest),
}

impl ClientRequest {
    /// Reads a request's params by its method. `Ok(None)` is a method cielR does not implement,
    /// such as `session/load`, which the reader answers with `METHOD_NOT_FOUND`.
    pub fn parse(method: &str, params: &RawValue) -> serde_json::Result<Option<Self>> {
        let params = params.get();
        Ok(Some(match method {
            "initialize" => Self::Initialize(serde_json::from_str(params)?),
            "session/new" => Self::NewSession(serde_json::from_str(params)?),
            "session/resume" => Self::ResumeSession(serde_json::from_str(params)?),
            "session/fork" => Self::ForkSession(serde_json::from_str(params)?),
            "session/close" => Self::CloseSession(serde_json::from_str(params)?),
            "session/prompt" => Self::Prompt(serde_json::from_str(params)?),
            "session/set_config_option" => Self::SetConfigOption(serde_json::from_str(params)?),
            _ => return Ok(None),
        }))
    }
}

/// A notification from the client, read by its method.
pub enum ClientNotification {
    Cancel(SessionRef),
    /// `_cielr/prewarm`: a prompt is likely soon.
    Prewarm(SessionRef),
}

impl ClientNotification {
    /// Reads a notification's params by its method. `Ok(None)` is a method cielR ignores.
    pub fn parse(method: &str, params: &RawValue) -> serde_json::Result<Option<Self>> {
        let params = params.get();
        Ok(Some(match method {
            "session/cancel" => Self::Cancel(serde_json::from_str(params)?),
            "_cielr/prewarm" => Self::Prewarm(serde_json::from_str(params)?),
            _ => return Ok(None),
        }))
    }
}

/// `initialize`. Ciel also sends version 2 fields (`protocolVersion: 2`, `info`,
/// `capabilities`), which cielR ignores: it always answers in the version 1 shape.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeRequest {
    #[serde(default)]
    pub client_capabilities: ClientCapabilities,
}

/// The client capabilities cielR acts on. A capability is offered when its object is present.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ClientCapabilities {
    session: ClientSessionCapabilities,
    elicitation: ElicitationCapabilities,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ClientSessionCapabilities {
    compaction: Option<IgnoredAny>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ElicitationCapabilities {
    form: Option<IgnoredAny>,
}

impl ClientCapabilities {
    /// Whether cielR may send `compaction_update`.
    pub fn compaction(&self) -> bool {
        self.session.compaction.is_some()
    }

    /// Whether cielR may ask questions with `elicitation/create`.
    pub fn forms(&self) -> bool {
        self.elicitation.form.is_some()
    }
}

/// `session/new`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionRequest {
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
}

/// `session/resume`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionRequest {
    pub session_id: SessionId,
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
}

/// `session/fork`. `session_id` is the source thread's.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkSessionRequest {
    pub session_id: SessionId,
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    #[serde(rename = "_meta", default)]
    meta: Option<ForkMeta>,
}

/// A fork's `_meta`. Other clients may put keys of their own next to `cielr`.
#[derive(Deserialize)]
struct ForkMeta {
    cielr: Option<TurnRef>,
}

impl ForkSessionRequest {
    /// The turn the fork ends at, or `None` for the source's last finished turn.
    pub fn turn_id(&self) -> Option<&TurnId> {
        let cielr = self.meta.as_ref()?.cielr.as_ref()?;
        Some(&cielr.turn_id)
    }
}

/// An MCP server of an activation. cielR uses HTTP servers only.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum McpServer {
    Http(HttpMcpServer),
    /// A stdio or SSE server, which cielR skips with a warning on stderr.
    Other {
        name: String,
    },
}

#[derive(Deserialize)]
pub struct HttpMcpServer {
    #[serde(rename = "type")]
    _kind: HttpKind,
    pub name: String,
    pub url: String,
    /// Sent unchanged with every request to the server, and never stored.
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
}

#[derive(Deserialize)]
enum HttpKind {
    #[serde(rename = "http")]
    Http,
}

#[derive(Deserialize)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

/// `session/prompt`. A prompt during a turn steers it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRequest {
    pub session_id: SessionId,
    pub prompt: Vec<ContentBlock>,
}

/// `session/set_config_option`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetConfigOptionRequest {
    pub session_id: SessionId,
    pub config_id: String,
    pub value: String,
}

/// Params that name a session only: `session/close`, `session/cancel`, `_cielr/prewarm`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    pub session_id: SessionId,
}

/// The answer to `session/request_permission`.
#[derive(Deserialize)]
pub struct RequestPermissionResponse {
    pub outcome: PermissionOutcome,
}

#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionOutcome {
    /// The turn is cancelled, the same as with `session/cancel`.
    Cancelled,
    Selected {
        #[serde(rename = "optionId")]
        option_id: PermissionOptionKind,
    },
}

/// The answer to `elicitation/create`. `Decline` and `Cancel` reach the model as "the user did
/// not answer", and neither ends the turn.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationResponse {
    Accept {
        /// Answers by field name, `q1` to `q4`.
        #[serde(default)]
        content: BTreeMap<String, Answer>,
    },
    Decline,
    Cancel,
}

/// The answer to one question: a choice's value or free text, or several values.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum Answer {
    One(String),
    Several(Vec<String>),
}
