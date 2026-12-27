//! ACP: `cielr acp`, the agent Ciel drives on stdio with `--route <id>`, and the message types it
//! reads and writes against `reference/wire/`.
//!
//! The types follow `reference/contract.md`. What Ciel sends is read leniently (unknown fields
//! are ignored), because Ciel's `initialize` mixes 2 protocol versions. What cielR sends is
//! exact.
//!
//! - `stdio` reads stdin and writes stdout, a socket on Linux through `nonblocking`.
//! - `server` reads each line and runs its request. `session` keeps one session's options and
//!   applies the contract's turn rules to its engine thread. `peer` sends cielR's lines and
//!   matches the client's answers to cielR's own requests.
//! - `prompt` turns a prompt's content into the engine's `Prompt`, `attached` writes what the
//!   client attached to it, `typed` finds the user's own
//!   words in it for the Auto reviewer, `cards` turns tool calls
//!   into tool cards, `questions` turns `ask_user` questions into a form and its answers back,
//!   and `models` reads the route's models.

mod agent;
mod attached;
mod cards;
mod client;
mod common;
pub mod json;
mod jsonrpc;
mod models;
#[cfg(target_os = "linux")]
mod nonblocking;
mod peer;
mod prompt;
mod questions;
mod server;
mod session;
mod stdio;
mod typed;

use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

pub use agent::{AvailableCommand, CommandInput, ErrorClass};

use crate::auth::default_route;
use crate::auth::login;
use crate::auth::route::SignIn;
use crate::auth::store::Store;
use crate::engine::claude_code::{self, ClaudeCode};
use crate::engine::native::{self, Native};
use crate::identity::{self, NAME};
use crate::limits;
use crate::model::Api;
use crate::model::responses::{self, Timing, http_client};
use crate::prompt::instructions::Homes;
use crate::status::{ClaudeEnv, Route};
use server::Agent;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_match;
#[cfg(test)]
mod wire_tests;

const USAGE: &str = "usage: cielr acp [--route <id>]";

/// What a client adds to the arguments when it opens a terminal for a sign-in, before the route
/// when the arguments name none.
const SIGN_IN_FLAG: &str = "--login";

/// `cielr acp` with the arguments after `acp`. Returns when stdin closed and every session
/// ended.
pub fn main(args: &[&str]) -> ExitCode {
    let (route, named) = match args {
        ["--route", route] => (*route, true),
        ["--route", route, SIGN_IN_FLAG] => return login::main(&[route]),
        [] => (unnamed().id(), false),
        [SIGN_IN_FLAG, route] if let Some(route) = Route::parse(route) => {
            return default_route::main(route);
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let served = match (Api::parse(route), Route::parse(route)) {
        (Some(api), _) => serve(async |home, homes| serve_native(api, named, home, homes).await),
        (None, Some(Route::Claude)) => {
            serve(async |home, homes| serve_claude(named, home, homes).await)
        }
        _ => {
            eprintln!("{NAME} acp: no route {route}");
            return ExitCode::FAILURE;
        }
    };
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{NAME} acp: {message}");
            ExitCode::FAILURE
        }
    }
}

/// The route of a process that the arguments name none for.
#[inline(never)]
fn unnamed() -> Route {
    // Without a home folder `serve` fails and says why.
    let home = identity::home().unwrap_or_default();
    default_route::read(&home, &ClaudeEnv::from_process())
}

/// Runs `route` with cielR's folder, in the process's runtime.
fn serve(route: impl AsyncFnOnce(PathBuf, Homes) -> Result<(), String>) -> Result<(), String> {
    let home = identity::home().map_err(|error| error.to_string())?;
    let homes = Homes::detect().map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(limits::BLOCKING_THREADS)
        .thread_stack_size(limits::THREAD_STACK)
        .build()
        .map_err(|error| error.to_string())?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async { route(home, homes).await })?;
    // A blocking task can outlive the sessions, such as a token refresh that waits for another
    // process's lock, and dropping the runtime would wait for it.
    runtime.shutdown_timeout(limits::ACP_EXIT_WAIT);
    Ok(())
}

async fn serve_native(api: Api, named: bool, home: PathBuf, homes: Homes) -> Result<(), String> {
    let http = http_client().map_err(|error| error.to_string())?;
    let sign_in = SignIn::of(api, Store::new(&home), http.clone());
    let config = native::Config {
        home: home.clone(),
        homes: homes.clone(),
        api,
        url: responses::url(api)?,
        timing: Timing::default(),
        websocket: identity::uses_websocket(),
    };
    let threads = sign_in.clone();
    let engine = Native::new(config, http, move |registration| {
        threads.credentials(registration)
    });
    let agent = Agent::new(engine, Some(sign_in), home, homes, (api.route(), named));
    Rc::new(agent).serve().await;
    Ok(())
}

async fn serve_claude(named: bool, home: PathBuf, homes: Homes) -> Result<(), String> {
    let engine = ClaudeCode::new(claude_code::Config {
        home: home.clone(),
        homes: homes.clone(),
        timing: claude_code::Timing::of_build(),
        status: Some(home.clone()),
        transcripts: true,
    });
    let agent = Agent::new(engine, None, home, homes, (Route::Claude, named));
    Rc::new(agent).serve().await;
    Ok(())
}
