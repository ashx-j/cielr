//! The sign-in of a key route: an API key from the route's environment variable, or the one
//! `cielr login <route>` saved in `auth.json`.
//!
//! The variable goes first, as in the providers' own tools. The saved key is read again before
//! each request, so a new one reaches the threads that are already running.

use std::io;

use super::chatgpt::blocking;
use super::store::{AuthFile, KeyEntry, Secret, Store};
use crate::acp::ErrorClass;
use crate::identity;
use crate::limits::API_KEY_MAX_BYTES;
use crate::model::{Api, Credentials, ModelError, ReadStored, Stored};

/// A route that signs in with an API key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRoute {
    OpenAi,
    Anthropic,
}

impl KeyRoute {
    pub fn parse(id: &str) -> Option<KeyRoute> {
        [KeyRoute::OpenAi, KeyRoute::Anthropic]
            .into_iter()
            .find(|route| route.id() == id)
    }

    /// The route's id in the contract.
    pub fn id(self) -> &'static str {
        match self {
            KeyRoute::OpenAi => "openai",
            KeyRoute::Anthropic => "anthropic",
        }
    }

    /// Who issues the key.
    pub fn provider(self) -> &'static str {
        self.api().provider()
    }

    /// The variable that supplies the key. `proc::secret_env` keeps it from children.
    pub fn variable(self) -> &'static str {
        match self {
            KeyRoute::OpenAi => "OPENAI_API_KEY",
            KeyRoute::Anthropic => "ANTHROPIC_API_KEY",
        }
    }

    fn environment_key(self) -> Option<Secret> {
        // A test reads it only as a child that another test gave a fake server and this variable.
        #[cfg(test)]
        std::env::var_os(crate::identity::TEST_RESPONSES_URL_ENV)?;
        // Lossy, so a value that is not UTF-8 fails as a key and not as an unset variable.
        let value = std::env::var_os(self.variable())?;
        let key = value.to_string_lossy();
        (!key.trim().is_empty()).then(|| Secret::new(key.trim()))
    }

    pub fn api(self) -> Api {
        match self {
            KeyRoute::OpenAi => Api::OpenAi,
            KeyRoute::Anthropic => Api::Anthropic,
        }
    }

    pub fn login_command(self) -> String {
        identity::terminal_command(&format!("login {}", self.id()))
    }

    fn entry(self, file: &mut AuthFile) -> &mut Option<KeyEntry> {
        match self {
            KeyRoute::OpenAi => &mut file.openai,
            KeyRoute::Anthropic => &mut file.anthropic,
        }
    }
}

/// The key of one key route. Cheap to clone.
#[derive(Clone)]
pub struct ApiKey {
    route: KeyRoute,
    store: Store,
    /// Used in place of the saved key.
    given: Option<Secret>,
    /// What to do when the provider refuses the key.
    remedy: String,
}

impl ApiKey {
    /// The key a process uses: the variable's, or the saved one.
    pub fn of_process(route: KeyRoute, store: Store) -> ApiKey {
        let given = route.environment_key();
        let remedy = match given {
            Some(_) => format!("check the key in {}", route.variable()),
            None => format!("run `{}`", route.login_command()),
        };
        ApiKey {
            route,
            store,
            given,
            remedy,
        }
    }

    /// `key` before it is saved.
    pub fn unsaved(route: KeyRoute, store: Store, key: Secret) -> ApiKey {
        ApiKey {
            route,
            store,
            given: Some(key),
            remedy: "nothing was saved".to_owned(),
        }
    }

    /// Whether the variable supplies the key.
    pub fn is_from_environment(&self) -> bool {
        self.given.is_some()
    }

    /// Saves `key` for later processes, in place of the one before.
    pub fn save(route: KeyRoute, store: &Store, key: Secret) -> io::Result<()> {
        let locked = store.lock()?;
        let mut file = locked.read()?;
        *route.entry(&mut file) = Some(KeyEntry { key });
        locked.write(&file)
    }

    /// Deletes the saved key. Returns whether there was one.
    pub fn delete(route: KeyRoute, store: &Store) -> io::Result<bool> {
        let locked = store.lock()?;
        let mut file = locked.read()?;
        let deleted = route.entry(&mut file).take().is_some();
        if deleted {
            locked.write(&file)?;
        }
        Ok(deleted)
    }

    /// The key to send: the one the process was given, or the one saved in `file`.
    fn usable(&self, file: Option<AuthFile>) -> Result<String, ModelError> {
        let provider = self.route.provider();
        let auth_error = |message| ModelError::new(ErrorClass::Auth, false, message);
        let saved = file.and_then(|mut file| self.route.entry(&mut file).take());
        let key = self.given.clone().or(saved.map(|entry| entry.key));
        let key = key.ok_or_else(|| {
            auth_error(format!(
                "There is no {provider} API key; run `{}` or set {}",
                self.route.login_command(),
                self.route.variable()
            ))
        })?;
        match problem(key.expose()) {
            None => Ok(key.expose().to_owned()),
            Some(problem) => Err(auth_error(format!(
                "The {provider} API key {problem}, so {}.",
                self.remedy
            ))),
        }
    }
}

impl Credentials for ApiKey {
    async fn token(&self) -> Result<String, ModelError> {
        let file = match self.given {
            Some(_) => None,
            None => {
                let store = self.store.clone();
                Some(blocking(move || store.read()).await?)
            }
        };
        self.usable(file)
    }

    fn stored(&self) -> ReadStored {
        let key = self.clone();
        Box::new(move || {
            let file = match key.given {
                Some(_) => None,
                None => key.store.read().ok(),
            };
            key.usable(file).ok().map(Stored::new)
        })
    }

    async fn refresh(&self, _failed: &str) -> Result<String, ModelError> {
        self.token().await
    }

    fn renews(&self) -> bool {
        false
    }

    fn remedy(&self) -> &str {
        &self.remedy
    }
}

/// Why `key` cannot be an API key, without repeating any of it.
pub fn problem(key: &str) -> Option<&'static str> {
    if key.is_empty() {
        Some("is empty")
    } else if key.len() > API_KEY_MAX_BYTES {
        Some("is too long")
    } else if !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        Some("holds a character no key has, such as a space or a line break")
    } else {
        None
    }
}
