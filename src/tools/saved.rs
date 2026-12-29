//! The files in a thread's output folder that hold a result too long for the model.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::truncate::{format_size, head};
use crate::limits::{TOOL_RESULT_MAX_BYTES, TOOL_RESULT_MAX_LINES};
use crate::session;
use crate::tasks;

/// The first name to try for a call's output.
pub fn output_path(output_dir: &Path, call_id: &str) -> PathBuf {
    let stem: String = call_id
        .chars()
        .take(100)
        .map(|c| match c.is_ascii_alphanumeric() || c == '-' {
            true => c,
            false => '_',
        })
        .collect();
    let stem = if stem.is_empty() { "call" } else { &stem };
    if super::private::is_windows_device(Path::new(stem)) {
        return output_dir.join(format!("_{stem}.log"));
    }
    output_dir.join(format!("{stem}.log"))
}

/// A new file belongs to this call until it gives the path to the model.
pub struct PendingFile(pub PathBuf);

impl PendingFile {
    pub fn keep(&mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Distinct call ids can have the same file name, also on a case-insensitive file system.
pub fn create(path: &Path) -> io::Result<(File, PendingFile)> {
    let path = std::path::absolute(path)?;
    session::private_dir(path.parent().expect("a tool output has a folder"))?;
    let mut options = session::private_file();
    options.write(true).create_new(true);
    let mut candidate = path.clone();
    let mut n = 0;
    loop {
        match options.open(&candidate) {
            Ok(file) => return Ok((file, PendingFile(candidate))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && !candidate.is_dir() => {
                n += 1;
                let extension = path.extension().expect("a tool output has an extension");
                candidate = path.with_extension(format!("{n}.{}", extension.to_string_lossy()));
            }
            Err(e) => return Err(e),
        }
    }
}

pub async fn write(path: PathBuf, text: String) -> io::Result<PendingFile> {
    tasks::spawn_blocking(move || {
        let (mut file, path) = create(&path)?;
        file.write_all(text.as_bytes())?;
        Ok(path)
    })
    .await?
}

/// `text` as a tool result. Past `TOOL_RESULT_MAX_LINES` or `TOOL_RESULT_MAX_BYTES` it keeps the
/// start, whole lines where it can, and names the file in `output_dir` that holds all of it.
pub async fn cut_result(text: String, call_id: &str, output_dir: &Path) -> String {
    let cut = head(&text, TOOL_RESULT_MAX_LINES, TOOL_RESULT_MAX_BYTES);
    if !cut.truncated {
        return text;
    }
    // A long first line, such as JSON on one line, has no whole line to keep.
    let kept = match cut.output_lines {
        0 => &text[..text.floor_char_boundary(TOOL_RESULT_MAX_BYTES)],
        _ => cut.text,
    };
    let shown = format!(
        "{kept}\n\n[Showing the first {} of {}.",
        format_size(kept.len()),
        format_size(text.len())
    );
    let path = output_path(output_dir, call_id);
    match write(path, text).await {
        Ok(mut path) => format!("{shown} Full output: {}]", path.keep().display()),
        Err(_) => format!("{shown} The rest could not be saved.]"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::tools::test_support::{Scratch, call, run_test, text};

    fn reported_path(result: &str) -> &str {
        result
            .rsplit_once("Full output: ")
            .unwrap()
            .1
            .strip_suffix(']')
            .unwrap()
    }

    #[test]
    fn colliding_results_in_a_relative_folder_can_each_be_read_from_the_thread() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let mut ctx = scratch.context();
            let relative = PathBuf::from(scratch.0.file_name().unwrap());
            std::fs::create_dir(&relative).unwrap();
            let home = Scratch(relative);
            ctx.output_dir = home.path("sessions/example.out");
            let first = "first\n".repeat(2001);
            let mcp = cut_result(first.clone(), "call.1", &ctx.output_dir).await;
            let short = call("bash", json!({"command": "printf short"}), &ctx).await;
            assert_eq!(text(&short), "short");
            let shell = call("bash", json!({"command": "seq 2001"}), &ctx).await;
            let log = reported_path(text(&shell));
            assert_eq!(shell.raw_output.as_ref().unwrap()["outputPath"], log);
            for (path, line) in [(reported_path(&mcp), "first"), (log, "1")] {
                assert!(Path::new(path).is_absolute());
                let read = call("read", json!({"path": path, "limit": 1}), &ctx).await;
                assert_eq!(text(&read).lines().next(), Some(line));
            }
            assert_eq!(std::fs::read_to_string(reported_path(&mcp)).unwrap(), first);
        });
    }

    #[test]
    #[cfg(windows)]
    fn a_reserved_call_id_still_names_a_regular_log() {
        let scratch = Scratch::new();
        let (file, _path) = create(&output_path(&scratch.0, "NUL")).unwrap();
        assert!(file.metadata().unwrap().is_file());
    }

    #[test]
    fn simultaneous_saves_with_the_same_stem_keep_both_files() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let prefix = "x".repeat(100);
            let (a, b) = (format!("{prefix}a"), format!("{prefix}b"));
            let (first, second) = ("a\n".repeat(2001), "b\n".repeat(2001));
            let (left, right) = tokio::join!(
                cut_result(first.clone(), &a, &scratch.0),
                cut_result(second.clone(), &b, &scratch.0)
            );
            for (result, expected) in [(left, first), (right, second)] {
                assert_eq!(
                    std::fs::read_to_string(reported_path(&result)).unwrap(),
                    expected
                );
            }
        });
    }
}
