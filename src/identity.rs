//! The harness's name, in one place. Everything that prints the name, finds cielR's
//! folder or reads its environment variables takes it from here.
#![expect(
    dead_code,
    reason = "the environment prefix is used once the subcommands exist"
)]

use std::io;
use std::path::PathBuf;

/// Binary name. Also the `name` field of the status document, which Ciel checks.
pub const NAME: &str = "cielr";

/// The name as people read it, sent to OpenAI as `agent_name_hint` at a first sign-in.
pub const DISPLAY_NAME: &str = "cielR";

/// Crate version, printed by `cielr --version` and reported in the status document.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The version of the wire, `wireVersion` in the status document and the `initialize` answer
/// ("Wire fixtures" in `reference/contract.md`).
pub const WIRE_VERSION: u32 = {
    let file = include_str!("../reference/wire/VERSION");
    match u32::from_str_radix(file.trim_ascii(), 10) {
        Ok(version) => version,
        Err(_) => panic!("reference/wire/VERSION holds no number"),
    }
};

/// cielR's folder under the user's home directory, unless `HOME_ENV` moves it.
pub const HOME_DIR: &str = ".cielr";

/// Prefix of every environment variable cielR reads for itself.
pub const ENV_PREFIX: &str = "CIELR_";

/// Environment variable that replaces `~/.cielr`.
pub const HOME_ENV: &str = "CIELR_HOME";

/// The Claude route's `claude` binary. An empty value counts as unset ("Environment" in
/// `reference/contract.md`).
pub const CLAUDE_PATH_ENV: &str = "CIELR_CLAUDE_PATH";

/// The Claude route's Claude config folder. An empty value counts as unset.
pub const CLAUDE_CONFIG_DIR_ENV: &str = "CIELR_CLAUDE_CONFIG_DIR";

/// The `bash.exe` the `bash` tool runs on Windows, in place of the one cielR finds. An empty
/// value counts as unset.
#[cfg(windows)]
pub const BASH_PATH_ENV: &str = "CIELR_BASH_PATH";

/// `on` or `off`: whether route `chatgpt` sends a turn's requests over a WebSocket.
pub const WEBSOCKET_ENV: &str = "CIELR_WEBSOCKET";

/// What counts without `WEBSOCKET_ENV`.
const WEBSOCKET_DEFAULT: bool = false;

#[cfg(test)]
pub use crate::endpoints::TEST_RESPONSES_URL_ENV;

/// Test builds only: the start of the variables that set up a live run of the Auto reviewer's
/// test cases (`approvals::cases`).
#[cfg(test)]
pub const REVIEW_CASES_ENV_PREFIX: &str = "CIELR_REVIEW_";

/// Test builds only: a fake Anthropic server for the Claude Code that tests start, which gets
/// it as `ANTHROPIC_BASE_URL`. Release builds never read it.
#[cfg(test)]
pub const TEST_ANTHROPIC_URL_ENV: &str = "CIELR_TEST_ANTHROPIC_URL";

/// Test builds only: how long a warm Claude Code waits for a prompt, in milliseconds. Release
/// builds never read it.
#[cfg(test)]
pub const TEST_CLAUDE_WARM_ENV: &str = "CIELR_TEST_CLAUDE_WARM_MS";

pub fn uses_websocket() -> bool {
    match std::env::var(WEBSOCKET_ENV).as_deref() {
        Ok("on") => true,
        Ok("off") => false,
        _ => WEBSOCKET_DEFAULT,
    }
}

/// cielR's folder: `CIELR_HOME` when set, else `~/.cielr`. Sessions, sign-ins and caches
/// live under it.
pub fn home() -> io::Result<PathBuf> {
    match std::env::var_os(HOME_ENV) {
        Some(dir) if !dir.is_empty() => Ok(dir.into()),
        _ => std::env::home_dir()
            .map(|home| home.join(HOME_DIR))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory")),
    }
}
