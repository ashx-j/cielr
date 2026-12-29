//! Server-sent events decoder shared by the HTTP model clients and the MCP client.

use std::borrow::Cow;

use memchr::{memchr2, memchr2_iter};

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
    started: bool,
    /// Wire bytes of complete lines in the current event, including discarded lines.
    consumed: usize,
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

/// Count wire bytes independently of the lines the consumer has already drained.
/// A CR ends a line immediately. An optional LF after a blank CR belongs to neither
/// the completed event nor the next one.
struct EventSize {
    bytes: usize,
    partial_line: bool,
    after_cr: bool,
}

impl EventSize {
    fn check(&mut self, chunk: &[u8]) -> Result<(), TooLarge> {
        let mut start = 0;
        for end in memchr2_iter(b'\n', b'\r', chunk) {
            let continuation = self.after_cr && end == start && chunk[end] == b'\n';
            self.after_cr = chunk[end] == b'\r';
            if !continuation || self.bytes != 0 {
                self.bytes += end - start + 1;
                if self.bytes > SSE_EVENT_MAX_BYTES {
                    return Err(TooLarge);
                }
            }
            if !continuation && end == start && !self.partial_line {
                self.bytes = 0;
            }
            self.partial_line = false;
            start = end + 1;
        }
        if start < chunk.len() {
            self.partial_line = true;
            self.after_cr = false;
            self.bytes += chunk.len() - start;
            if self.bytes > SSE_EVENT_MAX_BYTES {
                return Err(TooLarge);
            }
        }
        Ok(())
    }
}

impl SseDecoder {
    /// Adds the next chunk of the body.
    pub fn push(&mut self, mut chunk: &[u8]) -> Result<(), TooLarge> {
        // Until the first mismatch, buf holds only a possible prefix of the BOM.
        if !self.started {
            let remaining = &b"\xef\xbb\xbf"[self.buf.len()..];
            if let Some(rest) = chunk.strip_prefix(remaining) {
                self.buf.clear();
                self.scanned = 0;
                chunk = rest;
            } else if remaining.starts_with(chunk) {
                self.buf.extend_from_slice(chunk);
                return Ok(());
            }
            self.started = true;
        }
        let unread = &self.buf[self.start..];
        // Only look ahead for a boundary when the current event could exceed the cap.
        if self.consumed + unread.len() + chunk.len() > SSE_EVENT_MAX_BYTES {
            let mut size = EventSize {
                bytes: self.consumed,
                after_cr: self.after_cr,
                partial_line: false,
            };
            size.check(unread)?;
            size.check(chunk)?;
        }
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
                    if self.consumed != 0 {
                        self.consumed += 1;
                    }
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
            self.consumed += self.start - line_start;

            if line_start == line_end {
                self.consumed = 0;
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
fn to_text(bytes: &[u8]) -> Cow<'_, str> {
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
    fn only_the_initial_byte_order_mark_is_ignored() {
        let bytes = "\u{feff}data: first\r\n\r\ndata: \u{feff}next\r\n\r\n".as_bytes();
        for split in 0..=bytes.len() {
            let mut decoder = SseDecoder::default();
            let mut events = Vec::new();
            for chunk in [&bytes[..split], &bytes[split..]] {
                decoder.push(chunk).expect("the body fits");
                drain(&mut decoder, &mut events);
            }
            assert_eq!(events, ["first", "\u{feff}next"], "split at {split}");
        }
    }

    #[test]
    fn the_limit_applies_to_each_event_in_a_chunk() {
        let mut bytes = b"data: ".to_vec();
        bytes.resize(SSE_EVENT_MAX_BYTES - 3, b'x');
        bytes.extend_from_slice(b"\n\ndata: next\n\n");
        let mut decoder = SseDecoder::default();
        decoder.push(&bytes).expect("both events fit");
        assert_eq!(decoder.next_event().unwrap().len(), SSE_EVENT_MAX_BYTES - 9);
        assert_eq!(decoder.next_event().as_deref(), Some("next"));
        assert!(decoder.next_event().is_none());
    }

    #[test]
    fn a_line_split_does_not_reset_the_event_limit() {
        let mut decoder = SseDecoder::default();
        let mut bytes = b"data: ".to_vec();
        bytes.resize(SSE_EVENT_MAX_BYTES - 2, b'x');
        bytes.push(b'\n');
        decoder.push(&bytes).expect("the first line fits");
        assert!(decoder.next_event().is_none());
        assert!(decoder.push(b"y\n").is_err());
    }

    #[test]
    fn an_event_past_the_limit_fails() {
        let mut decoder = SseDecoder::default();
        decoder.push(b"data: ").expect("6 bytes fit");
        let big = vec![b'x'; SSE_EVENT_MAX_BYTES];
        assert!(decoder.push(&big).is_err());
    }
}
