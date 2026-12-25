//! Reads the log lines that hold a message, a reasoning item, a tool call or its result. A long
//! thread's log is nearly all such lines, and most of their bytes are strings. `serde_json` steps
//! through a string from escape to escape. This looks at 64 bytes at once.
//!
//! The same pass finds the line's end, checks its UTF-8 and notices what `LogItem` asks about an item.
//!
//! It gives a line up when anything about it is not how `Line::encode` and the providers write it,
//! so what it reads is valid JSON and serde reads the same from it.

use std::arch::x86_64::{
    _mm_cmpeq_epi8, _mm_min_epu8, _mm_movemask_epi8, _mm_set_epi64x, _mm_set1_epi8,
};

use super::record::{Entry, Record, ToolCall, ToolResult, is_telling};

/// A request item of a line.
pub(super) struct Item<'l> {
    /// UTF-8.
    pub json: &'l [u8],
    /// `is_telling` for one of its strings.
    pub telling: bool,
}

/// The entry of the line at the start of `log`, and the line's length. `None` for any other line,
/// also one that is not valid or whose end `log` does not have.
pub(super) fn entry(log: &[u8]) -> Option<(Entry<Item<'_>>, usize)> {
    let mut scan = Scan {
        bytes: log,
        at: 0,
        ascii: true,
        telling: false,
    };
    scan.skip("{\"seq\":")?;
    let seq = str::from_utf8(scan.integer()?).ok()?.parse().ok()?;
    scan.skip(",")?;
    let kind = scan.plain_string()?;
    scan.skip(":")?;
    let record = match kind {
        b"user" => Record::User(scan.item()?),
        b"assistant" => Record::Assistant(scan.item()?),
        b"thinking" => Record::Thinking(scan.item()?),
        b"tool_call" => {
            scan.skip("{\"callId\":")?;
            let call_id = str::from_utf8(scan.plain_string()?).ok()?.to_owned();
            scan.skip(",\"name\":")?;
            let name = str::from_utf8(scan.plain_string()?).ok()?.to_owned();
            scan.skip(",\"item\":")?;
            let item = scan.item()?;
            scan.skip("}")?;
            Record::ToolCall(ToolCall {
                call_id,
                name,
                item,
            })
        }
        b"tool_result" => {
            scan.skip("{\"callId\":")?;
            let call_id = str::from_utf8(scan.plain_string()?).ok()?.to_owned();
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
    scan.skip("}\n")?;
    let line = &log[..scan.at];
    (scan.ascii || str::from_utf8(line).is_ok()).then_some((Entry { seq, record }, line.len()))
}

struct Scan<'l> {
    bytes: &'l [u8],
    at: usize,
    /// No string so far has a character that is not ASCII. Nothing outside of strings has one.
    ascii: bool,
    /// `is_telling` for a string so far.
    telling: bool,
}

impl<'l> Scan<'l> {
    fn rest(&self) -> &'l [u8] {
        &self.bytes[self.at..]
    }

    fn next(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn skip(&mut self, expected: &str) -> Option<()> {
        self.rest().starts_with(expected.as_bytes()).then(|| {
            self.at += expected.len();
        })
    }

    /// Any space but a newline, which ends the line.
    fn skip_space(&mut self) {
        while let Some(b' ' | b'\t' | b'\r') = self.next() {
            self.at += 1;
        }
    }

    /// A number without a fraction or an exponent.
    fn integer(&mut self) -> Option<&'l [u8]> {
        let rest = self.rest();
        let digits = rest.strip_prefix(b"-").unwrap_or(rest);
        let len = digits
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if len == 0 || len > 1 && digits.starts_with(b"0") {
            return None;
        }
        let integer = &rest[..rest.len() - digits.len() + len];
        self.at += integer.len();
        let more = matches!(self.next(), Some(b'.' | b'e' | b'E'));
        (!more).then_some(integer)
    }

    /// The text of a string without escapes.
    fn plain_string(&mut self) -> Option<&'l [u8]> {
        let text = self.string()?;
        (!text.contains(&b'\\')).then_some(text)
    }

    /// The text of a string, as it is in the line.
    fn string(&mut self) -> Option<&'l [u8]> {
        self.skip("\"")?;
        let (bytes, start) = (self.bytes, self.at);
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
            self.ascii &= marks.high & inside == 0;
            // Nearly all escapes are one of these 3.
            let mut left = escaped & inside & !(marks.quotes | marks.backslashes | marks.newlines);
            while left != 0 {
                let after = &bytes[self.at + left.trailing_zeros() as usize..];
                match after.first()? {
                    b'/' | b'b' | b'f' | b'r' | b't' => {}
                    b'u' if after.get(1..5)?.iter().all(u8::is_ascii_hexdigit) => {}
                    _ => return None,
                }
                left &= left - 1;
            }
            if ends != 0 {
                let end = self.at + ends.trailing_zeros() as usize;
                self.at = end + 1;
                return Some(&bytes[start..end]);
            }
            self.at += block.len();
        }
        None
    }

    /// A JSON object.
    fn item(&mut self) -> Option<Item<'l>> {
        let start = self.at;
        self.telling = false;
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
                b'"' => self.telling_string()?,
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
                            return Some(Item {
                                json: &self.bytes[start..self.at],
                                telling: self.telling,
                            });
                        }
                    }
                    _ => return None,
                }
            }
        }
    }

    fn telling_string(&mut self) -> Option<()> {
        let text = self.string()?;
        self.telling |= is_telling(text);
        Some(())
    }

    /// The key of an object's entry, up to its value.
    fn key(&mut self) -> Option<()> {
        self.telling_string()?;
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
    /// The letter of the escape of a newline.
    newlines: u64,
    /// JSON allows none in a string.
    controls: u64,
    /// Part of a character that is not ASCII.
    high: u64,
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
            newlines: 0,
            controls: 0,
            high: 0,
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
            add(&mut marks.newlines, is(b'n'));
            add(&mut marks.high, sixteen);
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

    use crate::session::record::{Body, Entry, LogItem};

    /// Where the lines are in their log.
    const AT: u64 = 7;

    fn with_serde(line: &[u8]) -> Option<String> {
        let Entry { seq, record } = serde_json::from_slice::<Entry<&RawValue>>(line).ok()?;
        Some(format!("{seq} {:?}", LogItem::loaded(record, line, AT)))
    }

    fn scanned(log: &[u8]) -> Option<(String, usize)> {
        let (Entry { seq, record }, len) = LogItem::scanned(log, AT)?;
        Some((format!("{seq} {record:?}"), len))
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
            r#"{"role":"developer","content":[{"text":"<environment>\nü"}]}"#,
            r#"{"role":"developer","content":[{"text":"\u003cenvironment>"},{"text":"a <environment>"}]}"#,
            r#"{"role":"user","content":[{"text":"<environment>"},{"text":"\"blob\":"}]}"#,
            r#"{"output":[{"blob":"1.png"},{"text":"a","blob":"2.png"}]}"#,
            r#"{"type":"server_tool_use","blob":1}"#,
            r#"{"a":{"type":"tool_search_tool_result"}}"#,
            r#"{"text":"a \"server_tool_use"}"#,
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
            let read = with_serde(line.as_bytes()).unwrap();
            let read = Some((read, line.len()));
            assert_eq!(scanned(line.as_bytes()), read, "{line}");
            let log = line.repeat(2);
            assert_eq!(scanned(log.as_bytes()), read, "{line}");
        }
    }

    #[test]
    fn a_line_without_its_end_reads_not_at_all() {
        for line in lines().iter().step_by(13) {
            for end in 0..line.len() {
                assert_eq!(scanned(&line.as_bytes()[..end]), None, "{line}");
            }
        }
    }

    #[test]
    fn a_changed_line_reads_as_with_serde_or_not_at_all() {
        let check = |log: &[u8]| {
            if let Some((read, len)) = scanned(log) {
                let line = log.split_inclusive(|byte| *byte == b'\n').next().unwrap();
                let text = String::from_utf8_lossy(log);
                assert_eq!((Some(read), len), (with_serde(line), line.len()), "{text}");
            }
        };
        let lines = lines();
        for line in lines.iter().step_by(97).chain(&lines[lines.len() - 60..]) {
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
