//! A key route's status: whether it has a key, then its model list. `signed_out` without a key or
//! with one the provider refuses, else `ready`. It has no `usageLimits`: a key has no plan.

use std::path::Path;

use super::{Built, Sources, State};
use crate::acp::ErrorClass;
use crate::auth::key::{ApiKey, KeyRoute};
use crate::auth::store::Store;
use crate::model::catalog;
use crate::model::responses::http_client;

pub(super) async fn build(
    home: &Path,
    route: KeyRoute,
    sources: &Sources,
) -> Result<Built, String> {
    let http = http_client().map_err(|error| error.to_string())?;
    let key = ApiKey::of_process(route, Store::new(home));
    match catalog::fetch(&http, sources.key_models(route), &key, route.api()).await {
        Ok(models) => Ok(Built {
            plan: None,
            claude_version: None,
            state: State::Ready,
            detail: String::new(),
            models: Some(models),
            usage_limits: None,
        }),
        Err(error) if error.class == ErrorClass::Auth => {
            Ok(Built::not_ready(State::SignedOut, error.message, None))
        }
        Err(error) => Err(error.message),
    }
}
