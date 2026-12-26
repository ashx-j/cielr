//! Files of a project that cielR reads on its own: ignore files, and git's own to find a repository.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf, Prefix};

use crate::limits::SYMLINK_HOPS;

/// What `file` holds. `None` when it is no regular file, or one of more than `most` bytes.
pub fn read_file(file: &Path, most: usize) -> Option<Vec<u8>> {
    let file = open(file).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > most as u64 {
        return None;
    }
    let mut text = Vec::with_capacity(metadata.len() as usize + 1);
    // It can grow after the look at its size.
    file.take(most as u64 + 1).read_to_end(&mut text).ok()?;
    (text.len() <= most).then_some(text)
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

/// Looks for `path`, which a project or a file of git in `folder` names, and at each link on the way to
/// it. Fails when nothing is there, and when the path or a link does not pass `may_follow`. The folders
/// above `folder` are the user's, so their links count as they are. Only Windows needs it. Elsewhere it
/// looks at nothing and never fails.
pub fn check_links(path: &Path, folder: &Path) -> io::Result<()> {
    if cfg!(not(windows)) {
        return Ok(());
    }
    let refused = || io::Error::other("it leads to another network share or a device");
    if !may_follow(path, folder) {
        return Err(refused());
    }
    // This applies each `..` before any link, as Windows does.
    let mut path = std::path::absolute(path)?;
    for _ in 0..=SYMLINK_HOPS {
        if !may_follow(&path, folder) {
            return Err(refused());
        }
        match first_link(&path, folder)? {
            Some(target) => path = std::path::absolute(target)?,
            None => return Ok(()),
        }
    }
    Err(io::Error::other("it goes through too many links"))
}

/// Where `path` leads by the first link on it, if there is one. Fails when nothing is there.
fn first_link(path: &Path, folder: &Path) -> io::Result<Option<PathBuf>> {
    let mut at = PathBuf::new();
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        at.push(part);
        let is_name = matches!(part, Component::Normal(_));
        if is_name && !folder.starts_with(&at) && at.symlink_metadata()?.is_symlink() {
            let target = match at.read_link() {
                // Rust does not know this kind of link, such as one of WSL. None of them names a share.
                Err(error) if error.raw_os_error().is_none() => continue,
                target => target?,
            };
            at.pop();
            return Ok(Some(at.join(target).join(parts.as_path())));
        }
    }
    Ok(None)
}

/// Whether cielR follows `path`, which a file of git or a link in `folder` names: when it is relative,
/// starts at a drive or lies on the network share that `folder` is on. Other paths of Windows name
/// another share or a device. Elsewhere it is always so.
pub fn may_follow(path: &Path, folder: &Path) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => {
            let is_drive = match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => true,
                // A drive without a letter.
                Prefix::Verbatim(name) => name.to_string_lossy().starts_with("Volume{"),
                _ => false,
            };
            is_drive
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
            // `//?/UNC/host/share`, where `?` is no server.
            Prefix::UNC(server, _) if server == "?" => None,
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
        let read = std::thread::spawn(move || read_file(&path, 1));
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
            (r"\\?\Volume{0a1b}\main\.git", true, true),
            (r"\\Host\Work\main\.git", true, false),
            ("//host/work/main/.git", true, false),
            (r"\\?\UNC\HOST\work\main\.git", true, false),
            ("//Host/Other/main/.git", false, false),
            ("//Host2/Work/main/.git", false, false),
            ("//Host@8080/Work/main/.git", false, false),
            (r"\\?\UNC\Host2\Work\main\.git", false, false),
            ("//?/UNC/Host/Work/main/.git", false, false),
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
            for device in [r"\\.\UNC\Host\Work", "//?/UNC/Host/Work"] {
                assert_eq!(follows(device), on_drive, "{path} {device}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_link_is_followed_to_a_drive_and_to_the_share_of_the_project() {
        use crate::tools::test_support::{link_folder, make_link, over_network};

        let scratch = Scratch::new();
        for folder in ["project/plain", "main"] {
            std::fs::create_dir_all(scratch.path(folder)).unwrap();
        }
        for file in ["project/plain/file", "main/file"] {
            std::fs::write(scratch.path(file), "a").unwrap();
        }
        let project = scratch.path("project");
        let main = scratch.path("main");
        link_folder(&main, &project.join("junction"));
        std::fs::write(project.join("which"), "inside").unwrap();
        std::fs::write(scratch.path("which"), "outside").unwrap();
        let share = over_network(&main.join("file"));
        let above = r"..\".repeat(20) + &share.to_str().unwrap()[2..];
        for (link, target) in [
            ("file", main.join("file")),
            ("relative", r"..\main\file".into()),
            ("folder", main.clone()),
            ("share", over_network(&main)),
            ("share-file", over_network(&main.join("file"))),
            ("second", r"folder\..\share-file".into()),
            ("circle", "circle".into()),
            ("nowhere", main.join("missing")),
            ("which-of-2", r"folder\..\which".into()),
            ("above", above.into()),
        ] {
            if !make_link(&target, &project.join(link)) {
                return;
            }
        }
        let outcome = |path: PathBuf, project: &Path| match check_links(&path, project) {
            Ok(()) => "followed",
            Err(error) if error.kind() == io::ErrorKind::NotFound => "missing",
            Err(_) => "refused",
        };
        for (path, expected, on_share) in [
            ("plain/file", "followed", "followed"),
            ("junction/file", "followed", "followed"),
            ("file", "followed", "followed"),
            ("relative", "followed", "followed"),
            ("folder/file", "followed", "followed"),
            ("share", "refused", "followed"),
            ("share/file", "refused", "followed"),
            // Windows leaves out `share/..` before it looks at a link.
            ("share/../plain/file", "followed", "followed"),
            ("share-file", "refused", "followed"),
            ("second", "refused", "followed"),
            ("circle", "refused", "refused"),
            ("nowhere", "missing", "missing"),
            ("plain/missing/file", "missing", "missing"),
            ("which-of-2", "followed", "followed"),
            ("above", "missing", "missing"),
        ] {
            assert_eq!(outcome(project.join(path), &project), expected, "{path}");
            // Only an administrator reaches a drive by its share.
            let shared = over_network(&project);
            if shared.exists() {
                assert_eq!(outcome(shared.join(path), &shared), on_share, "{path}");
            }
        }
        // Windows opens the same file. Over the network it may follow no link at all.
        let read = |folder: &Path, name: &str| std::fs::read_to_string(folder.join(name));
        assert_eq!(read(&project, "which-of-2").unwrap(), "inside");
        assert!(read(&project, "above").is_err());
        let shared = over_network(&project);
        let which = read(&shared, "which-of-2");
        println!("over the network: {which:?}");
        assert!(which.is_err() || which.unwrap() == "inside");
        assert!(read(&shared, "above").is_err());
    }
}
