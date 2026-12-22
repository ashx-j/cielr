//! Finds the commands that give access to the user's Ciel. A sign-in or pairing code lets whoever
//! has it run commands as the user, so no reviewer decides about these, only the user.
//!
//! It looks for the plain ways to write them, and a user's question too many does no harm. One
//! that hides the words, as `$(echo ciel) pair` does, still goes to the reviewer.

/// The file names Ciel's command line runs under: installed, built and from its source.
const PROGRAMS: [&str; 7] = [
    "ciel",
    "ciel.exe",
    "ciel.cmd",
    "ciel.ps1",
    "bin.ts",
    "bin.mjs",
    "binmain.ts",
];

/// The subcommands that print a sign-in or a pairing code.
const GIVES: [&[&str]; 4] = [
    &["pair"],
    &["auth", "session", "issue"],
    &["auth", "pairing", "create"],
    SERVE,
];

/// Starts a server and prints its pairing code. It counts only after a program named `ciel`, since
/// other projects have a `bin.mjs serve` too.
const SERVE: &[&str] = &["serve"];

/// Whether `command` gives access to the user's Ciel.
pub fn hands_out(command: &str) -> bool {
    let plain: String = (command.to_lowercase())
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace(['\'', '"'], "")
        .replace(['$', '{', '}', '[', ']', ','], " ");
    plain
        .split([';', '&', '|', '(', ')', '`', '<', '>', '\n'])
        .any(|segment| {
            let mut words = segment.split_whitespace();
            // Every program counts, since a folder or an earlier argument may have the same name.
            std::iter::from_fn(|| {
                let program = words.find_map(|word| {
                    let name = word.rsplit(['/', '\\', '=']).next()?;
                    // `npx ciel@latest`
                    let name = name.split('@').next()?;
                    PROGRAMS.contains(&name).then_some(name)
                })?;
                Some((program, words.clone()))
            })
            .any(|(program, arguments)| {
                let gives = |gives: &&&[&str]| **gives != SERVE || program.starts_with("ciel");
                GIVES.iter().filter(gives).any(|gives| {
                    let mut arguments = arguments.clone();
                    // Flags and their values may stand between the words.
                    gives.iter().all(|word| arguments.any(|a| a == *word))
                })
            })
        })
}

#[cfg(test)]
mod tests {
    use super::hands_out;

    #[test]
    fn a_command_that_gives_access_is_found_however_ciel_is_called() {
        for command in [
            "ciel pair",
            "cd ~ && ciel auth session issue --json",
            "ciel --base-dir ~/.ciel auth --quiet session issue",
            "ciel auth pairing create",
            "/usr/local/bin/ciel pair",
            "~/Ciel/node_modules/.bin/ciel pair",
            "npx ciel pair",
            "node apps/server/src/bin.ts auth session issue",
            "node --experimental-strip-types ~/Ciel/apps/server/src/bin.ts pair",
            "node dist/bin.mjs pair",
            "CIEL_HOME=/tmp/x ciel pair",
            "TOKEN=$(ciel auth session issue)",
            "echo `ciel pair`",
            "sh -c \"ciel pair\"",
            "ciel \\\n  pair",
            "'ciel' \"pair\"",
            r#""C:\Program Files\Ciel\ciel.exe" pair"#,
            r"cmd //c ciel.cmd pair",
            "ls ciel; ciel pair",
            "ls\nciel pair",
            "npx --yes ciel@latest pair",
            "bunx ciel@0.1.11 auth session issue",
            "ciel pair>code.txt",
            "\"$CIEL\" pair",
            "${CIEL} auth pairing create",
            "python3 -c \"import subprocess; subprocess.run(['ciel', 'pair'])\"",
            "ciel serve --lan",
        ] {
            assert!(hands_out(command), "{command}");
        }
        for command in [
            "ciel thread list",
            "ciel auth session list",
            "ciel auth session revoke abc",
            "ciel status && npm run pair",
            "cd ~/Ciel && npm test",
            "node scripts/pair.ts",
            "grep -rn 'session issue' docs",
            "cargo test pair",
            "node dist/bin.mjs serve",
            "cd ~/ciel && npm run serve",
            "ciel thread list > pair",
        ] {
            assert!(!hands_out(command), "{command}");
        }
    }
}
