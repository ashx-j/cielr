//! MCP, written by hand: cielR as a client (`client`), a thread's MCP tools as every engine
//! uses them (`toolbox`), and cielR as Claude Code's tool server (`sdk_server`).
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the native engine takes the toolbox in the next commit"
    )
)]

pub mod client;
mod output;
mod sdk_server;
#[cfg(test)]
pub mod testkit;
#[cfg(test)]
mod tests;
pub mod toolbox;
