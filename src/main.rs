//! `cielr`: a coding-agent harness that Ciel drives over ACP. See `PLAN.md` and
//! `reference/contract.md` for the commands.

mod acp;
mod approvals;
mod auth;
mod cached;
mod endpoints;
mod engine;
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    path = "heap/none.rs"
)]
mod heap;
mod http;
mod identity;
mod image;
mod kept;
mod limits;
mod mcp;
mod model;
mod proc;
mod project;
mod prompt;
// base64's decoder for wide registers exists on these.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod roots;
mod run;
mod session;
#[cfg(unix)]
mod signals;
mod status;
mod tasks;
mod tls;
mod tools;
mod unread;

use std::process::ExitCode;

use identity::NAME;

#[cfg_attr(all(target_os = "linux", target_arch = "x86_64"), global_allocator)]
static HEAP: heap::Heap = heap::Heap::new();

/// Subcommands of the contract. Each one exits non-zero until its phase builds it.
const SUBCOMMANDS: [&str; 7] = [
    "acp", "run", "login", "logout", "status", "skills", "sessions",
];

fn main() -> ExitCode {
    // Lossy, so a non-UTF-8 argument cannot panic. A session id with one fails as no id.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["acp", rest @ ..] => acp::main(rest),
        ["--version", ..] => {
            println!("{NAME} {}", identity::VERSION);
            ExitCode::SUCCESS
        }
        other => short_command(other),
    }
}

/// The commands that end soon. Not part of `main`, whose code every open thread holds.
#[inline(never)]
fn short_command(args: &[&str]) -> ExitCode {
    match args {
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
