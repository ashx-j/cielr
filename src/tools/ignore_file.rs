//! The rules of `.gitignore`, `.ignore` and git's excludes, as the `ignore` crate reads them.

use std::path::{Path, PathBuf};
use std::{env, fs};

use ignore::gitignore::{Gitignore, GitignoreBuilder, gitconfig_excludes_path};

/// The rules in `file` for what `folder` holds. A file or line that cannot be read adds none.
pub fn ignore_file(folder: &Path, file: &Path) -> Gitignore {
    let mut rules = GitignoreBuilder::new(folder);
    rules.add(file);
    rules.build().unwrap_or_else(|_| Gitignore::empty())
}

/// The user's own git excludes. As in the crate, they are for what the current folder holds.
pub fn user_excludes() -> Gitignore {
    match (env::current_dir(), user_excludes_path()) {
        (Ok(folder), Some(file)) if file.is_file() => ignore_file(&folder, &file),
        _ => Gitignore::empty(),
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
