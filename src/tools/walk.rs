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
use std::fs::File;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use ignore::Match;
use ignore::overrides::Override;

use super::Private;
use super::ignore_file::{IgnoreFile, user_excludes};
use super::open::{self, Kind, Purpose};
use crate::limits::{GIT_FILE_MAX_BYTES, WALK_OPEN_FOLDERS, WALK_PATH_MAX};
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
    enter: Option<(OsString, PathBuf)>,
    /// The folder being read and the ones around it.
    open: Vec<Folder>,
}

/// A path under the walked folder.
pub struct Entry {
    pub path: PathBuf,
    pub name: OsString,
    pub kind: Kind,
}

struct Folder {
    /// `None` once `WALK_OPEN_FOLDERS` others are open further in (`Walk::innermost`).
    opened: Option<open::Folder>,
    path: PathBuf,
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
    ignore: IgnoreFile,
    git_ignore: IgnoreFile,
    git_exclude: IgnoreFile,
}

impl Walk {
    /// All of `root` but `.git` folders. `real_root` is where it leads (`private::real`), and
    /// `globs` decide before the ignore rules.
    pub fn all(root: &Path, real_root: &Path, private: Private, globs: Override) -> Walk {
        let mut walk = Walk::new(root, real_root, private, globs);
        let _ = walk.open_root();
        walk
    }

    /// Only the entries of `root` itself. Fails when it cannot be read.
    pub fn folder(root: &Path, real_root: &Path, private: Private) -> io::Result<Walk> {
        let mut walk = Walk {
            skip_git: false,
            max_depth: 1,
            ..Walk::new(root, real_root, private, Override::empty())
        };
        walk.open_root()?;
        Ok(walk)
    }

    fn new(root: &Path, real_root: &Path, private: Private, globs: Override) -> Walk {
        Walk {
            private,
            globs,
            skip_git: true,
            max_depth: usize::MAX,
            root: root.to_owned(),
            real_root: real_root.to_owned(),
            rules: Vec::new(),
            user_excludes: OnceCell::new(),
            enter: None,
            open: Vec::new(),
        }
    }

    fn open_root(&mut self) -> io::Result<()> {
        let folder = open::Folder::at(&self.real_root, Purpose::List)?;
        self.open(folder, self.root.clone())
    }

    /// Opens the file `entry`, the last one that the walk gave.
    pub fn open_file(&mut self, entry: &Entry) -> io::Result<File> {
        self.innermost()?.read(&entry.name)
    }

    /// The folder being read. A deep walk closed it, and opens it again with those around it. It goes
    /// from name to name, since the whole path can be longer than the system takes.
    fn innermost(&mut self) -> io::Result<&open::Folder> {
        let last = self.open.len().checked_sub(1);
        let last = last.ok_or(io::ErrorKind::NotFound)?;
        if self.open[last].opened.is_none() {
            let mut folder = open::Folder::at(&self.real_root, Purpose::List)?;
            for at in 1..=last {
                let name = self.open[at].path.file_name();
                let inner = folder.folder(name.ok_or(io::ErrorKind::NotFound)?)?;
                let around = std::mem::replace(&mut folder, inner);
                if at + WALK_OPEN_FOLDERS > last + 1 {
                    self.open[at - 1].opened = Some(around);
                }
            }
            self.open[last].opened = Some(folder);
        }
        let opened = self.open[last].opened.as_ref();
        opened.ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn open(&mut self, opened: open::Folder, path: PathBuf) -> io::Result<()> {
        let mut entries = opened.entries()?;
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
        if let Some(outer) = self.open.len().checked_sub(WALK_OPEN_FOLDERS - 1) {
            self.open[outer].opened = None;
        }
        self.open.push(Folder {
            opened: Some(opened),
            path,
            entries,
        });
        Ok(())
    }

    /// Reads the rules of the folders above `root`, which `is_repository` or not.
    fn read_rules_above(&mut self, is_repository: bool) {
        let real_root = self.real_root.clone();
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
        self.is_ignored(path, name, kind.is_dir())
            || self.skip_git && name == GIT
            || self.private.hides(name, || self.real_path(path))
    }

    /// Where `path`, an entry of the walk, is. No link stands between the walked folder and it.
    fn real_path(&self, path: &Path) -> PathBuf {
        let inside = path.strip_prefix(&self.root).unwrap_or(path);
        self.real_root.join(inside)
    }

    /// Whether the globs or the ignore files leave out `path`. Any `.ignore` counts before any
    /// `.gitignore`, then git's excludes of the repository and of the user, and among files of 1
    /// kind the innermost.
    fn is_ignored(&self, path: &Path, name: &OsStr, is_dir: bool) -> bool {
        let chosen = self.globs.matched(path, is_dir);
        if !chosen.is_none() {
            return chosen.is_ignore();
        }
        let real_path = LazyCell::new(|| self.real_path(path));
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
        if let Some((name, path)) = self.enter.take()
            && let Ok(folder) = self.innermost().and_then(|around| around.folder(&name))
        {
            let _ = self.open(folder, path);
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
            if kind.is_dir() && self.open.len() < self.max_depth && !is_too_long(&path) {
                self.enter = Some((name.clone(), path.clone()));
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

fn is_too_long(path: &Path) -> bool {
    let units = || path.to_string_lossy().encode_utf16().count();
    // A path has no more units than bytes.
    path.as_os_str().len() > WALK_PATH_MAX && !(cfg!(windows) && units() <= WALK_PATH_MAX)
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
    use std::fs;

    use ignore::overrides::OverrideBuilder;

    use super::*;
    use crate::tools::real;
    use crate::tools::test_support::{Numbers, Scratch, link_folder, write_file};

    #[test]
    fn a_deep_walk_misses_nothing_and_keeps_few_folders_open() {
        let scratch = Scratch::new();
        let depth = 3 * WALK_OPEN_FOLDERS;
        let mut folder = scratch.path("deep");
        for level in 0..depth {
            fs::create_dir_all(folder.join("z")).unwrap();
            for name in ["a.txt", "m.txt", "z/b.txt"] {
                write_file(&folder.join(name), level.to_string());
            }
            folder.push("d");
        }
        let root = scratch.path("deep");
        let real_root = real(&root).unwrap();
        let private = Private::only(scratch.path("private"));
        let mut walk = Walk::all(&root, &real_root, private, Override::empty());
        let mut texts = Vec::new();
        while let Some(entry) = walk.next() {
            if entry.kind.is_file() {
                let text = io::read_to_string(walk.open_file(&entry).unwrap()).unwrap();
                texts.push((text.parse::<usize>().unwrap(), entry.name));
            }
            let open = walk.open.iter().filter(|folder| folder.opened.is_some());
            assert!(open.count() <= WALK_OPEN_FOLDERS);
        }
        texts.sort();
        let names = ["a.txt", "b.txt", "m.txt"];
        let all = (0..depth).flat_map(|level| names.map(|name| (level, name.into())));
        assert!(texts.into_iter().eq(all));
    }

    /// Each folder is made in the one around it, since no call takes the whole path.
    #[cfg(unix)]
    #[test]
    fn a_walk_ends_at_the_longest_path() {
        let scratch = Scratch::new();
        let root = real(&scratch.0).unwrap();
        let mut folder = open::Folder::at(&root, Purpose::Reach).unwrap();
        let name = "a".repeat(200);
        for _ in 0..30 {
            folder = folder.make_folder(name.as_ref()).unwrap();
        }
        let private = Private::only(root.join("private"));
        let walk = Walk::all(&root, &root, private, Override::empty());
        let lengths: Vec<usize> = walk.map(|entry| entry.path.as_os_str().len()).collect();
        let (last, entered) = lengths.split_last().unwrap();
        assert!(*last > WALK_PATH_MAX, "{lengths:?}");
        assert!(entered.iter().all(|length| *length <= WALK_PATH_MAX));
    }

    /// The walk goes on in the folder it opened, so what is private there counts, and not what is
    /// private where the link leads by then.
    #[test]
    fn a_walk_through_a_link_that_moved_gives_nothing_private() {
        let scratch = Scratch::new();
        let [home, empty] = ["home", "empty"].map(|name| scratch.path(name));
        for folder in [&home.join("private"), &home.join("z"), &empty] {
            fs::create_dir_all(folder).unwrap();
        }
        for name in ["a.txt", "private/b.txt", "private.json", "z/c.txt"] {
            write_file(&home.join(name), "text");
        }
        for private in ["private", "private.json"] {
            let link = scratch.path(&format!("{private}-link"));
            link_folder(&home, &link);
            let real_root = real(&link).unwrap();
            let private_path = Private::only(home.join(private));
            let mut walk = Walk::all(&link, &real_root, private_path, Override::empty());
            assert_eq!(walk.next().unwrap().path, link.join("a.txt"));

            fs::rename(&link, scratch.path(&format!("{private}-aside"))).unwrap();
            link_folder(&empty, &link);
            let paths: Vec<PathBuf> = walk.map(|entry| entry.path).collect();
            let left: &[&str] = match private {
                "private" => &["private.json", "z", "z/c.txt"],
                _ => &["private", "private/b.txt", "z", "z/c.txt"],
            };
            let left: Vec<PathBuf> = left.iter().map(|name| link.join(name)).collect();
            assert_eq!(paths, left, "{private}");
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
                    // A tool refuses such a link before the walk.
                    let Some(real_root) = real(&root) else {
                        assert!(expected.is_empty());
                        continue;
                    };
                    let walk = Walk::all(&root, &real_root, Private::of_prompt(&[]), chosen);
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
                let real_root = real(&root).unwrap();
                let private = Private::of_prompt(&[]);
                let walk = Walk::all(&root, &real_root, private, Override::empty());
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
                let real_root = real(&root).unwrap();
                let private = Private::of_prompt(&[]);
                let mut walk = Walk::all(&root, &real_root, private, Override::empty());
                let is_listed = walk.any(|entry| entry.name == "a");
                assert_eq!(is_listed, !follows, "{name} {kind}");
            }
        }
    }
}
