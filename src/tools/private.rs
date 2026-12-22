//! The paths the file tools never read, write or list: cielR's own folder (`CIELR_HOME` and
//! `~/.cielr`), which holds `auth.json`, the sessions and the `--print` folders, and the
//! sign-in files cielR promises never to read: `~/.claude/.credentials.json`,
//! `$CIELR_CLAUDE_CONFIG_DIR/.credentials.json`, `~/.codex/auth.json` and
//! `$CODEX_HOME/auth.json`. The thread's own output folder is the one exception, so `read` can
//! open a cut command's full output. The skill and command files a prompt loads are checked
//! the same way, with cielR's own `skills` and `commands` folders as the exceptions.
//!
//! The check compares real paths, with symlinks resolved, dangling ones too, so a `~/` path, a
//! `../` path and a link into the folder all fail. On Windows it ignores case and the dots and
//! spaces Windows drops from the end of a name, and it reads a drive's admin share on any host
//! (`\\localhost\C$\`) as the drive. `bash` runs any command with the user's rights and
//! cannot be confined this way. `cielr run --read-only` does not offer it.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use super::ToolContext;
use crate::{identity, limits};

/// Codex's variable that moves `~/.codex`.
const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// The private paths of one call. Resolving paths reads the file system, so `of`, `check` and
/// `hides` block.
pub struct Private {
    /// The private paths, resolved.
    denied: Vec<PathBuf>,
    /// The last part of each private path, as configured and as resolved. A walk resolves only
    /// an entry with one of these names.
    names: Vec<OsString>,
    /// The folders inside private paths that stay readable, resolved.
    allowed: Vec<PathBuf>,
}

impl Private {
    /// The private paths of a file tool's call.
    pub fn of(ctx: &ToolContext) -> Private {
        Private::new(&private_paths(), std::slice::from_ref(&ctx.output_dir))
    }

    /// The private paths for the skill and command files a prompt loads.
    pub fn of_catalog() -> Private {
        let allowed: Vec<PathBuf> = (identity::home().into_iter())
            .flat_map(|home| [home.join("skills"), home.join("commands")])
            .collect();
        Private::new(&private_paths(), &allowed)
    }

    /// Resolves `paths` and `allowed` once, for every check of the call.
    fn new(paths: &[PathBuf], allowed: &[PathBuf]) -> Private {
        let denied: Vec<PathBuf> = paths.iter().map(|path| real(path)).collect();
        let names = paths
            .iter()
            .chain(&denied)
            .filter_map(|path| path.file_name())
            .map(OsStr::to_owned)
            .collect();
        Private {
            denied,
            names,
            allowed: allowed.iter().map(|path| real(path)).collect(),
        }
    }

    /// Fails when `path` is a private path or lies inside one. `shown` is the path as the
    /// model wrote it.
    pub fn check(&self, path: &Path, shown: &str) -> Result<(), String> {
        match self.denies(path) {
            true => Err(format!(
                "Access denied: {shown} is cielR's or a sign-in's private data"
            )),
            false => Ok(()),
        }
    }

    /// Whether a walk leaves out `path`, and everything under it. Only an entry named like a
    /// private path, as configured or as resolved, is resolved, so most entries cost no
    /// system call.
    pub fn hides(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        self.names.iter().any(|private| same_name(private, name)) && self.denies(path)
    }

    /// Whether `path` is a private path or lies inside one, outside the allowed folders.
    pub fn denies(&self, path: &Path) -> bool {
        let path = real(path);
        !self.allowed.iter().any(|allowed| inside(&path, allowed))
            && self.denied.iter().any(|private| inside(&path, private))
    }
}

/// The private paths, from the environment as the process has it. An empty variable counts as
/// unset.
fn private_paths() -> Vec<PathBuf> {
    let env = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let mut paths: Vec<PathBuf> = identity::home().into_iter().collect();
    if let Some(user) = std::env::home_dir() {
        paths.push(user.join(identity::HOME_DIR));
        paths.push(user.join(".claude").join(".credentials.json"));
        paths.push(user.join(".codex").join("auth.json"));
    }
    paths.extend(env(identity::CLAUDE_CONFIG_DIR_ENV).map(|dir| dir.join(".credentials.json")));
    paths.extend(env(CODEX_HOME_ENV).map(|dir| dir.join("auth.json")));
    paths
}

/// `path` with every symlink resolved. A path that does not exist yet is the real path of its
/// deepest existing folder, followed by the missing rest with its `..` parts applied, which is
/// where a write would create it. A dangling symlink resolves to where it points, followed
/// for at most `limits::SYMLINK_HOPS` links.
pub fn real(path: &Path) -> PathBuf {
    resolve(path, limits::SYMLINK_HOPS)
}

fn resolve(path: &Path, hops: usize) -> PathBuf {
    let mut existing = path;
    let mut missing = Vec::new();
    let mut real = loop {
        if let Ok(real) = existing.canonicalize() {
            break real;
        }
        if hops > 0
            && let Ok(target) = existing.read_link()
        {
            let target = match existing.parent() {
                Some(parent) => parent.join(target),
                None => target,
            };
            break resolve(&target, hops - 1);
        }
        let Some(parent) = existing.parent() else {
            break existing.to_path_buf();
        };
        missing.extend(existing.components().next_back());
        existing = parent;
    };
    let mut missing = missing.into_iter().rev();
    while let Some(part) = missing.next() {
        match part {
            // Back out of a missing folder, so what follows may exist and be a symlink.
            Component::ParentDir => {
                real.pop();
                real.extend(missing);
                return resolve(&real, hops);
            }
            Component::Normal(name) => real.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    real
}

/// Whether the resolved `path` is the resolved `folder` or lies inside it, as the OS matches
/// names.
fn inside(path: &Path, folder: &Path) -> bool {
    if cfg!(windows) {
        windows_parts(path).starts_with(&windows_parts(folder))
    } else {
        path.starts_with(folder)
    }
}

/// Whether 2 file names name the same file, as the OS matches names.
fn same_name(a: &OsStr, b: &OsStr) -> bool {
    if cfg!(windows) {
        windows_parts(Path::new(a)) == windows_parts(Path::new(b))
    } else {
        a == b
    }
}

/// The parts of a resolved Windows path as Windows matches them: lowercase, without the dots
/// and spaces Windows drops from the end of a name, and with a drive's admin share on any
/// host (`\\host\C$\`, `\\?\UNC\host\C$\`) read as the drive. It reads the path as text,
/// so its tests run on every OS.
fn windows_parts(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy();
    let (unc, rest) = match text
        .strip_prefix(r"\\?\")
        .or_else(|| text.strip_prefix(r"\\.\"))
    {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => (true, share),
            None => (false, rest),
        },
        None => match text.strip_prefix(r"\\") {
            Some(share) => (true, share),
            None => (false, &*text),
        },
    };
    let mut parts: Vec<String> = rest
        .split(['\\', '/'])
        .map(|part| part.trim_end_matches(['.', ' ']).to_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if unc && parts.len() >= 2 {
        // `host\share`: an admin share `X$` is drive `X:`, any other share keeps its host.
        let drive = match parts[1].as_bytes() {
            &[letter, b'$'] if letter.is_ascii_alphabetic() => Some(char::from(letter)),
            _ => None,
        };
        match drive {
            Some(drive) => {
                parts[0] = format!("{drive}:");
                parts.remove(1);
            }
            None => parts[0] = format!(r"\\{}", parts[0]),
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::Scratch;

    /// A private folder `cielr` holding `auth.json`, with its own output folder inside it.
    fn private(scratch: &Scratch) -> Private {
        std::fs::create_dir_all(scratch.path("cielr/sessions/a.out")).unwrap();
        std::fs::write(scratch.path("cielr/auth.json"), "{}").unwrap();
        Private::new(
            &[scratch.path("cielr")],
            &[scratch.path("cielr/sessions/a.out")],
        )
    }

    #[test]
    fn a_write_through_a_missing_folder_and_back_is_denied() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        let sneaky = scratch.path("cielr/new/../planted.json");
        assert!(private.check(&sneaky, "x").is_err());
        assert!(private.check(&scratch.path("cielr-other/a"), "x").is_ok());
    }

    #[test]
    fn a_path_that_climbs_out_of_a_missing_folder_is_denied() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        std::fs::create_dir_all(scratch.path("ws")).unwrap();
        let sneaky = scratch.path("ws/missing/../../cielr/x");
        assert!(private.check(&sneaky, "x").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_symlink_after_a_missing_folder_and_back_is_followed() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        std::os::unix::fs::symlink("cielr", scratch.path("escape")).unwrap();
        let sneaky = scratch.path("a/../b/../escape/new/x");
        assert_eq!(
            real(&sneaky),
            real(&scratch.path("cielr")).join("new").join("x")
        );
        assert!(private.check(&sneaky, "x").is_err());
    }

    #[test]
    fn windows_ignores_case_trailing_dots_and_admin_shares() {
        let parts = |path: &str| windows_parts(Path::new(path));
        let home = parts(r"\\?\C:\Users\Ash\.cielr");
        for path in [
            r"\\?\c:\users\ash\.CIELR\auth.json",
            r"\\?\C:\Users\Ash\.cielr. \auth.json",
            r"\\?\UNC\localhost\C$\Users\Ash\.cielr\auth.json",
            r"\\127.0.0.1\c$\Users\Ash\.cielr",
        ] {
            assert!(parts(path).starts_with(&home), "{path}");
        }
        for path in [
            r"\\?\C:\Users\Ash\.cielr-other",
            r"\\?\D:\Users\Ash\.cielr",
            r"\\?\UNC\localhost\Users\Ash\.cielr",
        ] {
            assert!(!parts(path).starts_with(&home), "{path}");
        }
    }

    #[test]
    fn the_threads_own_output_is_readable() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        let log = scratch.path("cielr/sessions/a.out/call_1.log");
        assert!(private.check(&log, "x").is_ok());
        let other = scratch.path("cielr/sessions/b.out/call_1.log");
        assert!(private.check(&other, "x").is_err());
    }
}
