//! The sign-in of the route a process serves, whichever way that route signs in.

use super::chatgpt::{ChatGpt, Endpoints, HeaderCredentials};
use super::key::{ApiKey, KeyRoute};
use super::store::Store;
use crate::http;
use crate::model::{Api, Credentials, ModelError, ReadStored, ReadyCheck, Stored};

/// Cheap to clone.
#[derive(Clone)]
pub enum SignIn {
    ChatGpt(ChatGpt),
    Key(ApiKey),
}

impl SignIn {
    pub fn of(api: Api, store: Store, http: http::Client) -> SignIn {
        let route = match api {
            Api::ChatGpt => {
                return SignIn::ChatGpt(ChatGpt::new(store, http, Endpoints::of_build()));
            }
            Api::OpenAi => KeyRoute::OpenAi,
            Api::Anthropic => KeyRoute::Anthropic,
        };
        SignIn::Key(ApiKey::of_process(route, store))
    }

    /// The registration a new thread is made under, `None` on a key route. Fails with class
    /// `auth` when the route is signed out.
    pub async fn registration(&self) -> Result<Option<String>, ModelError> {
        match self {
            SignIn::ChatGpt(chatgpt) => {
                let id = chatgpt.current_registration().await?;
                Ok(Some(id.to_string()))
            }
            SignIn::Key(key) => key.token().await.map(|_| None),
        }
    }

    /// `registration`, or `None` when that fails. A key route has none, so it reads no file there.
    /// Else it reads 1 and blocks.
    pub fn current(&self) -> Option<String> {
        match self {
            SignIn::ChatGpt(chatgpt) => {
                let file = chatgpt.store().read().ok()?;
                file.chatgpt?.current.map(|id| id.to_string())
            }
            SignIn::Key(_) => None,
        }
    }

    /// The credentials of a thread made under `registration`.
    pub fn credentials(&self, registration: Option<&str>) -> RouteCredentials {
        match self {
            SignIn::ChatGpt(chatgpt) => {
                RouteCredentials::ChatGpt(HeaderCredentials::of(chatgpt, registration))
            }
            SignIn::Key(key) => RouteCredentials::Key(key.clone()),
        }
    }

    /// Waits for the token refreshes that run (`ChatGpt::finish_refreshes`).
    pub async fn finish_refreshes(&self) {
        if let SignIn::ChatGpt(chatgpt) = self {
            chatgpt.finish_refreshes().await;
        }
    }
}

/// The credentials of one thread.
pub enum RouteCredentials {
    ChatGpt(HeaderCredentials),
    Key(ApiKey),
}

impl Credentials for RouteCredentials {
    async fn token(&self) -> Result<String, ModelError> {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.token().await,
            RouteCredentials::Key(key) => key.token().await,
        }
    }

    fn stored(&self) -> Option<ReadStored> {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.stored(),
            RouteCredentials::Key(key) => key.stored(),
        }
    }

    async fn token_of(&self, stored: Stored) -> Result<String, ModelError> {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.token_of(stored).await,
            RouteCredentials::Key(key) => key.token_of(stored).await,
        }
    }

    fn ready_check(&self) -> ReadyCheck {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.ready_check(),
            RouteCredentials::Key(key) => key.ready_check(),
        }
    }

    async fn refresh(&self, failed: &str) -> Result<String, ModelError> {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.refresh(failed).await,
            RouteCredentials::Key(key) => key.refresh(failed).await,
        }
    }

    fn renews(&self) -> bool {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.renews(),
            RouteCredentials::Key(key) => key.renews(),
        }
    }

    fn remedy(&self) -> &str {
        match self {
            RouteCredentials::ChatGpt(credentials) => credentials.remedy(),
            RouteCredentials::Key(key) => key.remedy(),
        }
    }
}
