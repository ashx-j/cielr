//! Finds an answer's body in the bytes of its connection.
//!
//! It is as strict as RFC 9112 allows, since 2 readings of where an answer ends would let 1
//! server's words pass for the next answer.

use crate::limits::{HTTP_CHUNK_EXTRA_MAX_BYTES, HTTP_HEADERS_MAX};

/// How the end of a body shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Framing {
    /// After this many more bytes.
    Length(u64),
    Chunked {
        next: Chunk,
        /// Bytes of chunk extensions so far, which nobody reads.
        extra: usize,
    },
    /// When the server closes the connection.
    UntilClose,
}

/// What comes next in a chunked body. The line before a chunk is read byte by byte, so none of it
/// has to stay in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chunk {
    /// Digits of the size. Those so far give this much, `None` before the first one.
    Size(Option<u64>),
    /// Blanks after the size.
    Blank(u64),
    /// Extensions, up to the end of the line.
    Extension(u64),
    /// The second byte of the line's end.
    SizeEnd(u64),
    /// This much data, and then the line end after it.
    Data(u64),
    /// The second byte of that line end.
    DataEnd,
    Trailers,
}

/// What the next received bytes are. `skip` of them belong to the framing.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Data {
        skip: usize,
        len: usize,
    },
    /// Nothing to hand out before more bytes arrive.
    More {
        skip: usize,
    },
    End {
        skip: usize,
    },
}

impl Framing {
    pub fn chunked() -> Framing {
        Framing::Chunked {
            next: Chunk::Size(None),
            extra: 0,
        }
    }

    /// Reads on in `bytes`, the received bytes that no earlier step took.
    pub fn step(&mut self, bytes: &[u8]) -> Result<Step, &'static str> {
        match self {
            Framing::Length(0) => Ok(Step::End { skip: 0 }),
            Framing::UntilClose if bytes.is_empty() => Ok(Step::More { skip: 0 }),
            Framing::UntilClose => Ok(Step::Data {
                skip: 0,
                len: bytes.len(),
            }),
            Framing::Length(rest) => Ok(take(rest, bytes, 0)),
            Framing::Chunked { next, extra } => {
                let mut skip = 0;
                loop {
                    let bytes = &bytes[skip..];
                    match next {
                        Chunk::Data(rest @ 1..) => return Ok(take(rest, bytes, skip)),
                        Chunk::Trailers => {
                            return Ok(match trailers(bytes)? {
                                Some(len) => Step::End { skip: skip + len },
                                None => Step::More { skip },
                            });
                        }
                        _ => {}
                    }
                    let Some(&byte) = bytes.first() else {
                        return Ok(Step::More { skip });
                    };
                    *next = next.after(byte, extra)?;
                    skip += 1;
                }
            }
        }
    }

    /// The server closed the connection where more bytes were due.
    pub fn at_close(&self) -> Result<(), &'static str> {
        match self {
            Framing::UntilClose => Ok(()),
            Framing::Length(_)
            | Framing::Chunked {
                next: Chunk::Data(1..),
                ..
            } => Err("end of file before message length reached"),
            Framing::Chunked { .. } => Err("unexpected EOF during chunk size line"),
        }
    }
}

/// Follows a body that nobody reads yet.
pub struct Arriving {
    framing: Framing,
    /// The bytes it went through.
    seen: usize,
}

impl Arriving {
    pub fn new(framing: Framing) -> Arriving {
        Arriving { framing, seen: 0 }
    }

    /// Whether nothing more is to come after `bytes`, which hold the body from its start on.
    pub fn is_over(&mut self, bytes: &[u8]) -> bool {
        loop {
            match self.framing.step(&bytes[self.seen..]) {
                Ok(Step::Data { skip, len }) => self.seen += skip + len,
                Ok(Step::More { skip }) => {
                    self.seen += skip;
                    return false;
                }
                Ok(Step::End { .. }) | Err(_) => return true,
            }
        }
    }
}

fn take(rest: &mut u64, bytes: &[u8], skip: usize) -> Step {
    let len = usize::try_from(*rest).map_or(bytes.len(), |rest| rest.min(bytes.len()));
    *rest -= len as u64;
    match len {
        0 => Step::More { skip },
        len => Step::Data { skip, len },
    }
}

impl Chunk {
    /// What follows `byte`, which is part of the framing. `extra` counts the bytes of all
    /// extensions.
    fn after(self, byte: u8, extra: &mut usize) -> Result<Chunk, &'static str> {
        Ok(match (self, byte) {
            (Chunk::Size(size), b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F') => {
                let digit = char::from(byte).to_digit(16).unwrap_or_default();
                let size = size.unwrap_or(0).checked_mul(16);
                let size = size.ok_or("invalid chunk size: overflow")?;
                Chunk::Size(Some(size + u64::from(digit)))
            }
            (Chunk::Size(None), _) => return Err("Invalid chunk size line: missing size digit"),
            (Chunk::Size(Some(size)) | Chunk::Blank(size), b' ' | b'\t') => Chunk::Blank(size),
            (Chunk::Size(Some(size)) | Chunk::Blank(size), b';') => Chunk::Extension(size),
            (Chunk::Size(Some(size)) | Chunk::Blank(size) | Chunk::Extension(size), b'\r') => {
                Chunk::SizeEnd(size)
            }
            (Chunk::Size(Some(_)), _) => return Err("Invalid chunk size line: Invalid Size"),
            (Chunk::Blank(_), _) => return Err("Invalid chunk size linear white space"),
            (Chunk::Extension(_), b'\n') => {
                return Err("invalid chunk extension contains newline");
            }
            (Chunk::Extension(size), _) => {
                *extra += 1;
                if *extra >= HTTP_CHUNK_EXTRA_MAX_BYTES {
                    return Err("chunk extensions over limit");
                }
                Chunk::Extension(size)
            }
            (Chunk::SizeEnd(0), b'\n') => Chunk::Trailers,
            (Chunk::SizeEnd(size), b'\n') => Chunk::Data(size),
            (Chunk::SizeEnd(_), _) => return Err("Invalid chunk size LF"),
            (Chunk::Data(_), b'\r') => Chunk::DataEnd,
            (Chunk::Data(_), _) => return Err("Invalid chunk body CR"),
            (Chunk::DataEnd, b'\n') => Chunk::Size(None),
            (Chunk::DataEnd, _) => return Err("Invalid chunk body LF"),
            (Chunk::Trailers, _) => Chunk::Trailers,
        })
    }
}

/// The length of the lines after the last chunk, the empty one at their end included. `None` while
/// they are not whole. cielR has no use for what they say.
fn trailers(bytes: &[u8]) -> Result<Option<usize>, &'static str> {
    let (mut at, mut lines) = (0, 0);
    let known = &bytes[..bytes.len().min(HTTP_CHUNK_EXTRA_MAX_BYTES - 1)];
    while let Some(length) = known[at..].iter().position(|b| matches!(b, b'\r' | b'\n')) {
        let end = at + length;
        match (known[end], known.get(end + 1), length) {
            (b'\n', ..) => return Err("Invalid trailer line ending"),
            (_, None, _) => break,
            (_, Some(b'\n'), 0) => return check(&bytes[..end + 2]).map(|()| Some(end + 2)),
            (_, Some(b'\n'), _) if lines == HTTP_HEADERS_MAX => {
                return Err("chunk trailers count overflow");
            }
            (_, Some(b'\n'), _) => (at, lines) = (end + 2, lines + 1),
            (_, _, 0) => return Err("Invalid chunk end LF"),
            _ => return Err("Invalid trailer end LF"),
        }
    }
    match known.len() < bytes.len() {
        true => Err("chunk trailers bytes over limit"),
        false => Ok(None),
    }
}

/// Whether `trailers`, which are whole, are lines as in a head.
fn check(trailers: &[u8]) -> Result<(), &'static str> {
    let mut lines = [httparse::EMPTY_HEADER; HTTP_HEADERS_MAX];
    match httparse::parse_headers(trailers, &mut lines) {
        Ok(_) => Ok(()),
        Err(httparse::Error::HeaderValue) => Err("invalid header value"),
        Err(_) => Err("invalid header name"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads `bytes` as they arrive in pieces of `piece` bytes: the body, and what follows it.
    fn read(
        mut framing: Framing,
        bytes: &[u8],
        piece: usize,
    ) -> Result<(String, usize), &'static str> {
        let (mut body, mut used, mut arrived) = (Vec::new(), 0, 0);
        loop {
            match framing.step(&bytes[used..arrived])? {
                Step::Data { skip, len } => {
                    body.extend_from_slice(&bytes[used + skip..][..len]);
                    used += skip + len;
                }
                Step::End { skip } => {
                    let body = String::from_utf8(body).unwrap();
                    return Ok((body, bytes.len() - used - skip));
                }
                Step::More { skip } => {
                    used += skip;
                    if arrived == bytes.len() {
                        framing.at_close()?;
                        return Ok((String::from_utf8(body).unwrap(), 0));
                    }
                    arrived = (arrived + piece).min(bytes.len());
                }
            }
        }
    }

    #[test]
    fn bodies_end_where_their_framing_says_however_they_arrive() {
        let chunked = Framing::chunked;
        let zeros = "0".repeat(20_000);
        for (framing, bytes, body, after) in [
            (Framing::Length(5), "helloHTTP", "hello", 4),
            (Framing::Length(0), "HTTP", "", 4),
            (Framing::UntilClose, "hello", "hello", 0),
            (chunked(), "5\r\nhello\r\n0\r\n\r\nHTTP", "hello", 4),
            (chunked(), "3\r\nhel\r\n002\r\nlo\r\n0\r\n\r\n", "hello", 0),
            (
                chunked(),
                "A;a=\"b\"\r\n0123456789\r\n0;x\r\n\r\n",
                "0123456789",
                0,
            ),
            (
                chunked(),
                "5 \t;x\r\nhello\r\n0\r\na: b\r\nc: d\r\n\r\nHT",
                "hello",
                2,
            ),
            (chunked(), "5\r\na\r\nb\n\r\n0\r\n\r\n", "a\r\nb\n", 0),
            (
                chunked(),
                &format!("{zeros}5\r\nhello\r\n{zeros}\r\n\r\n"),
                "hello",
                0,
            ),
        ] {
            for piece in [1, 2, 3, 100] {
                let read = read(framing.clone(), bytes.as_bytes(), piece);
                assert_eq!(read, Ok((body.to_owned(), after)), "{bytes:?} by {piece}");
            }
        }
    }

    #[test]
    fn broken_framing_fails_however_it_arrives() {
        const EOF: &str = "unexpected EOF during chunk size line";
        const SHORT: &str = "end of file before message length reached";
        const DIGIT: &str = "Invalid chunk size line: missing size digit";
        for (bytes, why) in [
            ("", EOF),
            ("5", EOF),
            ("5\r\nhel", SHORT),
            ("5\r\nhello", EOF),
            ("5\r\nhello\r\n", EOF),
            ("5\r\nhello\r\n0\r\n", EOF),
            ("x\r\n", DIGIT),
            ("\r\n", DIGIT),
            ("-5\r\nhello\r\n0\r\n\r\n", DIGIT),
            ("+5\r\nhello\r\n0\r\n\r\n", DIGIT),
            (
                "0x5\r\nhello\r\n0\r\n\r\n",
                "Invalid chunk size line: Invalid Size",
            ),
            (
                "5\nhello\r\n0\r\n\r\n",
                "Invalid chunk size line: Invalid Size",
            ),
            (
                "5 5\r\nhello\r\n0\r\n\r\n",
                "Invalid chunk size linear white space",
            ),
            (
                "5;a\nb\r\nhello\r\n0\r\n\r\n",
                "invalid chunk extension contains newline",
            ),
            ("5;a\rb\r\nhello\r\n0\r\n\r\n", "Invalid chunk size LF"),
            ("5\r\nhello0\r\n\r\n", "Invalid chunk body CR"),
            ("5\r\nhello\n0\r\n\r\n", "Invalid chunk body CR"),
            ("5\r\nhello\r0\r\n\r\n", "Invalid chunk body LF"),
            ("5\r\nhello\r\n0\r\n\n", "Invalid trailer line ending"),
            (
                "5\r\nhello\r\n0\r\na: b\n\r\n",
                "Invalid trailer line ending",
            ),
            ("0\r\na: b\rc: d\r\n\r\n", "Invalid trailer end LF"),
            ("0\r\na: b\r\n\rc", "Invalid chunk end LF"),
            ("5\r\nhello\r\n0\r\na b\r\n\r\n", "invalid header name"),
            ("0\r\na: \x01\r\n\r\n", "invalid header value"),
            ("10000000000000000\r\nhello", "invalid chunk size: overflow"),
        ] {
            for piece in [1, 2, 100] {
                let read = read(Framing::chunked(), bytes.as_bytes(), piece);
                assert_eq!(read, Err(why), "{bytes:?} by {piece}");
            }
        }
        assert!(read(Framing::Length(5), b"hell", 2).is_err());
    }

    #[test]
    fn what_nobody_reads_has_a_limit() {
        let long = "x".repeat(HTTP_CHUNK_EXTRA_MAX_BYTES);
        let many = "1;aaaaaaaaaaaaaaaa\r\nx\r\n".repeat(HTTP_CHUNK_EXTRA_MAX_BYTES / 16 + 1);
        for bytes in [
            format!("5;{long}"),
            many,
            format!("0\r\na: {long}"),
            format!("0\r\n{}", "a: b\r\n".repeat(HTTP_HEADERS_MAX + 1)),
        ] {
            let failed = read(Framing::chunked(), bytes.as_bytes(), 1000);
            let start = &bytes[..20];
            assert!(failed.is_err_and(|why| why.contains("over")), "{start}");
        }
    }
}
