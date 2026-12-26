//! `edit`: exact text replacements in one file, all or none.
//!
//! Each `oldText` must occur exactly once in the original file and the matches must not
//! overlap; otherwise nothing is written. As in lunR, matching ignores line endings: CRLF, CR and
//! LF in the file and in `oldText` all count as LF, so a file with mixed endings still matches.
//! Unlike lunR, which rewrites every line ending of the file to its first one, only the replaced
//! text changes: `newText` gets the file's first line ending, and every byte outside the
//! replaced text, BOM included, stays as it was. lunR's fuzzy matching is left out (`PLAN.md`
//! phase 1).
//!
//! Memory holds the file as it was and as it becomes, and for a while a third copy when the file has
//! a CR or a BOM.

use std::borrow::Cow;
use std::fmt::Display;

use memchr::memmem::Finder;
use serde::{Deserialize, Serialize};

use super::write::{fill, read};
use super::{FileDiff, MayChange, Private, ToolContext, ToolOutput, open, resolve, text_output};

const BOM: &str = "\u{FEFF}";

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub path: String,
    #[serde(deserialize_with = "edits_list")]
    pub edits: Vec<Replace>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Replace {
    #[serde(rename = "oldText")]
    pub old_text: String,
    #[serde(rename = "newText")]
    pub new_text: String,
}

impl Args {
    /// What a file that holds `raw` would hold after the edit, or the result of the call when the
    /// edit does not fit.
    pub fn applied(&self, raw: &str) -> Result<String, String> {
        let (bom, text) = split_bom(raw);
        let new_text = apply(text, &self.edits, &self.path)?;
        Ok(format!("{bom}{new_text}"))
    }

    /// The old and the new text of all its replacements, to show them as one change without the file.
    pub fn joined(&self) -> (String, String) {
        let edits = self.edits.iter();
        let (old, new): (Vec<_>, Vec<_>) =
            edits.map(|edit| (&*edit.old_text, &*edit.new_text)).unzip();
        (old.join("\n...\n"), new.join("\n...\n"))
    }
}

fn split_bom(raw: &str) -> (&str, &str) {
    raw.split_at(if raw.starts_with(BOM) { BOM.len() } else { 0 })
}

/// Reads `edits` as a list, or as a JSON string holding the list, which some models send.
fn edits_list<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Replace>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Edits {
        List(Vec<Replace>),
        Text(String),
    }
    match Edits::deserialize(deserializer)? {
        Edits::List(list) => Ok(list),
        Edits::Text(text) => serde_json::from_str(&text).map_err(serde::de::Error::custom),
    }
}

pub fn run(args: Args, may: &MayChange, ctx: &ToolContext) -> Result<ToolOutput, String> {
    if args.edits.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    }
    let path = resolve(&ctx.cwd, &args.path);
    let fail = |e: &dyn Display| format!("Could not edit file: {}. {e}.", args.path);
    let (real, file) = Private::of(ctx).open(&path, &args.path)?;
    may.permit(&real)?;
    let bytes = file.and_then(read).map_err(|error| fail(&error))?;
    let mut raw = String::from_utf8(bytes)
        .map_err(|_| format!("Could not edit file: {}. It is not UTF-8 text.", args.path))?;
    let (bom, old_text) = split_bom(&raw);
    let new_text = apply(old_text, &args.edits, &args.path)?;
    let old = Some(raw.as_bytes());
    let file = open::change(&real).map_err(|error| fail(&error))?;
    let written = match bom {
        "" => fill(file, None, old, new_text.as_bytes()),
        _ => fill(file, None, old, format!("{bom}{new_text}").as_bytes()),
    };
    written.map_err(|error| fail(&error))?;
    let bom = bom.len();
    raw.drain(..bom);
    let mut output = text_output(format!(
        "Successfully replaced {} block(s) in {}.",
        args.edits.len(),
        args.path
    ));
    output.diffs = vec![FileDiff {
        path,
        old_text: Some(raw),
        new_text,
    }];
    Ok(output)
}

/// Applies every replacement to `content`, each matched against the original, or returns why
/// none can apply. The messages are lunR's.
fn apply(content: &str, edits: &[Replace], path: &str) -> Result<String, String> {
    let file = Normalized::new(content);
    let ending = if uses_crlf(content) { "\r\n" } else { "\n" };
    let one = edits.len() == 1;
    let mut matches = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let old = to_lf(&edit.old_text);
        if old.is_empty() {
            return Err(if one {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{i}].oldText must not be empty in {path}.")
            });
        }
        let finder = Finder::new(&*old);
        let Some(start) = finder.find(file.text.as_bytes()) else {
            return Err(if one {
                format!(
                    "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                )
            } else {
                format!(
                    "Could not find edits[{i}] in {path}. The oldText must match exactly including all whitespace and newlines."
                )
            });
        };
        let rest = &file.text.as_bytes()[start + old.len()..];
        let occurrences = 1 + finder.find_iter(rest).count();
        if occurrences > 1 {
            return Err(if one {
                format!(
                    "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {occurrences} occurrences of edits[{i}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            });
        }
        let new = to_lf(&edit.new_text).replace('\n', ending);
        matches.push((
            file.original(start),
            file.original(start + old.len()),
            new,
            i,
        ));
    }
    matches.sort_by_key(|&(start, ..)| start);
    for pair in matches.windows(2) {
        let ((_, previous_end, _, a), (next_start, _, _, b)) = (&pair[0], &pair[1]);
        if previous_end > next_start {
            return Err(format!(
                "edits[{a}] and edits[{b}] overlap in {path}. Merge them into one edit or target disjoint regions."
            ));
        }
    }
    let added: usize = matches.iter().map(|(.., new, _)| new.len()).sum();
    let mut result = String::with_capacity(content.len() + added);
    let mut copied = 0;
    for (start, end, new, _) in &matches {
        result.push_str(&content[copied..*start]);
        result.push_str(new);
        copied = *end;
    }
    result.push_str(&content[copied..]);
    if result == content {
        return Err(if one {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }
    Ok(result)
}

/// `text` with CRLF and CR turned into LF, as lunR's `normalizeToLF`.
fn to_lf(text: &str) -> Cow<'_, str> {
    match text.contains('\r') {
        true => text.replace("\r\n", "\n").replace('\r', "\n").into(),
        false => text.into(),
    }
}

/// A file's text with its line endings turned into LF, and the way back to the original's byte
/// offsets. Only a CRLF shortens the text; a lone CR becomes LF in place.
struct Normalized<'a> {
    text: Cow<'a, str>,
    /// Offsets in `text` of each LF that was a CRLF, ascending.
    shortened: Vec<usize>,
}

impl<'a> Normalized<'a> {
    fn new(content: &'a str) -> Self {
        if !content.contains('\r') {
            return Normalized {
                text: content.into(),
                shortened: Vec::new(),
            };
        }
        let mut text = String::with_capacity(content.len());
        let mut shortened = Vec::new();
        let mut rest = content;
        while let Some(cr) = rest.find('\r') {
            text.push_str(&rest[..cr]);
            if rest[cr + 1..].starts_with('\n') {
                shortened.push(text.len());
                rest = &rest[cr + 2..];
            } else {
                rest = &rest[cr + 1..];
            }
            text.push('\n');
        }
        text.push_str(rest);
        Normalized {
            text: text.into(),
            shortened,
        }
    }

    /// The offset in the original of offset `at` in `text`. A match that starts or ends right
    /// after a CRLF's LF maps to after the whole CRLF; one that starts on it maps to its CR.
    fn original(&self, at: usize) -> usize {
        at + self.shortened.partition_point(|&lf| lf < at)
    }
}

/// Whether the file's first line ending is CRLF, as lunR decides a file's line ending.
fn uses_crlf(content: &str) -> bool {
    content
        .find('\n')
        .is_some_and(|newline| content[..newline].ends_with('\r'))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use crate::tools::test_support::{Scratch, call, run_test, text, write_file};

    #[test]
    fn edit_applies_all_or_nothing() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let path = scratch.path("a.txt");
            write_file(&path, "one\ntwo\nthree\n");

            let edits =
                json!([{"oldText": "one", "newText": "1"}, {"oldText": "four", "newText": "4"}]);
            let out = call("edit", json!({"path": "a.txt", "edits": edits}), &ctx).await;
            assert!(out.is_error);
            assert!(text(&out).starts_with("Could not find edits[1] in a.txt."));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");

            let edits =
                json!([{"oldText": "one", "newText": "1"}, {"oldText": "three", "newText": "3"}]);
            let out = call("edit", json!({"path": "a.txt", "edits": edits}), &ctx).await;
            assert_eq!(text(&out), "Successfully replaced 2 block(s) in a.txt.");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\ntwo\n3\n");
            let [diff] = &out.diffs[..] else { panic!() };
            assert_eq!(diff.old_text.as_deref(), Some("one\ntwo\nthree\n"));
            assert_eq!(diff.new_text, "1\ntwo\n3\n");
        });
    }

    #[test]
    fn edit_refuses_overlapping_edits() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let path = scratch.path("a.txt");
            write_file(&path, "abcdef");
            let edits =
                json!([{"oldText": "cdef", "newText": "x"}, {"oldText": "abcd", "newText": "y"}]);
            let out = call(
                "edit",
                json!({"path": "a.txt", "edits": edits}),
                &scratch.context(),
            )
            .await;
            assert!(out.is_error);
            assert!(
                text(&out).starts_with("edits[1] and edits[0] overlap in a.txt."),
                "{}",
                text(&out)
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "abcdef");
        });
    }

    #[test]
    fn edit_needs_exactly_one_match() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            write_file(&scratch.path("a.txt"), "x = 1\nx = 1\n");

            let edits = json!([{"oldText": "x = 1", "newText": "x = 2"}]);
            let out = call("edit", json!({"path": "a.txt", "edits": edits}), &ctx).await;
            assert!(out.is_error);
            assert!(text(&out).starts_with("Found 2 occurrences of the text in a.txt."));

            let edits = json!([{"oldText": "y = 1", "newText": "y = 2"}]);
            let out = call("edit", json!({"path": "a.txt", "edits": edits}), &ctx).await;
            assert!(text(&out).starts_with("Could not find the exact text in a.txt."));
            assert_eq!(
                std::fs::read_to_string(scratch.path("a.txt")).unwrap(),
                "x = 1\nx = 1\n"
            );
        });
    }

    #[test]
    fn edit_keeps_line_endings_and_bom() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let path = scratch.path("win.txt");
            write_file(&path, "\u{FEFF}first\r\nsecond\r\nthird\r\n");
            // The model writes LF; the file keeps CRLF, and the edits arrive as a JSON string.
            let edits = r#"[{"oldText": "first\nsecond", "newText": "1st\n2nd"}]"#;
            let out = call(
                "edit",
                json!({"path": "win.txt", "edits": edits}),
                &scratch.context(),
            )
            .await;
            assert!(!out.is_error, "{}", text(&out));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "\u{FEFF}1st\r\n2nd\r\nthird\r\n"
            );
            // The diff leaves the BOM out of both sides.
            let [diff] = &out.diffs[..] else { panic!() };
            assert_eq!(
                diff.old_text.as_deref(),
                Some("first\r\nsecond\r\nthird\r\n")
            );
            assert_eq!(diff.new_text, "1st\r\n2nd\r\nthird\r\n");
        });
    }

    #[test]
    fn edit_matches_across_mixed_line_endings_and_keeps_the_rest() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let path = scratch.path("mixed.txt");
            write_file(&path, "a\r\nb\nc\nd\re\r\n");
            let edits = json!([{"oldText": "b\nc", "newText": "B\nC"}]);
            let out = call("edit", json!({"path": "mixed.txt", "edits": edits}), &ctx).await;
            assert!(!out.is_error, "{}", text(&out));
            // The new text takes the first line ending (CRLF); the bytes around it stay.
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "a\r\nB\r\nC\nd\re\r\n"
            );

            // A match that ends after a CRLF takes the whole CRLF, and one that starts after a
            // lone CR leaves it.
            let edits = json!([
                {"oldText": "a\n", "newText": "A\n"},
                {"oldText": "e\n", "newText": "E"},
            ]);
            let out = call("edit", json!({"path": "mixed.txt", "edits": edits}), &ctx).await;
            assert!(!out.is_error, "{}", text(&out));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "A\r\nB\r\nC\nd\rE");
        });
    }
}
