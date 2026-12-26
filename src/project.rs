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

/// Whether `path` is relative or starts at a drive. Other paths of Windows name a network share or a
/// device. Elsewhere it is always so.
pub fn is_on_drive(path: &Path) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => {
            matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        // As in `\??\UNC\host\share`.
        Some(Component::RootDir) => cfg!(not(windows)),
        _ => true,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::tools::test_support::Scratch;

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
}
