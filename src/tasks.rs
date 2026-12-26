//! Tasks of the runtime and work on its blocking pool. tokio compiles about 3 KB of its own code
//! for each type of future or closure it is given. These functions box them first, so their callers
//! share a copy for each type of result. The code that only the Claude route runs calls tokio itself,
//! on purpose.

use std::any::Any;
use std::panic::resume_unwind;
use std::pin::Pin;

use tokio::task::{self, JoinError, JoinHandle};

/// `tokio::spawn`.
pub fn spawn<T: Send + 'static>(task: impl Future<Output = T> + Send + 'static) -> JoinHandle<T> {
    let task: Pin<Box<dyn Future<Output = T> + Send>> = Box::pin(task);
    tokio::spawn(task)
}

/// `tokio::task::spawn_local` for a task without a result.
pub fn spawn_local(task: impl Future<Output = ()> + 'static) {
    let task: Pin<Box<dyn Future<Output = ()>>> = Box::pin(task);
    task::spawn_local(task);
}

/// `tokio::task::spawn_blocking`: `work` starts at once, also when nobody waits for it.
#[track_caller]
pub fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = Result<T, JoinError>> {
    let work: Box<dyn FnOnce() -> Box<dyn Any + Send> + Send> = Box::new(|| Box::new(work()));
    let running = task::spawn_blocking(work);
    async {
        let result = running.await?.downcast();
        Ok(*result.expect("the work returns a T"))
    }
}

/// Runs `work` on the blocking pool and waits for its result. A panic in it goes on here.
pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => resume_unwind(error.into_panic()),
    }
}
