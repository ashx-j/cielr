//! Server-sent events decoder shared by the HTTP model clients and the MCP client.

use std::borrow::Cow;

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
            let found = line_end(&self.buf[self.scanned..]);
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
                    Data::Line(from, to) => lossy(&self.buf[*from..*to]),
                    Data::Joined(text) => Cow::Borrowed(text.as_str()),
                    Data::None => unreachable!("checked above"),
                });
            }
            let value_start = match self.buf[line_start..line_end].strip_prefix(b"data") {
                Some([]) => line_end,
                Some([b':', b' ', ..]) => line_start + 6,
                Some([b':', ..]) => line_start + 5,
                _ => continue,
            };
            self.data = match std::mem::take(&mut self.data) {
                Data::None => Data::Line(value_start, line_end),
                Data::Line(from, to) => {
                    let mut text = lossy(&self.buf[from..to]).into_owned();
                    text.push('\n');
                    text.push_str(&lossy(&self.buf[value_start..line_end]));
                    Data::Joined(text)
                }
                Data::Joined(mut text) => {
                    text.push('\n');
                    text.push_str(&lossy(&self.buf[value_start..line_end]));
                    Data::Joined(text)
                }
            };
        }
    }
}

/// The first LF or CR of `bytes`. Counts the ones of a whole block first, which the compiler turns
/// into vector instructions.
fn line_end(bytes: &[u8]) -> Option<usize> {
    let ends = |byte: &u8| (*byte == b'\n') | (*byte == b'\r');
    let (blocks, _) = bytes.as_chunks::<32>();
    let clear = (blocks.iter())
        .take_while(|block| block.iter().map(|byte| u8::from(ends(byte))).sum::<u8>() == 0)
        .count();
    let from = clear * 32;
    let offset = bytes[from..].iter().position(ends)?;
    Some(from + offset)
}

/// `String::from_utf8_lossy`, which reads valid text a byte at a time, after a faster check.
fn lossy(bytes: &[u8]) -> Cow<'_, str> {
    str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn events_decode_the_same_however_the_body_is_split() {
        let long = "x".repeat(70);
        let body = format!(
            "event: a\r\ndata: {{\"delta\":\"{long}\"}}\r\n\r\ndata\ndata:b\ndatum: c\n\n\
             : {long}\ndata: \u{e9}{long}\rid: 7\r\r"
        );
        let (bytes, mut whole) = (body.as_bytes(), Vec::new());
        let mut decoder = SseDecoder::default();
        decoder.push(bytes).expect("the body fits");
        drain(&mut decoder, &mut whole);
        let first = format!("{{\"delta\":\"{long}\"}}");
        assert_eq!(whole, [first, "\nb".to_owned(), format!("\u{e9}{long}")]);
        for size in 1..bytes.len() {
            let (mut decoder, mut events) = (SseDecoder::default(), Vec::new());
            for chunk in bytes.chunks(size) {
                decoder.push(chunk).expect("the body fits");
                drain(&mut decoder, &mut events);
            }
            assert_eq!(events, whole, "in chunks of {size} bytes");
        }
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
