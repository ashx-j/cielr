//! The shell `bash` runs its commands in. On Windows that is Git Bash, and never the `bash.exe`
//! Windows itself puts on `PATH`, which starts WSL: a Linux with other paths and other programs.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::process::Command;

#[cfg(windows)]
use crate::identity::BASH_PATH_ENV;

/// Turns on Python's UTF-8 mode, the default from Python 3.15 on. Without it Python reads and
/// writes in the Windows code page, and fails on a character that page lacks.
#[cfg(windows)]
const PYTHON_UTF8_ENV: &str = "PYTHONUTF8";

/// The variables a user chooses Python's encoding with. cielR leaves Python alone when one is set.
#[cfg(windows)]
const PYTHON_ENCODING_ENV: [&str; 2] = [PYTHON_UTF8_ENV, "PYTHONIOENCODING"];

/// The shell's path, for the environment item the model reads.
pub fn shell() -> &'static str {
    path()
        .ok()
        .and_then(Path::to_str)
        .unwrap_or("none, bash was not found")
}

/// `bash -c <text>`.
#[cfg(not(windows))]
pub fn command(text: &str) -> Result<Command, String> {
    let mut command = Command::new(path()?);
    command.arg("-c").arg(text);
    Ok(command)
}

/// `bash -c <text>`.
#[cfg(windows)]
pub fn command(text: &str) -> Result<Command, String> {
    let quoted = quoted(text);
    if quoted.encode_utf16().count() > crate::limits::WINDOWS_COMMAND_MAX_CHARS {
        return Err(format!(
            "The command is too long: Windows takes about {} characters, and each backslash and double quote counts twice. Write it to a script file and run that.",
            crate::limits::WINDOWS_COMMAND_MAX_CHARS
        ));
    }
    let mut command = Command::new(path()?);
    command.raw_arg("-c").raw_arg(quoted);
    if PYTHON_ENCODING_ENV.map(std::env::var_os) == [None, None] {
        command.env(PYTHON_UTF8_ENV, "1");
    }
    Ok(command)
}

/// `text` as one argument of an MSYS program. MSYS reads a command line its own way: it takes a
/// backslash before any backslash as an escape, where Windows programs do so only before a
/// quote, and it expands `*`, `'` and `@file` in an argument without quotes around it.
#[cfg(any(windows, test))]
fn quoted(text: &str) -> String {
    let escaped = text.replace('\\', r"\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// The shell, looked up until it is found once, so a Git installed after a failed call works.
fn path() -> Result<&'static Path, String> {
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    match FOUND.get() {
        Some(path) => Ok(path),
        None => find().map(|path| &**FOUND.get_or_init(|| path)),
    }
}

#[cfg(not(windows))]
fn find() -> Result<PathBuf, String> {
    let found = ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|path| Path::new(path).exists());
    Ok(found.unwrap_or("sh").into())
}

#[cfg(windows)]
fn find() -> Result<PathBuf, String> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(set) = var(BASH_PATH_ENV) {
        let set = PathBuf::from(set);
        return match set.is_file() {
            true => Ok(set),
            false => Err(format!(
                "{BASH_PATH_ENV} names {}, which is not a file.",
                set.display()
            )),
        };
    }
    let installed = [
        ("ProgramW6432", "Git"),
        ("ProgramFiles", "Git"),
        ("ProgramFiles(x86)", "Git"),
        ("LOCALAPPDATA", r"Programs\Git"),
    ];
    let mut installed = (installed.into_iter())
        .filter_map(|(base, folder)| Some(PathBuf::from(var(base)?).join(folder)));
    let on_path = var("PATH").unwrap_or_default();
    installed
        .find_map(|root| git_bash(&root))
        .or_else(|| git_bash_on(std::env::split_paths(&on_path)))
        .ok_or_else(|| {
            format!("cielR found no Git Bash, which runs its commands on Windows. Install Git for Windows, or set {BASH_PATH_ENV} to its bash.exe.")
        })
}

/// Git Bash of the Git for Windows that one of `folders` belongs to: its `cmd`, `bin`,
/// `usr\bin` or `mingw64\bin`.
#[cfg(any(windows, test))]
fn git_bash_on(mut folders: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    folders.find_map(|folder| folder.ancestors().skip(1).take(2).find_map(git_bash))
}

/// `bin\bash.exe` of the Git for Windows in `root`. It puts Git's own programs on `PATH`, which
/// `usr\bin\bash.exe` does not. The DLL tells it from a folder with another `bash.exe`.
#[cfg(any(windows, test))]
fn git_bash(root: &Path) -> Option<PathBuf> {
    let bash = root.join("bin").join("bash.exe");
    let msys = root.join("usr").join("bin").join("msys-2.0.dll");
    (bash.is_file() && msys.is_file()).then_some(bash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::{Scratch, write_file};

    #[test]
    fn git_bash_is_found_from_any_of_gits_folders_and_never_wsls() {
        let scratch = Scratch::new();
        for file in [
            "Git/bin/bash.exe",
            "Git/usr/bin/msys-2.0.dll",
            "WSL/bash.exe",
        ] {
            let file = scratch.path(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            write_file(&file, "");
        }
        let found = |folder: &str| {
            let folders = ["WSL", folder].map(|folder| scratch.path(folder));
            git_bash_on(folders.into_iter())
        };
        for folder in ["Git/cmd", "Git/bin", "Git/usr/bin", "Git/mingw64/bin"] {
            assert_eq!(
                found(folder),
                Some(scratch.path("Git").join("bin").join("bash.exe"))
            );
        }
        assert_eq!(found("WSL"), None);
    }

    #[test]
    fn an_msys_argument_doubles_every_backslash() {
        assert_eq!(quoted(r#"a\b "c\\" *"#), r#""a\\b \"c\\\\\" *""#);
    }

    #[cfg(windows)]
    #[test]
    fn bash_gets_every_command_byte_for_byte() {
        use std::time::Duration;
        crate::tools::test_support::run_test(Duration::from_secs(20), async {
            let scratch = Scratch::new();
            write_file(&scratch.path("a.txt"), "");
            for text in [
                r"echo${IFS}'*'",
                r#"{printf,%s,'a"b\\c\'}"#,
                r"printf %s '\\server\share\\' '\' '\\\'",
                r#"printf %s '\"' '\\"' "\"q\"" '%PATH%' '^' '@a.txt'"#,
                "cat <<'E'\ngrüße 日本 🎉\t$HOME `x` \\d \\\\d\nE\n",
            ] {
                // bash prints the text it was given as `$BASH_EXECUTION_STRING`.
                let probe = format!("printf %s \"$BASH_EXECUTION_STRING\"; exit\n{text}");
                let out = command(&probe).unwrap().current_dir(&scratch.0).output();
                let out = out.await.unwrap();
                assert_eq!(String::from_utf8_lossy(&out.stdout), probe);

                // The first 2 have no space, so only the quotes keep MSYS from expanding them.
                let run = command(text).unwrap().current_dir(&scratch.0).output();
                let run = run.await.unwrap();
                assert!(run.status.success(), "{text}: {run:?}");
            }
            let globbed = command(r"echo${IFS}'*'")
                .unwrap()
                .current_dir(&scratch.0)
                .output();
            assert_eq!(globbed.await.unwrap().stdout, b"*\n");
        });
    }

    #[cfg(windows)]
    #[test]
    fn python_runs_in_utf_8_mode_unless_the_user_chose_an_encoding() {
        let set = PYTHON_ENCODING_ENV.map(|name| std::env::var(name).ok());
        let expected = match &set {
            [None, None] => "1|".to_owned(),
            set => set.each_ref().map(|v| v.as_deref().unwrap_or("")).join("|"),
        };
        let print = "printf %s \"$PYTHONUTF8|$PYTHONIOENCODING\"";
        let out = command(print).unwrap().into_std().output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }

    #[cfg(windows)]
    #[test]
    fn a_command_over_the_windows_limit_is_refused_with_a_way_out() {
        let longest = "x".repeat(crate::limits::WINDOWS_COMMAND_MAX_CHARS - 2);
        let mut fits = command(&format!(": {}", &longest[2..])).unwrap().into_std();
        let status = fits.status();
        assert!(status.unwrap().success());
        let error = command(&format!("{longest}x")).unwrap_err();
        assert!(error.contains("script file"), "{error}");
    }
}
