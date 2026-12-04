//! MCP, written by hand: cielR as a client, and as Claude Code's tool server.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the engine starts using the client with phase 2's tool_search work"
    )
)]

pub mod client;
mod sdk_server;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;
