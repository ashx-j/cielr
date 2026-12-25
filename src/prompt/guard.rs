//! Which instruction, skill and command files may load. A repository can hold a link under the name
//! of such a file, and its target would go to the provider with the thread's first prompt.

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};

use super::instructions::{Homes, real, repo_root};
use crate::identity;
use crate::limits::NOT_LOADED_MAX;
use crate::tools::{Private, leads_out};

/// The rules for a thread's files, and the files they kept from loading. Resolving paths reads the
/// file system, so its functions block.
pub struct Guard {
    /// The thread's folder, cielR's and the user's home folder, with their symlinks resolved.
    pub cwd: PathBuf,
    pub cielr: PathBuf,
    pub user: Option<PathBuf>,
    /// The repository `cwd` is in.
    pub repo: Option<PathBuf>,
    /// Resolved for the first file that exists.
    private: OnceCell<Private>,
    /// The user's own files and folders, which may lead anywhere but to a private path.
    own: Vec<PathBuf>,
    /// The repository, or the thread's folder outside of one and when it is the home folder.
    project: PathBuf,
    refused: RefCell<Vec<String>>,
}

impl Guard {
    pub fn new(cwd: &Path, homes: &Homes) -> Guard {
        let cielr = real(&homes.cielr);
        let user = homes.user.as_deref().map(real);
        let cwd = real(cwd);
        let repo = repo_root(&cwd).map(Path::to_owned);
        let mut own = ["AGENTS.md", "skills", "commands"]
            .map(|name| cielr.join(name))
            .to_vec();
        if let Some(user) = &user {
            let claude = user.join(".claude");
            own.extend(["CLAUDE.md", "skills", "commands"].map(|name| claude.join(name)));
            own.push(user.join(".agents").join("skills"));
        }
        // With dotfiles in git, the home folder is a repository around every other project.
        let project = repo.as_ref().filter(|repo| Some(*repo) != user.as_ref());
        let project = project.unwrap_or(&cwd).to_owned();
        // A repository cloned into `~/.claude/skills` is still a project's.
        own.retain(|own| !project.starts_with(own));
        Guard {
            cwd,
            cielr,
            user,
            repo,
            private: OnceCell::new(),
            own,
            project,
            refused: RefCell::default(),
        }
    }

    fn private(&self) -> &Private {
        self.private.get_or_init(|| {
            let mut allowed = vec![self.cielr.join("AGENTS.md")];
            // Another cielR home can link to the file of the default one.
            let default = self
                .user
                .as_deref()
                .map(|user| user.join(identity::HOME_DIR));
            allowed.extend(default.map(|cielr| cielr.join("AGENTS.md")));
            // A link in its place could lead to `auth.json`.
            allowed.retain(|file| !file.is_symlink());
            allowed.extend(["skills", "commands"].map(|name| self.cielr.join(name)));
            Private::of_prompt(&allowed)
        })
    }

    /// Whether the file at `path` may not load: it leads to a private path, or it is a project's
    /// and leads out of the project to a file that is no `.md` file. A missing file is not refused.
    pub fn refuses(&self, path: &Path) -> bool {
        let is_own = || self.own.iter().any(|own| path.starts_with(own));
        let refused = path.exists()
            && (self.private().denies(path) || (!is_own() && leads_out(path, &self.project)));
        if refused {
            let path = path.display().to_string();
            let mut refused = self.refused.borrow_mut();
            if refused.len() < NOT_LOADED_MAX && !refused.contains(&path) {
                refused.push(path);
            }
        }
        refused
    }

    /// The files `refuses` refused, at most `NOT_LOADED_MAX`.
    pub fn into_refused(self) -> Vec<String> {
        self.refused.into_inner()
    }
}
