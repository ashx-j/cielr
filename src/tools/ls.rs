//! `ls`: one folder's entries, sorted without regard to case, folders ending with `/`. Dotfiles
//! are listed; what `.gitignore` skips is not.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::{self, format_size};
use super::walk::Walk;
use super::{
    CancelSignal, Private, ToolContext, ToolOutput, blocking, count, resolve, text_output,
    with_notices,
};
use crate::limits::{LS_DEFAULT_ENTRIES, TOOL_RESULT_MAX_BYTES};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Number>,
}

pub async fn run(
    args: Args,
    ctx: &ToolContext,
    cancel: &CancelSignal,
) -> Result<ToolOutput, String> {
    let dir = resolve(&ctx.cwd, args.path.as_deref().unwrap_or("."));
    let private = Private::of_reader(ctx);
    let cancel = cancel.clone();
    blocking(move || ls(&dir, private, &args, &cancel)).await
}

fn ls(
    dir: &Path,
    private: Private,
    args: &Args,
    cancel: &CancelSignal,
) -> Result<ToolOutput, String> {
    private.check(dir, args.path.as_deref().unwrap_or("."))?;
    let metadata =
        std::fs::metadata(dir).map_err(|_| format!("Path not found: {}", dir.display()))?;
    if !metadata.is_dir() {
        return Err(format!("Not a directory: {}", dir.display()));
    }
    std::fs::read_dir(dir).map_err(|e| format!("Cannot read directory: {e}"))?;
    let limit = count(args.limit.as_ref())
        .unwrap_or(LS_DEFAULT_ENTRIES)
        .max(1);

    let mut entries: Vec<_> = Walk::folder(dir, private)
        .map(|entry| {
            let name = entry.name.to_string_lossy().into_owned();
            (name, entry.path)
        })
        .collect();
    entries.sort_by_cached_key(|(name, _)| name.to_lowercase());

    let mut listed = Vec::new();
    let mut more = false;
    for (name, path) in entries {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        if listed.len() >= limit {
            more = true;
            break;
        }
        // Follows symlinks, as lunR does; an entry that cannot be read is left out.
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        listed.push(if metadata.is_dir() {
            format!("{name}/")
        } else {
            name
        });
    }
    if listed.is_empty() {
        return Ok(text_output("(empty directory)".into()));
    }

    let all = listed.join("\n");
    let cut = truncate::head(&all, usize::MAX, TOOL_RESULT_MAX_BYTES);
    let mut notices = Vec::new();
    if more {
        notices.push(format!(
            "{limit} entries limit reached. Use limit={} for more",
            limit * 2
        ));
    }
    if cut.truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(TOOL_RESULT_MAX_BYTES)
        ));
    }
    Ok(text_output(with_notices(cut.text.to_owned(), &notices)))
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use crate::tools::test_support::{Scratch, call, link_folder, run_test, text, write_file};

    #[test]
    fn a_file_whose_path_is_too_long_to_read_is_left_out() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let mut folder = scratch.0.clone();
            while folder.as_os_str().len() < 3900 {
                folder.push("d".repeat(100));
            }
            std::fs::create_dir_all(&folder).unwrap();
            link_folder(&folder, &scratch.path("short"));
            for name in ["a", &"b".repeat(200)] {
                write_file(&scratch.path("short").join(name), "");
            }
            let folder = folder.to_str().unwrap();
            let out = call("ls", json!({"path": folder}), &scratch.context()).await;
            assert_eq!(text(&out), "a");
        });
    }
}
