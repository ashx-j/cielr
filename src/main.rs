//! `cielr`: a coding-agent harness that Ciel drives over ACP. See `PLAN.md` and
//! `reference/contract.md` for the commands.

mod acp;
mod approvals;
mod auth;
#[cfg(all(target_env = "musl", not(test)))]
mod code;
mod endpoints;
mod engine;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod heap;
mod identity;
mod limits;
mod mcp;
mod model;
mod proc;
mod prompt;
#[cfg(target_os = "linux")]
mod roots;
mod run;
mod session;
mod status;
mod tools;

use std::process::ExitCode;

use identity::NAME;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[global_allocator]
static HEAP: heap::Heap = heap::Heap::new();

/// Gives free memory back to Linux, for the end of a turn and of other work that needs much.
fn settle_memory() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    HEAP.settle();
}

/// Subcommands of the contract. Each one exits non-zero until its phase builds it.
const SUBCOMMANDS: [&str; 7] = [
    "acp", "run", "login", "logout", "status", "skills", "sessions",
];

fn main() -> ExitCode {
    #[cfg(all(target_env = "musl", not(test)))]
    code::read_ahead();

    // reqwest is built with `rustls-no-provider`, which keeps aws-lc (and cmake) out of the
    // build. rustls then has no crypto provider until this installs ring as the default, and
    // building the first HTTP client would panic without it.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("no crypto provider is installed before main");

    // Lossy, so a non-UTF-8 argument cannot panic. A session id with one fails as no id.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version", ..] => {
            println!("{NAME} {}", identity::VERSION);
            ExitCode::SUCCESS
        }
        ["acp", rest @ ..] => acp::main(rest),
        ["login", rest @ ..] => auth::login::main(rest),
        ["logout", rest @ ..] => auth::login::logout(rest),
        ["run", rest @ ..] => run::main(rest),
        ["skills", rest @ ..] => prompt::catalog::main(rest),
        ["status", rest @ ..] => status::main(rest),
        ["sessions", "delete", id] => delete_session(id),
        ["sessions", "delete", ..] => {
            eprintln!("usage: {NAME} sessions delete <id>");
            ExitCode::from(2)
        }
        [command, ..] if SUBCOMMANDS.contains(command) => {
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

/// `cielr sessions delete <id>`: deletes one session's files now.
fn delete_session(id: &str) -> ExitCode {
    let deleted = identity::home()
        .map_err(session::Error::Io)
        .and_then(|home| session::prune::delete(&home, id));
    match deleted {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{NAME} sessions delete: {error}");
            ExitCode::FAILURE
        }
    }
}
