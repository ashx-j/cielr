//! ACP: `cielr acp --route <id>`, the agent Ciel drives on stdio, and the message types it
//! reads and writes against `reference/wire/`.
//!
//! The types follow `reference/contract.md`. What Ciel sends is read leniently (unknown fields
//! are ignored), because Ciel's `initialize` mixes 2 protocol versions. What cielR sends is
//! exact.
//!
//! - `stdio` reads stdin and writes stdout, each on a thread of its own.
//! - `server` reads each line and runs its request. `session` keeps one session's options and
//!   applies the contract's turn rules to its engine thread. `peer` sends cielR's lines and
//!   matches the client's answers to cielR's own requests.
//! - `prompt` turns a prompt's content into the engine's `Prompt`, `typed` finds the user's own
//!   words in it for the Auto reviewer, `cards` turns tool calls
//!   into tool cards, `questions` turns `ask_user` questions into a form and its answers back,
//!   and `models` reads the route's models.

mod agent;
mod cards;
mod client;
mod common;
mod jsonrpc;
mod models;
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

use crate::auth::chatgpt::{ChatGpt, Endpoints, HeaderCredentials};
use crate::auth::store::Store;
use crate::engine::claude_code::{self, ClaudeCode};
use crate::engine::native::{self, Native};
use crate::identity::{self, NAME};
use crate::limits;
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

/// `cielr acp` with the arguments after `acp`. Returns when stdin closed and every session
/// ended.
pub fn main(args: &[&str]) -> ExitCode {
    let route = match args {
        ["--route", route] => *route,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let Some(route @ (Route::ChatGpt | Route::Claude)) = Route::parse(route) else {
        eprintln!("{NAME} acp: route {route} is not built yet");
        return ExitCode::FAILURE;
    };
    match serve(route) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{NAME} acp: {message}");
            ExitCode::FAILURE
        }
    }
}

fn serve(route: Route) -> Result<(), String> {
    let home = identity::home().map_err(|error| error.to_string())?;
    let homes = Homes::detect().map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(limits::BLOCKING_THREADS)
        .build()
        .map_err(|error| error.to_string())?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        match route {
            Route::Claude => serve_claude(home, homes).await,
            _ => serve_chatgpt(home, homes).await?,
        }
        Ok::<_, String>(())
    })?;
    // A blocking task can outlive the sessions, such as a token refresh that waits for another
    // process's lock, and dropping the runtime would wait for it.
    runtime.shutdown_timeout(limits::ACP_EXIT_WAIT);
    Ok(())
}

async fn serve_chatgpt(home: PathBuf, homes: Homes) -> Result<(), String> {
    let http = http_client().map_err(|error| error.to_string())?;
    let chatgpt = ChatGpt::new(Store::new(&home), http.clone(), Endpoints::of_build());
    let config = native::Config {
        home: home.clone(),
        homes: homes.clone(),
        route: Route::ChatGpt.id().to_owned(),
        url: responses::url()?,
        timing: Timing::default(),
    };
    let signed_in = chatgpt.clone();
    let engine = Native::new(config, http, move |registration| {
        HeaderCredentials::of(&signed_in, registration)
    });
    let agent = Agent::new(engine, Some(chatgpt), home, homes, Route::ChatGpt);
    Rc::new(agent).serve().await;
    Ok(())
}

async fn serve_claude(home: PathBuf, homes: Homes) {
    let engine = ClaudeCode::new(claude_code::Config {
        home: home.clone(),
        homes: homes.clone(),
        timing: claude_code::Timing::of_build(),
    });
    let agent = Agent::new(engine, None, home, homes, Route::Claude);
    Rc::new(agent).serve().await;
}
