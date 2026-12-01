//! `edit`: exact text replacements in one file, all or none.
//!
//! Each `oldText` must occur exactly once in the original file and the matches must not
//! overlap; otherwise nothing is written. The file keeps its BOM and its line endings: when the
//! file uses CRLF, the edit texts are matched and written with CRLF, and every byte outside the
//! replaced text stays as it was. lunR's fuzzy matching is left out (`PLAN.md` phase 1).

use serde::Deserialize;

use super::{FileDiff, ToolContext, ToolOutput, blocking, resolve, text_output};

const BOM: &str = "\u{FEFF}";

#[derive(Deserialize)]
pub struct Args {
    path: String,
    #[serde(deserialize_with = "edits_list")]
    edits: Vec<Replace>,
}

#[derive(Deserialize)]
struct Replace {
    #[serde(rename = "oldText")]
    old_text: String,
    #[serde(rename = "newText")]
    new_text: String,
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

pub async fn run(args: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
    if args.edits.is_empty() {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    }
    let path = resolve(&ctx.cwd, &args.path);
    blocking(move || {
        let fail = |e: std::io::Error| format!("Could not edit file: {}. {e}.", args.path);
        let bytes = std::fs::read(&path).map_err(fail)?;
        let raw = String::from_utf8(bytes)
            .map_err(|_| format!("Could not edit file: {}. It is not UTF-8 text.", args.path))?;
        let (bom, old_text) = match raw.strip_prefix(BOM) {
            Some(text) => (BOM, text),
            None => ("", raw.as_str()),
        };
        let new_text = apply(old_text, &args.edits, &args.path)?;
        std::fs::write(&path, format!("{bom}{new_text}")).map_err(fail)?;
        let mut output = text_output(format!(
            "Successfully replaced {} block(s) in {}.",
            args.edits.len(),
            args.path
        ));
        output.diff = Some(FileDiff {
            path,
            old_text: Some(old_text.to_owned()),
            new_text,
        });
        Ok(output)
    })
    .await
}

/// Applies every replacement to `content`, each matched against the original, or returns why
/// none can apply. The messages are lunR's.
fn apply(content: &str, edits: &[Replace], path: &str) -> Result<String, String> {
    let crlf = uses_crlf(content);
    let in_file_endings = |text: &str| {
        let text = text.replace("\r\n", "\n");
        if crlf {
            text.replace('\n', "\r\n")
        } else {
            text
        }
    };
    let one = edits.len() == 1;
    let mut matches = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let old = in_file_endings(&edit.old_text);
        if old.is_empty() {
            return Err(if one {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{i}].oldText must not be empty in {path}.")
            });
        }
        let Some(start) = content.find(&old) else {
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
        let occurrences = content.matches(&old).count();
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
        matches.push((start, start + old.len(), in_file_endings(&edit.new_text), i));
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
    let mut result = String::with_capacity(content.len());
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
            let diff = out.diff.unwrap();
            assert_eq!(diff.old_text.as_deref(), Some("one\ntwo\nthree\n"));
            assert_eq!(diff.new_text, "1\ntwo\n3\n");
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
        });
    }
}
