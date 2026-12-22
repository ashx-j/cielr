//! MCP, written by hand: cielR as a client (`client`), a thread's MCP tools as every engine
//! uses them (`toolbox`), the user's own servers among them (`config`, `user`), and cielR as
//! Claude Code's tool server (`sdk_server`).

pub mod client;
mod config;
mod output;
pub mod sdk_server;
mod secrets;
mod stdio;
#[cfg(test)]
pub mod testkit;
#[cfg(test)]
mod tests;
pub mod toolbox;
pub mod user;

/// Tells the user, on stderr, about something a thread goes on without.
pub fn warn(message: &impl std::fmt::Display) {
    eprintln!("{}: {message}", crate::identity::NAME);
}

/// Runs file work on the blocking pool.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
