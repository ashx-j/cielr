//! The shell `bash` runs its commands in. On Windows that is Git Bash, and never the `bash.exe`
//! Windows itself puts on `PATH`, which starts WSL: a Linux with other paths and other programs.

#[cfg(windows)]
mod launcher;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[cfg(windows)]
use crate::identity::BASH_PATH_ENV;
#[cfg(windows)]
pub use launcher::check_when_idle;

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
pub async fn command(text: &str, _output_path: &Path) -> Result<(Command, CommandFile), String> {
    let mut command = Command::new(path()?);
    command.arg("-c").arg(text);
    Ok((command, CommandFile))
}

/// A shell that runs `text` as `bash -c` would. It reads `text` from a file next to
/// `output_path`: Git Bash keeps only the first 8,186 characters of an argument, and changes
/// backslashes and characters outside the user's locale in it.
#[cfg(windows)]
pub async fn command(text: &str, output_path: &Path) -> Result<(Command, CommandFile), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    let bash = path()?;
    // bash would run only what comes before it.
    if text.contains('\0') {
        return Err("Could not start bash: the command holds a NUL character".into());
    }
    let fail = |e: std::io::Error| format!("Could not save the command for bash: {e}");
    // A cancelled write can finish after the next call has started, even with the same call id.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("{}-{id}.{COMMAND_FILE_EXTENSION}", std::process::id());
    let path = std::path::absolute(output_path.with_file_name(name)).map_err(fail)?;
    let text = text.to_owned();
    let file = crate::tasks::spawn_blocking(move || {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let mut writer = std::fs::File::create_new(&path)?;
        let file = CommandFile(path);
        writer.write_all(text.as_bytes())?;
        Ok(file)
    })
    .await
    .map_err(|error| fail(error.into()))?
    .map_err(fail)?;
    let name = file.0.to_string_lossy();
    let name = name.replace('\\', "/").replace('\'', r"'\''");
    let named = std::env::var_os(BASH_PATH_ENV).is_some_and(|set| !set.is_empty());
    let mut command = match named {
        true => Command::new(bash),
        false => launcher::command(bash).await,
    };
    command
        .arg("-c")
        .arg(format!("mapfile -d '' <'{name}' && eval \"$MAPFILE\""));
    if PYTHON_ENCODING_ENV.map(std::env::var_os) == [None, None] {
        command.env(PYTHON_UTF8_ENV, "1");
    }
    Ok((command, file))
}

#[cfg(windows)]
const COMMAND_FILE_EXTENSION: &str = "command";

/// The file a shell reads its command from, removed on drop. Only Windows needs one.
#[cfg(windows)]
pub struct CommandFile(PathBuf);

#[cfg(not(windows))]
pub struct CommandFile;

#[cfg(windows)]
impl Drop for CommandFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Removes the command files a killed cielR left in a thread's output folder. Call it only while
/// the thread runs no command.
#[cfg(windows)]
pub fn remove_command_files(output_dir: &Path) {
    let Ok(files) = std::fs::read_dir(output_dir) else {
        return;
    };
    for file in files.flatten().map(|file| file.path()) {
        if file
            .extension()
            .is_some_and(|e| e == COMMAND_FILE_EXTENSION)
        {
            let _ = std::fs::remove_file(file);
        }
    }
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
/// `usr\bin\bash.exe` does not (`launcher`). The DLL tells it from a folder with another `bash.exe`.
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

    #[cfg(windows)]
    #[test]
    fn bash_gets_every_command_byte_for_byte() {
        use std::time::Duration;
        crate::tools::test_support::run_test(Duration::from_secs(20), async {
            let scratch = Scratch::new();
            let output_path = scratch.path("it's a grüße 日 folder/call_1.log");
            for text in [
                r"echo${IFS}'*'",
                r#"{printf,%s,'a"b\\c\'}"#,
                r"printf %s '\\server\share\\' '\' '\\\'",
                r#"printf %s '\"' '\\"' "\"q\"" '%PATH%' '^' '@a.txt'"#,
                "cat <<'E'\ngrüße 日本 🎉\t$HOME `x` \\d \\\\d\nE\n\n",
            ] {
                // bash prints the text it read, which `command` has it keep in `$MAPFILE`.
                let probe = format!("printf %s \"$MAPFILE\"; exit\n{text}");
                let (mut print, _file) = command(&probe, &output_path).await.unwrap();
                let out = print.env("LANG", "de_DE.ISO-8859-1").output().unwrap();
                assert_eq!(String::from_utf8_lossy(&out.stdout), probe);

                let (mut run, _file) = command(text, &output_path).await.unwrap();
                let run = run.output().unwrap();
                assert!(run.status.success(), "{text}: {run:?}");
            }
            assert!(command("echo a\0b", &output_path).await.is_err());
        });
    }

    #[cfg(windows)]
    #[test]
    fn python_runs_in_utf_8_mode_unless_the_user_chose_an_encoding() {
        use std::time::Duration;
        let set = PYTHON_ENCODING_ENV.map(|name| std::env::var(name).ok());
        let expected = match &set {
            [None, None] => "1|".to_owned(),
            set => set.each_ref().map(|v| v.as_deref().unwrap_or("")).join("|"),
        };
        crate::tools::test_support::run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let print = "printf %s \"$PYTHONUTF8|$PYTHONIOENCODING\"";
            let (mut print, _file) = command(print, &scratch.path("call_1.log")).await.unwrap();
            let out = print.output().unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
        });
    }
}
