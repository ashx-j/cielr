//! `write`: a whole file, with missing parent folders created.

use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::open::{self, Made};
use super::{FileDiff, MayChange, Private, ToolContext, ToolOutput, resolve, text_output};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub path: String,
    pub content: String,
}

/// Makes `new` the content of the file at the resolved path `real`, where `path` leads (`open::rewrite`).
/// `old` is what the file held, `None` when nobody read it. The error says what the file holds then.
pub fn replace(path: &Path, real: &Path, old: Option<&[u8]>, new: &[u8]) -> Result<(), String> {
    let (file, made) = open::rewrite(path, real).map_err(|error| error.to_string())?;
    fill(file, made.as_ref(), old, new)
}

/// Makes `new` the content of `file`. It writes over the old bytes, so a disk that is full takes
/// nothing away, and undoes what it did when it fails.
pub fn fill(
    mut file: File,
    made: Option<&Made>,
    old: Option<&[u8]>,
    new: &[u8],
) -> Result<(), String> {
    // Something else may have made the file longer since it was read.
    let written = (file.write_all(new)).and_then(|()| file.set_len(new.len() as u64));
    let Err(error) = written else {
        return Ok(());
    };
    Err(match undo(file, made, old) {
        Ok(state) => format!("{error}. {state}"),
        Err(why) => {
            format!("{error}. The file is damaged, since its old text could not be put back: {why}")
        }
    })
}

/// Removes `file` where it was `made`, or puts its `old` text back. Says which.
pub(super) fn undo(
    mut file: File,
    made: Option<&Made>,
    old: Option<&[u8]>,
) -> io::Result<&'static str> {
    if let Some(made) = made {
        made.remove(&file)?;
        return Ok("No file was made");
    }
    let old = old.ok_or_else(|| io::Error::other("cielR could not read it before"))?;
    file.rewind()?;
    file.write_all(old)?;
    file.set_len(old.len() as u64)?;
    Ok("The file holds its old text")
}

/// Where `path` leads and what the file there holds, `None` when it is missing or can't be read.
/// Makes the folders that `path` leads through and back. `may` is `change`'s.
fn before(
    path: &Path,
    shown: &str,
    may: &MayChange,
    ctx: &ToolContext,
) -> Result<(PathBuf, Option<Vec<u8>>), String> {
    let fail = |error: io::Error| format!("Could not write {shown}: {error}");
    let private = Private::of(ctx);
    let (real, mut old) = private.open(path, shown)?;
    may.permit(&real)?;
    if old.is_err() && path.components().any(|part| part == Component::ParentDir) {
        open::make_way(path, &real).map_err(fail)?;
        // Only now the system finds a file behind `missing/..`.
        let (now, again) = private.open(path, shown)?;
        MayChange::Only(real.clone()).permit(&now)?;
        old = again;
    }
    if old.is_err() && names_folder(path) {
        // The system refuses it, and makes nothing.
        let mut options = File::options();
        let refused = options.write(true).create(true).truncate(false).open(path);
        refused.map_err(fail)?;
    }
    Ok((real, old.and_then(read).ok()))
}

/// Whether `path` can only be a folder, as `~/a.txt/`. `real` gives the file for it.
fn names_folder(path: &Path) -> bool {
    let path = path.as_os_str().as_encoded_bytes();
    match cfg!(windows) {
        true => path.ends_with(b"/") || path.ends_with(br"\"),
        false => path.ends_with(b"/") || path.ends_with(b"/."),
    }
}

pub fn run(args: Args, may: &MayChange, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, &args.path);
    let (real, old) = before(&path, &args.path, may, ctx)?;
    replace(&path, &real, old.as_deref(), args.content.as_bytes())
        .map_err(|error| format!("Could not write {}: {error}", args.path))?;
    let old_text = old.map(|old| {
        String::from_utf8(old)
            .unwrap_or_else(|old| String::from_utf8_lossy(old.as_bytes()).into_owned())
    });
    let mut output = text_output(format!(
        "Successfully wrote {} bytes to {}",
        args.content.len(),
        args.path
    ));
    output.diffs = vec![FileDiff {
        path,
        old_text,
        new_text: args.content,
    }];
    Ok(output)
}

/// All of `file`, which it closes.
pub fn read(mut file: File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    #[cfg(target_os = "linux")]
    use super::fill;
    use super::{before, open, replace, undo};
    use crate::tools::test_support::{Scratch, call, run_test, text};
    use crate::tools::{MayChange, real};

    /// A file that may not grow fails a longer write the way a full disk does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_that_fails_leaves_the_old_text() {
        use std::io::{Read, Seek, Write};
        use std::os::fd::{AsRawFd, FromRawFd};

        for old in [b"a line\n".to_vec(), vec![b'a'; 6000]] {
            // SAFETY: the name ends in a zero byte, and nothing else has the new file.
            let mut file = unsafe {
                std::fs::File::from_raw_fd(libc::memfd_create(
                    c"cielr-test".as_ptr(),
                    libc::MFD_ALLOW_SEALING,
                ))
            };
            file.write_all(&old).unwrap();
            // SAFETY: the call takes no pointer.
            let sealed =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_GROW) };
            assert_eq!(sealed, 0);
            let path = format!("/proc/self/fd/{}", file.as_raw_fd());
            let write = |old: Option<&[u8]>| {
                let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                fill(file, None, old, &[b'b'; 9000]).unwrap_err()
            };
            let error = write(Some(&old));
            assert!(error.ends_with("The file holds its old text"), "{error}");
            let mut now = Vec::new();
            file.rewind().unwrap();
            file.read_to_end(&mut now).unwrap();
            assert_eq!(now, old);

            // It was not there when the tool looked, so it is not the tool's to delete.
            let error = write(None);
            assert!(error.contains("The file is damaged"), "{error}");
        }
    }

    #[test]
    fn a_new_file_that_could_not_be_filled_is_removed_and_no_other_one() {
        let scratch = Scratch::new();
        let (path, moved) = (scratch.path("new"), scratch.path("moved"));
        let half_written = || {
            let (mut file, made) = open::rewrite(&path, &real(&path).unwrap()).unwrap();
            std::io::Write::write_all(&mut file, b"half").unwrap();
            assert!(made.is_some());
            (file, made)
        };
        let (file, made) = half_written();
        assert_eq!(undo(file, made.as_ref(), None).unwrap(), "No file was made");
        assert!(!path.exists());

        let (file, made) = half_written();
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, "another").unwrap();
        undo(file, made.as_ref(), None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"another");
    }

    #[test]
    fn a_file_named_as_a_folder_is_not_written() {
        let scratch = Scratch::new();
        std::fs::write(scratch.path("a.txt"), "before").unwrap();
        for name in ["a.txt/", "new/"] {
            // `Scratch::path` may drop the slash.
            let path = format!("{}/{name}", scratch.0.display());
            let refused = before(
                path.as_ref(),
                name,
                &MayChange::Anything,
                &scratch.context(),
            )
            .unwrap_err();
            let theirs = std::fs::write(&path, "").unwrap_err();
            assert_eq!(refused, format!("Could not write {name}: {theirs}"));
        }
        assert!(!scratch.path("new").exists());
    }

    #[test]
    fn a_file_that_grew_since_it_was_read_holds_only_the_new_text() {
        let scratch = Scratch::new();
        let path = scratch.path("grown");
        for old in [None, Some(&b"a line\n"[..])] {
            std::fs::write(&path, "a line that a formatter made longer\n").unwrap();
            replace(&path, &real(&path).unwrap(), old, b"the new line\n").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"the new line\n");
        }
    }

    #[test]
    fn write_creates_folders_replaces_a_file_and_returns_the_diff() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let path = scratch.path("new/dir/a.txt");

            let out = call(
                "write",
                json!({"path": "new/dir/a.txt", "content": "one\n"}),
                &ctx,
            )
            .await;
            assert!(!out.is_error, "{}", text(&out));
            assert_eq!(text(&out), "Successfully wrote 4 bytes to new/dir/a.txt");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
            let [diff] = &out.diffs[..] else { panic!() };
            assert_eq!((&diff.path, &diff.old_text), (&path, &None));

            let out = call(
                "write",
                json!({"path": "new/dir/a.txt", "content": "two"}),
                &ctx,
            )
            .await;
            assert_eq!(text(&out), "Successfully wrote 3 bytes to new/dir/a.txt");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
            let [diff] = &out.diffs[..] else { panic!() };
            assert_eq!(diff.old_text.as_deref(), Some("one\n"));
            assert_eq!(diff.new_text, "two");
        });
    }
}
