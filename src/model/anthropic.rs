//! Anthropic Messages API (route `anthropic`): how a request is written and its stream read. The
//! client, with its retries and deadlines, is `responses::Client`. "Anthropic API key route" in
//! `reference/native-routes.md` has the rules.
//!
//! A thread's log holds cielR's own items (messages, tool results, level changes, found tools) in
//! the shape the Responses API takes, on this route too, and the model's content blocks as they
//! came. `write_messages` turns them into messages:
//!
//! - Each run of content blocks is an `assistant` message, sent back byte for byte.
//! - What follows it, up to the next run, is one `user` message with the results of its calls
//!   first, in the order of the calls, then the texts and images. After it comes one `system`
//!   message with the tools found and the thinking level set meanwhile.
//!
//! An answer closes what came before it, so an item added later changes no earlier message.
//! The prompt cache and the check on thinking blocks both need that.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::Usage;
use super::responses::{
    BodyWriter, Content, Finished, InputItem, ItemView, LogWindow, Namespace, Prefix, Status, Stop,
    StreamEvent, raw, to_json,
};
use crate::identity;
use crate::limits::ANTHROPIC_MAX_TOKENS;
use crate::mcp::toolbox::CIEL;

pub const URL: &str = "https://api.anthropic.com/v1/messages";

/// The model list, all of it in one page.
pub const MODELS_URL: &str = "https://api.anthropic.com/v1/models?limit=1000";

pub const VERSION: &str = "2026-10-21";

/// A thinking level inside `messages`, a tool defined inside `messages`, and the setting for
/// thinking blocks that no longer match what came before them.
pub const BETAS: &str = "mid-conversation-output-config-2026-07-01,inline-tools-2026-09-15,thinking-binding-controls-2026-08-01";

/// The API's own tool, which finds deferred tools by their names and descriptions.
const SEARCH_TOOL: &str = "tool_search_tool_bm25_20251119";
const SEARCH_TOOL_NAME: &str = "tool_search_tool_bm25";

/// The longest tool name the API takes.
const TOOL_NAME_MAX: usize = 128;

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Serialize)]
struct CacheControl {
    r#type: &'static str,
}

const EPHEMERAL: CacheControl = CacheControl {
    r#type: "ephemeral",
};

#[derive(Serialize)]
struct Effort<'a> {
    effort: &'a str,
}

/// A tool definition. The API leaves a deferred one out of the model's context, and out of the
/// cached start of the prompt, until a search finds it.
#[derive(Serialize)]
struct Tool<'a> {
    name: Cow<'a, str>,
    description: &'a str,
    input_schema: Cow<'a, RawValue>,
    /// Makes the model's calls follow the schema.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    strict: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    defer_loading: bool,
}

/// The front of every request of a thread, up to and with `"messages":[`. The body is these
/// bytes, the messages, then `]}`.
///
/// The system prompt has a cache mark of its own, so threads share it and the tools before it.
/// The mark at the top level moves with the last block of the newest message. An `uncached`
/// request has neither, because writing to the cache costs more than plain input.
///
/// Not a part of `responses::encode_prefix`, since a thread of another route never runs this.
#[inline(never)]
pub fn encode_prefix(prefix: &Prefix<'_>) -> Vec<u8> {
    #[derive(Serialize)]
    struct Head<'a> {
        model: &'a str,
        max_tokens: u32,
        stream: bool,
        thinking: Thinking,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_config: Option<Effort<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tools: Vec<Entry<'a>>,
        system: [System<'a>; 1],
        messages: [(); 0],
    }
    /// Without `display` the summaries stay empty. A block that no longer matches what came
    /// before it, as after a compaction or a fork into another folder, is dropped and not refused.
    #[derive(Serialize)]
    struct Thinking {
        r#type: &'static str,
        display: &'static str,
        block_binding: Binding,
    }
    #[derive(Serialize)]
    struct Binding {
        prefix_mismatch_behavior: &'static str,
    }
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Entry<'a> {
        Search {
            r#type: &'static str,
            name: &'static str,
        },
        Tool(Tool<'a>),
    }
    #[derive(Serialize)]
    struct System<'a> {
        r#type: &'static str,
        text: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    }

    let (own, found): (Vec<_>, Vec<_>) =
        (prefix.tools.iter()).partition(|namespace| namespace.name == identity::NAME);
    let mut tools: Vec<Entry> = definitions(own, true).map(Entry::Tool).collect();
    if found.iter().any(|namespace| is_deferred(namespace.name)) {
        tools.push(Entry::Search {
            r#type: SEARCH_TOOL,
            name: SEARCH_TOOL_NAME,
        });
    }
    tools.extend(definitions(found, false).map(Entry::Tool));
    let cache_control = (!prefix.uncached).then_some(EPHEMERAL);
    let mut out = to_json(&Head {
        model: prefix.model,
        max_tokens: ANTHROPIC_MAX_TOKENS,
        stream: true,
        thinking: Thinking {
            r#type: "adaptive",
            display: "summarized",
            block_binding: Binding {
                prefix_mismatch_behavior: "drop_block",
            },
        },
        output_config: prefix.effort.map(|effort| Effort { effort }),
        cache_control,
        tools,
        system: [System {
            r#type: "text",
            text: prefix.system_prompt,
            cache_control,
        }],
        messages: [],
    });
    out.truncate(out.len() - b"]}".len());
    out
}

/// Whether the API's own search finds the tools of an MCP server. The user's servers have
/// `find_tools` for that, so the model sees it at once, and what it found too.
fn is_deferred(namespace: &str) -> bool {
    namespace == CIEL
}

/// The definitions of cielR's `own` tools, which are strict, or of MCP tools.
fn definitions<'a>(
    namespaces: Vec<&'a Namespace<'a>>,
    own: bool,
) -> impl Iterator<Item = Tool<'a>> {
    namespaces.into_iter().flat_map(move |namespace| {
        namespace.tools.iter().map(move |tool| Tool {
            name: joined_name(namespace.name, tool.name),
            description: tool.description,
            input_schema: match own {
                true => Cow::Owned(closed(tool.parameters)),
                false => Cow::Borrowed(tool.parameters),
            },
            strict: own,
            defer_loading: is_deferred(namespace.name),
        })
    })
}

/// The schema of one of cielR's own tools with no object open to other properties, which strict
/// tools need. It changes the text, since the model writes the properties in the schema's order.
fn closed(schema: &RawValue) -> Box<RawValue> {
    const OBJECT: &str = r#"{"type":"object","#;
    let closed = format!(r#"{OBJECT}"additionalProperties":false,"#);
    RawValue::from_string(schema.get().replace(OBJECT, &closed)).expect("still JSON")
}

/// The one name the API has for a tool: bare for cielR's own, `mcp__<namespace>__<name>` for an
/// MCP server's.
fn joined_name<'a>(namespace: &str, name: &'a str) -> Cow<'a, str> {
    match namespace {
        identity::NAME => name.into(),
        namespace => format!("mcp__{namespace}__{name}").into(),
    }
}

/// A tool's namespace and name from `joined_name`.
fn split_name(joined: &str) -> (&str, &str) {
    (joined.strip_prefix("mcp__"))
        .and_then(|rest| rest.split_once("__"))
        .unwrap_or((identity::NAME, joined))
}

/// Whether the API takes the tool's joined name, and a call by it leads back to the tool.
pub fn can_name(namespace: &str, name: &str) -> bool {
    let joined = joined_name(namespace, name);
    joined.len() <= TOOL_NAME_MAX && split_name(&joined) == (namespace, name)
}

/// One item of the log, as this API sends it. Its JSON is read as the body goes out, one item at a
/// time, so a request never holds the thread.
struct Item<'a> {
    from: &'a InputItem,
    kind: Cow<'a, Kind>,
}

/// What an item is to this API.
#[derive(Clone)]
pub enum Kind {
    /// A content block of the model.
    Block(Block),
    /// With the id of the call it answers.
    Result(Box<str>),
    Input,
    Effort(Box<str>),
    Tools,
}

/// What `write_messages` has to know of a content block.
#[derive(Clone)]
pub enum Block {
    Call(Box<str>),
    /// The API's own search for tools, which it answers itself.
    Search(Box<str>),
    /// The answer to the search with this id.
    Found(Box<str>),
    Other,
}

/// An item's texts and images.
enum Parts<'a> {
    /// The texts of a stored item, each a JSON string as serde_json writes it.
    Stored(Vec<Cow<'a, RawValue>>),
    Lent(&'a [Content]),
}

#[derive(Deserialize)]
struct FoundTools<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    tools: Vec<FoundTool<'a>>,
}

#[derive(Deserialize)]
struct FoundTool<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    description: Cow<'a, str>,
    #[serde(borrow)]
    parameters: &'a RawValue,
}

impl<'a> Item<'a> {
    async fn read(from: &'a InputItem, log: &mut LogWindow<'_>) -> Result<Item<'a>, Stop> {
        #[derive(Deserialize)]
        struct Fields<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(default, borrow)]
            id: Cow<'a, str>,
            #[serde(default, borrow)]
            tool_use_id: Cow<'a, str>,
            #[serde(default, borrow)]
            call_id: Cow<'a, str>,
            #[serde(default, borrow)]
            reasoning: Option<Level<'a>>,
        }
        #[derive(Deserialize)]
        struct Level<'a> {
            #[serde(borrow)]
            effort: Cow<'a, str>,
        }
        if let InputItem::Logged {
            kind: Some(kind), ..
        } = from
        {
            let kind = Cow::Borrowed(kind);
            return Ok(Item { from, kind });
        }
        let Some(json) = log.json(from).await? else {
            let kind = match from {
                InputItem::ToolOutput { call_id, .. } => Kind::Result(call_id.clone()),
                _ => Kind::Input,
            };
            let kind = Cow::Owned(kind);
            return Ok(Item { from, kind });
        };
        let fields: Fields = serde_json::from_slice(json).map_err(malformed)?;
        let kind = match &*fields.kind {
            "message" => Kind::Input,
            "function_call_output" => Kind::Result(fields.call_id.into()),
            "additional_tools" => Kind::Tools,
            "configuration_update" => {
                let level = fields.reasoning.map(|level| level.effort);
                Kind::Effort(level.unwrap_or_default().into())
            }
            "tool_use" => Kind::Block(Block::Call(fields.id.into())),
            "server_tool_use" => Kind::Block(Block::Search(fields.id.into())),
            "tool_search_tool_result" => Kind::Block(Block::Found(fields.tool_use_id.into())),
            _ => Kind::Block(Block::Other),
        };
        let kind = Cow::Owned(kind);
        Ok(Item { from, kind })
    }
}

impl<'a> Parts<'a> {
    /// The texts of a stored message or tool result. One with images arrives as `Content`.
    async fn read(item: &'a InputItem, log: &'a mut LogWindow<'_>) -> Result<Parts<'a>, Stop> {
        #[derive(Deserialize)]
        struct Fields<'a> {
            #[serde(rename = "type", borrow)]
            kind: Cow<'a, str>,
            #[serde(default, borrow)]
            content: Option<&'a RawValue>,
            #[serde(default, borrow)]
            output: Option<&'a RawValue>,
        }
        #[derive(Deserialize)]
        struct Part<'a> {
            #[serde(default, borrow)]
            text: Option<&'a RawValue>,
        }
        if let InputItem::Message { content, .. }
        | InputItem::ToolOutput {
            output: content, ..
        } = item
        {
            return Ok(Parts::Lent(content));
        }
        let json = log.json(item).await?.unwrap_or_default();
        let fields: Fields = serde_json::from_slice(json).map_err(malformed)?;
        let stored = match &*fields.kind {
            "function_call_output" => fields.output,
            _ => fields.content,
        };
        Ok(match stored {
            None => Parts::Lent(&[]),
            Some(text) if text.get().starts_with('"') => Parts::Stored(vec![as_written(text)?]),
            Some(parts) => {
                let parts: Vec<Part> = serde_json::from_str(parts.get()).map_err(malformed)?;
                let texts = parts.into_iter().filter_map(|part| part.text);
                Parts::Stored(texts.map(as_written).collect::<Result<_, Stop>>()?)
            }
        })
    }
}

/// `text`, a JSON string, as serde_json writes it. cielR stored it that way, so only one with an
/// escape that serde_json writes seldom or never gets decoded.
fn as_written(text: &RawValue) -> Result<Cow<'_, RawValue>, Stop> {
    let json = text.get();
    if json.starts_with('"') && !json.contains("\\u") && !json.contains("\\/") {
        return Ok(Cow::Borrowed(text));
    }
    let text: String = serde_json::from_str(json).map_err(malformed)?;
    Ok(Cow::Owned(raw(&text)))
}

fn malformed(error: serde_json::Error) -> Stop {
    Stop::Io("a stored item".into(), error.into())
}

/// Whether `text`, a JSON string, has nothing but white space.
fn is_blank(text: &RawValue) -> bool {
    let inner = text.get()[1..].trim_start();
    match inner.as_bytes().first() {
        Some(b'"') => true,
        // The escape may stand for a white space.
        Some(b'\\') => {
            let text = serde_json::from_str::<String>(text.get());
            text.is_ok_and(|text| text.trim().is_empty())
        }
        _ => false,
    }
}

impl Parts<'_> {
    fn is_empty(&self) -> bool {
        // The API refuses an empty text.
        let blank = |text: &str| text.trim().is_empty();
        match self {
            Parts::Stored(texts) => texts.iter().all(|text| is_blank(text)),
            Parts::Lent(content) => (content.iter()).all(|part| match part {
                Content::Text(text) => blank(text),
                Content::Image { .. } => false,
            }),
        }
    }
}

/// Writes the messages of `items` after `prefix`, the bytes `encode_prefix` made.
pub(super) async fn write_messages(
    writer: &mut BodyWriter<'_, '_>,
    log: &mut LogWindow<'_>,
    prefix: &[u8],
    from: &[InputItem],
) -> Result<(), Stop> {
    let mut items = Vec::with_capacity(from.len());
    for item in from {
        items.push(Item::read(item, log).await?);
    }
    let mut results = HashMap::new();
    let (mut searches, mut searched) = (HashSet::new(), HashSet::new());
    for item in &items {
        match &*item.kind {
            Kind::Result(call) => {
                results.insert(&**call, item.from);
            }
            Kind::Block(Block::Search(search)) => {
                searches.insert(&**search);
            }
            Kind::Block(Block::Found(search)) => {
                searched.insert(&**search);
            }
            _ => {}
        }
    }
    // In JSON text, these quotes unescaped cannot be inside the system prompt.
    let search = format!("\"type\":\"{SEARCH_TOOL}\"");
    let deferred = prefix
        .windows(search.len())
        .any(|bytes| bytes == search.as_bytes());

    let mut messages = Separated::default();
    let mut rest = &items[..];
    while !rest.is_empty() {
        let is_block = |item: &Item| matches!(*item.kind, Kind::Block(_));
        let end = rest.iter().position(|item| !is_block(item));
        let (blocks, after) = rest.split_at(end.unwrap_or(rest.len()));
        let end = after.iter().position(is_block);
        let (between, after) = after.split_at(end.unwrap_or(after.len()));
        rest = after;

        // A search the model asked for next to calls of cielR's tools runs once their results are
        // back. The API takes nothing but results then, so with more to say the search goes.
        let only_results = between
            .iter()
            .all(|item| matches!(*item.kind, Kind::Result(_)));
        let sent = blocks.iter().filter(|item| match &*item.kind {
            Kind::Block(Block::Search(id)) => only_results || searched.contains(&**id),
            // A compaction may have cut its search away.
            Kind::Block(Block::Found(id)) => searches.contains(&**id),
            _ => true,
        });
        let mut content = Separated::default();
        for block in sent {
            if content.first() {
                messages.next(writer).await?;
                writer
                    .write(b"{\"role\":\"assistant\",\"content\":[")
                    .await?;
            }
            content.next(writer).await?;
            let json = log.json(block.from).await?;
            writer.write(json.unwrap_or_default()).await?;
        }
        if !content.first() {
            writer.write(b"]}").await?;
        }

        let calls = blocks.iter().filter_map(|item| match &*item.kind {
            Kind::Block(Block::Call(id)) => Some(&**id),
            _ => None,
        });
        let results = calls.filter_map(|id| Some((id, *results.get(id)?)));
        write_user(writer, log, &mut messages, results, between).await?;
        write_system(writer, log, &mut messages, between, deferred).await?;
    }
    Ok(())
}

/// The `user` message of `results` and the input in `between`, unless it has nothing.
async fn write_user<'a>(
    writer: &mut BodyWriter<'_, '_>,
    log: &mut LogWindow<'_>,
    messages: &mut Separated,
    results: impl Iterator<Item = (&'a str, &'a InputItem)>,
    between: &[Item<'_>],
) -> Result<(), Stop> {
    const OPEN: &[u8] = b"{\"role\":\"user\",\"content\":[";
    let mut content = Separated::default();
    for (call, output) in results {
        let output = &Parts::read(output, log).await?;
        if content.first() {
            messages.next(writer).await?;
            writer.write(OPEN).await?;
        }
        content.next(writer).await?;
        writer
            .write(b"{\"type\":\"tool_result\",\"tool_use_id\":")
            .await?;
        writer.write_json(call).await?;
        if !output.is_empty() {
            writer.write(b",\"content\":[").await?;
            write_parts(writer, &mut Separated::default(), output).await?;
            writer.write(b"]").await?;
        }
        writer.write(b"}").await?;
    }
    for item in between {
        if !matches!(*item.kind, Kind::Input) {
            continue;
        }
        let parts = &Parts::read(item.from, log).await?;
        if parts.is_empty() {
            continue;
        }
        if content.first() {
            messages.next(writer).await?;
            writer.write(OPEN).await?;
        }
        write_parts(writer, &mut content, parts).await?;
    }
    if !content.first() {
        writer.write(b"]}").await?;
    }
    Ok(())
}

/// Writes the parts that are not blank as text and image blocks.
async fn write_parts(
    writer: &mut BodyWriter<'_, '_>,
    content: &mut Separated,
    parts: &Parts<'_>,
) -> Result<(), Stop> {
    let lent = match parts {
        Parts::Stored(texts) => {
            for text in texts.iter().filter(|text| !is_blank(text)) {
                content.next(writer).await?;
                writer.write(b"{\"type\":\"text\",\"text\":").await?;
                writer.write(text.get().as_bytes()).await?;
                writer.write(b"}").await?;
            }
            return Ok(());
        }
        Parts::Lent(content) => *content,
    };
    for part in lent {
        match part {
            Content::Text(text) if text.trim().is_empty() => {}
            Content::Text(text) => {
                content.next(writer).await?;
                writer.write(b"{\"type\":\"text\",\"text\":").await?;
                writer.write_json(&**text).await?;
                writer.write(b"}").await?;
            }
            Content::Image { path, mime } => {
                content.next(writer).await?;
                writer
                    .write(b"{\"type\":\"image\",\"source\":{\"type\":\"base64\",\"media_type\":\"")
                    .await?;
                writer.write(mime.as_bytes()).await?;
                writer.write(b"\",\"data\":\"").await?;
                writer.write_image(path).await?;
                writer.write(b"\"}}").await?;
            }
        }
    }
    Ok(())
}

/// The `system` message with the tools and the last thinking level in `between`, if any. Right
/// after a user message, the level counts from its answer on.
async fn write_system(
    writer: &mut BodyWriter<'_, '_>,
    log: &mut LogWindow<'_>,
    messages: &mut Separated,
    between: &[Item<'_>],
    defer_loading: bool,
) -> Result<(), Stop> {
    #[derive(Serialize)]
    struct Message<'a> {
        role: &'static str,
        content: Vec<Addition<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_config: Option<Effort<'a>>,
    }
    #[derive(Serialize)]
    struct Addition<'a> {
        r#type: &'static str,
        tool: Added<'a>,
    }
    #[derive(Serialize)]
    struct Added<'a> {
        r#type: &'static str,
        definition: Tool<'a>,
    }
    #[derive(Deserialize)]
    struct Found<'a> {
        #[serde(default, borrow)]
        tools: Vec<FoundTools<'a>>,
    }
    let mut found = Vec::new();
    for item in between {
        if let Kind::Tools = *item.kind {
            found.extend(log.json(item.from).await?.map(<[u8]>::to_vec));
        }
    }
    let namespaces = (found.iter())
        .map(|json| serde_json::from_slice(json).map(|found: Found| found.tools))
        .collect::<serde_json::Result<Vec<_>>>()
        .map_err(malformed)?;
    let additions = namespaces.iter().flatten().flat_map(|namespace| {
        namespace.tools.iter().map(move |tool| Addition {
            r#type: "tool_addition",
            tool: Added {
                r#type: "tool_definition",
                definition: Tool {
                    name: joined_name(&namespace.name, &tool.name),
                    description: &tool.description,
                    input_schema: Cow::Borrowed(tool.parameters),
                    strict: false,
                    defer_loading: defer_loading && is_deferred(&namespace.name),
                },
            },
        })
    });
    let level = between.iter().rev().find_map(|item| match &*item.kind {
        Kind::Effort(effort) => Some(Effort { effort }),
        _ => None,
    });
    let message = Message {
        role: "system",
        content: additions.collect(),
        output_config: level,
    };
    if message.content.is_empty() && message.output_config.is_none() {
        return Ok(());
    }
    messages.next(writer).await?;
    writer.write_json(&message).await
}

/// Writes the commas of a JSON array.
#[derive(Default)]
struct Separated {
    began: bool,
}

impl Separated {
    fn first(&self) -> bool {
        !self.began
    }

    async fn next(&mut self, writer: &mut BodyWriter<'_, '_>) -> Result<(), Stop> {
        match std::mem::replace(&mut self.began, true) {
            true => writer.write(b",").await,
            false => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// `responses::view` of a content block. Not a part of it, since a thread of another route never
/// runs this.
#[inline(never)]
pub fn view(item: &RawValue) -> serde_json::Result<ItemView<'_>> {
    #[derive(Deserialize)]
    struct Fields<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
        #[serde(default, borrow)]
        text: Cow<'a, str>,
        #[serde(default, borrow)]
        thinking: Cow<'a, str>,
        #[serde(default, borrow)]
        id: Cow<'a, str>,
        #[serde(default, borrow)]
        name: Cow<'a, str>,
        #[serde(default, borrow)]
        input: Option<&'a RawValue>,
    }
    let fields: Fields<'_> = serde_json::from_str(item.get())?;
    Ok(match &*fields.kind {
        "text" => ItemView::Message {
            text: fields.text,
            refused: false,
        },
        "thinking" | "redacted_thinking" => ItemView::Reasoning {
            summary: fields.thinking,
        },
        "tool_use" => {
            let (namespace, name) = split_name(&fields.name);
            ItemView::FunctionCall {
                namespace: Some(namespace.to_owned().into()),
                name: name.to_owned().into(),
                call_id: fields.id,
                arguments: fields.input.map_or("{}", RawValue::get).into(),
            }
        }
        _ => ItemView::Other,
    })
}

/// What one attempt's stream has said so far.
#[derive(Default)]
pub(super) struct Message {
    /// The content blocks that are still streaming, by index.
    open: HashMap<u64, Open>,
    usage: WireUsage,
    stop_reason: Option<String>,
}

/// A content block and the text of its deltas, by the field they belong to. Each field stays the
/// provider's JSON, so a call's input keeps the order the model wrote it in.
struct Open {
    block: BTreeMap<String, Box<RawValue>>,
    deltas: Vec<(&'static str, String)>,
}

#[derive(Deserialize)]
struct WireEvent<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default)]
    index: u64,
    #[serde(default, borrow)]
    content_block: Option<&'a RawValue>,
    #[serde(default, borrow)]
    delta: Option<WireDelta<'a>>,
    #[serde(default)]
    message: Option<WireMessage>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireDelta<'a> {
    #[serde(default, borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    signature: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    partial_json: Option<Cow<'a, str>>,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireMessage {
    #[serde(default)]
    usage: Option<WireUsage>,
}

/// Each count is the response's so far. A later event repeats only some.
#[derive(Deserialize, Default)]
struct WireUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    output_tokens_details: Option<WireOutput>,
}

#[derive(Deserialize)]
struct WireOutput {
    #[serde(default)]
    thinking_tokens: Option<u64>,
}

impl WireUsage {
    fn update(&mut self, later: WireUsage) {
        self.input_tokens = later.input_tokens.or(self.input_tokens);
        self.cache_creation_input_tokens =
            (later.cache_creation_input_tokens).or(self.cache_creation_input_tokens);
        self.cache_read_input_tokens =
            (later.cache_read_input_tokens).or(self.cache_read_input_tokens);
        self.output_tokens = later.output_tokens.or(self.output_tokens);
        if later.output_tokens_details.is_some() {
            self.output_tokens_details = later.output_tokens_details;
        }
    }

    fn total(&self) -> Usage {
        let thinking = self.output_tokens_details.as_ref();
        Usage {
            uncached_input: self.input_tokens.unwrap_or(0)
                + self.cache_creation_input_tokens.unwrap_or(0),
            cached_input: self.cache_read_input_tokens.unwrap_or(0),
            output: self.output_tokens.unwrap_or(0),
            reasoning: thinking
                .and_then(|details| details.thinking_tokens)
                .unwrap_or(0),
        }
    }
}

/// What an event of the stream was.
pub(super) enum Heard {
    /// Nothing the model wrote.
    Nothing,
    Output,
    Finished(Finished),
    /// The provider reported a failure, which the event's data describes.
    Failed,
}

impl Message {
    /// Handles one event's data. Finished blocks go to `items`. Fails on malformed JSON.
    pub(super) fn handle(
        &mut self,
        data: &str,
        items: &mut Vec<Box<RawValue>>,
        on_event: &mut impl FnMut(StreamEvent<'_>),
    ) -> serde_json::Result<Heard> {
        let event: WireEvent<'_> = serde_json::from_str(data)?;
        match &*event.kind {
            "message_start" => {
                let usage = event.message.and_then(|message| message.usage);
                self.usage.update(usage.unwrap_or_default());
                Ok(Heard::Nothing)
            }
            "content_block_start" => {
                if let Some(block) = event.content_block {
                    on_event(StreamEvent::ItemAdded(block));
                    let open = Open {
                        block: serde_json::from_str(block.get())?,
                        deltas: Vec::new(),
                    };
                    self.open.insert(event.index, open);
                }
                Ok(Heard::Output)
            }
            "content_block_delta" => {
                let (Some(open), Some(delta)) = (self.open.get_mut(&event.index), event.delta)
                else {
                    return Ok(Heard::Output);
                };
                if let Some(text) = delta.text {
                    on_event(StreamEvent::TextDelta(&text));
                    open.add("text", &text);
                }
                if let Some(text) = delta.thinking.filter(|text| !text.is_empty()) {
                    on_event(StreamEvent::ReasoningDelta(&text));
                    open.add("thinking", &text);
                }
                if let Some(signature) = delta.signature {
                    open.add("signature", &signature);
                }
                if let Some(json) = delta.partial_json {
                    open.add("input", &json);
                }
                Ok(Heard::Output)
            }
            "content_block_stop" => {
                let Some(open) = self.open.remove(&event.index) else {
                    return Ok(Heard::Output);
                };
                if open.deltas.iter().any(|(field, _)| *field == "thinking") {
                    on_event(StreamEvent::ReasoningDelta("\n\n"));
                }
                if let Some(item) = open.finish() {
                    items.push(item);
                    let item = items.last().expect("just pushed");
                    on_event(StreamEvent::ItemDone(item));
                }
                Ok(Heard::Output)
            }
            "message_delta" => {
                self.usage.update(event.usage.unwrap_or_default());
                let reason = event.delta.and_then(|delta| delta.stop_reason);
                self.stop_reason = reason.or(self.stop_reason.take());
                Ok(Heard::Nothing)
            }
            "message_stop" => {
                let items = std::mem::take(items);
                Ok(Heard::Finished(Finished {
                    input_reported: self.usage.input_tokens.is_some(),
                    usage: self.usage.total(),
                    status: match self.stop_reason.take().as_deref() {
                        // Sent back as it is, the model goes on. Without a block there is nothing
                        // to send.
                        Some("pause_turn") if !items.is_empty() => Status::Paused,
                        Some("refusal") => Status::Refused,
                        Some("schema_enforcement_failed") => Status::Mismatched,
                        Some(reason @ ("max_tokens" | "model_context_window_exceeded")) => {
                            Status::Incomplete {
                                reason: Some(reason.to_owned()),
                            }
                        }
                        _ => Status::Completed,
                    },
                    items,
                }))
            }
            "error" => Ok(Heard::Failed),
            _ => Ok(Heard::Nothing),
        }
    }
}

impl Open {
    fn add(&mut self, field: &'static str, text: &str) {
        match self.deltas.iter_mut().find(|(known, _)| *known == field) {
            Some((_, so_far)) => so_far.push_str(text),
            None => self.deltas.push((field, text.to_owned())),
        }
    }

    /// The whole block as a request sends it back. `None` for a text without words, which the
    /// API refuses in a request.
    fn finish(mut self) -> Option<Box<RawValue>> {
        for (field, text) in self.deltas {
            if field == "text" && text.trim().is_empty() {
                return None;
            }
            let value = match field {
                // The output limit can cut a call's input off. The call then has no arguments.
                "input" => RawValue::from_string(text)
                    .unwrap_or_else(|_| raw(&Map::<String, Value>::new())),
                _ => raw(&text),
            };
            self.block.insert(field.to_owned(), value);
        }
        let is = |field, json| {
            self.block
                .get(field)
                .is_some_and(|value| value.get() == json)
        };
        let blank = is("type", r#""text""#) && is("text", r#""""#);
        (!blank).then(|| raw(&self.block))
    }
}

/// Whether the provider's `words` say that the prompt is larger than the context window. The API
/// has no code for it.
pub(super) fn is_overflow(words: &str) -> bool {
    words.starts_with("prompt is too long")
}

/// Whether the provider's `words` say that a spend limit the user set is reached. The API answers
/// with a plain 400 without a code.
pub(super) fn is_spend_limit(words: &str) -> bool {
    words.starts_with("You have reached your specified")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::model::responses::{Client, Request, Role, Timing, http_client, view};
    use crate::model::testkit::{FakeCredentials, FakeServer, Part, Reply, run, sse_body};
    use crate::model::{Api, ErrorClass, ModelError};
    use crate::tools::TOOLS;

    const LIMIT: Duration = Duration::from_secs(10);

    fn stored(item: Value) -> InputItem {
        InputItem::Raw(raw(&item))
    }

    fn user(text: &str) -> InputItem {
        InputItem::Message {
            role: Role::User,
            content: vec![Content::Text(text.into())],
        }
    }

    /// Sends `items` to `server` and returns the answer with what streamed of it.
    async fn send(
        server: &FakeServer,
        items: &[InputItem],
    ) -> (Result<Finished, ModelError>, String) {
        let timing = Timing {
            backoff: Duration::from_millis(5),
            ..Timing::default()
        };
        let http = http_client().unwrap();
        let client =
            Client::new(http, server.url(), FakeCredentials::new("key"), timing).on(Api::Anthropic);
        let prefix = client.encode_prefix(&Prefix {
            model: "claude-opus-5-6",
            effort: Some("medium"),
            prompt_cache_key: None,
            system_prompt: "You are cielR.",
            tools: &[],
            uncached: false,
        });
        let request = Request {
            prefix: &prefix,
            items,
        };
        let mut streamed = String::new();
        let answer = client.send(&request, |event| match event {
            StreamEvent::TextDelta(text) => streamed.push_str(text),
            StreamEvent::ReasoningDelta(text) => streamed.push_str(&format!("({text})")),
            _ => {}
        });
        let answer = answer.await;
        (answer, streamed)
    }

    #[test]
    fn an_answer_streams_into_blocks_that_go_back_as_they_came() {
        // Its spacing and key order, which a parse and re-serialize would change.
        let input = r#"{"title": "A \"b\"", "base": "main"}"#;
        let blocks = [
            json!({"type": "thinking", "thinking": "Plan é", "signature": "c2ln"}),
            json!({"type": "redacted_thinking", "data": "b3BhcXVl"}),
            json!({"type": "text", "text": "Reading."}),
            json!({"type": "tool_use", "id": "toolu_1", "name": "mcp__ciel__open_pr",
                "input": input}),
        ];
        run(LIMIT, async {
            let server = FakeServer::start(vec![Reply::blocks(&blocks, "tool_use")]).await;
            let (answer, streamed) = send(&server, &[user("hi")]).await;
            let answer = answer.unwrap();
            assert_eq!(streamed, "(Pla)(n é)(\n\n)Reading.");
            assert_eq!(answer.status, Status::Completed);
            let usage = Usage {
                uncached_input: 60,
                cached_input: 40,
                output: 7,
                reasoning: 3,
            };
            assert_eq!(answer.usage, usage);
            assert_eq!(json!(answer.items[..3]), json!(blocks[..3]));
            assert_eq!(
                view(&answer.items[3]),
                Ok(ItemView::FunctionCall {
                    call_id: "toolu_1".into(),
                    namespace: Some("ciel".into()),
                    name: "open_pr".into(),
                    arguments: input.into(),
                })
            );

            let seen = server.seen();
            assert_eq!(seen[0].header("anthropic-version"), Some(VERSION));
            assert_eq!(seen[0].header("anthropic-beta"), Some(BETAS));
            assert_eq!(seen[0].header("authorization"), None);
        });
    }

    #[test]
    fn a_late_result_moves_to_its_call_and_an_open_search_goes_with_other_input() {
        let call = |id: &str| json!({"type": "tool_use", "id": id, "name": "bash", "input": {}});
        let search = json!({"type": "server_tool_use", "id": "srvtoolu_1",
            "name": SEARCH_TOOL_NAME, "input": {"query": "pr"}});
        let result = |id: &str, output: &str| {
            stored(
                json!({"type": "function_call_output", "call_id": id, "namespace": "cielr",
                "name": "bash", "output": output}),
            )
        };
        let sent = |items: Vec<InputItem>| async move {
            let server = FakeServer::start(vec![Reply::blocks(&[], "end_turn")]).await;
            send(&server, &items).await.0.unwrap();
            let body: Value = serde_json::from_slice(&server.seen()[0].body).unwrap();
            body["messages"].clone()
        };
        let answered = |id: &str, output: &str| {
            json!({"type": "tool_result", "tool_use_id": id,
                "content": [{"type": "text", "text": output}]})
        };
        let text = |text: &str| json!({"type": "text", "text": text});
        let calls = || {
            [
                user("hi"),
                stored(call("a")),
                stored(call("b")),
                stored(search.clone()),
            ]
        };
        run(LIMIT, async {
            let mut items = Vec::from(calls());
            items.extend([result("b", "two"), result("a", "")]);
            let results = json!([{"type": "tool_result", "tool_use_id": "a"},
                answered("b", "two")]);
            assert_eq!(
                sent(items).await,
                json!([
                    {"role": "user", "content": [text("hi")]},
                    {"role": "assistant", "content": [call("a"), call("b"), search]},
                    {"role": "user", "content": results},
                ])
            );

            // As after an interrupt: the next prompt and its answer come before the results.
            let mut items = Vec::from(calls());
            items.extend([user("wait"), stored(text("Yes?")), user("go on")]);
            items.extend([result("a", "one"), result("b", "two")]);
            assert_eq!(
                sent(items).await,
                json!([
                    {"role": "user", "content": [text("hi")]},
                    {"role": "assistant", "content": [call("a"), call("b")]},
                    {"role": "user",
                        "content": [answered("a", "one"), answered("b", "two"), text("wait")]},
                    {"role": "assistant", "content": [text("Yes?")]},
                    {"role": "user", "content": [text("go on")]},
                ])
            );
        });
    }

    #[test]
    fn an_answer_that_breaks_off_once_it_began_is_not_asked_for_again() {
        let start = |index: u32, block: Value| {
            json!({"type": "content_block_start", "index": index, "content_block": block})
                .to_string()
        };
        let delta = |index: u32, delta: Value| {
            json!({"type": "content_block_delta", "index": index, "delta": delta}).to_string()
        };
        let silent = [
            json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string(),
            start(
                0,
                json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            delta(0, json!({"type": "signature_delta", "signature": "c2ln"})),
            start(
                1,
                json!({"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {}}),
            ),
            delta(
                1,
                json!({"type": "input_json_delta", "partial_json": "{\"command\""}),
            ),
        ];
        let thought = delta(0, json!({"type": "thinking_delta", "thinking": "Hm"}));
        let cut = |events: &[String]| {
            let events: Vec<&str> = events.iter().map(String::as_str).collect();
            Reply::Sse(vec![Part::Bytes(sse_body(&events)), Part::Cut])
        };
        let whole = || Reply::blocks(&[json!({"type": "text", "text": "Hi."})], "end_turn");
        run(LIMIT, async {
            for (replies, answered, streamed, requests) in [
                (vec![cut(&silent[..1]), whole()], true, "Hi.", 2),
                (vec![cut(&silent[..2]), whole()], false, "", 1),
                (vec![cut(&silent), whole()], false, "", 1),
                (
                    vec![cut(&[&silent[..2], &[thought]].concat()), whole()],
                    false,
                    "(Hm)",
                    1,
                ),
            ] {
                let server = FakeServer::start(replies).await;
                let (answer, shown) = send(&server, &[user("hi")]).await;
                assert_eq!((answer.is_ok(), &*shown), (answered, streamed));
                assert!(answer.is_err() || answer.unwrap().items.len() == 1);
                assert_eq!(server.seen().len(), requests);
            }
        });
    }

    #[test]
    fn a_stored_text_is_blank_when_its_words_are() {
        for text in [
            "",
            " ",
            "\n\t\u{b} \u{a0}",
            "\"",
            "\\",
            "\n\"",
            " a",
            "\n a",
            "\u{1}",
            "\\n",
        ] {
            assert_eq!(is_blank(&raw(&text)), text.trim().is_empty(), "{text:?}");
        }
    }

    #[test]
    fn a_failure_gets_its_class_and_only_a_passing_one_is_sent_again() {
        let failed = |kind: &str, message: &str, details: Value| {
            json!({"type": "error", "error": {"type": kind, "message": message,
                "details": details}})
            .to_string()
        };
        let long = "prompt is too long: 1000001 tokens > 1000000 maximum";
        let cases = [
            (
                400,
                failed("invalid_request_error", long, Value::Null),
                ErrorClass::ContextOverflow,
            ),
            (
                400,
                failed("invalid_request_error", "bad", Value::Null),
                ErrorClass::Internal,
            ),
            (
                400,
                failed(
                    "invalid_request_error",
                    "You have reached your specified workspace API usage limits. You will \
                     regain access on 2027-01-01 at 00:00 UTC.",
                    Value::Null,
                ),
                ErrorClass::UsageLimit,
            ),
            (
                402,
                failed("billing_error", "no credit", Value::Null),
                ErrorClass::UsageLimit,
            ),
            (
                429,
                failed(
                    "rate_limit_error",
                    "spend limit",
                    json!({"error_code": "enforced_spend_limit_reached"}),
                ),
                ErrorClass::UsageLimit,
            ),
        ];
        run(LIMIT, async {
            for (status, body, class) in cases {
                let id = [("request-id", "req_1")];
                let server = FakeServer::start(vec![Reply::status(status, &id, &body)]).await;
                let error = send(&server, &[user("hi")]).await.0.unwrap_err();
                assert_eq!(error.class, class, "{error}");
                assert!(error.message.contains("req_1"), "{error}");
                assert_eq!(server.seen().len(), 1, "{error}");
            }
            let busy = failed("overloaded_error", "Overloaded", Value::Null);
            let server = FakeServer::start(vec![
                Reply::status(529, &[], &busy),
                Reply::sse(&[&busy]),
                Reply::blocks(&[json!({"type": "text", "text": "Hi."})], "max_tokens"),
            ])
            .await;
            let answer = send(&server, &[user("hi")]).await.0.unwrap();
            let reason = Some("max_tokens".to_owned());
            assert_eq!(answer.status, Status::Incomplete { reason });
        });
    }

    /// The limits are those of models up to version 5.5, over all strict tools of a request.
    #[test]
    fn cielrs_own_tools_fit_strict_mode() {
        fn objects<'a>(schema: &'a Value, found: &mut Vec<&'a Map<String, Value>>) {
            let Some(schema) = schema.as_object() else {
                return;
            };
            assert!(schema["type"].is_string(), "a union: {schema:?}");
            if schema["type"] == "object" {
                found.push(schema);
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            let inner = properties.into_iter().flat_map(Map::values);
            for schema in inner.chain(schema.get("items")) {
                objects(schema, found);
            }
        }
        let mut optional = 0;
        for tool in &TOOLS {
            let schema = closed(serde_json::from_str(tool.parameters).unwrap());
            let schema: Value = serde_json::from_str(schema.get()).unwrap();
            let mut found = Vec::new();
            objects(&schema, &mut found);
            for object in found {
                assert_eq!(object["additionalProperties"], false, "{}", tool.name);
                let required = object.get("required").and_then(Value::as_array);
                optional += object["properties"].as_object().unwrap().len();
                optional -= required.map_or(0, Vec::len);
            }
        }
        assert!(TOOLS.len() <= 20);
        assert!(optional <= 24, "{optional} optional parameters");
    }

    #[test]
    fn a_tool_is_offered_only_under_a_name_that_leads_back_to_it() {
        assert!(can_name("ciel", "open__pr"));
        assert!(!can_name("my__server", "list"));
        assert!(!can_name("server_", "list"));
        assert!(!can_name("ciel", &"a".repeat(TOOL_NAME_MAX - 10)));
    }
}
