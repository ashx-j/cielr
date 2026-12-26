//! `write`: a whole file, with missing parent folders created.

use std::fmt::Display;
use std::fs::File;
#[cfg(windows)]
use std::fs::Metadata;
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{FileDiff, Private, ToolContext, ToolOutput, is_approved, open, resolve, text_output};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub path: String,
    pub content: String,
}

/// Makes `new` the content of the file at the resolved path `real`, where `path` leads (`open::rewrite`).
/// `old` is what the file held, `None` when nobody read it. The error says what the file holds then.
pub fn replace(path: &Path, real: &Path, old: Option<&[u8]>, new: &[u8]) -> Result<(), String> {
    let (file, is_new) = open::rewrite(path, real).map_err(|error| error.to_string())?;
    fill(file, is_new.then_some(real), old, new)
}

/// Makes `new` the content of `file`, which `replace` made at `made_at` if it was not there. It writes
/// over the old bytes, so a disk that is full takes nothing away, and puts them back when it fails.
fn fill(
    mut file: File,
    made_at: Option<&Path>,
    old: Option<&[u8]>,
    new: &[u8],
) -> Result<(), String> {
    // Something else may have made the file longer since it was read.
    let written = (file.write_all(new)).and_then(|()| file.set_len(new.len() as u64));
    let Err(error) = written else {
        return Ok(());
    };
    let restored = match (made_at, old) {
        (Some(path), _) => is_at(&file, path)
            .and_then(|is_there| match is_there {
                true => std::fs::remove_file(path),
                false => Ok(()),
            })
            .map(|()| "No file was made"),
        (None, Some(old)) => file
            .rewind()
            .and_then(|()| file.write_all(old))
            .and_then(|()| file.set_len(old.len() as u64))
            .map(|()| "The file holds its old text"),
        (None, None) => Err(io::Error::other("cielR could not read it before")),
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

pub fn run(args: Args, target: Option<&Path>, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, &args.path);
    let (real, old) = Private::of(ctx).open(&path, &args.path)?;
    is_approved(&real, target)?;
    let old = old.and_then(read).ok();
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
    output.diff = Some(FileDiff {
        path,
        old_text,
        new_text: args.content,
    });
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
    use super::replace;
    use crate::tools::real;
    use crate::tools::test_support::{Scratch, call, run_test, text};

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
            let diff = out.diff.unwrap();
            assert_eq!((diff.path, diff.old_text), (path.clone(), None));

            let out = call(
                "write",
                json!({"path": "new/dir/a.txt", "content": "two"}),
                &ctx,
            )
            .await;
            assert_eq!(text(&out), "Successfully wrote 3 bytes to new/dir/a.txt");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
            let diff = out.diff.unwrap();
            assert_eq!(diff.old_text.as_deref(), Some("one\n"));
            assert_eq!(diff.new_text, "two");
        });
    }
}
