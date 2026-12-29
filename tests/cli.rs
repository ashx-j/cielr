//! The command-line behavior Ciel relies on.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_cielr");

#[test]
fn version_prints_name_and_version() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    let expected = format!("cielr {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}

#[test]
fn skills_prints_the_contract_json() {
    let tmp = std::env::temp_dir().join(format!("cielr-cli-skills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let write = |path: &str, text: &str| {
        let path = tmp.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "cielr/skills/review/SKILL.md",
        "---\nname: review\ndescription: Reviews code\n---\nSteps\n",
    );
    write(
        "home/.claude/commands/fix.md",
        "---\ndescription: Fix an issue\n---\nFix $ARGUMENTS\n",
    );
    std::fs::create_dir_all(tmp.join("work")).unwrap();

    let out = Command::new(BIN)
        .args(["skills", "--json", "--route", "chatgpt", "--cwd"])
        .arg(tmp.join("work"))
        .env("CIELR_HOME", tmp.join("cielr"))
        .env("HOME", tmp.join("home"))
        .env("USERPROFILE", tmp.join("home"))
        .output()
        .unwrap();
    let skill = tmp
        .join("cielr/skills/review/SKILL.md")
        .canonicalize()
        .unwrap();
    // cielR prints a path as the user writes it, without the prefix Windows resolves it with.
    let skill = skill.to_str().unwrap();
    let skill = skill.strip_prefix(r"\\?\").unwrap_or(skill);
    let _ = std::fs::remove_dir_all(&tmp);

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        printed,
        serde_json::json!({
            "skills": [{"name": "review", "description": "Reviews code", "path": skill}],
            "commands": [
                {"name": "compact", "description": "Compact the conversation, with optional instructions for the summary"},
                {"name": "fix", "description": "Fix an issue"},
            ],
        })
    );
}

#[test]
fn a_non_unicode_cwd_never_selects_the_replacement_character_folder() {
    use std::ffi::OsString;
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;
    use std::process::Stdio;

    let tmp = std::env::temp_dir().join(format!("cielr-cli-cwd-{}", std::process::id()));
    #[cfg(unix)]
    let name = OsString::from_vec(vec![0xff]);
    #[cfg(windows)]
    let name = OsString::from_wide(&[0xd800]);
    let cwd = tmp.join(name);
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(tmp.join("\u{fffd}")).unwrap();
    let command = || {
        let mut cmd = Command::new(BIN);
        cmd.env("CIELR_HOME", tmp.join("home"))
            .env("USERPROFILE", &tmp)
            .env("HOME", &tmp);
        cmd
    };
    let skills = command()
        .args(["skills", "--json", "--route", "chatgpt", "--cwd"])
        .arg(&cwd)
        .output()
        .unwrap();
    let mut run = command()
        .args([
            "run",
            "--route",
            "chatgpt",
            "--model",
            "test",
            "--read-only",
        ])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    run.stdin.take().unwrap().write_all(b"Read it.").unwrap();
    let run = run.wait_with_output().unwrap();
    std::fs::remove_dir_all(tmp).unwrap();
    for out in [skills, run] {
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{error}");
        assert!(
            out.stdout.is_empty() && error.contains("Unicode"),
            "{error}"
        );
    }
}

#[test]
fn skills_rejects_an_unknown_route_and_a_missing_folder() {
    let run = |route: &str, cwd: &str| {
        Command::new(BIN)
            .args(["skills", "--json", "--route", route, "--cwd", cwd])
            .output()
            .unwrap()
    };
    let here = env!("CARGO_MANIFEST_DIR");
    let missing = format!("{here}/no-such-folder");

    let route = run("bogus", here);
    let folder = run("chatgpt", &missing);

    assert_eq!(route.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&route.stderr).contains("unknown route bogus"));
    assert_eq!(folder.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&folder.stderr).contains("is not a folder"));
    assert!(route.stdout.is_empty() && folder.stdout.is_empty());
}

#[test]
fn status_prints_uninitialized_with_no_cache() {
    let home = std::env::temp_dir().join(format!("cielr-cli-status-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let status = |args: &[&str]| {
        Command::new(BIN)
            .arg("status")
            .args(args)
            .env("CIELR_HOME", &home)
            .output()
            .unwrap()
    };

    let out = status(&["--json", "--route", "chatgpt"]);
    let unknown_route = status(&["--json", "--route", "bogus"]);
    let no_json = status(&["--route", "chatgpt"]);

    assert!(out.status.success());
    let printed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(printed["name"], "cielr");
    assert_eq!(printed["route"], "chatgpt");
    assert_eq!(printed["state"], "uninitialized");
    assert_eq!(unknown_route.status.code(), Some(2));
    assert_eq!(no_json.status.code(), Some(2));
    assert!(!home.exists(), "status wrote to the cielR home");
}

#[test]
fn a_failed_status_refresh_exits_1_with_nothing_on_stdout() {
    // A file where cielR's folder should be, so the refresh fails before it asks anyone.
    let home = std::env::temp_dir().join(format!("cielr-cli-refresh-{}", std::process::id()));
    std::fs::write(&home, "").unwrap();
    let status = |args: &[&str]| {
        Command::new(BIN)
            .arg("status")
            .args(args)
            .env("CIELR_HOME", &home)
            .output()
            .unwrap()
    };

    let refreshed = status(&["--json", "--route", "claude", "--refresh"]);
    let after = status(&["--json", "--route", "claude"]);
    std::fs::remove_file(&home).unwrap();

    assert_eq!(refreshed.status.code(), Some(1));
    assert!(refreshed.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&refreshed.stderr);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(after.status.success());
    let printed: serde_json::Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(printed["state"], "uninitialized");
}

#[test]
fn a_client_signs_in_by_adding_its_argument_to_acp() {
    let out = Command::new(BIN)
        .args(["acp", "--route", "openai", "--login"])
        .env("CIELR_HOME", std::env::temp_dir().join("cielr-cli-no-home"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("so nothing was saved"), "{stderr}");
}
