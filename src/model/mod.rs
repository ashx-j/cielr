//! Model provider clients for the native engine. See `reference/native-routes.md`.
//!
//! `responses` is the client the engine drives, and the OpenAI Responses API of routes `chatgpt`
//! and `openai`. `anthropic` is how the same client speaks the Messages API on route `anthropic`.
//! The client asks a `Credentials` for its token, so the sign-in code in `auth/` plugs in without
//! the client knowing where tokens live.
#![expect(
    dead_code,
    reason = "the ACP layer (phase 2) and the routes of phase 5 use the rest"
)]

use std::fmt;
use std::ops::Add;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use reqwest::RequestBuilder;
use reqwest::header::HeaderValue;

use crate::acp::ErrorClass;
use crate::limits;
use crate::status::Route;

pub mod anthropic;
pub mod catalog;
pub mod responses;
mod responses_ws;
pub mod schema;
pub mod sse;
#[cfg(test)]
pub mod testkit;

/// Where a model client gets its bearer token. `auth/` implements it per route; tests use a
/// fake.
///
/// The client calls `token` before each request. After a 401 it calls `refresh` with the token
/// that failed, at most once per request, and never twice at once in one process: concurrent
/// 401s wait for the first refresh and reuse its token (`responses::Client::send`). Across
/// processes the implementation guards the refresh itself, under its file lock.
pub trait Credentials {
    /// The token to send now. An implementation refreshes first when the token expires within
    /// 60 s. Fails with class `auth` when the route or the thread's registration is signed out.
    async fn token(&self) -> Result<String, ModelError>;

    /// Reads the sign-in file for `token_of`, so the request after other file work saves a trip to
    /// the blocking pool. `None` where that is not worth it.
    fn stored(&self) -> Option<ReadStored> {
        None
    }

    /// What `token` gives when the sign-in file holds `stored`.
    async fn token_of(&self, stored: Stored) -> Result<String, ModelError> {
        Ok(stored.token)
    }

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

/// Blocks. `None` when the file holds no token to send, which `Credentials::token` explains.
pub type ReadStored = Box<dyn FnOnce() -> Option<Stored> + Send>;

/// A token as the sign-in file holds it.
pub struct Stored {
    pub token: String,
    /// In Unix seconds.
    pub expires_at: u64,
    pub read_at: Instant,
}

impl Stored {
    fn is_fresh(&self) -> bool {
        self.read_at.elapsed() < limits::STORED_SIGN_IN_MAX_AGE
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
    pub fn url(self) -> &'static str {
        match self {
            Api::ChatGpt | Api::OpenAi => responses::URL,
            Api::Anthropic => anthropic::URL,
        }
    }

    /// Adds the headers every request to the API carries, `token` among them.
    fn sign(self, request: RequestBuilder, token: &str) -> RequestBuilder {
        match self {
            Api::ChatGpt | Api::OpenAi => request.bearer_auth(token),
            Api::Anthropic => {
                let request = request.header("anthropic-version", anthropic::VERSION);
                match HeaderValue::from_str(token) {
                    Ok(mut key) => {
                        key.set_sensitive(true);
                        request.header("x-api-key", key)
                    }
                    // Fails the request before it is sent.
                    Err(_) => request.header("x-api-key", token),
                }
            }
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

    /// How often one request is sent again after the provider may have worked on it. A key pays
    /// for both.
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
}

impl ModelError {
    /// An error with no reset time, no provider code or param, and `before_stream` false.
    pub fn new(class: ErrorClass, retryable: bool, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            retryable,
            reset_at: None,
            code: None,
            param: None,
            before_stream: false,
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
