//! Files of a project that cielR reads on its own: ignore files, and git's own to find a repository.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// What `file` holds. `None` when it is no regular file, such as a pipe or a device.
pub fn read_file(file: &Path) -> Option<Vec<u8>> {
    let mut file = open(file).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    Some(text)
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
