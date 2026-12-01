//! The harness's name, in one place. Everything that prints the name, finds cielR's
//! folder or reads its environment variables takes it from here.
#![expect(
    dead_code,
    reason = "the home folder and environment are used once the subcommands exist"
)]

/// Binary name. Also the `name` field of the status document, which Ciel checks.
pub const NAME: &str = "cielr";

/// Crate version, printed by `cielr --version` and reported in the status document.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// cielR's folder under the user's home directory, unless `HOME_ENV` moves it.
pub const HOME_DIR: &str = ".cielr";

/// Prefix of every environment variable cielR reads for itself.
pub const ENV_PREFIX: &str = "CIELR_";

/// Environment variable that replaces `~/.cielr`.
pub const HOME_ENV: &str = "CIELR_HOME";
