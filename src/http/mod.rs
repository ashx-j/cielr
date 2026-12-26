//! cielR's HTTP/1.1 client, for every request cielR makes.
//!
//! - `url` and `proxy` say where a request goes, `connect` opens the way there, and `link` is that
//!   way: a TCP stream with the layers of TLS over it.
//! - `connection` adds the bytes that arrived, `head` and `body` read an answer in them, and
//!   `answer` hands it out.
//! - `upload` sends a request body while it is written.
//! - `ahead` opens a connection before its request is ready.
//!
//! A request runs only while its caller waits for it, who sets the deadlines. An idle connection
//! stays open until its next use or until the server closes it, which is all that a task waits
//! for. The client never follows a redirect, and it sends a request once: what goes out twice is
//! the caller's decision.

mod ahead;
mod answer;
mod body;
mod connect;
mod connection;
#[cfg(test)]
mod golden;
mod head;
mod link;
mod proxy;
#[cfg(test)]
mod recorder;
#[cfg(test)]
mod tests;
mod upload;
mod url;

use std::fmt;
use std::future::poll_fn;
use std::io::{self, IoSlice};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;

use rustls::ClientConfig;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, oneshot};
use tokio::task::{self, AbortHandle};
use tokio::time::Instant;

pub use ahead::Ahead;
pub use answer::Answer;
pub use head::{BadHeader, Headers, reason};
pub use link::CHECKS;
pub use upload::{Body, Halted, PIECE, PIECES_AT_ONCE, Upload};
pub use url::{BadUrl, Url, file_path, file_url};

use ahead::Opening;
use connection::Connection;
use head::Head;
use link::Link;
use proxy::{Proxies, Proxy};

use crate::limits::MODEL_CONNECT;
use crate::tls::rest::Rest;
use crate::{identity, tasks, tls};

/// Sends requests and keeps the connections between them. Clones share the connections.
#[derive(Clone)]
pub struct Client(Arc<Shared>);

struct Shared {
    tls: Option<Tls>,
    proxies: Proxies,
    idle: Mutex<Vec<Idle>>,
    waiting: Mutex<Vec<Waiting>>,
    /// Taken by the next request to their origin.
    opening: Mutex<Vec<Opening>>,
    /// 1 permit, for the thread that `open_ahead` starts.
    looking: Arc<Semaphore>,
}

/// An open connection without a request.
struct Idle {
    origin: Origin,
    connection: Connection,
    /// The task that closes the connection when its server does.
    watch: Stop,
}

/// A request whose new connection is not open yet. It takes one that gets free before.
struct Waiting {
    origin: Origin,
    offer: oneshot::Sender<Connection>,
}

/// Stops a task when nobody needs it any more.
struct Stop(AbortHandle);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A connection takes requests for 1 of these.
#[derive(Clone, PartialEq, Eq)]
struct Origin {
    https: bool,
    host: String,
    port: u16,
}

impl Origin {
    fn of(url: &Url) -> Origin {
        Origin {
            https: url.https,
            host: url.host().to_owned(),
            port: url.port(),
        }
    }
}

/// Where a connection goes when its answer ended.
struct Home {
    client: Client,
    origin: Origin,
}

/// The same trust for 2 kinds of peers.
#[derive(Clone)]
struct Tls {
    to_servers: Arc<ClientConfig>,
    /// An `https` proxy, on the way to a server that gets TLS of its own.
    to_proxies: Arc<ClientConfig>,
    /// Read when a certificate is refused, before the connection is tried once more.
    rest: Option<Arc<Rest>>,
}

impl Tls {
    fn of_the_system() -> Result<Tls, rustls::Error> {
        let (config, rest) = tls::client_config()?;
        Ok(Tls {
            rest,
            ..config.into()
        })
    }
}

impl Client {
    /// A client that uses the proxies of the environment.
    pub fn new() -> Result<Client, Error> {
        Ok(Client::with(
            Some(Tls::of_the_system()?),
            Proxies::from_env(),
        ))
    }

    /// A client that uses no proxy. Without `tls` it reaches `http` addresses only, and loads no
    /// certificates.
    pub fn direct(tls: bool) -> Result<Client, Error> {
        let tls = tls.then(Tls::of_the_system).transpose()?;
        Ok(Client::with(tls, Proxies::default()))
    }

    /// A client whose requests to `https` addresses go through the proxy at `address`.
    #[cfg(test)]
    pub fn through(address: &str) -> Client {
        let tls = Tls::of_the_system().expect("the certificates load");
        let proxies = Proxies::of_variables(&[("HTTPS_PROXY", address)]);
        Client::with(Some(tls), proxies)
    }

    fn with(tls: Option<Tls>, proxies: Proxies) -> Client {
        Client(Arc::new(Shared {
            tls,
            proxies,
            idle: Mutex::default(),
            waiting: Mutex::default(),
            opening: Mutex::default(),
            looking: Arc::new(Semaphore::new(1)),
        }))
    }

    /// The same client without its connections and TLS sessions, so nothing leads a server back
    /// to the machine that this one talks to.
    pub fn apart(&self) -> Client {
        let tls = self.0.tls.as_ref().map(|tls| {
            let mut config = ClientConfig::clone(&tls.to_servers);
            config.resumption = tls::no_sessions_yet();
            Tls {
                rest: tls.rest.clone(),
                ..config.into()
            }
        });
        Client::with(tls, self.0.proxies.clone())
    }

    /// Finds or opens the connection for `request`. Until it is there, no byte of the request
    /// went out.
    pub async fn connect(&self, request: Request) -> Result<Connected, Error> {
        if let Some(why) = request.unusable {
            return Err(Error::Unusable(why.to_owned(), None));
        }
        let url = &request.url;
        if !url.has_usable_host() {
            let why = "Parsed Url is not a valid Uri".to_owned();
            return Err(Error::Unusable(why, Some(url.to_string())));
        }
        let origin = Origin::of(url);
        let kept = |connection: Connection| (Some(connection.link.sent()), connection);
        let (kept_at, connection) = match self.idle(&origin) {
            Some(connection) => kept(connection),
            None => {
                let mut freed = self.0.wait_for(&origin);
                let (client, to, at) = (self.clone(), url.clone(), origin.clone());
                // On the heap, since it is large and most requests find a connection.
                let mut opened = Box::pin(async move { client.open(&at, &to).await });
                tokio::select! {
                    biased;
                    Ok(connection) = &mut freed => {
                        self.keep_once_open(origin.clone(), opened);
                        kept(connection)
                    }
                    opened = &mut opened => {
                        let opened = opened.map_err(|cause| match &cause {
                            _ if connect::is_untrusted(&cause) => {
                                Error::Untrusted(url.to_string(), cause)
                            }
                            _ if connect::is_final(&cause) => {
                                Error::Unusable(cause.to_string(), Some(url.to_string()))
                            }
                            _ => Error::Connect(url.to_string(), cause),
                        });
                        (None, opened?)
                    }
                }
            }
        };
        Ok(Connected {
            connection,
            kept_at,
            home: Home {
                client: self.clone(),
                origin,
            },
            request,
        })
    }

    /// Keeps a connection whose request got another one meanwhile. Without it a message to an MCP
    /// server right before cielR ends would more often have to open its own, and come too late.
    fn keep_once_open(
        &self,
        origin: Origin,
        opened: impl Future<Output = io::Result<Connection>> + Send + Unpin + 'static,
    ) {
        let client = self.clone();
        tasks::spawn(async move {
            if let Ok(Ok(connection)) = CHECKS.timeout(MODEL_CONNECT, opened).await {
                Home { client, origin }.keep(connection);
            }
        });
    }

    pub async fn send(&self, request: Request, body: &[u8]) -> Result<Answer, Error> {
        self.connect(request).await?.send(body).await
    }

    async fn link(&self, url: &Url) -> io::Result<Link> {
        let (host, port) = connect::first_hop(url, self.proxy(url))?;
        self.link_to(url, look_up(host, port)).await
    }

    /// `addresses` are those of `connect::first_hop`. When the certificate is refused before all roots
    /// were read, this reads them and connects once more.
    async fn link_to(
        &self,
        url: &Url,
        addresses: impl Future<Output = io::Result<Vec<SocketAddr>>>,
    ) -> io::Result<Link> {
        let (proxy, tls) = (self.proxy(url), self.0.tls.as_ref());
        let rest = tls.and_then(|tls| tls.rest.as_ref());
        let due = rest.filter(|rest| rest.is_due());
        let opened = connect::open(url, proxy, tls, addresses).await;
        match (&opened, due) {
            (Err(error), Some(rest)) if connect::is_untrusted(error) => rest.read().await,
            _ => return opened,
        }
        let (host, port) = connect::first_hop(url, proxy)?;
        Box::pin(connect::open(url, proxy, tls, look_up(host, port))).await
    }

    fn proxy(&self, url: &Url) -> Option<&Proxy> {
        self.0.proxies.of(url.https, url.host())
    }

    fn idle(&self, origin: &Origin) -> Option<Connection> {
        let mut idle = self.0.idle();
        loop {
            let newest = idle.iter().rposition(|other| other.origin == *origin)?;
            let mut connection = idle.remove(newest).connection;
            if connection.is_idle() {
                return Some(connection);
            }
        }
    }
}

/// The addresses of `host`. A lookup that nobody waits for any more does not start, so while a name
/// server is silent the threads stay free for files.
async fn look_up(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(vec![(address, port).into()]);
    }
    let host = host.to_owned();
    let look = move || (host.as_str(), port).to_socket_addrs().map(Vec::from_iter);
    let looking = task::spawn_blocking(look);
    let _stop = Stop(looking.abort_handle());
    looking.await?
}

impl Shared {
    fn idle(&self) -> MutexGuard<'_, Vec<Idle>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn waiting(&self) -> MutexGuard<'_, Vec<Waiting>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives the next connection to `origin` that gets free, after those who waited before.
    fn wait_for(&self, origin: &Origin) -> oneshot::Receiver<Connection> {
        let (offer, freed) = oneshot::channel();
        let mut waiting = self.waiting();
        waiting.retain(|other| !other.offer.is_closed());
        waiting.push(Waiting {
            origin: origin.clone(),
            offer,
        });
        freed
    }

    /// Hands `connection` to a request that waits for one, or back.
    fn offer(&self, origin: &Origin, mut connection: Connection) -> Option<Connection> {
        let mut waiting = self.waiting();
        while let Some(first) = waiting.iter().position(|other| other.origin == *origin) {
            match waiting.remove(first).offer.send(connection) {
                Ok(()) => return None,
                Err(back) => connection = back,
            }
        }
        Some(connection)
    }
}

impl Home {
    fn keep(self, mut connection: Connection) {
        // A server that said more than its answer cannot be trusted to answer the next request.
        if !connection.is_idle() {
            return;
        }
        let shared = &self.client.0;
        let Some(connection) = shared.offer(&self.origin, connection) else {
            return;
        };
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let mut idle = shared.idle();
        let watch = runtime.spawn(close_with_server(Arc::downgrade(shared)));
        idle.push(Idle {
            origin: self.origin,
            connection,
            watch: Stop(watch.abort_handle()),
        });
    }
}

/// Waits next to the idle connection whose `watch` runs this. It wakes only when the server says
/// something, which between 2 requests is that it closed.
async fn close_with_server(client: Weak<Shared>) {
    let me = task::id();
    poll_fn(|cx| {
        let Some(client) = client.upgrade() else {
            return Poll::Ready(());
        };
        let mut idle = client.idle();
        let Some(at) = idle.iter().position(|other| other.watch.0.id() == me) else {
            return Poll::Ready(());
        };
        idle[at].connection.poll_unusable(cx).map(|()| {
            idle.remove(at);
        })
    })
    .await;
}

impl From<ClientConfig> for Tls {
    fn from(to_servers: ClientConfig) -> Tls {
        let mut to_proxies = to_servers.clone();
        to_proxies.alpn_protocols.clear();
        Tls {
            to_servers: Arc::new(to_servers),
            to_proxies: Arc::new(to_proxies),
            rest: None,
        }
    }
}

/// A request without its body.
pub struct Request {
    method: &'static str,
    url: Url,
    headers: Headers,
    /// Why it cannot go out.
    unusable: Option<&'static str>,
}

/// How a request says where its body ends.
enum Length {
    NoBody,
    Known(usize),
    Chunked,
}

impl Request {
    pub fn new(method: &'static str, url: Url) -> Request {
        Request {
            method,
            url,
            headers: Headers::default(),
            unusable: None,
        }
    }

    /// Adds a header. The client adds the ones that every request has, unless they are here.
    pub fn header(mut self, name: &str, value: impl AsRef<[u8]>) -> Request {
        if self.headers.add(name, value).is_err() {
            self.unusable = Some("a header's name or value has a character that none may have");
        }
        self
    }

    /// Starts with `headers`, in place of any so far.
    pub fn headers(mut self, headers: &Headers) -> Request {
        self.headers = headers.clone();
        self
    }

    /// The text of the head. `proxy` is the one that takes requests in plain text.
    fn head(&self, proxy: Option<&Proxy>, length: Length) -> Vec<u8> {
        let Request {
            method,
            url,
            headers,
            ..
        } = self;
        let proxy = proxy.filter(|_| !url.https);
        let mut head = match proxy {
            Some(_) => format!("{method} {url} HTTP/1.1\r\n"),
            None => format!("{method} {} HTTP/1.1\r\n", url.target()),
        }
        .into_bytes();
        let mut line = |name: &str, value: &[u8]| {
            for part in [name.as_bytes(), b": ", value, b"\r\n"] {
                head.extend_from_slice(part);
            }
        };
        // The name and password of the address come first, and `authorization` in their place.
        if let Some(credentials) = url.credentials() {
            if headers.get("authorization").is_none() {
                line("authorization", credentials.as_bytes());
            }
            (headers.all("authorization")).for_each(|value| line("authorization", value));
        }
        for (name, value) in headers.iter() {
            let is_written = name == "authorization" && url.credentials().is_some();
            // A length other than the body's would make the rest of it a request of its own.
            if !is_written && !matches!(name, "content-length" | "transfer-encoding") {
                line(name, value);
            }
        }
        let mut default = |name: &str, value: &str| {
            if headers.get(name).is_none() {
                line(name, value.as_bytes());
            }
        };
        default("accept", "*/*");
        default("user-agent", &user_agent());
        if let Some(credentials) = proxy.and_then(|proxy| proxy.credentials.as_deref()) {
            default("proxy-authorization", credentials);
        }
        default("host", url.authority());
        match length {
            Length::NoBody => {}
            Length::Known(bytes) => line("content-length", bytes.to_string().as_bytes()),
            Length::Chunked => line("transfer-encoding", b"chunked"),
        }
        head.extend_from_slice(b"\r\n");
        head
    }
}

fn user_agent() -> String {
    format!("{}/{}", identity::NAME, identity::VERSION)
}

/// A request and the connection it will go out on.
pub struct Connected {
    request: Request,
    connection: Connection,
    /// How many bytes had left on a connection from before the request, `None` on a new one.
    kept_at: Option<u64>,
    home: Home,
}

/// Why `Connected::stream` got no answer.
pub enum Unanswered<E> {
    Http(Error),
    /// The source of the body failed.
    Body(E),
}

impl Connected {
    /// Sends the request with `body`, and waits for the answer's head.
    pub async fn send(mut self, body: &[u8]) -> Result<Answer, Error> {
        let head = self.head(match body.len() {
            0 => Length::NoBody,
            bytes => Length::Known(bytes),
        });
        match self.connection.link.queue(&[&head, body].map(IoSlice::new)) {
            Ok(()) => self.answer().await,
            Err(cause) => Err(self.failed(cause)),
        }
    }

    /// Sends the request with the chunks `body` writes, and waits for the answer's head. When that
    /// comes earlier the body goes on until the answer is over, or until `refused_until` if it says
    /// that the request failed.
    pub async fn stream<B: Body>(
        mut self,
        body: &B,
        refused_until: Instant,
    ) -> Result<Answer, Unanswered<B::Error>> {
        let head = self.head(Length::Chunked);
        let mut upload = Upload::new(&mut self.connection, head, refused_until);
        let written = body.write_to(&mut upload).await;
        let came = match written {
            Ok(()) => upload.end(),
            Err(error) => match upload.halt() {
                Some(Ok(head)) => return self.answered(head, false).map_err(Unanswered::Http),
                Some(Err(cause)) => Err(cause),
                None => return Err(Unanswered::Body(error)),
            },
        };
        match came {
            Ok(Some(head)) => self.answered(head, true),
            Ok(None) => self.answer().await,
            Err(cause) => Err(self.failed(cause)),
        }
        .map_err(Unanswered::Http)
    }

    fn head(&self, length: Length) -> Vec<u8> {
        let Request { url, .. } = &self.request;
        let proxy = self.home.client.0.proxies.of(url.https, url.host());
        self.request.head(proxy, length)
    }

    /// Sends what is queued, and waits for the answer's head.
    async fn answer(mut self) -> Result<Answer, Error> {
        let head = std::future::poll_fn(|cx| self.connection.poll_head(cx)).await;
        let head = head.map_err(|cause| self.failed(cause))?;
        self.answered(head, true)
    }

    /// `whole` says whether the request has an end, without which none can follow it.
    fn answered(self, head: Head, whole: bool) -> Result<Answer, Error> {
        let asked_for_head = self.request.method == "HEAD";
        let home = (whole && !self.request.headers.close_the_connection()).then_some(self.home);
        Answer::new(head, asked_for_head, self.connection, home, !whole)
            .map_err(|cause| Error::Send(self.request.url.to_string(), cause))
    }

    /// The server may close a kept connection right before the request goes out.
    fn failed(&self, cause: io::Error) -> Error {
        let url = self.request.url.to_string();
        match self.kept_at == Some(self.connection.link.sent()) {
            true => Error::Stale(url, cause),
            false => Error::Send(url, cause),
        }
    }
}

/// Why a request failed. The strings are the address it went to, without a password.
#[derive(Debug)]
pub enum Error {
    /// The address, a header or the proxy cannot be used, so trying again is no use. The first
    /// string is why, and the second the address if there is one.
    Unusable(String, Option<String>),
    /// The server's certificate failed its check. Trying again at once is no use, but it can pass
    /// later, such as after the sign-in page of a hotel's network or with a corrected clock.
    Untrusted(String, io::Error),
    /// No connection, so the server got nothing.
    Connect(String, io::Error),
    /// A kept connection ended before any byte of the request left, so the server got nothing.
    Stale(String, io::Error),
    /// The connection broke, or no HTTP came back, before the answer's body.
    Send(String, io::Error),
    /// The answer's body broke off.
    Body(io::Error),
}

impl Error {
    /// What failed, without the address and the cause.
    pub fn what(&self) -> &'static str {
        match self {
            Error::Unusable(..) | Error::Untrusted(..) => "cannot send the request",
            Error::Connect(..) | Error::Stale(..) | Error::Send(..) => "error sending request",
            Error::Body(_) => "error decoding response body",
        }
    }

    /// Why, such as `Connection refused (os error 111)`. It holds no password, token or header.
    pub fn cause(&self) -> String {
        match self {
            Error::Unusable(why, _) => why.clone(),
            Error::Untrusted(_, cause)
            | Error::Connect(_, cause)
            | Error::Stale(_, cause)
            | Error::Send(_, cause)
            | Error::Body(cause) => {
                let mut why = cause.to_string();
                // rustls ends its text about a missing `close_notify` with a link to its own docs.
                if let Some(link) = why.find(": https://docs.rs/") {
                    why.truncate(link);
                }
                why
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.what())?;
        match self {
            Error::Untrusted(url, _)
            | Error::Connect(url, _)
            | Error::Stale(url, _)
            | Error::Send(url, _)
            | Error::Unusable(_, Some(url)) => {
                write!(f, " for url ({url})")?;
            }
            Error::Unusable(_, None) | Error::Body(_) => {}
        }
        write!(f, ": {}", self.cause())
    }
}

impl From<rustls::Error> for Error {
    fn from(error: rustls::Error) -> Error {
        Error::Unusable(error.to_string(), None)
    }
}

impl From<BadUrl> for Error {
    fn from(error: BadUrl) -> Error {
        Error::Unusable(error.to_string(), None)
    }
}
