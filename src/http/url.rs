//! The address of a request, for `http` and `https` only.

use std::borrow::Cow;
use std::fmt;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::percent_decode_str;
use url::ParseError;

/// An `http` or `https` address. Its text never holds the user name or password it was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub https: bool,
    port: u16,
    /// The `authorization` that the name and password before the host stand for.
    credentials: Option<String>,
    /// Without name, password and fragment.
    url: url::Url,
}

/// Why a text is no address cielR can send to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadUrl {
    Text(ParseError),
    Scheme,
}

impl fmt::Display for BadUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BadUrl::Text(error) => error.fmt(f),
            BadUrl::Scheme => f.write_str("URL scheme is not allowed"),
        }
    }
}

impl Url {
    pub fn parse(text: &str) -> Result<Url, BadUrl> {
        let mut url = url::Url::parse(text).map_err(BadUrl::Text)?;
        let https = match url.scheme() {
            "http" => false,
            "https" => true,
            _ => return Err(BadUrl::Scheme),
        };
        let (name, password) = (url.username(), url.password());
        let credentials =
            (!name.is_empty() || password.is_some()).then(|| basic(name, password));
        // Neither fails for an address with a host, which these 2 schemes always have.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_fragment(None);
        Ok(Url {
            https,
            port: url.port().unwrap_or(default_port(https)),
            credentials,
            url,
        })
    }

    /// In lower case, an IPv6 address in brackets.
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap_or_default()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The path and the query, as a request line has them.
    pub fn target(&self) -> &str {
        &self.url[url::Position::BeforePath..]
    }

    pub fn credentials(&self) -> Option<&str> {
        self.credentials.as_deref()
    }

    /// The host as a `host` header has it, with the port unless it is the scheme's own.
    pub fn authority(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.url[url::Position::BeforeHost..url::Position::AfterPort])
    }

    pub fn path(&self) -> &str {
        self.url.path()
    }

    pub fn query_pairs(&self) -> form_urlencoded::Parse<'_> {
        self.url.query_pairs()
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.url.fmt(f)
    }
}

/// The `file` address of an absolute path. `None` for a path without one, such as a device of
/// Windows.
pub fn file_url(path: &Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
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
            ("http://हिन्दी.भारत/", "http://xn--j2bd4cyah0f.xn--h2brj9c/"),
            (
                "http://வணக்கம்.இந்தியா/",
                "http://xn--clca4b6b5azlc.xn--xkc2dl3a5ee0h/",
            ),
            ("http://ที่นี่.ไทย/", "http://xn--o3ce7fb7gc.xn--o3cw4h/"),
            ("http://paral·lel.cat/", "http://xn--parallel-koa.cat/"),
            ("http://☃.net/", "http://xn--n3h.net/"),
            ("http://cafe\u{301}.fr/", "http://xn--caf-dma.fr/"),
            ("http://ｅｘａｍｐｌｅ.com/", "http://example.com/"),
            ("http://１２７.1/", "http://127.0.0.1/"),
        ] {
            let read = Url::parse(text).map(|url| url.to_string());
            assert_eq!(read.as_deref(), Ok(expected), "{text}");
        }
    }

    #[test]
    fn what_is_no_address_fails() {
        for (text, expected) in [
            ("", BadUrl::Text(ParseError::RelativeUrlWithoutBase)),
            ("not a url", BadUrl::Text(ParseError::RelativeUrlWithoutBase)),
            ("/mcp", BadUrl::Text(ParseError::RelativeUrlWithoutBase)),
            ("ftp://a/", BadUrl::Scheme),
            ("http://", BadUrl::Text(ParseError::EmptyHost)),
            ("http://user@/", BadUrl::Text(ParseError::EmptyHost)),
            ("http://a b/", BadUrl::Text(ParseError::IdnaError)),
            ("http://a%0d%0ab/", BadUrl::Text(ParseError::IdnaError)),
            ("http://a%2Fb/", BadUrl::Text(ParseError::IdnaError)),
            ("http://a:80a/", BadUrl::Text(ParseError::InvalidPort)),
            ("http://a:65536/", BadUrl::Text(ParseError::InvalidPort)),
            ("http://[::1/", BadUrl::Text(ParseError::InvalidIpv6Address)),
            ("http://[::1]x/", BadUrl::Text(ParseError::InvalidPort)),
            ("http://1.2.3.256/", BadUrl::Text(ParseError::InvalidIpv4Address)),
            ("http://1.2.3.4.5/", BadUrl::Text(ParseError::InvalidIpv4Address)),
            ("http://a.1/", BadUrl::Text(ParseError::InvalidIpv4Address)),
            ("http://xn--a/", BadUrl::Text(ParseError::IdnaError)),
            ("http://a．１/", BadUrl::Text(ParseError::InvalidIpv4Address)),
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
