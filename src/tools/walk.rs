//! The walk of `grep`, `find` and `ls`: what a folder holds, sorted by name, without what
//! `.gitignore`, `.ignore` and git's excludes skip.
//!
//! It uses the rules of the `ignore` crate and gives what a walk of that crate gives, which a test
//! compares on random folders. That walk looks for 5 files in every folder. This one takes from the
//! folder's listing which of them exist, so it misses one that appears after the listing. It reads
//! git's rules only inside a repository, where alone they apply. It leaves out those of a worktree
//! whose `commondir` starts with an empty line.

use std::cell::LazyCell;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileType};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock as OnceCell};

use ignore::Match;
use ignore::overrides::Override;

use super::Private;
use super::crowd;
use super::ignore_file::{IgnoreFile, user_excludes};

/// The files that say what a walk skips, and what makes a folder a repository.
const IGNORE: &str = ".ignore";
const GIT_IGNORE: &str = ".gitignore";
const GIT: &str = ".git";
const JJ: &str = ".jj";

/// A walk of a folder that skips what `.gitignore` (and `.ignore`, and git's excludes) skip,
/// keeps dotfiles, and visits entries sorted by name, a folder before what it holds. As in ripgrep,
/// `.gitignore` applies only inside a git repository, so a `~/.gitignore` of a dotfiles setup does
/// not hide other folders. It follows no symlink but the folder itself, and leaves out the private
/// paths and what cannot be read.
pub struct Walk {
    common: Arc<Common>,
    rules: Vec<Arc<Rules>>,
    /// How many folders are around this walk, which is then one of a part.
    outside: usize,
    enter: bool,
    path: PathBuf,
    open: Vec<Vec<(OsString, FileType)>>,
}

struct Common {
    private: Private,
    globs: Override,
    skip_git: bool,
    max_depth: usize,
    root: PathBuf,
    real_root: OnceCell<PathBuf>,
    user_excludes: OnceCell<IgnoreFile>,
}

/// A folder to walk, or the rest of one.
pub struct Part {
    path: PathBuf,
    rest: Option<Vec<(OsString, FileType)>>,
    rules: Vec<Arc<Rules>>,
    outside: usize,
}

/// A path under the walked folder.
pub struct Entry<'a> {
    pub path: &'a Path,
    pub name: OsString,
    pub kind: FileType,
}

/// What the ignore files of 1 folder say.
struct Rules {
    /// How many folders were in `Walk::open` with this one, 0 for a folder above the walked one.
    depth: usize,
    /// Whether the folder is a repository, where the rules of git from the folders above end.
    is_repository: bool,
    /// Whether it is one or lies in one.
    in_repository: bool,
    ignore: IgnoreFile,
    git_ignore: IgnoreFile,
    git_exclude: IgnoreFile,
}

impl Walk {
    /// All of `root` but `.git` folders. `globs` decide before the ignore rules.
    pub fn all(root: &Path, private: Private, globs: Override) -> Walk {
        Walk::of(root, private, globs, true, usize::MAX)
    }

    /// Only the entries of `root` itself.
    pub fn folder(root: &Path, private: Private) -> Walk {
        Walk::of(root, private, Override::empty(), false, 1)
    }

    fn of(
        root: &Path,
        private: Private,
        globs: Override,
        skip_git: bool,
        max_depth: usize,
    ) -> Walk {
        Walk {
            common: Arc::new(Common {
                private,
                globs,
                skip_git,
                max_depth,
                root: root.to_owned(),
                real_root: OnceCell::new(),
                user_excludes: OnceCell::new(),
            }),
            rules: Vec::new(),
            outside: 0,
            enter: true,
            path: root.to_owned(),
            open: Vec::new(),
        }
    }

    /// What is left, in its order.
    pub fn parts(&mut self) -> Vec<Part> {
        let mut parts = Vec::new();
        if std::mem::take(&mut self.enter) {
            parts.push(self.part());
        }
        self.path.pop();
        while let Some(rest) = self.open.pop() {
            let depth = self.outside + self.open.len() + 1;
            parts.push(Part {
                path: self.path.clone(),
                rest: Some(rest),
                rules: self.rules.clone(),
                outside: depth - 1,
            });
            self.rules.pop_if(|rules| rules.depth == depth);
            self.path.pop();
        }
        parts
    }

    /// The folder that the last entry is, which this walk then leaves out.
    pub fn part(&mut self) -> Part {
        self.enter = false;
        Part {
            path: self.path.clone(),
            rest: None,
            rules: self.rules.clone(),
            outside: self.outside + self.open.len(),
        }
    }

    /// A walk of `part` alone.
    pub fn walk(&self, part: Part) -> Walk {
        let mut path = part.path;
        let enter = part.rest.is_none();
        if !enter {
            path.push("x");
        }
        Walk {
            common: self.common.clone(),
            rules: part.rules,
            outside: part.outside,
            enter,
            path,
            open: part.rest.into_iter().collect(),
        }
    }

    pub fn empty(&self) -> Walk {
        Walk {
            common: self.common.clone(),
            rules: Vec::new(),
            outside: 0,
            enter: false,
            path: PathBuf::new(),
            open: Vec::new(),
        }
    }

    fn list(&self) -> Option<Vec<(OsString, FileType)>> {
        let mut entries: Vec<(OsString, FileType)> = fs::read_dir(&self.path)
            .ok()?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                Some((entry.file_name(), entry.file_type().ok()?))
            })
            .collect();
        entries.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
        Some(entries)
    }

    /// Opens the folder at `path`. `false` when it cannot be read.
    fn enter(&mut self) -> bool {
        let Some(entries) = crowd::timed(0, || self.list()) else {
            return false;
        };
        // In any case, since Windows finds a file in any.
        let has = |name: &str| (entries.iter()).any(|(entry, _)| entry.eq_ignore_ascii_case(name));
        let is_repository = is_repository(&self.path, has);
        if self.open.is_empty() && self.outside == 0 {
            self.read_rules_above(is_repository);
        }
        let in_repository = is_repository || self.in_repository();
        let depth = self.outside + self.open.len() + 1;
        let rules = crowd::timed(1, || {
            Rules::read(&self.path, depth, is_repository, in_repository, has)
        });
        self.add_rules(rules);
        self.open.push(entries);
        true
    }

    pub fn next_entry(&mut self) -> Option<Entry<'_>> {
        // `path` names the last entry here, or the folder in `open` that was just opened.
        let mut at_folder = std::mem::take(&mut self.enter) && self.enter();
        loop {
            if !std::mem::take(&mut at_folder) {
                self.path.pop();
            }
            let Some((name, kind)) = self.open.last_mut()?.pop() else {
                let depth = self.outside + self.open.len();
                self.open.pop();
                self.rules.pop_if(|rules| rules.depth == depth);
                continue;
            };
            self.path.push(&name);
            if !crowd::timed(2, || self.skips(&self.path, &name, kind)) {
                self.enter = kind.is_dir() && self.open.len() < self.common.max_depth;
                return Some(Entry {
                    path: &self.path,
                    name,
                    kind,
                });
            }
        }
    }

    /// Reads the rules of the folders above `root`, which `is_repository` or not.
    fn read_rules_above(&mut self, is_repository: bool) {
        let Ok(real_root) = self.common.root.canonicalize() else {
            return;
        };
        let any = |_: &str| true;
        let above: Vec<&Path> = real_root.ancestors().skip(1).collect();
        // The nearest one is the one whose rules of git apply.
        let repository = match is_repository {
            true => None,
            false => above
                .iter()
                .position(|folder| self::is_repository(folder, any)),
        };
        for (at, folder) in above.iter().enumerate().rev() {
            let in_repository = repository.is_some_and(|repository| at <= repository);
            let is_repository = repository == Some(at);
            self.add_rules(Rules::read(folder, 0, is_repository, in_repository, any));
        }
        let _ = self.common.real_root.set(real_root.clone());
    }

    fn add_rules(&mut self, rules: Rules) {
        let files = [&rules.ignore, &rules.git_ignore, &rules.git_exclude];
        if rules.is_repository || files.iter().any(|file| !file.is_empty()) {
            self.rules.push(Arc::new(rules));
        }
    }

    fn in_repository(&self) -> bool {
        self.rules.last().is_some_and(|rules| rules.in_repository)
    }

    fn skips(&self, path: &Path, name: &OsString, kind: FileType) -> bool {
        self.is_ignored(path, name, kind.is_dir())
            || self.common.skip_git && name == GIT
            || self.common.private.hides(path)
    }

    /// Whether the globs or the ignore files leave out `path`. Any `.ignore` counts before any
    /// `.gitignore`, then git's excludes of the repository and of the user, and among files of 1
    /// kind the innermost.
    fn is_ignored(&self, path: &Path, name: &OsStr, is_dir: bool) -> bool {
        let chosen = self.common.globs.matched(path, is_dir);
        if !chosen.is_none() {
            return chosen.is_ignore();
        }
        let real_path = LazyCell::new(|| {
            let inside = path.strip_prefix(&self.common.root).unwrap_or(path);
            self.common
                .real_root
                .get()
                .unwrap_or(&self.common.root)
                .join(inside)
        });
        let (mut ignore, mut git_ignore, mut exclude) = (Match::None, Match::None, Match::None);
        let mut left_repository = false;
        for rules in self.rules.iter().rev() {
            let path = || match rules.depth {
                0 => real_path.as_path(),
                _ => path,
            };
            if ignore.is_none() {
                ignore = rules.ignore.matched(name, is_dir, path);
            }
            if git_ignore.is_none() && !left_repository {
                git_ignore = rules.git_ignore.matched(name, is_dir, path);
            }
            if exclude.is_none() && !left_repository {
                exclude = rules.git_exclude.matched(name, is_dir, path);
            }
            left_repository |= rules.is_repository;
        }
        let mut found = ignore.or(git_ignore).or(exclude);
        if found.is_none() && self.in_repository() {
            let excludes = self.common.user_excludes.get_or_init(user_excludes);
            found = excludes.matched(name, is_dir, || path);
        }
        found.is_ignore()
    }
}

impl Rules {
    /// Reads the ignore files of `folder`, of git's only what applies in a repository. `has` says
    /// whether the folder may hold a file of that name.
    fn read(
        folder: &Path,
        depth: usize,
        is_repository: bool,
        in_repository: bool,
        has: impl Fn(&str) -> bool,
    ) -> Rules {
        let file = |applies: bool, name: &str| match applies && has(name) {
            true => IgnoreFile::read(folder, &folder.join(name)),
            false => IgnoreFile::default(),
        };
        let git = match is_repository && has(GIT) {
            true => shared_git_folder(&folder.join(GIT)),
            false => None,
        };
        Rules {
            depth,
            is_repository,
            in_repository,
            ignore: file(true, IGNORE),
            git_ignore: file(in_repository, GIT_IGNORE),
            git_exclude: git.map_or_else(IgnoreFile::default, |git| {
                IgnoreFile::read(folder, &git.join("info/exclude"))
            }),
        }
    }
}

fn is_repository(folder: &Path, has: impl Fn(&str) -> bool) -> bool {
    [GIT, JJ]
        .into_iter()
        .any(|name| has(name) && folder.join(name).exists())
}

/// The folder that all worktrees of the repository with `git`, its `.git`, share. In a worktree
/// `.git` is a file that names the worktree's own folder, and that one names the shared one.
fn shared_git_folder(git: &Path) -> Option<PathBuf> {
    if !git.is_file() {
        return Some(git.to_owned());
    }
    let first_line = |file: &Path| {
        let mut lines = BufReader::new(File::open(file).ok()?).lines();
        lines.next()?.ok().filter(|line| !line.is_empty())
    };
    let own = PathBuf::from(first_line(git)?.strip_prefix("gitdir: ")?);
    let shared = first_line(&own.join("commondir"))?;
    Some(match shared.starts_with('.') {
        true => own.join(shared),
        false => shared.into(),
    })
}

#[cfg(test)]
mod tests {
    use ignore::overrides::OverrideBuilder;

    use super::*;
    use crate::tools::test_support::{Numbers, Scratch, write_file};

    /// Fills `folder` with folders and files that ignore some of each other, and some repositories.
    fn fill(folder: &Path, depth: usize, numbers: &mut Numbers) {
        let names = ["a", "b.rs", "c.log", ".d", "e e", "target", "B", "a.rs"];
        for name in names {
            match numbers.below(4) {
                0 | 1 if depth < 4 => {
                    let inner = folder.join(name);
                    fs::create_dir(&inner).unwrap();
                    fill(&inner, depth + 1, numbers);
                }
                2 => write_file(&folder.join(name), ""),
                _ => {}
            }
        }
        let rules = [
            "*.log",
            "a",
            "/a",
            "target/",
            "!b.rs",
            "*",
            "!*.rs",
            "a/b.rs",
            "**/B",
            ".d",
            "e*",
            "[",
            "!a",
            "/b.rs",
            "!target/",
            "[ab]*",
            "*.l[!a]g",
            "a/**",
            "**/a/*.rs",
            "e\\ e",
            "e e ",
            "{a,.d}",
            "A.rs",
            "/*/a",
            "t*t",
            "?",
        ];
        for file in [IGNORE, GIT_IGNORE] {
            if numbers.below(4) == 0 {
                let lines = [0; 3].map(|_| numbers.pick(&rules));
                write_file(&folder.join(file), lines.join("\n"));
            }
        }
        match numbers.below(12) {
            0 | 1 => {
                fs::create_dir_all(folder.join(".git/info")).unwrap();
                write_file(&folder.join(".git/info/exclude"), numbers.pick(&rules));
            }
            2 => fs::create_dir(folder.join(JJ)).unwrap(),
            3 => {
                let own = folder.join("own");
                fs::create_dir_all(own.join("shared/info")).unwrap();
                let ends = ["\n", "\r\n", "", "\r"];
                let shared = format!("./shared{}", numbers.pick(&ends));
                write_file(&own.join("commondir"), shared);
                write_file(&own.join("shared/info/exclude"), numbers.pick(&rules));
                let git = format!("gitdir: {}{}", own.display(), numbers.pick(&ends));
                write_file(&folder.join(GIT), git);
            }
            _ => {}
        }
    }

    #[test]
    fn a_walk_gives_what_a_walk_of_the_ignore_crate_gives() {
        let scratch = Scratch::new();
        let mut numbers = Numbers(7);
        let mut seen = 0;
        for tree in 0..60 {
            let top = scratch.path(&tree.to_string());
            fs::create_dir(&top).unwrap();
            fill(&top, 0, &mut numbers);
            for inner in ["", "a", "a/a", "target"] {
                let root: PathBuf = top.join(inner).components().collect();
                let globs: [&[&str]; 4] = [&[], &["*.rs"], &["!a", "!*.log"], &["**/B", "c.log"]];
                for globs in globs {
                    let mut chosen = OverrideBuilder::new(&root);
                    for glob in globs {
                        chosen.add(glob).unwrap();
                    }
                    let chosen = chosen.build().unwrap();
                    let expected = ignore::WalkBuilder::new(&root)
                        .overrides(chosen.clone())
                        .hidden(false)
                        .sort_by_file_name(|a, b| a.cmp(b))
                        .filter_entry(|entry| entry.file_name() != GIT)
                        .build();
                    let expected: Vec<PathBuf> = expected
                        .filter_map(|entry| Some(entry.ok()?.into_path()))
                        .filter(|path| *path != root)
                        .collect();
                    let mut walk = Walk::all(&root, Private::of_prompt(&[]), chosen);
                    let mut walked = Vec::new();
                    while let Some(entry) = walk.next_entry() {
                        walked.push(entry.path.to_owned());
                    }
                    assert_eq!(walked, expected, "{} {globs:?}", root.display());
                    seen += walked.len();
                }
            }
        }
        assert!(seen > 1000, "{seen}");
    }
}
