//! The walk of `grep`, `find` and `ls`: what a folder holds, sorted by name, without what
//! `.gitignore`, `.ignore` and git's excludes skip.
//!
//! It uses the rules of the `ignore` crate and gives what a walk of that crate gives, which a test
//! compares on random folders. That walk looks for 5 files in every folder. This one takes from the
//! folder's listing which of them exist, so it misses one that appears after the listing. It reads
//! git's rules only inside a repository, where alone they apply. It leaves out those of a worktree
//! whose `commondir` starts with an empty line.

use std::cell::{LazyCell, OnceCell};
use std::ffi::{OsStr, OsString};
use std::fs::{self, FileType, ReadDir};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use ignore::Match;
use ignore::overrides::Override;

use super::Private;
use super::ignore_file::{IgnoreFile, user_excludes};
use crate::limits::GIT_FILE_MAX_BYTES;
use crate::project::{check_links, may_follow, read_file};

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
    user_excludes: OnceCell<IgnoreFile>,
    /// The folder the last entry named, which comes next.
    enter: Option<PathBuf>,
    /// The folder being read and the ones around it.
    open: Vec<Folder>,
}

/// A path under the walked folder.
pub struct Entry {
    pub path: PathBuf,
    pub name: OsString,
    pub kind: FileType,
}

struct Folder {
    path: PathBuf,
    /// The entries still to visit, the next one last.
    entries: Vec<(OsString, FileType)>,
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

    /// Only the entries of `root` itself. Fails when it cannot be read.
    pub fn folder(root: &Path, private: Private) -> io::Result<Walk> {
        let listing = fs::read_dir(root)?;
        let mut walk = Walk {
            skip_git: false,
            max_depth: 1,
            enter: None,
            ..Walk::all(root, private, Override::empty())
        };
        walk.open(root.to_owned(), listing);
        Ok(walk)
    }

    fn open(&mut self, path: PathBuf, listing: ReadDir) {
        let mut entries: Vec<(OsString, FileType)> = listing
            .filter_map(|entry| {
                let entry = entry.ok()?;
                Some((entry.file_name(), entry.file_type().ok()?))
            })
            .collect();
        entries.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
        // In any case, since Windows finds a file in any.
        let has = |name: &str| (entries.iter()).any(|(entry, _)| entry.eq_ignore_ascii_case(name));
        let is_repository = is_repository(&path, has);
        if self.open.is_empty() {
            self.read_rules_above(is_repository);
        }
        let in_repository = is_repository || self.in_repository();
        let depth = self.open.len() + 1;
        self.add_rules(Rules::read(&path, depth, is_repository, in_repository, has));
        self.open.push(Folder { path, entries });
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

    fn skips(&self, path: &Path, name: &OsString, kind: FileType) -> bool {
        self.is_ignored(path, name, kind.is_dir())
            || self.skip_git && name == GIT
            || self.private.hides(path)
    }

    /// Whether the globs or the ignore files leave out `path`. Any `.ignore` counts before any
    /// `.gitignore`, then git's excludes of the repository and of the user, and among files of 1
    /// kind the innermost.
    fn is_ignored(&self, path: &Path, name: &OsStr, is_dir: bool) -> bool {
        let chosen = self.globs.matched(path, is_dir);
        if !chosen.is_none() {
            return chosen.is_ignore();
        }
        let real_path = LazyCell::new(|| {
            let inside = path.strip_prefix(&self.root).unwrap_or(path);
            self.real_root.join(inside)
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
            let excludes = self.user_excludes.get_or_init(user_excludes);
            found = excludes.matched(name, is_dir, || path);
        }
        found.is_ignore()
    }
}

impl Iterator for Walk {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        if let Some(folder) = self.enter.take()
            && let Ok(listing) = fs::read_dir(&folder)
        {
            self.open(folder, listing);
        }
        while let Some(folder) = self.open.last_mut() {
            let Some((name, kind)) = folder.entries.pop() else {
                let depth = self.open.len();
                self.open.pop();
                self.rules.pop_if(|rules| rules.depth == depth);
                continue;
            };
            let path = folder.path.join(&name);
            if self.skips(&path, &name, kind) {
                continue;
            }
            if kind.is_dir() && self.open.len() < self.max_depth {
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
        let read = |file: &Path| match check_links(file, folder) {
            Ok(()) => IgnoreFile::read(folder, file),
            Err(_) => IgnoreFile::default(),
        };
        let file = |applies: bool, name: &str| match applies && has(name) {
            true => read(&folder.join(name)),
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
            git_exclude: git
                .map_or_else(IgnoreFile::default, |git| read(&git.join("info/exclude"))),
        }
    }
}

fn is_repository(folder: &Path, has: impl Fn(&str) -> bool) -> bool {
    let is_there = |path: PathBuf| check_links(&path, folder).is_ok() && path.exists();
    [GIT, JJ]
        .into_iter()
        .any(|name| has(name) && is_there(folder.join(name)))
}

/// The folder that all worktrees of the repository with `git`, its `.git`, share. In a worktree
/// `.git` is a file that names the worktree's own folder, and that one names the shared one. `None`
/// when `git` or 1 of the 2 leads where cielR does not follow.
fn shared_git_folder(git: &Path) -> Option<PathBuf> {
    let folder = git.parent()?;
    check_links(git, folder).ok()?;
    if !git.is_file() {
        return Some(git.to_owned());
    }
    let first_line = |file: &Path| {
        check_links(file, folder).ok()?;
        let line = read_file(file, GIT_FILE_MAX_BYTES)?.lines().next()?.ok()?;
        (!line.is_empty()).then_some(line)
    };
    let own = PathBuf::from(first_line(git)?.strip_prefix("gitdir: ")?);
    let shared = first_line(&own.join("commondir"))?;
    let shared = match shared.starts_with('.') {
        true => own.join(shared),
        false => shared.into(),
    };
    may_follow(&shared, folder).then_some(shared)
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
                #[cfg(unix)]
                3 => {
                    let target = numbers.pick(&[".", "a", "b.rs", "../target", "nowhere"]);
                    std::os::unix::fs::symlink(target, folder.join(name)).unwrap();
                }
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
                let own = match numbers.below(4) {
                    0 => "own".into(),
                    _ => own.display().to_string(),
                };
                let git = format!("gitdir: {own}{}", numbers.pick(&ends));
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
                    let walk = Walk::all(&root, Private::of_prompt(&[]), chosen);
                    let walked: Vec<PathBuf> = walk.map(|entry| entry.path).collect();
                    assert_eq!(walked, expected, "{} {globs:?}", root.display());
                    seen += walked.len();
                }
            }
        }
        assert!(seen > 1000, "{seen}");
    }

    #[cfg(unix)]
    #[test]
    fn a_walk_does_not_wait_for_a_pipe() {
        use crate::tools::test_support::{in_time, make_pipe};

        let scratch = Scratch::new();
        let own = scratch.path("own");
        for folder in ["plain/.git/info", "worktree", "own"] {
            fs::create_dir_all(scratch.path(folder)).unwrap();
        }
        write_file(
            &scratch.path("worktree/.git"),
            format!("gitdir: {}", own.display()),
        );
        for pipe in [
            "plain/.ignore",
            "plain/.gitignore",
            "plain/.git/info/exclude",
            "own/commondir",
        ] {
            make_pipe(&scratch.path(pipe));
        }
        for folder in ["plain", "worktree"] {
            write_file(&scratch.path(folder).join("a"), "");
            let root = scratch.path(folder);
            let names = in_time(move || {
                let walk = Walk::all(&root, Private::of_prompt(&[]), Override::empty());
                walk.map(|entry| entry.name).collect::<Vec<_>>()
            });
            assert!(names.contains(&"a".into()), "{folder}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_worktree_leads_only_to_a_drive() {
        let scratch = Scratch::new();
        let git = scratch.path(".git");
        let own = scratch.path("own");
        fs::create_dir(&own).unwrap();
        let path = own.to_str().unwrap();
        let (drive, rest) = path.split_at(2);
        let share = format!("localhost\\{}$", &drive[..1]);
        for (start, expected) in [
            (drive.to_owned(), true),
            (format!(r"\\?\{drive}"), true),
            (format!(r"\\{share}"), false),
            (format!("//{share}"), false),
            (format!(r"\\?\UNC\{share}"), false),
            (format!(r"\\.\{drive}"), false),
            (format!(r"\??\{drive}"), false),
            (format!(r"\??\UNC\{share}"), false),
        ] {
            for (of_git, of_own) in [(&*start, drive), (drive, &*start)] {
                write_file(&git, format!("gitdir: {of_git}{rest}"));
                write_file(&own.join("commondir"), format!("{of_own}{rest}"));
                let found = shared_git_folder(&git).is_some();
                assert_eq!(found, expected, "{of_git} {of_own}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_link_to_another_share_has_no_rules() {
        use crate::tools::test_support::{make_link, over_network};

        let scratch = Scratch::new();
        write_file(&scratch.path("rules"), "a");
        fs::create_dir_all(scratch.path("git/info")).unwrap();
        write_file(&scratch.path("git/info/exclude"), "a");
        for (at, (name, target)) in [(IGNORE, "rules"), (GIT, "git"), (JJ, "git")]
            .iter()
            .enumerate()
        {
            let target = scratch.path(target);
            for (kind, target, follows) in [
                ("drive", target.clone(), true),
                ("share", over_network(&target), false),
            ] {
                let root = scratch.path(&format!("{kind}{at}"));
                fs::create_dir(&root).unwrap();
                write_file(&root.join("a"), "");
                // It counts only in a repository.
                if *name == JJ {
                    write_file(&root.join(GIT_IGNORE), "a");
                }
                if !make_link(&target, &root.join(name)) {
                    return;
                }
                let mut walk = Walk::all(&root, Private::of_prompt(&[]), Override::empty());
                let is_listed = walk.any(|entry| entry.name == "a");
                assert_eq!(is_listed, !follows, "{name} {kind}");
            }
        }
    }
}
