//! The JSON bodies a native thread's log stores, and how a request is made from them.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::mem;
use std::path::Path;
use std::sync::Mutex;

use base64::Engine as _;
use memchr::memmem;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use super::images::{LEFT_OUT, left_out};
use super::{Call, Log, NAMESPACE, NAMESPACE_DESCRIPTION, Pending, lock, raw};
use crate::approvals::Mode;
use crate::engine::{Failure, Settings, ToolSet};
use crate::mcp::client::{Annotations, Tool as McpTool};
use crate::mcp::toolbox::{CIEL, Offers, SEARCH};
use crate::model::Api;
use crate::model::catalog::takes_level;
use crate::model::responses::{self, Content, Function, InputItem, ItemView, Namespace};
use crate::model::schema;
use crate::prompt::SystemPrompt;
use crate::session::Paths;
use crate::session::history::{History, LogWriter};
use crate::session::record::{self, Entry, Record, ToolResult, ToolsOffered};
use crate::tools::{self, TOOLS, Tool, ToolId, ToolOutput};

/// The image types a stored item may name. A request needs the type as a `&'static str`.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The front of a turn's requests and the cielR tools its prefix offers.
pub(super) struct Front {
    pub(super) bytes: Vec<u8>,
    pub(super) offered: Vec<&'static Tool>,
}

// ---------------------------------------------------------------------------------------------
// Requests from the history
// ---------------------------------------------------------------------------------------------

/// The history's items lent to one request, followed by the new input. Dropping it puts every
/// borrowed body back into its record.
pub(super) struct Lent<'l> {
    log: &'l Mutex<Log>,
    pub(super) items: Vec<InputItem>,
    /// For each item taken from a record: that record's index in the history.
    from: Vec<Option<usize>>,
}

impl<'l> Lent<'l> {
    /// `takes` says whether the turn's model takes a thinking level.
    pub(super) fn new(
        log: &'l Mutex<Log>,
        paths: &Paths,
        pending: &[Pending],
        takes: impl Fn(&str) -> bool,
    ) -> Result<Lent<'l>, Failure> {
        let blobs = paths.blobs();
        let mut guard = lock(log);
        let left_out = left_out(guard.history.entries());
        let entries = guard.history.entries_mut();
        let (mut items, mut from) = (Vec::new(), Vec::new());
        for (index, entry) in entries.iter_mut().enumerate() {
            let has_images = has_images(&entry.record);
            let item = match request_body(&mut entry.record, &takes) {
                None => continue,
                Some(body) if has_images => {
                    blob_item(body, &blobs, &left_out).map(|item| (item, None))
                }
                Some(body) => Ok((
                    InputItem::Raw(mem::replace(body, RawValue::NULL.to_owned())),
                    Some(index),
                )),
            };
            match item {
                Ok((item, index)) => {
                    items.push(item);
                    from.push(index);
                }
                Err(failure) => {
                    give_back(entries, items, &from);
                    return Err(failure);
                }
            }
        }
        for pending in pending {
            // Held blocks are cielR's own record, not request input.
            let Record::User(body) = &pending.record else {
                continue;
            };
            let item = match has_images(&pending.record) {
                false => InputItem::Raw(body.clone()),
                true => match blob_item(body, &blobs, &left_out) {
                    Ok(item) => item,
                    Err(failure) => {
                        give_back(entries, items, &from);
                        return Err(failure);
                    }
                },
            };
            items.push(item);
            from.push(None);
        }
        drop(guard);
        Ok(Lent { log, items, from })
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        let mut log = lock(self.log);
        give_back(
            log.history.entries_mut(),
            mem::take(&mut self.items),
            &self.from,
        );
    }
}

/// Puts each lent body back into the record it came from. It goes by the record's kind only:
/// the lent slot holds `null` now, which `request_body` cannot tell from a model change.
fn give_back(entries: &mut [Entry], items: Vec<InputItem>, from: &[Option<usize>]) {
    for (item, from) in items.into_iter().zip(from) {
        if let (InputItem::Raw(body), Some(index)) = (item, from)
            && let Some(slot) = item_body(&mut entries[*index].record)
        {
            *slot = body;
        }
    }
}

/// The body of a record that is a request item. `None` for a record the model never sees, and
/// for a `config` record but a change to a thinking level the model takes. The API refuses a request
/// that holds any other level, so one from before a model change would block the thread.
fn request_body<'r>(
    record: &'r mut Record,
    takes: &impl Fn(&str) -> bool,
) -> Option<&'r mut Box<RawValue>> {
    if let Record::Config(body) = record {
        let config: ConfigBody = serde_json::from_str(body.get()).ok()?;
        config.reasoning.filter(|to| takes(&to.effort))?;
    }
    item_body(record)
}

/// The body of a record of a kind that can be a request item.
fn item_body(record: &mut Record) -> Option<&mut Box<RawValue>> {
    match record {
        Record::User(body)
        | Record::Assistant(body)
        | Record::Thinking(body)
        | Record::Config(body) => Some(body),
        Record::ToolsOffered(offered) => Some(&mut offered.item),
        Record::ToolCall(call) => Some(&mut call.item),
        Record::ToolResult(result) => Some(&mut result.item),
        Record::Prefix(_)
        | Record::TurnEnd(_)
        | Record::Compaction(_)
        | Record::Held(_)
        | Record::BackgroundStart(_)
        | Record::BackgroundExit(_)
        | Record::Asked(_)
        | Record::Rejection(_)
        | Record::Review(_)
        | Record::Changed(_)
        | Record::Acted(_)
        | Record::Recovery(_)
        | Record::ImagesLeftOut(_) => None,
    }
}

/// Whether a stored item names image files, and so needs `blob_item` before a request sends it.
/// Only a message and a tool result can. In their JSON, `"blob":` with its quotes unescaped can
/// only be the key of an image, while an MCP tool's schema may have a parameter of that name.
pub(super) fn has_images(record: &Record) -> bool {
    let body = match record {
        Record::User(body) => body,
        Record::ToolResult(result) => &result.item,
        _ => return false,
    };
    memmem::find(body.get().as_bytes(), b"\"blob\":").is_some()
}

/// A stored message or tool result with images, as a request item that reads each image from
/// its file, but those of `left_out`.
fn blob_item(
    body: &RawValue,
    blobs: &Path,
    left_out: &HashSet<String>,
) -> Result<InputItem, Failure> {
    #[derive(Deserialize)]
    struct Stored<'a> {
        #[serde(default, borrow)]
        role: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        content: Option<Vec<PartBody<'a>>>,
        #[serde(default, borrow)]
        call_id: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        namespace: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        name: Option<Cow<'a, str>>,
        #[serde(default, borrow)]
        output: Option<Vec<PartBody<'a>>>,
    }
    let stored: Stored = serde_json::from_str(body.get())
        .map_err(|error| Failure::internal(format!("a stored item is malformed: {error}")))?;
    let content = |parts: Vec<PartBody>| {
        parts
            .into_iter()
            .map(|part| match part {
                PartBody::InputText { text } => Content::Text(text.into()),
                PartBody::InputImage { blob, .. } if left_out.contains(&*blob) => {
                    Content::Text(LEFT_OUT.into())
                }
                PartBody::InputImage { blob, mime } => {
                    match IMAGE_TYPES.into_iter().find(|known| *known == mime) {
                        Some(mime) => Content::Image {
                            path: blobs.join(&*blob),
                            mime,
                        },
                        None => Content::Text(format!("[an image of type {mime}]").into()),
                    }
                }
            })
            .collect()
    };
    Ok(match (stored.call_id, stored.output) {
        (Some(call_id), Some(output)) => InputItem::ToolOutput {
            call_id: call_id.into(),
            namespace: stored.namespace.map(Into::into),
            name: stored.name.unwrap_or_default().into(),
            output: content(output),
        },
        _ => InputItem::Message {
            role: match stored.role.as_deref() {
                Some("developer") => responses::Role::Developer,
                _ => responses::Role::User,
            },
            content: content(stored.content.unwrap_or_default()),
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Stored bodies
// ---------------------------------------------------------------------------------------------

/// The `prefix` record of a native thread. `tools` are kept in cielR's own shape and encoded
/// into the provider's namespaces with each turn's front.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PrefixBody<'a> {
    #[serde(borrow)]
    pub(super) model: Cow<'a, str>,
    /// The thread's first thinking level. The request's top-level level stays at it while the
    /// thread keeps its first model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) effort: Option<Cow<'a, str>>,
    /// The session id the thread was made under. A fork in its parent's cwd keeps its parent's
    /// until its first compaction, so its first request can read the parent's cached front.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cache_key: Option<Cow<'a, str>>,
    #[serde(borrow)]
    pub(super) system_prompt: Cow<'a, str>,
    /// `SystemPrompt::not_loaded`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) not_loaded: Vec<String>,
    #[serde(borrow)]
    tools: Vec<StoredNamespace<'a>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct StoredNamespace<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    description: Cow<'a, str>,
    #[serde(borrow)]
    tools: Vec<StoredFunction<'a>>,
}

#[derive(Serialize, Deserialize)]
struct StoredFunction<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    description: Cow<'a, str>,
    #[serde(borrow, deserialize_with = "borrowed")]
    parameters: Cow<'a, RawValue>,
    /// An MCP tool that changes nothing. Never part of a request.
    #[serde(
        default,
        rename = "readOnly",
        skip_serializing_if = "std::ops::Not::not"
    )]
    read_only: bool,
}

/// serde's own `Cow` always copies.
fn borrowed<'de: 'a, 'a, D: Deserializer<'de>>(from: D) -> Result<Cow<'a, RawValue>, D::Error> {
    <&RawValue>::deserialize(from).map(Cow::Borrowed)
}

/// A `config` record that is not a provider item: a model or mode change. Read back from a
/// `configuration_update` item too, for its thinking level.
#[derive(Serialize, Deserialize, Default)]
pub(super) struct ConfigBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) model: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) reasoning: Option<ReasoningBody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mode: Option<Mode>,
    /// The user was told that these files were left out of the system prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) told_not_loaded: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ReasoningBody {
    pub(super) effort: String,
}

/// A part of a stored message or tool result. Text is the provider's `input_text`. An image
/// names its file in the session's image folder, and `blob_item` turns it into an
/// `input_image` when a request is written.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum PartBody<'a> {
    InputText {
        #[serde(borrow)]
        text: Cow<'a, str>,
    },
    InputImage {
        #[serde(borrow)]
        blob: Cow<'a, str>,
        #[serde(borrow)]
        mime: Cow<'a, str>,
    },
}

impl<'a> PartBody<'a> {
    pub(super) fn text(text: &'a str) -> PartBody<'a> {
        PartBody::InputText {
            text: Cow::Borrowed(text),
        }
    }

    /// The file of an image.
    pub(super) fn blob(&self) -> Option<&str> {
        match self {
            PartBody::InputImage { blob, .. } => Some(blob),
            PartBody::InputText { .. } => None,
        }
    }

    /// Writes an image to the session's image folder and names it.
    pub(super) fn image(
        writer: &mut LogWriter,
        data: &[u8],
        mime: &str,
    ) -> io::Result<PartBody<'static>> {
        let extension = mime.strip_prefix("image/").unwrap_or("bin");
        let blob = writer.write_blob(data, extension)?;
        Ok(PartBody::InputImage {
            blob: Cow::Owned(blob),
            mime: Cow::Owned(mime.to_owned()),
        })
    }
}

/// The parts of a message `message_body` wrote.
#[derive(Deserialize)]
pub(super) struct StoredMessage<'a> {
    #[serde(borrow)]
    pub(super) content: Vec<PartBody<'a>>,
}

/// A user or developer message: `{"type":"message","role":...,"content":[...]}`. Without
/// images it is the exact item a request sends.
pub(super) fn message_body(role: &str, parts: &[PartBody]) -> Box<RawValue> {
    #[derive(Serialize)]
    struct Message<'a> {
        r#type: &'static str,
        role: &'a str,
        content: &'a [PartBody<'a>],
    }
    raw(&Message {
        r#type: "message",
        role,
        content: parts,
    })
}

/// A tool result, `{"type":"function_call_output","call_id","namespace","name","output"}`, with
/// the call's id, namespace and name. A text-only output is a plain string, as lunR sends it.
pub(super) fn output_body(
    call_id: &str,
    namespace: Option<&str>,
    name: &str,
    output: &[PartBody],
) -> Box<RawValue> {
    #[derive(Serialize)]
    struct Output<'a> {
        r#type: &'static str,
        call_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        namespace: Option<&'a str>,
        name: &'a str,
        output: OutputValue<'a>,
    }
    #[derive(Serialize)]
    #[serde(untagged)]
    enum OutputValue<'a> {
        Text(&'a str),
        Parts(&'a [PartBody<'a>]),
    }
    let output = match output {
        [] => OutputValue::Text(""),
        [PartBody::InputText { text }] => OutputValue::Text(text),
        parts => OutputValue::Parts(parts),
    };
    raw(&Output {
        r#type: "function_call_output",
        call_id,
        namespace,
        name,
        output,
    })
}

/// A text-only result of `call`.
pub(super) fn result_record(call: &Call, text: &str) -> Record {
    Record::ToolResult(ToolResult {
        call_id: call.call_id.clone(),
        item: output_body(
            &call.call_id,
            call.namespace.as_deref(),
            &call.name,
            &[PartBody::text(text)],
        ),
        interrupted: false,
    })
}

/// A tool's output as its result record. Images go to the session's image folder.
pub(super) fn output_record(
    call: &Call,
    output: &ToolOutput,
    writer: &mut LogWriter,
) -> io::Result<Record> {
    let mut parts = Vec::with_capacity(output.content.len());
    for content in &output.content {
        parts.push(match content {
            tools::Content::Text(text) => PartBody::text(text),
            tools::Content::Image { mime_type, data } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(io::Error::other)?;
                PartBody::image(writer, &bytes, mime_type)?
            }
        });
    }
    Ok(Record::ToolResult(ToolResult {
        call_id: call.call_id.clone(),
        item: output_body(&call.call_id, call.namespace.as_deref(), &call.name, &parts),
        interrupted: false,
    }))
}

/// The result loading gives a call the log holds no result for (`History::load`).
pub(super) fn interrupted_result(call: &record::ToolCall) -> Box<RawValue> {
    let namespace = match responses::view(&call.item) {
        Ok(ItemView::FunctionCall { namespace, .. }) => namespace.map(Cow::into_owned),
        _ => None,
    };
    output_body(
        &call.call_id,
        namespace.as_deref(),
        &call.name,
        &[PartBody::text(record::INTERRUPTED)],
    )
}

/// The tools of `offers` that `picks` picks by namespace and name, with the schemas the API
/// takes. The toolbox offers no tool without one.
pub(super) fn stored_offers(
    offers: &Offers,
    picks: impl Fn(&str, &str) -> bool,
) -> Vec<StoredNamespace<'_>> {
    (offers.namespaces().iter())
        .map(|namespace| StoredNamespace {
            name: Cow::Borrowed(&namespace.name),
            description: Cow::Borrowed(match &*namespace.name {
                CIEL => "Ciel's tools.",
                SEARCH => "The user's MCP servers.",
                _ => "An MCP server's tools.",
            }),
            tools: (namespace.tools.iter())
                .filter(|tool| picks(&namespace.name, &tool.name))
                .filter_map(|tool| {
                    let parameters = schema::parameters(&tool.input_schema)?;
                    Some(StoredFunction {
                        name: Cow::Borrowed(&tool.name),
                        description: Cow::Borrowed(tool.description.as_deref().unwrap_or_default()),
                        parameters: Cow::Owned(parameters),
                        read_only: tool.annotations.read_only_hint,
                    })
                })
                .collect(),
        })
        .filter(|namespace| !namespace.tools.is_empty())
        .collect()
}

/// The record that offers `tools` after the prefix, unless there are none.
pub(super) fn tools_offered(tools: &[StoredNamespace]) -> Option<Record> {
    let read_only = tools.iter().flat_map(|namespace| {
        let tools = namespace.tools.iter().filter(|tool| tool.read_only);
        tools.map(|tool| (namespace.name.to_string(), tool.name.to_string()))
    });
    (!tools.is_empty()).then(|| {
        Record::ToolsOffered(ToolsOffered {
            item: with_namespaces(tools, responses::additional_tools),
            read_only: read_only.collect(),
        })
    })
}

/// The MCP tools the prefix of `history` offers.
pub(super) fn prefix_offers(history: &History) -> Offers {
    let mut offers = Offers::default();
    let prefix = history.prefix().map(|body| body.get()).unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<PrefixBody>(prefix) {
        put(&mut offers, body.tools);
    }
    offers
}

/// Every MCP tool `history` offers, each with its latest definition.
pub(super) fn logged_offers(history: &History) -> Offers {
    #[derive(Deserialize)]
    struct Additional<'a> {
        #[serde(borrow)]
        tools: Vec<StoredNamespace<'a>>,
    }
    let mut offers = prefix_offers(history);
    for entry in history.entries() {
        let Record::ToolsOffered(offered) = &entry.record else {
            continue;
        };
        let Ok(mut item) = serde_json::from_str::<Additional>(offered.item.get()) else {
            continue;
        };
        for namespace in &mut item.tools {
            for tool in &mut namespace.tools {
                tool.read_only = (offered.read_only.iter())
                    .any(|(owner, name)| *owner == namespace.name && *name == tool.name);
            }
        }
        put(&mut offers, item.tools);
    }
    offers
}

fn put(offers: &mut Offers, stored: Vec<StoredNamespace>) {
    for namespace in stored.iter().filter(|stored| stored.name != NAMESPACE) {
        for function in &namespace.tools {
            let tool = McpTool {
                name: function.name.to_string(),
                description: Some(function.description.to_string()),
                input_schema: function.parameters.clone().into_owned(),
                annotations: Annotations {
                    read_only_hint: function.read_only,
                },
            };
            offers.put(&namespace.name, tool);
        }
    }
}

/// Gives `encode` the provider's shape of `tools`.
fn with_namespaces<R>(tools: &[StoredNamespace], encode: impl FnOnce(&[Namespace]) -> R) -> R {
    let functions: Vec<Vec<Function>> = (tools.iter())
        .map(|namespace| {
            (namespace.tools.iter())
                .map(|function| Function {
                    name: &function.name,
                    description: &function.description,
                    parameters: &function.parameters,
                })
                .collect()
        })
        .collect();
    let namespaces: Vec<Namespace> = (tools.iter().zip(&functions))
        .map(|(namespace, tools)| Namespace {
            name: &namespace.name,
            description: &namespace.description,
            tools,
        })
        .collect();
    encode(&namespaces)
}

/// A `prefix` record that offers cielR's own tools and `mcp`.
pub(super) fn prefix_body(
    settings: &Settings,
    system_prompt: &SystemPrompt,
    cache_key: &str,
    mcp: Vec<StoredNamespace>,
) -> Box<RawValue> {
    let offered: Vec<StoredFunction> = TOOLS
        .iter()
        .filter(|tool| match settings.tools {
            ToolSet::All => true,
            // `bash_output` has nothing to read without `bash`.
            ToolSet::ReadOnly => tool.read_only && tool.id != ToolId::BashOutput,
            ToolSet::None => false,
        })
        .map(|tool| StoredFunction {
            name: Cow::Borrowed(tool.name),
            description: Cow::Borrowed(tool.description),
            parameters: Cow::Borrowed(
                serde_json::from_str(tool.parameters).expect("tool schemas are JSON"),
            ),
            read_only: false,
        })
        .collect();
    let own = (!offered.is_empty()).then_some(StoredNamespace {
        name: Cow::Borrowed(NAMESPACE),
        description: Cow::Borrowed(NAMESPACE_DESCRIPTION),
        tools: offered,
    });
    raw(&PrefixBody {
        model: Cow::Borrowed(&settings.model),
        effort: settings.effort.as_deref().map(Cow::Borrowed),
        prompt_cache_key: Some(Cow::Borrowed(cache_key)),
        system_prompt: Cow::Borrowed(system_prompt.as_str()),
        not_loaded: system_prompt.not_loaded().to_vec(),
        tools: own.into_iter().chain(mcp).collect(),
    })
}

/// Encodes the front of a turn's requests from the thread's `prefix` record and its current
/// model. While the thread keeps its first model, the top-level thinking level stays the
/// prefix's first one, or missing if it has none, so a level change keeps the cached front. Another model changes the
/// front anyway, and sends the current level, which the new model may need. So does a thread
/// whose first level the model does not offer: `efforts` holds those it does, `None` when unknown.
/// A model without levels sends none.
pub(super) fn encode_front(
    prefix: &RawValue,
    want: &Settings,
    efforts: Option<&[String]>,
    api: Api,
) -> Result<Front, Failure> {
    let body: PrefixBody = serde_json::from_str(prefix.get())
        .map_err(|error| Failure::internal(format!("the thread's prefix is malformed: {error}")))?;
    let offered = body
        .tools
        .iter()
        .filter(|namespace| namespace.name == NAMESPACE)
        .flat_map(|namespace| &namespace.tools)
        .filter_map(|function| tools::find(&function.name))
        .collect();
    let effort = want.effort.as_deref().and_then(|now| {
        if want.model != body.model {
            return Some(now);
        }
        let first = body.effort.as_deref()?;
        Some(if takes_level(efforts, first) {
            first
        } else {
            now
        })
    });
    let bytes = with_namespaces(&body.tools, |tools| {
        responses::encode_prefix(
            api,
            &responses::Prefix {
                model: &want.model,
                effort,
                prompt_cache_key: body
                    .prompt_cache_key
                    .as_deref()
                    .filter(|_| responses::takes_cache_key(&want.model)),
                system_prompt: &body.system_prompt,
                tools,
                uncached: false,
            },
        )
    });
    Ok(Front { bytes, offered })
}
