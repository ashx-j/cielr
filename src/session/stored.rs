//! A file that a request sends a part of: a thread's log, or an image next to it.

use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::Path;

use crate::cached;

/// A file, open to read any part of it from any thread.
#[derive(Debug)]
pub struct StoredFile {
    file: File,
    /// Whether `cached::read` may read it.
    never_waits: bool,
}

impl Deref for StoredFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl From<File> for StoredFile {
    fn from(file: File) -> StoredFile {
        StoredFile {
            never_waits: cached::never_waits(&file),
            file,
        }
    }
}

impl StoredFile {
    pub fn open(path: &Path) -> io::Result<StoredFile> {
        File::open(path).map(StoredFile::from)
    }

    /// Reads from `at` on without ever waiting for a disk, and returns how many bytes. 0 leaves it
    /// to the blocking pool.
    pub fn read_cached(&self, buffer: &mut [u8], at: u64) -> usize {
        match self.never_waits {
            true => cached::read(&self.file, buffer, at),
            false => 0,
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
