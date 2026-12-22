//! MCP, written by hand: cielR as a client (`client`), a thread's MCP tools as every engine
//! uses them (`toolbox`), and cielR as Claude Code's tool server (`sdk_server`).

pub mod client;
mod output;
pub mod sdk_server;
#[cfg(test)]
pub mod testkit;
#[cfg(test)]
mod tests;
pub mod toolbox;

/// Tells the user, on stderr, about something a thread goes on without.
pub fn warn(message: &impl std::fmt::Display) {
    eprintln!("{}: {message}", crate::identity::NAME);
}
