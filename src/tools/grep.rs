//! `grep`: lines matching a regex, with optional context, over files `.gitignore` does not skip.
//!
//! Files are read line by line and a file with a NUL byte counts as binary and is skipped, as
//! ripgrep does; the first block is checked before any line is read. Each match prints its own
//! block of context lines, as lunR does.
//!
//! Memory stays small whatever the files hold: a line is matched on its first
//! `GREP_LINE_MAX_BYTES` only, `context` is at most `GREP_MAX_CONTEXT_LINES`, and the search
//! stops once its output, with the blocks still waiting for context lines, passes
//! `TOOL_RESULT_MAX_BYTES`, where the result is cut anyway. A cancel
//! stops the search within one block of the file it is reading.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use ignore::overrides::OverrideBuilder;
use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::{self, format_size};
use super::{
    CancelSignal, Private, ToolContext, ToolOutput, blocking, count, relative, resolve,
    text_output, walk, with_notices, with_slashes,
};
use crate::limits::{
    GREP_DEFAULT_MATCHES, GREP_LINE_MAX_BYTES, GREP_MAX_CONTEXT_LINES, GREP_MAX_LINE_CHARS,
    TOOL_RESULT_MAX_BYTES,
};

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Args {
    pub pattern: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_case: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub literal: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Number>,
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
    blocking(move || grep(&root, private, &args, &cancel)).await
}

fn grep(
    root: &Path,
    private: Private,
    args: &Args,
    cancel: &CancelSignal,
) -> Result<ToolOutput, String> {
    private.check(root, args.path.as_deref().unwrap_or("."))?;
    let is_dir = std::fs::metadata(root)
        .map_err(|_| format!("Path not found: {}", root.display()))?
        .is_dir();
    let pattern = match args.literal {
        Some(true) => regex::escape(&args.pattern),
        _ => args.pattern.clone(),
    };
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(args.ignore_case.unwrap_or(false))
        .build()
        .map_err(|e| e.to_string())?;
    let search = Search {
        regex,
        context: count(args.context.as_ref())
            .unwrap_or(0)
            .min(GREP_MAX_CONTEXT_LINES),
        limit: count(args.limit.as_ref())
            .unwrap_or(GREP_DEFAULT_MATCHES)
            .max(1),
    };

    let mut walker = walk(root, private, true);
    if let Some(glob) = &args.glob {
        let base = if is_dir {
            root
        } else {
            root.parent().unwrap_or(root)
        };
        let mut filter = OverrideBuilder::new(base);
        filter.add(&with_slashes(glob)).map_err(|e| e.to_string())?;
        walker.overrides(filter.build().map_err(|e| e.to_string())?);
    }

    let mut found = Found::default();
    for entry in walker.build() {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let shown = if is_dir {
            relative(root, entry.path())
        } else {
            entry.file_name().to_string_lossy().into_owned()
        };
        search.file(entry.path(), &shown, &mut found, cancel)?;
        if found.matches >= search.limit || found.bytes > TOOL_RESULT_MAX_BYTES {
            break;
        }
    }
    if found.matches == 0 {
        return Ok(text_output("No matches found".into()));
    }

    let all = found.lines.join("\n");
    let cut = truncate::head(&all, usize::MAX, TOOL_RESULT_MAX_BYTES);
    let mut notices = Vec::new();
    if found.matches >= search.limit {
        let limit = search.limit;
        notices.push(format!(
            "{limit} matches limit reached. Use limit={} for more, or refine pattern",
            limit * 2
        ));
    }
    if cut.truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(TOOL_RESULT_MAX_BYTES)
        ));
    }
    if found.long_lines {
        notices.push(format!(
            "Some lines truncated to {GREP_MAX_LINE_CHARS} chars. Use read tool to see full lines"
        ));
    }
    Ok(text_output(with_notices(cut.text.to_owned(), &notices)))
}

struct Search {
    regex: Regex,
    context: usize,
    limit: usize,
}

/// What a search found so far, over all files.
#[derive(Default)]
struct Found {
    lines: Vec<String>,
    /// Bytes of `lines` joined with newlines.
    bytes: usize,
    matches: usize,
    long_lines: bool,
    /// Goes from file to file: a new 64 KiB buffer has to come from Linux each time.
    reader: Option<BufReader<File>>,
}

impl Found {
    fn add(&mut self, block: Vec<String>) {
        for line in block {
            self.bytes += line.len() + usize::from(!self.lines.is_empty());
            self.lines.push(line);
        }
    }
}

/// Bytes `lines` add to the output, a newline counted after each.
fn size(lines: &[String]) -> usize {
    lines.iter().map(|line| line.len() + 1).sum()
}

impl Search {
    /// Adds the matches of one file to `found`, up to the match limit or until `found` and the
    /// blocks waiting for context pass `TOOL_RESULT_MAX_BYTES`. A file that cannot be read or
    /// holds a NUL byte adds nothing.
    /// Fails only on cancel.
    fn file(
        &self,
        path: &Path,
        shown: &str,
        found: &mut Found,
        cancel: &CancelSignal,
    ) -> Result<(), String> {
        let Ok(file) = File::open(path) else {
            return Ok(());
        };
        let mut reader = match found.reader.take() {
            Some(mut reader) => {
                reader.consume(reader.buffer().len());
                *reader.get_mut() = file;
                reader
            }
            None => BufReader::with_capacity(64 * 1024, file),
        };
        match reader.fill_buf() {
            Ok(first) if !first.contains(&0) => {}
            _ => return Ok(()),
        }
        let mut before: VecDeque<(usize, String)> = VecDeque::new();
        // Blocks still waiting for lines after their match, oldest first, and their bytes.
        let mut waiting: VecDeque<(Vec<String>, usize)> = VecDeque::new();
        let mut waiting_bytes = 0;
        // What `found` held before this file, to go back to when the file turns out binary.
        let (kept_lines, kept_bytes) = (found.lines.len(), found.bytes);
        let (mut matches, mut long_lines) = (0, false);
        let mut line = Vec::new();
        let mut number = 0;
        while next_line(&mut reader, &mut line, cancel)? {
            if line.contains(&0) {
                found.lines.truncate(kept_lines);
                found.bytes = kept_bytes;
                return Ok(());
            }
            number += 1;
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let is_match = found.matches + matches < self.limit && self.regex.is_match(&line);
            if !is_match && self.context == 0 {
                continue;
            }
            let text = display(&line, &mut long_lines);
            for (block, left) in waiting.iter_mut().filter(|(_, left)| *left > 0) {
                let line = format!("{shown}-{number}- {text}");
                waiting_bytes += line.len() + 1;
                block.push(line);
                *left -= 1;
            }
            while let Some((block, _)) = waiting.pop_front_if(|(_, left)| *left == 0) {
                waiting_bytes -= size(&block);
                found.add(block);
            }
            if is_match {
                matches += 1;
                let mut block: Vec<String> = before
                    .iter()
                    .map(|(n, text)| format!("{shown}-{n}- {text}"))
                    .collect();
                block.push(format!("{shown}:{number}: {text}"));
                if self.context == 0 {
                    found.add(block);
                } else {
                    waiting_bytes += size(&block);
                    waiting.push_back((block, self.context));
                }
            }
            if self.context > 0 {
                if before.len() == self.context {
                    before.pop_front();
                }
                before.push_back((number, text));
            }
            let done = found.matches + matches >= self.limit && waiting.is_empty();
            if done || found.bytes + waiting_bytes > TOOL_RESULT_MAX_BYTES {
                break;
            }
        }
        for (block, _) in waiting {
            found.add(block);
        }
        found.matches += matches;
        found.long_lines |= long_lines;
        found.reader = Some(reader);
        Ok(())
    }
}

/// Reads the next line into `line` without its newline, keeping its first
/// `GREP_LINE_MAX_BYTES` and skipping the rest. `false` at the end of the file or on a read
/// error. Fails on cancel, checked once per block read from the file.
fn next_line(
    reader: &mut BufReader<File>,
    line: &mut Vec<u8>,
    cancel: &CancelSignal,
) -> Result<bool, String> {
    line.clear();
    let mut read_any = false;
    loop {
        if reader.buffer().is_empty() && cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let Ok(buffer) = reader.fill_buf() else {
            return Ok(false);
        };
        if buffer.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        let newline = buffer.iter().position(|&b| b == b'\n');
        let piece = &buffer[..newline.unwrap_or(buffer.len())];
        let room = GREP_LINE_MAX_BYTES.saturating_sub(line.len());
        line.extend_from_slice(&piece[..piece.len().min(room)]);
        let used = piece.len() + usize::from(newline.is_some());
        reader.consume(used);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

/// A line as grep prints it: non-UTF-8 bytes replaced, cut after `GREP_MAX_LINE_CHARS`.
fn display(line: &[u8], long_lines: &mut bool) -> String {
    let text = String::from_utf8_lossy(line);
    match text.char_indices().nth(GREP_MAX_LINE_CHARS) {
        Some((cut, _)) => {
            *long_lines = true;
            format!("{}... [truncated]", &text[..cut])
        }
        None => text.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use crate::tools::CancelSignal;
    use crate::tools::test_support::{Scratch, call, run_test, text, write_file};

    #[cfg(windows)]
    #[test]
    fn a_glob_with_backslashes_matches() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            std::fs::create_dir(scratch.path("src")).unwrap();
            write_file(&scratch.path("src/a.rs"), "here\n");
            write_file(&scratch.path("b.rs"), "here\n");
            let out = call(
                "grep",
                json!({"pattern": "here", "glob": r"src\*.rs"}),
                &ctx,
            )
            .await;
            assert_eq!(text(&out), "src/a.rs:1: here");
            let out = call("find", json!({"pattern": r"src\*.rs"}), &ctx).await;
            assert_eq!(text(&out), "src/a.rs");

            std::fs::create_dir_all(scratch.path("app/[id]")).unwrap();
            write_file(&scratch.path("app/[id]/page.tsx"), "here\n");
            for glob in [r"app/\[id\]/*.tsx", r"app\\[id\]\*.tsx"] {
                let out = call("grep", json!({"pattern": "here", "glob": glob}), &ctx).await;
                assert_eq!(text(&out), "app/[id]/page.tsx:1: here", "{glob}");
                let out = call("find", json!({"pattern": glob}), &ctx).await;
                assert_eq!(text(&out), "app/[id]/page.tsx", "{glob}");
            }
        });
    }

    #[test]
    fn grep_find_and_ls_skip_what_gitignore_skips() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            std::fs::create_dir(scratch.path(".git")).unwrap();
            std::fs::create_dir(scratch.path("src")).unwrap();
            std::fs::create_dir(scratch.path("output.out")).unwrap();
            write_file(
                &scratch.path(".gitignore"),
                "*.log\nsession.out/\noutput.out/\n",
            );
            write_file(&scratch.path("src/main.rs"), "fn main() { needle(); }\n");
            write_file(&scratch.path("debug.log"), "needle\n");
            write_file(&scratch.path("output.out/x.rs"), "needle\n");
            write_file(&scratch.path(".git/config"), "needle\n");

            let out = call("grep", json!({"pattern": "needle"}), &ctx).await;
            assert_eq!(text(&out), "src/main.rs:1: fn main() { needle(); }");

            let out = call("find", json!({"pattern": "*.rs"}), &ctx).await;
            assert_eq!(text(&out), "src/main.rs");

            let out = call("ls", json!({}), &ctx).await;
            assert_eq!(text(&out), ".git/\n.gitignore\nsrc/");
        });
    }

    #[test]
    fn grep_shows_context_and_stops_at_the_limit() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            write_file(&scratch.path("a.txt"), "a\nhit 1\nb\nc\nhit 2\nd\nhit 3\n");
            let args = json!({"pattern": "HIT", "ignoreCase": true, "context": 1, "limit": 2});
            let out = call("grep", args, &scratch.context()).await;
            assert_eq!(
                text(&out),
                "a.txt-1- a\na.txt:2: hit 1\na.txt-3- b\na.txt-4- c\na.txt:5: hit 2\na.txt-6- d\n\n\
                 [2 matches limit reached. Use limit=4 for more, or refine pattern]"
            );
        });
    }

    /// A search for `pattern` with no match limit, as `grep` builds it.
    fn search(pattern: &str) -> super::Search {
        super::Search {
            regex: regex::bytes::Regex::new(pattern).unwrap(),
            context: 0,
            limit: usize::MAX,
        }
    }

    #[test]
    fn grep_lowers_a_huge_context() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let lines: String = (1..=60).map(|n| format!("line {n}\n")).collect();
            write_file(&scratch.path("a.txt"), lines);
            let args = json!({"pattern": "line 60", "context": 1e12});
            let out = call("grep", args, &scratch.context()).await;
            assert!(!out.is_error, "{}", text(&out));
            assert!(
                text(&out).starts_with("a.txt-10- line 10\n"),
                "{}",
                text(&out)
            );
            assert!(text(&out).ends_with("a.txt:60: line 60"));
        });
    }

    #[test]
    fn grep_cuts_long_lines_and_reads_past_a_huge_one() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            // Line 1 is 4 MiB, past the bytes grep reads of one line; line 2 must still be found.
            let huge = format!("needle {}", "a".repeat(4 * 1024 * 1024));
            write_file(&scratch.path("a.txt"), format!("{huge}\nneedle 2\n"));
            let out = call("grep", json!({"pattern": "needle"}), &scratch.context()).await;
            assert_eq!(
                text(&out),
                format!(
                    "a.txt:1: {}... [truncated]\na.txt:2: needle 2\n\n\
                     [Some lines truncated to 500 chars. Use read tool to see full lines]",
                    &huge[..500]
                )
            );
        });
    }

    #[test]
    fn grep_keeps_only_the_first_mib_of_a_line() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        write_file(&path, format!("{}\nnext\n", "a".repeat(4 * 1024 * 1024)));
        let mut reader = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
        let (mut line, cancel) = (Vec::new(), CancelSignal::default());
        assert_eq!(super::next_line(&mut reader, &mut line, &cancel), Ok(true));
        assert_eq!(line.len(), crate::limits::GREP_LINE_MAX_BYTES);
        assert_eq!(super::next_line(&mut reader, &mut line, &cancel), Ok(true));
        assert_eq!(line, b"next");
    }

    #[test]
    fn grep_skips_a_file_with_a_nul_in_its_first_block() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            // The match limit is reached before the NUL's line, so only the first-block check
            // sees it.
            write_file(&scratch.path("a.bin"), b"needle\n\0\n");
            let args = json!({"pattern": "needle", "limit": 1});
            let out = call("grep", args, &scratch.context()).await;
            assert_eq!(text(&out), "No matches found");
        });
    }

    #[test]
    fn grep_skips_a_file_with_a_nul_past_its_first_block() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let filler = format!("{}\n", "x".repeat(99)).repeat(1000);
            write_file(&scratch.path("a.bin"), format!("needle\n{filler}\0\n"));
            write_file(&scratch.path("b.txt"), "needle\n");
            let out = call("grep", json!({"pattern": "needle"}), &scratch.context()).await;
            assert_eq!(text(&out), "b.txt:1: needle");
        });
    }

    #[test]
    fn grep_stops_reading_once_the_output_passes_50_kb() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        write_file(&path, format!("{}\n", "x".repeat(99)).repeat(10_000));
        let mut found = super::Found::default();
        search("x")
            .file(&path, "a.txt", &mut found, &CancelSignal::default())
            .unwrap();
        // Collecting stops at the first line that passes 50 KB; the rest are never kept.
        let limit = crate::limits::TOOL_RESULT_MAX_BYTES;
        let last = found.lines.last().unwrap().len() + 1;
        assert!(found.bytes > limit && found.bytes - last <= limit);
        assert!(found.lines.len() < 500);
    }

    #[test]
    fn grep_counts_blocks_waiting_for_context_toward_50_kb() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        write_file(&path, format!("{}\n", "x".repeat(99)).repeat(10_000));
        let mut found = super::Found::default();
        let search = super::Search {
            context: crate::limits::GREP_MAX_CONTEXT_LINES,
            ..search("x")
        };
        search
            .file(&path, "a.txt", &mut found, &CancelSignal::default())
            .unwrap();
        // Every line matches, so about 50 blocks of up to 101 lines wait at once. The search
        // stops while they still fit in 50 KB, plus one line's worth of growth.
        assert!(found.bytes < 2 * crate::limits::TOOL_RESULT_MAX_BYTES);
    }

    #[test]
    fn grep_stops_inside_a_file_on_cancel() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        write_file(&path, "x\n");
        let cancel = CancelSignal::default();
        cancel.cancel();
        let mut found = super::Found::default();
        let result = search("x").file(&path, "a.txt", &mut found, &cancel);
        assert_eq!(result, Err("Operation aborted".into()));
    }

    #[test]
    fn find_and_ls_stop_at_their_default_limits() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            for n in 0..1001 {
                write_file(&scratch.path(&format!("f{n:04}.txt")), "");
            }
            let out = call("find", json!({"pattern": "*.txt"}), &ctx).await;
            assert_eq!(text(&out).lines().count(), 1000 + 2);
            assert!(text(&out).ends_with(
                "f0999.txt\n\n[1000 results limit reached. Use limit=2000 for more, or refine pattern]"
            ));
            let out = call("ls", json!({}), &ctx).await;
            assert_eq!(text(&out).lines().count(), 500 + 2);
            assert!(
                text(&out)
                    .ends_with("f0499.txt\n\n[500 entries limit reached. Use limit=1000 for more]")
            );
        });
    }
}
