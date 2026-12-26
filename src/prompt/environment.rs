//! The environment item of the native routes: cwd, OS, shell, date and git branch. The engine
//! sends it after a thread's first user message, so every thread shares the first bytes of
//! its requests ("Stable bytes" in `reference/native-routes.md`).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::instructions::{real, repo_root};
use crate::limits::{GIT_FILE_MAX_BYTES, GIT_HEAD_MAX_BYTES};
use crate::project::{check_links, read_file};

/// Where a repository's HEAD points.
#[derive(Debug, PartialEq, Eq)]
pub enum Head {
    Branch(String),
    /// A detached HEAD, with its commit id.
    Detached(String),
    /// The repository's HEAD could not be read.
    Unknown,
}

/// The environment item's text. `shell` is the shell the `bash` tool runs. `now` gives the
/// date, in UTC. The item shows `cwd` as given, symlinks and all. Reads `.git` files and blocks.
pub fn environment(cwd: &Path, shell: &str, now: SystemTime) -> String {
    let git = match git_head(cwd) {
        None => "git: not a repository".to_owned(),
        Some(Head::Branch(name)) => format!("git branch: {name}"),
        Some(Head::Detached(commit)) => {
            let short = commit.get(..7).unwrap_or(&commit);
            format!("git branch: none, HEAD is detached at {short}")
        }
        Some(Head::Unknown) => "git branch: unknown".to_owned(),
    };
    format!(
        "<environment>\ncwd: {}\nos: {} {}\nshell: {shell}\ndate: {} (UTC)\n{git}\n</environment>",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        utc_date(now),
    )
}

/// The HEAD of the repository `cwd` is in, read from its files without running `git`. A
/// worktree's or submodule's `.git` file names its own git folder in a `gitdir:` line, which
/// holds its HEAD. `None` outside a repository. The repository is looked up from `cwd` with
/// its symlinks resolved. Git allows no control character in the name of a branch.
pub fn git_head(cwd: &Path) -> Option<Head> {
    let cwd = real(cwd);
    let root = repo_root(&cwd)?;
    let head = git_dir(root).and_then(|git_dir| read_text(&git_dir.join("HEAD"), root));
    let Some(head) = head else {
        return Some(Head::Unknown);
    };
    let head = head.trim().lines().next().unwrap_or_default().trim_end();
    Some(match head.strip_prefix("ref:") {
        _ if head.len() > GIT_HEAD_MAX_BYTES => Head::Unknown,
        Some(target) if !target.trim().contains(char::is_control) => {
            let target = target.trim();
            Head::Branch(
                target
                    .strip_prefix("refs/heads/")
                    .unwrap_or(target)
                    .to_owned(),
            )
        }
        None if !head.is_empty() && head.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Head::Detached(head.to_owned())
        }
        _ => Head::Unknown,
    })
}

/// The git folder of the repository in `root`: its `.git` when that is a folder, or the path of its
/// `gitdir:` line, relative to `root`. `None` for one that `check_links` refuses.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    check_links(&dot_git, root).ok()?;
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let file = read_text(&dot_git, root)?;
    let target = file.lines().find_map(|line| line.strip_prefix("gitdir:"))?;
    let target = root.join(target.trim());
    check_links(&target, root).ok()?;
    Some(target)
}

/// The text of a file of git, which the repository in `root` names.
fn read_text(file: &Path, root: &Path) -> Option<String> {
    check_links(file, root).ok()?;
    String::from_utf8(read_file(file, GIT_FILE_MAX_BYTES)?).ok()
}

/// What an approval for the project in `cwd` counts for: its folder, and for one in a git
/// repository the same folder in every worktree of it. Only a worktree its repository lists
/// counts as one, since a downloaded folder can bring a `.git` that points anywhere.
pub fn checkout(cwd: &Path) -> PathBuf {
    let cwd = real(cwd);
    let Some(root) = repo_root(&cwd) else {
        return cwd;
    };
    let dot_git = root.join(".git");
    let repository = match dot_git.symlink_metadata() {
        Ok(entry) if entry.is_dir() => Some(dot_git),
        Ok(entry) if entry.is_file() => git_dir(root).and_then(|git_dir| {
            let listed = read_text(&git_dir.join("gitdir"), root)?;
            let git_dir = real(&git_dir);
            let listed = git_dir.join(listed.trim());
            let worktrees = git_dir.parent().filter(|dir| dir.ends_with("worktrees"))?;
            (check_links(&listed, root).is_ok() && real(&listed) == real(&dot_git))
                .then(|| worktrees.parent().map(Path::to_owned))?
        }),
        _ => None,
    };
    match (repository, cwd.strip_prefix(root)) {
        (Some(repository), Ok(inside)) => repository.join(inside),
        _ => cwd,
    }
}

/// `YYYY-MM-DD` in UTC, by Howard Hinnant's `civil_from_days`. std has no calendar, and a
/// time zone would need the system's zone files.
fn utc_date(now: SystemTime) -> String {
    let days = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 86_400);
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}
