//! Opening a connection while its request is still being prepared.

use std::io;
use std::pin::pin;
use std::sync::{MutexGuard, PoisonError};

use tokio::task::{self, JoinHandle};
use tokio::time::{Instant, timeout_at};

use super::connection::Connection;
use super::link::Link;
use super::{Client, Origin, Shared, Url};

use crate::limits::HTTP_AHEAD_ALONE;

/// A connection that a task opens for the next request to `origin`.
pub(super) struct Opening {
    origin: Origin,
    since: Instant,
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
    /// Whether a request to `url` finds an idle connection.
    pub fn is_connected(&self, url: &Url) -> bool {
        let origin = Origin::of(url);
        self.0.idle().iter().any(|idle| idle.origin == origin)
    }

    /// Opens a connection for a request to `url` that is about to come.
    pub fn open_ahead(&self, url: Url) -> Ahead {
        let origin = Origin::of(&url);
        let client = self.clone();
        let task = task::spawn(async move { client.link(&url).await });
        let ahead = Ahead {
            client: self.clone(),
            task: task.id(),
        };
        self.0.opening().push(Opening {
            origin,
            since: Instant::now(),
            task,
        });
        ahead
    }

    /// The connection of `open_ahead` to `origin`, or a new one to `url`. The network may have come
    /// back since the first one asked for its server, so a new one starts beside an old one that
    /// has no answer, and a failed one is as good as none.
    pub(super) async fn open(&self, origin: &Origin, url: &Url) -> io::Result<Connection> {
        let new = async { self.link(url).await.map(Connection::new) };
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
