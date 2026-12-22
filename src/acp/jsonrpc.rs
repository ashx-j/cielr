//! JSON-RPC 2.0 lines: one JSON object per line, in both directions.

use std::borrow::Cow;
use std::fmt;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;

use super::agent::ErrorData;

/// Code of every failed request, with `ErrorData` saying why.
pub const REQUEST_FAILED: i32 = -32000;

/// Code for a value a config option does not offer, and for params cielR cannot read.
pub const INVALID_PARAMS: i32 = -32602;

/// Code for a method cielR does not implement, such as `session/load`.
pub const METHOD_NOT_FOUND: i32 = -32601;

/// Code for a line that is JSON but not a JSON-RPC message.
pub const INVALID_REQUEST: i32 = -32600;

/// Code for a line that is not JSON.
pub const PARSE_ERROR: i32 = -32700;

/// The `"jsonrpc": "2.0"` field of every line cielR writes.
#[derive(Serialize, Clone, Copy, Default)]
#[cfg_attr(test, derive(Deserialize))]
pub enum Version {
    #[default]
    #[serde(rename = "2.0")]
    V2,
}

/// A request id, a number or a string as JSON-RPC allows. Ciel's count up from 2^30 in each
/// process, cielR's from 0. Answers carry the id of the request they answer.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    String(String),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(id) => id.fmt(f),
            Self::String(id) => write!(f, "{id:?}"),
        }
    }
}

/// The JSON-RPC fields of a line the client sent, read first so the reader can pick the params
/// or result type by method. A request has `id` and `method`, a notification `method` only, and
/// an answer to cielR's request `id` with `result` or `error`.
#[derive(Deserialize)]
pub struct Envelope<'a> {
    pub id: Option<RequestId>,
    #[serde(borrow)]
    pub method: Option<Cow<'a, str>>,
    #[serde(borrow)]
    pub params: Option<&'a RawValue>,
    #[serde(borrow)]
    pub result: Option<&'a RawValue>,
    /// cielR reads an error answer as one with no result.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the fixture test reads it")
    )]
    #[serde(borrow)]
    pub error: Option<&'a RawValue>,
}

/// A request cielR sends. `C` is an enum tagged by `method` with `params` as content, so a
/// method name always comes with its params type.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Request<C> {
    pub jsonrpc: Version,
    pub id: RequestId,
    #[serde(flatten)]
    pub call: C,
}

/// A notification cielR sends, such as `session/update`. `C` is tagged like `Request`'s.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Notification<C> {
    pub jsonrpc: Version,
    #[serde(flatten)]
    pub call: C,
}

/// cielR's answer to a request that succeeded. `R` is the method's result type.
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct Response<R> {
    pub jsonrpc: Version,
    pub id: RequestId,
    pub result: R,
}

/// cielR's answer to a request that failed. `id` is null only for a line cielR could not read
/// an id from (`ParseError`, `InvalidRequest`).
#[derive(Serialize)]
#[cfg_attr(test, derive(Deserialize))]
pub struct ErrorResponse {
    pub jsonrpc: Version,
    pub id: Option<RequestId>,
    pub error: RpcError,
}

/// The `error` of a failed request. Each variant has its code, and only `Failed` carries
/// `data`, so a `-32000` without the contract's data, or data on another code, cannot be
/// written. `Failed`'s message is `data.message`.
pub enum RpcError {
    /// `-32000`, for every failure of "ACP: errors".
    Failed(ErrorData),
    /// `-32602`: a value a config option does not offer, a background command that does not run,
    /// or params cielR cannot read.
    InvalidParams(String),
    /// `-32601`.
    MethodNotFound(String),
    /// `-32600`.
    InvalidRequest(String),
    /// `-32700`.
    ParseError(String),
}

impl RpcError {
    fn parts(&self) -> (i32, &str, Option<&ErrorData>) {
        match self {
            Self::Failed(data) => (REQUEST_FAILED, &data.message, Some(data)),
            Self::InvalidParams(message) => (INVALID_PARAMS, message, None),
            Self::MethodNotFound(message) => (METHOD_NOT_FOUND, message, None),
            Self::InvalidRequest(message) => (INVALID_REQUEST, message, None),
            Self::ParseError(message) => (PARSE_ERROR, message, None),
        }
    }
}

impl Serialize for RpcError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (code, message, data) = self.parts();
        let mut error = serializer.serialize_struct("RpcError", 3)?;
        error.serialize_field("code", &code)?;
        error.serialize_field("message", message)?;
        if let Some(data) = data {
            error.serialize_field("data", data)?;
        }
        error.end()
    }
}

/// Only the fixture test reads errors back. It refuses the combinations `RpcError` cannot
/// write, so a fixture with one fails.
#[cfg(test)]
impl<'de> Deserialize<'de> for RpcError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            code: i32,
            message: String,
            data: Option<ErrorData>,
        }

        let Wire {
            code,
            message,
            data,
        } = Wire::deserialize(deserializer)?;
        match (code, data) {
            (REQUEST_FAILED, Some(data)) if data.message == message => Ok(Self::Failed(data)),
            (REQUEST_FAILED, Some(_)) => Err(D::Error::custom("message differs from data.message")),
            (REQUEST_FAILED, None) => Err(D::Error::custom("-32000 without data")),
            (_, Some(_)) => Err(D::Error::custom(format!("{code} with data"))),
            (INVALID_PARAMS, None) => Ok(Self::InvalidParams(message)),
            (METHOD_NOT_FOUND, None) => Ok(Self::MethodNotFound(message)),
            (INVALID_REQUEST, None) => Ok(Self::InvalidRequest(message)),
            (PARSE_ERROR, None) => Ok(Self::ParseError(message)),
            (code, None) => Err(D::Error::custom(format!("unknown code {code}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ErrorResponse, RequestId, RpcError, Version};

    #[test]
    fn ids_are_numbers_or_strings_and_an_unread_line_is_answered_with_a_null_id() {
        let id: RequestId = serde_json::from_str(r#""a1""#).unwrap();
        assert!(id == RequestId::String("a1".into()));
        let answer = ErrorResponse {
            jsonrpc: Version::V2,
            id: None,
            error: RpcError::ParseError("The line is not JSON.".into()),
        };
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"The line is not JSON."}}"#
        );
    }
}
