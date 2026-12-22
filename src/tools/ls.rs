//! `ls`: one folder's entries, sorted without regard to case, folders ending with `/`. Dotfiles
//! are listed; what `.gitignore` skips is not.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::{self, format_size};
use super::{
    CancelSignal, Private, ToolContext, ToolOutput, blocking, count, resolve, text_output, walk,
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

    let mut walker = walk(dir, private, false);
    walker.max_depth(Some(1));
    let mut entries: Vec<_> = walker
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() == 1)
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.into_path(),
            )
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
