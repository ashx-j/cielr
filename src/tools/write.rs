//! `write`: a whole file, with missing parent folders created.

use std::fmt::Display;
#[cfg(windows)]
use std::fs::Metadata;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{FileDiff, Private, ToolContext, ToolOutput, refuse_special, resolve, text_output};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub path: String,
    pub content: String,
}

/// What a file held before a tool changes it.
pub enum Old<'a> {
    /// There was none.
    Missing,
    Bytes(&'a [u8]),
    /// It cannot be read.
    Unread,
}

/// Makes `new` the content of the file at `path`. It writes over the old bytes, so a disk that is
/// full takes nothing away, and puts them back when it fails. The error says what the file
/// holds then.
pub fn replace(path: &Path, old: &Old<'_>, new: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    let opened = match old {
        // Something else may have made a file meanwhile, or the path is a link to a missing one.
        Old::Missing => match options.clone().create_new(true).open(path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                options.open(path).map(|file| (file, &Old::Unread))
            }
            made => made.map(|file| (file, old)),
        },
        _ => options.open(path).map(|file| (file, old)),
    };
    let (mut file, old) = opened.map_err(|error| error.to_string())?;
    // Something else may have made the file longer since it was read.
    let written = (file.write_all(new)).and_then(|()| file.set_len(new.len() as u64));
    let Err(error) = written else {
        return Ok(());
    };
    let restored = match old {
        Old::Missing => is_at(&file, path)
            .and_then(|is_there| match is_there {
                true => std::fs::remove_file(path),
                false => Ok(()),
            })
            .map(|()| "No file was made"),
        Old::Bytes(old) => file
            .rewind()
            .and_then(|()| file.write_all(old))
            .and_then(|()| file.set_len(old.len() as u64))
            .map(|()| "The file holds its old text"),
        Old::Unread => Err(io::Error::other("cielR could not read it before")),
    };
    Err(match restored {
        Ok(state) => format!("{error}. {state}"),
        Err(why) => {
            format!("{error}. The file is damaged, since its old text could not be put back: {why}")
        }
    })
}

/// Whether `path` still names `file`, and not one that took its place.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    let (open, named) = (file.metadata()?, std::fs::symlink_metadata(path)?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((open.dev(), open.ino()) == (named.dev(), named.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let of = |file: &Metadata| (file.creation_time(), file.last_write_time(), file.len());
        Ok(of(&open) == of(&named))
    }
}

pub fn run(args: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, &args.path);
    let fail = |e: &dyn Display| format!("Could not write {}: {e}", args.path);
    Private::of(ctx).check(&path, &args.path)?;
    refuse_special(&path, &args.path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| fail(&error))?;
    }
    let read = std::fs::read(&path);
    let old = match &read {
        Ok(old) => Old::Bytes(old),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Old::Missing,
        Err(_) => Old::Unread,
    };
    replace(&path, &old, args.content.as_bytes()).map_err(|error| fail(&error))?;
    let old_text = read.ok().map(|old| {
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::{Old, replace};
    use crate::tools::test_support::{Scratch, call, run_test, text};

    /// A file that may not grow fails a longer write the way a full disk does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_that_fails_leaves_the_old_text() {
        use std::io::{Read, Seek, Write};
        use std::os::fd::{AsRawFd, FromRawFd};

        let scratch = Scratch::new();
        let link = scratch.path("link");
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
            let error = replace(path.as_ref(), &Old::Bytes(&old), &[b'b'; 9000]).unwrap_err();
            assert!(error.ends_with("The file holds its old text"), "{error}");
            let mut now = Vec::new();
            file.rewind().unwrap();
            file.read_to_end(&mut now).unwrap();
            assert_eq!(now, old);

            // It was not there when the tool looked, so it is not the tool's to delete.
            std::os::unix::fs::symlink(&path, &link).unwrap();
            let error = replace(&link, &Old::Missing, &[b'b'; 9000]).unwrap_err();
            assert!(error.contains("The file is damaged"), "{error}");
            std::fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn a_file_that_grew_since_it_was_read_holds_only_the_new_text() {
        let scratch = Scratch::new();
        let path = scratch.path("grown");
        for old in [Old::Missing, Old::Bytes(b"a line\n"), Old::Unread] {
            std::fs::write(&path, "a line that a formatter made longer\n").unwrap();
            replace(&path, &old, b"the new line\n").unwrap();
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
