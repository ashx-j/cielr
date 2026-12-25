//! The lines that wait until the client reads them. A process has 1 client, so all its sessions
//! share the count.

use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

use crate::limits::{UNREAD_MAX_BYTES, UNREAD_WAIT};
use crate::tools::{CancelSignal, Input};

pub static CLIENT: Client = Client::new();

/// What the client has read of the lines sent to it.
pub struct Client {
    unread_bytes: AtomicUsize,
    read_lines: AtomicUsize,
    /// `read_lines` when a wait last ran out.
    stood_at: AtomicUsize,
    /// Signalled when at most `UNREAD_MAX_BYTES` are unread again.
    few: Notify,
}

impl Client {
    const fn new() -> Client {
        Client {
            unread_bytes: AtomicUsize::new(0),
            read_lines: AtomicUsize::new(0),
            stood_at: AtomicUsize::new(usize::MAX),
            few: Notify::const_new(),
        }
    }

    fn queued(&self, bytes: usize) {
        self.unread_bytes.fetch_add(bytes, Ordering::SeqCst);
    }

    fn read(&self, bytes: usize) {
        self.read_lines.fetch_add(1, Ordering::SeqCst);
        let before = self.unread_bytes.fetch_sub(bytes, Ordering::SeqCst);
        if before > UNREAD_MAX_BYTES && before - bytes <= UNREAD_MAX_BYTES {
            self.few.notify_waiters();
        }
    }

    /// Before a call that changes a file, waits until at most `UNREAD_MAX_BYTES` are unread, since
    /// the call's own line holds the text of the whole file. The wait ends on `cancel` and after
    /// `UNREAD_WAIT`. After one that ran out there is no other until the client reads a line.
    ///
    /// Run it before any check of the call: the file and the path may change during the wait.
    pub async fn before_call(&self, input: &Input, cancel: &CancelSignal) {
        if !matches!(input, Input::Write(_) | Input::Edit(_)) {
            return;
        }
        if self.stood_at.load(Ordering::SeqCst) == self.read_lines.load(Ordering::SeqCst) {
            return;
        }
        let few = async {
            loop {
                // Hears of every line read from here on.
                let fewer = self.few.notified();
                if self.unread_bytes.load(Ordering::SeqCst) <= UNREAD_MAX_BYTES {
                    return;
                }
                fewer.await;
            }
        };
        tokio::select! {
            () = few => {}
            () = cancel.cancelled() => {}
            () = tokio::time::sleep(UNREAD_WAIT) => {
                let read = self.read_lines.load(Ordering::SeqCst);
                self.stood_at.store(read, Ordering::SeqCst);
            }
        }
    }
}

/// A line that counts as unread until it is dropped.
pub struct UnreadLine(Vec<u8>);

impl UnreadLine {
    pub fn new(line: Vec<u8>) -> UnreadLine {
        CLIENT.queued(line.len());
        UnreadLine(line)
    }
}

impl Deref for UnreadLine {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for UnreadLine {
    fn drop(&mut self) {
        let length = self.0.len();
        drop(std::mem::take(&mut self.0));
        CLIENT.read(length);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::Client;
    use crate::limits::{UNREAD_MAX_BYTES, UNREAD_WAIT};
    use crate::tools::test_support::run_test;
    use crate::tools::{self, CancelSignal, Input};

    #[test]
    fn a_write_waits_for_the_client_but_not_past_a_cancel_and_only_once_for_one_that_stands_still()
    {
        run_test(UNREAD_WAIT * 5, async {
            let client = Client::new();
            let write = Input::parse(tools::find("write"), r#"{"path": "a", "content": ""}"#);
            let cancel = CancelSignal::default();
            let soon = Duration::from_millis(50);
            // How long the wait took when `then` runs after `soon`.
            let wait = async |then: &dyn Fn()| {
                let start = Instant::now();
                tokio::join!(client.before_call(&write, &cancel), async {
                    tokio::time::sleep(soon).await;
                    then();
                });
                start.elapsed()
            };
            client.queued(1);
            client.queued(UNREAD_MAX_BYTES);
            client.queued(1);
            let read = wait(&|| client.read(UNREAD_MAX_BYTES)).await;
            assert!((soon..UNREAD_WAIT).contains(&read));

            client.queued(UNREAD_MAX_BYTES);
            assert!(wait(&|| {}).await >= UNREAD_WAIT);
            assert!(wait(&|| {}).await < UNREAD_WAIT);

            client.read(1);
            assert!(wait(&|| {}).await >= UNREAD_WAIT);

            client.queued(1);
            client.read(1);
            assert!(wait(&|| cancel.cancel()).await < UNREAD_WAIT);
        });
    }
}
