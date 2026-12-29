//! The ChatGPT route's status: its sign-in from `auth.json`, then its model list.
//!
//! - No current account, or one whose tokens are gone: `signed_out`, with the `auth` message
//!   that names `cielr login chatgpt`.
//! - Signed in without plan use (`chatgpt.tokens.use.direct`), or an account OpenAI does not
//!   serve on this route: `unavailable`, with a detail that says which.
//! - Otherwise `ready` with the models of `GET /v1/models`.
//!
//! `usageLimits` has no windows, because OpenAI documents no usage reading for the plan route,
//! and links to the plan's own usage page.

use std::cell::OnceCell;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Built, ExternalUsage, Sources, State, UsageLimits};
use crate::acp::ErrorClass;
use crate::auth::chatgpt::{ChatGpt, has_plan_use};
use crate::auth::store::{Registration, Store};
use crate::model::Api;
use crate::model::catalog;
use crate::model::responses::{NOT_ELIGIBLE_CODE, USAGE_URL, http_client, iso_8601};

/// The ChatGPT route's state and models, from the store in `home` and `sources`. `sign_in` is the
/// one of a process that serves the route, or gets the one this asks with.
pub(super) async fn build(
    home: &Path,
    sources: &Sources,
    sign_in: &OnceCell<ChatGpt>,
    deadline: tokio::time::Instant,
) -> Result<Built, String> {
    let checked_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let usage_limits = Some(UsageLimits {
        checked_at: iso_8601(checked_at as i64),
        windows: Vec::new(),
        external_usage: Some(ExternalUsage {
            label: "Manage usage".to_owned(),
            url: USAGE_URL.to_owned(),
        }),
    });
    let not_ready = |state, detail| Ok(Built::not_ready(state, detail, usage_limits.clone()));

    let store = Store::new(home);
    let http = http_client().map_err(|error| error.to_string())?;
    let chatgpt = sign_in.get_or_init(|| {
        ChatGpt::new(store.clone(), http.clone(), sources.oauth.clone())
            .for_status(deadline, sources.oauth_timeout)
    });
    let id = match chatgpt.current_registration().await {
        Ok(id) => id,
        Err(error) if error.class == ErrorClass::Auth => {
            return not_ready(State::SignedOut, error.message);
        }
        Err(error) => return Err(error.message),
    };
    let credentials = chatgpt.credentials(id);
    match catalog::fetch(&http, &sources.chatgpt_models, &credentials, Api::ChatGpt).await {
        Ok(models) => Ok(Built {
            state: State::Ready,
            detail: String::new(),
            plan: None,
            claude_version: None,
            models: Some(models),
            usage_limits,
        }),
        Err(error) if error.code.as_deref() == Some(NOT_ELIGIBLE_CODE) => {
            let account = registration(&store, id).map_or_else(
                || "this account".to_owned(),
                |registration| registration.account(),
            );
            let detail = format!(
                "OpenAI does not offer ChatGPT plan use to {account} ({NOT_ELIGIBLE_CODE})."
            );
            not_ready(State::Unavailable, detail)
        }
        // The store is read after the failure, because a token refresh can change the scopes.
        Err(error)
            if error.class == ErrorClass::Auth
                && registration(&store, id).is_some_and(|registration| {
                    registration.tokens.is_some() && !has_plan_use(&registration)
                }) =>
        {
            not_ready(State::Unavailable, error.message)
        }
        Err(error) if error.class == ErrorClass::Auth => not_ready(State::SignedOut, error.message),
        Err(error) => Err(error.message),
    }
}

/// Registration `id` as `auth.json` holds it now.
fn registration(store: &Store, id: u32) -> Option<Registration> {
    let route = store.read().ok()?.chatgpt?;
    route.registration(id).cloned()
}
