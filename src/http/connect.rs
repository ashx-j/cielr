//! From an address to an open link: the name lookup, the TCP connection, the proxy and TLS.

use std::fmt;
use std::future::poll_fn;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::pin::pin;
use std::task::Poll;

use socket2::{SockRef, TcpKeepalive};
use tokio::io::ReadBuf;
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;

use super::link::{Link, tls_session};
use super::proxy::{Proxy, Scheme};
use super::url::{Url, bare};
use super::{Tls, head, user_agent};
use crate::limits::{HTTP_KEEPALIVE, HTTP_OTHER_FAMILY_AFTER, HTTP_TUNNEL_HEAD_MAX_BYTES};

/// The host and the port that `open` connects to.
pub fn first_hop<'a>(url: &'a Url, proxy: Option<&'a Proxy>) -> io::Result<(&'a str, u16)> {
    let (host, port) = match proxy {
        None => (url.host(), url.port()),
        Some(proxy) => {
            if let Scheme::Socks(scheme) = &proxy.scheme {
                let why = format!("unsupported scheme {scheme}");
                return Err(io::Error::new(io::ErrorKind::Unsupported, why));
            }
            (proxy.host.as_str(), proxy.port)
        }
    };
    if host.is_empty() {
        return Err(io::Error::other("the address has no host"));
    }
    Ok((bare(host), port))
}

/// Opens a link to the server of `url`, or to the proxy that takes requests for it in plain text.
/// `addresses` are those of `first_hop`.
pub async fn open(
    url: &Url,
    proxy: Option<&Proxy>,
    tls: Option<&Tls>,
    addresses: impl Future<Output = io::Result<Vec<SocketAddr>>>,
) -> io::Result<Link> {
    let tls = || tls.ok_or_else(|| io::Error::other("this client speaks no TLS"));
    let session = || tls_session(&tls()?.to_servers, url.host());
    let connected = tcp(addresses);
    let Some(proxy) = proxy else {
        if !url.https {
            return Ok(Link::tcp(connected.await?));
        }
        let (stream, session) = beside(connected, session).await?;
        return Link::tcp(stream).secured(session?).await;
    };
    let mut link = if proxy.scheme == Scheme::Https {
        let session = || {
            let config = match url.https {
                true => &tls()?.to_proxies,
                false => &tls()?.to_servers,
            };
            tls_session(config, &proxy.host)
        };
        let (stream, session) = beside(connected, session).await?;
        Link::tcp(stream).secured(session?).await?
    } else {
        Link::tcp(connected.await?)
    };
    if !url.https {
        return Ok(link);
    }
    let tunnel = tunnel(&mut link, url, proxy.credentials.as_deref());
    let ((), session) = beside(tunnel, session).await?;
    link.secured(session?).await
}

/// Waits for `other`, the other side of a connection, and does `work` meanwhile. When `other`
/// fails, its error is the one returned.
async fn beside<T, W>(
    other: impl Future<Output = io::Result<T>>,
    work: impl FnOnce() -> W,
) -> io::Result<(T, W)> {
    let mut other = pin!(other);
    // Polled once first, so that the other side has its question before the work starts.
    let early = match poll_fn(|cx| Poll::Ready(other.as_mut().poll(cx))).await {
        Poll::Ready(answer) => Some(answer?),
        Poll::Pending => None,
    };
    let worked = work();
    let answer = match early {
        Some(answer) => answer,
        None => other.await?,
    };
    Ok((answer, worked))
}

/// Connects to the first of a host's `addresses` that answers. A host may have addresses of 2 kinds,
/// IPv6 and IPv4, 1 of which may not work here. The kind the system names first gets a head
/// start of `HTTP_OTHER_FAMILY_AFTER`.
async fn tcp(
    addresses: impl Future<Output = io::Result<Vec<SocketAddr>>>,
) -> io::Result<TcpStream> {
    let addresses = addresses.await?;
    let preferred = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let (first, second): (Vec<_>, Vec<_>) =
        (addresses.into_iter()).partition(|address| address.is_ipv6() == preferred);
    if second.is_empty() {
        return any_of(&first).await;
    }
    let mut first = pin!(any_of(&first));
    let mut second = pin!(any_of(&second));
    if let Ok(connected) = timeout(HTTP_OTHER_FAMILY_AFTER, first.as_mut()).await {
        return match connected {
            Ok(stream) => Ok(stream),
            Err(_) => second.await,
        };
    }
    tokio::select! {
        connected = first.as_mut() => match connected {
            Ok(stream) => Ok(stream),
            Err(_) => second.await,
        },
        connected = second.as_mut() => match connected {
            Ok(stream) => Ok(stream),
            Err(_) => first.await,
        },
    }
}

/// Tries `addresses` in order. Fails with the error of the first one.
async fn any_of(addresses: &[SocketAddr]) -> io::Result<TcpStream> {
    let mut failed = None;
    for address in addresses {
        match connect(*address).await {
            Ok(stream) => return Ok(stream),
            Err(error) => failed = failed.or(Some(error)),
        }
    }
    let none = || io::Error::new(io::ErrorKind::NotConnected, "Network unreachable");
    Err(failed.unwrap_or_else(none))
}

async fn connect(address: SocketAddr) -> io::Result<TcpStream> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    // A peer that vanished is noticed within about a minute, also while a model thinks and sends
    // nothing. A socket that takes none of these options works without them.
    let options = SockRef::from(&socket);
    let keepalive = TcpKeepalive::new()
        .with_time(HTTP_KEEPALIVE)
        .with_interval(HTTP_KEEPALIVE);
    #[cfg(not(windows))]
    let keepalive = keepalive.with_retries(crate::limits::HTTP_KEEPALIVE_PROBES);
    let _ = options.set_tcp_keepalive(&keepalive);
    #[cfg(target_os = "linux")]
    let _ = options.set_tcp_user_timeout(Some(crate::limits::HTTP_UNACKNOWLEDGED_MAX));
    let stream = socket.connect(address).await?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// The proxy wants a name and password, or others than it got.
#[derive(Debug)]
pub struct NoProxySignIn;

impl fmt::Display for NoProxySignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("tunnel error: proxy authorization required")
    }
}

impl std::error::Error for NoProxySignIn {}

/// Whether every other try to connect fails like this: a proxy that wants another sign-in, a SOCKS
/// proxy (`first_hop`), or a server whose certificate fails its check.
pub fn is_final(cause: &io::Error) -> bool {
    is_untrusted(cause)
        || cause.get_ref().is_some_and(|inner| {
            inner.is::<NoProxySignIn>() || cause.kind() == io::ErrorKind::Unsupported
        })
}

/// Whether the server's certificate failed its check.
pub fn is_untrusted(cause: &io::Error) -> bool {
    let inner = cause.get_ref().and_then(|inner| inner.downcast_ref());
    matches!(inner, Some(rustls::Error::InvalidCertificate(_)))
}

/// Asks the proxy at the end of `link` for a connection to the server of `url`.
async fn tunnel(link: &mut Link, url: &Url, credentials: Option<&str>) -> io::Result<()> {
    let refused = |why: &str| Err(io::Error::other(format!("tunnel error: {why}")));
    let to = format!("{}:{}", url.host(), url.port());
    let mut ask = format!(
        "CONNECT {to} HTTP/1.1\r\nHost: {to}\r\nuser-agent: {}\r\n",
        user_agent()
    );
    if let Some(credentials) = credentials {
        ask += &format!("proxy-authorization: {credentials}\r\n");
    }
    ask += "\r\n";
    link.queue(&[IoSlice::new(ask.as_bytes())])?;
    poll_fn(|cx| link.poll_flush(cx)).await?;

    let mut answer = vec![0; HTTP_TUNNEL_HEAD_MAX_BYTES];
    let mut filled = 0;
    while filled < answer.len() {
        let mut into = ReadBuf::new(&mut answer[filled..]);
        match poll_fn(|cx| link.poll_read(cx, &mut into)).await? {
            0 => return refused("unexpected end of file"),
            read => filled += read,
        }
        match head::parse(&answer[..filled]) {
            Ok(None) => {}
            Ok(Some(head)) if head.status == 200 => return Ok(()),
            Ok(Some(head)) if head.status == 407 => return Err(io::Error::other(NoProxySignIn)),
            Ok(Some(_)) | Err(_) => return refused("unsuccessful"),
        }
    }
    refused("proxy response headers too long")
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::{beside, tcp};
    use crate::model::testkit::run;

    #[test]
    fn work_beside_a_wait_does_not_wait_for_its_end() {
        run(Duration::from_secs(10), async {
            let (sender, worked) = oneshot::channel();
            let other = async { worked.await.map_err(io::Error::other) };
            let (answer, sent) = beside(other, || sender.send("hello")).await.unwrap();
            assert_eq!((answer, sent), ("hello", Ok(())));
        });
    }

    #[test]
    fn a_host_is_reached_at_its_second_address() {
        let listen = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (server, gone) = (listen(), listen());
        let (open, closed) = (server.local_addr().unwrap(), gone.local_addr().unwrap());
        drop(gone);
        let other_kind = SocketAddr::from((Ipv6Addr::LOCALHOST, closed.port()));
        run(Duration::from_secs(10), async {
            for first in [closed, other_kind] {
                let stream = tcp(ready(Ok(vec![first, open]))).await.unwrap();
                assert_eq!(stream.peer_addr().unwrap(), open);
            }
            assert!(tcp(ready(Ok(vec![closed, other_kind]))).await.is_err());
        });
    }
}
