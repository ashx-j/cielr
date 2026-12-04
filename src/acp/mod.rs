//! ACP: the message types cielR reads and writes on stdio, against `reference/wire/`.
//!
//! The types follow `reference/contract.md`. What Ciel sends is read leniently (unknown fields
//! are ignored), because Ciel's `initialize` mixes 2 protocol versions. What cielR sends is
//! exact. The stdio loop that reads and writes them comes in phase 2.
#![expect(
    dead_code,
    reason = "the ACP loop that reads and writes these types is built in phase 2"
)]

mod agent;
mod client;
mod common;
mod jsonrpc;

pub use agent::{AvailableCommand, CommandInput, ErrorClass};

#[cfg(test)]
mod wire_match;
#[cfg(test)]
mod wire_tests;
