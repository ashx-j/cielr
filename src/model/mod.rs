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
use std::ops::Add;

use serde::{Deserialize, Serialize};

use crate::acp::ErrorClass;

mod anthropic;
pub mod catalog;
pub mod responses;
mod responses_ws;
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

    /// The command that signs this route in again, such as `cielr login chatgpt`. `auth`
    /// errors name it.
    fn login_command(&self) -> &str;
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
