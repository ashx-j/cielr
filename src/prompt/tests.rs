//! Tests of the prompt builder. Every test works in a temp folder of its own and passes its own
//! `Homes`, so none reads the real home folder.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use super::catalog::{Catalog, Expanded};
#[cfg(unix)]
use super::environment::checkout;
use super::environment::{Head, environment, git_head};
use super::frontmatter::{self, Frontmatter};
use super::instructions::without_verbatim_prefix;
use super::repeats::{Latest, drop_repeats, hash, leading_blocks};
use super::*;
use crate::limits::{
    COMMANDS_MAX, DESCRIPTION_MAX_CHARS, FOLDER_ENTRIES_MAX, FRONTMATTER_MAX_BYTES,
    GIT_HEAD_MAX_BYTES, INSTRUCTION_FILE_MAX_BYTES, INSTRUCTION_FILES_MAX_BYTES,
    LOADED_FILE_MAX_BYTES, REPEAT_BLOCK_MIN_BYTES, SKILLS_LIST_MAX_BYTES, SKILLS_MAX,
};
use crate::tools::test_support::link_folder;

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
        // With the system's separators throughout, as cielR prints it.
        path.components().collect()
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

#[test]
fn a_symlinked_cwd_is_walked_through_its_real_folders() {
    let tmp = TempDir::new();
    tmp.dir("repo/.git");
    tmp.write("repo/.git/HEAD", "ref: refs/heads/main\n");
    tmp.write("repo/AGENTS.md", "root");
    tmp.write("repo/sub/AGENTS.md", "sub");
    let link = tmp.0.join("link");
    link_folder(&tmp.0.join("repo").join("sub"), &link);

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
    // One path has no drive letter, and the others name something else without the prefix.
    for kept in [
        r"\\?\Volume{x}\repo",
        r"\\?\C:\repo\w7.md.",
        r"\\?\C:\repo \w7.md",
    ] {
        assert_eq!(plain(kept), PathBuf::from(kept));
    }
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
    tmp.write("main/.git/modules/sub/HEAD", "ref: refs/heads/sub\n");
    tmp.write("main/sub/.git", "gitdir: ../.git/modules/sub\n");
    assert_eq!(
        git_head(&tmp.dir("main/sub")),
        Some(Head::Branch("sub".into()))
    );
    let text = environment(&tmp.dir("other"), "sh", UNIX_EPOCH);
    assert!(text.contains("git branch: none, HEAD is detached at 0fa1cff\n"));
}

#[test]
fn a_branch_is_the_first_line_of_head_and_no_longer_than_1_kb() {
    let tmp = TempDir::new();
    let start = "ref: refs/heads/";
    let longest = "x".repeat(GIT_HEAD_MAX_BYTES - start.len());
    let branch = |name: &str| Head::Branch(name.into());
    for (head, expected) in [
        (format!("{start}büro/fix-1\r\n"), branch("büro/fix-1")),
        (format!("{start}topic\n\nmore\n"), branch("topic")),
        (format!("{start}{longest}\n"), branch(&longest)),
        (format!("{start}{longest}x\n"), Head::Unknown),
        (format!("{start}a\rb\n"), Head::Unknown),
    ] {
        tmp.write("repo/.git/HEAD", &head);
        assert_eq!(git_head(&tmp.dir("repo")), Some(expected), "{head:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_head_that_is_a_pipe_or_has_no_end_is_unknown() {
    use crate::tools::test_support::{in_time, make_pipe};

    let zero = |path: &Path| std::os::unix::fs::symlink("/dev/zero", path).unwrap();
    for make in [make_pipe, zero] {
        for file in [
            "repo/.git/HEAD",
            "repo/.git",
            "main/.git/worktrees/wt/HEAD",
            "main/.git/worktrees/wt/gitdir",
        ] {
            let tmp = TempDir::new();
            tmp.write("wt/.git", "gitdir: ../main/.git/worktrees/wt");
            let path = tmp.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            make(&path);
            let cwd = tmp.dir(match file.starts_with("repo") {
                true => "repo",
                false => "wt",
            });
            let of = cwd.canonicalize().unwrap();
            let (head, checkout) = in_time(move || (git_head(&cwd), checkout(&cwd)));
            assert_eq!(head, Some(Head::Unknown), "{file}");
            // The folder counts as the one of no other repository.
            let own = [of.clone(), of.join(".git")];
            assert!(own.contains(&checkout), "{file} {checkout:?}");
        }
    }
}

#[cfg(windows)]
#[test]
fn a_worktree_leads_only_to_a_drive() {
    let tmp = TempDir::new();
    tmp.write("main/HEAD", "ref: refs/heads/topic");
    let main = tmp.0.join("main");
    let (drive, rest) = main.to_str().unwrap().split_at(2);
    let share = format!("{}$", &drive[..1]);
    for (start, expected) in [
        (drive.to_owned(), Head::Branch("topic".into())),
        // As git in WSL writes it.
        (String::new(), Head::Branch("topic".into())),
        (format!(r"\??\UNC\localhost\{share}"), Head::Unknown),
        (format!(r"\\localhost\{share}"), Head::Unknown),
        (format!(r"\\?\UNC\localhost\{share}"), Head::Unknown),
        (format!(r"\\.\{drive}"), Head::Unknown),
    ] {
        tmp.write("wt/.git", &format!("gitdir: {start}{rest}"));
        assert_eq!(git_head(&tmp.0.join("wt")), Some(expected), "{start}");
    }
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

/// Writes a skill folder with a `SKILL.md` of the given description.
fn skills(cwd: &Path, homes: &Homes) -> Skills {
    catalog::skills(&Guard::new(cwd, homes))
}

fn skill(tmp: &TempDir, folder: &str, name: &str, description: &str) -> PathBuf {
    let text =
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nDo {name}.\n");
    tmp.write(&format!("{folder}/{name}/SKILL.md"), &text)
}

#[test]
fn frontmatter_reads_its_fields_and_skips_the_rest() {
    let (fields, body) = frontmatter::split(
        "\u{feff}---\nname: \"quoted \\\"name\\\"\"\nlicense: MIT\nmetadata:\n  description: nested\n# a comment\ndescription: >-\n  folded over\n\n  2 lines\nargument-hint: 'it''s'\n---\nbody\n",
    );
    assert_eq!(fields.name.as_deref(), Some("quoted \"name\""));
    assert_eq!(fields.description.as_deref(), Some("folded over 2 lines"));
    assert_eq!(fields.argument_hint.as_deref(), Some("it's"));
    assert_eq!(body, "body\n");

    let (fields, _) = frontmatter::split("---\ndescription: plain: with colon\n  and more\n---\n");
    assert_eq!(
        fields.description.as_deref(),
        Some("plain: with colon and more")
    );
}

#[test]
fn a_missing_or_broken_frontmatter_leaves_the_whole_file_as_body() {
    for (text, unclosed) in [
        ("# Title\nname: x\n", false),
        ("", false),
        ("---\nname: x\n# never closed\n", true),
    ] {
        let (fields, body) = frontmatter::split(text);
        let expected = Frontmatter {
            unclosed,
            ..Frontmatter::default()
        };
        assert_eq!(fields, expected);
        assert_eq!(body, text);
    }
}

#[test]
fn frontmatter_lines_may_end_in_crlf() {
    let (fields, body) = frontmatter::split("---\r\nname: x\r\n---\r\nbody\r\n");
    assert_eq!(fields.name.as_deref(), Some("x"));
    assert_eq!(body, "body\r\n");
}

#[test]
fn a_skill_without_frontmatter_takes_its_folder_name_and_first_line() {
    let tmp = TempDir::new();
    tmp.write(
        "home/.cielr/skills/plain/SKILL.md",
        "\n## Plain steps\nmore\n",
    );
    tmp.write(
        "home/.cielr/skills/broken/SKILL.md",
        "---\nname: other\nnever closed\n",
    );
    tmp.write(
        "home/.cielr/skills/bad/SKILL.md",
        "---\nname: two words\n---\n",
    );
    tmp.write("home/.cielr/skills/no-file/README.md", "not a skill");

    let skills = skills(&tmp.dir("work"), &tmp.homes());

    let listed: Vec<_> = skills
        .list
        .iter()
        .map(|s| (s.name.as_str(), s.description.as_str()))
        .collect();
    assert_eq!(
        listed,
        [("broken", "never closed"), ("plain", "Plain steps")]
    );
}

#[test]
fn a_skill_in_2_folders_is_listed_once_from_the_first_folder() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    skill(&tmp, "work/.agents/skills", "review", "project review");
    let user = skill(&tmp, "home/.claude/skills", "review", "user review");
    skill(&tmp, "home/.agents/skills", "alpha", "alpha skill");

    let skills = skills(&cwd, &tmp.homes());

    let names: Vec<_> = skills.list.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["alpha", "review"]);
    assert_eq!(skills.list[1].description, "user review");
    assert_eq!(skills.list[1].path.file_name(), user.file_name());
    assert!(
        skills.list[1]
            .path
            .ends_with(".claude/skills/review/SKILL.md")
    );
    assert!(!skills.more);
}

#[test]
fn the_system_prompt_lists_the_skills_and_keeps_its_bytes() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    tmp.write("work/AGENTS.md", "project");
    skill(&tmp, "home/.cielr/skills", "zeta", "last");
    skill(&tmp, "work/.claude/skills", "beta", "first");

    let first = SystemPrompt::read(&cwd, &tmp.homes());
    let second = SystemPrompt::read(&cwd, &tmp.homes());

    assert_eq!(first, second);
    let text = first.as_str();
    let skills = &text[text.find("\n\n<skills>\n").unwrap()..];
    assert!(text.ends_with("</skills>"));
    let lines: Vec<_> = skills.lines().filter(|l| l.starts_with("- ")).collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("- beta: first ("));
    assert!(lines[1].starts_with("- zeta: last ("));
    let end = Path::new("zeta").join("SKILL.md");
    assert!(lines[1].ends_with(&format!("{})", end.display())));
    assert!(text.find("<project_instructions").unwrap() < text.find("<skills>").unwrap());

    let empty = TempDir::new();
    let prompt = SystemPrompt::read(&empty.dir("work"), &empty.homes());
    assert!(!prompt.as_str().contains("<skills>"));
}

#[test]
fn slash_and_dollar_both_load_a_skill() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    skill(&tmp, "home/.claude/skills", "review", "reviews code");
    let catalog = Catalog::read(&cwd, &tmp.homes());
    let path = catalog.skills.list[0].path.display().to_string();

    let expected = format!(
        "<skill name=\"review\" path=\"{path}\">\n# review\n\nDo review.\n</skill>\n\nthe parser"
    );
    assert_eq!(
        catalog.expand("/review the parser"),
        Expanded::Text(expected.clone())
    );
    assert_eq!(
        catalog.expand("  $review \n the parser \n"),
        Expanded::Text(expected)
    );
    assert_eq!(
        catalog.expand("$review"),
        Expanded::Text(format!(
            "<skill name=\"review\" path=\"{path}\">\n# review\n\nDo review.\n</skill>"
        ))
    );
    for plain in ["/reviews", "review", "please /review", "/", "$"] {
        assert_eq!(catalog.expand(plain), Expanded::Plain, "{plain}");
    }
    // A skill whose file is gone reaches the model as plain text.
    fs::remove_dir_all(tmp.0.join("home/.claude/skills/review")).unwrap();
    assert_eq!(catalog.expand("/review"), Expanded::Plain);
}

#[test]
fn a_command_template_replaces_the_prompt() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    tmp.write(
        "work/.claude/commands/fix.md",
        "---\ndescription: Fix an issue\nargument-hint: <issue>\n---\nFix issue $ARGUMENTS, then test $ARGUMENTS.\n",
    );
    tmp.write("work/.claude/commands/plain.md", "Run the plain steps.\n");
    let catalog = Catalog::read(&cwd, &tmp.homes());

    let text = |prompt: &str| match catalog.expand(prompt) {
        Expanded::Text(text) => text,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        text("/fix #12 now"),
        "Fix issue #12 now, then test #12 now."
    );
    assert_eq!(text("$fix"), "Fix issue , then test .");
    assert_eq!(text("/plain"), "Run the plain steps.");
    assert_eq!(
        text("/plain and lint"),
        "Run the plain steps.\n\nARGUMENTS: and lint"
    );
}

#[test]
fn command_precedence_follows_the_folder_order() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    tmp.write("home/.cielr/commands/ship.md", "cielr home");
    tmp.write("home/.claude/commands/ship.md", "claude home");
    tmp.write("work/.claude/commands/ship.md", "project");
    tmp.write("work/.cielr/commands/local.md", "cielr project");
    tmp.write("work/.claude/commands/local.md", "claude project");
    // `/compact` stays the built-in, and a command wins over a skill of its name.
    tmp.write("work/.claude/commands/compact.md", "never");
    skill(&tmp, "home/.claude/skills", "compact", "never");
    tmp.write("work/.claude/commands/review.md", "the command");
    skill(&tmp, "home/.claude/skills", "review", "the skill");
    let catalog = Catalog::read(&cwd, &tmp.homes());

    assert_eq!(
        catalog.expand("/ship"),
        Expanded::Text("cielr home".to_owned())
    );
    assert_eq!(
        catalog.expand("/local"),
        Expanded::Text("cielr project".to_owned())
    );
    assert_eq!(
        catalog.expand("$review"),
        Expanded::Text("the command".to_owned())
    );
    assert_eq!(catalog.expand("/compact"), Expanded::Compact(""));
    assert_eq!(
        catalog.expand(" /compact keep the test names "),
        Expanded::Compact("keep the test names")
    );
    assert_eq!(catalog.expand("$compact"), Expanded::Plain);
    let names: Vec<_> = catalog.commands.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["local", "review", "ship"]);
    let skills: Vec<_> = catalog
        .skills
        .list
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(skills, ["review"]);
}

#[test]
fn available_commands_list_compact_commands_then_skills_once_each() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    tmp.write(
        "work/.claude/commands/fix.md",
        "---\nargument-hint: <issue>\n---\nFix it\n",
    );
    tmp.write("work/.claude/commands/review.md", "Review the diff\n");
    skill(&tmp, "home/.claude/skills", "review", "the skill");
    skill(&tmp, "home/.claude/skills", "debug", "find bugs");
    let catalog = Catalog::read(&cwd, &tmp.homes());

    let listed = serde_json::to_value(catalog.available_commands()).unwrap();

    assert_eq!(
        listed,
        serde_json::json!([
            {"name": "compact", "description": "Compact the conversation, with optional instructions for the summary", "input": {"hint": "instructions for the summary"}},
            {"name": "fix", "description": "Fix it", "input": {"hint": "<issue>"}},
            {"name": "review", "description": "Review the diff"},
            {"name": "debug", "description": "find bugs"},
        ])
    );
}

#[test]
fn skills_json_has_the_contract_shape() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    skill(&tmp, "home/.cielr/skills", "review", "reviews code");
    tmp.write(
        "work/.cielr/commands/fix.md",
        "---\ndescription: Fix it\n---\nFix $ARGUMENTS\n",
    );
    let catalog = Catalog::read(&cwd, &tmp.homes());
    let path = catalog.skills.list[0].path.display().to_string();

    assert_eq!(
        catalog.to_json(),
        serde_json::json!({
            "skills": [{"name": "review", "description": "reviews code", "path": path}],
            "commands": [
                {"name": "compact", "description": "Compact the conversation, with optional instructions for the summary"},
                {"name": "fix", "description": "Fix it"},
            ],
        })
    );
}

#[test]
fn skill_and_command_counts_stop_at_their_limits() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    for n in 0..=SKILLS_MAX {
        tmp.write(&format!("home/.cielr/skills/s{n:03}/SKILL.md"), "text");
    }
    for n in 0..=COMMANDS_MAX {
        tmp.write(&format!("home/.cielr/commands/c{n:03}.md"), "text");
    }

    let catalog = Catalog::read(&cwd, &tmp.homes());

    assert_eq!(catalog.skills.list.len(), SKILLS_MAX);
    assert!(catalog.skills.more);
    assert_eq!(catalog.commands.len(), COMMANDS_MAX);
    let prompt = SystemPrompt::read(&cwd, &tmp.homes());
    assert!(
        prompt
            .as_str()
            .contains("[More skills exist. Only these are listed.]")
    );
}

#[test]
fn long_files_are_cut_where_their_limits_say() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    let long = "x".repeat(DESCRIPTION_MAX_CHARS + 10);
    skill(&tmp, "home/.cielr/skills", "wordy", &long);
    // A frontmatter that ends past the read start counts as none.
    let padding = "y".repeat(FRONTMATTER_MAX_BYTES);
    tmp.write(
        "home/.cielr/skills/late/SKILL.md",
        &format!("---\nname: other\nz: {padding}\n---\n"),
    );
    tmp.write(
        "home/.cielr/commands/big.md",
        &"é".repeat(LOADED_FILE_MAX_BYTES),
    );
    let catalog = Catalog::read(&cwd, &tmp.homes());

    let wordy = &catalog.skills.list[1];
    assert_eq!(wordy.description.chars().count(), DESCRIPTION_MAX_CHARS);
    assert_eq!(catalog.skills.list[0].name, "late");
    let Expanded::Text(text) = catalog.expand("/big") else {
        panic!("not loaded");
    };
    let note = format!(
        "\n[{} is longer than {LOADED_FILE_MAX_BYTES} bytes and was cut here. Read it for the rest.]",
        catalog.commands[0].path.display()
    );
    let body = text.strip_suffix(&note).unwrap();
    assert_eq!(body.len(), LOADED_FILE_MAX_BYTES);
}

#[test]
fn an_empty_filled_template_leaves_the_prompt_plain() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    tmp.write(
        "work/.claude/commands/empty.md",
        "---\ndescription: nothing\n---\n\n",
    );
    tmp.write("work/.claude/commands/echo.md", "$ARGUMENTS\n");
    let catalog = Catalog::read(&cwd, &tmp.homes());

    assert_eq!(catalog.expand("/empty"), Expanded::Plain);
    assert_eq!(catalog.expand("/empty fix it"), Expanded::Plain);
    assert_eq!(catalog.expand("/echo"), Expanded::Plain);
    assert_eq!(catalog.expand("/echo hi"), Expanded::Text("hi".to_owned()));
}

#[test]
fn only_plain_names_are_listed() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    for (folder, name) in [
        ("ok", "ns:tool.v2_x-y"),
        ("slash", "a/b"),
        ("backslash", "a\\b"),
        ("quote", "q\"uote<x>"),
        ("space", "two words"),
    ] {
        tmp.write(
            &format!("home/.cielr/skills/{folder}/SKILL.md"),
            &format!("---\nname: {name}\n---\n"),
        );
    }
    tmp.write("work/.claude/commands/ünï.md", "text");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let folder = tmp
            .dir("home/.cielr/skills")
            .join(std::ffi::OsStr::from_bytes(b"bad\xff"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("SKILL.md"), "---\nname: named\n---\n").unwrap();
    }

    let catalog = Catalog::read(&cwd, &tmp.homes());

    let names: Vec<_> = catalog
        .skills
        .list
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["ns:tool.v2_x-y"]);
    assert!(catalog.commands.is_empty());
}

#[test]
fn a_binary_skill_file_gives_a_description_without_control_characters() {
    let tmp = TempDir::new();
    let path = tmp.dir("home/.cielr/skills/blob").join("SKILL.md");
    fs::write(&path, b"\x00\x01\xff\xfeA\x07B\x1b[0m\x00\n").unwrap();

    let skills = skills(&tmp.dir("work"), &tmp.homes());

    assert_eq!(skills.list[0].description, "\u{fffd}\u{fffd}AB[0m");
}

#[test]
fn the_skill_list_stops_at_its_byte_limit() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    let long = "d".repeat(DESCRIPTION_MAX_CHARS);
    let count = SKILLS_LIST_MAX_BYTES / DESCRIPTION_MAX_CHARS + 2;
    for n in 0..count {
        skill(&tmp, "home/.cielr/skills", &format!("s{n:02}"), &long);
    }

    let prompt = SystemPrompt::read(&cwd, &tmp.homes());

    let block = &prompt.as_str()[prompt.as_str().find("<skills>").unwrap()..];
    let lines: Vec<_> = block.lines().filter(|l| l.starts_with("- ")).collect();
    let listed: usize = lines.iter().map(|line| line.len() + 1).sum();
    assert!(lines.len() < count);
    assert!(listed <= SKILLS_LIST_MAX_BYTES);
    // The next line, as long as the others, did not fit.
    assert!(listed + lines[0].len() + 1 > SKILLS_LIST_MAX_BYTES);
    assert!(block.contains("[More skills exist. Only these are listed.]"));
}

#[test]
fn a_folder_is_read_up_to_its_entry_limit() {
    let tmp = TempDir::new();
    for n in 0..=FOLDER_ENTRIES_MAX {
        tmp.write(&format!("many/{n}"), "");
    }
    let reads = Cell::new(0);

    catalog::collect(
        &[tmp.0.join("many")],
        usize::MAX,
        |_| {
            reads.set(reads.get() + 1);
            None::<String>
        },
        String::as_str,
    );

    assert_eq!(reads.get(), FOLDER_ENTRIES_MAX);
}

/// Opening a FIFO waits for a writer, so a read that opened one would never return.
#[cfg(unix)]
#[test]
fn a_fifo_is_skipped_without_waiting_for_a_writer() {
    let tmp = TempDir::new();
    let cwd = tmp.dir("work");
    tmp.dir("work/.claude/commands");
    tmp.dir("home/.cielr/skills/pipe");
    for fifo in [
        "work/AGENTS.md",
        "work/.claude/commands/pipe.md",
        "home/.cielr/skills/pipe/SKILL.md",
    ] {
        let made = std::process::Command::new("mkfifo")
            .arg(tmp.0.join(fifo))
            .status()
            .unwrap();
        assert!(made.success());
    }
    let homes = tmp.homes();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = (
            Catalog::read(&cwd, &homes),
            SystemPrompt::read(&cwd, &homes),
        );
        let _ = send.send(read);
    });

    let (catalog, prompt) = receive
        .recv_timeout(Duration::from_secs(5))
        .expect("a FIFO blocked the read");

    assert!(catalog.skills.list.is_empty());
    assert!(catalog.commands.is_empty());
    assert!(!prompt.as_str().contains("<project_instructions"));
}

#[test]
#[cfg(unix)]
fn a_projects_link_out_of_the_repository_loads_only_a_md_file() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new();
    let (key, notes) = (
        tmp.write("user/id_ed25519", "KEY"),
        tmp.write("user/notes.md", "NOTES"),
    );
    let inside = tmp.write("repo/docs/agents.txt", "INSIDE");
    tmp.dir("repo/.git");
    let cwd = tmp.dir("repo/app/ui");
    tmp.dir("home/.cielr");
    let link = |target: &Path, path: &str| {
        let path = tmp.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, &path).unwrap();
        path.display().to_string()
    };
    // The user's own file may lead anywhere.
    link(&inside, "home/.cielr/AGENTS.md");
    link(&key, "home/.claude/skills/own/SKILL.md");
    link(&inside, "repo/AGENTS.md");
    link(&notes, "repo/app/CLAUDE.md");
    link(&notes, "repo/app/ui/.claude/skills/kept/SKILL.md");
    let refused = [
        link(&key, "repo/app/ui/AGENTS.md"),
        link(&key, "repo/app/ui/.claude/skills/sent/SKILL.md"),
    ];
    link(&key, "repo/app/ui/.claude/commands/sent.md");

    let prompt = SystemPrompt::read(&cwd, &tmp.homes());
    assert_eq!(texts(&prompt), ["INSIDE", "INSIDE", "NOTES"]);
    let real = |path: &String| {
        path.replace(
            tmp.0.to_str().unwrap(),
            instructions::real(&tmp.0).to_str().unwrap(),
        )
    };
    assert_eq!(prompt.not_loaded(), refused.each_ref().map(real));
    let catalog = Catalog::read(&cwd, &tmp.homes());
    let names: Vec<_> = catalog
        .skills
        .list
        .iter()
        .map(|skill| &*skill.name)
        .collect();
    assert_eq!(names, ["kept", "own"]);
    assert!(catalog.commands.is_empty());

    // The link changes after the list was made.
    let skill = tmp.0.join("repo/app/ui/.claude/skills/kept/SKILL.md");
    fs::remove_file(&skill).unwrap();
    symlink(&key, &skill).unwrap();
    assert_eq!(catalog.expand("/kept"), Expanded::Plain);
}

#[test]
#[cfg(windows)]
fn a_projects_link_to_another_share_loads_nothing() {
    use crate::tools::test_support::{make_link, over_network};

    let tmp = TempDir::new();
    let notes = tmp.write("main/notes.md", "NOTES");
    let skill = tmp.write("main/skills/kept/SKILL.md", "a skill");
    let command = tmp.write("main/commands/kept.md", "a command");
    let head = tmp.write("main/HEAD", "ref: refs/heads/topic");
    let folders = [&skill, &command].map(|file| file.ancestors().nth(1).unwrap());
    for (kind, follows) in [("drive", true), ("share", false)] {
        let cwd = tmp.dir(kind);
        let links = [
            (notes.as_path(), "AGENTS.md"),
            (folders[0].parent().unwrap(), ".claude/skills"),
            (folders[1], ".claude/commands"),
            (&head, ".git/HEAD"),
        ];
        let links = links.map(|(target, link)| {
            let link: PathBuf = cwd.join(link).components().collect();
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            let target = match follows {
                true => target.to_owned(),
                false => over_network(target),
            };
            make_link(&target, &link).then_some(link)
        });
        let [Some(agents), Some(_), Some(_), Some(_)] = links else {
            return;
        };

        let prompt = SystemPrompt::read(&cwd, &tmp.homes());
        let catalog = Catalog::read(&cwd, &tmp.homes());
        let expected: &[&str] = if follows { &["NOTES"] } else { &[] };
        assert_eq!(texts(&prompt), expected);
        assert_eq!(prompt.not_loaded().is_empty(), follows, "{agents:?}");
        assert_eq!(catalog.skills.list.len(), usize::from(follows));
        assert_eq!(catalog.commands.len(), usize::from(follows));
        let branch = match follows {
            true => Head::Branch("topic".into()),
            false => Head::Unknown,
        };
        assert_eq!(git_head(&cwd), Some(branch));
    }
}
