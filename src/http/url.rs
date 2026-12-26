//! The address of a request, for `http` and `https` only.

use std::fmt;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::percent_decode_str;
use url::{ParseError, Position};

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
        let credentials = (!name.is_empty() || password.is_some()).then(|| basic(name, password));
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

    /// `url` takes 4 characters in a host that no request may have there, such as in an address with
    /// a `{host}` that nobody filled in.
    pub fn has_usable_host(&self) -> bool {
        !self.host().contains(['"', '`', '{', '}'])
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The path and the query, as a request line has them.
    pub fn target(&self) -> &str {
        &self.url[Position::BeforePath..]
    }

    pub fn credentials(&self) -> Option<&str> {
        self.credentials.as_deref()
    }

    /// The host as a `host` header has it, with the port unless it is the scheme's own.
    pub fn authority(&self) -> &str {
        &self.url[Position::BeforeHost..Position::AfterPort]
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

/// The path a `file` address names, and the place in the file after its `#`. `None` for any other
/// address, and for one of another computer.
pub fn file_path(address: &str) -> Option<(PathBuf, Option<String>)> {
    let url = url::Url::parse(address).ok()?;
    // On Windows it would lead to a share, and to read that contacts the other computer.
    if url.scheme() != "file" || url.host().is_some() {
        return None;
    }
    let path = url.to_file_path().ok()?;
    let place = (url.fragment()).map(|place| percent_decode_str(place).decode_utf8_lossy().into());
    Some((path, place))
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

    #[test]
    fn a_file_of_another_computer_has_no_path() {
        assert_eq!(file_path("file://host/share/a.txt"), None);
        let own = std::env::temp_dir().join("a b");
        let address = file_url(&own)
            .unwrap()
            .replace("file:///", "file://localhost/");
        assert_eq!(file_path(&address), Some((own, None)));
    }

    #[test]
    fn an_address_reads_as_its_request_needs_it() {
        for (text, expected, host, port, target) in [
            (
                " HTTPS://API.Example.com:443/V1/../b c?q=1#top\n",
                "https://api.example.com/b%20c?q=1",
                "api.example.com",
                443,
                "/b%20c?q=1",
            ),
            ("http://a?x", "http://a/?x", "a", 80, "/?x"),
            (
                "http://u:p@127.1:3000",
                "http://127.0.0.1:3000/",
                "127.0.0.1",
                3000,
                "/",
            ),
            ("http://[0:0::1]:81/", "http://[::1]:81/", "[::1]", 81, "/"),
            (
                "http://bücher.de/",
                "http://xn--bcher-kva.de/",
                "xn--bcher-kva.de",
                80,
                "/",
            ),
        ] {
            let url = Url::parse(text).unwrap();
            assert_eq!(url.to_string(), expected);
            assert_eq!((url.host(), url.port(), url.target()), (host, port, target));
        }
    }

    #[test]
    fn what_is_no_address_fails() {
        for (text, expected) in [
            ("/mcp", "relative URL without a base"),
            ("ftp://a/", "URL scheme is not allowed"),
            ("http://", "empty host"),
            ("http://a:65536/", "invalid port number"),
            ("http://[::1]x/", "invalid IPv6 address"),
        ] {
            assert_eq!(
                Url::parse(text).unwrap_err().to_string(),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn the_address_of_a_path_escapes_what_an_address_would_read() {
        #[cfg(unix)]
        let paths = [("/a b/50%#?é", "file:///a%20b/50%25%23%3F%C3%A9")];
        #[cfg(windows)]
        let paths = [
            (r"C:\a b\50%#é", "file:///C:/a%20b/50%25%23%C3%A9"),
            (r"\\server\share\a", "file://server/share/a"),
        ];
        for (path, expected) in paths {
            assert_eq!(file_url(Path::new(path)).as_deref(), Some(expected));
        }
        assert_eq!(file_url(Path::new("a")), None);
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
}
