//! A folder as `walk` reads it. On Linux it stays open, and what it holds is opened from there: Linux
//! then looks up 1 name and not the whole path again, and musl's `open` and `opendir` would each
//! make a second system call.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// What an entry is, without following a symlink.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Folder,
    File,
    /// A symlink or a special file.
    Other,
}

pub struct Folder {
    pub path: PathBuf,
    /// `None` for a folder deep in the walk, so that 1 walk holds few descriptors.
    #[cfg(target_os = "linux")]
    handle: Option<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    use super::*;
    use crate::limits::WALK_OPEN_FOLDERS;

    /// Room for the entries of 1 system call.
    const LISTING_BYTES: usize = 8 * 1024;
    /// Where the length of an entry, its type and its name start in `struct linux_dirent64`.
    const LENGTH_AT: usize = 16;
    const TYPE_AT: usize = 18;
    const NAME_AT: usize = 19;

    impl Folder {
        /// Opens the folder at `path`, which `parent` holds unless it is where the walk starts, and
        /// lists it. `depth` is how many folders the walk is in.
        pub fn read(
            parent: Option<&Folder>,
            path: PathBuf,
            depth: usize,
        ) -> io::Result<(Folder, Vec<(OsString, Kind)>)> {
            let handle = open(parent, &path, path.file_name(), libc::O_DIRECTORY)?;
            let entries = list(&handle);
            let handle = (depth < WALK_OPEN_FOLDERS).then_some(handle);
            Ok((Folder { path, handle }, entries))
        }

        /// Opens the file `name` in this folder, which is the one at `path`.
        pub fn open(&self, name: &OsStr, path: &Path) -> io::Result<File> {
            open(Some(self), path, Some(name), 0).map(File::from)
        }
    }

    /// Opens `path`, by its `name` in `folder` where that is open. A path that is too long for Linux
    /// fails there too, so what a walk finds does not depend on its depth.
    fn open(
        folder: Option<&Folder>,
        path: &Path,
        name: Option<&OsStr>,
        flags: libc::c_int,
    ) -> io::Result<OwnedFd> {
        let handle = folder.and_then(|folder| folder.handle.as_ref());
        let (at, from) = match (handle, name) {
            (Some(handle), Some(name)) if path.as_os_str().len() < libc::PATH_MAX as usize => {
                (handle.as_raw_fd(), name)
            }
            _ => (libc::AT_FDCWD, path.as_os_str()),
        };
        let from = CString::new(from.as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | flags;
        loop {
            // SAFETY: `from` ends with a NUL, and nothing else owns the new descriptor.
            unsafe {
                let opened = libc::openat(at, from.as_ptr(), flags);
                if opened >= 0 {
                    return Ok(OwnedFd::from_raw_fd(opened));
                }
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// The entries that can be read.
    fn list(folder: &OwnedFd) -> Vec<(OsString, Kind)> {
        let mut entries = Vec::new();
        let mut buffer = vec![0; LISTING_BYTES];
        loop {
            // SAFETY: Linux writes at most `buffer.len()` bytes to `buffer`.
            let read = unsafe {
                let (at, len) = (buffer.as_mut_ptr(), buffer.len());
                libc::syscall(libc::SYS_getdents64, folder.as_raw_fd(), at, len)
            };
            let Some(mut rest) = usize::try_from(read)
                .ok()
                .and_then(|read| buffer.get(..read))
            else {
                return entries;
            };
            if rest.is_empty() {
                return entries;
            }
            while !rest.is_empty() {
                let length = u16::from_ne_bytes([rest[LENGTH_AT], rest[LENGTH_AT + 1]]);
                let (entry, after) = rest.split_at(length.into());
                rest = after;
                let name = &entry[NAME_AT..];
                let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
                if name == b"." || name == b".." {
                    continue;
                }
                let kind = match entry[TYPE_AT] {
                    libc::DT_DIR => Kind::Folder,
                    libc::DT_REG => Kind::File,
                    libc::DT_UNKNOWN => match kind_of(folder, name) {
                        Some(kind) => kind,
                        None => continue,
                    },
                    _ => Kind::Other,
                };
                entries.push((OsString::from_vec(name.to_vec()), kind));
            }
        }
    }

    /// For a file system that does not say what an entry is.
    fn kind_of(folder: &OwnedFd, name: &[u8]) -> Option<Kind> {
        let name = CString::new(name).ok()?;
        // SAFETY: all zeroes is a valid `stat`, which `fstatat` fills.
        let mode = unsafe {
            let mut found: libc::stat = std::mem::zeroed();
            let flags = libc::AT_SYMLINK_NOFOLLOW;
            let failed = libc::fstatat(folder.as_raw_fd(), name.as_ptr(), &mut found, flags) != 0;
            (!failed).then_some(found.st_mode)?
        };
        Some(match mode & libc::S_IFMT {
            libc::S_IFDIR => Kind::Folder,
            libc::S_IFREG => Kind::File,
            _ => Kind::Other,
        })
    }
}

#[cfg(not(target_os = "linux"))]
impl Folder {
    /// Lists the folder at `path`.
    pub fn read(
        _parent: Option<&Folder>,
        path: PathBuf,
        _depth: usize,
    ) -> io::Result<(Folder, Vec<(OsString, Kind)>)> {
        let entries = std::fs::read_dir(&path)?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let kind = entry.file_type().ok()?;
                let kind = match (kind.is_dir(), kind.is_file()) {
                    (true, _) => Kind::Folder,
                    (_, true) => Kind::File,
                    _ => Kind::Other,
                };
                Some((entry.file_name(), kind))
            })
            .collect();
        Ok((Folder { path }, entries))
    }

    /// Opens the file at `path` in this folder.
    pub fn open(&self, _name: &OsStr, path: &Path) -> io::Result<File> {
        File::open(path)
    }
}
