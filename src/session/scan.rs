//! Reads the log lines that hold a message, a reasoning item, a tool call or its result. A long
//! thread's log is nearly all such lines, and most of their bytes are strings. `serde_json` steps
//! through a string from escape to escape. This looks at 64 bytes at once.
//!
//! It gives a line up when anything about it is not how `Line::encode` and the providers write it,
//! so what it reads is valid JSON and serde reads the same from it.

use std::arch::x86_64::{
    _mm_cmpeq_epi8, _mm_min_epu8, _mm_movemask_epi8, _mm_set_epi64x, _mm_set1_epi8,
};

use super::record::{Entry, Record, ToolCall, ToolResult};

/// The line's entry. `None` for any other line, also one that is not valid.
pub(super) fn entry(line: &[u8]) -> Option<Entry<&str>> {
    let text = str::from_utf8(line).ok()?;
    let mut scan = Scan { text, at: 0 };
    scan.skip("{\"seq\":")?;
    let seq = scan.integer()?.parse().ok()?;
    scan.skip(",")?;
    let kind = scan.plain_string()?;
    scan.skip(":")?;
    let record = match kind {
        "user" => Record::User(scan.item()?),
        "assistant" => Record::Assistant(scan.item()?),
        "thinking" => Record::Thinking(scan.item()?),
        "tool_call" => {
            scan.skip("{\"callId\":")?;
            let call_id = scan.plain_string()?.to_owned();
            scan.skip(",\"name\":")?;
            let name = scan.plain_string()?.to_owned();
            scan.skip(",\"item\":")?;
            let item = scan.item()?;
            scan.skip("}")?;
            Record::ToolCall(ToolCall {
                call_id,
                name,
                item,
            })
        }
        "tool_result" => {
            scan.skip("{\"callId\":")?;
            let call_id = scan.plain_string()?.to_owned();
            scan.skip(",\"item\":")?;
            let item = scan.item()?;
            let interrupted = scan.skip(",\"interrupted\":true").is_some();
            scan.skip("}")?;
            Record::ToolResult(ToolResult {
                call_id,
                item,
                interrupted,
            })
        }
        _ => return None,
    };
    (scan.rest() == "}\n").then_some(Entry { seq, record })
}

struct Scan<'l> {
    text: &'l str,
    /// Always at the start of a character.
    at: usize,
}

impl<'l> Scan<'l> {
    fn rest(&self) -> &'l str {
        &self.text[self.at..]
    }

    fn next(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip(&mut self, expected: &str) -> Option<()> {
        self.rest().starts_with(expected).then(|| {
            self.at += expected.len();
        })
    }

    fn skip_space(&mut self) {
        while let Some(b' ' | b'\t' | b'\r' | b'\n') = self.next() {
            self.at += 1;
        }
    }

    /// A number without a fraction or an exponent.
    fn integer(&mut self) -> Option<&'l str> {
        let rest = self.rest();
        let digits = rest.strip_prefix('-').unwrap_or(rest);
        let len = digits.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 || len > 1 && digits.starts_with('0') {
            return None;
        }
        let integer = &rest[..rest.len() - digits.len() + len];
        self.at += integer.len();
        let more = matches!(self.next(), Some(b'.' | b'e' | b'E'));
        (!more).then_some(integer)
    }

    /// The text of a string without escapes.
    fn plain_string(&mut self) -> Option<&'l str> {
        let start = self.at + 1;
        self.string()?;
        let text = &self.text[start..self.at - 1];
        (!text.contains('\\')).then_some(text)
    }

    fn string(&mut self) -> Option<()> {
        self.skip("\"")?;
        let bytes = self.text.as_bytes();
        // Whether the byte before `at` is a backslash that escapes the one there.
        let mut escaping = false;
        while self.at < bytes.len() {
            let mut last = [b' '; 64];
            let block = bytes[self.at..].first_chunk().unwrap_or_else(|| {
                last[..bytes.len() - self.at].copy_from_slice(&bytes[self.at..]);
                &last
            });
            let marks = Marks::of(block);
            let escaped = escaped(marks.backslashes, &mut escaping);
            let ends = marks.quotes & !escaped;
            let inside = !ends & ends.wrapping_sub(1);
            if marks.controls & inside != 0 {
                return None;
            }
            let mut left = escaped & inside;
            while left != 0 {
                let after = &bytes[self.at + left.trailing_zeros() as usize..];
                match after.first()? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' if after.get(1..5)?.iter().all(u8::is_ascii_hexdigit) => {}
                    _ => return None,
                }
                left &= left - 1;
            }
            if ends != 0 {
                self.at += ends.trailing_zeros() as usize + 1;
                return Some(());
            }
            self.at += block.len();
        }
        None
    }

    /// A JSON object.
    fn item(&mut self) -> Option<&'l str> {
        let start = self.at;
        // Whether each open bracket is an object's, the innermost in the lowest bit.
        let (mut objects, mut depth) = (0u64, 0);
        if self.next() != Some(b'{') {
            return None;
        }
        loop {
            match self.next()? {
                open @ (b'{' | b'[') => {
                    if depth == u64::BITS {
                        return None;
                    }
                    depth += 1;
                    objects = objects << 1 | u64::from(open == b'{');
                    self.at += 1;
                    self.skip_space();
                    match (open, self.next()?) {
                        (b'{', b'}') | (b'[', b']') => {}
                        (b'{', _) => {
                            self.key()?;
                            continue;
                        }
                        _ => continue,
                    }
                }
                b'"' => self.string()?,
                b't' => self.skip("true")?,
                b'f' => self.skip("false")?,
                b'n' => self.skip("null")?,
                _ => drop(self.integer()?),
            }
            loop {
                self.skip_space();
                let in_object = objects & 1 == 1;
                match self.next()? {
                    b',' => {
                        self.at += 1;
                        self.skip_space();
                        if in_object {
                            self.key()?;
                        }
                        break;
                    }
                    close @ (b'}' | b']') if in_object == (close == b'}') => {
                        self.at += 1;
                        depth -= 1;
                        objects >>= 1;
                        if depth == 0 {
                            return Some(&self.text[start..self.at]);
                        }
                    }
                    _ => return None,
                }
            }
        }
    }

    /// The key of an object's entry, up to its value.
    fn key(&mut self) -> Option<()> {
        self.string()?;
        self.skip_space();
        self.skip(":")?;
        self.skip_space();
        Some(())
    }
}

/// Where a block of 64 bytes has a character that means something in a string, a bit for each byte
/// and the first byte's lowest.
struct Marks {
    quotes: u64,
    backslashes: u64,
    /// JSON allows none in a string.
    controls: u64,
}

impl Marks {
    fn of(block: &[u8; 64]) -> Marks {
        // SAFETY: every x86_64 processor has SSE2.
        unsafe { Marks::with_sse2(block) }
    }

    #[target_feature(enable = "sse2")]
    fn with_sse2(block: &[u8; 64]) -> Marks {
        let mut marks = Marks {
            quotes: 0,
            backslashes: 0,
            controls: 0,
        };
        let (sixteens, _) = block.as_chunks::<16>();
        for sixteen in sixteens.iter().rev() {
            let sixteen = u128::from_le_bytes(*sixteen);
            let sixteen = _mm_set_epi64x((sixteen >> 64) as i64, sixteen as i64);
            let add = |to: &mut u64, found| {
                *to = *to << 16 | u64::from(_mm_movemask_epi8(found) as u16);
            };
            let is = |byte: u8| _mm_cmpeq_epi8(sixteen, _mm_set1_epi8(byte as i8));
            add(&mut marks.quotes, is(b'"'));
            add(&mut marks.backslashes, is(b'\\'));
            let low = _mm_min_epu8(sixteen, _mm_set1_epi8(0x1f));
            add(&mut marks.controls, _mm_cmpeq_epi8(sixteen, low));
        }
        marks
    }
}

/// The bytes of a block that a backslash before them escapes. In a run of backslashes every second
/// one is escaped, so what follows a run is escaped when its length is odd. An addition carries
/// through each run that starts at an odd place, which tells the 2 kinds of runs apart.
/// `escaping` says it for the first byte, and is set for that of the next block.
fn escaped(backslashes: u64, escaping: &mut bool) -> u64 {
    const EVEN: u64 = 0x5555_5555_5555_5555;
    let first = u64::from(*escaping);
    let backslashes = backslashes & !first;
    let after = backslashes << 1 | first;
    let odd_starts = backslashes & !EVEN & !after;
    let (carried, ends_escaping) = odd_starts.overflowing_add(backslashes);
    *escaping = ends_escaping;
    (EVEN ^ (carried << 1)) & after
}

#[cfg(test)]
mod tests {
    use serde_json::value::RawValue;

    use super::entry;
    use crate::session::record::Entry;

    fn with_serde(line: &[u8]) -> Option<String> {
        let Entry { seq, record } = serde_json::from_slice::<Entry<&RawValue>>(line).ok()?;
        Some(format!("{seq} {:?}", record.map(|_, item| item.get())))
    }

    fn scanned(line: &[u8]) -> Option<String> {
        entry(line).map(|Entry { seq, record }| format!("{seq} {record:?}"))
    }

    /// Lines whose strings have escapes and their end at every place of a block.
    fn lines() -> Vec<String> {
        let pad = |len: usize| "x".repeat(len);
        let blocks = (0..70).flat_map(|len| {
            let text = format!(r#"{}\"\\\u001bü\n{}"#, pad(len), pad(140 - len));
            [
                format!(r#"{{"role":"user","content":"{text}"}}"#),
                format!(r#"{{"a":["{}","{text}"]}}"#, pad(len)),
            ]
        });
        let others = [
            r#"{}"#,
            r#"{ "a" : [ 1 , -20 , 0 ] , "b" : { } , "c" : [ ] , "d":[[{"e":null}]] }"#,
            r#"{"a":true,"b":false,"c":[{"d":""},{"":"\ud800\/\b\f\r\t"}]}"#,
        ];
        let items = blocks.chain(others.map(str::to_owned));
        let line = |item: String| {
            [
                format!(r#"{{"seq":1,"user":{item}}}"#),
                format!(r#"{{"seq":20,"assistant":{item}}}"#),
                format!(r#"{{"seq":300,"thinking":{item}}}"#),
                format!(r#"{{"seq":4,"tool_call":{{"callId":"c","name":"read","item":{item}}}}}"#),
                format!(r#"{{"seq":5,"tool_result":{{"callId":"c","item":{item}}}}}"#),
                format!(
                    r#"{{"seq":6,"tool_result":{{"callId":"","item":{item},"interrupted":true}}}}"#
                ),
            ]
            .map(|line| line + "\n")
        };
        items.flat_map(line).collect()
    }

    #[test]
    fn a_line_reads_as_with_serde() {
        for line in lines() {
            let read = scanned(line.as_bytes());
            assert!(read.is_some(), "{line}");
            assert_eq!(read, with_serde(line.as_bytes()));
        }
    }

    #[test]
    fn a_changed_line_reads_as_with_serde_or_not_at_all() {
        let check = |line: &[u8]| {
            if let Some(read) = scanned(line) {
                let text = String::from_utf8_lossy(line);
                assert_eq!(Some(read), with_serde(line), "{text}");
            }
        };
        let lines = lines();
        for line in lines.iter().step_by(97).chain(&lines[lines.len() - 18..]) {
            let line = line.as_bytes();
            for at in 0..line.len() {
                check(&line[..at]);
                check(&[&line[..at], &line[at + 1..]].concat());
                for other in *b"\"\\{}[]:, \n\x01\xff\xc3x0-.eu" {
                    check(&[&line[..at], &[other], &line[at + 1..]].concat());
                    check(&[&line[..at], &[other], &line[at..]].concat());
                }
            }
        }
    }
}
