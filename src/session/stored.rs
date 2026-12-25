//! A file that a request sends a part of: a thread's log, or an image next to it.

use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::Path;

/// A file, open to read any part of it from any thread.
#[derive(Debug)]
pub struct StoredFile {
    file: File,
    /// Whether `read_cached` may read it.
    #[cfg(target_os = "linux")]
    never_waits: bool,
}

impl Deref for StoredFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

/// A read that writes the file's access time waits for the disk, up to 585 ms on a busy ext4, also
/// with `RWF_NOWAIT`. Linux leaves that write out only for the owner of the file.
impl From<File> for StoredFile {
    fn from(file: File) -> StoredFile {
        StoredFile {
            #[cfg(target_os = "linux")]
            never_waits: {
                use std::os::fd::AsRawFd;
                // SAFETY: the call takes no pointer.
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, libc::O_NOATIME) == 0 }
            },
            file,
        }
    }
}

impl StoredFile {
    pub fn open(path: &Path) -> io::Result<StoredFile> {
        File::open(path).map(StoredFile::from)
    }

    /// Reads from `at` on what the page cache holds, so it never waits for a disk. Returns how many
    /// bytes, 0 when there are none, when the system or the file system has no such read, and when
    /// the read would write the access time.
    pub fn read_cached(&self, buffer: &mut [u8], at: u64) -> usize {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if !self.never_waits {
                return 0;
            }
            let part = libc::iovec {
                iov_base: buffer.as_mut_ptr().cast(),
                iov_len: buffer.len(),
            };
            let (file, at) = (self.file.as_raw_fd(), at as libc::off_t);
            // SAFETY: `part` describes `buffer`, which outlives the call.
            let read = unsafe { libc::preadv2(file, &part, 1, at, libc::RWF_NOWAIT) };
            usize::try_from(read).unwrap_or(0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (buffer, at);
            0
        }
    }

    /// Fills `buffer` from `at` on. Fails when the file ends before.
    pub fn read_exact_at(&self, buffer: &mut [u8], at: u64) -> io::Result<()> {
        let cut = || io::Error::new(io::ErrorKind::UnexpectedEof, "it was cut short meanwhile");
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::read_exact_at(&self.file, buffer, at).map_err(
            |error| match error.kind() {
                io::ErrorKind::UnexpectedEof => cut(),
                _ => error,
            },
        );
        #[cfg(windows)]
        {
            let (mut buffer, mut at) = (buffer, at);
            while !buffer.is_empty() {
                match std::os::windows::fs::FileExt::seek_read(&self.file, buffer, at) {
                    Ok(0) => return Err(cut()),
                    Ok(read) => {
                        buffer = &mut buffer[read..];
                        at += read as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }
}
