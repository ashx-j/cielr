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

/// What comes next in a chunked body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chunk {
    Size,
    Data(u64),
    /// The line end after a chunk's data.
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
            next: Chunk::Size,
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
                    let taken = match next {
                        Chunk::Size => size(bytes, extra)?.map(|(taken, size)| {
                            *next = match size {
                                0 => Chunk::Trailers,
                                size => Chunk::Data(size),
                            };
                            taken
                        }),
                        Chunk::Data(0) => {
                            *next = Chunk::DataEnd;
                            Some(0)
                        }
                        Chunk::Data(rest) => return Ok(take(rest, bytes, skip)),
                        Chunk::DataEnd => match bytes {
                            [b'\r', b'\n', ..] => {
                                *next = Chunk::Size;
                                Some(2)
                            }
                            [] | [b'\r'] => None,
                            [b'\r', ..] => return Err("Invalid chunk body LF"),
                            _ => return Err("Invalid chunk body CR"),
                        },
                        Chunk::Trailers => match trailers(bytes)? {
                            Some(taken) => return Ok(Step::End { skip: skip + taken }),
                            None => None,
                        },
                    };
                    match taken {
                        Some(taken) => skip += taken,
                        None => return Ok(Step::More { skip }),
                    }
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
                next: Chunk::Data(_),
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

/// The line before a chunk: its length, and the chunk's size in it. `None` while it is not whole.
/// `extra` counts the extensions of all chunks.
fn size(bytes: &[u8], extra: &mut usize) -> Result<Option<(usize, u64)>, &'static str> {
    let end = bytes.iter().position(|&b| b == b'\n');
    let line = &bytes[..end.unwrap_or(bytes.len())];
    let digits = (line.iter()).take_while(|b| b.is_ascii_hexdigit()).count();
    if digits == 0 && !(line.is_empty() && end.is_none()) {
        return Err("Invalid chunk size line: missing size digit");
    }
    let rest = &line[digits..];
    let blank = rest
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    let rest = &rest[blank..];
    if !matches!(rest.first(), None | Some(b';' | b'\r')) {
        return Err("Invalid chunk size line: Invalid Size");
    }
    if *extra + blank + rest.len() > HTTP_CHUNK_EXTRA_MAX_BYTES || digits > MAX_DIGITS {
        return Err("chunk extensions over limit");
    }
    let Some(end) = end else {
        return match rest.iter().position(|&b| b == b'\r') {
            Some(at) if at + 1 < rest.len() => Err("Invalid chunk size LF"),
            _ => Ok(None),
        };
    };
    let Some(extension) = rest
        .strip_suffix(b"\r")
        .filter(|rest| !rest.contains(&b'\r'))
    else {
        return Err("Invalid chunk size LF");
    };
    *extra += extension.len();
    let text = std::str::from_utf8(&line[..digits]).unwrap_or_default();
    let size = u64::from_str_radix(text, 16).map_err(|_| "invalid chunk size: overflow")?;
    Ok(Some((end + 1, size)))
}

/// Digits of a chunk's size, zeros at its front included.
const MAX_DIGITS: usize = 64;

/// The length of the lines after the last chunk, the empty one at their end included. cielR has
/// no use for what they say.
fn trailers(bytes: &[u8]) -> Result<Option<usize>, &'static str> {
    let mut lines = [httparse::EMPTY_HEADER; HTTP_HEADERS_MAX];
    let end = match httparse::parse_headers(bytes, &mut lines) {
        Ok(httparse::Status::Complete((end, _))) => Some(end),
        Ok(httparse::Status::Partial) => None,
        Err(httparse::Error::TooManyHeaders) => return Err("chunk trailers count overflow"),
        Err(_) => return Err("Invalid trailer"),
    };
    let lines = &bytes[..end.unwrap_or(bytes.len())];
    if lines.len() > HTTP_CHUNK_EXTRA_MAX_BYTES {
        return Err("chunk trailers bytes over limit");
    }
    let is_bare = |at: usize| lines[at] == b'\n' && (at == 0 || lines[at - 1] != b'\r');
    match (0..lines.len()).any(is_bare) {
        true => Err("Invalid trailer line ending"),
        false => Ok(end),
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
        ] {
            for piece in [1, 2, 3, 100] {
                let read = read(framing.clone(), bytes.as_bytes(), piece);
                assert_eq!(read, Ok((body.to_owned(), after)), "{bytes:?} by {piece}");
            }
        }
    }

    #[test]
    fn broken_framing_fails_however_it_arrives() {
        for bytes in [
            "",
            "5",
            "5\r\nhel",
            "5\r\nhello",
            "5\r\nhello\r\n",
            "5\r\nhello\r\n0\r\n",
            "x\r\n",
            "\r\n",
            "-5\r\nhello\r\n0\r\n\r\n",
            "+5\r\nhello\r\n0\r\n\r\n",
            "0x5\r\nhello\r\n0\r\n\r\n",
            "5\nhello\r\n0\r\n\r\n",
            "5 5\r\nhello\r\n0\r\n\r\n",
            "5;a\nb\r\nhello\r\n0\r\n\r\n",
            "5;a\rb\r\nhello\r\n0\r\n\r\n",
            "5\r\nhello0\r\n\r\n",
            "5\r\nhello\n0\r\n\r\n",
            "5\r\nhello\r0\r\n\r\n",
            "5\r\nhello\r\n0\r\n\n",
            "5\r\nhello\r\n0\r\na: b\n\r\n",
            "5\r\nhello\r\n0\r\na b\r\n\r\n",
            "10000000000000000\r\nhello",
        ] {
            for piece in [1, 2, 100] {
                let read = read(Framing::chunked(), bytes.as_bytes(), piece);
                assert!(read.is_err(), "{bytes:?} by {piece}: {read:?}");
            }
        }
        assert!(read(Framing::Length(5), b"hell", 2).is_err());
    }

    #[test]
    fn what_nobody_reads_has_a_limit() {
        let long = "x".repeat(HTTP_CHUNK_EXTRA_MAX_BYTES);
        let many = "1;aaaaaaaaaaaaaaa\r\nx\r\n".repeat(HTTP_CHUNK_EXTRA_MAX_BYTES / 16 + 1);
        for bytes in [
            format!("5;{long}"),
            many,
            format!("0\r\na: {long}"),
            format!("0\r\n{}", "a: b\r\n".repeat(HTTP_HEADERS_MAX + 1)),
            "0".repeat(MAX_DIGITS + 1),
        ] {
            let failed = read(Framing::chunked(), bytes.as_bytes(), 1000);
            let start = &bytes[..20];
            assert!(failed.is_err_and(|why| why.contains("over")), "{start}");
        }
    }
}
