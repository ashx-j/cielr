//! Model provider clients for the native engine. See `reference/native-routes.md`.
//!
//! `responses` is the client the engine drives, and the OpenAI Responses API of routes `chatgpt`
//! and `openai`. `anthropic` is how the same client speaks the Messages API on route `anthropic`.
//! The client asks a `Credentials` for its token, so the sign-in code in `auth/` plugs in without
//! the client knowing where tokens live.

use std::fmt;
use std::ops::Add;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::acp::ErrorClass;
use crate::http::Request;
use crate::limits;
use crate::status::Route;

pub mod anthropic;
pub mod catalog;
pub mod responses;
pub mod schema;
pub mod sse;
#[cfg(test)]
pub mod testkit;

/// Where a model client gets its bearer token. `auth/` implements it per route; tests use a
/// fake.
///
/// The client calls `token` before each request. After a 401 it calls `refresh` with the token
/// that failed, at most once per request, and never twice at once: concurrent 401s wait for the
/// first refresh and reuse its token (`responses::Client::send`). Each thread has its own client,
/// so the implementation guards the refresh between clients and processes itself, under the lock
/// of the sign-in file.
pub trait Credentials {
    /// The token to send now. An implementation refreshes first when the token expires within
    /// 60 s. Fails with class `auth` when the route or the thread's registration is signed out.
    async fn token(&self) -> Result<String, ModelError>;

    /// Reads the token that `token` would give now. A caller with other file work can do both in 1
    /// trip to the blocking pool.
    fn stored(&self) -> ReadStored;

    /// A token to retry with after `failed` got a 401. If the stored token is no longer
    /// `failed`, another process refreshed, and the stored one is returned without a refresh.
    /// Fails with class `auth` when no new token can be had (a key route, a revoked sign-in).
    async fn refresh(&self, failed: &str) -> Result<String, ModelError>;

    /// Whether `refresh` can give another token. Where it cannot, a 401 is final.
    fn renews(&self) -> bool {
        true
    }

    /// What signs this route in again, such as "run `cielr login chatgpt`". `auth` errors end
    /// with it.
    fn remedy(&self) -> &str;
}

/// Blocks. `None` when `token` would fail without asking the provider.
pub type ReadStored = Box<dyn FnOnce() -> Option<Stored> + Send>;

/// A sign-in as its file held it.
pub struct Stored {
    /// `None` when it needs a refresh first.
    token: Option<String>,
    read_at: Instant,
}

impl Stored {
    pub fn new(token: String) -> Stored {
        Stored {
            token: Some(token),
            read_at: Instant::now(),
        }
    }

    pub fn needs_refresh() -> Stored {
        Stored {
            token: None,
            read_at: Instant::now(),
        }
    }

    /// The token, if a request can go out with it. One that was read too long ago cannot.
    pub fn fresh_token(self) -> Option<String> {
        (self.token).filter(|_| self.read_at.elapsed() < limits::STORED_SIGN_IN_MAX_AGE)
    }
}

/// A provider API as one route uses it. Every route shares the client. The routes on the
/// Responses API also share its encoder and decoder, and differ in what this says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    /// The documented ChatGPT plan route.
    ChatGpt,
    /// The OpenAI key route.
    OpenAi,
    /// The Anthropic key route, on the Messages API.
    Anthropic,
}

impl Api {
    /// The API of the route with id `route`. `None` on a route cielR does not call itself.
    pub fn parse(route: &str) -> Option<Api> {
        [Api::ChatGpt, Api::OpenAi, Api::Anthropic]
            .into_iter()
            .find(|api| api.route().id() == route)
    }

    pub fn route(self) -> Route {
        match self {
            Api::ChatGpt => Route::ChatGpt,
            Api::OpenAi => Route::OpenAi,
            Api::Anthropic => Route::Anthropic,
        }
    }

    /// Who runs the API, for messages.
    pub fn provider(self) -> &'static str {
        match self {
            Api::ChatGpt | Api::OpenAi => "OpenAI",
            Api::Anthropic => "Anthropic",
        }
    }

    /// Where model requests go.
    #[allow(
        dead_code,
        reason = "`endpoints` keeps tests and `fake-endpoint` builds away from the providers"
    )]
    pub fn url(self) -> &'static str {
        match self {
            Api::ChatGpt | Api::OpenAi => responses::URL,
            Api::Anthropic => anthropic::URL,
        }
    }

    /// Adds the headers every request to the API carries, `token` among them.
    fn sign(self, request: Request, token: &str) -> Request {
        match self {
            Api::ChatGpt | Api::OpenAi => {
                request.header("authorization", format!("Bearer {token}"))
            }
            Api::Anthropic => request
                .header("anthropic-version", anthropic::VERSION)
                .header("x-api-key", token),
        }
    }

    /// Whether a native route's model can call an MCP server's tool `name` of `namespace`.
    pub fn takes_tool(self, namespace: &str, name: &str) -> bool {
        match self {
            Api::ChatGpt | Api::OpenAi => true,
            Api::Anthropic => anthropic::can_name(namespace, name),
        }
    }

    /// The window of a model cielR has none for, 0 for no limit of the route's own.
    pub fn unknown_window(self) -> u64 {
        match self {
            Api::ChatGpt => 0,
            Api::OpenAi => catalog::OPENAI_STANDARD_PRICE_WINDOW,
            Api::Anthropic => catalog::ANTHROPIC_WINDOW,
        }
    }

    /// How often in a row an answer is asked for again after the provider may have worked on it. A
    /// key pays for each.
    fn resends(self) -> u32 {
        match self {
            Api::ChatGpt => limits::MODEL_RETRIES,
            Api::OpenAi | Api::Anthropic => limits::MODEL_PAID_RESENDS,
        }
    }
}

/// A failed model request, in the shape of the contract's error data ("ACP: errors").
#[derive(Debug, Clone, PartialEq)]
pub struct ModelError {
    pub class: ErrorClass,
    /// One sentence, with the provider's request id when the provider answered.
    pub message: String,
    /// Whether the user can expect the same prompt to work later.
    pub retryable: bool,
    /// ISO 8601. Only for `usage_limit`, and only when the provider gave one.
    pub reset_at: Option<String>,
    /// The provider's error code, such as `subscription_sharing_user_not_eligible`, which the
    /// engine turns into the eligibility question to Ash.
    pub code: Option<String>,
    /// The provider's `error.param`: the request field it rejected, such as the one a
    /// `subscription_sharing_unsupported_capability` names.
    pub param: Option<String>,
    /// No attempt of the request got a response stream: no answer, an HTTP error answer, or no
    /// token to send. The provider then never got the prompt, which the contract's `kept` rule
    /// reads. A timeout waiting for the answer counts as no answer.
    pub before_stream: bool,
    /// The provider never had the whole request of any attempt, so it did no work. Holds why the
    /// last one did not get out.
    pub unsent: Option<Unsent>,
    /// The last attempt ran for over `MODEL_LONG_ATTEMPT`.
    pub long: bool,
}

/// Why a request did not get out whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsent {
    /// Its own content: an image file or a part of the session log cannot be read.
    Content,
    /// The way to the provider: the connection, the proxy or the sign-in.
    Way,
}

impl ModelError {
    /// An error with no reset time, no provider code or param, and the last 3 unset.
    pub fn new(class: ErrorClass, retryable: bool, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            retryable,
            reset_at: None,
            code: None,
            param: None,
            before_stream: false,
            unsent: None,
            long: false,
        }
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Token counts of one model request. Input and output are kept apart from their cached and
/// reasoning parts, so the engine can sum them into the contract's `usage`.
#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct Usage {
    /// Input tokens the cache did not cover.
    pub uncached_input: u64,
    pub cached_input: u64,
    /// Output tokens, reasoning included.
    pub output: u64,
    pub reasoning: u64,
}

impl Add for Usage {
    type Output = Usage;

    fn add(self, other: Usage) -> Usage {
        Usage {
            uncached_input: self.uncached_input + other.uncached_input,
            cached_input: self.cached_input + other.cached_input,
            output: self.output + other.output,
            reasoning: self.reasoning + other.reasoning,
        }
    }
}

impl Usage {
    /// What `self` counts beyond `other`.
    pub fn beyond(self, other: Usage) -> Usage {
        Usage {
            uncached_input: self.uncached_input.saturating_sub(other.uncached_input),
            cached_input: self.cached_input.saturating_sub(other.cached_input),
            output: self.output.saturating_sub(other.output),
            reasoning: self.reasoning.saturating_sub(other.reasoning),
        }
    }
}
