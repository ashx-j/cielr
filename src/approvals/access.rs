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
const GIVES: [&[&str]; 3] = [
    &["pair"],
    &["auth", "session", "issue"],
    &["auth", "pairing", "create"],
];

/// Whether `command` gives access to the user's Ciel.
pub fn hands_out(command: &str) -> bool {
    let plain: String = (command.to_lowercase())
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace(['\'', '"'], "");
    plain
        .split([';', '&', '|', '(', ')', '`', '\n'])
        .any(|segment| {
            let mut words = segment.split_whitespace();
            // Every program counts, since a folder or an earlier argument may have the same name.
            std::iter::from_fn(|| {
                let found = words.any(|word| {
                    let name = word.rsplit(['/', '\\', '=']).next();
                    name.is_some_and(|name| PROGRAMS.contains(&name))
                });
                found.then(|| words.clone())
            })
            .any(|arguments| {
                GIVES.iter().any(|gives| {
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
        ] {
            assert!(!hands_out(command), "{command}");
        }
    }
}
