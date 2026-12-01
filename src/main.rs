//! `cielr`: a coding-agent harness that Ciel drives over ACP. See `PLAN.md` and
//! `reference/contract.md` for the commands.

mod acp;
mod approvals;
mod auth;
mod engine;
mod identity;
mod limits;
mod mcp;
mod model;
mod proc;
mod prompt;
mod session;
mod tools;

use std::process::ExitCode;

use identity::NAME;

/// Subcommands of the contract. Each one exits non-zero until its phase builds it.
const SUBCOMMANDS: [&str; 6] = ["acp", "run", "login", "status", "skills", "sessions"];

fn main() -> ExitCode {
    // reqwest and tokio-tungstenite are built without a crypto provider, so rustls uses
    // ring through this default. Without it reqwest would pull in aws-lc, which needs cmake.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("no crypto provider is installed before main");

    let first = std::env::args().nth(1);
    match first.as_deref() {
        Some("--version") => {
            println!("{NAME} {}", identity::VERSION);
            ExitCode::SUCCESS
        }
        Some(command) if SUBCOMMANDS.contains(&command) => {
            eprintln!("{NAME} {command}: not implemented yet");
            ExitCode::FAILURE
        }
        _ => {
            eprintln!(
                "usage: {NAME} --version | {NAME} <{}> ...",
                SUBCOMMANDS.join("|")
            );
            ExitCode::from(2)
        }
    }
}
