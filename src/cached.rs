//! Reads of a file that never wait for a disk, for the thread that every session runs on.

use std::fs::File;

/// Has the reads of `file` leave its access time alone, which `read` needs: writing that time waits
/// for the journal, up to 585 ms on a busy ext4. `false` when Linux refuses, as it does unless we
/// own the file, and on other systems.
#[cfg(target_os = "linux")]
pub fn never_waits(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: the call takes no pointer.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, libc::O_NOATIME) == 0 }
}

/// Reads from `at` on into `buffer` what the page cache holds, and returns how many bytes. That is 0
/// unless the cache holds the file from `at` to its end, and before Linux 6.5. Only for a file that
/// `never_waits`.
#[cfg(target_os = "linux")]
pub fn read(file: &File, buffer: &mut [u8], at: u64) -> usize {
    use std::os::fd::AsRawFd;
    if !rest_is_cached(file, at) {
        return 0;
    }
    let part = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: `part` describes `buffer`, which outlives the call.
    let read = unsafe {
        libc::preadv2(
            file.as_raw_fd(),
            &part,
            1,
            at as libc::off_t,
            libc::RWF_NOWAIT,
        )
    };
    usize::try_from(read).unwrap_or(0)
}

/// Whether the page cache holds `file` from `at` to its end. `RWF_NOWAIT` does not wait for missing
/// pages, but orders them from the disk, and that waits while the disk's queue is full. A cached page
/// can order the ones after it too, up to several MiB further, so a look at the read's own is not
/// enough.
#[cfg(target_os = "linux")]
fn rest_is_cached(file: &File, at: u64) -> bool {
    use std::os::fd::AsRawFd;
    use std::sync::LazyLock;

    // The number of `cachestat` on every processor we build for. `libc` lacks it for musl.
    const CACHESTAT: libc::c_long = 451;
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
    let range = [at, size - at];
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
    done == 0 && counts[0] == (size - 1) / *PAGE - at / *PAGE + 1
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
    use std::os::fd::AsRawFd;
    use std::time::{Duration, SystemTime};

    use super::{never_waits, read, rest_is_cached};
    use crate::tools::test_support::Scratch;

    /// A cached page can carry the kernel's mark to read ahead, so a page that is missing anywhere
    /// after it matters.
    #[test]
    fn a_file_is_read_only_while_all_the_rest_of_it_is_cached() {
        let scratch = Scratch::new();
        let path = scratch.path("file");
        let bytes: Vec<u8> = (0..1_000_000_u32).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &bytes).unwrap();
        let file = File::open(&path).unwrap();
        file.sync_all().unwrap();
        assert!(never_waits(&file));
        let mut buffer = [0; 5000];
        if read(&file, &mut buffer, 0) == 0 {
            // A system before Linux 6.5, or a file system without such reads.
            return;
        }
        assert_eq!(buffer, bytes[..5000]);
        assert_eq!(read(&file, &mut buffer, 999_000), 1000);
        assert_eq!(buffer[..1000], bytes[999_000..]);
        assert_eq!(read(&file, &mut buffer, 1_000_000), 0);

        // SAFETY: the call takes no pointer.
        let dropped =
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 900_000, 0, libc::POSIX_FADV_DONTNEED) };
        assert_eq!(dropped, 0);
        assert!(!rest_is_cached(&file, 0), "the end left the cache");
        assert_eq!(read(&file, &mut buffer, 0), 0);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!rest_is_cached(&file, 0), "the read ordered nothing");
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
        assert!(never_waits(&file));
        std::io::Read::read_to_end(&mut &file, &mut Vec::new()).unwrap();
        read(&file, &mut [0; 4], 0);
        assert_eq!(fs::metadata(&path).unwrap().accessed().unwrap(), day);
    }
}
