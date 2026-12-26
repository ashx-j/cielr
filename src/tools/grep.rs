//! `grep`: lines matching a regex, with optional context, over files `.gitignore` does not skip.
//!
//! A file with a NUL byte counts as binary and is skipped, as ripgrep does. What the first read
//! gives, at most 64 KiB, is checked before any line is searched, and the rest as far as the search
//! gets. Each match prints its own block of context lines, as lunR does.
//!
//! A line matches when the pattern matches it alone, without its ending. Files are read in pieces
//! of whole lines, and where that misses none (`SpansLines`), 1 search goes over many lines, since
//! most match nothing.
//!
//! Memory stays small whatever the files hold: a line is matched on its first
//! `GREP_LINE_MAX_BYTES` only, `context` is at most `GREP_MAX_CONTEXT_LINES`, and the search
//! stops once its output, with the blocks still waiting for context lines, passes
//! `TOOL_RESULT_MAX_BYTES`, where the result is cut anyway. A cancel
//! stops the search within one read of the file.

use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::VecDeque;
use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock as OnceCell;

use ignore::overrides::{Override, OverrideBuilder};
use memchr::memmem::Finder;
use memchr::{memchr, memchr_iter, memrchr};
use regex::bytes::{Regex, RegexBuilder};
use regex_syntax::ast::{Ast, ClassPerl, ClassPerlKind, parse::Parser};
use serde::{Deserialize, Serialize};
use serde_json::Number;

use super::truncate::{self, format_size};
use super::walk::Walk;
use super::{
    CancelSignal, Private, ToolContext, ToolOutput, count, relative, resolve, text_output,
    with_notices, with_slashes,
};
use crate::limits::{
    GREP_DEFAULT_MATCHES, GREP_LINE_MAX_BYTES, GREP_MAX_CONTEXT_LINES, GREP_MAX_LINE_CHARS,
    TOOL_RESULT_MAX_BYTES,
};

/// How much of a file is read at once.
const READ_BYTES: usize = 64 * 1024;

/// How much of the lines read is searched at once. Where that finds something, each of these lines
/// is searched alone.
const SEARCH_BYTES: usize = 4 * 1024;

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

pub fn run(args: &Args, ctx: &ToolContext, cancel: &CancelSignal) -> Result<ToolOutput, String> {
    let root = &resolve(&ctx.cwd, args.path.as_deref().unwrap_or("."));
    let private = Private::of_reader(ctx);
    private.check(root, args.path.as_deref().unwrap_or("."))?;
    let metadata =
        std::fs::metadata(root).map_err(|_| format!("Path not found: {}", root.display()))?;
    let is_dir = metadata.is_dir();
    let search = Search {
        pattern: Pattern::new(args)?,
        context: count(args.context.as_ref())
            .unwrap_or(0)
            .min(GREP_MAX_CONTEXT_LINES),
        limit: count(args.limit.as_ref())
            .unwrap_or(GREP_DEFAULT_MATCHES)
            .max(1),
    };

    let mut globs = Override::empty();
    if let Some(glob) = &args.glob {
        let base = if is_dir {
            root
        } else {
            root.parent().unwrap_or(root)
        };
        let mut filter = OverrideBuilder::new(base);
        filter.add(&with_slashes(glob)).map_err(|e| e.to_string())?;
        globs = filter.build().map_err(|e| e.to_string())?;
    }

    let mut found = Found::default();
    let mut buffer = vec![0; READ_BYTES];
    let (threads, start) = super::crowd::plan();
    let begun = std::time::Instant::now();
    let mut seen = 0;
    if metadata.is_file() {
        let name = root.file_name().unwrap_or_default();
        let shown = || name.to_string_lossy().into_owned();
        search.file(root, &shown, &mut buffer, &mut found, cancel)?;
    } else if is_dir {
        let mut walk = Walk::all(root, private, globs);
        while let Some(entry) = walk.next_entry() {
            if cancel.is_cancelled() {
                return Err("Operation aborted".into());
            }
            if !entry.kind.is_file() {
                continue;
            }
            let shown = || relative(root, entry.path);
            search.file(entry.path, &shown, &mut buffer, &mut found, cancel)?;
            if found.matches >= search.limit || found.bytes() > TOOL_RESULT_MAX_BYTES {
                break;
            }
            seen += 1;
            if threads > 1 && seen >= start {
                let visit = |entry: &super::walk::Entry, buffer: &mut Vec<u8>| {
                    if !entry.kind.is_file() {
                        return None;
                    }
                    if buffer.is_empty() {
                        buffer.resize(READ_BYTES, 0);
                    }
                    let mut alone = Found::default();
                    let shown = || relative(root, entry.path);
                    search
                        .file(entry.path, &shown, buffer, &mut alone, cancel)
                        .ok()?;
                    let any = alone.matches > 0 || alone.long_lines || alone.dropped.0 > 0;
                    any.then(|| (entry.path.to_owned(), alone))
                };
                super::crowd::search(&mut walk, threads, &visit, |(path, alone)| {
                    let matches = found.matches + alone.matches.max(alone.dropped.0);
                    let bytes = found.text.len() + alone.text.len().max(alone.dropped.1);
                    if matches >= search.limit || bytes > TOOL_RESULT_MAX_BYTES {
                        let shown = || relative(root, &path);
                        let _ = search.file(&path, &shown, &mut buffer, &mut found, cancel);
                    } else {
                        found.text += &alone.text;
                        found.matches += alone.matches;
                        found.long_lines |= alone.long_lines;
                    }
                    found.matches >= search.limit
                        || found.bytes() > TOOL_RESULT_MAX_BYTES
                        || cancel.is_cancelled()
                });
                if cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }
                break;
            }
        }
    }
    super::crowd::told("grep", begun);
    if found.matches == 0 {
        return Ok(text_output("No matches found".into()));
    }

    let mut text = found.text;
    text.pop();
    let cut = truncate::head(&text, usize::MAX, TOOL_RESULT_MAX_BYTES);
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
    pattern: Pattern,
    context: usize,
    limit: usize,
}

/// What a search found so far, over all files.
#[derive(Default)]
struct Found {
    /// The output's lines, each with a newline.
    text: String,
    matches: usize,
    long_lines: bool,
    /// The matches and bytes of a file that turned out binary, which may have reached a limit before.
    dropped: (usize, usize),
}

impl Found {
    /// The size of the output, whose last line has no newline.
    fn bytes(&self) -> usize {
        self.text.len().saturating_sub(1)
    }
}

impl Search {
    /// Adds the matches of one file to `found`, up to the match limit or until `found` and the
    /// blocks waiting for context pass `TOOL_RESULT_MAX_BYTES`. A file that cannot be read or
    /// holds a NUL byte adds nothing. Every file of a search is read into the same `buffer`.
    /// Fails only on cancel.
    fn file(
        &self,
        path: &Path,
        shown: &dyn Fn() -> String,
        buffer: &mut Vec<u8>,
        found: &mut Found,
        cancel: &CancelSignal,
    ) -> Result<(), String> {
        let Ok(file) = super::crowd::timed(3, || File::open(path)) else {
            return Ok(());
        };
        let mut pieces = Pieces::new(file, buffer, cancel);
        let mut matches = Matches::new(self, shown, found);
        while let Some(piece) = pieces.next()? {
            matches.number = piece.lines_before;
            let nul = memchr(0, &piece.text[piece.checked..]).map(|nul| piece.checked + nul);
            let end = nul.map_or(piece.text.len(), |nul| line_start(piece.text, nul));
            let text = &piece.text[..end];
            let (mut at, mut block) = (0, Block::default());
            while at < text.len() {
                let hit = match matches.at_limit() {
                    true => text.len(),
                    false => self.pattern.next_line(text, at, &mut block),
                };
                if hit == text.len() && self.context == 0 {
                    break;
                }
                let context = context_start(text, at, hit, self.context);
                while at <= hit && at < text.len() {
                    if at < context && matches.waiting.is_empty() {
                        matches.pass(&text[at..context]);
                        at = context;
                        continue;
                    }
                    let line = line_at(text, at);
                    if matches.add(without_ending(line), at == hit) {
                        matches.finish();
                        return Ok(());
                    }
                    at += line.len();
                }
            }
            if nul.is_some() {
                matches.discard();
                return Ok(());
            }
        }
        matches.finish();
        Ok(())
    }
}

/// The matches in one file, as they are added to the output.
struct Matches<'a> {
    search: &'a Search,
    /// The file's path as the output shows it.
    shown: LazyCell<String, &'a dyn Fn() -> String>,
    found: &'a mut Found,
    /// The bytes `found` held before this file, to go back to when the file turns out binary.
    kept: usize,
    matches: usize,
    long_lines: bool,
    /// The number of the last line.
    number: usize,
    /// The lines before the next one, for its context.
    before: VecDeque<(usize, String)>,
    /// The text of the last line that left `before`, whose memory the next one takes.
    spare: String,
    /// Blocks still waiting for lines after their match, oldest first, and how many.
    waiting: VecDeque<(String, usize)>,
    waiting_bytes: usize,
}

impl<'a> Matches<'a> {
    fn new(search: &'a Search, shown: &'a dyn Fn() -> String, found: &'a mut Found) -> Self {
        Matches {
            search,
            shown: LazyCell::new(shown),
            kept: found.text.len(),
            found,
            matches: 0,
            long_lines: false,
            number: 0,
            before: VecDeque::new(),
            spare: String::new(),
            waiting: VecDeque::new(),
            waiting_bytes: 0,
        }
    }

    fn at_limit(&self) -> bool {
        self.found.matches + self.matches >= self.search.limit
    }

    /// Passes over the file's next lines, which are in no output.
    fn pass(&mut self, lines: &[u8]) {
        self.number += count_lines(lines);
        // The notice about long lines counts every line that was a candidate for context.
        let mut at = 0;
        while self.search.context > 0 && !self.long_lines && at < lines.len() {
            let line = line_at(lines, at);
            self.long_lines = is_long(without_ending(line));
            at += line.len();
        }
    }

    /// Adds the file's next line. `true` when the search of the file is over.
    fn add(&mut self, line: &[u8], is_match: bool) -> bool {
        self.number += 1;
        let (number, context) = (self.number, self.search.context);
        if context == 0 {
            if is_match {
                let _ = write!(self.found.text, "{}:{number}: ", *self.shown);
                push_shown(&mut self.found.text, line, &mut self.long_lines);
                self.found.text.push('\n');
                self.matches += 1;
            }
            return self.at_limit() || self.found.bytes() > TOOL_RESULT_MAX_BYTES;
        }

        let shown = self.shown.as_str();
        let mut text = std::mem::take(&mut self.spare);
        text.clear();
        push_shown(&mut text, line, &mut self.long_lines);
        for (block, left) in &mut self.waiting {
            let size = block.len();
            let _ = writeln!(block, "{shown}-{number}- {text}");
            self.waiting_bytes += block.len() - size;
            *left -= 1;
        }
        while let Some((block, _)) = self.waiting.pop_front_if(|(_, left)| *left == 0) {
            self.waiting_bytes -= block.len();
            self.found.text.push_str(&block);
        }
        if is_match {
            let mut block = String::new();
            for (number, text) in &self.before {
                let _ = writeln!(block, "{shown}-{number}- {text}");
            }
            let _ = writeln!(block, "{shown}:{number}: {text}");
            self.waiting_bytes += block.len();
            self.waiting.push_back((block, context));
            self.matches += 1;
        }
        if self.before.len() == context {
            self.spare = self.before.pop_front().unwrap_or_default().1;
        }
        self.before.push_back((number, text));
        self.at_limit() && self.waiting.is_empty()
            || self.found.bytes() + self.waiting_bytes > TOOL_RESULT_MAX_BYTES
    }

    /// Adds what still waits for lines at the end of the file.
    fn finish(self) {
        for (block, _) in self.waiting {
            self.found.text.push_str(&block);
        }
        self.found.matches += self.matches;
        self.found.long_lines |= self.long_lines;
    }

    /// Takes back all matches of the file.
    fn discard(self) {
        self.found.dropped = (
            self.matches,
            self.found.text.len() - self.kept + self.waiting_bytes,
        );
        self.found.text.truncate(self.kept);
    }
}

/// What a line has to hold.
enum Pattern {
    /// This text.
    Literal(Box<Finder<'static>>),
    /// A match of the regex. Unless it `Never` spans lines, its `^` and `$` also match at the ends of
    /// a line within a text.
    Regex(Box<LineRegex>, SpansLines),
}

/// When a search of many lines at once finds a match if 1 of them matches alone. It may also find a
/// match that goes over 2 lines.
#[derive(Clone, Copy)]
enum SpansLines {
    Always,
    /// Only in ASCII text without CR. `$` does not match before the CR of a CRLF, and `\b` is slow
    /// in a long text that is not ASCII.
    InPlainText,
    Never,
}

/// The lines `Pattern::next_line` searched at once last.
#[derive(Default)]
struct Block {
    /// The end of the line with the byte at `from`.
    end: usize,
    from: usize,
    /// Whether 1 search can tell that none of them matches.
    at_once: bool,
}

impl Pattern {
    fn new(args: &Args) -> Result<Pattern, String> {
        let literal = args.literal == Some(true) || !args.pattern.contains(REGEX_SYNTAX);
        let ignore_case = args.ignore_case.unwrap_or(false);
        if literal && !ignore_case && args.pattern.len() <= LITERAL_MAX_BYTES {
            let finder = Finder::new(&args.pattern).into_owned();
            return Ok(Pattern::Literal(Box::new(finder)));
        }
        let (pattern, spans) = match literal {
            true => (regex::escape(&args.pattern).into(), SpansLines::Always),
            false => (Cow::Borrowed(&*args.pattern), SpansLines::of(&args.pattern)),
        };
        let builder = |pattern: &str| {
            let mut builder = RegexBuilder::new(pattern);
            builder
                .case_insensitive(ignore_case)
                .multi_line(!matches!(spans, SpansLines::Never));
            builder
        };
        let wide = widened(&pattern).and_then(|wide| builder(&wide).build().ok());
        let regex = LineRegex::new(wide, builder(&pattern)).map_err(|e| e.to_string())?;
        Ok(Pattern::Regex(Box::new(regex), spans))
    }

    fn matches(&self, line: &[u8]) -> bool {
        match self {
            Pattern::Literal(finder) => finder.find(line).is_some(),
            Pattern::Regex(regex, _) => regex.is_match(line),
        }
    }

    /// Whether 1 of `lines`, which `searches_at_once`, may match. Else none does.
    fn may_match(&self, lines: &[u8]) -> bool {
        match self {
            Pattern::Regex(regex, _) => regex.may_match(lines),
            Pattern::Literal(_) => self.matches(lines),
        }
    }

    /// Whether a search of `lines` at once finds something if 1 of them matches alone. Then it is
    /// so for each part of them too.
    fn searches_at_once(&self, lines: &[u8]) -> bool {
        match self {
            Pattern::Literal(_) | Pattern::Regex(_, SpansLines::Always) => true,
            Pattern::Regex(_, SpansLines::InPlainText) => {
                lines.is_ascii() && memchr(b'\r', lines).is_none()
            }
            Pattern::Regex(_, SpansLines::Never) => false,
        }
    }

    /// Where the first line that matches starts, from the line at `at` on, or the end of `text`.
    /// `block` is the one of the last call for the same `text`. With it a long line is scanned once,
    /// not again for each of the short ones before it that match.
    fn next_line(&self, text: &[u8], mut at: usize, block: &mut Block) -> usize {
        while at < text.len() {
            let from = at + SEARCH_BYTES;
            if !(block.from..block.end).contains(&from) {
                let end = lines_end(text, from);
                let at_once = self.searches_at_once(&text[at..end]);
                *block = Block { end, from, at_once };
            }
            let end = block.end;
            let lines = &text[at..end];
            if block.at_once && !self.may_match(lines.strip_suffix(b"\n").unwrap_or(lines)) {
                at = end;
            }
            while at < end {
                let line = line_at(text, at);
                if self.matches(without_ending(line)) {
                    return at;
                }
                at += line.len();
            }
        }
        text.len()
    }
}

/// A regex that looks at text beyond ASCII only when it has to. To compile a `\w` or `\d` with all
/// letters and digits of Unicode takes longer than to search a small project.
struct LineRegex {
    /// Matches where `exact` does, and maybe elsewhere in a text that is not ASCII.
    wide: Regex,
    /// Once it is there it does all the work.
    exact: OnceCell<Regex>,
    builder: RegexBuilder,
}

impl LineRegex {
    fn new(wide: Option<Regex>, builder: RegexBuilder) -> Result<LineRegex, regex::Error> {
        let (wide, exact) = match wide {
            Some(wide) => (wide, OnceCell::new()),
            None => {
                let exact = builder.build()?;
                (exact.clone(), exact.into())
            }
        };
        Ok(LineRegex {
            wide,
            exact,
            builder,
        })
    }

    fn may_match(&self, text: &[u8]) -> bool {
        self.exact.get().unwrap_or(&self.wide).is_match(text)
    }

    fn is_match(&self, line: &[u8]) -> bool {
        if self.exact.get().is_some() || line.is_ascii() {
            return self.may_match(line);
        }
        // In ASCII the classes are the same, so `exact` matches there too.
        let found = self.wide.find(line);
        found.is_some_and(|found| found.as_bytes().is_ascii() || self.exact().is_match(line))
    }

    fn exact(&self) -> &Regex {
        self.exact.get_or_init(|| {
            // It does not fail, since `widened` takes no pattern that may be too large.
            self.builder.build().unwrap_or_else(|_| self.wide.clone())
        })
    }
}

/// `pattern` with a class of bytes in place of each `\w` and `\d`, which matches the same in ASCII and
/// also every other character. `None` when it has no `\w` or `\d` outside brackets, and when the exact
/// regex may be too large, which is an error that the model has to see.
///
/// Where the exact pattern matches, this one does too: each `\w` can match the same characters, and all
/// else, `\b` too, looks at the same text. A class in brackets can be negated, so it stays.
fn widened(pattern: &str) -> Option<String> {
    if pattern.len() > WIDENED_MAX_BYTES || pattern.contains('{') {
        return None;
    }
    let parsed = Parser::new().parse(pattern).ok()?;
    let mut classes = Vec::new();
    add_classes(&parsed, &mut classes);
    let mut wide = String::new();
    let mut at = 0;
    for class in &classes {
        wide += &pattern[at..class.span.start.offset];
        wide += match class.kind {
            ClassPerlKind::Digit => r"(?-iu:[0-9]|[\x80-\xFF]+)",
            _ => r"(?-iu:[0-9A-Za-z_]|[\x80-\xFF]+)",
        };
        at = class.span.end.offset;
    }
    (at > 0).then(|| wide + &pattern[at..])
}

/// Adds each `\w` and `\d` outside brackets, in their order.
fn add_classes<'a>(ast: &'a Ast, classes: &mut Vec<&'a ClassPerl>) {
    match ast {
        Ast::ClassPerl(class) if !class.negated && class.kind != ClassPerlKind::Space => {
            classes.push(class);
        }
        Ast::Repetition(repetition) => add_classes(&repetition.ast, classes),
        Ast::Group(group) => add_classes(&group.ast, classes),
        Ast::Alternation(parts) => parts
            .asts
            .iter()
            .for_each(|part| add_classes(part, classes)),
        Ast::Concat(parts) => parts
            .asts
            .iter()
            .for_each(|part| add_classes(part, classes)),
        _ => {}
    }
}

/// A pattern of this size, without a `{`, is far from the size that `regex` refuses.
const WIDENED_MAX_BYTES: usize = 200;

/// A longer text is searched as a regex, which refuses a huge one.
const LITERAL_MAX_BYTES: usize = 1000;

/// The characters with a meaning in a regex. A pattern without them is a literal text.
const REGEX_SYNTAX: [char; 14] = [
    '\\', '.', '+', '*', '?', '(', ')', '|', '[', ']', '{', '}', '^', '$',
];

impl SpansLines {
    /// Looks only for what may stand for an end of the text, so it can miss a chance to search
    /// many lines at once, as with an escaped `^`.
    fn of(pattern: &str) -> SpansLines {
        let flags = (pattern.split("(?").skip(1)).flat_map(|group| {
            group
                .chars()
                .take_while(|c| c.is_ascii_alphabetic() || *c == '-')
        });
        // `m` and `R` change what `^` and `$` match, and `x` allows spaces between `(` and `?`.
        let changes_ends = |flag: char| matches!(flag, 'm' | 'R' | 'x');
        let has = |parts: &[&str]| parts.iter().any(|part| pattern.contains(part));
        if has(&[r"\A", r"\z"]) || flags.into_iter().any(changes_ends) {
            SpansLines::Never
        } else if has(&["^", "$", r"\b", r"\B", r"\<", r"\>"]) {
            SpansLines::InPlainText
        } else {
            SpansLines::Always
        }
    }
}

/// Where the line with the byte at `at` starts.
fn line_start(text: &[u8], at: usize) -> usize {
    memrchr(b'\n', &text[..at]).map_or(0, |newline| newline + 1)
}

/// Where the last `context` lines before the line at `hit` start, but not before `at`.
fn context_start(text: &[u8], at: usize, hit: usize, context: usize) -> usize {
    let mut start = hit;
    for _ in 0..context {
        if start <= at {
            break;
        }
        start = line_start(text, start - 1);
    }
    start
}

/// Where the line with the byte at `at` ends, or the text.
fn lines_end(text: &[u8], at: usize) -> usize {
    let rest = text.get(at..).unwrap_or_default();
    memchr(b'\n', rest).map_or(text.len(), |newline| at + newline + 1)
}

/// How many lines `text` holds. The last one may have no newline.
fn count_lines(text: &[u8]) -> usize {
    let open_line = text.last().is_some_and(|&byte| byte != b'\n');
    memchr_iter(b'\n', text).count() + usize::from(open_line)
}

/// The line that starts at `at`, with its newline.
fn line_at(text: &[u8], at: usize) -> &[u8] {
    let rest = &text[at..];
    &rest[..memchr(b'\n', rest).map_or(rest.len(), |newline| newline + 1)]
}

fn without_ending(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// A file read in pieces of whole lines.
struct Pieces<'a> {
    file: std::mem::ManuallyDrop<File>,
    buffer: &'a mut Vec<u8>,
    cancel: &'a CancelSignal,
    /// The bytes of the file in `buffer`, and how many of them `next` returned.
    filled: usize,
    returned: usize,
    /// How many of them surely hold no NUL byte.
    checked: usize,
    /// How many lines of the file `buffer` held before.
    lines_before: usize,
    state: Reading,
}

struct Piece<'a> {
    text: &'a [u8],
    /// How many bytes at its start surely hold no NUL byte.
    checked: usize,
    /// How many lines of the file come before it.
    lines_before: usize,
}

#[derive(PartialEq)]
enum Reading {
    /// Nothing was read yet.
    Start,
    Lines,
    /// The bytes up to the next newline belong to a line whose start `next` returned.
    LongLine,
    End,
}

impl<'a> Pieces<'a> {
    fn new(file: File, buffer: &'a mut Vec<u8>, cancel: &'a CancelSignal) -> Self {
        Pieces {
            file: std::mem::ManuallyDrop::new(file),
            buffer,
            cancel,
            filled: 0,
            returned: 0,
            checked: 0,
            lines_before: 0,
            state: Reading::Start,
        }
    }

    /// The next lines of the file, each with its newline if it has one. A line longer than
    /// `GREP_LINE_MAX_BYTES` is cut to that and is the last one of its piece. `None` at the end of
    /// the file, on a read error, and when the first bytes hold a NUL byte. Fails on cancel,
    /// checked once per read.
    fn next(&mut self) -> Result<Option<Piece<'_>>, String> {
        // With enough room the next bytes go behind the returned ones. In most files none come, and
        // then nobody needs to know how many lines were returned.
        let room = self.buffer.len() - self.filled;
        if self.state == Reading::LongLine || room < READ_BYTES / 2 {
            self.drop_returned();
        }
        while self.state != Reading::End {
            if self.cancel.is_cancelled() {
                return Err("Operation aborted".into());
            }
            if self.filled == self.buffer.len() {
                let size = (2 * self.filled).clamp(READ_BYTES, GREP_LINE_MAX_BYTES);
                self.buffer.resize(size, 0);
            }
            let end = self.buffer.len().min(self.filled + READ_BYTES);
            // A read error ends the file without the line it is in.
            let from = self.filled;
            let read = super::crowd::timed(4, || self.file.read(&mut self.buffer[from..end]));
            let Ok(read) = read else {
                self.state = Reading::End;
                break;
            };
            if read == 0 {
                self.state = Reading::End;
                if self.returned == self.filled {
                    break;
                }
                self.drop_returned();
                return Ok(Some(self.piece(self.filled)));
            }
            self.filled += read;
            self.drop_returned();
            let start = self.filled - read;
            let new = &self.buffer[start..self.filled];
            match self.state {
                Reading::Start if memchr(0, new).is_some() => {
                    self.state = Reading::End;
                    break;
                }
                Reading::Start => self.checked = read,
                Reading::LongLine => {
                    let Some(newline) = memchr(b'\n', new) else {
                        self.filled = start;
                        continue;
                    };
                    let rest = start + newline + 1;
                    self.buffer.copy_within(rest..self.filled, start);
                    self.filled -= newline + 1;
                }
                _ => {}
            }
            self.state = Reading::Lines;
            if let Some(newline) = memrchr(b'\n', &self.buffer[start..self.filled]) {
                return Ok(Some(self.piece(start + newline + 1)));
            }
            if self.filled == GREP_LINE_MAX_BYTES {
                self.state = Reading::LongLine;
                return Ok(Some(self.piece(self.filled)));
            }
        }
        Ok(None)
    }

    /// Returns the bytes up to `end`.
    fn piece(&mut self, end: usize) -> Piece<'_> {
        self.returned = end;
        Piece {
            text: &self.buffer[..end],
            checked: self.checked.min(end),
            lines_before: self.lines_before,
        }
    }

    fn drop_returned(&mut self) {
        if self.returned > 0 {
            self.lines_before += count_lines(&self.buffer[..self.returned]);
            self.buffer.copy_within(self.returned..self.filled, 0);
            self.filled -= self.returned;
            self.checked = self.checked.saturating_sub(self.returned);
            self.returned = 0;
        }
    }
}

impl Drop for Pieces<'_> {
    fn drop(&mut self) {
        super::crowd::timed(5, || unsafe {
            std::mem::ManuallyDrop::drop(&mut self.file)
        });
    }
}

/// Adds a line to `output` as grep prints it: non-UTF-8 bytes replaced, cut after
/// `GREP_MAX_LINE_CHARS`.
fn push_shown(output: &mut String, line: &[u8], long_lines: &mut bool) {
    let text = String::from_utf8_lossy(line);
    match shown_end(&text) {
        Some(end) => {
            *long_lines = true;
            output.push_str(&text[..end]);
            output.push_str("... [truncated]");
        }
        None => output.push_str(&text),
    }
}

/// Where the text of a line is cut. `None` when it is not.
fn shown_end(text: &str) -> Option<usize> {
    // No character takes less than a byte.
    if text.len() <= GREP_MAX_LINE_CHARS {
        return None;
    }
    let (end, _) = text.char_indices().nth(GREP_MAX_LINE_CHARS)?;
    Some(end)
}

/// Whether `push_shown` cuts a line. A character it puts in place of other bytes stands for at
/// least 1 of them.
fn is_long(line: &[u8]) -> bool {
    line.len() > GREP_MAX_LINE_CHARS && shown_end(&String::from_utf8_lossy(line)).is_some()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use crate::tools::CancelSignal;
    use crate::tools::test_support::{Numbers, Scratch, call, run_test, text, write_file};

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
            pattern: super::Pattern::Literal(Box::new(super::Finder::new(pattern).into_owned())),
            context: 0,
            limit: usize::MAX,
        }
    }

    #[test]
    fn a_search_of_many_lines_misses_none_that_matches_alone() {
        let parse = |pattern: &str| {
            let args = json!({ "pattern": pattern });
            super::Pattern::new(&serde_json::from_value(args).unwrap()).unwrap()
        };
        let patterns = [
            r"^fn",
            r"\{$",
            r"^$",
            r"^\s*$",
            r"\bfoo\b",
            r"\Boo",
            r"foo\s+bar",
            r"[^a]*bar",
            r"\Afn",
            r"bar\z",
            r"(?m)^fn",
            r"(?-m)^fn",
            r"(?R)^foo$",
            r"(?x) ^ fn \b",
            r"(?x) ^foo$",
            r"\n",
            r"\r",
            r"(?s)foo.bar",
            r"\W日",
            r"(foo|bar)[^z]*fn",
            r"\<foo\>",
            r"\w\d*$",
            r"foo\w",
            "",
            ".*",
        ];
        let lines = [
            "fn foo() {",
            "",
            "  ",
            "foo",
            "bar foo",
            "foo\rbar",
            "a日b foo",
            "xfoo bar",
            "foo",
        ];
        for pattern in patterns {
            let search = parse(pattern);
            let alone = regex::bytes::Regex::new(pattern).unwrap();
            for line in lines {
                let matches = alone.is_match(line.as_bytes());
                assert_eq!(
                    search.matches(line.as_bytes()),
                    matches,
                    "{pattern:?} {line:?}"
                );
                for ending in ["\n", "\r\n"] {
                    let text = ["-", line, "-"].join(ending);
                    let text = text.as_bytes();
                    let none = search.searches_at_once(text) && !search.may_match(text);
                    assert!(!(none && matches), "{pattern:?} {line:?} {ending:?}");
                }
            }
        }
        // It is of use only when it can say no.
        for pattern in ["foo", "foo+", "^fn", r"\bfoo$"] {
            let (search, text) = (parse(pattern), b"a fn\nfo o\n-");
            assert!(
                search.searches_at_once(text) && !search.may_match(text),
                "{pattern}"
            );
        }
    }

    #[test]
    fn a_wider_class_finds_the_lines_of_the_exact_one() {
        let pieces = [
            r"\w",
            r"\w",
            r"\w+",
            r"\w*",
            r"\w??",
            r"\d",
            r"\d+",
            r"\d?",
            r"\W",
            r"\D",
            r"\S",
            r"\s*",
            r"[\w-]",
            r"[^\w]",
            r"[^\d\s]",
            r"[]\w]",
            r"[a&&\w]",
            r"[[:alpha:]\d]",
            r"\[\w\]",
            r"\\w",
            r"\b",
            r"\B",
            r"\<",
            r"\>",
            "^",
            "$",
            "a",
            "b",
            "_",
            "1",
            ".",
            "é",
            "日",
            r"\.",
            r"\pL",
            r"(\w)",
            r"(\w|-)",
            r"(\d\w)+",
            r"(?:\w\d)*",
            r"(?i:\w)",
            r"(?-u:\w)",
            r"(?s:.)\w",
            "|",
            "ſ",
            r"\w{2}",
            r"(?x: \w # [\w \n )",
        ];
        let texts: [&[u8]; 28] = [
            b"a",
            b"b",
            b"_",
            b"1",
            b"9",
            b"-",
            b".",
            b" ",
            b"[",
            b"]",
            b"\\",
            b"w",
            b"K",
            "é".as_bytes(),
            "日".as_bytes(),
            "٣".as_bytes(),
            "½".as_bytes(),
            "—".as_bytes(),
            "😀".as_bytes(),
            "\u{301}".as_bytes(),
            "ſ".as_bytes(),
            "\u{212A}".as_bytes(),
            "\u{A0}".as_bytes(),
            b"\xFF",
            b"\x80",
            b"\xE6\x97",
            b"\xC3",
            b"\r",
        ];
        let mut numbers = Numbers(17);
        let (mut widened, mut extra, mut found) = (0, 0, 0);
        for _ in 0..1000 {
            let pattern: String = (0..=numbers.below(5))
                .map(|_| numbers.pick(&pieces))
                .collect();
            let ignore_case = numbers.below(3) == 0;
            let exact = super::RegexBuilder::new(&pattern)
                .case_insensitive(ignore_case)
                .build();
            let args = json!({ "pattern": pattern, "ignoreCase": ignore_case });
            let search = super::Pattern::new(&serde_json::from_value(args).unwrap());
            let (search, exact) = match (search, exact) {
                (Ok(search), Ok(exact)) => (search, exact),
                (search, exact) => {
                    assert_eq!(
                        search.err(),
                        exact.err().map(|e| e.to_string()),
                        "{pattern:?}"
                    );
                    continue;
                }
            };
            let is_wide = |search: &super::Pattern| match search {
                super::Pattern::Regex(regex, _) => regex.exact.get().is_none(),
                super::Pattern::Literal(_) => false,
            };
            widened += usize::from(is_wide(&search));
            let lines: Vec<Vec<u8>> = (0..12)
                .map(|_| {
                    (0..numbers.below(7))
                        .flat_map(|_| texts[numbers.below(texts.len())])
                        .copied()
                        .collect()
                })
                .collect();
            let text = lines.join(&b'\n');
            let expected: Vec<bool> = lines
                .iter()
                .map(|line| exact.is_match(super::without_ending(line)))
                .collect();
            let (mut at, mut block, mut starts) = (0, super::Block::default(), Vec::new());
            while at < text.len() {
                at = search.next_line(&text, at, &mut block);
                if at < text.len() {
                    starts.push(at);
                    at += super::line_at(&text, at).len();
                }
            }
            let mut start = 0;
            for (line, expected) in lines.iter().zip(expected) {
                // The end of the text after its last newline is no line.
                if start < text.len() {
                    let line = String::from_utf8_lossy(line);
                    assert_eq!(
                        starts.contains(&start),
                        expected,
                        "{pattern:?} {ignore_case} {line:?}"
                    );
                    found += usize::from(expected);
                }
                start += line.len() + 1;
            }
            extra += usize::from(super::widened(&pattern).is_some() && !is_wide(&search));
        }
        println!("{widened} patterns widened, {extra} needed the exact one, {found} lines found");
        assert!(
            widened > 400 && extra > 50 && found > 1500,
            "{widened} {extra} {found}"
        );
    }

    #[test]
    fn a_pattern_that_is_widened_is_never_too_large() {
        for piece in [
            r"\W", r"\S", r"\PL", r"\pL", r"[^\w]", r"(\W+)*", r"(?i)\pL", r"\w", "[^k]",
        ] {
            let pattern = piece.repeat(super::WIDENED_MAX_BYTES / piece.len());
            let mut regex = super::RegexBuilder::new(&pattern);
            regex.case_insensitive(true).size_limit(5 << 20);
            assert!(regex.build().is_ok(), "{piece}");
        }
    }

    #[test]
    fn a_long_line_after_short_ones_that_match_is_scanned_once() {
        let text = format!("{}{}\n", "x\n".repeat(2000), "a".repeat(60_000));
        let args = json!({"pattern": "^x"});
        let pattern = super::Pattern::new(&serde_json::from_value(args).unwrap()).unwrap();
        let mut block = super::Block::default();
        for line in 0..2000 {
            assert_eq!(
                pattern.next_line(text.as_bytes(), 2 * line, &mut block),
                2 * line
            );
            assert_eq!((block.from, block.end), (super::SEARCH_BYTES, text.len()));
        }
        assert_eq!(
            pattern.next_line(text.as_bytes(), 4000, &mut block),
            text.len()
        );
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
    fn a_huge_line_that_does_not_match_counts_as_one() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let huge = "a".repeat(4 * 1024 * 1024);
            write_file(&scratch.path("a.txt"), format!("{huge}\nneedle\n"));
            let out = call("grep", json!({"pattern": "needle"}), &scratch.context()).await;
            assert_eq!(text(&out), "a.txt:2: needle");
        });
    }

    #[test]
    fn grep_keeps_only_the_first_mib_of_a_line() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        write_file(&path, format!("{}\nnext\n", "a".repeat(4 * 1024 * 1024)));
        let file = std::fs::File::open(&path).unwrap();
        let (mut buffer, cancel) = (Vec::new(), CancelSignal::default());
        let mut pieces = super::Pieces::new(file, &mut buffer, &cancel);
        let line = pieces.next().unwrap().unwrap();
        assert_eq!(line.text.len(), crate::limits::GREP_LINE_MAX_BYTES);
        let next = pieces.next().unwrap().unwrap();
        assert_eq!((next.text, next.lines_before), (b"next\n".as_slice(), 1));
        assert!(pieces.next().unwrap().is_none());
    }

    #[test]
    fn a_file_of_any_size_gives_what_its_lines_give() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        let mut numbers = Numbers(23);
        let mut buffer = vec![0; super::READ_BYTES];
        let mut found = 0;
        for _ in 0..600 {
            let sizes = [
                0,
                40,
                4096,
                32 << 10,
                33 << 10,
                64 << 10,
                65 << 10,
                200 << 10,
            ];
            let size = sizes[numbers.below(sizes.len())] + numbers.below(3);
            let long = numbers.below(4) == 0;
            let hits = 1 + size / 5;
            let mut text = Vec::new();
            while text.len() < size {
                let length = match long && numbers.below(9) == 0 {
                    true => numbers.below(50_000),
                    false => numbers.below(60),
                };
                text.resize(text.len() + length, b'x');
                if numbers.below(hits / 30 + 1) == 0 {
                    text.extend(b"needle");
                }
                text.extend(numbers.pick(&["\n", "\n", "\n", "\r\n"]).as_bytes());
            }
            text.truncate(size);
            if size > 0 && numbers.below(6) == 0 {
                text[numbers.below(size)] = 0;
            }
            write_file(&path, &text);
            let context = numbers.below(3);
            let search = super::Search {
                context,
                ..search("needle")
            };
            let mut ours = super::Found::default();
            let cancel = CancelSignal::default();
            (search.file(&path, &|| "a.txt".into(), &mut buffer, &mut ours, &cancel)).unwrap();

            let mut lines: Vec<&[u8]> = text.split(|byte| *byte == b'\n').collect();
            lines.pop_if(|line| line.is_empty());
            let mut expected = String::new();
            for at in 0..lines.len() {
                if text.contains(&0) || memchr::memmem::find(lines[at], b"needle").is_none() {
                    continue;
                }
                for near in at.saturating_sub(context)..(at + context + 1).min(lines.len()) {
                    let mark = if near == at { ':' } else { '-' };
                    expected += &format!("a.txt{mark}{}{mark} ", near + 1);
                    super::push_shown(
                        &mut expected,
                        super::without_ending(lines[near]),
                        &mut false,
                    );
                    expected.push('\n');
                }
            }
            assert!(expected.len() < crate::limits::TOOL_RESULT_MAX_BYTES);
            assert_eq!(ours.text, expected, "{size} bytes, context {context}");
            found += ours.matches;
        }
        assert!(found > 2000, "{found}");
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
            .file(
                &path,
                &|| "a.txt".into(),
                &mut Vec::new(),
                &mut found,
                &CancelSignal::default(),
            )
            .unwrap();
        // Collecting stops at the first line that passes 50 KB; the rest are never kept.
        let limit = crate::limits::TOOL_RESULT_MAX_BYTES;
        let last = found.text.lines().last().unwrap().len() + 1;
        assert!(found.bytes() > limit && found.bytes() - last <= limit);
        assert!(found.text.lines().count() < 500);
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
            .file(
                &path,
                &|| "a.txt".into(),
                &mut Vec::new(),
                &mut found,
                &CancelSignal::default(),
            )
            .unwrap();
        // Every line matches, so about 50 blocks of up to 101 lines wait at once. The search
        // stops while they still fit in 50 KB, plus one line's worth of growth.
        assert!(found.bytes() < 2 * crate::limits::TOOL_RESULT_MAX_BYTES);
    }

    #[test]
    fn grep_stops_inside_a_file_on_cancel() {
        let scratch = Scratch::new();
        let path = scratch.path("a.txt");
        write_file(&path, "x\n");
        let cancel = CancelSignal::default();
        cancel.cancel();
        let mut found = super::Found::default();
        let result = search("x").file(
            &path,
            &|| "a.txt".into(),
            &mut Vec::new(),
            &mut found,
            &cancel,
        );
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
