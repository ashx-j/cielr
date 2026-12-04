//! The small YAML frontmatter of a skill's `SKILL.md` or a user command's file, parsed by hand
//! for the few fields cielR reads.
//!
//! Accepted syntax:
//! - The file starts with a `---` line (after an optional BOM) and the frontmatter ends at the
//!   next `---` line. Without both lines the file has no frontmatter, and all of it is the body.
//!   A `---` line that nothing closes marks the file `unclosed`.
//! - A field is a line `key: value` that starts at column 0. Other keys, `#` comment lines and
//!   indented lines under other keys are skipped.
//! - A value in matching `"` or `'` quotes loses them. In `"` quotes `\"` and `\\` are
//!   unescaped, in `'` quotes `''` becomes `'`. A plain value is taken as written, a ` #` in it
//!   included.
//! - Indented lines after a field continue its value, joined with spaces. A value of `|` or `>`
//!   (with any chomping sign) is a block made only of those lines, joined the same way.

/// The fields cielR reads. Each is `None` when missing or empty.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Frontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    /// Claude Code's hint for the text a command takes after its name.
    pub argument_hint: Option<String>,
    /// The file starts with a `---` line that no `---` line closes. The fields are then `None`.
    pub unclosed: bool,
}

/// Splits a file's text into its frontmatter and its body, the text after the closing `---`.
pub fn split(text: &str) -> (Frontmatter, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next().filter(|line| line.trim_end() == "---") else {
        return (Frontmatter::default(), text);
    };
    let mut fields = Vec::new();
    let mut end = first.len();
    for line in lines {
        end += line.len();
        if line.trim_end() == "---" {
            return (parse(&fields), &text[end..]);
        }
        fields.push(line.trim_end());
    }
    let unclosed = Frontmatter {
        unclosed: true,
        ..Frontmatter::default()
    };
    (unclosed, text)
}

/// Reads the fields from the frontmatter's lines, without line ends.
fn parse(lines: &[&str]) -> Frontmatter {
    let mut found = Frontmatter::default();
    let mut index = 0;
    while let Some(line) = lines.get(index) {
        index += 1;
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let slot = match key {
            "name" => &mut found.name,
            "description" => &mut found.description,
            "argument-hint" => &mut found.argument_hint,
            _ => continue,
        };
        let mut parts = Vec::new();
        let value = value.trim();
        if !value.starts_with(['|', '>']) {
            parts.push(unquote(value));
        }
        while let Some(next) = lines.get(index)
            && (next.starts_with([' ', '\t']) || next.is_empty())
        {
            parts.push(next.trim().to_owned());
            index += 1;
        }
        parts.retain(|part| !part.is_empty());
        let joined = parts.join(" ");
        *slot = (!joined.is_empty()).then_some(joined);
    }
    found
}

/// A value without its matching quotes, unescaped.
fn unquote(value: &str) -> String {
    if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if let Some(inner) = value
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    value.to_owned()
}
