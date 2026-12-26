//! The files in a thread's output folder that hold a result too long for the model.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::truncate::{format_size, head};
use crate::limits::{TOOL_RESULT_MAX_BYTES, TOOL_RESULT_MAX_LINES};
use crate::session;
use crate::tasks;

/// Where a call's whole output goes: a file named after the call, only ASCII letters, digits,
/// `-` and `_` of it.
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
    output_dir.join(format!("{stem}.log"))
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
    let (dir, file) = (output_dir.to_owned(), path.clone());
    let saved = tasks::spawn_blocking(move || {
        session::private_dir(&dir)?;
        let mut options = session::private_file();
        options.write(true).create(true).truncate(true);
        options.open(file)?.write_all(text.as_bytes())
    });
    match saved.await {
        Ok(Ok(())) => format!("{shown} Full output: {}]", path.display()),
        _ => format!("{shown} The rest could not be saved.]"),
    }
}
