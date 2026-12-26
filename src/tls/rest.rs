//! Roots that are read only once a server needs them.

use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustls::client::danger::ServerCertVerifier;
use tokio::sync::Semaphore;
use tokio::task;

/// Checks with every root of the system.
pub struct All {
    pub verifier: Arc<dyn ServerCertVerifier>,
    /// A file or a folder could not be read, so a root may be missing.
    pub failed: bool,
}

/// Decides about the servers that the roots read before refuse.
pub struct Rest {
    read: Box<dyn Fn() -> Option<All> + Send + Sync>,
    all: Mutex<Option<All>>,
    /// 1 permit, so a disk that hangs holds 1 thread of the pool.
    reading: Arc<Semaphore>,
}

impl fmt::Debug for Rest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rest").finish_non_exhaustive()
    }
}

impl Rest {
    /// `read` may block. It gives `None` when the system has no root any more.
    pub fn new(read: impl Fn() -> Option<All> + Send + Sync + 'static) -> Arc<Rest> {
        Arc::new(Rest {
            read: Box::new(read),
            all: Mutex::default(),
            reading: Arc::new(Semaphore::new(1)),
        })
    }

    fn all(&self) -> MutexGuard<'_, Option<All>> {
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` before the first `read` ended.
    pub fn verifier(&self) -> Option<Arc<dyn ServerCertVerifier>> {
        self.all().as_ref().map(|all| all.verifier.clone())
    }

    /// Whether another `read` could change an answer.
    pub fn is_due(&self) -> bool {
        self.all().as_ref().is_none_or(|all| all.failed)
    }

    /// Reads the roots, unless another call did meanwhile. What was read stays when the caller stops
    /// waiting.
    pub async fn read(self: &Arc<Rest>) {
        let Ok(alone) = self.reading.clone().acquire_owned().await else {
            return;
        };
        if !self.is_due() {
            return;
        }
        let rest = self.clone();
        let read = move || {
            if let Some(all) = (rest.read)() {
                *rest.all() = Some(all);
            }
            drop(alone);
        };
        let _ = task::spawn_blocking(read).await;
    }
}

/// Whether a handshake ended because the server's certificate is not trusted.
pub fn is_refusal(error: &io::Error) -> bool {
    let cause = error.get_ref().and_then(|cause| cause.downcast_ref());
    matches!(cause, Some(rustls::Error::InvalidCertificate(_)))
}
