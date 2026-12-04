//! Tests of the prompt builder. Every test works in a temp folder of its own and passes its own
//! `Homes`, so none reads the real home folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use super::environment::{Head, environment, git_head};
use super::repeats::{drop_repeats, hash, leading_blocks};
use super::*;
use crate::limits::{INSTRUCTION_FILE_MAX_BYTES, REPEAT_BLOCK_MIN_BYTES};

/// A temp folder of its own, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cielr-prompt-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    /// Writes `text` to `path` under the folder, making the folders on the way.
    fn write(&self, path: &str, text: &str) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn dir(&self, path: &str) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Homes inside the folder, with nothing in them yet.
    fn homes(&self) -> Homes {
        Homes {
            cielr: self.0.join("home/.cielr"),
            user: Some(self.0.join("home")),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The instruction texts in the prompt, in order, by the first line of each file.
fn texts(prompt: &SystemPrompt) -> Vec<&str> {
    prompt
        .as_str()
        .split("_instructions path=\"")
        .skip(1)
        .map(|part| part.lines().nth(1).unwrap())
        .collect()
}

#[test]
fn project_files_go_from_the_repository_root_down_to_the_cwd() {
    let tmp = TempDir::new();
    tmp.dir("repo/.git");
    tmp.write("repo/AGENTS.md", "root");
    tmp.write("repo/a/AGENTS.md", "a");
    tmp.write("repo/a/b/c/AGENTS.md", "c");
    let cwd = tmp.dir("repo/a/b/c");

    let prompt = SystemPrompt::read(&cwd, &tmp.homes());

    assert_eq!(texts(&prompt), ["root", "a", "c"]);
    assert!(prompt.as_str().starts_with(BASE.trim_end()));
}

#[test]
fn agents_md_wins_over_claude_md_in_one_folder() {
    let tmp = TempDir::new();
    tmp.dir("repo/.git");
    tmp.write("repo/AGENTS.md", "agents");
    tmp.write("repo/CLAUDE.md", "claude");
    tmp.write("repo/sub/CLAUDE.md", "sub claude");
    let cwd = tmp.dir("repo/sub");

    let prompt = SystemPrompt::read(&cwd, &tmp.homes());

    assert_eq!(texts(&prompt), ["agents", "sub claude"]);
}

#[test]
fn the_walk_stops_at_the_repository_root() {
    let tmp = TempDir::new();
    tmp.write("AGENTS.md", "above the repository");
    // A worktree's `.git` is a file, and it marks the root as well as a folder does.
    tmp.write("repo/.git", "gitdir: ../main/.git/worktrees/repo\n");
    tmp.write("repo/AGENTS.md", "repo");
    let cwd = tmp.dir("repo/src");

    assert_eq!(texts(&SystemPrompt::read(&cwd, &tmp.homes())), ["repo"]);
}

#[test]
fn outside_a_repository_only_the_cwd_is_read() {
    let tmp = TempDir::new();
    tmp.write("AGENTS.md", "parent");
    tmp.write("loose/AGENTS.md", "loose");
    let cwd = tmp.dir("loose");

    assert_eq!(texts(&SystemPrompt::read(&cwd, &tmp.homes())), ["loose"]);
}

#[test]
fn the_global_file_falls_back_to_claude_md_and_comes_first() {
    let tmp = TempDir::new();
    tmp.write("home/.claude/CLAUDE.md", "claude global");
    tmp.write("work/AGENTS.md", "project");
    let cwd = tmp.dir("work");

    let prompt = SystemPrompt::read(&cwd, &tmp.homes());
    assert_eq!(texts(&prompt), ["claude global", "project"]);
    assert!(prompt.as_str().contains("<user_instructions path="));

    tmp.write("home/.cielr/AGENTS.md", "cielr global");
    let prompt = SystemPrompt::read(&cwd, &tmp.homes());
    assert_eq!(texts(&prompt), ["cielr global", "project"]);
}

#[test]
fn the_same_files_give_the_same_bytes() {
    let tmp = TempDir::new();
    tmp.dir("repo/.git");
    tmp.write("home/.cielr/AGENTS.md", "global\r\nwith CRLF\n\n");
    tmp.write("repo/AGENTS.md", "\u{feff}root ünïcödé\n");
    tmp.write("repo/x/CLAUDE.md", "x");
    let cwd = tmp.dir("repo/x");

    let first = SystemPrompt::read(&cwd, &tmp.homes());
    let second = SystemPrompt::read(&cwd, &tmp.homes());

    assert_eq!(first.as_str().as_bytes(), second.as_str().as_bytes());
    assert_eq!(
        SystemPrompt::frozen(first.as_str().to_owned()).as_str(),
        first.as_str()
    );
}

#[test]
fn an_instruction_file_past_the_limit_is_cut() {
    let tmp = TempDir::new();
    // A 2-byte character across the limit is dropped whole.
    let text = format!(
        "{}é{}",
        "a".repeat(INSTRUCTION_FILE_MAX_BYTES - 1),
        "b".repeat(100)
    );
    let path = tmp.write("loose/AGENTS.md", &text);
    let cwd = path.parent().unwrap();

    let prompt = SystemPrompt::read(cwd, &tmp.homes());

    let kept = "a".repeat(INSTRUCTION_FILE_MAX_BYTES - 1);
    assert!(
        prompt
            .as_str()
            .contains(&format!("{kept}\n[The file is longer"))
    );
    assert!(!prompt.as_str().contains('é'));
}

#[test]
fn the_base_prompt_stays_within_its_token_budget() {
    // "Budgets" in `PLAN.md`: 1,500 tokens, at about 4 bytes a token.
    assert!(
        BASE.len() <= 6_000,
        "the base prompt is {} bytes",
        BASE.len()
    );
}

#[test]
fn the_environment_item_names_cwd_os_shell_date_and_branch() {
    let tmp = TempDir::new();
    tmp.write("repo/.git/HEAD", "ref: refs/heads/feature/x\n");
    let cwd = tmp.dir("repo/src");
    // 2026-12-04 at 23:59:59 UTC.
    let now = UNIX_EPOCH + Duration::from_secs(1_796_428_799);

    let text = environment(&cwd, "/bin/bash", now);

    let expected = format!(
        "<environment>\ncwd: {}\nos: {} {}\nshell: /bin/bash\ndate: 2026-12-04 (UTC)\ngit branch: feature/x\n</environment>",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    assert_eq!(text, expected);
}

#[test]
fn the_date_handles_leap_days_and_year_ends() {
    let day = |days: u64| {
        let text = environment(
            Path::new("/"),
            "sh",
            UNIX_EPOCH + Duration::from_secs(days * 86_400),
        );
        text.lines().nth(4).unwrap().to_owned()
    };
    assert_eq!(day(0), "date: 1970-01-01 (UTC)");
    assert_eq!(day(19_782), "date: 2024-02-29 (UTC)");
    assert_eq!(day(20_453), "date: 2025-12-31 (UTC)");
}

#[test]
fn a_worktree_head_is_read_through_its_gitdir_file() {
    let tmp = TempDir::new();
    tmp.write("main/.git/HEAD", "ref: refs/heads/main\n");
    tmp.write("main/.git/worktrees/wt/HEAD", "ref: refs/heads/topic\n");
    tmp.write("wt/.git", "gitdir: ../main/.git/worktrees/wt\n");
    let detached = "0fa1cff7c0de0fa1cff7c0de0fa1cff7c0de0fa1";
    tmp.write("main/.git/worktrees/other/HEAD", &format!("{detached}\n"));
    tmp.write(
        "other/.git",
        &format!(
            "gitdir: {}\n",
            tmp.0.join("main/.git/worktrees/other").display()
        ),
    );

    assert_eq!(
        git_head(&tmp.dir("wt/deep")),
        Some(Head::Branch("topic".into()))
    );
    assert_eq!(
        git_head(&tmp.dir("main")),
        Some(Head::Branch("main".into()))
    );
    assert_eq!(
        git_head(&tmp.dir("other")),
        Some(Head::Detached(detached.into()))
    );
    let text = environment(&tmp.dir("other"), "sh", UNIX_EPOCH);
    assert!(text.contains("git branch: none, HEAD is detached at 0fa1cff\n"));
}

#[test]
fn outside_a_repository_the_environment_says_so() {
    let tmp = TempDir::new();
    let text = environment(&tmp.dir("loose"), "sh", UNIX_EPOCH);
    assert!(text.contains("\ngit: not a repository\n"));
}

/// A tagged block of `size` bytes, tags included.
fn block(name: &str, fill: char, size: usize) -> String {
    let tags = 2 * name.len() + 5;
    format!("<{name}>{}</{name}>", fill.to_string().repeat(size - tags))
}

#[test]
fn leading_blocks_stop_at_the_first_other_text() {
    let text = " <a>x</a>\n<b-1>y <a>z</a> </b-1> tail <c>w</c>";
    let names: Vec<_> = leading_blocks(text).iter().map(|b| b.name).collect();
    assert_eq!(names, ["a", "b-1"]);
    // The first `</b-1>` after `<b-1>` ends it, and `<1x>` is not a tag name.
    assert_eq!(&text[leading_blocks(text)[1].start..][..5], "<b-1>");
    assert!(leading_blocks("<1x>a</1x>").is_empty());
    assert!(leading_blocks("<a>never closed").is_empty());
}

#[test]
fn a_held_block_is_dropped_and_a_changed_one_kept() {
    let mode = block("mode", 'p', REPEAT_BLOCK_MIN_BYTES);
    let request = block("user_request", 'r', REPEAT_BLOCK_MIN_BYTES);
    let held = hash(&mode);
    let text = format!("{mode}\n\n{request}");

    let checked = drop_repeats(&text, |name| (name == "mode").then_some(held.as_str()));
    assert_eq!(checked.text, request);
    // Only the request is new to the thread.
    let names: Vec<_> = checked.held.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["user_request"]);

    let changed = block("mode", 'd', REPEAT_BLOCK_MIN_BYTES);
    let text = format!("{changed}\n{request}");
    let checked = drop_repeats(&text, |name| (name == "mode").then_some(held.as_str()));
    assert_eq!(checked.text, text);
    assert_eq!(checked.held[0].hash, hash(&changed));
}

#[test]
fn the_last_block_and_short_blocks_are_never_dropped() {
    let request = block("user_request", 'r', REPEAT_BLOCK_MIN_BYTES);
    let short = block("mode", 's', REPEAT_BLOCK_MIN_BYTES - 1);
    let text = format!("{short}{request}");
    let hashes = [hash(&short), hash(&request)];
    let latest = |name: &str| {
        Some(
            if name == "mode" {
                &hashes[0]
            } else {
                &hashes[1]
            }
            .as_str(),
        )
    };

    let checked = drop_repeats(&text, latest);

    assert_eq!(checked.text, text);
    // A short block is never compared, so it is not held either.
    assert_eq!(checked.held.len(), 1);
}
