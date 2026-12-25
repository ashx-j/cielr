//! Opening a connection while its request is still being prepared.

use std::io;
use std::sync::{MutexGuard, PoisonError};

use tokio::task::{self, JoinHandle};

use super::connection::Connection;
use super::link::Link;
use super::{Client, Origin, Shared, Url};

/// A connection that a task opens for the next request to `origin`.
pub(super) struct Opening {
    origin: Origin,
    task: JoinHandle<io::Result<Link>>,
}

#[cfg(test)]
impl Opening {
    pub(super) fn is_open(&self) -> bool {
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

    /// Opens a connection for a request to `url` that is about to come. The request takes it over
    /// with its outcome, so a server sees 1 try to connect as without this.
    pub fn open_ahead(&self, url: Url) -> Ahead {
        let origin = Origin::of(&url);
        let client = self.clone();
        let task = task::spawn(async move { client.link(&url).await });
        let ahead = Ahead {
            client: self.clone(),
            task: task.id(),
        };
        self.0.opening().push(Opening { origin, task });
        ahead
    }

    /// The connection `open_ahead` opens to `origin`, once it is there. `None` without one, and
    /// when the server closed it meanwhile.
    pub(super) async fn opened_ahead(&self, origin: &Origin) -> io::Result<Option<Connection>> {
        let opening = {
            let mut opening = self.0.opening();
            let place = opening.iter().position(|other| other.origin == *origin);
            place.map(|place| opening.remove(place))
        };
        let Some(mut opening) = opening else {
            return Ok(None);
        };
        let link = (&mut opening.task).await.map_err(io::Error::other)??;
        let mut connection = Connection::new(link);
        Ok(connection.is_idle().then_some(connection))
    }
}

impl Shared {
    pub(super) fn opening(&self) -> MutexGuard<'_, Vec<Opening>> {
        self.opening.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
