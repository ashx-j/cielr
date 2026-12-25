//! The headers of requests and answers, and what an answer's say about its body.

use super::body::Framing;
use crate::limits::HTTP_HEADERS_MAX;

/// Header lines in the order they go out, those with the same name next to each other. Names are
/// in lower case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers(Vec<(Box<str>, Box<[u8]>)>);

/// A name or a value that would break the request it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadHeader {
    Name,
    Value,
}

impl Headers {
    /// Adds a header. A value may have bytes outside ASCII, which go out as they are.
    pub fn add(&mut self, name: &str, value: impl AsRef<[u8]>) -> Result<(), BadHeader> {
        let value = value.as_ref();
        if name.is_empty() || !name.bytes().all(is_token) {
            return Err(BadHeader::Name);
        }
        if !value.iter().all(|&b| b == b'\t' || b >= b' ' && b != 0x7f) {
            return Err(BadHeader::Value);
        }
        let name = name.to_ascii_lowercase().into_boxed_str();
        let last = self.0.iter().rposition(|(other, _)| *other == name);
        let at = last.map_or(self.0.len(), |last| last + 1);
        self.0.insert(at, (name, value.into()));
        Ok(())
    }

    /// The first value under `name`, given in lower case.
    pub fn get<'a>(&'a self, name: &str) -> Option<&'a [u8]> {
        self.all(name).next()
    }

    /// Like `get`, and `None` for a value that is not plain ASCII.
    pub fn text<'a>(&'a self, name: &str) -> Option<&'a str> {
        self.get(name).and_then(plain)
    }

    pub fn all<'a>(&'a self, name: &str) -> impl DoubleEndedIterator<Item = &'a [u8]> {
        let named = self.0.iter().filter(move |(other, _)| **other == *name);
        named.map(|(_, value)| &**value)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.0.iter().map(|(name, value)| (&**name, &**value))
    }

    /// Whether a list under `name`, such as `connection: close, te`, has `item`.
    fn lists(&self, name: &str, item: &str) -> bool {
        let mut items = self
            .all(name)
            .filter_map(plain)
            .flat_map(|list| list.split(','));
        items.any(|listed| listed.trim().eq_ignore_ascii_case(item))
    }

    pub fn close_the_connection(&self) -> bool {
        self.lists("connection", "close")
    }
}

fn plain(value: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(value).ok()?;
    text.is_ascii().then_some(text)
}

fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

pub const TOO_LARGE: &str = "message head is too large";

/// The start of an answer.
#[derive(Debug)]
pub struct Head {
    pub status: u16,
    pub headers: Headers,
    /// The server speaks HTTP/1.1, not 1.0.
    is_1_1: bool,
    /// The bytes it took, the empty line at its end included.
    pub bytes: usize,
}

/// The words of the standard for `status`.
pub fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Entity",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "<unknown status code>",
    }
}

/// Whether an empty line is in `bytes`, as at the end of every head.
pub fn has_empty_line(bytes: &[u8]) -> bool {
    let ends = |rest: &[u8]| rest.starts_with(b"\n\n") || rest.starts_with(b"\n\r\n");
    (0..bytes.len()).any(|at| ends(&bytes[at..]))
}

/// Reads the head at the start of `bytes`, `None` while it is not whole.
pub fn parse(bytes: &[u8]) -> Result<Option<Head>, &'static str> {
    let mut lines = [httparse::EMPTY_HEADER; HTTP_HEADERS_MAX];
    let mut answer = httparse::Response::new(&mut lines);
    let bytes = match answer.parse(bytes) {
        Ok(httparse::Status::Complete(bytes)) => bytes,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(error) => {
            return Err(match error {
                httparse::Error::Version => "invalid HTTP version parsed",
                httparse::Error::Status => "invalid HTTP status-code parsed",
                httparse::Error::TooManyHeaders => TOO_LARGE,
                _ => "invalid HTTP header parsed",
            });
        }
    };
    let status = answer.code.unwrap_or_default();
    if status < 100 {
        return Err("invalid HTTP status-code parsed");
    }
    let mut headers = Headers::default();
    for line in answer.headers.iter() {
        (headers.add(line.name, line.value)).map_err(|_| "invalid HTTP header parsed")?;
    }
    Ok(Some(Head {
        status,
        headers,
        is_1_1: answer.version == Some(1),
        bytes,
    }))
}

impl Head {
    /// An answer such as `103 Early Hints`, which the real one follows. A `101` is the last one,
    /// though cielR never asks for another protocol.
    pub fn is_interim(&self) -> bool {
        matches!(self.status, 100 | 102..=199)
    }

    pub fn is_success(&self) -> bool {
        matches!(self.status, 200..=299)
    }

    /// How the end of the body shows, as RFC 9112, section 6.3, says. `asked_for_head` is
    /// whether the request was a `HEAD`, whose answer describes a body and has none.
    pub fn framing(&self, asked_for_head: bool) -> Result<Framing, &'static str> {
        if asked_for_head || matches!(self.status, 101 | 204 | 304) {
            return Ok(Framing::Length(0));
        }
        if let Some(last) = self.headers.all("transfer-encoding").next_back() {
            if !self.is_1_1 {
                return Err("unexpected transfer-encoding parsed");
            }
            let last = plain(last).and_then(|list| list.rsplit(',').next());
            return Ok(match last {
                Some(coding) if coding.trim().eq_ignore_ascii_case("chunked") => Framing::chunked(),
                _ => Framing::UntilClose,
            });
        }
        let mut length = None;
        for value in self.headers.all("content-length") {
            for text in plain(value).unwrap_or_default().split(',') {
                let given = digits(text.trim()).ok_or(BAD_LENGTH)?;
                if length.is_some_and(|length| length != given) {
                    return Err(BAD_LENGTH);
                }
                length = Some(given);
            }
        }
        match length {
            // hyper keeps the 2 largest numbers for itself.
            Some(length) if length > u64::MAX - 2 => Err(TOO_LARGE),
            Some(length) => Ok(Framing::Length(length)),
            None => Ok(Framing::UntilClose),
        }
    }

    /// Whether another request may follow on the connection. A server that speaks HTTP/1.0, or
    /// says the length of a body in 2 ways, gets a new connection each time.
    pub fn keeps_the_connection(&self) -> bool {
        let framed_twice = self.headers.get("transfer-encoding").is_some()
            && self.headers.get("content-length").is_some();
        self.is_1_1 && self.status != 101 && !framed_twice && !self.headers.close_the_connection()
    }
}

const BAD_LENGTH: &str = "invalid content-length parsed";

/// `u64::from_str` would take a `+`.
fn digits(text: &str) -> Option<u64> {
    (text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_with_1_name_stand_together() {
        let mut headers = Headers::default();
        for (name, value) in [("X-Two", "a"), ("Accept", "*/*"), ("x-two", "b")] {
            headers.add(name, value).unwrap();
        }
        let lines: Vec<_> = headers.iter().collect();
        let expected: [(&str, &[u8]); 3] = [("x-two", b"a"), ("x-two", b"b"), ("accept", b"*/*")];
        assert_eq!(lines, expected);
    }

    #[test]
    fn a_header_that_would_split_the_request_is_refused() {
        let mut headers = Headers::default();
        for value in ["a\r\nb: c", "a\nb", "a\0", "\x7f"] {
            assert_eq!(headers.add("a", value), Err(BadHeader::Value), "{value:?}");
        }
        for name in ["", "a b", "a:", "a\r\n", "ü"] {
            assert_eq!(headers.add(name, "x"), Err(BadHeader::Name), "{name:?}");
        }
        assert_eq!(headers, Headers::default());
    }

    #[test]
    fn the_end_of_a_head_shows_wherever_it_was_cut() {
        for end in ["\r\n\r\n", "\n\n", "\n\r\n"] {
            let head = format!("HTTP/1.1 200 OK\r\na: b{end}");
            assert!(parse(head.as_bytes()).unwrap().is_some(), "{end:?}");
            for cut in 0..head.len() {
                assert!(!has_empty_line(&head.as_bytes()[..cut]), "{end:?} at {cut}");
                let new = &head.as_bytes()[cut.saturating_sub(2)..];
                assert!(has_empty_line(new), "{end:?} at {cut}");
            }
        }
    }

    fn framing(head: &str) -> Result<Framing, &'static str> {
        let head = parse(head.as_bytes())?.expect("the head is whole");
        head.framing(false)
    }

    #[test]
    fn an_answer_says_how_its_body_ends() {
        let ok = |headers: &str| framing(&format!("HTTP/1.1 200 OK\r\n{headers}\r\n"));
        assert_eq!(ok(""), Ok(Framing::UntilClose));
        assert_eq!(ok("content-length: 5\r\n"), Ok(Framing::Length(5)));
        assert_eq!(
            ok("content-length: 5, 5\r\ncontent-length: 5\r\n"),
            Ok(Framing::Length(5))
        );
        assert_eq!(
            ok("content-length: 5\r\ncontent-length: 6\r\n"),
            Err(BAD_LENGTH)
        );
        assert_eq!(
            ok(&format!("content-length: {}\r\n", u64::MAX)),
            Err(TOO_LARGE)
        );
        for bad in ["+5", "-1", "", "5x", "99999999999999999999", "\u{e9}"] {
            assert_eq!(
                ok(&format!("content-length: {bad}\r\n")),
                Err(BAD_LENGTH),
                "{bad}"
            );
        }
        let chunked = Ok(Framing::chunked());
        assert_eq!(ok("transfer-encoding: gzip, Chunked\r\n"), chunked);
        assert_eq!(
            ok("content-length: 5\r\ntransfer-encoding: chunked\r\n"),
            chunked
        );
        assert_eq!(
            ok("transfer-encoding: chunked, gzip\r\n"),
            Ok(Framing::UntilClose)
        );
        assert!(framing("HTTP/1.0 200 OK\r\ntransfer-encoding: chunked\r\n\r\n").is_err());
        for status in [101, 204, 304] {
            let head = format!("HTTP/1.1 {status} X\r\ncontent-length: 5\r\n\r\n");
            assert_eq!(framing(&head), Ok(Framing::Length(0)));
        }
        let head = parse(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(head.framing(true), Ok(Framing::Length(0)));
    }

    #[test]
    fn a_server_says_whether_the_connection_stays() {
        let keeps = |head: &str| {
            parse(head.as_bytes())
                .unwrap()
                .unwrap()
                .keeps_the_connection()
        };
        assert!(keeps("HTTP/1.1 200 OK\r\n\r\n"));
        assert!(!keeps("HTTP/1.1 200 OK\r\nconnection: te, Close\r\n\r\n"));
        assert!(!keeps("HTTP/1.0 200 OK\r\nconnection: keep-alive\r\n\r\n"));
        assert!(!keeps("HTTP/1.1 101 Switching\r\n\r\n"));
        let twice = "HTTP/1.1 200 OK\r\ncontent-length: 3\r\ntransfer-encoding: chunked\r\n\r\n";
        assert!(!keeps(twice));
    }

    #[test]
    fn a_head_that_is_no_http_fails() {
        for (head, why) in [
            ("HTTP/2 200 OK\r\n\r\n", "invalid HTTP version parsed"),
            ("garbage\r\n\r\n", "invalid HTTP version parsed"),
            ("HTTP/1.1 2 OK\r\n\r\n", "invalid HTTP status-code parsed"),
            ("HTTP/1.1 099 OK\r\n\r\n", "invalid HTTP status-code parsed"),
            (
                "HTTP/1.1 200 OK\r\na b: c\r\n\r\n",
                "invalid HTTP header parsed",
            ),
            (
                "HTTP/1.1 200 OK\r\na: b\r\n c\r\n\r\n",
                "invalid HTTP header parsed",
            ),
            (
                "HTTP/1.1 200 OK\r\na : b\r\n\r\n",
                "invalid HTTP header parsed",
            ),
        ] {
            assert_eq!(parse(head.as_bytes()).unwrap_err(), why, "{head:?}");
        }
        let many = format!("HTTP/1.1 200 OK\r\n{}\r\n", "a: b\r\n".repeat(101));
        assert_eq!(
            parse(many.as_bytes()).unwrap_err(),
            "message head is too large"
        );
        assert!(parse(b"HTTP/1.1 200 OK\r\na: b\r\n").unwrap().is_none());
    }
}
