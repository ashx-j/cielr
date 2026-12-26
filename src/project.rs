//! Files of a project that cielR reads on its own: ignore files, and git's own to find a repository.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, Prefix};

use crate::limits::PROJECT_FILE_MAX_BYTES;

/// What `file` holds. `None` when it is no regular file, or one of more than `PROJECT_FILE_MAX_BYTES`.
pub fn read_file(file: &Path) -> Option<Vec<u8>> {
    let file = open(file).ok()?;
    let metadata = file.metadata().ok()?;
    let most = PROJECT_FILE_MAX_BYTES as u64;
    if !metadata.is_file() || metadata.len() > most {
        return None;
    }
    let mut text = Vec::with_capacity(metadata.len() as usize + 1);
    // It can grow after the look at its size.
    file.take(most + 1).read_to_end(&mut text).ok()?;
    (text.len() <= PROJECT_FILE_MAX_BYTES).then_some(text)
}

/// Opens a pipe at once, which otherwise waits for a writer. A file has to be waited for only while another
/// program holds a lease on it.
#[cfg(unix)]
fn open(file: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    if cfg!(test) && std::env::var_os("CIELR_TEST_PIPES_WAIT").is_some() {
        return File::open(file);
    }
    let mut options = File::options();
    match options.read(true).custom_flags(libc::O_NONBLOCK).open(file) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => File::open(file),
        opened => opened,
    }
}

#[cfg(windows)]
fn open(file: &Path) -> io::Result<File> {
    File::open(file)
}

/// Whether cielR follows `path`, which a file of git in `folder` names: when it is relative, starts at a
/// drive or lies on the network share that `folder` is on. Other paths of Windows name another share or
/// a device. Elsewhere it is always so.
pub fn may_follow(path: &Path, folder: &Path) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => {
            matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                || is_same_share(path, folder)
                // Git names the share when the folder is on a drive that stands for one.
                || folder.canonicalize().is_ok_and(|folder| is_same_share(path, &folder))
        }
        // As in `\??\UNC\host\share`.
        Some(Component::RootDir) => cfg!(not(windows)),
        _ => true,
    }
}

fn is_same_share(a: &Path, b: &Path) -> bool {
    let share = |path: &Path| match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                Some([server, share].map(|name| name.to_ascii_lowercase()))
            }
            _ => None,
        },
        _ => None,
    };
    share(a).is_some_and(|a| Some(a) == share(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::tools::test_support::Scratch;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_with_a_lease_is_waited_for() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};

        let scratch = Scratch::new();
        let path = scratch.path("rules");
        std::fs::write(&path, "a").unwrap();
        let holder = File::open(&path).unwrap();
        // `libc` lacks it. The signal of a lease ends the process, unless it is another one.
        const F_SETSIG: libc::c_int = 10;
        let set = |command: libc::c_int, value: libc::c_int| {
            // SAFETY: the file is open, and both commands take a number.
            unsafe { libc::fcntl(holder.as_raw_fd(), command, value) == 0 }
        };
        assert!(set(F_SETSIG, libc::SIGURG));
        // A process that another test starts holds the written file open until it runs its program.
        let start = Instant::now();
        while !set(libc::F_SETLEASE, libc::F_WRLCK) {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
        let read = std::thread::spawn(move || read_file(&path));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!read.is_finished());
        assert!(set(libc::F_SETLEASE, libc::F_UNLCK));
        assert_eq!(read.join().unwrap().as_deref(), Some(&b"a"[..]));
    }

    #[cfg(windows)]
    #[test]
    fn a_path_is_followed_on_drives_and_on_the_share_of_the_project() {
        let share = r"\\Host\Work\project";
        let verbatim = r"\\?\UNC\Host\Work\project";
        for (path, on_share, on_drive) in [
            (r"..\main\.git", true, true),
            ("C:/main/.git", true, true),
            (r"\\?\C:\main\.git", true, true),
            (r"\\Host\Work\main\.git", true, false),
            ("//host/work/main/.git", true, false),
            (r"\\?\UNC\HOST\work\main\.git", true, false),
            ("//Host/Other/main/.git", false, false),
            ("//Host2/Work/main/.git", false, false),
            ("//Host@8080/Work/main/.git", false, false),
            (r"\\?\UNC\Host2\Work\main\.git", false, false),
            (r"\??\UNC\Host\Work\main\.git", false, false),
            (r"\\.\UNC\Host\Work\main\.git", false, false),
            (r"\\.\C:\main\.git", false, false),
            (r"\\.\pipe\work", false, false),
            (r"\main\.git", false, false),
        ] {
            let follows = |folder: &str| may_follow(Path::new(path), Path::new(folder));
            assert_eq!(follows(share), on_share, "{path}");
            assert_eq!(follows(verbatim), on_share, "{path}");
            assert_eq!(follows(r"C:\project"), on_drive, "{path}");
            assert_eq!(follows(r"\\.\UNC\Host\Work"), on_drive, "{path}");
        }
    }
}
