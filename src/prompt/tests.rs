//! Tests of the prompt builder. Every test works in a temp folder of its own and passes its own
//! `Homes`, so none reads the real home folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use super::environment::{Head, environment, git_head};
use super::instructions::without_verbatim_prefix;
use super::repeats::{Latest, drop_repeats, hash, leading_blocks};
use super::*;
use crate::limits::{
    INSTRUCTION_FILE_MAX_BYTES, INSTRUCTION_FILES_MAX_BYTES, REPEAT_BLOCK_MIN_BYTES,
};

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
fn a_global_file_inside_the_repository_goes_in_once() {
    let tmp = TempDir::new();
    tmp.dir("repo/.git");
    tmp.write("repo/AGENTS.md", "shared");
    let cwd = tmp.dir("repo");
    let homes = Homes {
        cielr: cwd.clone(),
        user: None,
    };

    let prompt = SystemPrompt::read(&cwd, &homes);

    assert_eq!(texts(&prompt), ["shared"]);
    assert!(prompt.as_str().contains("<user_instructions path="));
}

#[test]
fn only_a_missing_file_lets_the_next_one_in() {
    let tmp = TempDir::new();
    // An empty file still wins over the next one, and adds nothing to the prompt.
    tmp.write("home/.cielr/AGENTS.md", "\n");
    tmp.write("home/.claude/CLAUDE.md", "claude global");
    tmp.dir("repo/.git");
    tmp.write("repo/AGENTS.md", "");
    tmp.write("repo/CLAUDE.md", "root claude");
    tmp.write("repo/a/CLAUDE.md", "a claude");
    let cwd = tmp.dir("repo/a");

    let prompt = SystemPrompt::read(&cwd, &tmp.homes());
    assert_eq!(texts(&prompt), ["a claude"]);

    // A file that cannot be read wins too. Skipped where the test user reads it anyway.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = tmp.write("repo/a/AGENTS.md", "locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&locked).is_err() {
            assert!(texts(&SystemPrompt::read(&cwd, &tmp.homes())).is_empty());
        }
    }
}

#[cfg(unix)]
#[test]
fn a_symlinked_cwd_is_walked_through_its_real_folders() {
    let tmp = TempDir::new();
    tmp.dir("repo/.git");
    tmp.write("repo/.git/HEAD", "ref: refs/heads/main\n");
    tmp.write("repo/AGENTS.md", "root");
    tmp.write("repo/sub/AGENTS.md", "sub");
    let link = tmp.0.join("link");
    std::os::unix::fs::symlink(tmp.0.join("repo/sub"), &link).unwrap();

    assert_eq!(
        texts(&SystemPrompt::read(&link, &tmp.homes())),
        ["root", "sub"]
    );
    let text = environment(&link, "sh", UNIX_EPOCH);
    assert!(text.contains(&format!("cwd: {}\n", link.display())));
    assert!(text.contains("git branch: main\n"));
}

#[test]
fn windows_verbatim_prefixes_are_left_out() {
    let plain = |path: &str| without_verbatim_prefix(PathBuf::from(path));
    assert_eq!(plain(r"\\?\C:\repo"), PathBuf::from(r"C:\repo"));
    assert_eq!(
        plain(r"\\?\UNC\host\share\repo"),
        PathBuf::from(r"\\host\share\repo")
    );
    // A verbatim path with no drive letter has no shorter form.
    assert_eq!(
        plain(r"\\?\Volume{x}\repo"),
        PathBuf::from(r"\\?\Volume{x}\repo")
    );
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
    // The BOM and trailing whitespace are left out. Line endings stay as written.
    assert!(
        first
            .as_str()
            .contains(">\nglobal\r\nwith CRLF\n</user_instructions>")
    );
    assert!(
        first
            .as_str()
            .contains(">\nroot ünïcödé\n</project_instructions>")
    );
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
fn an_instruction_file_of_exactly_the_limit_is_whole() {
    let tmp = TempDir::new();
    let text = "a".repeat(INSTRUCTION_FILE_MAX_BYTES);
    let path = tmp.write("loose/AGENTS.md", &text);

    let prompt = SystemPrompt::read(path.parent().unwrap(), &tmp.homes());

    assert!(
        prompt
            .as_str()
            .contains(&format!("{text}\n</project_instructions>"))
    );
}

#[test]
fn the_instruction_files_together_are_cut_at_the_total_limit() {
    let tmp = TempDir::new();
    let part = INSTRUCTION_FILES_MAX_BYTES / 2 - 10;
    tmp.write("home/.cielr/AGENTS.md", &"g".repeat(part));
    tmp.dir("repo/.git");
    tmp.write("repo/AGENTS.md", &"r".repeat(part));
    tmp.write("repo/s/AGENTS.md", &"s".repeat(part));
    let deep = tmp.write("repo/s/d/AGENTS.md", &"d".repeat(part));

    let prompt = SystemPrompt::read(deep.parent().unwrap(), &tmp.homes());

    let note = format!(
        "[The instruction files together are longer than {INSTRUCTION_FILES_MAX_BYTES} bytes, so this one was cut here. Read it for the rest.]\n"
    );
    assert!(
        prompt
            .as_str()
            .contains(&format!("{}\n</user", "g".repeat(part)))
    );
    assert!(
        prompt
            .as_str()
            .contains(&format!("{}\n</project", "r".repeat(part)))
    );
    assert!(
        prompt
            .as_str()
            .contains(&format!(">\n{}\n{note}</project", "s".repeat(20)))
    );
    // A file wholly past the limit keeps its path, so the model can read it.
    assert!(
        prompt
            .as_str()
            .contains(&format!("path=\"{}\">\n{note}</project", deep.display()))
    );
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
    assert!(leading_blocks("<a x=\"1\">y</a>").is_empty());
    assert!(leading_blocks("<a>never closed").is_empty());
}

/// A `Latest` map that holds each of `blocks` under its own name.
fn holding(blocks: &[(&str, &str)]) -> Latest {
    blocks
        .iter()
        .map(|(name, block)| (name.to_string(), hash(block)))
        .collect()
}

#[test]
fn a_held_block_is_dropped_and_a_changed_one_kept() {
    let mode = block("mode", 'p', REPEAT_BLOCK_MIN_BYTES);
    let tools = block("tools", 't', REPEAT_BLOCK_MIN_BYTES);
    let request = block("user_request", 'r', REPEAT_BLOCK_MIN_BYTES);
    let mut latest = holding(&[("mode", &mode), ("tools", &tools)]);
    let text = format!("{mode}\n\n{tools}\n{request}");

    let checked = drop_repeats(&text, &mut latest);
    assert_eq!(checked.text, request);
    // Only the request is new to the thread.
    let names: Vec<_> = checked.held.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["user_request"]);

    let changed = block("mode", 'd', REPEAT_BLOCK_MIN_BYTES);
    let text = format!("{changed}\n{request}");
    let checked = drop_repeats(&text, &mut latest);
    assert_eq!(checked.text, text);
    assert_eq!(checked.held[0].hash, hash(&changed));
}

#[test]
fn the_last_block_and_short_blocks_are_never_dropped() {
    let request = block("user_request", 'r', REPEAT_BLOCK_MIN_BYTES);
    let short = block("mode", 's', REPEAT_BLOCK_MIN_BYTES - 1);
    let text = format!("{short}{request}");
    let mut latest = holding(&[("mode", &short), ("user_request", &request)]);

    let checked = drop_repeats(&text, &mut latest);

    assert_eq!(checked.text, text);
    // A short block is never dropped, but the thread holds it like any other.
    assert_eq!(checked.held.len(), 2);
}

#[test]
fn a_short_plan_block_makes_the_default_block_new_again() {
    let default = block("mode", 'd', REPEAT_BLOCK_MIN_BYTES);
    let plan = block("mode", 'p', REPEAT_BLOCK_MIN_BYTES - 1);
    let request = block("user_request", 'r', 40);
    let mut latest = holding(&[("mode", &default)]);

    drop_repeats(&format!("{plan}{request}"), &mut latest);
    let back = format!("{default}{request}");
    let checked = drop_repeats(&back, &mut latest);

    assert_eq!(checked.text, back);
}

#[test]
fn a_block_is_compared_with_the_latest_of_its_name_in_the_same_prompt() {
    let a = block("m", 'a', REPEAT_BLOCK_MIN_BYTES);
    let b = block("m", 'b', REPEAT_BLOCK_MIN_BYTES);
    let request = block("user_request", 'r', 40);
    let mut latest = holding(&[("m", &a)]);

    let text = format!("{a}{b}{a}{request}");
    let checked = drop_repeats(&text, &mut latest);

    // The first A repeats the held one. The second follows B, so the model needs it again.
    assert_eq!(checked.text, format!("{b}{a}{request}"));
    assert_eq!(latest["m"], hash(&a));
}
