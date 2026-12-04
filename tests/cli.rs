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
        .output()
        .unwrap();
    let skill = tmp
        .join("cielr/skills/review/SKILL.md")
        .canonicalize()
        .unwrap();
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
