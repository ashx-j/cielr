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
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf, Prefix};

use super::{ToolContext, open};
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
    /// `PROCESS_FILES` and the last part of each private path, as configured and as resolved, each
    /// once as `folded`. A walk resolves only an entry with one of these names.
    names: Vec<OsString>,
    /// The files and folders inside private paths that stay readable, resolved.
    allowed: Vec<PathBuf>,
    /// The output folders that stay readable, as configured. Only a path inside a private one
    /// asks where they lead, so most calls never look.
    outputs: Vec<PathBuf>,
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
        Private {
            outputs: folders.cloned().collect(),
            ..Private::new(private_paths(), &[])
        }
    }

    /// The private paths for the files a prompt loads, but for the `allowed` ones, and for a file that
    /// a permission request shows.
    pub fn of_prompt(allowed: &[PathBuf]) -> Private {
        Private::new(private_paths(), allowed)
    }

    /// Only `folder` is private.
    #[cfg(test)]
    pub fn only(folder: PathBuf) -> Private {
        Private::new(vec![folder.into()], &[])
    }

    /// Resolves `allowed` once, for every check of the call, as `paths` already are.
    fn new(paths: Vec<PrivatePath>, allowed: &[PathBuf]) -> Private {
        let mut names: Vec<OsString> = paths
            .iter()
            .flat_map(|path| [&path.configured, &path.real])
            .filter_map(|path| path.file_name())
            .chain(PROCESS_FILES.map(OsStr::new))
            .map(folded)
            .collect();
        names.sort_unstable();
        names.dedup();
        Private {
            names,
            denied: paths.into_iter().map(|path| path.real).collect(),
            allowed: allowed.iter().map(|path| real_or_itself(path)).collect(),
            outputs: Vec::new(),
        }
    }

    /// Where `path` leads. Fails when that is a private path or lies inside one, or nowhere.
    /// `shown` is the path as the model wrote it. Open the result only with `open`'s functions.
    pub fn check(&self, path: &Path, shown: &str) -> Result<PathBuf, String> {
        let real = real(path).ok_or(UNREACHABLE)?;
        self.permit(&real, shown)?;
        Ok(real)
    }

    fn permit(&self, real: &Path, shown: &str) -> Result<(), String> {
        match self.holds(real) {
            true => Err(format!(
                "Access denied: {shown} is private data of cielR, a sign-in or a process"
            )),
            false => Ok(()),
        }
    }

    /// Opens the file `path` to read it, and gives the path where it is. Fails as `check` does, and
    /// for what is no regular file. The inner error is why the file can't be opened.
    pub fn open(&self, path: &Path, shown: &str) -> Result<(PathBuf, io::Result<File>), String> {
        let direct = absolute(path).and_then(|path| open::direct(&path));
        if let Some((real, file)) = direct.filter(|(real, _)| !too_long(real)) {
            self.permit(&real, shown)?;
            return Ok((real, Ok(file)));
        }
        let real = self.check(path, shown)?;
        let file = regular(path, shown)?.and_then(|()| open::read(&real));
        Ok((real, file))
    }

    /// Whether a walk leaves out the entry `name` of a folder it opened, and everything under it.
    /// `path` gives the entry's path from the resolved folder on. That path counts as it is, whatever
    /// takes its place meanwhile, and so does where it leads. Only an entry named like a private
    /// path, as configured or as resolved, is resolved, so most entries cost no system call.
    pub fn hides(&self, name: &OsStr, path: impl FnOnce() -> PathBuf) -> bool {
        self.names.iter().any(|private| is_named(name, private)) && {
            let path = path();
            self.holds(&path) || self.denies(&path)
        }
    }

    /// Whether `path` is a private path or lies inside one, outside the allowed folders, or
    /// leads nowhere.
    pub fn denies(&self, path: &Path) -> bool {
        real(path).is_none_or(|path| self.holds(&path))
    }

    /// `denies` for `file`, which was opened at `path`: that may lead to another file by now.
    pub fn denies_open(&self, file: &File, path: &Path) -> bool {
        self.denies(path) || real_of(file, path).is_none_or(|real| self.holds(&real))
    }

    /// The same as `denies` for a path from `real`.
    fn holds(&self, real: &Path) -> bool {
        let of_process = |file: &Path| PROCESS_FILES.iter().any(|name| file == Path::new(name));
        in_process(real).is_some_and(of_process)
            || self.denied.iter().any(|private| inside(real, private))
                && !self.allowed.iter().any(|allowed| inside(real, allowed))
                && !self.outputs.iter().any(|folder| is_output(real, folder))
    }
}

/// Whether the resolved `real` lies in the output folder `folder`, which is no link.
fn is_output(real: &Path, folder: &Path) -> bool {
    !folder.is_symlink() && inside(real, &real_or_itself(folder))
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

/// A private path as configured, and where it leads.
struct PrivatePath {
    configured: PathBuf,
    real: PathBuf,
}

impl From<PathBuf> for PrivatePath {
    fn from(configured: PathBuf) -> PrivatePath {
        let real = real_or_itself(&configured);
        PrivatePath { configured, real }
    }
}

/// Where `path` leads. One that leads nowhere holds nothing to protect but itself.
fn real_or_itself(path: &Path) -> PathBuf {
    real(path).unwrap_or_else(|| path.to_owned())
}

/// The private paths, from the environment as the process has it. An empty variable counts as
/// unset. It resolves the user's folder once for the paths in it.
fn private_paths() -> Vec<PrivatePath> {
    let env = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let mut paths = Vec::new();
    let user = std::env::home_dir();
    if let Some(user) = &user {
        let real_user = real(user);
        for inside in [
            Path::new(identity::HOME_DIR),
            Path::new(".claude/.credentials.json"),
            Path::new(".codex/auth.json"),
        ] {
            let configured = user.join(inside);
            let real = real_user.clone();
            let real = real.and_then(|user| follow(user, inside));
            paths.push(PrivatePath {
                real: real.unwrap_or_else(|| configured.clone()),
                configured,
            });
        }
    }
    let default = user.map(|user| user.join(identity::HOME_DIR));
    let moved = identity::home()
        .ok()
        .filter(|home| Some(home) != default.as_ref());
    let claude = env(identity::CLAUDE_CONFIG_DIR_ENV).map(|dir| dir.join(".credentials.json"));
    let codex = env(CODEX_HOME_ENV).map(|dir| dir.join("auth.json"));
    paths.extend(
        [moved, claude, codex]
            .into_iter()
            .flatten()
            .map(PrivatePath::from),
    );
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
/// they are, since a write creates them. Windows resolves all that exists in 1 step. Elsewhere it
/// walks the path once from front to back, with 1 system call for each part that exists and 1 for
/// the first that does not. `None` past
/// `limits::PATH_MAX_BYTES` or `limits::SYMLINK_HOPS`, for an NTFS stream, and through a link in
/// a process's `/proc` folder, such as `fd/3` or `root`: Linux opens the file itself there, and
/// the link's text can name another one. On Windows the result starts with `\\?\`, and
/// `approvals::path_text` drops that.
pub fn real(path: &Path) -> Option<PathBuf> {
    follow(PathBuf::new(), &absolute(path)?)
}

/// `path` from the root on. `None` for one that `real` refuses by its text. On Windows this also
/// applies `..` before any symlink, as Windows does when it opens a path.
fn absolute(path: &Path) -> Option<PathBuf> {
    if too_long(path) {
        return None;
    }
    std::path::absolute(path)
        .ok()
        .filter(|path| !too_long(path) && !names_stream(path))
}

/// Fails when `path` exists and is not a regular file once symlinks are followed: a FIFO or a
/// device such as `/dev/zero` could block a pool thread forever, and Windows
/// throws away what is written to `nul`. The inner error is why the system can't look at the file,
/// as when it is missing.
fn regular(path: &Path, shown: &str) -> Result<io::Result<()>, String> {
    let (is_regular, found) = match std::fs::metadata(path) {
        Ok(found) => (found.is_file(), Ok(())),
        Err(error) => (!is_windows_device(path), Err(error)),
    };
    match is_regular {
        true => Ok(found),
        false => Err(format!("Not a regular file: {shown}")),
    }
}

/// Whether Windows opens a device for `path`: `\\.\COM1`, or a reserved name such as `nul` in any
/// folder, which `absolute` turns into `\\.\nul`.
pub fn is_windows_device(path: &Path) -> bool {
    cfg!(windows)
        && std::path::absolute(path)
            .is_ok_and(|path| path.as_os_str().as_encoded_bytes().starts_with(br"\\.\"))
}

pub(super) fn too_long(path: &Path) -> bool {
    path.as_os_str().len() > limits::PATH_MAX_BYTES
}

/// The parts of `path`, the last one first.
fn reversed_parts(path: &Path) -> Vec<OsString> {
    let parts = path.components().rev();
    parts.map(|part| part.as_os_str().to_owned()).collect()
}

/// Where `path` leads from the resolved folder `real`.
fn follow(real: PathBuf, path: &Path) -> Option<PathBuf> {
    if cfg!(windows)
        && let Some((start, rest)) = resolved_start(&real.join(path))
    {
        return follow_parts(start, rest);
    }
    follow_parts(real, reversed_parts(path))
}

/// How far the absolute `path` exists, resolved, and the parts after that, the last one first.
/// `None` for a device, and for a path with `..` or `.`, which Windows takes for the name of a file
/// after `\\?\`.
fn resolved_start(path: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    let is_plain = |part: Component| match part {
        Component::Prefix(prefix) => !matches!(prefix.kind(), Prefix::DeviceNS(_)),
        part => !matches!(part, Component::ParentDir | Component::CurDir),
    };
    if !path.components().all(is_plain) {
        return None;
    }
    path.ancestors().find_map(|start| {
        let rest = path.strip_prefix(start).ok()?;
        Some((start.canonicalize().ok()?, reversed_parts(rest)))
    })
}

/// Where the parts `rest`, the last one first, lead from the resolved folder `real`, one after
/// the other.
fn follow_parts(mut real: PathBuf, mut rest: Vec<OsString>) -> Option<PathBuf> {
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
        if prefix || is_root {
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
                rest.extend(reversed_parts(&target));
            }
            Err(error) if cfg!(unix) && !is_no_link(&error) => return None,
            // Nothing below a missing part exists, and only a `..` leads back out of it.
            Err(error)
                if cfg!(unix)
                    && error.kind() == ErrorKind::NotFound
                    && !rest.iter().any(|part| part == "..") =>
            {
                real.extend(rest.drain(..).rev().filter(|part| part != "."));
            }
            Err(_) => {}
        }
    }
    (!too_long(&real)).then_some(real)
}

/// Opens `path` to read it. A FIFO that nothing writes to does not keep it waiting.
pub fn open_unwaiting(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    options.read(true).open(path)
}

/// The real path of `file`, which was opened at `path`. `None` when `path` leads elsewhere by now.
#[cfg(unix)]
fn real_of(file: &File, path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let real = real(path)?;
    let (there, open) = (std::fs::metadata(&real).ok()?, file.metadata().ok()?);
    ((there.dev(), there.ino()) == (open.dev(), open.ino())).then_some(real)
}

#[cfg(windows)]
fn real_of(file: &File, _: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut name = vec![0u16; limits::PATH_MAX_BYTES];
    let size = name.len() as u32;
    // SAFETY: the handle is open, and `name` has room for `size` characters.
    let len =
        unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), name.as_mut_ptr(), size, 0) };
    // 0 is a failure, and more than `size` a name that did not fit.
    let name = name.get(..len as usize).filter(|name| !name.is_empty())?;
    Some(OsString::from_wide(name).into())
}

/// Whether a part of `path` names an NTFS stream, as in `a.txt:x` and `a.txt::$DATA`. No tool opens
/// one: it is a second name for a file or holds data no folder listing shows.
pub(super) fn names_stream(path: &Path) -> bool {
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

/// `name` as `is_named` takes it.
fn folded(name: &OsStr) -> OsString {
    match cfg!(windows) {
        true => folded_chars(&name.to_string_lossy())
            .collect::<String>()
            .into(),
        false => name.to_owned(),
    }
}

/// Whether a file with the name `name` may be the one with the name that `folded` is of, as the OS
/// matches names.
fn is_named(name: &OsStr, folded: &OsStr) -> bool {
    match cfg!(windows) {
        true => folded_chars(&name.to_string_lossy()).eq(folded.to_string_lossy().chars()),
        false => name == folded,
    }
}

/// The characters of 1 of `windows_parts`. 2 names with equal parts have equal characters, also
/// with a sigma, whose small letter depends on its place in a word.
fn folded_chars(name: &str) -> impl Iterator<Item = char> {
    let name = name.split_once(':').map_or(name, |(name, _)| name);
    let lower = name
        .trim_end_matches(['.', ' '])
        .chars()
        .flat_map(char::to_lowercase);
    lower.map(|letter| match letter {
        'ς' => 'σ',
        letter => letter,
    })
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
            vec![scratch.path("cielr").into()],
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
    fn an_output_folder_inside_a_private_one_is_readable() {
        let scratch = Scratch::new();
        let private = Private {
            outputs: vec![scratch.path("cielr/sessions/a.out")],
            ..Private::new(vec![scratch.path("cielr").into()], &[])
        };
        std::fs::create_dir_all(scratch.path("cielr/sessions/a.out")).unwrap();
        assert!(!private.denies(&scratch.path("cielr/sessions/a.out/call_1.log")));
        assert!(private.denies(&scratch.path("cielr/sessions/b.out/call_1.log")));
        std::fs::remove_dir(scratch.path("cielr/sessions/a.out")).unwrap();
        link_folder(
            &scratch.path("cielr"),
            &scratch.path("cielr/sessions/a.out"),
        );
        assert!(private.denies(&scratch.path("cielr/sessions/a.out/auth.json")));
    }

    #[test]
    fn a_long_path_through_missing_folders_is_resolved_at_once_and_a_longer_one_is_refused() {
        let scratch = Scratch::new();
        let path = scratch.path(&"a/../".repeat(780));
        let started = std::time::Instant::now();
        assert_eq!(real(&path), real(&scratch.0));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        for part in ["abcd/", "a/../"] {
            let path = scratch.path(&part.repeat(limits::PATH_MAX_BYTES / 5));
            assert_eq!(real(&path), None);
            assert!(private(&scratch).check(&path, "x").is_err());
        }
    }

    /// Every way to name a file on Windows leads to the same path as folder by folder.
    #[test]
    #[cfg(windows)]
    fn a_path_resolved_at_once_is_the_one_its_folders_give() {
        let scratch = Scratch::new();
        std::fs::create_dir_all(scratch.path("Folder/inner")).unwrap();
        std::fs::write(scratch.path("Folder/inner/a.txt"), "").unwrap();
        std::fs::create_dir(scratch.path("gone")).unwrap();
        link_folder(&scratch.path("Folder"), &scratch.path("link"));
        link_folder(&scratch.path("link/inner"), &scratch.path("Folder/again"));
        link_folder(&scratch.path("gone"), &scratch.path("nowhere"));
        std::fs::remove_dir(scratch.path("gone")).unwrap();
        // Only an administrator may make these.
        let symlink = std::os::windows::fs::symlink_file;
        let _ = symlink(r"..\link\inner\a.txt", scratch.path("Folder/up.txt"));
        let _ = symlink("missing.txt", scratch.path("Folder/dangling.txt"));
        let real_scratch = scratch.0.canonicalize().unwrap();
        let verbatim = |rest: &str| real_scratch.join(rest);
        let share = |rest: &str| {
            let text = scratch.path(rest).to_str().unwrap().replacen(':', "$", 1);
            PathBuf::from(format!(r"\\localhost\{text}"))
        };
        let paths = [
            scratch.0.clone(),
            scratch.path(r"Folder\inner\a.txt"),
            scratch.path("FOLDER/INNER/A.TXT"),
            scratch.path(r"Folder.\inner\a.txt. ."),
            scratch.path(r"Folder\inner\new.txt"),
            scratch.path(r"Folder\new\folder\New.txt"),
            scratch.path(r"Folder\inner\a.txt\below"),
            scratch.path(r"Folder\missing\..\inner\a.txt"),
            scratch.path(r"link\inner\a.txt"),
            scratch.path(r"link\inner\new.txt"),
            scratch.path(r"link\again\a.txt"),
            scratch.path(r"link\up.txt"),
            scratch.path(r"link\dangling.txt"),
            scratch.path(r"nowhere\new.txt"),
            verbatim(r"link\inner\a.txt"),
            verbatim(r"link\inner\new.txt"),
            verbatim(r"link\again\..\inner\a.txt"),
            verbatim(r"link\.\inner\a.txt"),
            share(r"link\inner\a.txt"),
            share(r"link\inner\new.txt"),
            r"C:\".into(),
            r"C:\PROGRA~1".into(),
            r"C:\PROGRA~1\COMMON~1\new.txt".into(),
            r"C:\PROGRA~1\NEWFOL~1\new.txt".into(),
            r"Q:\no\such\drive.txt".into(),
            r"\\.\nul".into(),
            r"\\.\C:\Windows\new.txt".into(),
        ];
        for path in paths {
            let whole = std::path::absolute(&path).unwrap();
            let by_folder = follow_parts(PathBuf::new(), reversed_parts(&whole));
            assert_eq!(real(&path), by_folder, "{}", path.display());
        }
        let resolved = verbatim(r"Folder\inner\a.txt");
        assert_eq!(real(&scratch.path(r"link\again\a.txt")), Some(resolved));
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
    fn a_name_is_private_in_every_spelling_windows_takes() {
        let folded = |name| folded_chars(name).collect::<String>();
        let names = [
            ".cielr",
            ".CIELR",
            ".Cielr. .",
            ".cielr::$DATA",
            ".cielr2",
            "cielr",
            "auth.json",
            "AUTH.JSON ",
            "ΑΣ",
            "ας",
            "ασ",
            "İ",
            "i̇",
            "",
            ".",
        ];
        for a in names {
            for b in names {
                let same = windows_parts(Path::new(a)) == windows_parts(Path::new(b));
                assert!(!same || folded(a) == folded(b), "{a} {b}");
            }
        }
        assert_ne!(folded(".cielr"), folded(".cielr2"));
        assert_ne!(folded(".cielr"), folded("cielr"));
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
    fn an_open_file_is_private_also_when_its_path_leads_elsewhere_by_now() {
        let scratch = Scratch::new();
        let private = private(&scratch);
        let (secret, plain) = (scratch.path("cielr/auth.json"), scratch.path("plain.txt"));
        std::fs::write(&secret, "secret").unwrap();
        std::fs::write(&plain, "plain").unwrap();
        let open = |path: &Path| super::open_unwaiting(path).unwrap();
        assert!(private.denies_open(&open(&secret), &plain));
        assert!(private.denies_open(&open(&secret), &secret));
        assert!(!private.denies_open(&open(&plain), &plain));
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
        assert!(private.hides("environ".as_ref(), || "/proc/self/environ".into()));
    }
}
