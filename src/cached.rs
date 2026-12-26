//! Reads of a file that never wait for a disk, for the thread that every session runs on.

use std::fs::File;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::sync::LazyLock;

/// Whether a filter may stop this process for a system call. No systemd knows `cachestat`, so a
/// service with `SystemCallFilter=@system-service` dies at the first one.
#[cfg(target_os = "linux")]
static FILTERED: LazyLock<bool> = LazyLock::new(|| {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    !status.lines().any(|line| line == "Seccomp:\t0")
});

/// Has the reads of `file` leave its access time alone, which `read` needs: writing that time waits
/// for the journal, up to 585 ms on a busy ext4. `false` when Linux refuses, as it does unless we
/// own the file, on a file system without reads that never wait, such as NFS, where even the size
/// of a file can be a question to the server, under a filter of system calls, and on other systems.
/// May wait for the disk itself.
#[cfg(target_os = "linux")]
pub fn never_waits(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    if *FILTERED {
        return false;
    }
    let fd = file.as_raw_fd();
    // SAFETY: neither call takes a pointer. A failed first one gives -1, which the second refuses.
    let leaves_time = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NOATIME) == 0
    };
    leaves_time
        && read_now(file, &mut [0], 0)
            .map_or_else(|error| error.kind() == io::ErrorKind::WouldBlock, |_| true)
}

/// Reads from `at` on into `buffer` what the page cache holds, and returns how many bytes. That is 0
/// unless the cache also holds what follows up to `LOOK_AHEAD`, and before Linux 6.5. Only for a file
/// that `never_waits`.
#[cfg(target_os = "linux")]
pub fn read(file: &File, buffer: &mut [u8], at: u64) -> usize {
    if !*HAS_CACHESTAT || !is_cached(file, at, buffer.len() + LOOK_AHEAD) {
        return 0;
    }
    read_now(file, buffer, at).unwrap_or(0)
}

/// Reads from `at` on into `buffer` up to the first page that the page cache lacks, and returns how
/// many bytes. `WouldBlock` when it lacks the one at `at`. It may wait for the disk's queue.
#[cfg(target_os = "linux")]
pub fn read_now(file: &File, buffer: &mut [u8], at: u64) -> io::Result<usize> {
    use std::os::fd::AsRawFd;
    let part = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let (file, at) = (file.as_raw_fd(), at as libc::off_t);
    // SAFETY: `part` describes `buffer`, which outlives the call.
    let read = unsafe { libc::preadv2(file, &part, 1, at, libc::RWF_NOWAIT) };
    usize::try_from(read).map_err(|_| io::Error::last_os_error())
}

/// The number of `cachestat` on every processor we build for. `libc` lacks it for musl.
#[cfg(target_os = "linux")]
const CACHESTAT: libc::c_long = 451;

/// Whether the kernel knows `cachestat`, which Linux has since 6.5.
#[cfg(target_os = "linux")]
static HAS_CACHESTAT: LazyLock<bool> = LazyLock::new(|| {
    let none = std::ptr::null_mut::<u64>();
    // SAFETY: without a file the call reads and writes nothing.
    unsafe { libc::syscall(CACHESTAT, -1, none, none, 0) };
    io::Error::last_os_error().raw_os_error() != Some(libc::ENOSYS)
});

/// How far past a read its look at the page cache goes. A cached page can carry the kernel's mark to
/// order the ones after it, as far as the disk reads ahead, which is 128 KiB by default. This is not
/// enough for a disk set to read further ahead, as btrfs is with 4 MiB, but a look that far with every
/// piece costs more than the read.
#[cfg(target_os = "linux")]
const LOOK_AHEAD: usize = 1024 * 1024;

/// Whether the page cache holds `len` bytes of `file` from `at` on, or all up to its end. `RWF_NOWAIT`
/// does not wait for missing pages, but orders them from the disk, and that waits while the disk's
/// queue is full.
#[cfg(target_os = "linux")]
fn is_cached(file: &File, at: u64, len: usize) -> bool {
    use std::os::fd::AsRawFd;

    static PAGE: LazyLock<u64> = LazyLock::new(|| {
        // SAFETY: the call takes no pointer.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
    });

    let Ok(size) = file.metadata().map(|file| file.len()) else {
        return false;
    };
    if at >= size {
        return false;
    }
    let end = size.min(at + len as u64);
    let range = [at, end - at];
    // Pages in the cache, dirty ones, ones on their way to the disk, and 2 counts of dropped ones.
    let mut counts = [0_u64; 5];
    // SAFETY: the kernel reads `range` and writes `counts`, which have the layout it asks for.
    let done = unsafe {
        libc::syscall(
            CACHESTAT,
            file.as_raw_fd(),
            range.as_ptr(),
            counts.as_mut_ptr(),
            0,
        )
    };
    done == 0 && counts[0] == (end - 1) / *PAGE - at / *PAGE + 1
}

#[cfg(not(target_os = "linux"))]
pub fn never_waits(_: &File) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub fn read(_: &File, _: &mut [u8], _: u64) -> usize {
    0
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs::{self, File, FileTimes};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, SystemTime};

    use super::{is_cached, never_waits, read};
    use crate::tools::test_support::Scratch;

    /// A cached page can carry the kernel's mark to read ahead, so a page that is missing anywhere
    /// after it matters.
    #[test]
    fn a_file_is_read_only_while_what_follows_is_cached() {
        let scratch = Scratch::new();
        let path = scratch.path("file");
        let bytes: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
        // Linux drops a folio only whole, and a large write makes large ones.
        let mut writer = File::create(&path).unwrap();
        for part in bytes.chunks(16 * 1024) {
            writer.write_all(part).unwrap();
        }
        let file = File::open(&path).unwrap();
        file.sync_all().unwrap();
        let mut buffer = [0; 5000];
        if !never_waits(&file) || read(&file, &mut buffer, 0) == 0 {
            // A file system without such reads, or a system before Linux 6.5.
            return;
        }
        assert_eq!(buffer, bytes[..5000]);
        assert_eq!(read(&file, &mut buffer, 2_999_000), 1000);
        assert_eq!(buffer[..1000], bytes[2_999_000..]);
        assert_eq!(read(&file, &mut buffer, 3_000_000), 0);

        let drop_from = |at| {
            // SAFETY: the call takes no pointer.
            let done =
                unsafe { libc::posix_fadvise(file.as_raw_fd(), at, 0, libc::POSIX_FADV_DONTNEED) };
            assert_eq!(done, 0);
        };
        drop_from(2_000_000);
        assert_eq!(read(&file, &mut buffer, 0), 5000);
        drop_from(900_000);
        let whole = || is_cached(&file, 0, 1_000_000);
        assert!(!whole(), "the end left the cache");
        assert_eq!(read(&file, &mut buffer, 0), 0);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!whole(), "the read ordered nothing");
    }

    #[test]
    fn a_read_leaves_the_access_time() {
        let scratch = Scratch::new();
        let path = scratch.path("file");
        fs::write(&path, "some bytes").unwrap();
        let day = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
        let writer = File::options().write(true).open(&path).unwrap();
        writer
            .set_times(FileTimes::new().set_accessed(day))
            .unwrap();
        let file = File::open(&path).unwrap();
        never_waits(&file);
        std::io::Read::read_to_end(&mut &file, &mut Vec::new()).unwrap();
        read(&file, &mut [0; 4], 0);
        assert_eq!(fs::metadata(&path).unwrap().accessed().unwrap(), day);
    }
}
