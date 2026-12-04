//! The paths the file tools never read, write or list: cielR's own folder (`CIELR_HOME` and
//! `~/.cielr`), which holds `auth.json`, the sessions and the `--print` folders, and the 2
//! sign-in files cielR promises never to read, `~/.claude/.credentials.json` and
//! `~/.codex/auth.json`. The thread's own output folder is the one exception, so `read` can
//! open a cut command's full output.
//!
//! The check compares real paths, with symlinks resolved, so a `~/` path, a `../` path and a
//! link into the folder all fail. `bash` runs any command with the user's rights and cannot be
//! confined this way. `cielr run --read-only` does not offer it.

use std::path::{Component, Path, PathBuf};

use super::ToolContext;
use crate::identity;

/// The private paths of one call. Resolving them reads the file system, so `check` and
/// `hides` block.
pub struct Private {
    denied: Vec<PathBuf>,
    own_output: PathBuf,
}

impl Private {
    /// The private paths, from the environment as the process has it.
    pub fn of(ctx: &ToolContext) -> Private {
        let mut denied: Vec<PathBuf> = identity::home().into_iter().collect();
        if let Some(user) = std::env::home_dir() {
            denied.push(user.join(identity::HOME_DIR));
            denied.push(user.join(".claude").join(".credentials.json"));
            denied.push(user.join(".codex").join("auth.json"));
        }
        Private {
            denied,
            own_output: ctx.output_dir.clone(),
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
    /// private path is resolved, so most entries cost no system call.
    pub fn hides(&self, path: &Path) -> bool {
        let named = |private: &PathBuf| {
            private
                .file_name()
                .is_some_and(|name| Some(name) == path.file_name())
        };
        self.denied.iter().any(named) && self.denies(path)
    }

    fn denies(&self, path: &Path) -> bool {
        let path = real(path);
        if path.starts_with(real(&self.own_output)) {
            return false;
        }
        self.denied
            .iter()
            .any(|private| path.starts_with(real(private)))
    }
}

/// `path` with every symlink resolved. A path that does not exist yet is the real path of its
/// deepest existing folder, followed by the missing rest with its `..` parts applied, which is
/// where a write would create it.
fn real(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut missing = Vec::new();
    let mut real = loop {
        if let Ok(real) = existing.canonicalize() {
            break real;
        }
        let Some(parent) = existing.parent() else {
            break existing.to_path_buf();
        };
        missing.extend(existing.components().next_back());
        existing = parent;
    };
    for part in missing.into_iter().rev() {
        match part {
            Component::ParentDir => {
                real.pop();
            }
            Component::Normal(name) => real.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    real
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::Scratch;

    /// A private folder `cielr` holding `auth.json`, with its own output folder inside it.
    fn private(scratch: &Scratch) -> Private {
        std::fs::create_dir_all(scratch.path("cielr/sessions/a.out")).unwrap();
        std::fs::write(scratch.path("cielr/auth.json"), "{}").unwrap();
        Private {
            denied: vec![scratch.path("cielr")],
            own_output: scratch.path("cielr/sessions/a.out"),
        }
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
    fn the_threads_own_output_is_readable() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        let log = scratch.path("cielr/sessions/a.out/call_1.log");
        assert!(private.check(&log, "x").is_ok());
        let other = scratch.path("cielr/sessions/b.out/call_1.log");
        assert!(private.check(&other, "x").is_err());
    }
}
