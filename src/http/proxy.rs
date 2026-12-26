//! The proxies the environment names.
//!
//! `HTTPS_PROXY` and `HTTP_PROXY` name the proxy for each kind of address, and `ALL_PROXY` the one
//! for a kind that has none of its own. `NO_PROXY` lists the hosts that need none. Each may be in
//! lower case, and the upper case one counts when both are set.

use std::ffi::OsString;
use std::io::{self, Write};
use std::net::IpAddr;

use super::url::{bare, basic, default_port};
use crate::identity::NAME;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proxy {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    /// The `proxy-authorization` of the name and password in the proxy's address.
    pub credentials: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
    /// Every request for this proxy fails: cielR does not speak SOCKS, and going around a proxy
    /// that the user set would show the request to a network they did not choose.
    Socks(String),
}

/// Which addresses go through which proxy.
#[derive(Clone, Default)]
pub struct Proxies {
    http: Option<Proxy>,
    https: Option<Proxy>,
    without: Vec<Rule>,
}

#[derive(Clone)]
enum Rule {
    All,
    Address(IpAddr),
    /// The first `u8` bits of an address.
    Network(IpAddr, u8),
    /// The domain and all below it.
    Domain(String),
}

impl Proxies {
    /// Warns on stderr about variables it cannot read, by name, because a value may hold a password.
    pub fn from_env() -> Proxies {
        let mut ignored = Vec::new();
        let proxies = Proxies::read(|name| std::env::var_os(name), &mut ignored);
        if !ignored.is_empty() {
            let names = ignored.join(", ");
            let why = "no proxy address can be read from it";
            let _ = writeln!(io::stderr(), "{NAME}: ignoring {names}, because {why}");
        }
        proxies
    }

    /// Adds the name of each proxy variable that is set to something else to `ignored`.
    fn read(variable: impl Fn(&str) -> Option<OsString>, ignored: &mut Vec<String>) -> Proxies {
        // In a CGI script, HTTP_PROXY is the `proxy` header of whoever sent the request.
        if variable("REQUEST_METHOD").is_some() {
            return Proxies::default();
        }
        let mut named = |upper: &str| {
            let mut unread = None;
            for name in [upper, &upper.to_ascii_lowercase()] {
                match variable(name).map(OsString::into_string) {
                    None => {}
                    Some(Err(_)) => unread = Some(name.to_owned()),
                    Some(Ok(value)) => {
                        let read = proxy(&value);
                        if read.is_none() && !value.is_empty() {
                            ignored.push(name.to_owned());
                        }
                        return read;
                    }
                }
            }
            ignored.extend(unread);
            None
        };
        let text = |name: &str| variable(name)?.into_string().ok();
        let hosts = text("NO_PROXY").or_else(|| text("no_proxy"));
        let all = named("ALL_PROXY");
        Proxies {
            http: named("HTTP_PROXY").or_else(|| all.clone()),
            https: named("HTTPS_PROXY").or(all),
            without: (hosts.unwrap_or_default().split(','))
                .filter_map(|entry| rule(entry.trim()))
                .collect(),
        }
    }

    #[cfg(test)]
    pub fn all_through(proxy: Proxy) -> Proxies {
        Proxies {
            http: Some(proxy.clone()),
            https: Some(proxy),
            without: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn of_variables(variables: &[(&str, &str)]) -> Proxies {
        Proxies::of_variables_or(variables, &mut Vec::new())
    }

    #[cfg(test)]
    fn of_variables_or(variables: &[(&str, &str)], ignored: &mut Vec<String>) -> Proxies {
        let variable = |name: &str| {
            let value = variables.iter().find(|(set, _)| *set == name)?.1;
            Some(value.into())
        };
        Proxies::read(variable, ignored)
    }

    pub fn of(&self, https: bool, host: &str) -> Option<&Proxy> {
        let proxy = if https { &self.https } else { &self.http };
        proxy.as_ref().filter(|_| !self.goes_without(bare(host)))
    }

    fn goes_without(&self, host: &str) -> bool {
        let address: Option<IpAddr> = host.parse().ok();
        self.without.iter().any(|rule| match (rule, address) {
            (Rule::Address(one), Some(address)) => *one == address,
            (Rule::Network(network, bits), Some(address)) => shares(*network, address, *bits),
            (Rule::All, None) => true,
            (Rule::Domain(domain), None) => is_within(host, domain),
            _ => false,
        })
    }
}

/// Reads a proxy's address, with or without a scheme. One that is none counts as not set. One with
/// a port and no host is a proxy that nothing reaches, so no request goes around it.
fn proxy(value: &str) -> Option<Proxy> {
    let (scheme, authority) = match value.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = match scheme.to_ascii_lowercase().as_str() {
                "http" => Scheme::Http,
                "https" => Scheme::Https,
                // In upper case it counts as none, as it did with reqwest.
                socks @ ("socks4" | "socks4a" | "socks5" | "socks5h") if socks == scheme => {
                    Scheme::Socks(socks.to_owned())
                }
                _ => return None,
            };
            (scheme, rest.split(['/', '?', '#']).next()?)
        }
        None if value == "*" || value.contains(['/', '?', '#']) => return None,
        None => (Scheme::Http, value),
    };
    let is_plain = |b: u8| b.is_ascii_graphic() && !b"\"<>\\^`{|}".contains(&b);
    if !authority.bytes().all(is_plain) {
        return None;
    }
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => (Some(userinfo), host_port),
        None => (None, authority),
    };
    if !is_read_by_http(host_port) {
        return None;
    }
    let host_end = match host_port.rfind(']') {
        Some(bracket) => bracket + 1,
        None => host_port.find(':').unwrap_or(host_port.len()),
    };
    let (host, port) = host_port.split_at(host_end);
    let port = port.strip_prefix(':').and_then(|port| port.parse().ok());
    Some(Proxy {
        host: host.to_owned(),
        port: port.unwrap_or(default_port(scheme == Scheme::Https)),
        scheme,
        credentials: userinfo.map(|userinfo| match userinfo.split_once(':') {
            Some((name, password)) => basic(name, Some(password)),
            None => basic(userinfo, None),
        }),
    })
}

/// Whether the `http` crate, which read the variables before, takes `host_port` as a host with or
/// without a port. Many machines have a broken variable, such as the `%HTTP_PROXY%` that Windows
/// leaves when there is no such variable. It counted as none, so requests still have to go out.
fn is_read_by_http(host_port: &str) -> bool {
    let (before, address, after) = match host_port.split_once('[') {
        Some((before, rest)) => match rest.split_once(']') {
            Some((address, after)) => (before, address, after),
            None => return false,
        },
        None => ("", "", host_port),
    };
    !host_port.is_empty()
        && !before.contains(['%', ']'])
        && !address.contains('[')
        && !after.contains(['%', '[', ']'])
        && after.matches(':').count() <= 1
}

fn rule(entry: &str) -> Option<Rule> {
    if entry.is_empty() {
        return None;
    }
    if let Some((address, bits)) = entry.split_once('/')
        && let (Ok(address), Ok(bits)) = (address.parse::<IpAddr>(), bits.parse::<u8>())
        && bits <= if address.is_ipv4() { 32 } else { 128 }
    {
        return Some(Rule::Network(address, bits));
    }
    Some(match entry.parse() {
        Ok(address) => Rule::Address(address),
        Err(_) if entry == "*" => Rule::All,
        Err(_) => Rule::Domain(
            entry
                .strip_prefix('.')
                .unwrap_or(entry)
                .to_ascii_lowercase(),
        ),
    })
}

fn is_within(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    (host.strip_suffix(domain)).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// Whether 2 addresses of the same kind have the same first `bits` bits.
fn shares(network: IpAddr, address: IpAddr, bits: u8) -> bool {
    let bits = u32::from(bits);
    match (network, address) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let differing = u32::from(a) ^ u32::from(b);
            differing.checked_shr(32 - bits).unwrap_or(0) == 0
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let differing = u128::from(a) ^ u128::from(b);
            differing.checked_shr(128 - bits).unwrap_or(0) == 0
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(proxies: &Proxies, https: bool, host: &str) -> Option<String> {
        proxies.of(https, host).map(|proxy| proxy.host.clone())
    }

    #[test]
    fn each_kind_of_address_has_its_own_proxy() {
        let all = Proxies::of_variables(&[("ALL_PROXY", "all"), ("https_proxy", "lower")]);
        assert_eq!(host(&all, false, "a").as_deref(), Some("all"));
        assert_eq!(host(&all, true, "a").as_deref(), Some("lower"));

        let both = Proxies::of_variables(&[("HTTPS_PROXY", "upper"), ("https_proxy", "lower")]);
        assert_eq!(host(&both, true, "a").as_deref(), Some("upper"));
        assert_eq!(host(&both, false, "a"), None);

        // A variable set to nothing counts as set.
        let empty = Proxies::of_variables(&[("HTTPS_PROXY", ""), ("https_proxy", "lower")]);
        assert_eq!(host(&empty, true, "a"), None);

        let cgi = Proxies::of_variables(&[("HTTP_PROXY", "evil"), ("REQUEST_METHOD", "GET")]);
        assert_eq!(host(&cgi, false, "a"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_variable_that_is_no_text_is_still_set() {
        use std::os::unix::ffi::OsStringExt;

        let with = |odd: &str| {
            let mut ignored = Vec::new();
            let variable = |name: &str| match name {
                _ if name == odd => Some(OsString::from_vec(vec![0xff])),
                "http_proxy" => Some("proxy".into()),
                _ => None,
            };
            (Proxies::read(variable, &mut ignored), ignored)
        };
        assert_eq!(host(&with("REQUEST_METHOD").0, false, "a"), None);
        // One that nobody can read gives way to the one in lower case.
        let (proxies, ignored) = with("HTTP_PROXY");
        assert_eq!(host(&proxies, false, "a").as_deref(), Some("proxy"));
        assert!(ignored.is_empty(), "{ignored:?}");
        assert_eq!(with("HTTPS_PROXY").1, ["HTTPS_PROXY"]);
    }

    #[test]
    fn a_variable_that_holds_no_proxy_is_named() {
        for (variables, names) in [
            (
                &[("HTTPS_PROXY", "ftp://me:secret@proxy")][..],
                &["HTTPS_PROXY"][..],
            ),
            (
                &[("http_proxy", "%HTTP_PROXY%"), ("ALL_PROXY", "all")],
                &["http_proxy"],
            ),
            (
                &[("ALL_PROXY", "a proxy"), ("HTTP_PROXY", "*")],
                &["ALL_PROXY", "HTTP_PROXY"],
            ),
            (
                &[("HTTPS_PROXY", ""), ("HTTP_PROXY", "socks5://proxy")],
                &[],
            ),
        ] {
            let mut ignored = Vec::new();
            Proxies::of_variables_or(variables, &mut ignored);
            assert_eq!(ignored, names, "{variables:?}");
        }
    }

    /// What `http` 1.5.0 and hyper-util 0.1.21 do with each value.
    #[test]
    fn a_broken_variable_is_no_proxy() {
        for none in [
            "%HTTP_PROXY%",
            "http://%HTTP_PROXY%",
            "http://prox%79:3128",
            "http://user:pass@prox%79:3128",
            "http://::1:3128",
            "http://proxy:3128:80",
            "http://[::1]:3128:80",
            "http://[::1:3128",
            "http://::1]:3128",
            "http://[[::1]]:3128",
            "http://[::1][::1]:3128",
            "http://[::1]%79:3128",
            "http://user@",
            "proxy:3128:80",
            "*",
        ] {
            assert_eq!(proxy(none), None, "{none}");
        }
        for (value, host, port) in [
            ("http://us%40er:p%3Ass@proxy:3128", "proxy", 3128),
            ("http://[fe80::1%25eth0]:3128", "[fe80::1%25eth0]", 3128),
            ("http://[::1]", "[::1]", 80),
            ("http://proxy:", "proxy", 80),
            ("http://proxy:99999", "proxy", 80),
            ("http://*:3128", "*", 3128),
        ] {
            let read = proxy(value).map(|read| (read.host, read.port));
            assert_eq!(read, Some((host.to_owned(), port)), "{value}");
        }
    }

    #[test]
    fn a_proxy_is_an_address_with_or_without_a_scheme() {
        let read = |value: &str| {
            let read = proxy(value)?;
            Some((read.scheme, read.host, read.port, read.credentials))
        };
        let plain = |scheme, host: &str, port| Some((scheme, host.to_owned(), port, None));
        assert_eq!(read("proxy:3128"), plain(Scheme::Http, "proxy", 3128));
        assert_eq!(read("proxy"), plain(Scheme::Http, "proxy", 80));
        assert_eq!(read("HTTP://proxy/x"), plain(Scheme::Http, "proxy", 80));
        assert_eq!(read("https://proxy"), plain(Scheme::Https, "proxy", 443));
        // Nobody uses what follows the port, so nothing in it lets a request past the proxy.
        for rest in ["/\\^`{|}\"ü", "?a={b}", "#ü", "/a b"] {
            let read = read(&format!("http://proxy:3128{rest}"));
            assert_eq!(read, plain(Scheme::Http, "proxy", 3128), "{rest}");
        }
        assert_eq!(
            read("http://[::1]:3128"),
            plain(Scheme::Http, "[::1]", 3128)
        );
        assert_eq!(read("http://:3128"), plain(Scheme::Http, "", 3128));
        let socks = Scheme::Socks("socks5h".into());
        assert_eq!(read("socks5h://proxy:1080"), plain(socks, "proxy", 1080));
        for none in [
            "",
            "ftp://proxy",
            "SOCKS5://proxy",
            "proxy/x",
            "http://",
            "a proxy",
            "http://ü",
            "http://a^b/",
        ] {
            assert_eq!(read(none), None, "{none}");
        }
        // "us@er:p:ss" and "user:"
        let (.., credentials) = read("http://us%40er:p%3Ass@proxy:1").unwrap();
        assert_eq!(credentials.as_deref(), Some("Basic dXNAZXI6cDpzcw=="));
        let (.., credentials) = read("user@proxy:1").unwrap();
        assert_eq!(credentials.as_deref(), Some("Basic dXNlcjo="));
    }

    #[test]
    fn no_proxy_lists_domains_addresses_and_networks() {
        let without = " example.com, .dot.org,10.1.0.0/16,192.168.3.4,::1,fe80::/10,1.2.3.4/33";
        let listed = Proxies::of_variables(&[("ALL_PROXY", "proxy"), ("no_proxy", without)]);
        for host in [
            "example.com",
            "API.Example.Com",
            "dot.org",
            "a.dot.org",
            "10.1.200.3",
            "192.168.3.4",
            "[::1]",
            "[fe80::5]",
        ] {
            assert!(listed.of(true, host).is_none(), "{host} needs no proxy");
        }
        for host in [
            "notexample.com",
            "example.com.evil.org",
            "10.2.0.1",
            "192.168.3.5",
            "[::2]",
            "1.2.3.4",
            "org",
        ] {
            assert!(
                listed.of(true, host).is_some(),
                "{host} goes through the proxy"
            );
        }

        let star = Proxies::of_variables(&[("ALL_PROXY", "proxy"), ("NO_PROXY", "*")]);
        assert!(star.of(false, "any.where").is_none());
        // `*` stands for names only.
        assert!(star.of(false, "1.2.3.4").is_some());
        let wide = Proxies::of_variables(&[("ALL_PROXY", "proxy"), ("NO_PROXY", "0.0.0.0/0")]);
        assert!(wide.of(false, "1.2.3.4").is_none());
    }
}
