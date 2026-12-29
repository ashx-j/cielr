//! ChatGPT sign-in and token refresh on the documented route, OpenAI's "Sign in with ChatGPT"
//! with plan use. See "Documented route" in `reference/native-routes.md`.
//!
//! The engine uses 2 calls: `ChatGpt::current_registration` when it makes a thread, which the
//! session log records, and `ChatGpt::credentials` with that id, whose `ThreadCredentials`
//! hands the Responses client its tokens. Before the process exits it awaits
//! `ChatGpt::finish_refreshes`.
//!
//! `cielr login chatgpt` (`auth::login`) signs in with `begin`, `SignIn::callback`, `finish`
//! and `save`. Only `save` takes the store's lock, so a sign-in that waits minutes for the
//! browser never holds up a refresh in another process.

use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;

use super::jwt::{self, Expected, IdClaims};
use super::store::{AuthFile, ChatGptRoute, Registration, Secret, Store, Tokens};
use crate::acp::ErrorClass;
use crate::http::{self, BadUrl, Request, Url};
use crate::identity;
use crate::limits;
use crate::model::{Credentials, ModelError, ReadStored, Stored};
use crate::tasks;

/// The API the tokens are for, sent as `resource` on every authorize and token request.
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The scope that allows plan use. A sign-in without it is kept, but cannot send prompts.
const DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
/// The client id of a first sign-in. OpenAI answers it with the client id it issues.
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const CALLBACK_PATH: &str = "/auth/callback";
/// The callback's usual port. A sign-in that finds it taken uses another.
pub const CALLBACK_PORT: u16 = 1455;
/// Refresh errors after which the sign-in is gone.
const SIGN_IN_GONE: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// Where OpenAI's sign-in server lives. Tests point it at a fake.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub authorize: String,
    pub token: String,
    /// The OpenID discovery document, which names the issuer, the keys and the revocation
    /// endpoint.
    pub discovery: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            authorize: "https://auth.openai.com/api/accounts/authorize".into(),
            token: "https://auth.openai.com/api/accounts/oauth/token".into(),
            discovery: "https://auth.openai.com/.well-known/openid-configuration".into(),
        }
    }
}

/// The command that signs the route in again, which `auth` errors name.
pub fn login_command() -> String {
    identity::terminal_command("login chatgpt")
}

fn remedy() -> String {
    format!("run `{}`", login_command())
}

/// The ChatGPT route's sign-ins in one cielR home. Cheap to clone.
#[derive(Clone)]
pub struct ChatGpt {
    store: Store,
    http: http::Client,
    endpoints: Endpoints,
    /// Each running refresh holds a read guard, so `finish_refreshes` can wait for them all.
    refreshes: Arc<tokio::sync::RwLock<()>>,
    status_deadline: Option<tokio::time::Instant>,
    request_timeout: Duration,
}

impl ChatGpt {
    /// `http` is the process's one client (`model::responses::http_client`).
    pub fn new(store: Store, http: http::Client, endpoints: Endpoints) -> Self {
        Self {
            store,
            http,
            endpoints,
            refreshes: Arc::default(),
            status_deadline: None,
            request_timeout: limits::OAUTH_REQUEST_TIMEOUT,
        }
    }

    pub fn for_status(mut self, deadline: tokio::time::Instant, request_timeout: Duration) -> Self {
        self.status_deadline = Some(deadline);
        self.request_timeout = request_timeout;
        self
    }

    /// Waits until no token refresh runs, at most `limits::REFRESH_WAIT_AT_EXIT`. A process
    /// awaits it before it exits, because a refresh stopped between OpenAI's rotation of the
    /// refresh token and the write would lose the new token after spending the old one.
    pub async fn finish_refreshes(&self) {
        let all_done = self.refreshes.write();
        let _ = tokio::time::timeout(limits::REFRESH_WAIT_AT_EXIT, all_done).await;
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The registration a new thread is made under. Fails with class `auth` when no account
    /// is current.
    pub async fn current_registration(&self) -> Result<u32, ModelError> {
        let file = self.read().await?;
        file.chatgpt.and_then(|route| route.current).ok_or_else(|| {
            auth_error(format!(
                "ChatGPT is not signed in; run `{}`",
                login_command()
            ))
        })
    }

    /// The credentials of a thread made under `registration`. They keep that account also
    /// after another one was made current.
    pub fn credentials(&self, registration: u32) -> ThreadCredentials {
        ThreadCredentials {
            chatgpt: self.clone(),
            registration,
            remedy: remedy(),
        }
    }

    async fn read(&self) -> Result<AuthFile, ModelError> {
        let store = self.store.clone();
        blocking(move || store.read()).await
    }

    /// A fresh token for `id`, after `seen` expired or (`after_401`) got a 401. Under the
    /// lock, the file is read again: a token other than `seen` means another process already
    /// refreshed, and that token is used without a request.
    ///
    /// The refresh runs on a task of its own, so it finishes and saves even when the caller is
    /// dropped (Ciel cancels a prompt). Dropped between OpenAI's rotation of the refresh token
    /// and the write, it would lose the new token after spending the old one. The task holds a
    /// guard of `refreshes` until it ends, which `finish_refreshes` waits for.
    async fn refresh(&self, id: u32, seen: &str, after_401: bool) -> Result<String, ModelError> {
        let started = SystemTime::now();
        let store = self.store.clone();
        let lock = blocking(move || store.lock_file()).await?;
        // Waiting must leave a worker free for the holder's write. No token is at risk yet.
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(limits::AUTH_LOCK_POLL).await;
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(store_error(error)),
            }
        }
        let (chatgpt, seen) = (self.clone(), seen.to_owned());
        let running = self.refreshes.clone().read_owned().await;
        tasks::spawn(async move {
            let _running = running;
            chatgpt
                .refresh_now(id, &seen, after_401, started, lock)
                .await
        })
        .await
        .map_err(|error| {
            ModelError::new(
                ErrorClass::Internal,
                false,
                format!("Refreshing the ChatGPT sign-in stopped: {error}"),
            )
        })?
    }

    /// Once the lock is ours, a cancelled caller must let the exchange and write finish.
    async fn refresh_now(
        &self,
        id: u32,
        seen: &str,
        after_401: bool,
        started: SystemTime,
        lock: std::fs::File,
    ) -> Result<String, ModelError> {
        let store = self.store.clone();
        let (mut locked, mut file, before) = blocking(move || store.for_refresh(lock)).await?;
        let route = file.chatgpt.as_mut().ok_or_else(not_signed_in)?;
        let current = route.current;
        let registration = route.registration_mut(id).ok_or_else(not_signed_in)?;
        let tokens = signed_in(registration, current)?;
        if !has_plan_use(registration) {
            return Err(plan_use_off(registration));
        }
        if tokens.access_token.expose() != seen {
            return Ok(tokens.access_token.expose().to_owned());
        }
        if tokens
            .earliest_refresh_at
            .is_some_and(|earliest| now() < earliest)
        {
            if after_401 {
                return Err(auth_error(format!(
                    "OpenAI rejected the token of {} before it may be refreshed; run `{}`",
                    registration.account(),
                    login_command()
                )));
            }
            return Ok(tokens.access_token.expose().to_owned());
        }
        let Some(refresh_token) = tokens.refresh_token.clone() else {
            return Err(gone(registration, current));
        };
        if let Some(detail) = locked.rejection(registration, started) {
            return Err(invalid_client(registration, detail));
        }
        if self.status_deadline.is_some_and(|deadline| {
            let now = tokio::time::Instant::now();
            now >= deadline
                || now + self.request_timeout + limits::AUTH_RENAME_RETRY
                    > deadline + limits::STATUS_TOKEN_SAVE_WAIT
        }) {
            return Err(connection_error(
                "too little time remains to refresh the token before status exits",
            ));
        }

        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", registration.client_id.as_str()),
            ("refresh_token", refresh_token.expose()),
            ("resource", RESOURCE),
        ];
        let answer = self.post_form(&self.endpoints.token, &form).await;
        let result = match answer {
            Ok((200, json)) => match TokenAnswer::parse(&json, now()) {
                Ok(answer) => {
                    let mut tokens = answer.tokens;
                    // An answer without a new refresh token leaves the old one in use.
                    tokens.refresh_token = tokens.refresh_token.or(Some(refresh_token));
                    let access = tokens.access_token.expose().to_owned();
                    registration.tokens = Some(tokens);
                    if let Some(scopes) = answer.scopes {
                        registration.scopes = scopes;
                    }
                    if has_plan_use(registration) {
                        Ok(access)
                    } else {
                        Err(plan_use_off(registration))
                    }
                }
                Err(error) => return Err(connection_error(&error)),
            },
            Ok((status, json)) => {
                let code = json["error"].as_str().unwrap_or_default().to_owned();
                if SIGN_IN_GONE.contains(&code.as_str()) {
                    registration.tokens = None;
                    Err(ModelError {
                        code: Some(code),
                        ..gone(registration, current)
                    })
                } else if code == "invalid_client" {
                    let detail = provider_message(&json);
                    let error = invalid_client(registration, &detail);
                    let rejected = registration.clone();
                    let _ = blocking(move || locked.reject(&rejected, detail)).await;
                    return Err(error);
                } else {
                    let what = if code.is_empty() {
                        format!("HTTP {status}")
                    } else {
                        provider_words(&code)
                    };
                    return Err(connection_error(&format!(
                        "the token refresh failed with {what}"
                    )));
                }
            }
            Err(error) => return Err(connection_error(&error)),
        };
        blocking(move || locked.rotate(before, &file)).await?;
        result
    }

    /// Starts a sign-in whose callback goes to `127.0.0.1:<port>`. It renews the current
    /// account, or with `new_account` (or when none is saved) signs in a new one. Makes and
    /// saves the machine's host id first if it has none.
    pub fn begin(&self, port: u16, new_account: bool) -> io::Result<SignIn> {
        let route = match self.store.read()?.chatgpt {
            Some(route) => route,
            None => {
                let locked = self.store.lock()?;
                let mut file = locked.read()?;
                if file.chatgpt.is_none() {
                    file.chatgpt = Some(ChatGptRoute {
                        host_id: new_host_id()?,
                        current: None,
                        registrations: Vec::new(),
                    });
                    locked.write(&file)?;
                }
                file.chatgpt.expect("set above")
            }
        };
        let renewed = route
            .current
            .and_then(|id| route.registration(id))
            .filter(|_| !new_account);
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
        let (state, nonce, verifier) = (random(16)?, random(16)?, random(32)?);
        let challenge = URL_SAFE_NO_PAD.encode(ring::digest::digest(
            &ring::digest::SHA256,
            verifier.as_bytes(),
        ));

        let mut query = form_urlencoded::Serializer::new(String::new());
        match renewed {
            Some(registration) => {
                query.append_pair("client_id", &registration.client_id);
                if let Some(id_token) = &registration.id_token {
                    query.append_pair("id_token_hint", id_token.expose());
                }
                // An account that refused plan use before is asked again.
                if !registration.scopes.is_empty() && !has_plan_use(registration) {
                    query.append_pair("prompt", "consent");
                }
            }
            None => {
                query.append_pair("client_id", DYNAMIC_CLIENT);
                query.append_pair("agent_name_hint", identity::DISPLAY_NAME);
            }
        }
        query
            .append_pair("ext_agent_host_id", &route.host_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("scope", SCOPES)
            .append_pair("resource", RESOURCE)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(SignIn {
            url: format!("{}?{}", self.endpoints.authorize, query.finish()),
            port,
            redirect_uri,
            state,
            nonce,
            verifier: Secret::new(verifier),
            host_id: route.host_id.clone(),
            target: match renewed {
                Some(registration) => Target::Renew {
                    id: registration.id,
                    client_id: registration.client_id.clone(),
                    account: registration.account(),
                },
                None => Target::New,
            },
        })
    }

    /// Exchanges the callback's code for tokens and checks the ID token. Saves nothing: a
    /// failure here, `invalid_grant` included, leaves `auth.json` as it was.
    pub async fn finish(&self, sign_in: &SignIn, callback: Callback) -> Result<Granted, String> {
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", callback.client_id.as_str()),
            ("code", callback.code.expose()),
            ("code_verifier", sign_in.verifier.expose()),
            ("redirect_uri", sign_in.redirect_uri.as_str()),
            ("resource", RESOURCE),
        ];
        let json = match self.post_form(&self.endpoints.token, &form).await? {
            (200, json) => json,
            (status, json) => {
                return Err(match json["error"].as_str() {
                    Some("invalid_grant") => {
                        "OpenAI refused the sign-in code (invalid_grant), so nothing was saved. Sign in again.".into()
                    }
                    Some(code) => format!(
                        "The sign-in failed ({}), so nothing was saved.",
                        provider_words(code)
                    ),
                    None => format!("The sign-in failed (HTTP {status}), so nothing was saved."),
                });
            }
        };
        let answer = TokenAnswer::parse(&json, now())?;
        let id_token = answer
            .id_token
            .ok_or("OpenAI sent no ID token, so nothing was saved.")?;
        let discovery = self.get_json(&self.endpoints.discovery).await?;
        let (Some(issuer), Some(jwks_uri)) =
            (discovery["issuer"].as_str(), discovery["jwks_uri"].as_str())
        else {
            return Err("OpenAI's discovery document names no issuer or keys.".into());
        };
        let jwks = self.get_json(jwks_uri).await?;
        let expected = Expected {
            issuer,
            client_id: &callback.client_id,
            nonce: &sign_in.nonce,
            now: now(),
        };
        let claims =
            jwt::verify_id_token(id_token.expose(), &jwks, &expected).map_err(|error| {
                format!("The sign-in failed because {error}, so nothing was saved.")
            })?;
        Ok(Granted {
            client_id: callback.client_id,
            claims,
            id_token,
            tokens: answer.tokens,
            // An answer without `scope` granted what was asked (RFC 6749, section 5.1).
            scopes: answer
                .scopes
                .unwrap_or_else(|| SCOPES.split(' ').map(str::to_owned).collect()),
        })
    }

    /// Whether saving `granted` adds a registration next to saved ones, which the user
    /// confirms first. Reads without the lock, so the question never holds it.
    pub fn is_new_account(&self, sign_in: &SignIn, granted: &Granted) -> io::Result<bool> {
        if !matches!(sign_in.target, Target::New) {
            return Ok(false);
        }
        let file = self.store.read()?;
        let registrations = file.chatgpt.map(|r| r.registrations).unwrap_or_default();
        Ok(!registrations.is_empty()
            && registrations
                .iter()
                .all(|r| r.client_id != granted.client_id))
    }

    /// Saves a finished sign-in under the lock, into the file as it is now, so a refresh or
    /// sign-in that ran meanwhile keeps what it wrote. Registrations match on the issued
    /// client id, which OpenAI binds to a user and a workspace: the same user in another
    /// workspace gets another client id and so another registration. A renewal must sign in
    /// the registration's own subject. A new sign-in whose client id is saved renews that
    /// registration, else adds one. Either way it becomes current.
    pub fn save(&self, sign_in: &SignIn, granted: Granted) -> Result<Saved, String> {
        let locked = self.store.lock().map_err(|e| e.to_string())?;
        let mut file = locked.read().map_err(|e| e.to_string())?;
        let route = file.chatgpt.get_or_insert_with(|| ChatGptRoute {
            host_id: sign_in.host_id.clone(),
            current: None,
            registrations: Vec::new(),
        });
        let other_account = |account: &str| {
            let signed_in = granted.claims.email.as_deref().unwrap_or("another account");
            format!(
                "The browser signed in as {signed_in}, not {account}, so nothing was saved. To add that account, run `{} --add`.",
                login_command()
            )
        };
        let same_client = route
            .registrations
            .iter()
            .find(|r| r.client_id == granted.client_id);
        if let Some(saved) = same_client
            && saved.subject != granted.claims.subject
        {
            return Err(other_account(&saved.account()));
        }
        let (id, renewed) = match &sign_in.target {
            Target::Renew { id, account, .. } => {
                if same_client.map(|r| r.id) != Some(*id) {
                    return Err(other_account(account));
                }
                (*id, true)
            }
            Target::New => match same_client.map(|r| r.id) {
                Some(id) => (id, true),
                None => {
                    let id = route.registrations.iter().map(|r| r.id).max().unwrap_or(0) + 1;
                    route.registrations.push(Registration {
                        id,
                        client_id: String::new(),
                        subject: granted.claims.subject.clone(),
                        email: None,
                        id_token: None,
                        tokens: None,
                        scopes: Vec::new(),
                    });
                    (id, false)
                }
            },
        };
        let registration = route.registration_mut(id).expect("found or added above");
        registration.client_id = granted.client_id;
        if granted.claims.email.is_some() {
            registration.email = granted.claims.email;
        }
        registration.id_token = Some(granted.id_token);
        registration.tokens = Some(granted.tokens);
        registration.scopes = granted.scopes;
        let saved = Saved {
            id,
            account: registration.account(),
            renewed,
            plan_use: has_plan_use(registration),
        };
        route.current = Some(id);
        locked.write(&file).map_err(|e| e.to_string())?;
        Ok(saved)
    }

    /// Makes registration `id` current for new threads.
    pub fn use_registration(&self, id: u32) -> Result<String, String> {
        let locked = self.store.lock().map_err(|e| e.to_string())?;
        let mut file = locked.read().map_err(|e| e.to_string())?;
        let route = file
            .chatgpt
            .as_mut()
            .ok_or("No ChatGPT account is saved.")?;
        let account = route
            .registration(id)
            .ok_or_else(|| format!("No ChatGPT account has number {id}."))?
            .account();
        route.current = Some(id);
        locked.write(&file).map_err(|e| e.to_string())?;
        Ok(account)
    }

    /// Signs the current account out: revokes its refresh token at the revocation endpoint
    /// from the discovery document, then clears its tokens. Its client id stays for the next
    /// sign-in, and the machine keeps its host id. The revocation runs without the lock, so
    /// its retries never hold up a refresh. The clearing takes the lock and checks that no
    /// refresh replaced the token meanwhile; if one did, the new token is revoked in turn. A
    /// sign-in meanwhile, which replaces the saved ID token, wins: sign-out stops and leaves it.
    /// After `REVOKE_ATTEMPTS` rounds it clears the tokens without revoking the newest.
    pub async fn sign_out(&self) -> Result<SignedOut, String> {
        let text = |error: ModelError| error.message;
        let file = self.read().await.map_err(text)?;
        let route = file
            .chatgpt
            .as_ref()
            .ok_or("No ChatGPT account is saved.")?;
        let id = route.current.ok_or("No ChatGPT account is current.")?;
        // The registration's refresh token and client id, if it has a refresh token.
        let held = |file: &AuthFile| {
            let registration = file.chatgpt.as_ref()?.registration(id)?;
            let token = registration.tokens.as_ref()?.refresh_token.clone()?;
            Some((token, registration.client_id.clone()))
        };
        let mut revoking = held(&file);
        let id_token = |file: &AuthFile| {
            let registration = file.chatgpt.as_ref()?.registration(id)?;
            registration.id_token.clone()
        };
        let signed_in_as = id_token(&file);
        let mut round = 0;
        loop {
            round += 1;
            let revoked = match &revoking {
                Some((token, client_id)) => self.revoke(token, client_id).await,
                None => true,
            };
            let store = self.store.clone();
            let (locked, mut file) = blocking(move || {
                let locked = store.lock()?;
                let file = locked.read()?;
                Ok((locked, file))
            })
            .await
            .map_err(text)?;
            if id_token(&file) != signed_in_as {
                return Err("A sign-in during sign-out replaced the account's tokens, so it stays signed in.".into());
            }
            let now = held(&file);
            if now.is_some() && now != revoking && round < limits::REVOKE_ATTEMPTS {
                // A refresh replaced the token during the revocation.
                revoking = now;
                continue;
            }
            let registration = file
                .chatgpt
                .as_mut()
                .and_then(|route| route.registration_mut(id))
                .ok_or("The ChatGPT account is no longer saved.")?;
            registration.tokens = None;
            registration.id_token = None;
            let account = registration.account();
            blocking(move || locked.write(&file)).await.map_err(text)?;
            return Ok(SignedOut { account, revoked });
        }
    }

    /// Whether OpenAI confirmed the revocation. A server error or a lost connection is tried
    /// again, up to `REVOKE_ATTEMPTS` times.
    async fn revoke(&self, refresh_token: &Secret, client_id: &str) -> bool {
        let Ok(discovery) = self.get_json(&self.endpoints.discovery).await else {
            return false;
        };
        let Some(endpoint) = discovery["revocation_endpoint"].as_str() else {
            return false;
        };
        let form = [
            ("token", refresh_token.expose()),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ];
        for attempt in 0..limits::REVOKE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
            }
            match self.post_form(endpoint, &form).await {
                Ok((200, _)) => return true,
                Ok((status, _)) if status < 500 => return false,
                _ => {}
            }
        }
        false
    }

    /// POSTs a form and returns the status and the JSON answer (`null` when the body is not
    /// JSON). The error names the failure, never the form.
    pub async fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
    ) -> Result<(u16, Value), String> {
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let content_type = Some("application/x-www-form-urlencoded");
        self.ask("POST", url, content_type, &body).await
    }

    pub async fn get_json(&self, url: &str) -> Result<Value, String> {
        match self.ask("GET", url, None, "").await? {
            (200, json) => Ok(json),
            (status, _) => Err(format!("OpenAI's sign-in server answered HTTP {status}.")),
        }
    }

    async fn ask(
        &self,
        method: &'static str,
        url: &str,
        content_type: Option<&str>,
        body: &str,
    ) -> Result<(u16, Value), String> {
        let unreachable =
            |what: &str| format!("OpenAI's sign-in server could not be reached: {what}");
        let failed =
            |error: http::Error| unreachable(&format!("{}: {}", error.what(), error.cause()));
        let mut stalled = "error sending request";
        let exchange = async {
            let url = Url::parse(url).map_err(|error| failed(error.into()))?;
            let mut request = Request::new(method, url);
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let request = request.header("accept", "application/json");
            let mut answer = (self.http.send(request, body.as_bytes()).await).map_err(failed)?;
            stalled = "error decoding response body";
            let mut body = Vec::new();
            while let Some(chunk) = answer.chunk().await.map_err(failed)? {
                body.extend_from_slice(chunk);
                if body.len() > limits::OAUTH_ANSWER_MAX_BYTES {
                    let error = "OpenAI's sign-in server sent an answer past the size limit.";
                    return Err(error.to_owned());
                }
            }
            let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
            Ok((answer.status(), json))
        };
        let done = tokio::time::timeout(self.request_timeout, exchange).await;
        done.unwrap_or_else(|_| Err(unreachable(stalled)))
    }
}

/// Which registration a sign-in is for.
#[derive(Clone, Debug)]
enum Target {
    /// The current account signs in again with its issued client id.
    Renew {
        id: u32,
        client_id: String,
        account: String,
    },
    /// A first sign-in, or another account, through `dynamic_agent_client`.
    New,
}

/// A sign-in waiting for the browser. Made by `ChatGpt::begin`. It has no `Debug`, because
/// its address can carry the saved ID token.
pub struct SignIn {
    url: String,
    port: u16,
    redirect_uri: String,
    state: String,
    nonce: String,
    verifier: Secret,
    host_id: String,
    target: Target,
}

/// A callback that belongs to this sign-in and carries a code.
#[derive(Debug)]
pub struct Callback {
    code: Secret,
    /// The issued client id the code is exchanged with.
    client_id: String,
}

/// Why `SignIn::callback` refused an address.
#[derive(Debug, PartialEq)]
pub enum CallbackError {
    /// Not this sign-in's callback: another origin or path, or another `state`. The sign-in
    /// keeps waiting.
    NotOurs(&'static str),
    /// This sign-in's callback, which ended it without a code.
    Failed(String),
}

impl SignIn {
    /// The authorize address the user opens.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The account a renewal signs in again, `None` for a new one.
    pub fn renews(&self) -> Option<&str> {
        match &self.target {
            Target::Renew { account, .. } => Some(account),
            Target::New => None,
        }
    }

    /// Checks a callback address, from the listener or pasted by the user: its origin and
    /// path must be this sign-in's redirect and its `state` this sign-in's. A renewal's
    /// callback may leave out the client id but must not change it. A new sign-in's must
    /// carry the id OpenAI issued.
    pub fn callback(&self, address: &str) -> Result<Callback, CallbackError> {
        const OTHER: CallbackError =
            CallbackError::NotOurs("That is not the address of this sign-in's callback");
        let url = Url::parse(address.trim()).map_err(|error| match error {
            BadUrl::Scheme => OTHER,
            _ => CallbackError::NotOurs("That is not a web address"),
        })?;
        let ours = !url.https
            && url.host() == "127.0.0.1"
            && url.port() == self.port
            && url.path() == CALLBACK_PATH;
        if !ours {
            return Err(OTHER);
        }
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if param("state").as_deref() != Some(self.state.as_str()) {
            return Err(CallbackError::NotOurs(
                "That address belongs to another sign-in",
            ));
        }
        match param("error").as_deref() {
            Some("access_denied") => {
                return Err(CallbackError::Failed(
                    "The sign-in was declined, so nothing was saved.".into(),
                ));
            }
            Some(code) => {
                return Err(CallbackError::Failed(format!(
                    "The sign-in failed ({}), so nothing was saved.",
                    provider_words(code)
                )));
            }
            None => {}
        }
        let code = param("code").ok_or_else(|| {
            CallbackError::Failed("The callback carried no code, so nothing was saved.".into())
        })?;
        let client_id = match (&self.target, param("client_id")) {
            (Target::Renew { client_id, .. }, None) => client_id.clone(),
            (Target::Renew { client_id, .. }, Some(given)) if &given == client_id => given,
            (Target::Renew { .. }, Some(_)) => {
                return Err(CallbackError::Failed(
                    "OpenAI returned a different client id than the saved one, so nothing was saved.".into(),
                ));
            }
            (Target::New, Some(given)) if given != DYNAMIC_CLIENT && !given.is_empty() => given,
            (Target::New, _) => {
                return Err(CallbackError::Failed(
                    "OpenAI issued no client id, so nothing was saved.".into(),
                ));
            }
        };
        Ok(Callback {
            code: Secret::new(code),
            client_id,
        })
    }
}

/// A checked sign-in that is not saved yet.
#[derive(Debug)]
pub struct Granted {
    client_id: String,
    claims: IdClaims,
    id_token: Secret,
    tokens: Tokens,
    scopes: Vec<String>,
}

impl Granted {
    pub fn account(&self) -> &str {
        self.claims.email.as_deref().unwrap_or("this account")
    }
}

/// What `ChatGpt::save` did.
#[derive(Debug, PartialEq)]
pub struct Saved {
    pub id: u32,
    pub account: String,
    /// A saved registration was signed in again, rather than one added.
    pub renewed: bool,
    /// Whether OpenAI granted plan use. Without it the route's state is `unavailable`.
    pub plan_use: bool,
}

/// What `ChatGpt::sign_out` did.
#[derive(Debug, PartialEq)]
pub struct SignedOut {
    pub account: String,
    /// Whether OpenAI confirmed the revocation. The tokens are cleared either way.
    pub revoked: bool,
}

/// The ChatGPT credentials of a thread, from the registration its header names. The engine and
/// the session log keep a registration as text, because routes without numbered sign-ins
/// share them, and `auth` numbers registrations. A header without a number this route can read
/// fails every request with class `auth`.
pub enum HeaderCredentials {
    Registered(ThreadCredentials),
    Unreadable(String),
}

impl HeaderCredentials {
    pub fn of(chatgpt: &ChatGpt, registration: Option<&str>) -> HeaderCredentials {
        match registration.and_then(|text| text.parse().ok()) {
            Some(id) => HeaderCredentials::Registered(chatgpt.credentials(id)),
            None => HeaderCredentials::Unreadable(remedy()),
        }
    }

    fn unreadable() -> ModelError {
        let mut error = ModelError::new(
            ErrorClass::Auth,
            false,
            format!(
                "This thread names no ChatGPT account it was made under; start a new thread after `{}`",
                login_command()
            ),
        );
        error.before_stream = true;
        error
    }
}

impl Credentials for HeaderCredentials {
    async fn token(&self) -> Result<String, ModelError> {
        match self {
            HeaderCredentials::Registered(credentials) => credentials.token().await,
            HeaderCredentials::Unreadable(_) => Err(HeaderCredentials::unreadable()),
        }
    }

    fn stored(&self) -> ReadStored {
        match self {
            HeaderCredentials::Registered(credentials) => credentials.stored(),
            HeaderCredentials::Unreadable(_) => Box::new(|| None),
        }
    }

    async fn refresh(&self, failed: &str) -> Result<String, ModelError> {
        match self {
            HeaderCredentials::Registered(credentials) => credentials.refresh(failed).await,
            HeaderCredentials::Unreadable(_) => Err(HeaderCredentials::unreadable()),
        }
    }

    fn remedy(&self) -> &str {
        match self {
            HeaderCredentials::Registered(credentials) => credentials.remedy(),
            HeaderCredentials::Unreadable(remedy) => remedy,
        }
    }
}

/// A thread's credentials: the tokens of the registration it was made under, read from
/// `auth.json` before each request and refreshed under the store's lock.
pub struct ThreadCredentials {
    chatgpt: ChatGpt,
    registration: u32,
    remedy: String,
}

impl Credentials for ThreadCredentials {
    async fn token(&self) -> Result<String, ModelError> {
        let file = self.chatgpt.read().await?;
        let tokens = tokens_in(&file, self.registration)?;
        let token = tokens.access_token.expose();
        if can_send(tokens) {
            return Ok(token.to_owned());
        }
        self.chatgpt.refresh(self.registration, token, false).await
    }

    fn stored(&self) -> ReadStored {
        let (store, id) = (self.chatgpt.store.clone(), self.registration);
        Box::new(move || {
            let file = store.read().ok()?;
            let tokens = tokens_in(&file, id).ok()?;
            match can_send(tokens) {
                true => Some(Stored::new(tokens.access_token.expose().to_owned())),
                false => tokens
                    .refresh_token
                    .as_ref()
                    .map(|_| Stored::needs_refresh()),
            }
        })
    }

    async fn refresh(&self, failed: &str) -> Result<String, ModelError> {
        self.chatgpt.refresh(self.registration, failed, true).await
    }

    fn remedy(&self) -> &str {
        &self.remedy
    }
}

/// The tokens `file` holds for registration `id`, if that account may send prompts.
fn tokens_in(file: &AuthFile, id: u32) -> Result<&Tokens, ModelError> {
    let route = file.chatgpt.as_ref().ok_or_else(not_signed_in)?;
    let registration = route.registration(id).ok_or_else(not_signed_in)?;
    let tokens = signed_in(registration, route.current)?;
    match has_plan_use(registration) {
        true => Ok(tokens),
        false => Err(plan_use_off(registration)),
    }
}

/// Whether `tokens` need no refresh before a request.
fn can_send(tokens: &Tokens) -> bool {
    tokens.expires_at > now() + limits::TOKEN_REFRESH_MARGIN.as_secs()
}

/// The fields cielR keeps from a token answer.
struct TokenAnswer {
    tokens: Tokens,
    id_token: Option<Secret>,
    scopes: Option<Vec<String>>,
}

impl TokenAnswer {
    fn parse(json: &Value, now: u64) -> Result<Self, String> {
        let access_token = json["access_token"]
            .as_str()
            .ok_or("OpenAI's token answer has no access token.")?;
        let secret = |name: &str| json[name].as_str().map(Secret::new);
        // Access tokens last 1 hour, which is OpenAI's documented `expires_in`.
        let expires_at = now + json["expires_in"].as_u64().unwrap_or(3600);
        Ok(Self {
            tokens: Tokens {
                access_token: Secret::new(access_token),
                refresh_token: secret("refresh_token"),
                expires_at,
                // Never past the expiry: a refresh is never forbidden once the token is dead,
                // whatever unit OpenAI turns out to send.
                earliest_refresh_at: parse_time(&json["earliest_refresh_at"], now)
                    .map(|earliest| earliest.min(expires_at)),
            },
            id_token: secret("id_token"),
            scopes: json["scope"]
                .as_str()
                .map(|scope| scope.split_whitespace().map(str::to_owned).collect()),
        })
    }
}

/// `earliest_refresh_at` in Unix seconds. OpenAI's pages do not give its type, so this
/// takes a Unix time, a count of seconds from now (any number below 10^9), either as a
/// string of digits, or an RFC 3339 time. Anything else counts as absent.
fn parse_time(value: &Value, now: u64) -> Option<u64> {
    let number = match value {
        Value::Number(n) => n.as_f64().map(|n| n as u64),
        Value::String(s) => s.parse::<u64>().ok().or_else(|| rfc3339_seconds(s)),
        _ => None,
    }?;
    Some(if number < 1_000_000_000 {
        now + number
    } else {
        number
    })
}

/// Unix seconds of `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)`.
fn rfc3339_seconds(text: &str) -> Option<u64> {
    let digits = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' {
        return None;
    }
    let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (hour, minute, second) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6 && rest.as_bytes()[3] == b':' => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            sign * (rest[1..3].parse::<i64>().ok()? * 3600 + rest[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    // Days from 1970-01-01 to the date (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second - offset).ok()
}

/// A registration's tokens, or class `auth` naming its account when it is signed out.
fn signed_in(registration: &Registration, current: Option<u32>) -> Result<&Tokens, ModelError> {
    registration
        .tokens
        .as_ref()
        .ok_or_else(|| gone(registration, current))
}

/// Class `auth` for a registration that is signed out. One that is not current needs `--use`
/// first, because `cielr login chatgpt` signs in the current account.
fn gone(registration: &Registration, current: Option<u32>) -> ModelError {
    let login = login_command();
    let again = if current == Some(registration.id) {
        format!("run `{login}`")
    } else {
        format!("run `{login} --use {}`, then `{login}`", registration.id)
    };
    auth_error(format!(
        "The ChatGPT account {} is signed out; {again}",
        registration.account()
    ))
}

fn not_signed_in() -> ModelError {
    auth_error(format!(
        "The ChatGPT account this thread was made under is no longer saved; run `{}`",
        login_command()
    ))
}

fn plan_use_off(registration: &Registration) -> ModelError {
    auth_error(format!(
        "ChatGPT plan use is off for {}; `{}` asks for it again",
        registration.account(),
        login_command()
    ))
}

/// Whether OpenAI granted the registration plan use (`chatgpt.tokens.use.direct`).
pub fn has_plan_use(registration: &Registration) -> bool {
    registration
        .scopes
        .iter()
        .any(|scope| scope == DIRECT_SCOPE)
}

fn auth_error(message: String) -> ModelError {
    ModelError::new(ErrorClass::Auth, false, message)
}

fn invalid_client(registration: &Registration, detail: &str) -> ModelError {
    ModelError {
        code: Some("invalid_client".to_owned()),
        ..auth_error(format!(
            "OpenAI rejected cielR's client id for {} (invalid_client: {detail}); run `{}`",
            registration.account(),
            login_command()
        ))
    }
}

/// A refresh that got no usable answer. The sign-in may still be good, so it is kept.
fn connection_error(detail: &str) -> ModelError {
    ModelError::new(
        ErrorClass::Internal,
        true,
        format!("Refreshing the ChatGPT sign-in failed: {detail}"),
    )
}

/// The provider's `error_description`, cut to `PROVIDER_WORDS_MAX_CHARS`. Never the raw body.
fn provider_message(json: &Value) -> String {
    provider_words(
        json["error_description"]
            .as_str()
            .unwrap_or("no description"),
    )
}

/// Words from the provider, such as an error code, cut to `PROVIDER_WORDS_MAX_CHARS`.
fn provider_words(text: &str) -> String {
    text.chars()
        .take(limits::PROVIDER_WORDS_MAX_CHARS)
        .collect()
}

/// Runs store work off the runtime. A failure is class `internal`, naming the file problem.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ModelError> {
    tasks::spawn_blocking(work)
        .await
        .map_err(store_error)?
        .map_err(store_error)
}

fn store_error(detail: impl std::fmt::Display) -> ModelError {
    ModelError::new(
        ErrorClass::Internal,
        false,
        format!("cielR could not use its sign-in file: {detail}"),
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// `bytes` random bytes as base64url, for `state`, `nonce` and the PKCE verifier.
fn random(bytes: usize) -> io::Result<String> {
    let mut buffer = vec![0; bytes];
    SystemRandom::new()
        .fill(&mut buffer)
        .map_err(|_| io::Error::other("the system has no random source"))?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

/// A new host id, `urn:uuid:` and a random version 4 uuid.
fn new_host_id() -> io::Result<String> {
    let mut b = [0u8; 16];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| io::Error::other("the system has no random source"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn earliest_refresh_at_takes_each_time_form() {
        let now = 1_700_000_000;
        assert_eq!(parse_time(&json!(1_800_000_000), now), Some(1_800_000_000));
        assert_eq!(parse_time(&json!(300), now), Some(now + 300));
        assert_eq!(parse_time(&json!("300"), now), Some(now + 300));
        // 2027-01-15T08:00:00Z is Unix 1,800,000,000.
        let utc = Some(1_800_000_000);
        assert_eq!(parse_time(&json!("2027-01-15T08:00:00Z"), now), utc);
        assert_eq!(parse_time(&json!("2027-01-15T10:00:00.5+02:00"), now), utc);
        assert_eq!(parse_time(&json!("soon"), now), None);
        assert_eq!(parse_time(&Value::Null, now), None);
    }

    #[test]
    fn earliest_refresh_at_never_passes_the_expiry() {
        let now = 1_700_000_000;
        // Milliseconds, read as seconds, would forbid a refresh for 50,000 years.
        let json = json!({"access_token": "a", "expires_in": 3600, "earliest_refresh_at": 1_700_000_000_000u64});
        let answer = TokenAnswer::parse(&json, now).unwrap();
        assert_eq!(answer.tokens.earliest_refresh_at, Some(now + 3600));
    }

    #[test]
    fn a_host_id_is_a_version_4_uuid_urn() {
        let id = new_host_id().unwrap();
        assert_eq!(id.len(), "urn:uuid:".len() + 36);
        assert_eq!(&id[9 + 14..9 + 15], "4");
        assert!(matches!(&id[9 + 19..9 + 20], "8" | "9" | "a" | "b"));
    }
}
