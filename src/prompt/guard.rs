//! Which instruction, skill and command files may load. A repository can hold a link under the name
//! of such a file, and its target would go to the provider with the thread's first prompt.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use super::instructions::{Homes, real, repo_root};
use crate::identity;
use crate::limits::NOT_LOADED_MAX;
use crate::tools::{Private, leads_out};

/// The rules for a thread's files, and the files they kept from loading. Resolving paths reads the
/// file system, so its functions block.
pub struct Guard {
    private: Private,
    /// The user's own files and folders, which may lead anywhere but to a private path.
    own: Vec<PathBuf>,
    /// The repository, or the thread's folder outside of one and when it is the home folder.
    project: PathBuf,
    refused: RefCell<Vec<String>>,
}

impl Guard {
    pub fn new(cwd: &Path, homes: &Homes) -> Guard {
        let cielr = real(&homes.cielr);
        let own_folders = [cielr.join("skills"), cielr.join("commands")];
        let mut own = vec![cielr.join("AGENTS.md")];
        // Another cielR home can link to the file of the default one.
        let mut global = own.clone();
        if let Some(user) = &homes.user {
            let user = real(user);
            global.push(user.join(identity::HOME_DIR).join("AGENTS.md"));
            let claude = user.join(".claude");
            own.extend(["CLAUDE.md", "skills", "commands"].map(|name| claude.join(name)));
            own.push(user.join(".agents").join("skills"));
        }
        // A link in its place could lead to `auth.json`.
        global.retain(|file| !file.is_symlink());
        global.extend_from_slice(&own_folders);
        own.extend(own_folders);
        let cwd = real(cwd);
        let home = homes.user.as_deref().map(real);
        // With dotfiles in git, the home folder is a repository around every other project.
        let project = repo_root(&cwd).filter(|root| Some(*root) != home.as_deref());
        let project = project.unwrap_or(&cwd).to_owned();
        // A repository cloned into `~/.claude/skills` is still a project's.
        own.retain(|own| !project.starts_with(own));
        Guard {
            private: Private::of_prompt(&global),
            own,
            project,
            refused: RefCell::default(),
        }
    }

    /// Whether the file at `path` may not load: it leads to a private path, or it is a project's
    /// and leads out of the project to a file that is no `.md` file. A missing file is not refused.
    pub fn refuses(&self, path: &Path) -> bool {
        let is_own = || self.own.iter().any(|own| path.starts_with(own));
        let refused = path.exists()
            && (self.private.denies(path) || (!is_own() && leads_out(path, &self.project)));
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
