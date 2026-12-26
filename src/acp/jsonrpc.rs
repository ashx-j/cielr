//! JSON-RPC 2.0 lines: one JSON object per line, in both directions.

use std::borrow::Cow;
use std::fmt;

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use super::agent::{ErrorClass, ErrorData};

/// Code of every failed request to Ciel, with `ErrorData` saying why. ACP and every other client take
/// it for a missing sign-in.
pub const REQUEST_FAILED: i32 = -32000;

/// ACP's code for a session that is not there. `data.sessionId` names it.
const NOT_FOUND: i32 = -32002;

/// The codes of ACP's drafts for a reached limit, with `data.resetsAt`, and for a provider that takes
/// no more requests now.
const QUOTA_EXCEEDED: i32 = -32003;
const OVERLOADED: i32 = -32004;

const INTERNAL_ERROR: i32 = -32603;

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

impl RequestId {
    /// The id of the request that starts with `start`, when it stands there. An answer to cielR's
    /// own request has none, since its id is one of cielR's.
    pub fn of_cut_request(start: &[u8]) -> Option<RequestId> {
        struct Members<'f>(&'f mut Option<RequestId>);

        impl<'de> Visitor<'de> for Members<'_> {
            type Value = ();

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a request")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut members: M) -> Result<(), M::Error> {
                let (mut id, mut request) = (None, false);
                while let Some(name) = members.next_key::<Cow<'de, str>>()? {
                    request |= matches!(&*name, "method" | "params");
                    // Only with a member after it, or the cut may have shortened a number.
                    if request && id.is_some() {
                        *self.0 = id;
                        return Ok(());
                    }
                    if name == "id" {
                        id = members.next_value()?;
                    } else {
                        members.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }

        let mut id = None;
        // It always fails, at the latest where the line was cut.
        let _ = serde_json::Deserializer::from_slice(start).deserialize_map(Members(&mut id));
        id
    }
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

/// The `error` of a failed request. Each variant has its code and its `data`, so a `-32000`
/// without the contract's data cannot be written. `Failed`'s message is `data.message`.
pub enum RpcError {
    /// `-32000`, for every failure of "ACP: errors".
    Failed(Box<ErrorData>),
    /// `Failed` to a client other than Ciel, with the code ACP has for it.
    Coded(Box<ErrorData>),
    /// `-32602`: a value a config option does not offer, a background command that does not run,
    /// or params cielR cannot read.
    InvalidParams(String),
    /// `-32601`.
    MethodNotFound(String),
    /// `-32600`.
    InvalidRequest(String),
    /// `-32700`.
    ParseError(String),
    /// One of the last 4 to a client other than Ciel, with its message also in `data.details`.
    Detailed(i32, String),
}

/// The `data` of an `RpcError`.
#[derive(Serialize)]
#[serde(untagged)]
enum Data<'a> {
    Failure(&'a ErrorData),
    Details { details: &'a str },
}

impl ErrorData {
    fn code(&self) -> i32 {
        match self.class {
            _ if self.session_id.is_some() => NOT_FOUND,
            ErrorClass::SessionMissing => NOT_FOUND,
            ErrorClass::Auth => REQUEST_FAILED,
            ErrorClass::UsageLimit => QUOTA_EXCEEDED,
            ErrorClass::RateLimit | ErrorClass::Overloaded => OVERLOADED,
            ErrorClass::SessionBusy
            | ErrorClass::ContextOverflow
            | ErrorClass::ClaudeUnavailable
            | ErrorClass::Internal => INTERNAL_ERROR,
        }
    }
}

impl RpcError {
    /// The error for a client other than Ciel.
    pub fn for_others(self) -> RpcError {
        match self {
            Self::Failed(mut data) => {
                data.details = Some(data.message.clone());
                data.resets_at.clone_from(&data.reset_at);
                Self::Coded(data)
            }
            Self::Coded(_) | Self::Detailed(..) => self,
            Self::InvalidParams(message) => Self::Detailed(INVALID_PARAMS, message),
            Self::MethodNotFound(message) => Self::Detailed(METHOD_NOT_FOUND, message),
            Self::InvalidRequest(message) => Self::Detailed(INVALID_REQUEST, message),
            Self::ParseError(message) => Self::Detailed(PARSE_ERROR, message),
        }
    }

    fn parts(&self) -> (i32, &str, Option<Data<'_>>) {
        match self {
            Self::Failed(data) => (REQUEST_FAILED, &data.message, Some(Data::Failure(data))),
            Self::Coded(data) => (data.code(), &data.message, Some(Data::Failure(data))),
            Self::Detailed(code, details) => (*code, details, Some(Data::Details { details })),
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
            error.serialize_field("data", &data)?;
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
            data: Option<WireData>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum WireData {
            Failure(Box<ErrorData>),
            Details(WireDetails),
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireDetails {
            details: String,
        }

        let Wire {
            code,
            message,
            data,
        } = Wire::deserialize(deserializer)?;
        let data = match data {
            Some(WireData::Details(WireDetails { details })) => {
                let codes = [
                    INVALID_PARAMS,
                    METHOD_NOT_FOUND,
                    INVALID_REQUEST,
                    PARSE_ERROR,
                ];
                return match codes.contains(&code) && details == message {
                    true => Ok(Self::Detailed(code, message)),
                    false => Err(D::Error::custom(format!("{code} with details"))),
                };
            }
            Some(WireData::Failure(data)) => Some(data),
            None => None,
        };
        match (code, data) {
            (REQUEST_FAILED, Some(data)) if data.message == message => Ok(Self::Failed(data)),
            (_, Some(data)) if data.message == message && data.code() == code => {
                Ok(Self::Coded(data))
            }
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
    fn a_cut_request_gives_its_id_and_never_a_part_of_it() {
        let found = [
            (
                r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"a":[1,"x"#,
                "7",
            ),
            (
                r#"{ "id" : "a,1" , "method": "session/prompt", "par"#,
                "\"a,1\"",
            ),
            (r#"{"method":"session/prompt","id":7,"params":{"#, "7"),
            (r#"{"id":7,"jsonrpc":"2.0","params":{"prompt":"#, "7"),
        ];
        for (start, id) in found {
            let read = RequestId::of_cut_request(start.as_bytes()).map(|id| id.to_string());
            assert_eq!(read.as_deref(), Some(id), "{start}");
        }
        let nothing = [
            // The id may go on where the line was cut.
            r#"{"jsonrpc":"2.0","method":"session/prompt","id":7"#,
            r#"{"jsonrpc":"2.0","method":"session/prompt","id":"7"#,
            // The id of something else.
            r#"{"jsonrpc":"2.0","method":"session/prompt","params":{"id":7,"method":"a","#,
            // An answer to cielR's request 7.
            r#"{"jsonrpc":"2.0","id":7,"result":{"method":"a","#,
            r#"[{"id":7,"method":"a","#,
            "    ",
        ];
        for start in nothing {
            assert!(
                RequestId::of_cut_request(start.as_bytes()).is_none(),
                "{start}"
            );
        }
    }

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
