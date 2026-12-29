//! Cutting tool output to a line and byte limit, whichever is hit first. `grep`, `find` and `ls`
//! keep the head of their output, `bash` keeps the tail. Lines are counted as lunR counts them:
//! a final newline ends the last line and does not start another.

/// What [`head`] or [`tail`] kept of a text.
#[derive(Debug, PartialEq)]
pub struct Cut<'a> {
    /// The kept text, without a final newline when anything was cut.
    pub text: &'a str,
    /// Whether anything was cut.
    pub truncated: bool,
    /// Whether the byte limit (and not the line limit) stopped it.
    pub by_bytes: bool,
    /// Lines in `text`, a partial line included.
    pub output_lines: usize,
    /// `tail` only: the last line alone was over the byte limit and only its end is kept.
    pub last_line_partial: bool,
}

/// Number of lines in `text`, as the cut functions count them.
pub fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    text.matches('\n').count() + usize::from(!text.ends_with('\n'))
}

/// Keeps whole lines from the start of `text`. When the first line alone is over `max_bytes`,
/// nothing is kept and `output_lines` is 0.
pub fn head(text: &str, max_lines: usize, max_bytes: usize) -> Cut<'_> {
    // A newline just past the byte limit can still end a whole line.
    let prefix = &text.as_bytes()[..text.len().min(max_bytes.saturating_add(1))];
    let (mut pos, mut kept_end, mut lines) = (0, 0, 0);
    for piece in prefix.split_inclusive(|&b| b == b'\n').take(max_lines) {
        let body_end = pos + piece.strip_suffix(b"\n").unwrap_or(piece).len();
        if body_end > max_bytes {
            break;
        }
        kept_end = body_end;
        lines += 1;
        pos += piece.len();
    }
    if pos == text.len() && pos <= max_bytes {
        return uncut(text, lines);
    }
    Cut {
        text: &text[..kept_end],
        truncated: true,
        by_bytes: lines < max_lines && pos < text.len(),
        output_lines: lines,
        last_line_partial: false,
    }
}

/// Keeps whole lines from the end of `text`. When the last line alone is over `max_bytes`, its
/// last `max_bytes` (on a character boundary) are kept.
pub fn tail(text: &str, max_lines: usize, max_bytes: usize) -> Cut<'_> {
    let total_lines = count_lines(text);
    if total_lines <= max_lines && text.len() <= max_bytes {
        return uncut(text, total_lines);
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let (mut end, mut kept_start, mut lines) = (body.len(), body.len(), 0);
    let (mut by_bytes, mut last_line_partial) = (false, false);
    for piece in body.rsplit('\n') {
        if lines == max_lines {
            break;
        }
        let start = end - piece.len();
        if body.len() - start > max_bytes {
            by_bytes = true;
            if lines == 0 {
                kept_start = body.len() - max_bytes;
                while !body.is_char_boundary(kept_start) {
                    kept_start += 1;
                }
                lines = 1;
                last_line_partial = true;
            }
            break;
        }
        kept_start = start;
        lines += 1;
        if start == 0 {
            break;
        }
        end = start - 1;
    }
    Cut {
        text: &body[kept_start..],
        truncated: true,
        by_bytes,
        output_lines: lines,
        last_line_partial,
    }
}

fn uncut(text: &str, total_lines: usize) -> Cut<'_> {
    Cut {
        text,
        truncated: false,
        by_bytes: false,
        output_lines: total_lines,
        last_line_partial: false,
    }
}

/// A byte count as the tools print it: `512B`, `50.0KB`, `5.0MB`.
pub fn format_size(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    match bytes {
        b if b < 1024 => format!("{b}B"),
        b if b < 1024 * 1024 => format!("{:.1}KB", b as f64 / KIB),
        b => format!("{:.1}MB", b as f64 / (KIB * KIB)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_keeps_only_whole_lines_in_both_limits() {
        let dense = "x\n".repeat(2001);
        let cut = head(&dense, 2000, 50 * 1024);
        assert_eq!(
            (cut.output_lines, cut.text.len(), cut.by_bytes),
            (2000, 3999, false)
        );
        assert!(!head("x\ny\n", 2, 4).truncated);
        let cut = head("x\ny\nmore", 3, 3);
        assert_eq!((cut.text, cut.by_bytes), ("x\ny", true));
        let cut = head(&dense, 2000, 4);
        assert_eq!((cut.text, cut.by_bytes), ("x\nx", true));
        let long = "日".repeat(100_000);
        let cut = head(&long, 2000, 50 * 1024);
        assert_eq!((cut.text, cut.output_lines, cut.by_bytes), ("", 0, true));
    }
}
