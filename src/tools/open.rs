//! Opens what a check looked at, and follows no link in a resolved path (`private::real`). Linux
//! refuses one while it opens the path (`openat2`), and Windows names the path of the open folder.
//! What a folder holds is reached through the open folder. So a file is made or changed only where
//! the check said.
//!
//! Where neither works, as in a container without `openat2` and `/proc`, the check of the path is all
//! there is.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;

pub use os::{Folder, direct};

use super::private::is_windows_device;

/// What an entry of a folder is.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    File,
    Folder,
    /// A link, whatever it leads to, a pipe or a device.
    Other,
}

impl Kind {
    pub fn is_file(self) -> bool {
        self == Kind::File
    }

    pub fn is_dir(self) -> bool {
        self == Kind::Folder
    }
}

/// What an open folder is for.
#[derive(Clone, Copy)]
pub enum Purpose {
    /// `Folder::entries`, for which the user has to be allowed to list it.
    List,
    /// To open a file in it.
    Reach,
}

/// Where `rewrite` made a file.
pub struct Made {
    folder: Folder,
    name: OsString,
}

impl Made {
    /// Removes `file`, which was made here, unless another one took its place.
    pub fn remove(&self, file: &File) -> io::Result<()> {
        self.folder.remove(&self.name, file)
    }
}

/// Opens the file at the resolved path `real` to read it.
pub fn read(real: &Path) -> io::Result<File> {
    let (folder, name) = split(real)?;
    Folder::at(folder, Purpose::Reach)?.read(name)
}

/// Opens the file at the resolved path `real`, where `path` leads, to write it anew. It keeps what the
/// file holds. It makes a missing file, and its folders as `create_dir_all` does for the ones of
/// `path`. The second value is `None` for a file that was there.
pub fn rewrite(path: &Path, real: &Path) -> io::Result<(File, Option<Made>)> {
    let (folder, name) = split(real)?;
    let open_in = |folder: Folder| {
        let (file, is_new) = folder.rewrite(name)?;
        let name = name.to_owned();
        Ok((file, is_new.then_some(Made { folder, name })))
    };
    let opened = Folder::at(folder, Purpose::Reach).and_then(open_in);
    match opened {
        Err(_) if !missing_folders(path)?.is_empty() => make_folder(folder).and_then(open_in),
        opened => opened,
    }
}

/// Opens the file at the resolved path `real` to change it, and makes nothing.
pub fn change(real: &Path) -> io::Result<File> {
    let (folder, name) = split(real)?;
    Folder::at(folder, Purpose::Reach)?.write(name)
}

/// Makes the folders that `path` leads through on its way to the resolved path `real`, as in
/// `missing/../a.txt`, where `create_dir_all` makes them. Fails for one that is neither in the
/// folder of `real` nor around it, as `missing` in `missing/../folder/a.txt`. Which folders exist
/// does not count, since that can change meanwhile.
pub fn make_way(path: &Path, real: &Path) -> io::Result<()> {
    let (around, _) = split(real)?;
    for folder in missing_folders(path)?.into_iter().rev() {
        let folder = super::real(folder)
            .filter(|folder| folder.starts_with(around) || around.starts_with(folder))
            .ok_or_else(|| {
                let why = "the path goes through a missing folder and back";
                io::Error::new(ErrorKind::NotFound, why)
            })?;
        make_folder(&folder)?;
    }
    Ok(())
}

/// The folders that `create_dir_all` would make for the file `path`, the innermost first. Fails as
/// it does.
fn missing_folders(path: &Path) -> io::Result<Vec<&Path>> {
    let mut missing = Vec::new();
    for folder in path.ancestors().skip(1) {
        match folder.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound || is_windows_device(folder) => {
                missing.push(folder);
            }
            Err(error) => return Err(error),
            Ok(_) if !folder.is_dir() => return Err(os::exists_already()),
            Ok(_) => break,
        }
    }
    Ok(missing)
}

fn split(real: &Path) -> io::Result<(&Path, &OsStr)> {
    real.parent()
        .zip(real.file_name())
        .ok_or_else(|| ErrorKind::IsADirectory.into())
}

/// Opens the folder at the resolved path `real`, and makes it and those around it if they are
/// missing.
fn make_folder(real: &Path) -> io::Result<Folder> {
    match Folder::at(real, Purpose::Reach) {
        Err(error) if error.kind() == ErrorKind::NotFound && real.parent().is_some() => {
            let (around, name) = split(real)?;
            make_folder(around)?.make_folder(name)
        }
        opened => opened,
    }
}

#[cfg(unix)]
mod os {
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Component, Path, PathBuf};

    use libc::{AT_FDCWD, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_NOFOLLOW, O_PATH, O_RDONLY};
    use libc::{O_EXCL, O_NONBLOCK, O_WRONLY, c_int};

    use super::{Kind, Purpose};

    pub struct Folder(File);

    /// Opens the regular file at the absolute `path` when no link stands in `path`, which is then
    /// its resolved path. `None` for anything else.
    pub fn direct(path: &Path) -> Option<(PathBuf, File)> {
        if path.components().any(|part| part == Component::ParentDir) {
            return None;
        }
        // Before it is open, since opening a device can do something.
        path.metadata().ok().filter(|found| found.is_file())?;
        let file = without_links(path, O_RDONLY | O_NONBLOCK)?.ok()?;
        Some((path.to_owned(), file))
    }

    pub fn exists_already() -> io::Error {
        io::Error::from_raw_os_error(libc::EEXIST)
    }

    /// Opens the absolute `path` unless a link stands in it. `None` when the system can't say
    /// whether one does.
    fn without_links(path: &Path, flags: c_int) -> Option<io::Result<File>> {
        let name = match text(path.as_os_str()) {
            Ok(name) => name,
            Err(error) => return Some(Err(error)),
        };
        #[cfg(target_os = "linux")]
        {
            // SAFETY: zeroes ask for nothing.
            let mut how: libc::open_how = unsafe { std::mem::zeroed() };
            how.flags = (flags | O_CLOEXEC) as u64;
            how.resolve = libc::RESOLVE_NO_SYMLINKS;
            let size = size_of_val(&how);
            // SAFETY: `name` and `how` live through the call, which only reads them.
            let opened = opened(|| unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    AT_FDCWD,
                    name.as_ptr(),
                    &raw const how,
                    size,
                ) as RawFd
            });
            // Linux before 5.6 has no such call, and some containers forbid it.
            if !matches!(&opened, Err(error) if is_missing_call(error)) {
                return Some(opened);
            }
        }
        // Without `O_CREAT`, so nothing has changed when it turns out to be elsewhere.
        let file = match open_at(AT_FDCWD, &name, flags) {
            Ok(file) => file,
            Err(error) => return Some(Err(error)),
        };
        let link = format!("/proc/self/fd/{}", file.as_raw_fd());
        let found = Path::new(&link).read_link().ok()?;
        Some(match found == path {
            true => Ok(file),
            false => Err(io::Error::from_raw_os_error(libc::ELOOP)),
        })
    }

    #[cfg(target_os = "linux")]
    fn is_missing_call(error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM))
    }

    fn text(name: &OsStr) -> io::Result<CString> {
        Ok(CString::new(name.as_bytes())?)
    }

    fn open_at(folder: RawFd, name: &CStr, flags: c_int) -> io::Result<File> {
        // SAFETY: `name` ends with a zero and lives through the call.
        opened(|| unsafe { libc::openat(folder, name.as_ptr(), flags | O_CLOEXEC, 0o666) })
    }

    /// The file that `open` gives, asked again when a signal cut it short.
    fn opened(open: impl Fn() -> RawFd) -> io::Result<File> {
        loop {
            match open() {
                -1 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                // SAFETY: the descriptor is new, and nothing else owns it.
                file => return Ok(unsafe { File::from_raw_fd(file) }),
            }
        }
    }

    impl Purpose {
        fn flags(self) -> c_int {
            O_DIRECTORY
                | match self {
                    Purpose::List => O_RDONLY,
                    Purpose::Reach => O_PATH,
                }
        }
    }

    impl Folder {
        /// The folder at the resolved path `real`. Fails when a link stands there.
        pub fn at(real: &Path, purpose: Purpose) -> io::Result<Folder> {
            let flags = purpose.flags();
            let opened = without_links(real, flags)
                .unwrap_or_else(|| open_at(AT_FDCWD, &text(real.as_os_str())?, flags));
            opened.map(Folder)
        }

        fn open(&self, name: &OsStr, flags: c_int) -> io::Result<File> {
            open_at(self.0.as_raw_fd(), &text(name)?, flags | O_NOFOLLOW)
        }

        /// Opens the folder `name` in this one to list it. No link counts as one.
        pub fn folder(&self, name: &OsStr) -> io::Result<Folder> {
            self.open(name, Purpose::List.flags()).map(Folder)
        }

        /// Opens the file `name` in this folder, which may be no link.
        pub fn read(&self, name: &OsStr) -> io::Result<File> {
            self.open_file(name, O_RDONLY)
        }

        /// Opens the file `name` in this folder, which may be no link, to write it.
        pub fn write(&self, name: &OsStr) -> io::Result<File> {
            self.open_file(name, O_WRONLY)
        }

        /// A pipe in the file's place would wait for its other end. This way it opens at once or
        /// fails, and so do its reads and writes. A file has to be waited for only while another
        /// program holds a lease on it. The flag means nothing else for a file, unless a FUSE
        /// program acts on it: a read can then fail with "Resource temporarily unavailable".
        fn open_file(&self, name: &OsStr, flags: c_int) -> io::Result<File> {
            match self.open(name, flags | O_NONBLOCK) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.open(name, flags),
                opened => opened,
            }
        }

        /// Opens the file `name` in this folder, which may be no link, to write it. Makes it if it is
        /// missing, and says whether it did.
        pub fn rewrite(&self, name: &OsStr) -> io::Result<(File, bool)> {
            match self.write(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                opened => return Ok((opened?, false)),
            }
            match self.open(name, O_WRONLY | O_CREAT | O_EXCL) {
                // Something else may have made it meanwhile.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    Ok((self.write(name)?, false))
                }
                made => Ok((made?, true)),
            }
        }

        /// Removes `file` from this folder, where it was made as `name`, unless something else has
        /// that name by now.
        pub fn remove(&self, name: &OsStr, file: &File) -> io::Result<()> {
            let found = match self.open(name, O_PATH) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                found => found?.metadata()?,
            };
            let made = file.metadata()?;
            if (found.dev(), found.ino()) != (made.dev(), made.ino()) {
                return Ok(());
            }
            let name = text(name)?;
            // SAFETY: `name` ends with a zero and lives through the call.
            match unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            }
        }

        /// Opens the folder `name` in this one, and makes it if it is missing.
        pub fn make_folder(&self, name: &OsStr) -> io::Result<Folder> {
            let text = text(name)?;
            // SAFETY: `text` ends with a zero and lives through the call.
            if unsafe { libc::mkdirat(self.0.as_raw_fd(), text.as_ptr(), 0o777) } == -1 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            self.open(name, Purpose::Reach.flags()).map(Folder)
        }

        /// What the folder holds, in no order, but for what can't be read. Call it once.
        pub fn entries(&self) -> io::Result<Vec<(OsString, Kind)>> {
            let listing = self.0.try_clone()?;
            let mut entries = Vec::new();
            // SAFETY: the stream owns the descriptor from `fdopendir` to `closedir`, and an entry
            // is read before the next one is asked for.
            unsafe {
                let stream = libc::fdopendir(listing.as_raw_fd());
                if stream.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let _ = listing.into_raw_fd();
                loop {
                    let entry = libc::readdir(stream);
                    if entry.is_null() {
                        break;
                    }
                    // The entry can be shorter than its type.
                    let name = CStr::from_ptr((&raw const (*entry).d_name).cast());
                    if name == c"." || name == c".." {
                        continue;
                    }
                    if let Some(kind) = self.kind((*entry).d_type, name) {
                        entries.push((OsStr::from_bytes(name.to_bytes()).to_owned(), kind));
                    }
                }
                libc::closedir(stream);
            }
            Ok(entries)
        }

        /// The kind of the entry `name`, which the folder lists as `listed`. Some file systems leave
        /// that open.
        fn kind(&self, listed: u8, name: &CStr) -> Option<Kind> {
            Some(match listed {
                libc::DT_REG => Kind::File,
                libc::DT_DIR => Kind::Folder,
                libc::DT_UNKNOWN => {
                    // SAFETY: zeroes are a valid `stat`, and `name` lives through the call.
                    let mode = unsafe {
                        let mut found: libc::stat = std::mem::zeroed();
                        let (folder, flags) = (self.0.as_raw_fd(), libc::AT_SYMLINK_NOFOLLOW);
                        if libc::fstatat(folder, name.as_ptr(), &mut found, flags) == -1 {
                            return None;
                        }
                        found.st_mode
                    };
                    match mode & libc::S_IFMT {
                        libc::S_IFREG => Kind::File,
                        libc::S_IFDIR => Kind::Folder,
                        _ => Kind::Other,
                    }
                }
                _ => Kind::Other,
            })
        }
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::offset_of;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::ptr::{null, null_mut};
    use std::sync::LazyLock;

    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
        FILE_SYNCHRONOUS_IO_NONALERT, NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS,
        NtCreateFile,
    };
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_CANT_ACCESS_FILE, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES,
        ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
        RtlNtStatusToDosError, STATUS_INVALID_PARAMETER, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FileFullDirectoryInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
        SYNCHRONIZE, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;

    use super::{Kind, Purpose};
    use crate::limits::FOLDER_LISTING_BYTES;
    use crate::tools::file_key;

    pub struct Folder(File);

    /// Opens the regular file at the absolute `path`, with its resolved path. `None` for anything
    /// else, and for a path on no drive, since opening a pipe or a device can do something.
    pub fn direct(path: &Path) -> Option<(PathBuf, File)> {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return None;
        };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return None;
        }
        let file = File::open(path).ok()?;
        file.metadata().ok().filter(|found| found.is_file())?;
        Some((path_of(&file)?, file))
    }

    pub fn exists_already() -> io::Error {
        io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32)
    }

    /// The resolved path of what is open as `file`. `None` on a drive that can't tell.
    fn path_of(file: &File) -> Option<PathBuf> {
        let mut path = vec![0_u16; 512];
        loop {
            let room = path.len() as u32;
            // SAFETY: the handle is open, and Windows writes at most `room` characters. The last
            // argument, 0, asks for a path with a drive letter.
            let length = unsafe {
                GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), room, 0)
            };
            match length {
                0 => return None,
                _ if length < room => {
                    return Some(OsString::from_wide(&path[..length as usize]).into());
                }
                _ => path.resize(length as usize + 1, 0),
            }
        }
    }

    /// Whether 2 resolved paths are the same. That of a share can end with a `\` or not.
    fn is_same(a: &Path, b: &Path) -> bool {
        let [a, b] = [a, b].map(file_key);
        let [a, b] = [&a, &b].map(|path| {
            let parts = path.components();
            parts.filter(|part| *part != Component::RootDir)
        });
        a.eq(b)
    }

    /// Why Windows makes nothing with the name `name`, which it takes for another one: it drops a
    /// space at the end, and before Windows 11 opens a device for `aux`. `NtCreateFile` would make
    /// it, and few programs could open it then.
    fn refusal(name: &OsStr) -> Option<io::Error> {
        let path = Path::new(r"C:\").join(name);
        let taken = std::path::absolute(&path).ok()?;
        if taken == path {
            return None;
        }
        let is_device = taken.as_os_str().as_encoded_bytes().starts_with(br"\\.\");
        // It makes no folder for a device, so this only gives the reason.
        let refused = is_device.then(|| std::fs::create_dir(&path).err());
        let missing = || io::Error::from_raw_os_error(ERROR_PATH_NOT_FOUND as i32);
        Some(refused.flatten().unwrap_or_else(missing))
    }

    /// What tells `file` from every other one: its drive and its number there.
    fn id(file: &File) -> io::Result<(u32, u32, u32)> {
        let mut found = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file is open, and Windows writes only to `found`.
        match unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut found) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok((
                found.dwVolumeSerialNumber,
                found.nFileIndexHigh,
                found.nFileIndexLow,
            )),
        }
    }

    impl Purpose {
        fn access(self) -> u32 {
            match self {
                Purpose::List => FILE_LIST_DIRECTORY,
                Purpose::Reach => 0,
            }
        }
    }

    impl Folder {
        /// The folder at the resolved path `real`. Fails when a link stands there.
        pub fn at(real: &Path, purpose: Purpose) -> io::Result<Folder> {
            let folder = OpenOptions::new()
                .access_mode(purpose.access())
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(real)?;
            let is_there = match path_of(&folder) {
                Some(found) => is_same(&found, real),
                // `real` has no such start when the drive couldn't tell before either.
                None => !real.as_os_str().as_encoded_bytes().starts_with(br"\\?\"),
            };
            match is_there {
                true => Ok(Folder(folder)),
                false => Err(io::Error::from_raw_os_error(ERROR_CANT_ACCESS_FILE as i32)),
            }
        }

        /// Opens the folder `name` in this one to list it. No link counts as one.
        pub fn folder(&self, name: &OsStr) -> io::Result<Folder> {
            let access = Purpose::List.access();
            let (folder, _) = self.open(name, access, FILE_OPEN, FILE_DIRECTORY_FILE)?;
            Ok(Folder(folder))
        }

        /// Opens the file `name` in this folder, which may be no link.
        pub fn read(&self, name: &OsStr) -> io::Result<File> {
            let opened = self.open(name, GENERIC_READ, FILE_OPEN, FILE_NON_DIRECTORY_FILE);
            opened.map(|(file, _)| file)
        }

        /// Opens the file `name` in this folder, which may be no link, to write it.
        pub fn write(&self, name: &OsStr) -> io::Result<File> {
            let opened = self.open(name, GENERIC_WRITE, FILE_OPEN, FILE_NON_DIRECTORY_FILE);
            opened.map(|(file, _)| file)
        }

        /// Opens the file `name` in this folder, which may be no link, to write it. Makes it if it is
        /// missing, and says whether it did.
        pub fn rewrite(&self, name: &OsStr) -> io::Result<(File, bool)> {
            let (file, was_there) = self.make(name, GENERIC_WRITE, FILE_NON_DIRECTORY_FILE)?;
            Ok((file, !was_there))
        }

        /// Removes `file` from this folder, where it was made as `name`, unless something else has
        /// that name by now. It is gone once `file` is closed.
        pub fn remove(&self, name: &OsStr, file: &File) -> io::Result<()> {
            let found = match self.open(name, DELETE, FILE_OPEN, FILE_NON_DIRECTORY_FILE) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                found => found?.0,
            };
            if id(&found)? != id(file)? {
                return Ok(());
            }
            let gone = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: the file is open, and Windows only reads `gone`, of the size given.
            let removed = unsafe {
                SetFileInformationByHandle(
                    found.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const gone).cast(),
                    size_of_val(&gone) as u32,
                )
            };
            match removed {
                0 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            }
        }

        /// Opens the folder `name` in this one, and makes it if it is missing.
        pub fn make_folder(&self, name: &OsStr) -> io::Result<Folder> {
            let access = Purpose::Reach.access();
            let (folder, _) = self.make(name, access, FILE_DIRECTORY_FILE)?;
            Ok(Folder(folder))
        }

        /// `open`, but it makes what is missing.
        fn make(
            &self,
            name: &OsStr,
            access: u32,
            options: NTCREATEFILE_CREATE_OPTIONS,
        ) -> io::Result<(File, bool)> {
            let Some(refused) = refusal(name) else {
                return self.open(name, access, FILE_OPEN_IF, options);
            };
            match self.open(name, access, FILE_OPEN, options) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Err(refused),
                opened => opened,
            }
        }

        /// Opens `name` in this folder, and says whether it was there before.
        fn open(
            &self,
            name: &OsStr,
            access: u32,
            disposition: NTCREATEFILE_CREATE_DISPOSITION,
            options: NTCREATEFILE_CREATE_OPTIONS,
        ) -> io::Result<(File, bool)> {
            let mut name: Vec<u16> = name.encode_wide().collect();
            let bytes = size_of_val(&*name) as u16;
            let name = UNICODE_STRING {
                Length: bytes,
                MaximumLength: bytes,
                Buffer: name.as_mut_ptr(),
            };
            let mut object = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: self.0.as_raw_handle(),
                ObjectName: &raw const name,
                Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                SecurityDescriptor: null(),
                SecurityQualityOfService: null(),
            };
            loop {
                let (mut handle, mut outcome) = (null_mut(), IO_STATUS_BLOCK::default());
                // SAFETY: the folder is open, and everything the call reads or writes lives through
                // it.
                let status = unsafe {
                    NtCreateFile(
                        &mut handle,
                        access | SYNCHRONIZE | FILE_READ_ATTRIBUTES,
                        &raw const object,
                        &mut outcome,
                        null(),
                        FILE_ATTRIBUTE_NORMAL,
                        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                        disposition,
                        options | FILE_SYNCHRONOUS_IO_NONALERT,
                        null(),
                        0,
                    )
                };
                if status >= 0 {
                    // SAFETY: the handle is new, and nothing else owns it.
                    let file = unsafe { File::from_raw_handle(handle) };
                    return Ok((file, outcome.Information == FILE_OPENED));
                }
                // The first Windows 10 can't refuse links. Elsewhere the error has another reason.
                if status == STATUS_INVALID_PARAMETER
                    && object.Attributes & OBJ_DONT_REPARSE != 0
                    && is_first_windows_10()
                {
                    object.Attributes &= !OBJ_DONT_REPARSE;
                    continue;
                }
                // SAFETY: the call takes a number and gives one.
                let code = unsafe { RtlNtStatusToDosError(status) };
                return Err(io::Error::from_raw_os_error(code as i32));
            }
        }

        /// What the folder holds, in no order, but for what can't be read. Call it once.
        pub fn entries(&self) -> io::Result<Vec<(OsString, Kind)>> {
            // Numbers of 8 bytes, since each entry starts at a multiple of 8.
            let mut listing = vec![0_u64; FOLDER_LISTING_BYTES / 8];
            let mut entries = Vec::new();
            loop {
                // SAFETY: the folder is open, and Windows writes at most the bytes of `listing`.
                let filled = unsafe {
                    GetFileInformationByHandleEx(
                        self.0.as_raw_handle(),
                        FileFullDirectoryInfo,
                        listing.as_mut_ptr().cast(),
                        size_of_val(&*listing) as u32,
                    )
                };
                if filled == 0 {
                    let error = io::Error::last_os_error();
                    let ends = [ERROR_NO_MORE_FILES, ERROR_FILE_NOT_FOUND].map(|code| code as i32);
                    let is_end = error
                        .raw_os_error()
                        .is_some_and(|code| ends.contains(&code));
                    return match is_end || !entries.is_empty() {
                        true => Ok(entries),
                        false => Err(error),
                    };
                }
                let mut at = listing.as_ptr().cast::<u8>();
                loop {
                    // SAFETY: Windows wrote an entry at `at`, with its name right after it.
                    let (entry, name) = unsafe {
                        let entry = &*at.cast::<FILE_FULL_DIR_INFO>();
                        let name = at.add(offset_of!(FILE_FULL_DIR_INFO, FileName));
                        let length = entry.FileNameLength as usize / 2;
                        (
                            entry,
                            std::slice::from_raw_parts(name.cast::<u16>(), length),
                        )
                    };
                    let name = OsString::from_wide(name);
                    if name != "." && name != ".." {
                        entries.push((name, kind(entry)));
                    }
                    if entry.NextEntryOffset == 0 {
                        break;
                    }
                    // SAFETY: the next entry starts there, inside of what Windows wrote.
                    at = unsafe { at.add(entry.NextEntryOffset as usize) };
                }
            }
        }
    }

    fn is_first_windows_10() -> bool {
        static IS_FIRST: LazyLock<bool> = LazyLock::new(|| {
            let mut version = OSVERSIONINFOW {
                dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
                ..Default::default()
            };
            // SAFETY: the call writes into `version`, whose size it is told.
            let status = unsafe { RtlGetVersion(&mut version) };
            status >= 0 && version.dwBuildNumber == 10240
        });
        *IS_FIRST
    }

    /// What `IO_STATUS_BLOCK::Information` says of a file that was there.
    const FILE_OPENED: usize = 1;

    fn kind(entry: &FILE_FULL_DIR_INFO) -> Kind {
        // `EaSize` is the tag of a reparse point, and this bit marks those that lead elsewhere, as
        // links do. A file that OneDrive has only in the cloud has another tag.
        const LEADS_ELSEWHERE: u32 = 0x2000_0000;
        let has = |attribute| entry.FileAttributes & attribute != 0;
        if has(FILE_ATTRIBUTE_REPARSE_POINT) && entry.EaSize & LEADS_ELSEWHERE != 0 {
            Kind::Other
        } else if has(FILE_ATTRIBUTE_DIRECTORY) {
            Kind::Folder
        } else {
            Kind::File
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::{Duration, Instant};

    use ignore::overrides::Override;
    use serde_json::json;

    use super::*;
    use crate::tools::test_support::{Scratch, link_folder, write_file};
    use crate::tools::walk::Walk;
    use crate::tools::write::{read as read_all, undo};
    use crate::tools::{CancelSignal, Input, MayChange, Private, change, find, real};

    /// Puts `b` in the place of `a` and back, without a pause, while `calls` runs again and again.
    fn while_swapped(a: &Path, b: &Path, calls: impl FnMut(usize)) {
        while_moved(|| swap(a, b), calls);
    }

    /// Runs `swap`, which says whether it did something, and `calls` again and again. A slow machine
    /// gets more time, until both ran often enough to meet.
    fn while_moved(swap: impl Fn() -> bool + Sync, mut calls: impl FnMut(usize)) {
        let start = Instant::now();
        let time = Duration::from_millis(if cfg!(windows) { 5000 } else { 1500 });
        let [called, swapped] = [const { AtomicUsize::new(0) }; 2];
        // Both sides look at the clock, so a call that fails the test leaves no thread behind.
        let goes_on = || {
            let took = start.elapsed();
            let few = called.load(Relaxed) <= 10 || swapped.load(Relaxed) <= 10;
            took < time || few && took < Duration::from_secs(60)
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while goes_on() {
                    swapped.fetch_add(usize::from(swap()), Relaxed);
                }
            });
            while goes_on() {
                calls(called.fetch_add(1, Relaxed));
                if cfg!(windows) {
                    // It moves no folder with an open file in it, and a fast machine always has one.
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
        let (calls, swaps) = (called.into_inner(), swapped.into_inner());
        assert!(calls > 10 && swaps > 10, "{calls} calls, {swaps} swaps");
    }

    #[cfg(target_os = "linux")]
    fn swap(a: &Path, b: &Path) -> bool {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let [a, b] = [a, b].map(|path| CString::new(path.as_os_str().as_bytes()).unwrap());
        let (here, exchange) = (libc::AT_FDCWD, libc::RENAME_EXCHANGE);
        // SAFETY: both paths live through the call.
        let done = unsafe {
            let (a, b) = (a.as_ptr(), b.as_ptr());
            libc::syscall(libc::SYS_renameat2, here, a, here, b, exchange)
        };
        done == 0
    }

    #[cfg(not(target_os = "linux"))]
    fn swap(a: &Path, b: &Path) -> bool {
        swap_in_steps(a, b)
    }

    /// `a` is away for moments. Windows refuses to rename a folder while a file in it is open, so
    /// each step is tried again.
    fn swap_in_steps(a: &Path, b: &Path) -> bool {
        let aside = a.with_extension("aside");
        let end = Instant::now() + Duration::from_secs(60);
        for (from, to) in [(a, &*aside), (b, a), (a, b), (&*aside, a)] {
            while let Err(error) = fs::rename(from, to) {
                // A write made the folder again while it was away.
                let _ = fs::remove_dir_all(to);
                assert!(Instant::now() < end, "{}: {error}", from.display());
                std::thread::yield_now();
            }
        }
        true
    }

    /// A folder that a link to a private one takes the place of. Nothing private is ever read.
    fn reads_stay_out_of_private_folders() {
        let scratch = Scratch::new();
        let project = scratch.path("project");
        let folders = [project.join("folder"), scratch.path("private")];
        for (folder, text) in folders.iter().zip(["project", "private"]) {
            fs::create_dir_all(folder.join("inner")).unwrap();
            write_file(&folder.join("a.txt"), text);
            write_file(&folder.join("inner/b.txt"), text);
        }
        write_file(&folders[1].join("name.txt"), "private");
        let link = scratch.path("link");
        link_folder(&folders[1], &link);
        let private = || Private::only(folders[1].clone());
        let (mut opened, mut refused, mut walked) = (0, 0, 0);
        let check = |file| assert_eq!(read_all(file).unwrap(), b"project");
        while_swapped(&folders[0], &link, |_| {
            match private().open(&folders[0].join("a.txt"), "a.txt") {
                Ok((_, Ok(file))) => {
                    check(file);
                    opened += 1;
                }
                _ => refused += 1,
            }
            let root = real(&project).unwrap();
            let mut walk = Walk::all(&project, &root, private(), Override::empty());
            while let Some(entry) = walk.next() {
                assert_ne!(entry.name, "name.txt");
                if entry.kind.is_file()
                    && let Ok(file) = walk.open_file(&entry)
                {
                    check(file);
                    walked += 1;
                }
            }
        });
        assert!(
            opened > 0 && refused > 0 && walked > 0,
            "{opened} opened, {refused} refused, {walked} walked"
        );
    }

    /// A folder that a link to `outside` takes the place of. Nothing is made, emptied or written
    /// there.
    fn changes_stay_where_they_were_approved(outside: &str) {
        let scratch = Scratch::new();
        let ctx = scratch.context();
        let folder = scratch.path("project/folder");
        let outside = scratch.path(outside);
        for folder in [&folder, &outside] {
            fs::create_dir_all(folder).unwrap();
            write_file(&folder.join("a.txt"), "before");
        }
        let link = scratch.path("link");
        link_folder(&outside, &link);
        let real_folder = real(&folder).unwrap();
        let (mut changed, mut failed) = (0, 0);
        let turn = AtomicUsize::new(0);
        // A write makes a folder that is away again, but not where the link leads.
        let swap = || match turn.fetch_add(1, Relaxed) % 2 {
            0 => swap(&folder, &link),
            _ => swap_in_steps(&folder, &link),
        };
        while_moved(swap, |call| {
            let writes = [
                "a.txt".to_owned(),
                format!("way{call}/../a.txt"),
                format!("new{call}.txt"),
                format!("new{call}/a/b.txt"),
            ];
            let writes = writes.map(|name| ("write", name, json!({"content": "after"})));
            let edits = json!({"edits": [{"oldText": "before", "newText": "after"}]});
            let edit = ("edit", "a.txt".to_owned(), edits);
            for (tool, name, mut arguments) in writes.into_iter().chain([edit]) {
                arguments["path"] = folder.join(&name).to_str().into();
                let input = Input::parse(find(tool), &arguments.to_string());
                let target = real_folder.join(name.rsplit("../").next().unwrap());
                let output = change(
                    input,
                    &MayChange::Only(target),
                    &ctx,
                    &CancelSignal::default(),
                );
                match output.is_error {
                    true => failed += 1,
                    false => changed += 1,
                }
            }
        });
        assert!(
            changed > 0 && failed > 0,
            "{changed} changed, {failed} failed"
        );
        let names: Vec<_> = (fs::read_dir(&outside).unwrap())
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["a.txt"]);
        assert_eq!(fs::read_to_string(outside.join("a.txt")).unwrap(), "before");
    }

    /// The same for writes that fail half way: what they undo is what they did.
    fn failed_writes_are_undone_where_they_were_approved() {
        let scratch = Scratch::new();
        let folder = scratch.path("project/folder");
        let outside = scratch.path("outside");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir(&outside).unwrap();
        write_file(&folder.join("old.txt"), "before");
        // Another text, so an undone write shows here too.
        for name in ["old.txt", "new.txt"] {
            write_file(&outside.join(name), "outside");
        }
        let link = scratch.path("link");
        link_folder(&outside, &link);
        let real_folder = real(&folder).unwrap();
        let (mut undone, mut failed) = ([0, 0], 0);
        while_swapped(&folder, &link, |call| {
            let name = ["old.txt", "new.txt"][call % 2];
            let Ok((mut file, made)) = rewrite(&folder.join(name), &real_folder.join(name)) else {
                failed += 1;
                return;
            };
            std::io::Write::write_all(&mut file, b"aft").unwrap();
            let old = made.is_none().then_some(&b"before"[..]);
            match undo(file, made.as_ref(), old) {
                Ok(_) => undone[call % 2] += 1,
                // The swap on Windows may be removing the folder.
                Err(_) if cfg!(windows) => {}
                Err(error) => panic!("{error}"),
            }
        });
        assert!(
            undone.iter().all(|&undone| undone > 0) && failed > 0,
            "{undone:?} undone, {failed} failed"
        );
        for name in ["old.txt", "new.txt"] {
            assert_eq!(fs::read_to_string(outside.join(name)).unwrap(), "outside");
        }
        let project = [&folder, &link]
            .into_iter()
            .find(|at| at.read_link().is_err());
        assert!(!project.unwrap().join("new.txt").exists());
    }

    #[test]
    fn a_link_swapped_in_leads_no_read_to_a_private_file() {
        reads_stay_out_of_private_folders();
    }

    #[test]
    fn a_link_swapped_in_leads_no_change_elsewhere() {
        changes_stay_where_they_were_approved("outside");
    }

    #[test]
    fn a_link_swapped_in_leads_no_change_to_another_folder_of_the_project() {
        changes_stay_where_they_were_approved("project/other");
    }

    #[test]
    fn a_link_swapped_in_leads_no_undone_write_elsewhere() {
        failed_writes_are_undone_where_they_were_approved();
    }

    /// A folder that is away for moments. An `edit` that read its file before has nowhere to write.
    #[test]
    fn an_edit_makes_nothing_when_its_folder_is_moved_away() {
        let scratch = Scratch::new();
        let ctx = scratch.context();
        let folder = scratch.path("project/folder");
        let aside = scratch.path("aside");
        fs::create_dir_all(&folder).unwrap();
        // A long text takes a while between its read and its save.
        write_file(
            &folder.join("a.txt"),
            "x".to_owned() + &"line\n".repeat(100_000),
        );
        let made_again = AtomicUsize::new(0);
        let move_away = || {
            // Windows refuses while the file is open.
            if fs::rename(&folder, &aside).is_err() {
                return false;
            }
            // Longer than an edit takes, so one that began before ends in here.
            std::thread::sleep(Duration::from_millis(10));
            if folder.exists() {
                made_again.fetch_add(1, Relaxed);
            }
            while fs::rename(&aside, &folder).is_err() {
                let _ = fs::remove_dir_all(&folder);
            }
            std::thread::sleep(Duration::from_millis(2));
            true
        };
        let (mut changed, mut failed) = (0, 0);
        while_moved(move_away, |_| {
            let edits = json!([{"oldText": "x", "newText": "x "}]);
            let arguments = json!({"path": folder.join("a.txt").to_str(), "edits": edits});
            let input = Input::parse(find("edit"), &arguments.to_string());
            match change(input, &MayChange::Anything, &ctx, &CancelSignal::default()).is_error {
                true => failed += 1,
                false => changed += 1,
            }
        });
        assert!(
            changed > 0 && failed > 0,
            "{changed} changed, {failed} failed"
        );
        assert_eq!(made_again.into_inner(), 0);
    }

    #[test]
    fn a_file_or_folder_that_is_gone_is_not_made_to_change_it() {
        let scratch = Scratch::new();
        let folder = scratch.0.canonicalize().unwrap();
        for name in ["a.txt", "folder/a.txt"] {
            let gone = super::change(&folder.join(name)).unwrap_err();
            assert_eq!(gone.kind(), ErrorKind::NotFound, "{name}");
        }
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    }

    /// A pipe that took a file's place after the check. Nobody has its other end.
    #[cfg(unix)]
    #[test]
    fn a_pipe_holds_no_thread() {
        let scratch = Scratch::new();
        let pipe = scratch.0.canonicalize().unwrap().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (done, opened) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            done.send(read(&pipe).and_then(read_all)).unwrap();
            done.send(super::change(&pipe).map(|_| Vec::new())).unwrap();
        });
        let next = || opened.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(next().unwrap(), b"");
        assert!(next().is_err());
    }

    /// As in a container that knows no `openat2`.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_swapped_link_leads_nowhere_without_openat2() {
        use libc::{BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W};
        let step = |code: u32, k: u32, jf: u8| libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf,
            k,
        };
        let mut steps = [
            // The number of the system call.
            step(BPF_LD | BPF_W | BPF_ABS, 0, 0),
            step(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_openat2 as u32, 1),
            step(
                BPF_RET | BPF_K,
                libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
                0,
            ),
            step(BPF_RET | BPF_K, libc::SECCOMP_RET_ALLOW, 0),
        ];
        let filter = libc::sock_fprog {
            len: steps.len() as u16,
            filter: steps.as_mut_ptr(),
        };
        // SAFETY: the filter lives through the calls, and holds for this thread and those it starts.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            let mode = libc::SECCOMP_MODE_FILTER;
            assert_eq!(
                libc::prctl(libc::PR_SET_SECCOMP, mode, &raw const filter),
                0
            );
        }
        reads_stay_out_of_private_folders();
        changes_stay_where_they_were_approved("outside");
        failed_writes_are_undone_where_they_were_approved();
    }

    /// What a write leaves and says is what `create_dir_all` and then `fs::write` do.
    #[test]
    fn a_file_is_made_and_refused_as_std_does() {
        let scratches = [Scratch::new(), Scratch::new()];
        for scratch in &scratches {
            fs::create_dir_all(scratch.path("folder")).unwrap();
            fs::create_dir(scratch.path("gone")).unwrap();
            write_file(&scratch.path("file"), "a longer text");
            link_folder(&scratch.path("folder"), &scratch.path("link"));
            link_folder(&scratch.path("gone"), &scratch.path("nowhere"));
            fs::remove_dir(scratch.path("gone")).unwrap();
        }
        let write = |path: &Path| {
            let (mut file, _) = rewrite(path, &real(path).unwrap())?;
            std::io::Write::write_all(&mut file, b"text")?;
            file.set_len(4)
        };
        let write_with_std = |path: &Path| {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, "text")
        };
        for name in [
            "file",
            "new",
            "folder/new",
            "link/other",
            "link/a/b/new",
            "a/b/new",
            "file/new",
            "file/a/new",
            "nowhere/new",
            "nowhere/a/new",
            "folder",
        ] {
            let path: PathBuf = Path::new(name).components().collect();
            let ours = write(&scratches[0].0.join(&path)).map_err(|error| error.to_string());
            let theirs = write_with_std(&scratches[1].0.join(&path));
            assert_eq!(ours, theirs.map_err(|error| error.to_string()), "{name}");
        }
        assert_eq!(holds(&scratches[0]), holds(&scratches[1]));
    }

    /// Windows takes such a name for another one, and `NtCreateFile` would make it as it is.
    /// Windows 11 makes `aux`.
    #[cfg(windows)]
    #[test]
    fn a_folder_with_a_name_that_windows_changes_is_not_made() {
        for name in [
            "a /new",
            "a../new",
            "a./new",
            "a /b/new",
            "aux/new",
            "con/b/new",
            "nul/new",
        ] {
            let scratches = [Scratch::new(), Scratch::new()];
            let [ours, theirs] = [0, 1].map(|at: usize| scratches[at].0.join(name));
            let ours = rewrite(&ours, &real(&ours).unwrap()).map(drop);
            let folders = fs::create_dir_all(theirs.parent().unwrap());
            let theirs = folders.and_then(|()| fs::write(&theirs, ""));
            let is_made = theirs.is_ok();
            let [ours, theirs] = [ours, theirs].map(|made| made.map_err(|why| why.to_string()));
            assert_eq!(ours, theirs, "{name}");
            let holds = fs::read_dir(&scratches[0].0).unwrap().count();
            assert_eq!(holds, usize::from(is_made), "{name}");
        }
    }

    /// `create_dir_all` would make the first folder, which is outside of the one the call is for.
    #[cfg(unix)]
    #[test]
    fn a_way_through_a_missing_folder_outside_fails_with_its_reason() {
        let scratch = Scratch::new();
        fs::create_dir(scratch.path("folder")).unwrap();
        write_file(&scratch.path("folder/a.txt"), "before");
        let ctx = scratch.context();
        for name in ["missing/../folder/a.txt", "missing/../missing2/new"] {
            let arguments = json!({"path": name, "content": "after"});
            let input = Input::parse(find("write"), &arguments.to_string());
            let output = change(input, &MayChange::Anything, &ctx, &CancelSignal::default());
            let why = "the path goes through a missing folder and back";
            let text = crate::tools::test_support::text(&output);
            assert_eq!(text, format!("Could not write {name}: {why}"));
            for folder in ["missing", "missing2"] {
                assert!(!scratch.path(folder).exists(), "{name}: {folder}");
            }
        }
        let kept = fs::read_to_string(scratch.path("folder/a.txt")).unwrap();
        assert_eq!(kept, "before");
    }

    /// Every path in `scratch` with its text.
    fn holds(scratch: &Scratch) -> Vec<(PathBuf, Option<String>)> {
        let mut paths: Vec<_> = (ignore::WalkBuilder::new(&scratch.0).hidden(false).build())
            .map(|entry| {
                let path = entry.unwrap().into_path();
                let text = fs::read_to_string(&path).ok();
                (path.strip_prefix(&scratch.0).unwrap().to_owned(), text)
            })
            .collect();
        paths.sort();
        paths
    }

    /// The system walks each part of a path, so `file/../other` is no way to `other` on Linux, and
    /// `missing/../other` is one once `missing` was made. Windows drops both parts first.
    #[test]
    fn a_write_through_a_folder_and_back_does_what_std_does() {
        let scratches = [Scratch::new(), Scratch::new()];
        for scratch in &scratches {
            fs::create_dir_all(scratch.path("folder/inner")).unwrap();
            for name in ["file", "other", "folder/other"] {
                write_file(&scratch.path(name), "before");
            }
            link_folder(&scratch.path("folder/inner"), &scratch.path("link"));
        }
        let ctx = scratches[0].context();
        for name in [
            "file/../other",
            "file/../new",
            "missing/../other",
            "missing2/../new2",
            "a/b/../../other",
            "x/y/way/../new",
            "folder/../other",
            "link/../other",
            "link/../new",
            "link/missing/../../new3",
            "file/a/../../other",
        ] {
            let arguments = json!({"path": name, "content": name});
            let input = Input::parse(find("write"), &arguments.to_string());
            let output = change(input, &MayChange::Anything, &ctx, &CancelSignal::default());
            let ours = match output.is_error {
                true => {
                    let text = crate::tools::test_support::text(&output).to_owned();
                    let start = format!("Could not write {name}: ");
                    Err(text.strip_prefix(&start).unwrap_or(&text).to_owned())
                }
                false => Ok(output.diffs[0].old_text.clone()),
            };
            let path = scratches[1].0.join(name);
            let theirs = fs::create_dir_all(path.parent().unwrap()).and_then(|()| {
                let old = fs::read_to_string(&path).ok();
                fs::write(&path, name).map(|()| old)
            });
            assert_eq!(ours, theirs.map_err(|error| error.to_string()), "{name}");
            assert_eq!(holds(&scratches[0]), holds(&scratches[1]), "{name}");
        }
    }
}
