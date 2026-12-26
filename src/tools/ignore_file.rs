//! What `.gitignore`, `.ignore` and git's excludes say, with the answers of the `ignore` crate.
//!
//! The crate turns most lines with a wildcard into a regex. To compile those of a usual `.gitignore`
//! costs more than the rest of a small search, and few of them match anything. So the crate gets a
//! line only once an entry comes whose name the line can match, and the whole file once that would take
//! longer.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::{env, ffi::OsStr, slice};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder, Glob, gitconfig_excludes_path};
use memchr::memmem;

use crate::limits::{
    IGNORE_FILE_BYTES, IGNORE_FILE_MAX_BYTES, IGNORE_FILE_WILD_RULES, IGNORE_QUESTION_LOOKS,
    IGNORE_RULE_LOOKS,
};
use crate::project::read_file;

/// The rules of 1 file.
#[derive(Default)]
pub struct IgnoreFile {
    /// The folder they are for.
    folder: PathBuf,
    /// As in the file, where the last one that matches decides.
    rules: Vec<Rule>,
    /// Which rules can match an entry with this name only.
    named: HashMap<Vec<u8>, Vec<usize>>,
    /// Which rules can match others, and what their names have.
    wild: Vec<(usize, NameParts)>,
    /// What it takes to find the rules that can match an entry, in looks at the start of a name.
    looks: usize,
    /// All rules. Once it is there, no more of them are compiled alone.
    whole: OnceCell<Gitignore>,
    /// How much longer it took so far than to ask `whole` about every entry, in looks. After
    /// `IGNORE_RULE_LOOKS` for each rule of the file, that is what happens.
    spent: Cell<usize>,
}

struct Rule {
    line: String,
    only_folders: bool,
    compiled: OnceCell<Gitignore>,
}

/// What a rule that matches an entry says about its name. A rule may still not match a name like that.
enum Name {
    Is(String),
    Has(NameParts),
}

/// How a name starts and ends, and a text in it. Each is empty where any name will do.
#[derive(Default)]
struct NameParts {
    start: String,
    end: String,
    inside: String,
}

impl IgnoreFile {
    /// The rules in `file` for what `folder` holds. A file or line that cannot be read adds none.
    pub fn read(folder: &Path, file: &Path) -> IgnoreFile {
        let Some(text) = read_file(file, IGNORE_FILE_MAX_BYTES) else {
            return IgnoreFile::default();
        };
        let mut lines = Vec::new();
        for (at, line) in text.lines().enumerate() {
            match line {
                Ok(line) if at == 0 => lines.push(line.trim_start_matches('\u{FEFF}').to_owned()),
                Ok(line) => lines.push(line),
                // It is no Unicode.
                Err(_) => {}
            }
        }
        lines.retain(|line| !line.starts_with('#') && !line.trim_end_matches(' ').is_empty());

        let mut rules = IgnoreFile {
            folder: folder.to_owned(),
            ..IgnoreFile::default()
        };
        let size: usize = lines.iter().map(String::len).sum();
        for line in lines {
            rules.add(line);
        }
        // The search for a name in `named`, and 3 for each text that can be anywhere in a name.
        let inside = |(_, parts): &(usize, NameParts)| usize::from(!parts.inside.is_empty());
        rules.looks = 8 + rules
            .wild
            .iter()
            .map(|rule| 1 + 2 * inside(rule))
            .sum::<usize>();
        if size > IGNORE_FILE_BYTES || rules.wild.len() > IGNORE_FILE_WILD_RULES {
            rules.spent.set(usize::MAX);
        }
        rules
    }

    fn add(&mut self, line: String) {
        let at = self.rules.len();
        let entries = entries_of(&line);
        let (name, only_folders) = entries.unwrap_or((Name::Has(NameParts::default()), false));
        match name {
            Name::Is(name) => self.named.entry(name.into_bytes()).or_default().push(at),
            Name::Has(parts) => self.wild.push((at, parts)),
        }
        self.rules.push(Rule {
            line,
            only_folders,
            compiled: OnceCell::new(),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// What the file says about the entry `name`, whose whole path is `path`.
    pub fn matched<'a>(
        &self,
        name: &OsStr,
        is_folder: bool,
        path: impl Fn() -> &'a Path,
    ) -> Match<&Glob> {
        if self.is_empty() {
            return Match::None;
        }
        if self.spent.get() > self.rules.len() * IGNORE_RULE_LOOKS {
            return self.whole().matched(path(), is_folder);
        }
        let name = name.as_encoded_bytes();
        let named = self.named.get(name).into_iter().flatten().copied();
        let wild = self.wild.iter().filter(|(_, parts)| parts.are_in(name));
        let mut can_match = named
            .chain(wild.map(|(at, _)| *at))
            .filter(|at| is_folder || !self.rules[*at].only_folders);
        let (first, second) = (can_match.next(), can_match.next());
        // To ask `whole` takes as long as to ask 1 rule.
        let questions = [first, second].iter().flatten().count();
        let looks = self.looks + questions * IGNORE_QUESTION_LOOKS;
        let longer = looks.saturating_sub(IGNORE_QUESTION_LOOKS);
        self.spent.update(|spent| spent + longer);
        let Some(first) = first else {
            return Match::None;
        };
        if self.whole.get().is_some() || can_match.next().is_some() {
            return self.whole().matched(path(), is_folder);
        }
        let ask = |at: usize| {
            let rule = &self.rules[at];
            let compiled = rule.compiled.get_or_init(|| {
                self.spent.update(|spent| spent + IGNORE_RULE_LOOKS);
                compile(&self.folder, slice::from_ref(rule))
            });
            compiled.matched(path(), is_folder)
        };
        match second {
            Some(second) => ask(first.max(second)).or(ask(first.min(second))),
            None => ask(first),
        }
    }

    fn whole(&self) -> &Gitignore {
        self.whole
            .get_or_init(|| compile(&self.folder, &self.rules))
    }
}

fn compile(folder: &Path, rules: &[Rule]) -> Gitignore {
    let mut builder = GitignoreBuilder::new(folder);
    for rule in rules {
        let _ = builder.add_line(None, &rule.line);
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

impl NameParts {
    fn are_in(&self, name: &[u8]) -> bool {
        name.starts_with(self.start.as_bytes())
            && name.ends_with(self.end.as_bytes())
            && (self.inside.is_empty() || memmem::find(name, self.inside.as_bytes()).is_some())
    }
}

/// The names that the rule in `line` can match, and whether only folders. `None` for a line that this
/// does not understand.
fn entries_of(line: &str) -> Option<(Name, bool)> {
    // The crate matches a name that is no Unicode with U+FFFD in place of what is wrong.
    // On Windows it takes some of the `\` for a `/`.
    if line.contains(['{', '}', '\u{FFFD}']) || cfg!(windows) && line.contains('\\') {
        return None;
    }
    let line = line.trim_end_matches(' ');
    let line = line.strip_prefix('!').unwrap_or(line);
    let folder = line.strip_suffix('/');
    // The texts between the wildcards.
    let mut pieces = vec![String::new()];
    let mut chars = folder.unwrap_or(line).chars();
    while let Some(char) = chars.next() {
        match char {
            // No wildcard after the last `/` matches a `/`, so what stands there is for the name alone.
            '/' => pieces = vec![String::new()],
            '*' | '?' => pieces.push(String::new()),
            '[' => {
                skip_class(&mut chars)?;
                pieces.push(String::new());
            }
            '\\' => match chars.next()? {
                '/' => return None,
                char => pieces.last_mut()?.push(char),
            },
            char => pieces.last_mut()?.push(char),
        }
    }
    let end = pieces.pop()?;
    let Some(start) = pieces.first().cloned() else {
        // Nothing stands after the last `/` in `**//`, which matches everything.
        return (!end.is_empty()).then_some((Name::Is(end), folder.is_some()));
    };
    let inside = match start.is_empty() && end.is_empty() {
        true => pieces.into_iter().max_by_key(String::len)?,
        // To look inside the name takes longer.
        false => String::new(),
    };
    let parts = NameParts { start, end, inside };
    Some((Name::Has(parts), folder.is_some()))
}

/// Moves `chars` behind a class such as `[oa]`, whose `[` came last. It matches 1 byte, but no `/`.
/// `None` when the class has no end or a `[` in it, as in `[[:alpha:]]`.
fn skip_class(chars: &mut Chars) -> Option<()> {
    let mut first = chars.next()?;
    if matches!(first, '!' | '^') {
        first = chars.next()?;
    }
    // A `]` that comes first is in the class and does not end it.
    if first == '[' {
        return None;
    }
    loop {
        match chars.next()? {
            ']' => return Some(()),
            '[' => return None,
            _ => {}
        }
    }
}

/// The user's own git excludes. As in the crate, they are for what the current folder holds.
pub fn user_excludes() -> IgnoreFile {
    match (env::current_dir(), user_excludes_path()) {
        (Ok(folder), Some(file)) => IgnoreFile::read(&folder, &file),
        _ => IgnoreFile::default(),
    }
}

/// The same as `gitconfig_excludes_path`, which compiles a regex to look for `core.excludesFile` in
/// git's config files. That costs more than a small search, and most people never set it.
fn user_excludes_path() -> Option<PathBuf> {
    let set = |name: &str| env::var_os(name).filter(|value| !value.is_empty());
    let home = env::home_dir();
    let config_folder = set("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(home.as_ref()?.join(".config")));
    let system = set("GIT_CONFIG_SYSTEM").map_or_else(|| "/etc/gitconfig".into(), PathBuf::from);
    let configs = [
        set("GIT_CONFIG_GLOBAL").map(PathBuf::from),
        home.as_ref().map(|home| home.join(".gitconfig")),
        config_folder
            .as_ref()
            .map(|folder| folder.join("git/config")),
        Some(system),
    ];
    let names_it = |config: PathBuf| {
        // What comes out of a pipe can be read once, and the crate has to read it.
        if fs::metadata(&config).is_ok_and(|config| !config.is_file()) {
            return true;
        }
        let text = fs::read(config).unwrap_or_default();
        let name = b"excludesfile";
        (text.windows(name.len())).any(|part| part.eq_ignore_ascii_case(name))
    };
    match configs.into_iter().flatten().any(names_it) {
        true => gitconfig_excludes_path(),
        false => Some(config_folder?.join("git/ignore")),
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::tools::test_support::{Numbers, Scratch};

    const CONFIGS: &str = "CIELR_TEST_GIT_CONFIGS";

    #[test]
    #[ignore = "the child of the test below"]
    fn finds_excludes_as_the_crate_does() {
        let folder = PathBuf::from(env::var_os(CONFIGS).unwrap());
        let files = [
            "user/.gitconfig",
            "user/.config/git/config",
            "xdg/git/config",
            "global",
            "system",
        ];
        let lines = [
            "[core]",
            "[include]",
            "\tpath = other",
            "name = A",
            "#",
            ";",
            "\"",
            " ",
            "\r",
            "\\",
            "=",
            "excludesFile",
            "excludesfile",
            "EXCLUDESFILE",
            "excludes",
            "core.excludesFile",
            "~/",
            "~a",
            "/a/b",
            "\"/a b\"",
            "C:\\a",
            "\u{e9}",
            "#a",
            " = ",
        ];
        let mut numbers = Numbers(3);
        let mut configured = 0;
        for _ in 0..400 {
            for file in files {
                let file = folder.join(file);
                let _ = fs::remove_file(&file);
                if numbers.below(2) == 0 {
                    let mut text = Vec::new();
                    for _ in 0..numbers.below(12) {
                        text.extend(numbers.pick(&lines).as_bytes());
                        text.extend(numbers.pick(&["\n", "\n\t", "", " ", "="]).as_bytes());
                    }
                    if numbers.below(3) == 0 {
                        text.extend(b"\n\texcludesFile = ~/ignored\n");
                    }
                    if numbers.below(10) == 0 {
                        text.insert(numbers.below(text.len() + 1), 0xFF);
                    }
                    fs::write(file, text).unwrap();
                }
            }
            let expected = gitconfig_excludes_path();
            assert_eq!(user_excludes_path(), expected);
            configured += usize::from(!expected.unwrap().ends_with("git/ignore"));
        }
        assert!((100..380).contains(&configured), "{configured}");
    }

    /// Compares the rules of `text` with those of the crate alone, for each of `paths`.
    /// Returns how many entries they ignore, and how many `!` keeps.
    fn compare(text: &[u8], paths: &[(PathBuf, bool)]) -> [usize; 2] {
        let scratch = Scratch::new();
        let file = scratch.path("rules");
        fs::write(&file, text).unwrap();
        let mut crate_alone = GitignoreBuilder::new(&scratch.0);
        crate_alone.add(&file);
        let crate_alone = crate_alone.build().unwrap();
        let ours = IgnoreFile::read(&scratch.0, &file);
        let mut seen = [0; 2];
        for (path, is_folder) in paths {
            let path = scratch.0.join(path);
            let expected = crate_alone.matched(&path, *is_folder);
            let found = ours.matched(path.file_name().unwrap(), *is_folder, || &path);
            seen[0] += usize::from(found.is_ignore());
            seen[1] += usize::from(found.is_whitelist());
            let line = |found: Match<&Glob>| match found {
                Match::None => None,
                Match::Ignore(glob) | Match::Whitelist(glob) => Some(glob.original().to_owned()),
            };
            assert_eq!(
                line(found),
                line(expected),
                "{path:?} {}",
                String::from_utf8_lossy(text)
            );
        }
        seen
    }

    #[test]
    fn a_file_has_rules_only_when_it_is_a_regular_one_that_is_not_too_large() {
        let scratch = Scratch::new();
        let file = scratch.path("rules");
        let has_rules = |file: &Path| !IgnoreFile::read(&scratch.0, file).is_empty();
        for (size, expected) in [
            (IGNORE_FILE_MAX_BYTES, true),
            (IGNORE_FILE_MAX_BYTES + 1, false),
        ] {
            fs::write(&file, &"a\n".repeat(size).as_bytes()[..size]).unwrap();
            assert_eq!(has_rules(&file), expected, "{size}");
        }
        fs::write(&file, "a").unwrap();
        assert!(!has_rules(&scratch.0));
        #[cfg(unix)]
        for (target, expected) in [(file.as_path(), true), (Path::new("/dev/zero"), false)] {
            let link = scratch.path("link");
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert_eq!(has_rules(&link), expected, "{target:?}");
        }
    }

    /// Up to `most` of `parts` in a row.
    fn join(numbers: &mut Numbers, most: usize, parts: &[&str]) -> String {
        (0..=numbers.below(most))
            .map(|_| numbers.pick(parts))
            .collect()
    }

    #[test]
    fn each_entry_gets_the_answer_of_the_crate() {
        let pieces = [
            "a",
            "a",
            "b",
            "B",
            ".",
            "log",
            "*",
            "*",
            "?",
            "/",
            "**",
            " ",
            "!",
            "#",
            "-",
            ",",
            "~",
            "$",
            "[ab]",
            "[!a]",
            "[^b]",
            "[a-c]",
            "[c-a]",
            "[]a]",
            "[!]]",
            "[/]",
            "[b/a]",
            "[*]",
            "[é]",
            "[[:alpha:]]",
            "[[]",
            "[",
            "]",
            "{a,b}",
            "{b/a,}",
            "{",
            "}",
            "\\",
            "\\*",
            "\\ ",
            "\\[",
            "é",
            "\u{FFFD}",
            "\t",
            "\r",
        ];
        let starts = [
            "", "", "", "!", "/", "!/", "**/", "\\!", "\\#", "#", "\u{FEFF}", "a/", "[ab]/",
        ];
        let ends = ["", "", "", "/", "/**", "/*", " ", "  ", "\\", "//", "/ "];
        let in_names: &[&str] = match cfg!(windows) {
            true => &[
                "a", "a", "b", "B", ".", "log", " a", "!", "#", "-", ",", "~", "$", "[", "]", "{",
                "é",
            ],
            false => &[
                "a", "a", "b", "B", ".", "log", " ", "!", "#", "-", ",", "~", "$", "[", "]", "{",
                "é", "*", "?", "\\", "\u{FFFD}", "\t", "\r",
            ],
        };
        let mut numbers = Numbers(11);
        let mut seen = [0; 2];
        for _ in 0..3000 {
            let mut text = Vec::new();
            for _ in 0..=numbers.below(5) {
                text.extend(numbers.pick(&starts).as_bytes());
                text.extend(join(&mut numbers, 4, &pieces).as_bytes());
                text.extend(numbers.pick(&ends).as_bytes());
                if numbers.below(30) == 0 {
                    text.push(0xFF);
                }
                text.extend(numbers.pick(&["\n", "\n", "\r\n", "\n\n"]).as_bytes());
            }
            if numbers.below(50) == 0 {
                let large = "a rule of a large file\n".repeat(IGNORE_FILE_BYTES / 20);
                let wild = "no*thing\n".repeat(numbers.below(2 * IGNORE_FILE_WILD_RULES));
                text.extend(numbers.pick(&[&large, &wild]).as_bytes());
            }
            let mut paths = Vec::new();
            while paths.len() < 40 {
                let path: PathBuf = (0..=numbers.below(3))
                    .map(|_| join(&mut numbers, 3, in_names))
                    .filter(|name| name != "." && name != "..")
                    .collect();
                if path.file_name().is_some() {
                    paths.push((path, numbers.below(2) == 0));
                }
            }
            #[cfg(unix)]
            {
                let name: std::ffi::OsString =
                    std::os::unix::ffi::OsStringExt::from_vec(b"a\xFFb".to_vec());
                paths.push((name.into(), false));
            }
            if numbers.below(30) == 0 {
                // Enough for the search to compile the rules at once.
                let times = IGNORE_RULE_LOOKS / 50;
                paths = (0..times).flat_map(|_| paths.clone()).collect();
            }
            let found = compare(&text, &paths);
            seen = [seen[0] + found[0], seen[1] + found[1]];
        }
        assert!(seen[0] > 2000 && seen[1] > 500, "{seen:?}");
    }

    #[test]
    fn a_backslash_before_a_wildcard_means_what_it_means_to_the_crate() {
        let paths = ["a/x.log", "src/a/x.user", "a/b/c", "a", "*.log"];
        let paths = paths.map(|path| (PathBuf::from(path), false));
        let mut ignored = 0;
        for rule in ["**\\*.log", "src/**\\*.user", "**\\?", "a\\\\**"] {
            ignored += compare(rule.as_bytes(), &paths)[0];
            compare(format!("*\n!{rule}").as_bytes(), &paths);
        }
        // On Windows such a `\` is a `/`, and elsewhere the wildcard after it is none.
        assert_eq!(ignored > 1, cfg!(windows), "{ignored}");
    }

    /// A path that `line` could match: each wildcard stands for something.
    fn example(line: &str, numbers: &mut Numbers) -> PathBuf {
        let mut path = String::new();
        let mut chars = line.trim_start_matches(['!', '/']).chars().peekable();
        while let Some(char) = chars.next() {
            match char {
                '\\' => path.extend(chars.next()),
                '*' if chars.next_if_eq(&'*').is_some() => {
                    path += numbers.pick(&["x", "x/y", ".z"])
                }
                '*' => path += numbers.pick(&["", "x", "1.2", ".z"]),
                '?' => path += numbers.pick(&["x", "1"]),
                '[' => {
                    let class: String = chars.by_ref().take_while(|char| *char != ']').collect();
                    path.extend(
                        class
                            .chars()
                            .nth(numbers.below(class.chars().count().max(1))),
                    );
                }
                char => path.push(char),
            }
        }
        if numbers.below(4) == 0 {
            path = match numbers.below(4) {
                0 => path.to_uppercase(),
                1 => format!("{path}x"),
                2 => format!("x{path}"),
                _ => path.chars().skip(1).collect(),
            };
        }
        let folder = numbers.pick(&["", "", "src", "src/a"]);
        Path::new(folder)
            .join(path.trim_matches('/'))
            .components()
            .collect()
    }

    /// Run it with a new version of the `ignore` crate.
    #[test]
    #[ignore = "needs CIELR_TEMPLATES, a checkout of github.com/github/gitignore"]
    fn the_templates_of_github_get_the_answers_of_the_crate() {
        let folder = env::var_os("CIELR_TEMPLATES").unwrap();
        let mut folders = vec![PathBuf::from(folder)];
        let (mut texts, mut lines) = (Vec::new(), Vec::new());
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension() == Some(OsStr::new("gitignore")) {
                    let text = fs::read(path).unwrap();
                    lines.extend(String::from_utf8_lossy(&text).lines().map(str::to_owned));
                    texts.push(text);
                }
            }
        }
        lines.retain(|line| !line.is_empty() && !line.starts_with('#'));
        let mut numbers = Numbers(5);
        let mut seen = [0; 2];
        for text in &texts {
            let own = String::from_utf8_lossy(text).into_owned();
            let own = own
                .lines()
                .filter(|line| !line.is_empty() && !line.starts_with('#'));
            let others: Vec<&String> = (0..300)
                .map(|_| &lines[numbers.below(lines.len())])
                .collect();
            let mut paths = Vec::new();
            for line in own
                .flat_map(|line| [line; 8])
                .chain(others.into_iter().map(String::as_str))
            {
                let path = example(line, &mut numbers);
                if path.file_name().is_some() {
                    paths.push((path, numbers.below(2) == 0));
                }
            }
            let found = compare(text, &paths);
            seen = [seen[0] + found[0], seen[1] + found[1]];
        }
        println!(
            "{} templates, {seen:?} of the paths ignored and kept",
            texts.len()
        );
        assert!(seen[0] > 10_000 && seen[1] > 100, "{seen:?}");
    }

    #[test]
    fn the_users_excludes_are_found_without_a_regex_as_with_one() {
        for global in [None, Some(""), Some("global")] {
            for xdg in [None, Some(""), Some("xdg")] {
                let scratch = Scratch::new();
                for folder in ["user/.config/git", "xdg/git"] {
                    fs::create_dir_all(scratch.path(folder)).unwrap();
                }
                let path = |name: &str| match name {
                    "" => PathBuf::new(),
                    name => scratch.path(name),
                };
                let mut child = Command::new(env::current_exe().unwrap());
                child
                    .args(["tools::ignore_file::tests::finds_excludes_as_the_crate_does"])
                    .args(["--exact", "--ignored"])
                    .env(CONFIGS, path("."))
                    .env("HOME", path("user"))
                    .env("USERPROFILE", path("user"))
                    .env("GIT_CONFIG_SYSTEM", path("system"));
                for (name, value) in [("GIT_CONFIG_GLOBAL", global), ("XDG_CONFIG_HOME", xdg)] {
                    match value {
                        Some(value) => child.env(name, path(value)),
                        None => child.env_remove(name),
                    };
                }
                let child = child.output().unwrap();
                assert!(child.status.success(), "{global:?} {xdg:?} {child:?}");
            }
        }
    }
}
