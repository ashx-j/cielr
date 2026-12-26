//! The JSON bodies a native thread's log stores, and how a request is made from them.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::mem;
use std::path::Path;

use memchr::memmem;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use super::images::{LEFT_OUT, left_out};
use super::{Call, History, NAMESPACE, NAMESPACE_DESCRIPTION, Pending, ResultOf, raw, reading};
use crate::acp::json::{self, Long, LongText};
use crate::approvals::Mode;
use crate::engine::{Failure, Settings, ToolSet};
use crate::mcp::client::{Annotations, Tool as McpTool};
use crate::mcp::toolbox::{CIEL, Offers, SEARCH};
use crate::model::Api;
use crate::model::anthropic::{Block, Kind};
use crate::model::catalog::takes_level;
use crate::model::responses::{self, Content, Function, InputItem, ItemView, Namespace};
use crate::model::schema;
use crate::prompt::SystemPrompt;
use crate::session::history::LogSlice;
use crate::session::record::{self, IMAGE_KEY, LogItem, Record, ToolResult, ToolsOffered};
use crate::tools::{self, TOOLS, Tool, ToolId, ToolOutput};

/// The image types a stored item may name. A request needs the type as a `&'static str`.
pub(super) const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The front of a turn's requests and the cielR tools its prefix offers.
pub(super) struct Front {
    pub(super) bytes: Vec<u8>,
    /// The thinking level it was asked for.
    pub(super) level: Option<String>,
    pub(super) offered: Vec<&'static Tool>,
}

// ---------------------------------------------------------------------------------------------
// Requests from the history
// ---------------------------------------------------------------------------------------------

/// The items of a request: the history's, then the new input.
pub(super) struct Items {
    pub(super) list: Vec<InputItem>,
    /// The places in `list` of the items that name image files.
    with_images: Vec<(usize, LogSlice)>,
    /// The image files left out of the request.
    left_out: HashSet<String>,
    /// How many items an earlier response must hold for a request to go on from it. The last one
    /// that changes a setting is among them, so what changes goes out in a whole request.
    pub(super) settled: usize,
}

impl Items {
    /// The history's items, which the request reads from the log as it goes out. `read_images` has
    /// to follow. `takes` says whether the turn's model takes a thinking level. The plan refuses the
    /// item of a changed level, so there the front has it.
    pub(super) fn of(history: &History, api: Api, takes: impl Fn(&str) -> bool) -> Items {
        let mut items = Items {
            list: Vec::with_capacity(history.entries().len()),
            with_images: Vec::new(),
            left_out: left_out(history.entries()),
            settled: 0,
        };
        for entry in history.entries() {
            if let Record::Config(body) = &entry.record {
                if api != Api::ChatGpt && is_taken_level(body, &takes) {
                    items.list.push(InputItem::Raw(body.clone()));
                    items.settled = items.list.len();
                }
                continue;
            }
            let Some(item) = entry.record.item() else {
                continue;
            };
            let slice = history.slice(item);
            if item.image_key {
                items.with_images.push((items.list.len(), slice.clone()));
            }
            let kind = match api {
                Api::Anthropic => kind(&entry.record),
                _ => None,
            };
            items.list.push(InputItem::Logged { slice, kind });
            if matches!(entry.record, Record::ToolsOffered(_)) {
                items.settled = items.list.len();
            }
        }
        items
    }

    /// Reads the items that name image files, so the request sends the images.
    pub(super) async fn read_images(&mut self, blobs: &Path) -> Result<(), Failure> {
        if self.with_images.is_empty() {
            return Ok(());
        }
        let with_images = mem::take(&mut self.with_images);
        let (places, slices): (Vec<_>, Vec<_>) = with_images.into_iter().unzip();
        let read = move || {
            slices
                .iter()
                .map(LogSlice::read)
                .collect::<io::Result<Vec<_>>>()
        };
        let bodies = reading(read).await?;
        for (place, body) in places.into_iter().zip(bodies) {
            self.list[place] = blob_item(&body, blobs, &self.left_out)?;
        }
        Ok(())
    }

    pub(super) fn add_new(&mut self, pending: &[Pending], blobs: &Path) -> Result<(), Failure> {
        for pending in pending {
            // Held blocks are cielR's own record, not request input.
            let Record::User(body) = &pending.record else {
                continue;
            };
            self.list.push(match has_images(&pending.record) {
                false => InputItem::Raw(body.clone()),
                true => blob_item(body, blobs, &self.left_out)?,
            });
        }
        Ok(())
    }
}

/// What a record's item is to route `anthropic`, if that takes no look into the item.
fn kind(record: &Record<LogItem>) -> Option<Kind> {
    if !record.item()?.known {
        return None;
    }
    Some(match record {
        Record::User(_) => Kind::Input,
        Record::Assistant(_) | Record::Thinking(_) => Kind::Block(Block::Other),
        Record::ToolCall(call) => Kind::Block(Block::Call(call.call_id.as_str().into())),
        Record::ToolResult(result) => Kind::Result(result.call_id.as_str().into()),
        Record::ToolsOffered(_) => Kind::Tools,
        _ => return None,
    })
}

/// Whether a `config` record is a change to a thinking level the model takes. The API refuses a
/// request that holds any other level, so one from before a model change would block the thread.
fn is_taken_level(body: &RawValue, takes: &impl Fn(&str) -> bool) -> bool {
    serde_json::from_str::<ConfigBody>(body.get())
        .is_ok_and(|config| config.reasoning.is_some_and(|to| takes(&to.effort)))
}

/// Whether an item names image files, and so needs `blob_item` before a request sends it. Only a
/// message and a tool result can.
pub(super) fn has_images(record: &Record) -> bool {
    let body = match record {
        Record::User(body) => body,
        Record::ToolResult(result) => &result.item,
        _ => return false,
    };
    memmem::find(body.get().as_bytes(), IMAGE_KEY.as_bytes()).is_some()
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
    /// The thread's first thinking level. `encode_front` says when a request has it at the top.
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

    /// The image in the file `blob` of the session's image folder.
    pub(super) fn image(blob: &'a str, mime: &'a str) -> PartBody<'a> {
        PartBody::InputImage {
            blob: Cow::Borrowed(blob),
            mime: Cow::Borrowed(mime),
        }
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
        Text(LongText<'a>),
        Parts(Vec<OutputPart<'a>>),
    }
    /// `PartBody`, whose text only `json` can write.
    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OutputPart<'a> {
        InputText { text: LongText<'a> },
        InputImage { blob: &'a str, mime: &'a str },
    }
    let texts = output.iter().map(|part| match part {
        PartBody::InputText { text } => text.len(),
        PartBody::InputImage { .. } => 0,
    });
    let long_texts = texts.sum();
    let output = match output {
        [] => OutputValue::Text("".into()),
        [PartBody::InputText { text }] => OutputValue::Text((&**text).into()),
        parts => {
            let parts = parts.iter().map(|part| match part {
                PartBody::InputText { text } => OutputPart::InputText {
                    text: (&**text).into(),
                },
                PartBody::InputImage { blob, mime } => OutputPart::InputImage { blob, mime },
            });
            OutputValue::Parts(parts.collect())
        }
    };
    let body = Output {
        r#type: "function_call_output",
        call_id,
        namespace,
        name,
        output,
    };
    json::to_raw_value(&body, &Long::texts(long_texts))
}

/// A text-only result of `call`, which failed.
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
        failed: Some(true),
        raw_output: None,
    })
}

/// A tool's output as its result record. `images` names the file of each of its images.
pub(super) fn output_record(call: &ResultOf, output: &ToolOutput, images: &[String]) -> Record {
    let mut images = images.iter();
    let parts = output.content.iter().map(|content| match content {
        tools::Content::Text(text) => PartBody::text(text),
        tools::Content::Image { mime_type, .. } => {
            PartBody::image(images.next().expect("the image is stored"), mime_type)
        }
    });
    let parts: Vec<_> = parts.collect();
    Record::ToolResult(ToolResult {
        call_id: call.call_id.clone(),
        item: output_body(&call.call_id, call.namespace.as_deref(), &call.name, &parts),
        interrupted: false,
        failed: Some(output.is_error),
        raw_output: (output.raw_output.as_ref()).map(|output| Box::new(raw(output))),
    })
}

/// The file type that an image of type `mime` gets.
pub(super) fn extension(mime: &str) -> &str {
    mime.strip_prefix("image/").unwrap_or("bin")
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

/// The MCP tools a thread's `prefix` offers.
pub(super) fn prefix_offers(prefix: Option<&RawValue>) -> Offers {
    let mut offers = Offers::default();
    let prefix = prefix.map(RawValue::get).unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<PrefixBody>(prefix) {
        put(&mut offers, body.tools);
    }
    offers
}

/// Every MCP tool `history`, whose prefix is `prefix`, offers, each with its latest definition.
pub(super) fn logged_offers(history: &History, prefix: Option<&RawValue>) -> io::Result<Offers> {
    #[derive(Deserialize)]
    struct Additional<'a> {
        #[serde(borrow)]
        tools: Vec<StoredNamespace<'a>>,
    }
    let mut offers = prefix_offers(prefix);
    for entry in history.entries() {
        let Record::ToolsOffered(offered) = &entry.record else {
            continue;
        };
        let item = history.read(&offered.item)?;
        let Ok(mut item) = serde_json::from_str::<Additional>(item.get()) else {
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
    Ok(offers)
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
    t3_code: bool,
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
            description: tool.described(t3_code),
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
/// model. On route `chatgpt` the current thinking level is at the top. On the others the top-level
/// one stays the prefix's first one while the thread keeps its first model, or missing if it has
/// none, so a level change keeps the cached front. Another model changes the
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
        let first = match api {
            Api::ChatGpt if takes_level(efforts, now) => return Some(now),
            Api::ChatGpt => body.effort.as_deref().unwrap_or(now),
            Api::OpenAi | Api::Anthropic => body.effort.as_deref()?,
        };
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
    Ok(Front {
        bytes,
        level: want.effort.clone(),
        offered,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::json;

    use super::super::raw;
    use super::*;
    use crate::engine::compaction::estimate;
    use crate::model::responses::{Client, Prefix, Request, Timing, http_client};
    use crate::model::testkit::{FakeCredentials, FakeServer, Reply, run};
    use crate::session::fork::{ForkCopy, fork};
    use crate::session::history::LogWriter;
    use crate::session::record::{Compaction, Header, LOG_VERSION, ToolCall, TurnEnd};
    use crate::session::tests::{TempHome, history_of};

    /// A small generator, so a failing thread can be made again from its seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }

        fn text(&mut self) -> String {
            const WORDS: [&str; 8] = [
                "plain ",
                "\"blob\":",
                "é\u{2028}🦀",
                "a\\b\n",
                "}]",
                "<environment>",
                "\t{\"x\":[1]}",
                "",
            ];
            // Now and then longer than the piece of the log that is read at once.
            let words = match self.below(100) {
                0 => 40_000,
                _ => self.below(200),
            };
            (0..words).map(|_| WORDS[self.below(8) as usize]).collect()
        }

        fn parts(&mut self, writer: &mut LogWriter) -> Vec<PartBody<'static>> {
            (0..self.below(3) + 1)
                .map(|_| match self.below(5) {
                    0 => PartBody::InputImage {
                        blob: (writer.write_blob(self.text().as_bytes(), "png"))
                            .unwrap()
                            .into(),
                        mime: "image/png".into(),
                    },
                    _ => PartBody::InputText {
                        text: self.text().into(),
                    },
                })
                .collect()
        }
    }

    /// The items of a request from a history that holds every body in memory.
    fn from_memory(records: &[Record], blobs: &Path, api: Api) -> Vec<InputItem> {
        let left_out = (records.iter())
            .filter_map(|record| match record {
                Record::ImagesLeftOut(names) => Some(names.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let mut items = Vec::new();
        for record in records {
            let body = match record {
                Record::Config(body) if api != Api::ChatGpt && is_taken_level(body, &takes) => body,
                record => match record.item() {
                    Some(body) => body,
                    None => continue,
                },
            };
            items.push(match has_images(record) {
                true => blob_item(body, blobs, &left_out).unwrap(),
                false => InputItem::Raw(body.clone()),
            });
        }
        items
    }

    fn takes(level: &str) -> bool {
        level != "gone"
    }

    /// The bodies of a request that is sent again after a 500.
    async fn sent(api: Api, items: &[InputItem]) -> [Vec<u8>; 2] {
        let replies = [500, 400].map(|code| Reply::status(code, &[], "{}"));
        let server = FakeServer::start(replies.into()).await;
        if api != Api::ChatGpt {
            server.take_key();
        }
        let timing = Timing {
            backoff: Duration::from_millis(1),
            ..Timing::default()
        };
        let http = http_client().unwrap();
        let client = Client::new(http, server.url(), FakeCredentials::new("key"), timing).on(api);
        let prefix = client.encode_prefix(&Prefix {
            model: "m",
            effort: None,
            prompt_cache_key: None,
            system_prompt: "You are cielR.",
            tools: &[],
            uncached: false,
        });
        let request = Request {
            prefix: &prefix,
            items,
        };
        client.send(&request, |_| {}).await.unwrap_err();
        let bodies: Vec<_> = server.seen().into_iter().map(|seen| seen.body).collect();
        bodies.try_into().expect("the request goes out twice")
    }

    async fn check(history: &History, records: &[Record], api: Api, case: &str) {
        assert_eq!(history.entries().len(), records.len(), "{case}");
        for (entry, record) in history.entries().iter().zip(records) {
            assert_eq!(estimate(&entry.record), estimate(record), "{case}");
        }
        let expected = sent(api, &from_memory(records, &history.paths().blobs(), api)).await;
        let mut items = Items::of(history, api, takes);
        items.read_images(&history.paths().blobs()).await.unwrap();
        // Not `assert_eq`, which would print both bodies.
        assert!(sent(api, &items.list).await == expected, "{case}");
        assert!(expected[0] == expected[1], "{case}");
    }

    fn header(id: &str) -> Header {
        Header {
            version: LOG_VERSION,
            session_id: id.to_owned(),
            cwd: "/work".to_owned(),
            route: "chatgpt".to_owned(),
            registration: None,
            parent: None,
            cache_session: None,
        }
    }

    /// The records of one step of a turn.
    fn step(random: &mut Random, api: Api, id: &str, writer: &mut LogWriter) -> Vec<Record> {
        let anthropic = api == Api::Anthropic;
        let text = random.text();
        match random.below(8) {
            0 => vec![Record::Config(responses::configuration_update(
                ["high", "gone"][random.below(2) as usize],
            ))],
            1 => vec![Record::Config(raw(&json!({"model": "other"})))],
            2 => vec![Record::ToolsOffered(ToolsOffered {
                item: raw(
                    &json!({"type": "additional_tools", "role": "developer", "tools": [
                    {"type": "namespace", "name": "ciel", "description": "d", "tools": [
                        {"type": "function", "name": id, "description": text, "strict": false,
                            "parameters": {"type": "object", "properties": {"blob": {}}}}]}]}),
                ),
                read_only: Vec::new(),
            })],
            3 => vec![Record::User(message_body("user", &random.parts(writer)))],
            4 if anthropic && random.below(2) == 0 => {
                let search = json!({"type": "server_tool_use", "id": id, "name": "tool_search",
                    "input": {"query": text}});
                let found = json!({"type": "tool_search_tool_result", "tool_use_id": id,
                    "content": {"tool_references": []}});
                vec![
                    Record::Assistant(raw(&search)),
                    Record::Assistant(raw(&found)),
                ]
            }
            4 => vec![Record::Assistant(raw(&match anthropic {
                true => json!({"type": "text", "text": text}),
                false => json!({"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": text}]}),
            }))],
            _ => {
                let item = match anthropic {
                    true => json!({"type": "tool_use", "id": id, "name": "read",
                        "input": {"blob": text}}),
                    false => json!({"type": "function_call", "call_id": id, "name": "read",
                        "namespace": "cielr", "arguments": json!({"blob": text}).to_string()}),
                };
                let call = Record::ToolCall(ToolCall {
                    call_id: id.to_owned(),
                    name: "read".to_owned(),
                    item: raw(&item),
                });
                let result = Record::ToolResult(ToolResult {
                    call_id: id.to_owned(),
                    item: output_body(id, Some("cielr"), "read", &random.parts(writer)),
                    interrupted: false,
                    failed: None,
                    raw_output: None,
                });
                let thinking = Record::Thinking(raw(&json!({"type": "reasoning", "summary": [],
                    "encrypted_content": text})));
                vec![thinking, call, result]
            }
        }
    }

    /// The body of a request with `items`, or why there is none.
    async fn outcome(items: Result<Vec<InputItem>, Failure>) -> Result<Vec<u8>, String> {
        let items = items.map_err(|failure| failure.message)?;
        let server = FakeServer::start(vec![Reply::status(400, &[], "{}")]).await;
        let http = http_client().unwrap();
        let key = FakeCredentials::new("key");
        let client = Client::new(http, server.url(), key, Timing::default()).on(Api::Anthropic);
        let request = Request {
            prefix: b"{\"messages\":[",
            items: &items,
        };
        let error = client.send(&request, |_| {}).await.unwrap_err();
        let body = server.seen().pop().map(|seen| seen.body);
        body.ok_or(error.message)
    }

    #[test]
    fn a_stored_result_is_written_as_serde_json_does() {
        let mut random = Random(7);
        for _ in 0..300 {
            let mut parts = Vec::new();
            for _ in 0..random.below(4) {
                parts.push(match random.below(4) {
                    0 => PartBody::InputImage {
                        blob: "1.png".into(),
                        mime: "image/png".into(),
                    },
                    _ => PartBody::InputText {
                        text: random.text().into(),
                    },
                });
            }
            let output = match parts.as_slice() {
                [] => "\"\"".to_owned(),
                [PartBody::InputText { text }] => serde_json::to_string(text).unwrap(),
                parts => serde_json::to_string(parts).unwrap(),
            };
            let expected = format!(
                r#"{{"type":"function_call_output","call_id":"call_1","namespace":"cielr","name":"read","output":{output}}}"#
            );
            let written = output_body("call_1", Some("cielr"), "read", &parts);
            assert_eq!(written.get(), expected);
        }
    }

    #[test]
    fn an_item_that_cielr_did_not_write_is_sent_or_refused_as_one_in_memory() {
        let result = |id: &str, item: &str| {
            Record::ToolResult(ToolResult {
                call_id: id.to_owned(),
                item: RawValue::from_string(item.to_owned()).unwrap(),
                interrupted: false,
                failed: None,
                raw_output: None,
            })
        };
        let user = |item: &str| Record::User(RawValue::from_string(item.to_owned()).unwrap());
        // Whether the request goes out.
        let cases = [
            (
                r#"{"type":"function_call_output","call_id":"c","output":"a\/b"}"#,
                true,
            ),
            (
                r#"{"type":"function_call_output","call_id":"c","output":"\u0041"}"#,
                true,
            ),
            (
                r#"{"type":"function_call_output","call_id":"c","output":"\u001b[0m"}"#,
                true,
            ),
            (
                r#"{"type":"function_call_output","call_id":"other","output":"a"}"#,
                true,
            ),
            (
                r#"{"call_id":"c","type":"function_call_output","output":"a"}"#,
                true,
            ),
            (
                r#"{"type":"function_call_output","call_id":"c","output":"\ud800"}"#,
                false,
            ),
            (r#"{"call_id":"c","output":"a"}"#, false),
            (
                r#"{"type":"function_call_output","call_id":"c","output":[{"blob":"1.png"}]}"#,
                false,
            ),
        ];
        let call = raw(&json!({"type": "tool_use", "id": "c", "name": "read", "input": {}}));
        for (item, sent) in cases {
            let records = vec![
                user(
                    r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"\u003ca>"}]}"#,
                ),
                Record::ToolCall(ToolCall {
                    call_id: "c".to_owned(),
                    name: "read".to_owned(),
                    item: call.clone(),
                }),
                result("c", item),
            ];
            let memory = (records.iter()).filter_map(|record| {
                let body = record.item()?;
                Some(match has_images(record) {
                    true => blob_item(body, Path::new(""), &HashSet::new()),
                    false => Ok(InputItem::Raw(body.clone())),
                })
            });
            let memory: Result<Vec<InputItem>, Failure> = memory.collect();
            let (home, history) = history_of(records);
            run(Duration::from_secs(10), async {
                let mut items = Items::of(&history, Api::Anthropic, takes);
                let read = items.read_images(&home).await.map(|()| items.list);
                let (log, memory) = (outcome(read).await, outcome(memory).await);
                assert_eq!(log, memory, "{item}");
                assert_eq!(log.is_ok(), sent, "{item}: {log:?}");
            });
        }
    }

    #[test]
    fn a_request_from_the_log_has_the_bytes_of_one_from_memory() {
        for seed in 1..=20 {
            let api = [Api::ChatGpt, Api::OpenAi, Api::Anthropic][seed as usize % 3];
            let mut random = Random(seed << 32 | 0x9e37_79b9);
            let home = TempHome::new();
            run(Duration::from_secs(60), async {
                let mut history = History::create(&home, header("s1"), interrupted_result).unwrap();
                let mut writer = history.lock().unwrap();
                // What a history that keeps every body holds, now and at each turn's end.
                let mut memory: Vec<Record> = Vec::new();
                let mut turns = Vec::new();
                for turn in 0..random.below(5) + 1 {
                    let ask = message_body("user", &random.parts(&mut writer));
                    let environment = [PartBody::text("<environment>\ncwd: /work\n</environment>")];
                    let mut records = vec![
                        Record::User(ask),
                        Record::User(message_body("developer", &environment)),
                    ];
                    for number in 0..random.below(12) {
                        let id = format!("call_{turn}_{number}");
                        records.extend(step(&mut random, api, &id, &mut writer));
                    }
                    if random.below(3) == 0 {
                        let kept = memory.split_off(memory.len() / 2);
                        let info = raw(&json!({"id": "c"}));
                        let names =
                            kept.iter()
                                .filter(|record| has_images(record))
                                .flat_map(|record| {
                                    record.item().map(|item| record::image_names(item.get()))
                                });
                        let left_out = names.flatten().step_by(2).collect();
                        let kept = kept.into_iter();
                        let mut start: Vec<Record> = kept
                            .filter(|record| !matches!(record, Record::Compaction(_)))
                            .collect();
                        start.push(Record::ImagesLeftOut(left_out));
                        memory = vec![Record::Compaction(Compaction {
                            info: info.clone(),
                            start: Vec::new(),
                        })];
                        memory.extend(start.iter().cloned());
                        let compaction = Record::Compaction(Compaction { info, start });
                        writer.append(&mut history, compaction).unwrap();
                    }
                    records.push(Record::TurnEnd(TurnEnd {
                        turn_id: format!("t{turn}"),
                        used: None,
                        used_seq: None,
                        at: None,
                        claude: None,
                    }));
                    memory.extend(records.iter().cloned());
                    writer.append_all(&mut history, records).unwrap();
                    turns.push(memory.clone());
                }
                check(&history, &memory, api, &format!("seed {seed}, appended")).await;

                let end = random.below(turns.len() as u64) as usize;
                let turn = format!("t{end}");
                let copy = ForkCopy::History;
                let forked = fork(
                    &home,
                    "s1",
                    header("fk"),
                    Some(&turn),
                    copy,
                    interrupted_result,
                );
                let case = format!("seed {seed}, forked from {turn}");
                let mut forked = forked.unwrap();
                let _lock = forked.lock().unwrap();
                check(&forked, &turns[end], api, &case).await;

                // Killed while a call ran.
                let open = match api {
                    Api::Anthropic => json!({"type": "tool_use", "id": "open", "name": "read",
                        "input": {}}),
                    _ => json!({"type": "function_call", "call_id": "open", "name": "read",
                        "arguments": "{}"}),
                };
                let open = record::ToolCall {
                    call_id: "open".to_owned(),
                    name: "read".to_owned(),
                    item: raw(&open),
                };
                memory.push(Record::ToolCall(open.clone()));
                memory.push(Record::ToolResult(ToolResult {
                    call_id: "open".to_owned(),
                    item: interrupted_result(&open),
                    interrupted: true,
                    failed: None,
                    raw_output: None,
                }));
                writer.append(&mut history, Record::ToolCall(open)).unwrap();
                drop(writer);
                let mut loaded = History::load(&home, "s1", interrupted_result).unwrap();
                let _writer = loaded.lock().unwrap();
                check(&loaded, &memory, api, &format!("seed {seed}, loaded")).await;
            });
        }
    }
}
