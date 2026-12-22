//! Model provider clients for the native engine. See `reference/native-routes.md`.
//!
//! `responses` is the OpenAI Responses client the engine drives on routes `chatgpt` and
//! `openai`. It asks a `Credentials` for its token, so the sign-in code in `auth/` plugs in
//! without the client knowing where tokens live.
#![expect(
    dead_code,
    reason = "the ACP layer (phase 2) and the routes of phase 5 use the rest"
)]

use std::fmt;

use crate::acp::ErrorClass;
use crate::limits;
use crate::status::Route;

mod anthropic;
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

/// A provider API as one route uses it. The routes on the Responses API share its encoder,
/// decoder and client, and differ in what this says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    /// The documented ChatGPT plan route.
    ChatGpt,
    /// The OpenAI key route.
    OpenAi,
}

/// A request field that only some routes take. The plan route refuses the whole request over a
/// field it does not know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    PromptCacheOptions,
}

impl Api {
    /// The API of the route with id `route`. `None` on a route cielR does not call itself.
    pub fn parse(route: &str) -> Option<Api> {
        [Api::ChatGpt, Api::OpenAi]
            .into_iter()
            .find(|api| api.route().id() == route)
    }

    pub fn route(self) -> Route {
        match self {
            Api::ChatGpt => Route::ChatGpt,
            Api::OpenAi => Route::OpenAi,
        }
    }

    /// The fields the route takes beyond those every Responses route does.
    fn fields(self) -> &'static [Field] {
        match self {
            Api::ChatGpt => &[],
            Api::OpenAi => &[Field::PromptCacheOptions],
        }
    }

    pub fn takes(self, field: Field) -> bool {
        self.fields().contains(&field)
    }

    /// How often one request is sent again after the provider may have worked on it. A key pays
    /// for both.
    fn resends(self) -> u32 {
        match self {
            Api::ChatGpt => limits::MODEL_RETRIES,
            Api::OpenAi => limits::MODEL_PAID_RESENDS,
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens the cache did not cover.
    pub uncached_input: u64,
    pub cached_input: u64,
    /// Output tokens, reasoning included.
    pub output: u64,
    pub reasoning: u64,
}
