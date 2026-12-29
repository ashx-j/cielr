//! Matches lines against the patterns of `reference/wire/`, by the rules of "Wire fixtures" in
//! `reference/contract.md`.
//!
//! One `Bindings` lives for one fixture file, and every line of the file goes through
//! `check(pattern, actual)` in order, so a placeholder bound on one line holds on the next.
//! The pattern is the fixture's message. The actual line is:
//! - in `wire_tests`, the fixture's line read into cielR's types and written back. A field the
//!   types lack or name differently fails, and each placeholder binds to its own text.
//! - in `tests`' replay, the line the running `cielr acp` wrote, so each placeholder binds to
//!   the real id. The replay fills the placeholders of the client's lines from `value`.

use std::collections::HashMap;

use serde_json::Value;

const ANY: &str = "<any>";

/// The placeholder bindings of one fixture file.
#[derive(Default)]
pub struct Bindings {
    /// `kind:label` to its value.
    values: HashMap<String, Value>,
    /// `kind` and a value's JSON text to the label bound to it, so 2 labels of a kind differ.
    labels: HashMap<(String, String), String>,
    estimates: HashMap<String, (u64, u64)>,
}

impl Bindings {
    // The summary's estimate varies per run, but its turn marker must repeat both counts.
    pub(super) fn estimate(&mut self, message: &Value) -> Result<u64, String> {
        let params = &message["params"];
        let meta = &params["_meta"]["cielr"];
        let update = &params["update"];
        let turn = meta["turnId"].as_str().ok_or("estimate without a turn")?;
        let used = update["used"].as_u64().ok_or("estimate without used")?;
        let size = update["size"].as_u64().ok_or("estimate without size")?;
        if meta["turnEnd"] == true {
            let previous = self.estimates.remove(turn);
            if previous != Some((used, size)) {
                return Err(format!(
                    "{turn} ended with ({used}, {size}), expected {previous:?}"
                ));
            }
        } else {
            self.estimates.insert(turn.to_owned(), (used, size));
        }
        Ok(used)
    }

    /// The value `<kind:label>` is bound to, by its `kind:label`.
    pub fn value(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    /// Checks `actual` against `pattern`: the same key sets and values, with placeholders
    /// matched and bound. Bindings made before a failure stay.
    pub fn check(&mut self, pattern: &Value, actual: &Value) -> Result<(), String> {
        self.walk(pattern, actual, "")
    }

    fn walk(&mut self, pattern: &Value, actual: &Value, path: &str) -> Result<(), String> {
        let mismatch = || format!("{path}: expected {pattern}, got {actual}");
        match (pattern, actual) {
            (Value::String(p), _) if p == ANY => Ok(()),
            (Value::String(p), _) if let Some((kind, label)) = named(p) => self
                .bind(kind, label, actual)
                .map_err(|error| format!("{path}: {error}")),
            (Value::String(p), Value::String(a)) if p.contains('<') => {
                let segments = segments(p);
                let mut captured = Vec::new();
                if !self.match_text(&segments, a, &mut captured) {
                    return Err(mismatch());
                }
                for (label, text) in captured {
                    self.bind("text", label, &Value::from(text))
                        .map_err(|error| format!("{path}: {error}"))?;
                }
                Ok(())
            }
            (Value::Object(p), Value::Object(a)) => {
                let missing: Vec<_> = p.keys().filter(|k| !a.contains_key(*k)).collect();
                let extra: Vec<_> = a.keys().filter(|k| !p.contains_key(*k)).collect();
                if !missing.is_empty() || !extra.is_empty() {
                    return Err(format!(
                        "{path}: missing keys {missing:?}, extra keys {extra:?}"
                    ));
                }
                for (key, p) in p {
                    self.walk(p, &a[key], &format!("{path}/{key}"))?;
                }
                Ok(())
            }
            (Value::Array(p), Value::Array(a)) if p.len() == a.len() => {
                for (index, (p, a)) in p.iter().zip(a).enumerate() {
                    self.walk(p, a, &format!("{path}/{index}"))?;
                }
                Ok(())
            }
            _ if pattern == actual => Ok(()),
            _ => Err(mismatch()),
        }
    }

    /// Binds `<kind:label>` to `value` at its first use. A later use must find the same value,
    /// and no other label of the kind may hold it.
    fn bind(&mut self, kind: &str, label: &str, value: &Value) -> Result<(), String> {
        let name = format!("{kind}:{label}");
        if let Some(bound) = self.values.get(&name) {
            return match bound == value {
                true => Ok(()),
                false => Err(format!("<{name}> is {bound} but here {value}")),
            };
        }
        let key = (kind.to_owned(), value.to_string());
        if let Some(other) = self.labels.get(&key) {
            return Err(format!(
                "<{name}> has the value of <{kind}:{other}>, {value}"
            ));
        }
        self.labels.insert(key, label.to_owned());
        self.values.insert(name, value.clone());
        Ok(())
    }

    /// Whether `text` matches `segments` whole. `<any>` and an unbound `<text:label>` match any
    /// run of characters. The labels bound on the way are pushed to `captured`.
    fn match_text<'p, 't>(
        &self,
        segments: &[Segment<'p>],
        text: &'t str,
        captured: &mut Vec<(&'p str, &'t str)>,
    ) -> bool {
        let Some((first, rest)) = segments.split_first() else {
            return text.is_empty();
        };
        let label = match first {
            Segment::Literal(literal) => {
                return text
                    .strip_prefix(literal)
                    .is_some_and(|text| self.match_text(rest, text, captured));
            }
            Segment::Any => None,
            Segment::Text(label) => Some(*label),
        };
        let bound = label.and_then(|label| {
            let earlier = captured.iter().find(|(l, _)| *l == label).map(|(_, t)| *t);
            earlier.or_else(|| self.values.get(&format!("text:{label}"))?.as_str())
        });
        if let Some(bound) = bound {
            return text
                .strip_prefix(bound)
                .is_some_and(|text| self.match_text(rest, text, captured));
        }
        let splits = text.char_indices().map(|(i, _)| i).chain([text.len()]);
        for split in splits {
            if let Some(label) = label {
                let candidate = &text[..split];
                if captured.iter().any(|(_, value)| *value == candidate)
                    || self
                        .values
                        .iter()
                        .any(|(name, value)| name.starts_with("text:") && value == candidate)
                {
                    continue;
                }
                captured.push((label, candidate));
            }
            if self.match_text(rest, &text[split..], captured) {
                return true;
            }
            if label.is_some() {
                captured.pop();
            }
        }
        false
    }
}

/// A part of a pattern string.
enum Segment<'p> {
    Literal(&'p str),
    Any,
    Text(&'p str),
}

/// Splits a pattern string at its `<any>` and `<text:label>` placeholders. Any other `<...>`,
/// such as Ciel's `<user_request>`, is literal text.
fn segments(pattern: &str) -> Vec<Segment<'_>> {
    let mut segments = Vec::new();
    let mut literal_start = 0;
    let mut at = 0;
    while let Some(offset) = pattern[at..].find('<') {
        let start = at + offset;
        let rest = &pattern[start..];
        let placeholder = if rest.starts_with(ANY) {
            Some((Segment::Any, ANY.len()))
        } else {
            rest.find('>')
                .and_then(|end| named(&rest[..=end]).filter(|(kind, _)| *kind == "text"))
                .map(|(_, label)| (Segment::Text(label), "<text:>".len() + label.len()))
        };
        match placeholder {
            Some((segment, len)) => {
                if literal_start < start {
                    segments.push(Segment::Literal(&pattern[literal_start..start]));
                }
                segments.push(segment);
                at = start + len;
                literal_start = at;
            }
            None => at = start + 1,
        }
    }
    if literal_start < pattern.len() {
        segments.push(Segment::Literal(&pattern[literal_start..]));
    }
    segments
}

/// `("session", "main")` for `"<session:main>"`: a whole value that is a named placeholder.
pub(super) fn named(text: &str) -> Option<(&str, &str)> {
    let (kind, label) = text.strip_prefix('<')?.strip_suffix('>')?.split_once(':')?;
    let word = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    (word(kind) && word(label)).then_some((kind, label))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Bindings;

    #[test]
    fn named_placeholders_bind_once_and_differ_by_label() {
        let mut bindings = Bindings::default();
        assert!(bindings.check(&json!("<turn:1>"), &json!("a")).is_ok());
        assert!(bindings.check(&json!("<turn:1>"), &json!("a")).is_ok());
        assert!(bindings.check(&json!("<turn:1>"), &json!("b")).is_err());
        assert!(bindings.check(&json!("<turn:2>"), &json!("a")).is_err());
        assert!(bindings.check(&json!("<tool:1>"), &json!("a")).is_ok());
    }

    #[test]
    fn placeholders_inside_strings_are_anchored_and_text_binds() {
        let mut bindings = Bindings::default();
        let path = json!("<any>/README.md");
        assert!(bindings.check(&path, &json!("/w/README.md")).is_ok());
        assert!(bindings.check(&path, &json!("/w/README.md.bak")).is_err());
        let notes = json!("<a>\n<text:notes>\n</a>");
        assert!(bindings.check(&notes, &json!("<a>\nx y\n</a>")).is_ok());
        assert!(bindings.check(&notes, &json!("<a>\nx z\n</a>")).is_err());
    }

    #[test]
    fn text_splits_skip_values_of_earlier_and_pending_labels() {
        let mut bindings = Bindings::default();
        bindings
            .check(&json!("<text:first>"), &json!("one"))
            .unwrap();
        let pattern = json!("file <text:second> / <any>");
        assert!(bindings.check(&pattern, &json!("file one / tail")).is_err());
        bindings
            .check(&pattern, &json!("file one / two / tail"))
            .unwrap();
        assert_eq!(bindings.value("text:second"), Some(&json!("one / two")));

        let mut bindings = Bindings::default();
        bindings
            .check(
                &json!("<text:a> | <text:b> / <any>"),
                &json!("x | x / y / z"),
            )
            .unwrap();
        assert_eq!(bindings.value("text:b"), Some(&json!("x / y")));
    }

    #[test]
    fn key_sets_match_exactly() {
        let mut bindings = Bindings::default();
        assert!(bindings.check(&json!({"a": null}), &json!({})).is_err());
        assert!(
            bindings
                .check(&json!({"a": 1}), &json!({"a": 1, "b": 2}))
                .is_err()
        );
        assert!(
            bindings
                .check(&json!({"a": "<any>"}), &json!({"a": [1]}))
                .is_ok()
        );
    }
}
