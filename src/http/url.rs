//! The address of a request, read as the WHATWG URL standard says, for `http` and `https` only.

use std::borrow::Cow;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, Prefix};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::{
    AsciiSet, CONTROLS, percent_decode_str, percent_encode, utf8_percent_encode,
};

/// What a query encodes. `percent_encoding` always encodes what is not ASCII.
const QUERY: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'\'');
const PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// What a single name in a path encodes.
const NAME: &AsciiSet = &PATH.add(b'/').add(b'%').add(b'\\');

/// A host never has one of these.
const NOT_IN_HOST: &[u8] = b" #%/:<>?@[\\]^|";

/// An `http` or `https` address. Its text never holds the user name or password it was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub https: bool,
    /// In lower case, an IPv6 address in brackets.
    host: String,
    port: u16,
    /// The path and the query, as a request line has them.
    target: String,
    /// The `authorization` that the name and password before the host stand for.
    credentials: Option<String>,
}

/// Why a text is no address cielR can send to. The messages of the first 4 are the `url` crate's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadUrl {
    NoScheme,
    NoHost,
    Host,
    Port,
    Ipv4,
    Ipv6,
    Scheme,
    /// It has a character that cielR has no table to turn into ASCII with.
    International,
}

impl fmt::Display for BadUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BadUrl::NoScheme => "relative URL without a base",
            BadUrl::NoHost => "empty host",
            BadUrl::Host => "invalid international domain name",
            BadUrl::Port => "invalid port number",
            BadUrl::Ipv4 => "invalid IPv4 address",
            BadUrl::Ipv6 => "invalid IPv6 address",
            BadUrl::Scheme => "URL scheme is not allowed",
            BadUrl::International => {
                "a domain name with such characters has to be written in its `xn--` form"
            }
        })
    }
}

impl Url {
    pub fn parse(text: &str) -> Result<Url, BadUrl> {
        let text = text.trim_matches(|c: char| c <= ' ');
        let text: String = (text.chars())
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .collect();
        let (scheme, rest) = text.split_once(':').ok_or(BadUrl::NoScheme)?;
        let https = match scheme.to_ascii_lowercase().as_str() {
            "http" => false,
            "https" => true,
            other if is_scheme(other) => return Err(BadUrl::Scheme),
            _ => return Err(BadUrl::NoScheme),
        };
        let rest = rest.trim_start_matches(['/', '\\']);
        let (authority, rest) =
            rest.split_at(rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len()));
        let (userinfo, host_port) = authority.rsplit_once('@').unwrap_or(("", authority));
        let host_end = match host_port.rfind(']') {
            Some(bracket) => bracket + 1,
            None if host_port.starts_with('[') => return Err(BadUrl::Ipv6),
            None => host_port.find(':').unwrap_or(host_port.len()),
        };
        let (host, port) = host_port.split_at(host_end);
        let port = match port.strip_prefix(':') {
            None if !port.is_empty() => return Err(BadUrl::Port),
            None | Some("") => default_port(https),
            Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => {
                digits.parse().map_err(|_| BadUrl::Port)?
            }
            Some(_) => return Err(BadUrl::Port),
        };
        let rest = rest.split('#').next().unwrap_or_default();
        let (path, query) = match rest.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (rest, None),
        };
        let mut target = normal_path(path);
        if let Some(query) = query {
            target.push('?');
            target.extend(utf8_percent_encode(query, QUERY));
        }
        Ok(Url {
            https,
            host: host_of(host)?,
            port,
            target,
            credentials: credentials(userinfo),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn credentials(&self) -> Option<&str> {
        self.credentials.as_deref()
    }

    /// The host as a `host` header has it, with the port unless it is the scheme's own.
    pub fn authority(&self) -> Cow<'_, str> {
        match self.port == default_port(self.https) {
            true => Cow::Borrowed(&self.host),
            false => Cow::Owned(format!("{}:{}", self.host, self.port)),
        }
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    pub fn query_pairs(&self) -> form_urlencoded::Parse<'_> {
        let query = self.target.split_once('?').map_or("", |(_, query)| query);
        form_urlencoded::parse(query.as_bytes())
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.https { "https" } else { "http" };
        write!(f, "{scheme}://{}{}", self.authority(), self.target)
    }
}

/// The `file` address of an absolute path. `None` for a path without one, such as a device of
/// Windows.
pub fn file_url(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let mut url = "file://".to_owned();
    let mut ends_with_name = false;
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    url.extend(['/', char::from(letter), ':']);
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    url += &host_of(server.to_str()?).ok()?;
                    url.push('/');
                    url.extend(percent_encode(share.as_encoded_bytes(), NAME));
                }
                _ => return None,
            },
            name => {
                url.push('/');
                url.extend(percent_encode(name.as_os_str().as_encoded_bytes(), NAME));
                ends_with_name = true;
            }
        }
    }
    if !ends_with_name {
        url.push('/');
    }
    Some(url)
}

pub fn default_port(https: bool) -> u16 {
    if https { 443 } else { 80 }
}

/// A host without the brackets of an IPv6 address, as name lookups and certificates have it.
pub fn bare(host: &str) -> &str {
    (host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']')))
    .unwrap_or(host)
}

/// The `Basic` value for a name and a password that were percent-encoded in an address.
pub fn basic(name: &str, password: Option<&str>) -> String {
    let decoded = |text| percent_decode_str(text).decode_utf8_lossy();
    let pair = format!("{}:{}", decoded(name), password.map_or("".into(), decoded));
    format!("Basic {}", STANDARD.encode(pair))
}

fn is_scheme(text: &str) -> bool {
    let rest = |b: u8| b.is_ascii_alphanumeric() || b"+-.".contains(&b);
    text.starts_with(|c: char| c.is_ascii_alphabetic()) && text.bytes().all(rest)
}

fn credentials(userinfo: &str) -> Option<String> {
    let (name, password) = match userinfo.split_once(':') {
        Some((name, password)) => (name, Some(password).filter(|password| !password.is_empty())),
        None => (userinfo, None),
    };
    (!name.is_empty() || password.is_some()).then(|| basic(name, password))
}

fn host_of(text: &str) -> Result<String, BadUrl> {
    if let Some(address) = text.strip_prefix('[') {
        let address = address.strip_suffix(']').ok_or(BadUrl::Ipv6)?;
        let address: Ipv6Addr = address.parse().map_err(|_| BadUrl::Ipv6)?;
        return Ok(format!("[{address}]"));
    }
    let host = percent_decode_str(text)
        .decode_utf8()
        .map_err(|_| BadUrl::Host)?;
    let host = match host.is_ascii() {
        true => host,
        false => international(&host)?.into(),
    };
    if host.is_empty() {
        return Err(BadUrl::NoHost);
    }
    if (host.bytes()).any(|b| b.is_ascii_control() || NOT_IN_HOST.contains(&b)) {
        return Err(BadUrl::Host);
    }
    let last = host.strip_suffix('.').unwrap_or(&host).rsplit('.').next();
    let is_number = |part: &str| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) || ipv4_part(part).is_some()
    };
    match last.is_some_and(is_number) {
        true => ipv4(&host).map(|address| address.to_string()),
        false => Ok(host.to_ascii_lowercase()),
    }
}

/// The name in ASCII, as name servers know it. The full standard also folds look-alikes such as
/// `ａ` and `a` into 1, with tables larger than this client. Here such a name fails, or leads to
/// 1 that nobody can register.
fn international(host: &str) -> Result<String, BadUrl> {
    let labels: Option<Vec<String>> = (host.split('.'))
        .map(|label| {
            let label: String = label.chars().flat_map(char::to_lowercase).collect();
            match label.is_ascii() {
                true => Some(label),
                false => punycode(&label).map(|label| format!("xn--{label}")),
            }
        })
        .collect();
    Ok(labels.ok_or(BadUrl::International)?.join("."))
}

/// `label` as RFC 3492 encodes it: its ASCII characters, then where each other one goes in, as
/// the distance from the one before.
fn punycode(label: &str) -> Option<String> {
    const BASE: u32 = 36;
    let digit = |value: u32| char::from(b"abcdefghijklmnopqrstuvwxyz0123456789"[value as usize]);
    let chars: Vec<char> = label.chars().collect();
    let is_known = |c: &char| c.is_ascii() || c.is_alphanumeric();
    if chars.len() > 63 || !chars.iter().all(is_known) {
        return None;
    }
    let mut encoded: String = chars.iter().filter(|c| c.is_ascii()).collect();
    let ascii = encoded.len() as u32;
    if ascii > 0 {
        encoded.push('-');
    }
    let (mut done, mut code, mut delta, mut bias) = (ascii, 128, 0u32, 72);
    while (done as usize) < chars.len() {
        let next = chars
            .iter()
            .map(|c| *c as u32)
            .filter(|c| *c >= code)
            .min()?;
        delta = delta.checked_add((next - code).checked_mul(done + 1)?)?;
        code = next;
        for c in &chars {
            if (*c as u32) < code {
                delta += 1;
            }
            if *c as u32 != code {
                continue;
            }
            let mut rest = delta;
            for step in (BASE..).step_by(BASE as usize) {
                let threshold = step.saturating_sub(bias).clamp(1, 26);
                if rest < threshold {
                    encoded.push(digit(rest));
                    break;
                }
                let value = threshold + (rest - threshold) % (BASE - threshold);
                encoded.push(digit(value));
                rest = (rest - threshold) / (BASE - threshold);
            }
            let halved = if done == ascii {
                delta / 700
            } else {
                delta / 2
            };
            let mut spread = halved + halved / (done + 1);
            bias = 0;
            while spread > (BASE - 1) * 26 / 2 {
                spread /= BASE - 1;
                bias += BASE;
            }
            bias += BASE * spread / (spread + 38);
            delta = 0;
            done += 1;
        }
        delta += 1;
        code += 1;
    }
    Some(encoded)
}

/// An IPv4 address in any form a browser takes, such as `127.1` or `0x7f000001`.
fn ipv4(host: &str) -> Result<Ipv4Addr, BadUrl> {
    let parts: Option<Vec<u64>> = (host.strip_suffix('.').unwrap_or(host).split('.'))
        .map(ipv4_part)
        .collect();
    let parts = parts.ok_or(BadUrl::Ipv4)?;
    let (last, first) = parts.split_last().ok_or(BadUrl::Ipv4)?;
    if first.len() > 3 || first.iter().any(|part| *part > 255) {
        return Err(BadUrl::Ipv4);
    }
    // The last part fills every byte that the parts before it leave.
    if *last >= 256u64.pow(4 - first.len() as u32) {
        return Err(BadUrl::Ipv4);
    }
    let high = (first.iter().enumerate()).fold(0, |sum, (at, part)| sum | part << (24 - 8 * at));
    Ok(Ipv4Addr::from((high | last) as u32))
}

fn ipv4_part(part: &str) -> Option<u64> {
    let lower = part.to_ascii_lowercase();
    let (digits, radix) = match (lower.strip_prefix("0x"), lower.strip_prefix('0')) {
        (Some(""), _) => return Some(0),
        (Some(hex), _) => (hex, 16),
        (None, Some(octal)) if !octal.is_empty() => (octal, 8),
        _ => (lower.as_str(), 10),
    };
    match digits.starts_with('+') {
        true => None,
        false => u64::from_str_radix(digits, radix).ok(),
    }
}

/// `path` with its `.` and `..` segments resolved and encoded for a request line.
fn normal_path(path: &str) -> String {
    let path = path.strip_prefix(['/', '\\']).unwrap_or(path);
    let mut segments: Vec<&str> = Vec::new();
    let mut parts = path.split(['/', '\\']).peekable();
    while let Some(part) = parts.next() {
        let dots = part.to_ascii_lowercase().replace("%2e", ".");
        let is_last = parts.peek().is_none();
        match dots.as_str() {
            "." | ".." => {
                if dots == ".." {
                    segments.pop();
                }
                if is_last {
                    segments.push("");
                }
            }
            _ => segments.push(part),
        }
    }
    let mut normal = String::with_capacity(path.len() + 1);
    for segment in segments {
        normal.push('/');
        normal.extend(utf8_percent_encode(segment, PATH));
    }
    normal
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row was read by the `url` crate first, which cielR used before.
    #[test]
    fn addresses_read_as_the_standard_says() {
        for (text, expected) in [
            ("http://a", "http://a/"),
            (
                " HTTPS://API.Example.com:443/V1?q=1#top\n",
                "https://api.example.com/V1?q=1",
            ),
            ("http://a:8080", "http://a:8080/"),
            ("http://a:/x", "http://a/x"),
            ("http:\\\\a\\b", "http://a/b"),
            ("http:/a/b", "http://a/b"),
            ("http://a/b/../c/./d/..", "http://a/c/"),
            ("http://a/%2E%2e/b", "http://a/b"),
            (
                "http://a/b c{d}?e f'\"é",
                "http://a/b%20c%7Bd%7D?e%20f%27%22%C3%A9",
            ),
            ("http://a?x", "http://a/?x"),
            ("http://a//b", "http://a//b"),
            ("http://127.1:3000/", "http://127.0.0.1:3000/"),
            ("http://0x7f.0.0.1/", "http://127.0.0.1/"),
            ("http://2130706433/", "http://127.0.0.1/"),
            ("http://[::1]:81/", "http://[::1]:81/"),
            ("http://[0:0::1]/", "http://[::1]/"),
            ("http://ex%61mple.com/", "http://example.com/"),
            ("http://user:pass@a/", "http://a/"),
            ("http://BÜCHER.Example/", "http://xn--bcher-kva.example/"),
            (
                "http://пример.испытание/",
                "http://xn--e1afmkfd.xn--80akhbyknj4f/",
            ),
            ("http://例え.テスト/", "http://xn--r8jz45g.xn--zckzah/"),
            ("http://xn--e1afmkfd.a/", "http://xn--e1afmkfd.a/"),
        ] {
            let read = Url::parse(text).map(|url| url.to_string());
            assert_eq!(read.as_deref(), Ok(expected), "{text}");
        }
    }

    #[test]
    fn what_is_no_address_fails() {
        for (text, expected) in [
            ("", BadUrl::NoScheme),
            ("not a url", BadUrl::NoScheme),
            ("/mcp", BadUrl::NoScheme),
            ("ftp://a/", BadUrl::Scheme),
            ("http://", BadUrl::NoHost),
            ("http://user@/", BadUrl::NoHost),
            ("http://a b/", BadUrl::Host),
            ("http://a%0d%0ab/", BadUrl::Host),
            ("http://a%2Fb/", BadUrl::Host),
            ("http://a:80a/", BadUrl::Port),
            ("http://a:65536/", BadUrl::Port),
            ("http://[::1/", BadUrl::Ipv6),
            ("http://[::1]x/", BadUrl::Port),
            ("http://1.2.3.256/", BadUrl::Ipv4),
            ("http://1.2.3.4.5/", BadUrl::Ipv4),
            ("http://a.1/", BadUrl::Ipv4),
            ("http://a😀.example/", BadUrl::International),
        ] {
            assert_eq!(Url::parse(text), Err(expected), "{text}");
        }
    }

    #[test]
    fn a_name_and_password_become_basic_credentials() {
        let credentials = |text| Url::parse(text).unwrap().credentials;
        // "us@er:p:ss", "user:" and ":pass"
        let expected = [
            ("http://us%40er:p%3Ass@a/", Some("Basic dXNAZXI6cDpzcw==")),
            ("http://user@a/", Some("Basic dXNlcjo=")),
            ("http://:pass@a/", Some("Basic OnBhc3M=")),
            ("http://@a/", None),
            ("http://a/", None),
        ];
        for (text, expected) in expected {
            assert_eq!(credentials(text).as_deref(), expected, "{text}");
        }
    }

    #[test]
    fn a_path_has_a_file_address() {
        let address = |path: &str| file_url(Path::new(path));
        #[cfg(unix)]
        let cases = [
            ("/", "file:///"),
            (
                "/home/a b/50%/é?#\\/",
                "file:///home/a%20b/50%25/%C3%A9%3F%23%5C",
            ),
        ];
        #[cfg(windows)]
        let cases = [
            (r"C:\", "file:///C:/"),
            (r"\\?\c:\a b\é", "file:///C:/a%20b/%C3%A9"),
            (r"\\Server\share\x", "file://server/share/x"),
        ];
        for (path, expected) in cases {
            assert_eq!(address(path).as_deref(), Some(expected), "{path}");
        }
        assert_eq!(address("a/b"), None);
    }
}
