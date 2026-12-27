//! Server-sent events decoder shared by the HTTP model clients and the MCP client.

use std::borrow::Cow;

use memchr::memchr2;

use crate::limits::SSE_EVENT_MAX_BYTES;

/// Decodes a `text/event-stream` body into the `data` of each event. A client feeds it each
/// chunk of the body with `push`, then calls `next_event` until it returns `None`.
///
/// It handles LF, CRLF and CR line ends (also split across chunks), a UTF-8 character split
/// across chunks, several `data:` lines per event (joined with `\n`) and comment lines. The
/// model APIs and MCP put each event's type inside its JSON, so `event:`, `id:` and `retry:`
/// lines are skipped. An event still open when the body ends is dropped, as the SSE spec says.
/// An event whose data is empty is skipped too: both send JSON, so it carries nothing.
#[derive(Default)]
pub struct SseDecoder {
    /// Bytes received and not yet dropped. Lines before `start` are read, except the one
    /// `data` may point into.
    buf: Vec<u8>,
    /// First byte of `buf` not yet split into a line.
    start: usize,
    /// `buf[start..scanned]` holds no line end, so the next search starts at `scanned`.
    scanned: usize,
    /// The last line ended with CR, so a LF at `start` belongs to it.
    after_cr: bool,
    data: Data,
    /// `data` was handed out, so the next call starts a new event.
    dispatched: bool,
}

/// The `data` of the event being read. A single line stays where it is in `buf`, so a large
/// event (a tool call that writes a file) is not copied.
#[derive(Default)]
enum Data {
    #[default]
    None,
    Line(usize, usize),
    Joined(String),
}

/// An event or line grew past `SSE_EVENT_MAX_BYTES`. The request fails.
#[derive(Debug)]
pub struct TooLarge;

impl SseDecoder {
    /// Adds the next chunk of the body.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), TooLarge> {
        let keep = match self.data {
            Data::Line(from, _) => from,
            _ => self.start,
        };
        if keep > 0 {
            self.buf.drain(..keep);
            self.start -= keep;
            self.scanned = self.scanned.saturating_sub(keep);
            if let Data::Line(from, to) = &mut self.data {
                *from -= keep;
                *to -= keep;
            }
        }
        let held = match &self.data {
            Data::Joined(text) => text.len(),
            _ => 0,
        };
        if self.buf.len() + chunk.len() + held > SSE_EVENT_MAX_BYTES {
            return Err(TooLarge);
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    /// The data of the next complete event, or `None` until more bytes arrive. Events with no
    /// `data` line, or a single empty one, are skipped.
    pub fn next_event(&mut self) -> Option<Cow<'_, str>> {
        if self.dispatched {
            self.dispatched = false;
            self.data = Data::None;
        }
        loop {
            if self.after_cr && self.start < self.buf.len() {
                self.after_cr = false;
                if self.buf[self.start] == b'\n' {
                    self.start += 1;
                }
            }
            self.scanned = self.scanned.max(self.start);
            let found = memchr2(b'\n', b'\r', &self.buf[self.scanned..]);
            let Some(offset) = found else {
                self.scanned = self.buf.len();
                return None;
            };
            let (line_start, line_end) = (self.start, self.scanned + offset);
            self.after_cr = self.buf[line_end] == b'\r';
            self.start = line_end + 1;

            if line_start == line_end {
                match self.data {
                    Data::None => continue,
                    Data::Line(from, to) if from == to => {
                        self.data = Data::None;
                        continue;
                    }
                    _ => {}
                }
                self.dispatched = true;
                return Some(match &self.data {
                    Data::Line(from, to) => to_text(&self.buf[*from..*to]),
                    Data::Joined(text) => Cow::Borrowed(text.as_str()),
                    Data::None => unreachable!("checked above"),
                });
            }
            let line = &self.buf[line_start..line_end];
            let (field, value_start) = match line.iter().position(|&b| b == b':') {
                Some(0) => continue,
                Some(colon) => {
                    let skip = usize::from(line.get(colon + 1) == Some(&b' '));
                    (&line[..colon], line_start + colon + 1 + skip)
                }
                None => (line, line_end),
            };
            if field != b"data" {
                continue;
            }
            self.data = match std::mem::take(&mut self.data) {
                Data::None => Data::Line(value_start, line_end),
                Data::Line(from, to) => {
                    let mut text = to_text(&self.buf[from..to]).into_owned();
                    text.push('\n');
                    text.push_str(&to_text(&self.buf[value_start..line_end]));
                    Data::Joined(text)
                }
                Data::Joined(mut text) => {
                    text.push('\n');
                    text.push_str(&to_text(&self.buf[value_start..line_end]));
                    Data::Joined(text)
                }
            };
        }
    }
}

/// `String::from_utf8_lossy`, which looks at each byte alone. `from_utf8` takes 16 of ASCII at once.
pub(super) fn to_text(bytes: &[u8]) -> Cow<'_, str> {
    str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_text_gives_what_from_utf8_lossy_gives() {
        let mut state = 1u64;
        let mut random = |below: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 33) as usize % below
        };
        // Whole characters, their first bytes alone, and bytes that no text has.
        let parts: [&[u8]; 9] = [
            b"a",
            b"data: {}",
            "é".as_bytes(),
            "日".as_bytes(),
            "😀".as_bytes(),
            b"\xe6\x97",
            b"\xf0\x9f\x98",
            b"\x80",
            b"\xff",
        ];
        for round in 0..100_000 {
            // Every second text is valid.
            let kinds = if round % 2 == 0 { 5 } else { parts.len() };
            let bytes: Vec<u8> = (0..random(40))
                .flat_map(|_| parts[random(kinds)].to_vec())
                .collect();
            let text = to_text(&bytes);
            assert_eq!(text, String::from_utf8_lossy(&bytes));
            assert_eq!(
                matches!(text, Cow::Borrowed(_)),
                str::from_utf8(&bytes).is_ok()
            );

            let bytes: Vec<u8> = (0..random(12)).map(|_| random(256) as u8).collect();
            assert_eq!(to_text(&bytes), String::from_utf8_lossy(&bytes));
        }
    }

    fn drain(decoder: &mut SseDecoder, out: &mut Vec<String>) {
        while let Some(data) = decoder.next_event() {
            out.push(data.into_owned());
        }
    }

    #[test]
    fn crlf_split_utf8_and_multiline_data_decode() {
        let body = ": keep-alive\r\nevent: response.output_text.delta\r\ndata: {\"delta\":\"caf\u{e9}\"}\r\n\r\n\
                    data: first\r\ndata:second\r\nid: 7\r\n\r\ndata: last\r\r";
        let bytes = body.as_bytes();
        // Split inside the 2 bytes of "é" and between the CR and LF of a line end.
        let e_acute = body.find('\u{e9}').expect("the body has é");
        let crlf = body.find("\r\n\r\ndata: first").expect("the body has CRLF") + 1;
        let mut decoder = SseDecoder::default();
        let mut events = Vec::new();
        for chunk in [
            &bytes[..e_acute + 1],
            &bytes[e_acute + 1..crlf],
            &bytes[crlf..],
        ] {
            decoder.push(chunk).expect("the body fits");
            drain(&mut decoder, &mut events);
        }
        assert_eq!(
            events,
            ["{\"delta\":\"caf\u{e9}\"}", "first\nsecond", "last"]
        );
    }

    #[test]
    fn an_event_with_empty_data_is_skipped() {
        let mut decoder = SseDecoder::default();
        decoder
            .push(b"data:\n\ndata: \n\ndata: {}\n\n")
            .expect("the body fits");
        let mut events = Vec::new();
        drain(&mut decoder, &mut events);
        assert_eq!(events, ["{}"]);
    }

    #[test]
    fn an_event_past_the_limit_fails() {
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: ").expect("6 bytes fit");
        let big = vec![b'x'; SSE_EVENT_MAX_BYTES];
        assert!(decoder.push(&big).is_err());
    }
}
