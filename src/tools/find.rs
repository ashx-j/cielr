//! `find`: paths matching a glob, over what `.gitignore` does not skip.
//!
//! Matching follows lunR's `fd --glob`: a pattern without `/` matches file names, a pattern with
//! one matches the whole path (with `**/` put in front unless it starts with `/` or `**/`), and
//! the match ignores case when the pattern has no capital letter. Folders end with `/`.

use std::path::Path;

use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::{self, format_size};
use super::{
    CancelSignal, Private, ToolContext, ToolOutput, blocking, count, relative, resolve,
    text_output, walk, with_notices, with_slashes,
};
use crate::limits::{FIND_DEFAULT_RESULTS, TOOL_RESULT_MAX_BYTES};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub pattern: String,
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
    let root = resolve(&ctx.cwd, args.path.as_deref().unwrap_or("."));
    let private = Private::of_reader(ctx);
    let cancel = cancel.clone();
    blocking(move || find(&root, private, &args, &cancel)).await
}

fn find(
    root: &Path,
    private: Private,
    args: &Args,
    cancel: &CancelSignal,
) -> Result<ToolOutput, String> {
    private.check(root, args.path.as_deref().unwrap_or("."))?;
    if !root.exists() {
        return Err(format!("Path not found: {}", root.display()));
    }
    let limit = count(args.limit.as_ref())
        .unwrap_or(FIND_DEFAULT_RESULTS)
        .max(1);
    let pattern = with_slashes(&args.pattern);
    let whole_path = pattern.contains('/');
    let pattern = if whole_path
        && !(pattern.starts_with('/') || pattern.starts_with("**/") || pattern == "**")
    {
        format!("**/{pattern}")
    } else {
        pattern.into_owned()
    };
    let glob = GlobBuilder::new(&pattern)
        .literal_separator(true)
        // Off by default on Windows.
        .backslash_escape(true)
        .case_insensitive(!pattern.chars().any(char::is_uppercase))
        .build()
        .map_err(|e| e.to_string())?
        .compile_matcher();

    let walker = walk(root, private, true);
    let mut found = Vec::new();
    for entry in walker.build() {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        let hit = if whole_path {
            glob.is_match(entry.path())
        } else {
            glob.is_match(entry.file_name())
        };
        if hit {
            let mut path = relative(root, entry.path());
            if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                path.push('/');
            }
            found.push(path);
            if found.len() >= limit {
                break;
            }
        }
    }
    if found.is_empty() {
        return Ok(text_output("No files found matching pattern".into()));
    }

    let all = found.join("\n");
    let cut = truncate::head(&all, usize::MAX, TOOL_RESULT_MAX_BYTES);
    let mut notices = Vec::new();
    if found.len() >= limit {
        notices.push(format!(
            "{limit} results limit reached. Use limit={} for more, or refine pattern",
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
