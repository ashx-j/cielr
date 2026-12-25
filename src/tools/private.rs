//! The paths the file tools never read, write or list: cielR's own folder (`CIELR_HOME` and
//! `~/.cielr`), which holds `auth.json`, the sessions and the `--print` folders, and the
//! sign-in files cielR promises never to read: `~/.claude/.credentials.json`,
//! `$CIELR_CLAUDE_CONFIG_DIR/.credentials.json`, `~/.codex/auth.json` and
//! `$CODEX_HOME/auth.json`. The thread's own output folder is the one exception, so `read` can
//! open a cut command's full output. The tools that only read may also open the output folders of
//! the threads a fork came from, since the history it copied names files there. An output folder
//! that a command replaced with a link is no exception. The instruction, skill and command files a
//! prompt loads are checked the same way, with cielR's own as the exceptions (`prompt::guard`).
//!
//! On Linux a process's files in `/proc` that can hold secrets are private too (`PROCESS_FILES`),
//! cielR's own above all: its environment has the provider keys.
//!
//! The check compares real paths, with symlinks resolved, dangling ones too, so a `~/` path, a
//! `../` path and a link into the folder all fail. On Windows it ignores case and the dots and
//! spaces Windows drops from the end of a name, and it reads a drive's admin share on any host
//! (`\\localhost\C$\`) as the drive. `bash` runs any command with the user's rights and
//! cannot be confined this way. `cielr run --read-only` does not offer it.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use super::ToolContext;
use crate::{identity, limits};

/// Codex's variable that moves `~/.codex`.
const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// The files of a process in `/proc` that are private: its environment, its memory and its
/// arguments, since cielR fills tokens into those of an MCP server. `maps` gives only addresses
/// and the paths of files.
const PROCESS_FILES: [&str; 3] = ["environ", "mem", "cmdline"];

/// The private paths of one call. Resolving paths reads the file system, so `of`, `check` and
/// `hides` block.
pub struct Private {
    /// The private paths, resolved.
    denied: Vec<PathBuf>,
    /// `PROCESS_FILES` and the last part of each private path, as configured and as resolved. A
    /// walk resolves only an entry with one of these names.
    names: Vec<OsString>,
    /// The folders inside private paths that stay readable, resolved.
    allowed: Vec<PathBuf>,
}

impl Private {
    /// The private paths of a call that changes files.
    pub fn of(ctx: &ToolContext) -> Private {
        Private::beside_outputs(std::iter::once(&ctx.output_dir))
    }

    /// The private paths of a call that only reads.
    pub fn of_reader(ctx: &ToolContext) -> Private {
        Private::beside_outputs(std::iter::once(&ctx.output_dir).chain(&ctx.parent_output_dirs))
    }

    fn beside_outputs<'a>(folders: impl Iterator<Item = &'a PathBuf>) -> Private {
        let own = folders.filter(|folder| !folder.is_symlink());
        Private::new(&private_paths(), &own.cloned().collect::<Vec<_>>())
    }

    /// The private paths for the files a prompt loads, but for the `allowed` ones.
    pub fn of_prompt(allowed: &[PathBuf]) -> Private {
        Private::new(&private_paths(), allowed)
    }

    /// Resolves `paths` and `allowed` once, for every check of the call.
    fn new(paths: &[PathBuf], allowed: &[PathBuf]) -> Private {
        let mut resolved = Vec::new();
        let mut real = |path: &PathBuf| match real_beside(path, &resolved) {
            Some(real) => {
                resolved.push(real.clone());
                real
            }
            // A path that leads nowhere holds nothing to protect but itself.
            None => path.clone(),
        };
        let denied: Vec<PathBuf> = paths.iter().map(&mut real).collect();
        let names = paths
            .iter()
            .chain(&denied)
            .filter_map(|path| path.file_name())
            .chain(PROCESS_FILES.map(OsStr::new))
            .map(OsStr::to_owned)
            .collect();
        Private {
            denied,
            names,
            allowed: allowed.iter().map(&mut real).collect(),
        }
    }

    /// Fails when `path` is a private path or lies inside one, or leads nowhere. `shown` is the
    /// path as the model wrote it.
    pub fn check(&self, path: &Path, shown: &str) -> Result<(), String> {
        let Some(path) = real(path) else {
            return Err(UNREACHABLE.to_owned());
        };
        match self.holds(&path) {
            true => Err(format!(
                "Access denied: {shown} is private data of cielR, a sign-in or a process"
            )),
            false => Ok(()),
        }
    }

    /// Whether a walk leaves out `path`, and everything under it. Only an entry named like a
    /// private path, as configured or as resolved, is resolved, so most entries cost no
    /// system call.
    pub fn hides(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        self.names.iter().any(|private| same_name(private, name)) && self.denies(path)
    }

    /// Whether `path` is a private path or lies inside one, outside the allowed folders, or
    /// leads nowhere.
    pub fn denies(&self, path: &Path) -> bool {
        real(path).is_none_or(|path| self.holds(&path))
    }

    /// The same as `denies` for a path from `real`.
    pub fn holds(&self, real: &Path) -> bool {
        let of_process = |file: &Path| PROCESS_FILES.iter().any(|name| file == Path::new(name));
        in_process(real).is_some_and(of_process)
            || !self.allowed.iter().any(|allowed| inside(real, allowed))
                && self.denied.iter().any(|private| inside(real, private))
    }
}

/// What `real` names inside the folder of a process (`/proc/<id>`) or a thread
/// (`/proc/<id>/task/<id>`), if it lies in one.
fn in_process(real: &Path) -> Option<&Path> {
    let is_id = |part: &Component| {
        let part = part.as_os_str().as_encoded_bytes();
        part.iter().all(u8::is_ascii_digit)
    };
    let mut parts = real.strip_prefix("/proc").ok()?.components();
    parts.next().filter(is_id)?;
    let process = parts.as_path();
    let in_thread = parts.next().is_some_and(|part| part.as_os_str() == "task")
        && parts.next().is_some_and(|part| is_id(&part));
    Some(if in_thread { parts.as_path() } else { process })
}

/// Whether `path` leads out of `folder` to a file whose name does not end in `.md`, or nowhere.
pub fn leads_out(path: &Path, folder: &Path) -> bool {
    let (Some(path), Some(folder)) = (real(path), real(folder)) else {
        return true;
    };
    let is_md = |end: &OsStr| end.eq_ignore_ascii_case("md");
    !inside(&path, &folder) && !path.extension().is_some_and(is_md)
}

/// The private paths, from the environment as the process has it. An empty variable counts as
/// unset.
fn private_paths() -> Vec<PathBuf> {
    let env = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let mut paths: Vec<PathBuf> = identity::home().into_iter().collect();
    if let Some(user) = std::env::home_dir() {
        paths.push(user.join(identity::HOME_DIR));
        paths.push(user.join(".claude").join(".credentials.json"));
        paths.push(user.join(".codex").join("auth.json"));
    }
    paths.extend(env(identity::CLAUDE_CONFIG_DIR_ENV).map(|dir| dir.join(".credentials.json")));
    paths.extend(env(CODEX_HOME_ENV).map(|dir| dir.join("auth.json")));
    paths.dedup();
    paths
}

/// Why a path `real` cannot follow fails.
pub const UNREACHABLE: &str = if cfg!(windows) {
    "The path is too long, goes through too many symlinks or names a file stream (`name:stream`), so the call did not run."
} else {
    "The path is too long, goes through too many symlinks or through a process's own link in `/proc`, so the call did not run."
};

/// Where a write of `path` lands: `path` with every symlink followed, dangling ones too, and
/// its `..` parts applied to the folder reached by then. Parts that do not exist yet stay as
/// they are, since a write creates them. `None` past `limits::PATH_MAX_BYTES` or
/// `limits::SYMLINK_HOPS`, for an NTFS stream, and through a link in a process's `/proc` folder,
/// such as `fd/3` or `root`: Linux opens the file itself there, and the link's text can name another
/// one. On Windows the result starts with `\\?\`, and `approvals::path_text` drops that.
pub fn real(path: &Path) -> Option<PathBuf> {
    real_beside(path, &[])
}

/// `real` for one of several paths that are resolved right after each other. `resolved` holds what
/// it returned for the ones before. No folder on the way to these is a symlink, so this one looks
/// only at the others.
fn real_beside(path: &Path, resolved: &[PathBuf]) -> Option<PathBuf> {
    // On Windows this also applies `..` before any symlink, as Windows does when it opens a path.
    let path = std::path::absolute(path)
        .ok()
        .filter(|path| !too_long(path) && !names_stream(path))?;
    #[cfg(target_os = "linux")]
    {
        let plain: PathBuf = path.components().collect();
        let climbs = plain.components().any(|part| part == Component::ParentDir);
        if !climbs && has_no_link(&plain) {
            return Some(plain);
        }
    }
    follow(&path, resolved)
}

fn too_long(path: &Path) -> bool {
    path.as_os_str().len() > limits::PATH_MAX_BYTES
}

/// Whether Linux meets no symlink on `path`, up to its end or its first missing part, and none at its
/// end. `false` when it does not say, as before Linux 5.6.
#[cfg(target_os = "linux")]
fn has_no_link(path: &Path) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` ends with a NUL, all zeroes is a valid `open_how`, and nothing else owns the
    // new descriptor.
    unsafe {
        let mut how: libc::open_how = std::mem::zeroed();
        // For anything but a folder this fails after the last part, and leaves nothing to close.
        how.flags = (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_NO_SYMLINKS;
        let (call, at, size) = (libc::SYS_openat2, libc::AT_FDCWD, size_of_val(&how));
        let opened = libc::syscall(call, at, path.as_ptr(), &how, size);
        if opened >= 0 {
            drop(OwnedFd::from_raw_fd(opened as _));
            return true;
        }
    }
    let error = io::Error::last_os_error().kind();
    matches!(error, ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// `real_beside` for an absolute path. It walks the path once from front to back, with 1 system call
/// a part.
fn follow(path: &Path, resolved: &[PathBuf]) -> Option<PathBuf> {
    let parts = |path: &Path| -> Vec<OsString> {
        let parts = path.components().rev();
        parts.map(|part| part.as_os_str().to_owned()).collect()
    };
    let mut rest = parts(path);
    let mut real = PathBuf::new();
    let mut links = 0;
    while let Some(part) = rest.pop() {
        if part == ".." {
            real.pop();
            continue;
        }
        if part == "." {
            continue;
        }
        // `C:` alone names the drive's current folder, and its root is the next part.
        let prefix = matches!(
            Path::new(&part).components().next(),
            Some(Component::Prefix(_))
        );
        real.push(&part);
        let is_root = cfg!(unix) && part == "/";
        if prefix || is_root || resolved.iter().any(|path| path.starts_with(&real)) {
            continue;
        }
        if too_long(&real) {
            return None;
        }
        // Windows names a file in several ways, such as `PROGRA~1`, and this gives the one.
        if cfg!(windows)
            && let Ok(found) = real.canonicalize()
        {
            real = found;
            continue;
        }
        match real.read_link() {
            Ok(_) if in_process(&real).is_some() => return None,
            Ok(target) => {
                links += 1;
                if links > limits::SYMLINK_HOPS {
                    return None;
                }
                real.pop();
                rest.extend(parts(&target));
            }
            Err(error) if cfg!(unix) && !is_no_link(&error) => return None,
            Err(_) => {}
        }
    }
    Some(real)
}

/// Whether a part of `path` names an NTFS stream, as in `a.txt:x` and `a.txt::$DATA`. No tool opens
/// one: it is a second name for a file or holds data no folder listing shows.
fn names_stream(path: &Path) -> bool {
    let colon = |part: &OsStr| part.as_encoded_bytes().contains(&b':');
    cfg!(windows)
        && path
            .components()
            .any(|part| matches!(part, Component::Normal(name) if colon(name)))
}

/// Whether a failed `read_link` leaves no link to follow. Without permission to look, the tool
/// cannot reach the file either.
fn is_no_link(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::InvalidInput
            | ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::PermissionDenied
    )
}

/// Whether the resolved `path` is the resolved `folder` or lies inside it, as the OS matches
/// names.
fn inside(path: &Path, folder: &Path) -> bool {
    if cfg!(windows) {
        windows_parts(path).starts_with(&windows_parts(folder))
    } else {
        path.starts_with(folder)
    }
}

/// Whether 2 absolute paths are the same, as the OS matches names. It does not follow symlinks.
pub fn same_path(a: &Path, b: &Path) -> bool {
    match cfg!(windows) {
        true => windows_parts(a) == windows_parts(b),
        false => a == b,
    }
}

/// What to compare a path from `real` by, since Windows ignores case and a file that does not
/// exist yet has no spelling of its own. 2 files never share a key, unless their folder was set
/// to tell names apart by case.
pub fn file_key(real: &Path) -> PathBuf {
    match cfg!(windows) {
        true => real.to_string_lossy().to_lowercase().into(),
        false => real.to_owned(),
    }
}

/// Whether 2 file names name the same file, as the OS matches names.
fn same_name(a: &OsStr, b: &OsStr) -> bool {
    match cfg!(windows) {
        true => same_path(Path::new(a), Path::new(b)),
        false => a == b,
    }
}

/// The parts of a resolved Windows path as Windows matches them: lowercase, without the dots
/// and spaces Windows drops from the end of a name or the stream after its `:` (`a.txt::$DATA`
/// is `a.txt`), and with a drive's admin share on any
/// host (`\\host\C$\`, `\\?\UNC\host\C$\`) read as the drive. It reads the path as text,
/// so its tests run on every OS.
fn windows_parts(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy();
    let (unc, rest) = match text
        .strip_prefix(r"\\?\")
        .or_else(|| text.strip_prefix(r"\\.\"))
    {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => (true, share),
            None => (false, rest),
        },
        None => match text.strip_prefix(r"\\") {
            Some(share) => (true, share),
            None => (false, &*text),
        },
    };
    let mut parts: Vec<String> = rest
        .split(['\\', '/'])
        .map(|part| match part.split_once(':') {
            Some((name, stream)) if !stream.is_empty() => name,
            _ => part,
        })
        .map(|name| name.trim_end_matches(['.', ' ']).to_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if unc && parts.len() >= 2 {
        // `host\share`: an admin share `X$` is drive `X:`, any other share keeps its host.
        let drive = match parts[1].as_bytes() {
            &[letter, b'$'] if letter.is_ascii_alphabetic() => Some(char::from(letter)),
            _ => None,
        };
        match drive {
            Some(drive) => {
                parts[0] = format!("{drive}:");
                parts.remove(1);
            }
            None => parts[0] = format!(r"\\{}", parts[0]),
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::{Scratch, link_folder};

    /// A private folder `cielr` holding `auth.json`, with its own output folder inside it.
    fn private(scratch: &Scratch) -> Private {
        std::fs::create_dir_all(scratch.path("cielr/sessions/a.out")).unwrap();
        std::fs::write(scratch.path("cielr/auth.json"), "{}").unwrap();
        Private::new(
            &[scratch.path("cielr")],
            &[scratch.path("cielr/sessions/a.out")],
        )
    }

    #[test]
    fn a_write_through_a_missing_folder_and_back_is_denied() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        let sneaky = scratch.path("cielr/new/../planted.json");
        assert!(private.check(&sneaky, "x").is_err());
        assert!(private.check(&scratch.path("cielr-other/a"), "x").is_ok());
    }

    #[test]
    fn a_path_that_climbs_out_of_a_missing_folder_is_denied() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        std::fs::create_dir_all(scratch.path("ws")).unwrap();
        let sneaky = scratch.path("ws/missing/../../cielr/x");
        assert!(private.check(&sneaky, "x").is_err());
    }

    #[test]
    fn a_symlink_after_a_missing_folder_and_back_is_followed() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        link_folder(&scratch.path("cielr"), &scratch.path("escape"));
        let sneaky = scratch.path("a/../b/../escape/new/x");
        assert_eq!(
            real(&sneaky).unwrap(),
            real(&scratch.path("cielr/new/x")).unwrap()
        );
        assert!(private.check(&sneaky, "x").is_err());
    }

    #[test]
    fn a_symlink_beside_a_resolved_path_is_followed() {
        let scratch = Scratch::new();
        private(&scratch);
        link_folder(&scratch.path("cielr"), &scratch.path("escape"));
        let resolved = [real(&scratch.path("other/a")).unwrap()];
        assert_eq!(
            real_beside(&scratch.path("escape/new"), &resolved),
            real(&scratch.path("cielr/new"))
        );
    }

    /// Every path of up to 4 parts over folders, files, missing names and links to all of them.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_path_without_a_link_is_what_following_it_part_by_part_gives() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new();
        std::fs::create_dir_all(scratch.path("d/d/d")).unwrap();
        for folder in ["", "d", "d/d"] {
            let folder = scratch.path(folder);
            std::fs::write(folder.join("f"), "").unwrap();
            for (link, to) in [
                ("ld", "d"),
                ("lf", "f"),
                ("ln", "n"),
                ("lu", ".."),
                ("ll", "ll"),
            ] {
                symlink(to, folder.join(link)).unwrap();
            }
        }
        let names = ["d", "f", "n", "ld", "lf", "ln", "lu", "ll", "..", "f/"];
        let mut paths = vec![scratch.0.clone()];
        let mut from = 0;
        for _ in 0..4 {
            let until = paths.len();
            for at in from..until {
                paths.extend(names.map(|name| paths[at].join(name)));
            }
            from = until;
        }
        paths.extend(["/", "/proc/self/fd/0", "/proc/self/x", "/proc/1/cwd"].map(PathBuf::from));
        let mut plain = 0;
        for path in &paths {
            let expected = follow(path, &[]);
            let found = real(path);
            assert_eq!(found, expected, "{}", path.display());
            let text = |path: &Option<PathBuf>| path.as_ref().map(|p| p.as_os_str().to_owned());
            assert_eq!(text(&found), text(&expected));
            plain += usize::from(has_no_link(path));
        }
        assert!(plain > 50, "{plain}");
    }

    #[test]
    fn an_output_folder_replaced_with_a_link_opens_no_private_file() {
        let scratch = Scratch::new();
        let codex = std::env::home_dir().unwrap().join(".codex");
        let mut ctx = scratch.context();
        ctx.parent_output_dirs = vec![scratch.path("parent.out")];
        for folder in ["session.out", "parent.out"] {
            link_folder(&codex, &scratch.path(folder));
        }
        assert!(Private::of(&ctx).denies(&scratch.path("session.out/auth.json")));
        assert!(Private::of_reader(&ctx).denies(&scratch.path("parent.out/auth.json")));
    }

    #[test]
    fn a_long_path_through_missing_folders_is_resolved_at_once_and_a_longer_one_is_refused() {
        let scratch = Scratch::new();
        let path = scratch.path(&"a/../".repeat(780));
        let started = std::time::Instant::now();
        assert_eq!(real(&path), real(&scratch.0));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        // Parts Windows does not collapse before it looks at the length, as it does with `a/..`.
        let path = scratch.path(&"abcd/".repeat(limits::PATH_MAX_BYTES / 5));
        assert_eq!(real(&path), None);
        assert!(private(&scratch).check(&path, "x").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_link_too_deep_for_the_os_to_read_is_refused() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new();
        let mut folder = real(&scratch.0).unwrap();
        // A short link to each 1,000 bytes, so every system call gets a short path.
        let mut short = folder.clone();
        let mut step = 0;
        while folder.as_os_str().len() < limits::PATH_MAX_BYTES - 1 {
            let left = limits::PATH_MAX_BYTES - 1 - folder.as_os_str().len();
            // A part takes its name and a slash, and nothing may leave room for only a slash.
            let name = match left {
                1..=201 => left - 1,
                202 => 100,
                _ => 200,
            };
            let name = "d".repeat(name);
            std::fs::create_dir(short.join(&name)).unwrap();
            let next = scratch.0.join(format!("s{step}"));
            symlink(short.join(&name), &next).unwrap();
            folder.push(&name);
            short = next;
            step += 1;
        }
        symlink(scratch.path("outside"), short.join("l")).unwrap();
        assert_eq!(folder.join("l").as_os_str().len(), 4096);
        assert_eq!(real(&short.join("l")), None);
    }

    #[test]
    fn windows_ignores_case_trailing_dots_and_admin_shares() {
        let parts = |path: &str| windows_parts(Path::new(path));
        let home = parts(r"\\?\C:\Users\Ash\.cielr");
        for path in [
            r"\\?\c:\users\ash\.CIELR\auth.json",
            r"\\?\C:\Users\Ash\.cielr. \auth.json",
            r"\\?\UNC\localhost\C$\Users\Ash\.cielr\auth.json",
            r"\\127.0.0.1\c$\Users\Ash\.cielr",
            r"\\?\C:\Users\Ash\.cielr::$INDEX_ALLOCATION\auth.json",
            r"\\?\C:\Users\Ash\.cielr::$DATA",
        ] {
            assert!(parts(path).starts_with(&home), "{path}");
        }
        for path in [
            r"\\?\C:\Users\Ash\.cielr-other",
            r"\\?\D:\Users\Ash\.cielr",
            r"\\?\UNC\localhost\Users\Ash\.cielr",
        ] {
            assert!(!parts(path).starts_with(&home), "{path}");
        }
    }

    #[test]
    fn the_threads_own_output_is_readable() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        let log = scratch.path("cielr/sessions/a.out/call_1.log");
        assert!(private.check(&log, "x").is_ok());
        let other = scratch.path("cielr/sessions/b.out/call_1.log");
        assert!(private.check(&other, "x").is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn what_a_process_keeps_in_proc_is_private() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        std::os::unix::fs::symlink("/proc/self/environ", scratch.path("AGENTS.md")).unwrap();
        let id = std::process::id();
        for path in [
            "/proc/self/environ",
            "/proc/thread-self/environ",
            "/proc/self/../self/mem",
            "/proc/self/root/proc/self/environ",
            "/proc/self/cwd/Cargo.toml",
            "/proc/self/fd/0",
            "/dev/stdin",
            &format!("/proc/{id}/cmdline"),
            &format!("/proc/{id}/task/{id}/environ"),
            &format!("/proc/{id}/task/{id}/root/etc/hostname"),
            scratch.path("AGENTS.md").to_str().unwrap(),
        ] {
            assert!(private.check(Path::new(path), path).is_err(), "{path}");
        }
        for path in [
            "/proc/self/status",
            "/proc/self/maps",
            "/proc/cmdline",
            "/proc/mounts",
            scratch.path("environ").to_str().unwrap(),
        ] {
            assert!(private.check(Path::new(path), path).is_ok(), "{path}");
        }
        assert!(private.hides(Path::new("/proc/self/environ")));
    }
}
