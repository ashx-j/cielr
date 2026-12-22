//! cielR as Claude Code's MCP server `cielr`, over Claude Code's control channel ("The control
//! channel" in `reference/claude-route.md`). This module holds the message shapes: what a
//! JSON-RPC message of Claude Code asks, the tool list it gets, and a call's result. Starting
//! the process and running the calls is `engine::claude_code`.
//!
//! cielR's own tools carry the always-load mark, so they are in every request from the first
//! one. A tool without it is deferred: Claude Code names it to the model, which loads it with
//! Claude Code's tool search.

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::identity;
use crate::limits::CLAUDE_TOOL_RESULT_MAX_CHARS;
use crate::tools::{Content, Tool, ToolOutput};

/// The server's name. Claude Code offers its tools as `mcp__cielr__<tool>`.
pub const SERVER: &str = "cielr";

/// What Claude Code puts in front of the name of a tool of `SERVER`.
pub const TOOL_PREFIX: &str = "mcp__cielr__";

/// The MCP version cielR answers when Claude Code names none.
const PROTOCOL_VERSION: &str = "2025-11-25";

/// A JSON-RPC message from Claude Code's MCP client.
#[derive(Deserialize, Debug)]
pub struct Message {
    /// `None` for a notification.
    #[serde(default)]
    id: Option<Box<RawValue>>,
    method: String,
    #[serde(default)]
    params: Option<Box<RawValue>>,
}

/// What a message asks of cielR.
#[derive(Debug)]
pub enum Asked {
    /// A plain answer, ready to send.
    Answer(Reply),
    Call(Call),
    /// Claude Code gave up on the call with this JSON-RPC id.
    Cancelled {
        rpc_id: String,
        answer: Reply,
    },
    /// A `tools/call` without a field cielR needs.
    Unreadable,
}

/// A call of one of the server's tools.
#[derive(Debug)]
pub struct Call {
    /// The JSON-RPC id, as text. Its result and its cancellation name it.
    pub rpc_id: String,
    /// The `tool_use` id of the call in the model's answer.
    pub tool_use_id: Option<String>,
    pub name: String,
    /// The model's arguments, a JSON object as text.
    pub arguments: String,
}

/// A JSON-RPC answer.
#[derive(Serialize, Debug)]
pub struct Reply {
    jsonrpc: &'static str,
    id: Box<RawValue>,
    result: Box<RawValue>,
}

impl Reply {
    fn new(id: Option<Box<RawValue>>, result: &(impl Serialize + ?Sized)) -> Reply {
        Reply {
            jsonrpc: "2.0",
            // Claude Code waits for an answer to a notification too, and any id will do.
            id: id.unwrap_or_else(|| raw(&0)),
            result: raw(result),
        }
    }

    /// The result of the call with JSON-RPC id `rpc_id`.
    pub fn of_call(rpc_id: &str, output: &ToolOutput) -> Reply {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Block<'a> {
            Text {
                text: &'a str,
            },
            #[serde(rename_all = "camelCase")]
            Image {
                data: &'a str,
                mime_type: &'a str,
            },
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct CallResult<'a> {
            content: Vec<Block<'a>>,
            is_error: bool,
        }
        let content = output.content.iter().map(|content| match content {
            Content::Text(text) => Block::Text { text },
            Content::Image { mime_type, data } => Block::Image { data, mime_type },
        });
        let result = CallResult {
            content: content.collect(),
            is_error: output.is_error,
        };
        let id = RawValue::from_string(rpc_id.to_owned()).ok();
        Reply::new(id, &result)
    }
}

impl Message {
    /// Reads what the message asks. `tools` is the `tools/list` result to give (`tool_list`).
    /// A method cielR does not know gets an empty result.
    pub fn asks(self, tools: &RawValue) -> Asked {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Hello {
            protocol_version: String,
        }
        #[derive(Deserialize)]
        struct CallParams {
            name: String,
            #[serde(default)]
            arguments: Option<Box<RawValue>>,
            #[serde(rename = "_meta", default)]
            meta: Meta,
        }
        #[derive(Deserialize, Default)]
        struct Meta {
            #[serde(rename = "claudecode/toolUseId")]
            tool_use_id: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct CancelParams {
            request_id: Box<RawValue>,
        }
        let Message { id, method, params } = self;
        let params = params.as_deref().map_or("{}", RawValue::get);
        let empty = serde_json::json!({});
        match method.as_str() {
            "initialize" => {
                let version = serde_json::from_str::<Hello>(params)
                    .map_or(PROTOCOL_VERSION.to_owned(), |hello| hello.protocol_version);
                let result = serde_json::json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": SERVER, "version": identity::VERSION},
                });
                Asked::Answer(Reply::new(id, &result))
            }
            "tools/list" => Asked::Answer(Reply::new(id, tools)),
            "tools/call" => match (id, serde_json::from_str::<CallParams>(params)) {
                (Some(id), Ok(call)) => Asked::Call(Call {
                    rpc_id: id.get().to_owned(),
                    tool_use_id: call.meta.tool_use_id,
                    name: call.name,
                    arguments: call
                        .arguments
                        .map_or("{}".to_owned(), |arguments| arguments.get().to_owned()),
                }),
                _ => Asked::Unreadable,
            },
            "notifications/cancelled" => match serde_json::from_str::<CancelParams>(params) {
                Ok(cancel) => Asked::Cancelled {
                    rpc_id: cancel.request_id.get().to_owned(),
                    answer: Reply::new(id, &empty),
                },
                Err(_) => Asked::Answer(Reply::new(id, &empty)),
            },
            _ => Asked::Answer(Reply::new(id, &empty)),
        }
    }
}

/// The `tools/list` result that offers cielR's own `tools`, each always loaded.
pub fn tool_list(tools: impl IntoIterator<Item = &'static Tool>) -> Box<RawValue> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Offered {
        name: &'static str,
        description: &'static str,
        input_schema: &'static RawValue,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<Annotations>,
        #[serde(rename = "_meta")]
        meta: Meta,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Annotations {
        /// Claude Code runs calls of such tools at the same time.
        read_only_hint: bool,
    }
    #[derive(Serialize)]
    struct Meta {
        #[serde(rename = "anthropic/alwaysLoad")]
        always_load: bool,
        /// Claude Code puts a longer result in a file and gives the model its first 2 KB.
        #[serde(rename = "anthropic/maxResultSizeChars")]
        max_result_size: usize,
    }
    #[derive(Serialize)]
    struct ToolList {
        tools: Vec<Offered>,
    }
    let tools = tools.into_iter().map(|tool| Offered {
        name: tool.name,
        description: tool.description,
        input_schema: serde_json::from_str(tool.parameters).expect("tool schemas are JSON"),
        annotations: tool.read_only.then_some(Annotations {
            read_only_hint: true,
        }),
        meta: Meta {
            always_load: true,
            max_result_size: CLAUDE_TOOL_RESULT_MAX_CHARS,
        },
    });
    raw(&ToolList {
        tools: tools.collect(),
    })
}

fn raw<T: Serialize + ?Sized>(value: &T) -> Box<RawValue> {
    to_raw_value(value).expect("the value has only string keys")
}
