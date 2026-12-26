//! ACP: `cielr acp --route <id>`, the agent Ciel drives on stdio, and the message types it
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
use crate::status::Route;
use server::Agent;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_match;
#[cfg(test)]
mod wire_tests;

const USAGE: &str = "usage: cielr acp --route <id>";

/// What a client adds to the arguments when it opens a terminal for the route's sign-in.
const SIGN_IN_FLAG: &str = "--login";

/// `cielr acp` with the arguments after `acp`. Returns when stdin closed and every session
/// ended.
pub fn main(args: &[&str]) -> ExitCode {
    let route = match args {
        ["--route", route] => *route,
        ["--route", route, SIGN_IN_FLAG] => return login::main(&[route]),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let served = match (Api::parse(route), Route::parse(route)) {
        (Some(api), _) => serve(async |home, homes| serve_native(api, home, homes).await),
        (None, Some(Route::Claude)) => serve(serve_claude),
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

async fn serve_native(api: Api, home: PathBuf, homes: Homes) -> Result<(), String> {
    let http = http_client().map_err(|error| error.to_string())?;
    let sign_in = SignIn::of(api, Store::new(&home), http.clone());
    let config = native::Config {
        home: home.clone(),
        resumable: true,
        homes: homes.clone(),
        api,
        url: responses::url(api)?,
        timing: Timing::default(),
    };
    let threads = sign_in.clone();
    let engine = Native::new(config, http, move |registration| {
        threads.credentials(registration)
    });
    let agent = Agent::new(engine, Some(sign_in), home, homes, api.route());
    Rc::new(agent).serve().await;
    Ok(())
}

async fn serve_claude(home: PathBuf, homes: Homes) -> Result<(), String> {
    let engine = ClaudeCode::new(claude_code::Config {
        home: home.clone(),
        homes: homes.clone(),
        timing: claude_code::Timing::of_build(),
        status: Some(home.clone()),
        resumable: true,
    });
    let agent = Agent::new(engine, None, home, homes, Route::Claude);
    Rc::new(agent).serve().await;
    Ok(())
}
