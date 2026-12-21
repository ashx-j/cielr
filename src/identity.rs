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

/// Tests and `fake-endpoint` builds only: the Responses endpoint, a fake server.
/// `scripts/release.sh` refuses a binary that contains this name.
#[cfg(any(test, feature = "fake-endpoint"))]
pub const TEST_RESPONSES_URL_ENV: &str = "CIELR_TEST_RESPONSES_URL";

/// What replaces OpenAI's own endpoints in tests and `fake-endpoint` builds: a local port
/// nothing can listen on.
pub const CLOSED_ENDPOINT: &str = "http://127.0.0.1:0/";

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
