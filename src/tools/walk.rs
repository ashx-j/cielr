//! The walk of `grep`, `find` and `ls`: what a folder holds, sorted by name, without what
//! `.gitignore`, `.ignore` and git's excludes skip.
//!
//! It gives what a walk of the `ignore` crate gives, whose rules it uses and a test compares it
//! with. That walk looks for 5 files in every folder. This one takes from the folder's listing
//! which of them exist, and reads git's rules only inside a repository, where alone they apply.

use std::cell::OnceCell;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::Override;

use super::Private;
use super::folder::{Folder, Kind};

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
    private: Private,
    /// Globs that decide before any ignore rule.
    globs: Override,
    skip_git: bool,
    max_depth: usize,
    root: PathBuf,
    /// `root` with its symlinks followed, which the rules of the folders above it are for.
    real_root: PathBuf,
    /// The rules of the folders above `root`, then of the folders in `open`, the innermost last.
    /// Folders without any are left out.
    rules: Vec<Rules>,
    /// The user's own git excludes, read when a path in a repository needs them.
    user_excludes: OnceCell<Gitignore>,
    /// The folder the last entry named, which comes next.
    enter: Option<PathBuf>,
    /// The folder being read and the ones around it.
    open: Vec<Open>,
}

/// A path under the walked folder.
pub struct Entry {
    pub path: PathBuf,
    pub name: OsString,
    pub kind: Kind,
}

struct Open {
    folder: Folder,
    /// The entries still to visit, the next one last.
    entries: Vec<(OsString, Kind)>,
}

/// What the ignore files of 1 folder say.
struct Rules {
    /// How many folders were in `Walk::open` with this one, 0 for a folder above the walked one.
    depth: usize,
    /// Whether the folder is a repository, where the rules of git from the folders above end.
    is_repository: bool,
    /// Whether it is one or lies in one.
    in_repository: bool,
    ignore: Gitignore,
    git_ignore: Gitignore,
    git_exclude: Gitignore,
}

impl Walk {
    /// All of `root` but `.git` folders. `globs` decide before the ignore rules.
    pub fn all(root: &Path, private: Private, globs: Override) -> Walk {
        Walk {
            private,
            globs,
            skip_git: true,
            max_depth: usize::MAX,
            root: root.to_owned(),
            real_root: PathBuf::new(),
            rules: Vec::new(),
            user_excludes: OnceCell::new(),
            enter: Some(root.to_owned()),
            open: Vec::new(),
        }
    }

    /// Only the entries of `root` itself.
    pub fn folder(root: &Path, private: Private) -> Walk {
        Walk {
            skip_git: false,
            max_depth: 1,
            ..Walk::all(root, private, Override::empty())
        }
    }

    /// Opens the file that the last entry named.
    pub fn open(&self, entry: &Entry) -> io::Result<File> {
        match self.open.last() {
            Some(open) => open.folder.open(&entry.name, &entry.path),
            None => File::open(&entry.path),
        }
    }

    fn enter(&mut self, path: PathBuf) {
        let depth = self.open.len() + 1;
        let parent = self.open.last().map(|open| &open.folder);
        let Ok((folder, mut entries)) = Folder::read(parent, path, depth) else {
            return;
        };
        let path = &folder.path;
        entries.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
        // In any case, since Windows finds a file in any.
        let has = |name: &str| (entries.iter()).any(|(entry, _)| entry.eq_ignore_ascii_case(name));
        let is_repository = is_repository(path, has);
        if self.open.is_empty() {
            self.read_rules_above(is_repository);
        }
        let in_repository = is_repository || self.in_repository();
        self.add_rules(Rules::read(path, depth, is_repository, in_repository, has));
        self.open.push(Open { folder, entries });
    }

    /// Reads the rules of the folders above `root`, which `is_repository` or not.
    fn read_rules_above(&mut self, is_repository: bool) {
        let Ok(real_root) = self.root.canonicalize() else {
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
        self.real_root = real_root;
    }

    fn add_rules(&mut self, rules: Rules) {
        let files = [&rules.ignore, &rules.git_ignore, &rules.git_exclude];
        if rules.is_repository || files.iter().any(|file| !file.is_empty()) {
            self.rules.push(rules);
        }
    }

    fn in_repository(&self) -> bool {
        self.rules.last().is_some_and(|rules| rules.in_repository)
    }

    fn skips(&self, path: &Path, name: &OsString, kind: Kind) -> bool {
        self.is_ignored(path, kind == Kind::Folder)
            || self.skip_git && name == GIT
            || self.private.hides(path)
    }

    /// Whether the globs or the ignore files leave out `path`. Any `.ignore` counts before any
    /// `.gitignore`, then git's excludes of the repository and of the user, and among files of 1
    /// kind the innermost.
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let chosen = self.globs.matched(path, is_dir);
        if !chosen.is_none() {
            return chosen.is_ignore();
        }
        let real_path = match self.rules.first() {
            Some(rules) if rules.depth == 0 => {
                let inside = path.strip_prefix(&self.root).unwrap_or(path);
                self.real_root.join(inside)
            }
            _ => PathBuf::new(),
        };
        let (mut ignore, mut git_ignore, mut exclude) = (Match::None, Match::None, Match::None);
        let mut left_repository = false;
        for rules in self.rules.iter().rev() {
            let path = match rules.depth {
                0 => &real_path,
                _ => path,
            };
            if ignore.is_none() {
                ignore = rules.ignore.matched(path, is_dir);
            }
            if git_ignore.is_none() && !left_repository {
                git_ignore = rules.git_ignore.matched(path, is_dir);
            }
            if exclude.is_none() && !left_repository {
                exclude = rules.git_exclude.matched(path, is_dir);
            }
            left_repository |= rules.is_repository;
        }
        let mut found = ignore.or(git_ignore).or(exclude);
        if found.is_none() && self.in_repository() {
            let excludes = self.user_excludes.get_or_init(|| Gitignore::global().0);
            found = excludes.matched(path, is_dir);
        }
        found.is_ignore()
    }
}

impl Iterator for Walk {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        if let Some(folder) = self.enter.take() {
            self.enter(folder);
        }
        while let Some(open) = self.open.last_mut() {
            let Some((name, kind)) = open.entries.pop() else {
                let depth = self.open.len();
                self.open.pop();
                self.rules.pop_if(|rules| rules.depth == depth);
                continue;
            };
            let path = open.folder.path.join(&name);
            if self.skips(&path, &name, kind) {
                continue;
            }
            if kind == Kind::Folder && self.open.len() < self.max_depth {
                self.enter = Some(path.clone());
            }
            return Some(Entry { path, name, kind });
        }
        None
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
            true => ignore_file(folder, &folder.join(name)),
            false => Gitignore::empty(),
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
            git_exclude: git.map_or_else(Gitignore::empty, |git| {
                ignore_file(folder, &git.join("info/exclude"))
            }),
        }
    }
}

fn is_repository(folder: &Path, has: impl Fn(&str) -> bool) -> bool {
    [GIT, JJ]
        .into_iter()
        .any(|name| has(name) && folder.join(name).exists())
}

/// The rules in `file` for what `folder` holds. A file or line that cannot be read adds none.
fn ignore_file(folder: &Path, file: &Path) -> Gitignore {
    let mut rules = GitignoreBuilder::new(folder);
    rules.add(file);
    rules.build().unwrap_or_else(|_| Gitignore::empty())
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
    use std::fs;

    use super::*;
    use crate::tools::test_support::{Scratch, write_file};

    /// Numbers that are the same in every run.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, end: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as usize % end
        }

        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.below(from.len())]
        }
    }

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
            "*.log", "a", "/a", "target/", "!b.rs", "*", "!*.rs", "a/b.rs", "**/B", ".d", "e*", "[",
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
                let expected = ignore::WalkBuilder::new(&root)
                    .hidden(false)
                    .sort_by_file_name(|a, b| a.cmp(b))
                    .filter_entry(|entry| entry.file_name() != GIT)
                    .build();
                let expected: Vec<PathBuf> = expected
                    .filter_map(|entry| Some(entry.ok()?.into_path()))
                    .filter(|path| *path != root)
                    .collect();
                let private = Private::of_prompt(&[]);
                let walk = Walk::all(&root, private, Override::empty());
                let walked: Vec<PathBuf> = walk.map(|entry| entry.path).collect();
                assert_eq!(walked, expected, "{}", root.display());
                seen += walked.len();
            }
        }
        assert!(seen > 1000, "{seen}");
    }

    #[test]
    fn a_walk_opens_every_file_also_deeper_than_it_keeps_folders_open() {
        let scratch = Scratch::new();
        let mut folder = scratch.0.clone();
        let depth = 70;
        for level in 0..depth {
            folder.push("d");
            fs::create_dir(&folder).unwrap();
            // Before and after the folder inside.
            for name in ["a", "z"] {
                write_file(&folder.join(name), format!("{name}{level}"));
            }
        }
        let mut walk = Walk::all(&scratch.0, Private::of_prompt(&[]), Override::empty());
        let mut read = Vec::new();
        while let Some(entry) = walk.next() {
            if entry.kind == Kind::File {
                read.push(io::read_to_string(walk.open(&entry).unwrap()).unwrap());
            }
        }
        let down = (0..depth).map(|level| format!("a{level}"));
        let up = (0..depth).rev().map(|level| format!("z{level}"));
        assert_eq!(read, down.chain(up).collect::<Vec<_>>());
    }
}
