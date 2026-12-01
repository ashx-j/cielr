//! JSON-RPC 2.0 lines: one JSON object per line, in both directions.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::agent::ErrorData;

/// Code of every failed request, with `ErrorData` saying why.
pub const REQUEST_FAILED: i32 = -32000;

/// Code for a value a config option does not offer, and for params cielR cannot read.
pub const INVALID_PARAMS: i32 = -32602;

/// Code for a method cielR does not implement.
pub const METHOD_NOT_FOUND: i32 = -32601;

/// The `"jsonrpc": "2.0"` field.
#[derive(Serialize, Deserialize, Clone, Copy, Default)]
pub enum Version {
    #[default]
    #[serde(rename = "2.0")]
    V2,
}

/// A request id. Ciel's count up from 2^30, cielR's from 0.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct RequestId(pub i64);

/// The JSON-RPC fields of a line the client sent, before its params are read. A request has
/// `id` and `method`, a notification `method` only, and an answer to cielR's request `id` with
/// `result` or `error`.
#[derive(Deserialize)]
pub struct Envelope<'a> {
    pub id: Option<RequestId>,
    #[serde(borrow)]
    pub method: Option<Cow<'a, str>>,
    #[serde(borrow)]
    pub params: Option<&'a RawValue>,
    #[serde(borrow)]
    pub result: Option<&'a RawValue>,
    #[serde(borrow)]
    pub error: Option<&'a RawValue>,
}

/// A request cielR sends. `C` is an enum tagged by `method` with `params` as content, so a
/// method name always comes with its params type.
#[derive(Serialize, Deserialize)]
pub struct Request<C> {
    pub jsonrpc: Version,
    pub id: RequestId,
    #[serde(flatten)]
    pub call: C,
}

/// A notification cielR sends. `C` is tagged like `Request`'s.
#[derive(Serialize, Deserialize)]
pub struct Notification<C> {
    pub jsonrpc: Version,
    #[serde(flatten)]
    pub call: C,
}

/// cielR's answer to a request that succeeded.
#[derive(Serialize, Deserialize)]
pub struct Response<R> {
    pub jsonrpc: Version,
    pub id: RequestId,
    pub result: R,
}

/// cielR's answer to a request that failed.
#[derive(Serialize, Deserialize)]
pub struct ErrorResponse {
    pub jsonrpc: Version,
    pub id: RequestId,
    pub error: RpcError,
}

/// The `error` of a failed request. `data` is set with `REQUEST_FAILED` and left out otherwise.
#[derive(Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<ErrorData>,
}
