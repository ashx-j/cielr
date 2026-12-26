//! Opening a connection before its request is ready.

use std::future::ready;
use std::io;
use std::net::ToSocketAddrs;
use std::pin::pin;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::thread;

use tokio::sync::oneshot;
use tokio::task::{self, JoinHandle};
use tokio::time::{Instant, timeout, timeout_at};

use super::connect::first_hop;
use super::connection::Connection;
use super::link::Link;
use super::{Client, Home, Origin, Shared, Stop, Url};

use crate::limits::{HTTP_AHEAD_ALONE, MODEL_CONNECT};

/// A connection that a task opens for the next request to `origin`.
pub(super) struct Opening {
    origin: Origin,
    since: Instant,
    /// Once open, it waits for that request among the idle ones.
    kept: bool,
    task: JoinHandle<io::Result<Link>>,
}

impl Opening {
    /// `None` when it failed, or when the server closed it meanwhile.
    async fn connection(&mut self) -> Option<Connection> {
        let link = (&mut self.task).await.ok()?.ok()?;
        let mut connection = Connection::new(link);
        connection.is_idle().then_some(connection)
    }

    #[cfg(test)]
    pub(super) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Closes the connection of `Client::open_ahead` when it is dropped, unless a request took it.
pub struct Ahead {
    client: Client,
    task: task::Id,
}

impl Drop for Ahead {
    fn drop(&mut self) {
        let mut opening = self.client.0.opening();
        opening.retain(|other| other.task.id() != self.task);
    }
}

impl Client {
    /// Whether a request to `url` finds a connection that is idle, or that `open_to_keep` opens.
    pub fn is_connected(&self, url: &Url) -> bool {
        let origin = Origin::of(url);
        let idle = self.0.idle().iter().any(|idle| idle.origin == origin);
        idle || (self.0.opening().iter()).any(|opening| opening.kept && opening.origin == origin)
    }

    /// Opens a connection for a request to `url` that is about to come, if `wanted` says so.
    /// `wanted` and the name lookup may block for long. They get a thread that nobody waits for,
    /// and while it runs this opens no other connection.
    pub fn open_ahead(
        &self,
        url: Url,
        wanted: impl FnOnce() -> bool + Send + 'static,
    ) -> Option<Ahead> {
        let task = self.start_opening(url, wanted, false)?;
        Some(Ahead {
            client: self.clone(),
            task,
        })
    }

    /// Like `open_ahead`, for a request that may come much later or never. The connection stays
    /// until its server closes it, like one that a request left.
    pub fn open_to_keep(&self, url: Url, wanted: impl FnOnce() -> bool + Send + 'static) {
        self.start_opening(url, wanted, true);
    }

    fn start_opening(
        &self,
        url: Url,
        wanted: impl FnOnce() -> bool + Send + 'static,
        kept: bool,
    ) -> Option<task::Id> {
        let (host, port) = first_hop(&url, self.proxy(&url)).ok()?;
        let host = host.to_owned();
        let looking = Arc::clone(&self.0.looking).try_acquire_owned().ok()?;
        let (sender, addresses) = oneshot::channel();
        let look = move || {
            if wanted() && !sender.is_closed() {
                let addresses = (host.as_str(), port).to_socket_addrs();
                let _ = sender.send(addresses.map(Iterator::collect));
            }
            drop(looking);
        };
        (thread::Builder::new().name("lookup".to_owned()))
            .spawn(look)
            .ok()?;
        let origin = Origin::of(&url);
        let client = self.clone();
        let task = task::spawn(async move {
            let link = async {
                let addresses = addresses.await.map_err(io::Error::other)?;
                client.link_to(&url, ready(addresses)).await
            };
            if !kept {
                return link.await;
            }
            let link = timeout(MODEL_CONNECT, link).await;
            client.keep_unless_taken(link.unwrap_or_else(|late| Err(late.into())))
        });
        let id = task.id();
        self.0.opening().push(Opening {
            origin,
            since: Instant::now(),
            kept,
            task,
        });
        Some(id)
    }

    /// Puts the link of the `Opening` whose task runs this among the idle connections. Hands it back
    /// when a request took the `Opening` and waits for it.
    fn keep_unless_taken(self, link: io::Result<Link>) -> io::Result<Link> {
        let me = task::id();
        let mut opening = self.0.opening();
        let Some(place) = opening.iter().position(|other| other.task.id() == me) else {
            drop(opening);
            return link;
        };
        let origin = opening.remove(place).origin.clone();
        drop(opening);
        Home {
            client: self,
            origin,
        }
        .keep(Connection::new(link?));
        Err(io::Error::other("the connection is an idle one"))
    }

    /// The connection of `open_ahead` to `origin`, or a new one to `url`. The network may have come
    /// back since the first one asked for its server, so a new one starts beside an old one that
    /// has no answer, and a failed one is as good as none.
    pub(super) async fn open(&self, origin: &Origin, url: &Url) -> io::Result<Connection> {
        let (client, to) = (self.clone(), url.clone());
        // A task of its own, because a handshake needs much of the stack and so do those who wait
        // for it.
        let new = async move {
            let mut task = task::spawn(async move { client.link(&to).await });
            let _stop = Stop(task.abort_handle());
            let link = (&mut task).await;
            let link = link.unwrap_or_else(|stopped| Err(stopped.into()));
            link.map(Connection::new)
        };
        let Some(mut opening) = self.0.take_opening(origin) else {
            return new.await;
        };
        let alone_until = opening.since + HTTP_AHEAD_ALONE;
        let mut early = pin!(opening.connection());
        if let Ok(early) = timeout_at(alone_until, early.as_mut()).await {
            return match early {
                Some(connection) => Ok(connection),
                None => new.await,
            };
        }
        tokio::select! {
            biased;
            Some(connection) = early => Ok(connection),
            connection = new => connection,
        }
    }
}

impl Shared {
    pub(super) fn opening(&self) -> MutexGuard<'_, Vec<Opening>> {
        self.opening.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_opening(&self, origin: &Origin) -> Option<Opening> {
        let mut opening = self.opening();
        let place = opening.iter().position(|other| other.origin == *origin)?;
        Some(opening.remove(place))
    }
}
