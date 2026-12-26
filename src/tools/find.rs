//! `find`: paths matching a glob, over what `.gitignore` does not skip.
//!
//! Matching follows lunR's `fd --glob`: a pattern without `/` matches file names, a pattern with
//! one matches the whole path (with `**/` put in front unless it starts with `/` or `**/`), and
//! the match ignores case when the pattern has no capital letter. Folders end with `/`.

use std::ffi::OsStr;

use globset::{GlobBuilder, GlobMatcher};
use ignore::overrides::Override;
use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::{self, format_size};
use super::walk::Walk;
use super::{
    CancelSignal, Private, ToolContext, ToolOutput, count, relative, resolve, text_output,
    with_notices, with_slashes,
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

pub fn run(args: &Args, ctx: &ToolContext, cancel: &CancelSignal) -> Result<ToolOutput, String> {
    let root = &resolve(&ctx.cwd, args.path.as_deref().unwrap_or("."));
    let private = Private::of_reader(ctx);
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
    let glob = Pattern::new(&pattern)?;

    let (threads, start) = super::crowd::plan();
    let begun = std::time::Instant::now();
    let mut seen = 0;
    let matching = |entry: &super::walk::Entry, _: &mut Vec<u8>| {
        let matched = match whole_path {
            true => entry.path.as_os_str(),
            false => &entry.name,
        };
        glob.is_match(matched).then(|| {
            let mut path = relative(root, entry.path);
            if entry.kind.is_dir() {
                path.push('/');
            }
            path
        })
    };
    let mut found = Vec::new();
    let mut walk = Walk::all(root, private, Override::empty());
    while let Some(entry) = walk.next_entry() {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        if let Some(path) = matching(&entry, &mut Vec::new()) {
            found.push(path);
            if found.len() >= limit {
                break;
            }
        }
        seen += 1;
        if threads > 1 && seen >= start {
            super::crowd::search(&mut walk, threads, &matching, |path| {
                found.push(path);
                found.len() >= limit || cancel.is_cancelled()
            });
            break;
        }
    }
    super::crowd::told("find", begun);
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

/// A glob, matched against a path or a name.
enum Pattern {
    /// `*` and then this text, or without the `*` the whole name.
    End {
        text: String,
        whole: bool,
        ignore_case: bool,
    },
    Glob(GlobMatcher),
}

impl Pattern {
    fn new(pattern: &str) -> Result<Pattern, String> {
        let ignore_case = !pattern.chars().any(char::is_uppercase);
        let end = pattern.strip_prefix('*');
        let text = end.unwrap_or(pattern);
        // Most globs are a name or `*.rs`, and need no regex. On Windows a glob matches U+FFFD
        // with any part of a name that is no Unicode.
        if !text.contains(['*', '?', '[', ']', '{', '}', '\\', '/', '\u{FFFD}']) {
            return Ok(Pattern::End {
                text: text.to_owned(),
                whole: end.is_none(),
                ignore_case,
            });
        }
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            // Off by default on Windows.
            .backslash_escape(true)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Pattern::Glob(glob.compile_matcher()))
    }

    fn is_match(&self, name: &OsStr) -> bool {
        let (text, whole, ignore_case) = match self {
            Pattern::Glob(glob) => return glob.is_match(name),
            Pattern::End {
                text,
                whole,
                ignore_case,
            } => (text.as_bytes(), *whole, *ignore_case),
        };
        let name = name.as_encoded_bytes();
        let Some(before) = name.len().checked_sub(text.len()) else {
            return false;
        };
        let end = &name[before..];
        (before == 0 || !whole) && (end == text || ignore_case && end.eq_ignore_ascii_case(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_matches_without_a_regex_as_with_one() {
        for pattern in ["*.rs", "*.RS", "a.rs", "*", "", "*ä.rs", "*a*"] {
            let regex = GlobBuilder::new(pattern)
                .case_insensitive(pattern != "*.RS")
                .build()
                .unwrap()
                .compile_matcher();
            for name in ["a.rs", "A.RS", ".rs", "rs", "b.rsx", "ä.rs", "Ä.rs"] {
                assert_eq!(
                    Pattern::new(pattern).unwrap().is_match(name.as_ref()),
                    regex.is_match(name),
                    "{pattern} {name}"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_replacement_character_matches_a_name_that_is_no_unicode() {
        use std::os::windows::ffi::OsStringExt;
        let name = std::ffi::OsString::from_wide(&[0xD800, u16::from(b'a')]);
        for pattern in ["\u{FFFD}a", "*\u{FFFD}a"] {
            let glob = globset::Glob::new(pattern).unwrap().compile_matcher();
            assert!(glob.is_match(&name), "{pattern}");
            assert!(Pattern::new(pattern).unwrap().is_match(&name), "{pattern}");
        }
    }
}
