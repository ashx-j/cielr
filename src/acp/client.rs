//! What the client sends cielR: the requests and notifications of "ACP: initialize" in
//! `reference/contract.md`, and the answers to cielR's own requests. Read leniently: a field
//! cielR does not use is ignored, because Ciel's `initialize` mixes 2 protocol versions.
//!
//! `Serialize` is derived for the fixture test alone. It writes each of Ciel's lines back from
//! these types and compares the result with the fixture, so a misspelled or missing field in a
//! fixture fails although cielR itself would ignore it.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "later slices of phase 2 read forks, capabilities and MCP servers"
    )
)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::PathBuf;

#[cfg(test)]
use serde::Serialize;
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

use super::agent::PermissionOptionKind;
use super::common::{CielrMeta, ContentBlock, Empty, SessionId, TurnId};
use crate::limits::ACP_IMAGES_CUT_FROM_BYTES;

/// The name Ciel gives itself in `initialize`.
const CIEL_CLIENT: &str = "t3-code";

/// A request from the client, read by its method with `parse`.
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(test, serde(tag = "method", content = "params"))]
pub enum ClientRequest {
    #[cfg_attr(test, serde(rename = "initialize"))]
    Initialize(InitializeRequest),
    #[cfg_attr(test, serde(rename = "session/new"))]
    NewSession(NewSessionRequest),
    #[cfg_attr(test, serde(rename = "session/resume"))]
    ResumeSession(ResumeSessionRequest),
    #[cfg_attr(test, serde(rename = "session/fork"))]
    ForkSession(ForkSessionRequest),
    #[cfg_attr(test, serde(rename = "session/close"))]
    CloseSession(SessionRef),
    /// This and the next 2 are not for Ciel.
    #[cfg_attr(test, serde(rename = "session/list"))]
    ListSessions(ListSessionsRequest),
    #[cfg_attr(test, serde(rename = "session/delete"))]
    DeleteSession(SessionRef),
    #[cfg_attr(test, serde(rename = "session/load"))]
    LoadSession(ResumeSessionRequest),
    #[cfg_attr(test, serde(rename = "session/prompt"))]
    Prompt(PromptRequest),
    #[cfg_attr(test, serde(rename = "session/set_config_option"))]
    SetConfigOption(SetConfigOptionRequest),
    /// Not for Ciel.
    #[cfg_attr(test, serde(rename = "session/set_mode"))]
    SetMode(SetModeRequest),
    #[cfg_attr(test, serde(rename = "_cielr/background_stop"))]
    BackgroundStop(BackgroundStopRequest),
}

impl ClientRequest {
    /// Reads a request's params by its method. `Ok(None)` is a method cielR does not implement,
    /// such as `session/load`, which gets `RpcError::MethodNotFound`. An `Err` gets
    /// `RpcError::InvalidParams`.
    pub fn parse(method: &str, params: &RawValue) -> serde_json::Result<Option<Self>> {
        // A function for each request, so a thread holds only the parsers of those it gets.
        #[inline(never)]
        fn read<T: DeserializeOwned>(params: &RawValue) -> serde_json::Result<T> {
            serde_json::from_str(params.get())
        }
        Ok(Some(match method {
            "initialize" => Self::Initialize(read(params)?),
            "session/new" => Self::NewSession(read(params)?),
            "session/resume" => Self::ResumeSession(read(params)?),
            "session/fork" => Self::ForkSession(read(params)?),
            "session/close" => Self::CloseSession(read(params)?),
            "session/list" => Self::ListSessions(read(params)?),
            "session/delete" => Self::DeleteSession(read(params)?),
            "session/load" => Self::LoadSession(read(params)?),
            "session/prompt" => Self::Prompt(read(params)?),
            "session/set_config_option" => Self::SetConfigOption(read(params)?),
            "session/set_mode" => Self::SetMode(read(params)?),
            "_cielr/background_stop" => Self::BackgroundStop(read(params)?),
            _ => return Ok(None),
        }))
    }
}

/// A notification from the client, read by its method with `parse`.
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(test, serde(tag = "method", content = "params"))]
pub enum ClientNotification {
    #[cfg_attr(test, serde(rename = "session/cancel"))]
    Cancel(SessionRef),
    /// `_cielr/prewarm`: a prompt is likely soon.
    #[cfg_attr(test, serde(rename = "_cielr/prewarm"))]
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
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct InitializeRequest {
    #[serde(default)]
    client_capabilities: ClientCapabilities,
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    client_info: Option<ClientInfo>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
struct ClientInfo {
    #[serde(default)]
    name: String,
}

/// Who cielR talks to, by its `initialize`. Before that, a client that offers nothing.
#[derive(Clone, Copy, Default)]
pub struct Client {
    /// Ciel. It decides only what "What only Ciel gets" in the contract lists. Everything else
    /// goes by what the client offers.
    pub ciel: bool,
    /// cielR may ask questions with `elicitation/create`.
    pub forms: bool,
    /// cielR may send `compaction_update`.
    pub compactions: bool,
    /// cielR may send a `notice`.
    pub notices: bool,
    /// cielR may send a `plan_update`, which Ciel takes without offering it.
    pub plans: bool,
    /// The client runs cielR in a terminal for a sign-in.
    pub terminal_sign_in: bool,
}

impl InitializeRequest {
    pub fn client(&self) -> Client {
        let offered = &self.client_capabilities;
        let session = offered.session.as_ref();
        let ciel = (self.client_info.as_ref()).is_some_and(|info| info.name == CIEL_CLIENT);
        Client {
            ciel,
            forms: (offered.elicitation.as_ref()).is_some_and(|e| e.form.is_some()),
            compactions: session.is_some_and(|s| s.compaction.is_some()),
            notices: session.is_some_and(|s| s.notices.is_some()),
            plans: ciel || offered.plan.is_some(),
            terminal_sign_in: offered.auth.as_ref().is_some_and(|auth| auth.terminal),
        }
    }
}

/// The client capabilities cielR acts on. A capability is offered when its object is present.
#[derive(Deserialize, Default)]
#[cfg_attr(test, derive(Serialize))]
#[serde(default)]
struct ClientCapabilities {
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    session: Option<ClientSessionCapabilities>,
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    elicitation: Option<ElicitationCapabilities>,
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    plan: Option<Empty>,
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    auth: Option<AuthCapabilities>,
}

#[derive(Deserialize, Default)]
#[cfg_attr(test, derive(Serialize))]
#[serde(default)]
struct AuthCapabilities {
    #[serde(deserialize_with = "is_true")]
    terminal: bool,
}

/// Newer versions of ACP read a value of another type as `false`.
fn is_true<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde_json::Value::deserialize(deserializer).map(|value| value == true)
}

/// `clientCapabilities.session`.
#[derive(Deserialize, Default)]
#[cfg_attr(test, derive(Serialize))]
#[serde(default)]
struct ClientSessionCapabilities {
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    compaction: Option<Empty>,
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    notices: Option<Empty>,
}

/// `clientCapabilities.elicitation`.
#[derive(Deserialize, Default)]
#[cfg_attr(test, derive(Serialize))]
#[serde(default)]
struct ElicitationCapabilities {
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    form: Option<Empty>,
}

/// `session/new`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct NewSessionRequest {
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
}

/// `session/resume`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionRequest {
    pub session_id: SessionId<'static>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
}

/// `session/list`. Both fields may be `null`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsRequest {
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    pub cwd: Option<PathBuf>,
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    pub cursor: Option<String>,
}

/// `session/fork`. `session_id` is the source thread's.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct ForkSessionRequest {
    pub session_id: SessionId<'static>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    #[serde(rename = "_meta", default)]
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    meta: Option<CielrMeta<Option<ForkFrom>>>,
}

/// `_meta.cielr` of a fork from a turn. Other clients may put keys of their own next to
/// `cielr`, which cielR ignores.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
struct ForkFrom {
    turn_id: TurnId<'static>,
}

impl ForkSessionRequest {
    /// The turn the fork ends at, or `None` for the source's last finished turn.
    pub fn turn_id(&self) -> Option<&TurnId<'static>> {
        let from = self.meta.as_ref()?.cielr.as_ref()?;
        Some(&from.turn_id)
    }
}

/// An MCP server of an activation. Any other kind, such as SSE, is kept by name for the warning cielR
/// writes on stderr. An entry of the 2 kinds that cielR cannot read fails the activation.
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(test, serde(untagged))]
pub enum McpServer {
    Http(HttpMcpServer),
    /// ACP sends it without a `type`.
    Stdio(StdioMcpServer),
    Other {
        #[cfg_attr(test, serde(rename = "type"))]
        kind: String,
        name: String,
    },
}

impl<'de> Deserialize<'de> for McpServer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Other {
            #[serde(rename = "type")]
            kind: String,
            name: String,
        }

        // Activations are rare, so reading the entry twice through a `Value` costs nothing.
        let value = serde_json::Value::deserialize(deserializer)?;
        let kind = value.get("type").and_then(|kind| kind.as_str());
        match kind {
            Some("http") => serde_json::from_value(value).map(Self::Http),
            None | Some("stdio") => serde_json::from_value(value).map(Self::Stdio),
            Some(_) => {
                serde_json::from_value(value).map(|Other { kind, name }| Self::Other { kind, name })
            }
        }
        .map_err(D::Error::custom)
    }
}

/// An MCP server cielR connects to over HTTP.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
pub struct HttpMcpServer {
    #[serde(rename = "type")]
    kind: HttpKind,
    pub name: String,
    pub url: String,
    /// Sent unchanged with every request to the server, and never stored.
    #[serde(default, deserialize_with = "null_is_empty")]
    pub headers: Vec<NamedValue>,
}

/// An MCP server cielR starts.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
pub struct StdioMcpServer {
    pub name: String,
    pub command: String,
    #[serde(default, deserialize_with = "null_is_empty")]
    pub args: Vec<String>,
    #[serde(default, deserialize_with = "null_is_empty")]
    pub env: Vec<NamedValue>,
}

fn null_is_empty<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Option::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// `"type": "http"`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
enum HttpKind {
    #[serde(rename = "http")]
    Http,
}

/// One header of an HTTP MCP server, or a variable of a stdio one.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
pub struct NamedValue {
    pub name: String,
    pub value: String,
}

/// `session/prompt`. A prompt during a turn steers it.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct PromptRequest {
    pub session_id: SessionId<'static>,
    pub prompt: Vec<ContentBlock<'static>>,
    #[serde(rename = "_meta", default)]
    #[cfg_attr(test, serde(skip_serializing_if = "Option::is_none"))]
    meta: Option<CielrMeta<Option<PromptMeta>>>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
struct PromptMeta {
    request: Option<Request>,
}

/// `_meta.cielr.request` of a prompt: the message as its sender wrote it, before the client put
/// anything around it. cielR believes it completely.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(Serialize))]
pub struct Request {
    pub from: Sender,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "lowercase")]
pub enum Sender {
    User,
    /// An agent, a schedule or the client itself: the prompt holds no words of the user.
    #[serde(other)]
    Other,
}

/// The data of a prompt's image, cut out of the prompt's line.
pub struct CutImage {
    /// Where it was in the line, counted without the images.
    at: usize,
    data: String,
}

/// Cuts the data of a prompt's images out of its line, so that no step after it copies them.
/// `PromptRequest::put_images` gives them to the prompt, and `uncut` makes the line whole again.
pub fn take_images(line: &mut Vec<u8>) -> Vec<CutImage> {
    match image_places(line) {
        none if none.is_empty() => Vec::new(),
        places => cut(line, places),
    }
}

/// `take_images` of a line that has some, at `places`. Most lines have none, so this is not part of
/// what every thread runs.
#[inline(never)]
fn cut(line: &mut Vec<u8>, places: Vec<Range<usize>>) -> Vec<CutImage> {
    let size: usize = places.iter().map(Range::len).sum();
    let ends = (places.iter().skip(1).map(|next| next.start)).chain([line.len()]);
    let texts = places.iter().zip(ends).map(|(place, end)| place.end..end);
    let datas: Vec<Vec<u8>> = if size < line.len() - size {
        let datas = places.iter().map(|place| line[place.clone()].to_vec());
        let datas = datas.collect();
        let mut kept = places[0].start;
        for text in texts {
            let len = text.len();
            line.copy_within(text, kept);
            kept += len;
        }
        line.truncate(kept);
        line.shrink_to_fit();
        datas
    } else {
        // The images are most of the line, so the first one keeps its memory.
        let mut rest = Vec::with_capacity(line.len() - size);
        rest.extend_from_slice(&line[..places[0].start]);
        texts.for_each(|text| rest.extend_from_slice(&line[text]));
        let mut line = std::mem::replace(line, rest);
        let mut cut = |place: &Range<usize>| {
            line.truncate(place.end);
            let data = line.split_off(place.start);
            line.shrink_to_fit();
            data
        };
        let mut datas: Vec<_> = places[1..].iter().rev().map(&mut cut).collect();
        line.truncate(places[0].end);
        line.drain(..places[0].start);
        line.shrink_to_fit();
        datas.push(line);
        datas.reverse();
        datas
    };
    let mut before = 0;
    let images = places.into_iter().zip(datas).map(|(place, data)| {
        let at = place.start - before;
        before += place.len();
        let data = String::from_utf8(data).expect("it was a string in the line");
        CutImage { at, data }
    });
    images.collect()
}

/// Puts the images back into the line they were cut out of.
pub fn uncut(line: &mut Vec<u8>, images: Vec<CutImage>) {
    let size: usize = images.iter().map(|image| image.data.len()).sum();
    let mut whole = Vec::with_capacity(line.len() + size);
    let mut from = 0;
    for CutImage { at, data } in images {
        whole.extend_from_slice(&line[from..at]);
        whole.extend_from_slice(data.as_bytes());
        from = at;
    }
    whole.extend_from_slice(&line[from..]);
    *line = whole;
}

/// Where the data of each image is in the line of a prompt. None for any other line, nor for one
/// with an image that is empty or written with escapes.
fn image_places(line: &[u8]) -> Vec<Range<usize>> {
    #[derive(Deserialize)]
    struct Prompt<'a> {
        #[serde(borrow)]
        params: Params<'a>,
    }
    #[derive(Deserialize)]
    struct Params<'a> {
        #[serde(borrow)]
        prompt: Vec<Block<'a>>,
    }
    #[derive(Deserialize)]
    struct Block<'a> {
        #[serde(borrow, rename = "type")]
        kind: Cow<'a, str>,
        #[serde(borrow, default)]
        data: Cow<'a, str>,
    }
    if line.len() < ACP_IMAGES_CUT_FROM_BYTES {
        return Vec::new();
    }
    // A text in a prompt has its quotes escaped, so only an image has this.
    let text = str::from_utf8(line).unwrap_or_default();
    if !text.contains("\"image\"") {
        return Vec::new();
    }
    let Ok(prompt) = serde_json::from_str::<Prompt>(text) else {
        return Vec::new();
    };
    let images = (prompt.params.prompt.into_iter()).filter(|block| block.kind == "image");
    let places = images.map(|image| match image.data {
        Cow::Borrowed(data) if !data.is_empty() => {
            let start = data.as_ptr() as usize - line.as_ptr() as usize;
            Some(start..start + data.len())
        }
        _ => None,
    });
    places.collect::<Option<_>>().unwrap_or_default()
}

impl PromptRequest {
    /// Puts back what `take_images` cut out of this prompt's line.
    pub fn put_images(&mut self, images: Vec<CutImage>) {
        let empty = self.prompt.iter_mut().filter_map(|block| match block {
            ContentBlock::Image { data, .. } => Some(data),
            _ => None,
        });
        for (data, image) in empty.zip(images) {
            *data = Cow::Owned(image.data);
        }
    }

    pub fn into_parts(self) -> (Vec<ContentBlock<'static>>, Option<Request>) {
        let request = (self.meta.and_then(|meta| meta.cielr)).and_then(|cielr| cielr.request);
        (self.prompt, request)
    }
}

/// `session/set_config_option`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct SetConfigOptionRequest {
    pub session_id: SessionId<'static>,
    pub config_id: String,
    pub value: String,
}

/// `session/set_mode`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct SetModeRequest {
    pub session_id: SessionId<'static>,
    pub mode_id: String,
}

/// Params that name a session only: `session/close`, `session/delete`, `session/cancel`,
/// `_cielr/prewarm`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    pub session_id: SessionId<'static>,
}

/// `_cielr/background_stop`: the user stops a background command.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundStopRequest {
    pub session_id: SessionId<'static>,
    pub task_id: String,
}

/// The answer to `session/request_permission`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
pub struct RequestPermissionResponse {
    pub outcome: PermissionOutcome,
}

/// The user's choice on a permission request.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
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
#[cfg_attr(test, derive(Serialize))]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationResponse {
    Accept {
        /// Answers by field name, `q1` to `q4`.
        #[serde(default)]
        content: BTreeMap<String, Answer>,
        #[serde(rename = "_meta", default)]
        #[cfg_attr(test, serde(skip_serializing_if = "serde_json::Value::is_null"))]
        meta: serde_json::Value,
    },
    Decline,
    Cancel,
}

/// `_meta.cielr` of an accepted form.
#[derive(Deserialize)]
pub struct AnswerMeta {
    answer: Answering,
}

#[derive(Deserialize)]
struct Answering {
    from: Sender,
}

impl AnswerMeta {
    /// Who the client says gave the answers. A field cielR cannot read says nothing: a response
    /// has no way to fail, and the answers still count for the model.
    pub fn sender(meta: serde_json::Value) -> Option<Sender> {
        let meta = serde_json::from_value::<CielrMeta<AnswerMeta>>(meta).ok()?;
        Some(meta.cielr.answer.from)
    }
}

/// The answer to one question: a choice's value or free text, or several values. Anything
/// else is `Unreadable`, which leaves only that question unanswered.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(untagged)]
pub enum Answer {
    One(String),
    Several(Vec<String>),
    Unreadable(serde_json::Value),
}

#[cfg(test)]
mod tests {
    use super::{InitializeRequest, McpServer, PromptRequest, take_images, uncut};
    use crate::acp::jsonrpc::Envelope;
    use crate::limits::ACP_IMAGES_CUT_FROM_BYTES;

    /// The params of a prompt line, read as the server reads them, and how many images were cut.
    fn read(line: &str) -> (serde_json::Value, usize) {
        let whole = line.as_bytes();
        let mut line = whole.to_vec();
        let images = take_images(&mut line);
        uncut(&mut line, images);
        assert!(line == whole, "the line is whole again");
        let images = take_images(&mut line);
        let count = images.len();
        let envelope: Envelope = serde_json::from_slice(&line).unwrap();
        let mut prompt: PromptRequest =
            serde_json::from_str(envelope.params.unwrap().get()).unwrap();
        prompt.put_images(images);
        (serde_json::to_value(prompt).unwrap(), count)
    }

    #[test]
    fn null_is_an_empty_list_and_no_sign_in() {
        for (server, field) in [
            (
                r#"{"name":"a","command":"b","args":null,"env":null}"#,
                "env",
            ),
            (
                r#"{"type":"http","name":"a","url":"b","headers":null}"#,
                "headers",
            ),
        ] {
            let server: McpServer = serde_json::from_str(server).unwrap();
            assert_eq!(
                serde_json::to_value(server).unwrap()[field],
                serde_json::json!([])
            );
        }
        for (terminal, offered) in [
            ("true", true),
            ("false", false),
            ("null", false),
            ("{}", false),
        ] {
            let line = format!(
                r#"{{"protocolVersion":1,"clientCapabilities":{{"auth":{{"terminal":{terminal}}}}}}}"#
            );
            let request: InitializeRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(request.client().terminal_sign_in, offered, "{terminal}");
        }
    }

    #[test]
    fn images_cut_out_of_a_line_come_back_in_their_places() {
        let long = "QUJD".repeat(ACP_IMAGES_CUT_FROM_BYTES / 4);
        let text = r#"{"type":"text","text":"\"data\":\"x\" ü"}"#;
        let image =
            |data: &str| format!(r#"{{"type":"image","data":"{data}","mimeType":"image/png"}}"#);
        for (blocks, cut) in [
            (vec![image(&long)], 1),
            (vec![text.into(), image(&long), text.into()], 1),
            (
                vec![image("QQ=="), text.into(), image(&long), image("Qg==")],
                3,
            ),
            // The images are the smaller part of the line.
            (vec![text.replace("ü", &long), image("QQ==")], 1),
            (
                vec![
                    image("QQ=="),
                    text.replace("ü", &long),
                    image("Qg=="),
                    image("QUI="),
                    text.into(),
                ],
                3,
            ),
            // An empty image and one with an escape go the slow way.
            (vec![image(""), image(&long)], 0),
            (vec![image(&long.replacen("QUJD", r"\/UJD", 1))], 0),
            (vec![text.replace("ü", &long)], 0),
        ] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{{"sessionId":"s","prompt":[{}]}}}}"#,
                blocks.join(",")
            );
            let whole: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(
                read(&line) == (whole["params"].clone(), cut),
                "{cut} images"
            );
        }
    }

    #[test]
    fn mcp_servers_of_an_unknown_kind_are_kept_by_name_and_a_bad_http_entry_fails() {
        let sse = r#"{"type": "sse", "name": "files", "url": "http://a.example/", "headers": []}"#;
        let Ok(McpServer::Other { kind, name }) = serde_json::from_str(sse) else {
            panic!("an SSE server is not Other");
        };
        assert_eq!((kind.as_str(), name.as_str()), ("sse", "files"));
        let no_url = r#"{"type": "http", "name": "ciel", "headers": []}"#;
        assert!(serde_json::from_str::<McpServer>(no_url).is_err());
    }
}
