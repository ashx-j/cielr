//! `cielr status --json --route <id> [--refresh]`: the status document Ciel reads every 5
//! minutes ("Commands" in `reference/contract.md`), and the cache it comes from.
//!
//! - `document` prints a route's document from its cache. It reads one file, starts no
//!   process and calls no network, so it answers within 50 ms. With no usable cache the state
//!   is `uninitialized`.
//! - `refresh` rebuilds the cache, under a lock file, so 2 refreshes at once do the work once,
//!   and within `STATUS_REFRESH_DEADLINE` and `STATUS_TOKEN_SAVE_WAIT`, so it ends before Ciel's
//!   60 s limit. Each route's builder fills it: `chatgpt::build` reads the sign-in and the model
//!   list, `key::build` does the same for a key route, and `claude::build` asks Claude Code.
//! - `refresh_changed` does the same after a sign-in or sign-out, and never reuses a cache.
//! - `refresh_serving` does the same in a process that serves the route, and writes only a `ready`
//!   cache.
//! - `update` changes the cache from a running thread on the Claude route.
//! - `read` and `Cache::model` are how the engine finds a model's effort levels, context
//!   window and image input. `read_any_version` also takes a cache another version built.
//!
//! The cache is `<cielR home>/status/<route>.json`, mode 0600, written to a temp file and
//! renamed into place. It records the cielR version and, on the Claude route, the
//! `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR` it was built with. A cache another
//! version or other Claude settings built counts as none, except for the models that a native
//! route's threads offer.

use std::cell::OnceCell;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::auth::chatgpt::{ChatGpt, Endpoints};
use crate::auth::key::KeyRoute;
use crate::auth::store::{Store, rename_retrying};
use crate::endpoints;
use crate::identity::{self, NAME};
use crate::limits;
use crate::model::catalog::{ANTHROPIC_MODELS_URL, MODELS_URL, ModelInfo};
use crate::model::responses::iso_8601;
use crate::session::{private_dir, private_file, sync_dir};
use crate::tasks::blocking;

mod chatgpt;
pub mod claude;
mod key;
#[cfg(test)]
pub(crate) mod tests;

/// The cache file's own format. A cache in another format counts as none. Raise it when a field gets
/// another meaning, because threads use the models that another version cached.
const FORMAT: u32 = 1;

/// The folder under cielR's home that holds each route's cache and lock.
const DIR: &str = "status";

/// A route of the contract ("Routes"). One cielR process serves one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Claude,
    ChatGpt,
    Anthropic,
    OpenAi,
}

impl Route {
    const ALL: [Route; 4] = [
        Route::Claude,
        Route::ChatGpt,
        Route::Anthropic,
        Route::OpenAi,
    ];

    /// The route named by `--route <id>`.
    pub fn parse(id: &str) -> Option<Route> {
        Self::ALL.into_iter().find(|route| route.id() == id)
    }

    pub fn id(self) -> &'static str {
        match self {
            Route::Claude => "claude",
            Route::ChatGpt => "chatgpt",
            Route::Anthropic => "anthropic",
            Route::OpenAi => "openai",
        }
    }

    /// The document's `label`.
    pub fn label(self) -> &'static str {
        match self {
            Route::Claude => "Claude subscription",
            Route::ChatGpt => "ChatGPT subscription",
            Route::Anthropic => "Anthropic API key",
            Route::OpenAi => "OpenAI API key",
        }
    }
}

/// The document's `state`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ready,
    Uninitialized,
    SignedOut,
    Unavailable,
}

/// The Claude route's settings from `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR`, an
/// empty value counting as unset. A Claude-route cache built with other values counts as none.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeEnv {
    pub claude_path: Option<String>,
    pub config_dir: Option<String>,
}

impl ClaudeEnv {
    /// The values of this process's environment.
    pub fn from_process() -> Self {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    /// The values `get` gives for the 2 variables.
    fn from_lookup(get: impl Fn(&str) -> Option<OsString>) -> Self {
        let value = |name: &str| {
            get(name)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string_lossy().into_owned())
        };
        Self {
            claude_path: value(identity::CLAUDE_PATH_ENV),
            config_dir: value(identity::CLAUDE_CONFIG_DIR_ENV),
        }
    }
}

/// `usageLimits`, in the shape of Ciel's `ServerProviderUsageLimits`
/// (`packages/contracts/src/providerUsageLimits.ts:47-66`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimits {
    pub checked_at: String,
    /// Empty when cielR knows none, as on the ChatGPT route.
    pub windows: Vec<Window>,
    /// The provider's own usage page. Only the ChatGPT route sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_usage: Option<ExternalUsage>,
}

/// One usage window of a plan.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ExternalUsage {
    pub label: String,
    pub url: String,
}

/// A route's cache file, `<home>/status/<route>.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Cache {
    format: u32,
    /// The cielR version that built it.
    version: String,
    route: String,
    claude: ClaudeEnv,
    /// When the last refresh built this cache, in Unix milliseconds, 0 without one.
    /// A thread's `update` keeps it, because it may leave the state as it was.
    built_at_ms: u64,
    pub state: State,
    pub detail: String,
    /// The account's plan and Claude Code's version, on the Claude route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_version: Option<String>,
    pub checked_at: String,
    /// In the route's own order. A state other than `ready` keeps the last good list.
    pub models: Vec<ModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limits: Option<UsageLimits>,
}

impl Cache {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the ACP layer reads it when it offers models")
    )]
    /// The model with id `id`, for its effort levels, context window and image input.
    pub fn model(&self, id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|model| model.id == id)
    }

    /// Whether another version built it, or its last refresh is longer ago than `MODELS_MAX_AGE`.
    pub fn is_old(&self) -> bool {
        let age = Duration::from_millis(now_ms().saturating_sub(self.built_at_ms));
        self.version != identity::VERSION || (self.built_at_ms > 0 && age > limits::MODELS_MAX_AGE)
    }
}

/// What a route's builder found: the cache's fields that come from the provider.
struct Built {
    state: State,
    detail: String,
    plan: Option<String>,
    claude_version: Option<String>,
    /// `None` keeps the models of the previous cache: the last good list.
    models: Option<Vec<ModelInfo>>,
    /// `None` keeps the previous ones, whose `checked_at` says how old they are.
    usage_limits: Option<UsageLimits>,
}

impl Built {
    fn not_ready(state: State, detail: String, usage_limits: Option<UsageLimits>) -> Self {
        Self {
            state,
            detail,
            plan: None,
            claude_version: None,
            models: None,
            usage_limits,
        }
    }
}

/// Where a refresh reads from. Tests point it at fake servers.
#[derive(Clone, Debug)]
pub struct Sources {
    pub chatgpt_models: String,
    pub openai_models: String,
    pub anthropic_models: String,
    /// OpenAI's sign-in server, for a token refresh.
    pub oauth: Endpoints,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            chatgpt_models: endpoints::provider_url(MODELS_URL),
            openai_models: endpoints::provider_url(MODELS_URL),
            anthropic_models: endpoints::provider_url(ANTHROPIC_MODELS_URL),
            oauth: Endpoints::of_build(),
        }
    }
}

impl Sources {
    pub fn key_models(&self, route: KeyRoute) -> &str {
        match route {
            KeyRoute::OpenAi => &self.openai_models,
            KeyRoute::Anthropic => &self.anthropic_models,
        }
    }
}

/// Runs `cielr status` with the arguments after `status`.
pub fn main(args: &[&str]) -> ExitCode {
    let usage = || {
        eprintln!("usage: {NAME} status --json --route <id> [--refresh]");
        ExitCode::from(2)
    };
    let (mut json, mut refresh_first, mut route) = (false, false, None);
    let mut rest = args.iter();
    while let Some(&arg) = rest.next() {
        match arg {
            "--json" => json = true,
            "--refresh" => refresh_first = true,
            "--route" => match rest.next().and_then(|id| Route::parse(id)) {
                Some(id) => route = Some(id),
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    let (true, Some(route)) = (json, route) else {
        return usage();
    };
    let home = match identity::home() {
        Ok(home) => home,
        Err(error) => {
            eprintln!("{NAME} status: {error}");
            return ExitCode::FAILURE;
        }
    };
    let claude = ClaudeEnv::from_process();
    let text = if refresh_first {
        match refresh(&home, route, &claude, &Sources::default()) {
            Ok(cache) => render(route, Some(&cache)),
            Err(message) => {
                eprintln!("{NAME} status: {message}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        document(&home, route, &claude)
    };
    println!("{text}");
    ExitCode::SUCCESS
}

/// The status document of `route` as JSON text, from its cache. Reads at most one file and
/// nothing else.
pub fn document(home: &Path, route: Route, claude: &ClaudeEnv) -> String {
    render(route, read(home, route, claude).as_ref())
}

/// The cache of `route`, or `None` when there is none, it is not a regular file of at most
/// `STATUS_CACHE_MAX_BYTES`, it cannot be read, or another cielR version or (on the Claude
/// route) other Claude settings built it.
pub fn read(home: &Path, route: Route, claude: &ClaudeEnv) -> Option<Cache> {
    read_any_version(home, route, claude).filter(|cache| cache.version == identity::VERSION)
}

/// `read`, also of a cache that another cielR version built, when this version writes its models
/// with the same fields.
pub fn read_any_version(home: &Path, route: Route, claude: &ClaudeEnv) -> Option<Cache> {
    let path = cache_path(home, route);
    let bytes = crate::project::read_file(&path, limits::STATUS_CACHE_MAX_BYTES as usize)?;
    let mut cache: Cache = serde_json::from_slice(&bytes).ok()?;
    if cache.version != identity::VERSION && !has_same_fields(&bytes, &cache.models) {
        return None;
    }
    // A cache may have been written before cielR left these levels out.
    (cache.models.iter_mut()).for_each(ModelInfo::drop_local_levels);
    let usable = cache.format == FORMAT
        && cache.route == route.id()
        && (route != Route::Claude || cache.claude == *claude);
    usable.then_some(cache)
}

/// Whether the cache file `bytes` holds nothing about its models that `models`, read from it, lacks.
fn has_same_fields(bytes: &[u8], models: &[ModelInfo]) -> bool {
    #[derive(Deserialize)]
    struct Rows {
        models: serde_json::Value,
    }
    let rows = serde_json::from_slice(bytes).map(|Rows { models }| models);
    matches!((rows, serde_json::to_value(models)), (Ok(rows), Ok(models)) if rows == models)
}

/// Rebuilds the cache of `route` and returns it, within `STATUS_REFRESH_DEADLINE`. Past that it
/// still waits up to `STATUS_TOKEN_SAVE_WAIT` for a token on its way. Waits for a
/// refresh another process runs, and then reuses its cache. On a failure that says nothing
/// about the route's state, such as a model list that could not be read or a refresh past the
/// deadline, it keeps the cache it had and returns the message. A route with no builder fails
/// before it touches the disk.
pub fn refresh(
    home: &Path,
    route: Route,
    claude: &ClaudeEnv,
    sources: &Sources,
) -> Result<Cache, String> {
    let within = limits::STATUS_REFRESH_DEADLINE;
    refresh_within(home, route, claude, sources, within, Cause::Asked)
}

/// `refresh` right after the sign-in of `route` changed. It never reuses the cache of a refresh it
/// waited for, which may have asked before the change.
pub fn refresh_changed(
    home: &Path,
    route: Route,
    claude: &ClaudeEnv,
    sources: &Sources,
) -> Result<Cache, String> {
    let within = limits::STATUS_REFRESH_DEADLINE;
    refresh_within(home, route, claude, sources, within, Cause::Changed)
}

/// Why a refresh runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// Someone wants to know the route's state.
    Asked,
    /// The sign-in changed.
    Changed,
    /// A thread needs the route's models.
    Serving,
}

/// `refresh`, ending after `within`.
fn refresh_within(
    home: &Path,
    route: Route,
    claude: &ClaudeEnv,
    sources: &Sources,
    within: Duration,
    cause: Cause,
) -> Result<Cache, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(crate::limits::BLOCKING_THREADS)
        .build()
        .map_err(unusable)?;
    runtime.block_on(async {
        let sign_in = OnceCell::new();
        let refreshed = refresh_with(home, route, claude, sources, &sign_in, within, cause).await;
        // The provider may have replaced the token of the request that the deadline cut.
        if let Some(chatgpt) = sign_in.get() {
            let saved = chatgpt.finish_refreshes();
            let _ = tokio::time::timeout(limits::STATUS_TOKEN_SAVE_WAIT, saved).await;
        }
        refreshed
    })
}

/// `refresh` in a process that serves the native route `route`, on its runtime and within
/// `MODELS_REFRESH_DEADLINE`. `chatgpt` is the process's sign-in, which awaits a token refresh at
/// the exit. Only a `ready` cache reaches the disk: a key can come from the environment, which another
/// client's process may lack.
pub async fn refresh_serving(
    home: &Path,
    route: Route,
    sources: &Sources,
    chatgpt: Option<&ChatGpt>,
) -> Result<Cache, String> {
    let (claude, within) = (ClaudeEnv::default(), limits::MODELS_REFRESH_DEADLINE);
    let sign_in = chatgpt.cloned().map_or_else(OnceCell::new, OnceCell::from);
    let cause = Cause::Serving;
    refresh_with(home, route, &claude, sources, &sign_in, within, cause).await
}

fn unusable(error: io::Error) -> String {
    format!("cielR could not use its status cache: {error}")
}

#[derive(Serialize, Deserialize, PartialEq)]
struct RefreshInputs {
    version: String,
    claude: Option<ClaudeEnv>,
    auth_modified: Option<SystemTime>,
}

impl RefreshInputs {
    fn current(home: &Path, route: Route, claude: ClaudeEnv) -> Self {
        let auth_modified = if route == Route::Claude {
            None
        } else {
            fs::metadata(Store::new(home).path())
                .and_then(|m| m.modified())
                .ok()
        };
        Self {
            version: identity::VERSION.to_owned(),
            claude: (route == Route::Claude).then_some(claude),
            auth_modified,
        }
    }
}

// The cache's built_at_ms precedes the rename, which can still take a second on Windows.
#[derive(Serialize, Deserialize)]
struct Completion {
    finished: SystemTime,
    failed: bool,
    inputs: RefreshInputs,
}

impl Completion {
    fn read(lock: &mut fs::File) -> Option<Self> {
        let mut bytes = Vec::new();
        lock.take(limits::STATUS_CACHE_MAX_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn record(mut lock: fs::File, inputs: RefreshInputs, failed: bool) -> io::Result<()> {
        let completion = Self {
            finished: SystemTime::now(),
            failed,
            inputs,
        };
        let bytes = serde_json::to_vec(&completion).map_err(io::Error::other)?;
        lock.rewind()?;
        lock.set_len(0)?;
        lock.write_all(&bytes)
    }
}

/// `sign_in` is the one to use on the ChatGPT route, or gets the one this makes.
async fn refresh_with(
    home: &Path,
    route: Route,
    claude: &ClaudeEnv,
    sources: &Sources,
    sign_in: &OnceCell<ChatGpt>,
    within: Duration,
    cause: Cause,
) -> Result<Cache, String> {
    let started = SystemTime::now();
    let deadline = tokio::time::Instant::now() + within;
    let late = || {
        format!(
            "the status refresh did not finish within {} s",
            within.as_secs()
        )
    };
    let lock = {
        let home = home.to_owned();
        blocking(move || lock_file(&home, route)).await
    };
    let mut lock = lock.map_err(unusable)?;
    // Polled, so the wait ends at the deadline too, and takes no thread of the blocking pool, which
    // the refresh that has the lock needs.
    let mut waited = false;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                waited = true;
                tokio::time::sleep(limits::STATUS_LOCK_POLL).await;
            }
            Err(fs::TryLockError::WouldBlock) => return Err(late()),
            Err(fs::TryLockError::Error(error)) => return Err(unusable(error)),
        }
    }

    let (lock, previous, inputs, published) = {
        let (home, claude) = (home.to_owned(), claude.clone());
        blocking(move || {
            let previous = read(&home, route, &claude);
            let inputs = RefreshInputs::current(&home, route, claude);
            let published = if cause == Cause::Changed {
                false
            } else if let Some(done) = Completion::read(&mut lock) {
                let same = started < done.finished
                    && done.finished <= SystemTime::now()
                    && done.inputs == inputs;
                if same && done.failed {
                    return Err("the concurrent status refresh failed".to_owned());
                }
                same
            } else {
                // Older writers leave the lock file empty.
                waited
                    && previous.as_ref().is_some_and(|cache| {
                        UNIX_EPOCH
                            .checked_add(Duration::from_millis(cache.built_at_ms))
                            .is_some_and(|built| built >= started)
                    })
            };
            Ok((lock, previous, inputs, published))
        })
        .await?
    };
    if published && let Some(cache) = previous {
        return Ok(cache);
    }
    let build = build(home, route, claude, sources, sign_in, previous.as_ref());
    let built = tokio::time::timeout_at(deadline, build)
        .await
        .map_err(|_| late())?;
    let (home, claude) = (home.to_owned(), claude.clone());
    blocking(move || {
        let result = built.map(|built| cache_of(route, &claude, built, previous, now_ms()));
        if cause == Cause::Serving
            && !result
                .as_ref()
                .is_ok_and(|cache| cache.state == State::Ready)
        {
            return result;
        }
        let result = result.and_then(|cache| {
            write(&home, route, &cache).map_err(unusable)?;
            Ok(cache)
        });
        let _ = Completion::record(lock, inputs, result.is_err());
        result
    })
    .await
}

/// Changes the cache of `route` to what `change` makes of it, `None` leaving it. Gives up
/// after `STATUS_UPDATE_WAIT` on the lock, and a failed write only leaves the older cache. Blocks.
fn update(
    home: &Path,
    route: Route,
    claude: &ClaudeEnv,
    change: impl FnOnce(Option<&Cache>) -> Option<Built>,
) {
    let Ok(lock) = lock_file(home, route) else {
        return;
    };
    let deadline = Instant::now() + limits::STATUS_UPDATE_WAIT;
    while lock.try_lock().is_err() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(limits::STATUS_LOCK_POLL);
    }
    let previous = read(home, route, claude);
    if let Some(built) = change(previous.as_ref()) {
        let built_at_ms = previous.as_ref().map_or(0, |cache| cache.built_at_ms);
        let cache = cache_of(route, claude, built, previous, built_at_ms);
        let _ = write(home, route, &cache);
    }
}

fn lock_file(home: &Path, route: Route) -> io::Result<fs::File> {
    let dir = home.join(DIR);
    private_dir(&dir)?;
    private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{}.lock", route.id())))
}

/// The cache of `route` with what a builder found, and with what it left out from `previous`.
fn cache_of(
    route: Route,
    claude: &ClaudeEnv,
    built: Built,
    previous: Option<Cache>,
    built_at_ms: u64,
) -> Cache {
    let (models, usage_limits) = previous
        .map(|previous| (previous.models, previous.usage_limits))
        .unwrap_or_default();
    Cache {
        format: FORMAT,
        version: identity::VERSION.to_owned(),
        route: route.id().to_owned(),
        claude: claude.clone(),
        built_at_ms,
        state: built.state,
        detail: built.detail,
        plan: built.plan,
        claude_version: built.claude_version,
        checked_at: now_iso(),
        models: built.models.unwrap_or(models),
        usage_limits: built.usage_limits.or(usage_limits),
    }
}

/// Asks `route`'s provider for its state. Each route that is built has its own builder here.
/// `sign_in` gets what may refresh a token.
async fn build(
    home: &Path,
    route: Route,
    claude: &ClaudeEnv,
    sources: &Sources,
    sign_in: &OnceCell<ChatGpt>,
    previous: Option<&Cache>,
) -> Result<Built, String> {
    match route {
        Route::ChatGpt => chatgpt::build(home, sources, sign_in).await,
        Route::OpenAi => key::build(home, KeyRoute::OpenAi, sources).await,
        Route::Anthropic => key::build(home, KeyRoute::Anthropic, sources).await,
        Route::Claude => claude::build(home, claude, previous).await,
    }
}

/// The document of `route` from `cache` as JSON text. No cache gives `uninitialized`.
fn render(route: Route, cache: Option<&Cache>) -> String {
    /// The document's fields, in the contract's order.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Document<'a> {
        name: &'static str,
        version: &'static str,
        wire_version: u32,
        route: &'static str,
        label: &'static str,
        state: State,
        detail: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        plan: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        claude_version: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        checked_at: Option<&'a str>,
        models: &'a [ModelInfo],
        #[serde(skip_serializing_if = "Option::is_none")]
        usage_limits: Option<&'a UsageLimits>,
    }
    let (state, detail) = match cache {
        Some(cache) => (cache.state, cache.detail.clone()),
        None => (
            State::Uninitialized,
            format!(
                "{} has no status for this route yet; run `{NAME} status --json --route {} --refresh`.",
                identity::DISPLAY_NAME,
                route.id()
            ),
        ),
    };
    let document = Document {
        name: NAME,
        version: identity::VERSION,
        wire_version: identity::WIRE_VERSION,
        route: route.id(),
        label: route.label(),
        state,
        detail: &detail,
        plan: cache.and_then(|cache| cache.plan.as_deref()),
        claude_version: cache.and_then(|cache| cache.claude_version.as_deref()),
        checked_at: cache.map(|cache| cache.checked_at.as_str()),
        models: cache.map_or(&[], |cache| &cache.models),
        usage_limits: cache.and_then(|cache| cache.usage_limits.as_ref()),
    };
    serde_json::to_string(&document).expect("the status document serializes")
}

fn cache_path(home: &Path, route: Route) -> PathBuf {
    home.join(DIR).join(format!("{}.json", route.id()))
}

/// Replaces the cache of `route`: a new temp file with mode 0600, flushed to disk, then renamed
/// into place. The caller holds the route's lock, so the fixed temp name is safe. A temp file a
/// crash left behind is removed first, so its mode never reaches the cache.
fn write(home: &Path, route: Route, cache: &Cache) -> io::Result<()> {
    let path = cache_path(home, route);
    let temp = path.with_extension("json.tmp");
    let json = serde_json::to_vec(cache).map_err(io::Error::other)?;
    if json.len() as u64 > limits::STATUS_CACHE_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the status cache is too large",
        ));
    }
    match fs::remove_file(&temp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut out = private_file().write(true).create_new(true).open(&temp)?;
    out.write_all(&json)?;
    out.sync_all()?;
    drop(out);
    rename_retrying(&temp, &path)?;
    sync_dir(&home.join(DIR))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

fn now_iso() -> String {
    iso_8601((now_ms() / 1000) as i64)
}
