//! Starts Git's bash without its launcher.
//!
//! `bin\bash.exe` of Git for Windows is a small program that sets a few variables and starts
//! `usr\bin\bash.exe`. That takes about 10 ms, and a process that stays until bash ends. Here cielR
//! sets the same variables (`git-wrapper.c` in git-for-windows/MINGW-packages).
//!
//! It does so only for a launcher that it has compared itself with on this PC: `check` starts bash
//! both ways and compares what a command gets. `git-bash.json` in cielR's folder keeps the result
//! until the launcher changes. Whenever something is in doubt, the launcher starts bash.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use crate::limits::{LAUNCHER_CHECK_TIMEOUT, LAUNCHER_CHECK_TRIES};
use crate::session::{private_dir, private_file};
use crate::tasks::{spawn_blocking, spawn_local};
use crate::{identity, proc};

/// The systems a Git is built for, as `MSYSTEM` names them. Their programs are in a folder of the
/// same name.
const SYSTEMS: [&str; 4] = ["MINGW64", "UCRT64", "CLANGARM64", "MINGW32"];

/// The launcher leaves out the user's own `bin` folder when `HOME` is about this long.
const HOME_MAX: usize = 4_000;

/// The launcher of the last command, when nobody has compared it yet.
static UNCHECKED: Mutex<Option<PathBuf>> = Mutex::new(None);

/// `launcher`, or what it would start, with the variables it would set.
pub async fn command(launcher: &'static Path) -> Command {
    spawn_blocking(move || direct(launcher).unwrap_or_else(|| Command::new(launcher)))
        .await
        .unwrap_or_else(|_| Command::new(launcher))
}

fn direct(launcher: &Path) -> Option<Command> {
    let git = Git::of(launcher)?;
    let Some(verdict) = Verdict::of(&git) else {
        *UNCHECKED.lock().unwrap_or_else(PoisonError::into_inner) = Some(launcher.to_owned());
        return None;
    };
    let system = SYSTEMS
        .into_iter()
        .find(|&known| verdict.system.as_deref() == Some(known))?;
    let variables = git.variables(system, |name| std::env::var_os(name))?;
    let mut command = Command::new(git.bash());
    command.envs(variables);
    Some(command)
}

/// Compares the launcher of an earlier command, if that is still to do. Call it when a turn ended,
/// so that it holds up neither a command nor a prompt. It starts bash up to 6 times, once for each
/// version of Git.
pub fn check_when_idle() {
    static RUNS: AtomicBool = AtomicBool::new(false);
    /// The file counts the tries too, but may be one that cielR cannot write.
    static TRIES: AtomicU32 = AtomicU32::new(0);
    let mut unchecked = UNCHECKED.lock().unwrap_or_else(PoisonError::into_inner);
    if unchecked.is_none()
        || TRIES.load(Ordering::Relaxed) >= LAUNCHER_CHECK_TRIES
        || RUNS.swap(true, Ordering::Relaxed)
    {
        return;
    }
    TRIES.fetch_add(1, Ordering::Relaxed);
    let launcher = unchecked.take();
    spawn_local(async move {
        if let (Some(launcher), Ok(home)) = (launcher, identity::home()) {
            // Without a verdict the launcher goes on to start bash.
            let _ = check(&launcher, &home.join(VERDICT_FILE)).await;
        }
        RUNS.store(false, Ordering::Relaxed);
    });
}

const VERDICT_FILE: &str = "git-bash.json";

/// What a comparison found. When `compare` or `Git::variables` changes, add a field that has to be
/// there, so that no older verdict counts.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
struct Verdict {
    /// The launcher it is about.
    launcher: PathBuf,
    size: u64,
    modified: SystemTime,
    /// The `MSYSTEM` that the launcher sets. `None` keeps the launcher.
    system: Option<String>,
    /// How many comparisons gave no result.
    failures: u32,
}

impl Verdict {
    /// The one about `git` as it is now, if it stands.
    fn of(git: &Git) -> Option<Verdict> {
        static LAST: Mutex<Option<Verdict>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        if !last.as_ref().is_some_and(|last| last.stands_for(git)) {
            *last = match cfg!(test) {
                true => Some(git.verdict(git.system_told())),
                false => File::open(identity::home().ok()?.join(VERDICT_FILE))
                    .ok()
                    .and_then(|mut file| Verdict::read(&mut file)),
            };
        }
        last.clone().filter(|last| last.stands_for(git))
    }

    fn read(file: &mut File) -> Option<Verdict> {
        let mut text = Vec::new();
        file.take(64 * 1024).read_to_end(&mut text).ok()?;
        serde_json::from_slice(&text).ok()
    }

    fn is_about(&self, git: &Git) -> bool {
        (&self.launcher, self.size, self.modified) == (&git.launcher, git.size, git.modified)
    }

    fn stands_for(&self, git: &Git) -> bool {
        self.is_about(git) && (self.system.is_some() || self.failures >= LAUNCHER_CHECK_TRIES)
    }
}

/// Compares `launcher` with a direct start and writes the verdict to `kept`, unless another cielR
/// does so now or did before.
async fn check(launcher: &Path, kept: &Path) -> io::Result<()> {
    let git = Git::of(launcher).ok_or_else(|| io::Error::other("no Git for Windows"))?;
    if let Some(folder) = kept.parent() {
        private_dir(folder)?;
    }
    let mut file = private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(kept)?;
    // While it is held no other cielR can read the file, so none takes half a verdict.
    file.try_lock()?;
    let before = Verdict::read(&mut file).filter(|before| before.is_about(&git));
    if before
        .as_ref()
        .is_some_and(|before| before.stands_for(&git))
    {
        return Ok(());
    }
    let failures = before.map_or(0, |before| before.failures);
    let verdict = match compare(&git, || Command::new(launcher)).await {
        Ok(Some(system)) => git.verdict(Some(system)),
        Ok(None) => Verdict {
            failures: LAUNCHER_CHECK_TRIES,
            ..git.verdict(None)
        },
        Err(_) => Verdict {
            failures: failures + 1,
            ..git.verdict(None)
        },
    };
    file.rewind()?;
    file.set_len(0)?;
    file.write_all(&serde_json::to_vec(&verdict)?)
}

/// The `MSYSTEM` that `launcher` sets when a direct start of the bash in `git` gives a command the
/// same variables and folder, whichever of those that `Git::variables` reads are set.
async fn compare(git: &Git, launcher: impl Fn() -> Command) -> io::Result<Option<&'static str>> {
    let root = git.root.to_str().unwrap_or_default();
    let (drive, folder) = root.split_at_checked(2).unwrap_or_default();
    let missing = format!(r"{folder}\none");
    let cases: [[(&str, Option<&str>); 7]; 3] = [
        [
            ("HOME", Some(drive)),
            ("USERPROFILE", None),
            ("HOMEDRIVE", None),
            ("HOMEPATH", None),
            ("PLINK_PROTOCOL", Some("raw")),
            ("MSYSTEM", Some("MSYS")),
            ("EXEPATH", Some(root)),
        ],
        [
            ("HOME", None),
            ("HOMEDRIVE", Some(drive)),
            ("HOMEPATH", Some(folder)),
            ("USERPROFILE", None),
            ("PLINK_PROTOCOL", None),
            ("MSYSTEM", None),
            ("EXEPATH", None),
        ],
        [
            ("HOME", None),
            ("HOMEDRIVE", Some(drive)),
            ("HOMEPATH", Some(&missing)),
            ("USERPROFILE", Some(root)),
            ("PLINK_PROTOCOL", None),
            ("MSYSTEM", None),
            ("EXEPATH", None),
        ],
    ];
    let mut found = None;
    for case in cases {
        let start = |mut command: Command| {
            for (name, value) in case {
                match value {
                    Some(value) => command.env(name, value),
                    None => command.env_remove(name),
                };
            }
            command
        };
        let launched = seen(start(launcher())).await?;
        let set = launched
            .iter()
            .find_map(|line| line.strip_prefix(b"MSYSTEM="));
        let Some(system) = (SYSTEMS.into_iter()).find(|known| set == Some(known.as_bytes())) else {
            return Ok(None);
        };
        let get = |name: &str| match case.iter().find(|(other, _)| *other == name) {
            Some((_, value)) => value.map(OsString::from),
            None => std::env::var_os(name),
        };
        let Some(variables) = git.variables(system, get) else {
            return Ok(None);
        };
        let mut direct = start(Command::new(git.bash()));
        direct.envs(variables);
        if seen(direct).await? != launched {
            return Ok(None);
        }
        found = Some(system);
    }
    Ok(found)
}

/// The variables of a command that `bash` runs, its folder among them, and what bash takes for its
/// own path and for `/`.
async fn seen(mut bash: Command) -> io::Result<Vec<Vec<u8>>> {
    bash.args(["-c", "/usr/bin/env -0 && echo $0 $BASH && cd / && pwd -W"])
        // The user's script would run once more for each start, and may set something else each time.
        .env_remove("BASH_ENV")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = proc::spawn(bash)?;
    let mut out = child.stdout.take().expect("piped above");
    let mut text = Vec::new();
    let status = timeout(LAUNCHER_CHECK_TIMEOUT, async {
        // A pipe of a Windows child says that it broke when the child closed it.
        match out.read_to_end(&mut text).await {
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error),
            _ => child.wait().await,
        }
    });
    if !status.await??.success() || text.is_empty() {
        return Err(io::Error::other("bash gave no variables"));
    }
    let mut lines: Vec<_> = text.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect();
    lines.sort_unstable();
    Ok(lines)
}

/// A Git for Windows, as it is now.
struct Git {
    root: PathBuf,
    launcher: PathBuf,
    size: u64,
    modified: SystemTime,
}

impl Git {
    /// `None` when `launcher` is none, or when what it does depends on more than is known here.
    fn of(launcher: &Path) -> Option<Git> {
        // The launcher names its folder without links too. Rust gives `\\?\C:\Git\bin\bash.exe`.
        let real = fs::canonicalize(launcher).ok()?;
        let Some(Component::Prefix(prefix)) = real.components().next() else {
            return None;
        };
        let Prefix::VerbatimDisk(_) = prefix.kind() else {
            return None;
        };
        let real = Path::new(real.to_str()?.strip_prefix(r"\\?\")?);
        let look = fs::metadata(real).ok()?;
        let git = Git {
            root: real.parent()?.parent()?.to_owned(),
            launcher: real.to_owned(),
            size: look.len(),
            modified: look.modified().ok()?,
        };
        // With that file the launcher changes `MSYS` too.
        let config = git.root.join(r"etc\git-bash.config");
        let known = git.bash().is_file() && matches!(config.try_exists(), Ok(false));
        known.then_some(git)
    }

    fn bash(&self) -> PathBuf {
        self.root.join(r"usr\bin\bash.exe")
    }

    fn verdict(&self, system: Option<&str>) -> Verdict {
        Verdict {
            launcher: self.launcher.clone(),
            size: self.size,
            modified: self.modified,
            system: system.map(str::to_owned),
            failures: 0,
        }
    }

    /// The `MSYSTEM` for the tests of `bash`, which start it as it starts after a check.
    fn system_told(&self) -> Option<&'static str> {
        let told = Command::new(&self.launcher)
            .args(["-c", "printf %s $MSYSTEM"])
            .stdin(Stdio::null())
            .output();
        let told = told.ok()?.stdout;
        SYSTEMS.into_iter().find(|system| system.as_bytes() == told)
    }

    /// What the launcher adds to the variables that `get` knows. `None` when that is not sure.
    fn variables(
        &self,
        system: &'static str,
        get: impl Fn(&str) -> Option<OsString>,
    ) -> Option<Vec<(&'static str, OsString)>> {
        let mut set = vec![
            ("EXEPATH", self.root.join("bin").into()),
            ("MSYSTEM", system.into()),
        ];
        if get("PLINK_PROTOCOL").is_none() {
            set.push(("PLINK_PROTOCOL", "ssh".into()));
        }
        let home = match get("HOME") {
            Some(home) => home,
            None => {
                let home = self.home(&get)?;
                set.push(("HOME", home.clone()));
                home
            }
        };
        if home.is_empty() || home.len() > HOME_MAX {
            return None;
        }
        let mut path = OsString::new();
        for folder in [
            self.root.join(system.to_ascii_lowercase()).join("bin"),
            self.root.join(r"usr\bin"),
        ] {
            path.push(folder);
            path.push(";");
        }
        // As the launcher joins them. `Path::join` makes `H:bin` of `H:`, which is another folder.
        path.push(&home);
        if !home.as_encoded_bytes().ends_with(b"\\") {
            path.push(r"\");
        }
        path.push("bin;");
        path.push(get("PATH").unwrap_or_default());
        set.push(("PATH", path));
        Some(set)
    }

    /// The home folder when `HOME` is not set.
    fn home(&self, get: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
        if let Some(path) = get("HOMEPATH") {
            let mut home = get("HOMEDRIVE").unwrap_or_default();
            home.push(path);
            let folder = Path::new(&home);
            // The launcher does not take Windows' own folder, and a relative `folder` starts at that
            // of the command.
            let system32 =
                (folder.file_name()).is_some_and(|name| name.eq_ignore_ascii_case("system32"));
            // A look at a network drive may take long, and only the launcher can be stopped then.
            let system = get("SystemDrive").unwrap_or_default();
            let near = [Path::new(&system), &self.root].map(drive);
            if system32
                || !folder.is_absolute()
                || !(drive(folder).is_some() && near.contains(&drive(folder)))
            {
                return None;
            }
            if folder.is_dir() {
                return Some(home);
            }
        }
        get("USERPROFILE")
    }
}

/// The letter of the drive `path` is on.
fn drive(path: &Path) -> Option<u8> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) => Some(letter.to_ascii_uppercase()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::tools::test_support::{Scratch, run_test};

    const LIMIT: Duration = Duration::from_secs(60);

    fn installed() -> (&'static Path, Git) {
        let launcher = super::super::path().unwrap();
        (
            launcher,
            Git::of(launcher).expect("a Git whose launcher is known"),
        )
    }

    /// A Git with 2 files that Windows cannot start.
    fn empty_git(scratch: &Scratch) -> (PathBuf, Git) {
        let root = scratch.path("Git");
        for file in [r"bin\bash.exe", r"usr\bin\bash.exe"] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::write(root.join(file), "").unwrap();
        }
        let launcher = root.join(r"bin\bash.exe");
        let git = Git::of(&launcher).unwrap();
        (launcher, git)
    }

    fn kept(file: &Path) -> Verdict {
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
    }

    #[test]
    fn a_direct_start_gives_commands_what_gits_launcher_gives_them() {
        run_test(LIMIT, async {
            let (launcher, git) = installed();
            let scratch = Scratch::new();
            let file = scratch.path("home/git-bash.json");
            check(launcher, &file).await.unwrap();
            let verdict = kept(&file);
            assert!(
                verdict.stands_for(&git) && verdict.system.is_some(),
                "{verdict:?}"
            );
        });
    }

    #[test]
    fn a_launcher_that_sets_1_variable_more_goes_on_to_start_bash() {
        run_test(LIMIT, async {
            let (launcher, git) = installed();
            let same = compare(&git, || Command::new(launcher)).await.unwrap();
            assert_eq!(same, git.system_told());
            let newer = || {
                let mut newer = Command::new(launcher);
                newer.env("NEW", "1");
                newer
            };
            assert_eq!(compare(&git, newer).await.unwrap(), None);
            let elsewhere = || {
                let mut elsewhere = Command::new(launcher);
                elsewhere.current_dir(&git.root);
                elsewhere
            };
            assert_eq!(compare(&git, elsewhere).await.unwrap(), None);
            let broken = || {
                let mut broken = Command::new("cmd");
                broken.args(["/d", "/c", "exit 3"]);
                broken
            };
            assert!(compare(&git, broken).await.is_err());
        });
    }

    #[test]
    fn only_a_verdict_about_the_launcher_as_it_is_counts() {
        run_test(LIMIT, async {
            let (launcher, git) = installed();
            let scratch = Scratch::new();
            let file = scratch.path("git-bash.json");
            let other = Verdict {
                size: git.size + 1,
                ..git.verdict(Some("MINGW32"))
            };
            assert!(!other.stands_for(&git));
            for old in [
                serde_json::to_vec(&other).unwrap(),
                b"{\"launcher\":".to_vec(),
            ] {
                fs::write(&file, old).unwrap();
                check(launcher, &file).await.unwrap();
                assert!(kept(&file).stands_for(&git));
            }
            // One that stands is not made again, and one that is being made is left alone.
            let refused = Verdict {
                failures: LAUNCHER_CHECK_TRIES,
                ..git.verdict(None)
            };
            fs::write(&file, serde_json::to_vec(&refused).unwrap()).unwrap();
            check(launcher, &file).await.unwrap();
            assert_eq!(kept(&file), refused);
            let held = private_file().read(true).write(true).open(&file).unwrap();
            held.try_lock().unwrap();
            assert!(check(launcher, &file).await.is_err());
            assert!(Verdict::read(&mut File::open(&file).unwrap()).is_none());
        });
    }

    #[test]
    fn a_launcher_that_cannot_be_compared_starts_bash_after_3_tries() {
        run_test(LIMIT, async {
            let scratch = Scratch::new();
            let (launcher, git) = empty_git(&scratch);
            let file = scratch.path("git-bash.json");
            for tries in 1..=LAUNCHER_CHECK_TRIES {
                assert!(!file.exists() || !kept(&file).stands_for(&git));
                check(&launcher, &file).await.unwrap();
                assert_eq!((kept(&file).failures, kept(&file).system), (tries, None));
            }
            assert!(kept(&file).stands_for(&git));
        });
    }

    #[test]
    fn a_git_behind_a_junction_goes_by_its_real_folder() {
        let (_, git) = installed();
        let scratch = Scratch::new();
        let link = scratch.path("current");
        let made = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/j"])
            .args([&link, &git.root])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let linked = Git::of(&link.join(r"bin\bash.exe")).unwrap();
        fs::remove_dir(&link).unwrap();
        assert_eq!((linked.root, linked.launcher), (git.root, git.launcher));
    }

    #[test]
    fn what_the_launcher_may_do_otherwise_is_left_to_it() {
        let scratch = Scratch::new();
        let (launcher, git) = empty_git(&scratch);
        let root = scratch.path("Git");
        let variables = |set: &[(&str, &str)]| {
            let get = |name: &str| set.iter().find(|(other, _)| *other == name);
            git.variables("MINGW64", |name| get(name).map(|(_, value)| value.into()))
        };
        let with = |set: &[(&str, &str)]| variables(set).is_some();
        assert!(with(&[("USERPROFILE", r"C:\home")]));
        assert!(!with(&[]));
        assert!(!with(&[("HOME", "")]));
        assert!(!with(&[
            ("HOMEDRIVE", "C:"),
            ("HOMEPATH", r"\Windows\System32"),
            ("SystemDrive", "C:"),
            ("USERPROFILE", r"C:\home"),
        ]));
        assert!(!with(&[("HOMEPATH", r"\home")]));
        for (drive, path) in [("Q:", r"\home"), ("", r"\\server\home")] {
            let home = [("HOMEDRIVE", drive), ("HOMEPATH", path)];
            let user = [("SystemDrive", "C:"), ("USERPROFILE", r"C:\home")];
            assert!(!with(&[home, user].concat()), "{drive}{path}");
        }
        for (home, bin) in [
            ("Q:", r"Q:\bin;"),
            (r"Q:\", r"Q:\bin;"),
            ("Q:/me/", r"Q:/me/\bin;"),
        ] {
            let path = variables(&[("HOME", home)]).unwrap().pop().unwrap().1;
            let path = path.into_string().unwrap();
            assert!(path.ends_with(&format!(r"usr\bin;{bin}")), "{path}");
        }
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join(r"etc\git-bash.config"), "MSYS=winsymlinks:lnk\n").unwrap();
        assert!(Git::of(&launcher).is_none());
        fs::remove_file(root.join(r"etc\git-bash.config")).unwrap();
        fs::remove_file(git.bash()).unwrap();
        assert!(Git::of(&launcher).is_none());
    }
}
