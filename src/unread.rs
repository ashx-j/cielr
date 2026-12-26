//! The lines that wait until the client reads them. A process has 1 client, so all its sessions
//! share the count.

use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;
use tokio::time::timeout;

use crate::limits::{TOLD_WAIT, UNREAD_MAX_BYTES, UNREAD_WAIT};
use crate::tools::{CancelSignal, Input};

pub static CLIENT: Client = Client::new();

/// What the client has read of the lines sent to it.
pub struct Client {
    unread_bytes: AtomicUsize,
    sent_lines: AtomicUsize,
    read_lines: AtomicUsize,
    /// `read_lines` when a wait of `before_call` last ran out.
    stood_at: AtomicUsize,
    /// `read_lines` when a wait of `before_request` last ran out.
    passed_at: AtomicUsize,
    /// The lowest `read_lines` that a `before_request` waits for.
    awaited: AtomicUsize,
    /// Signalled when at most `UNREAD_MAX_BYTES` are unread again, and at `awaited`.
    fewer: Notify,
}

impl Client {
    const fn new() -> Client {
        Client {
            unread_bytes: AtomicUsize::new(0),
            sent_lines: AtomicUsize::new(0),
            read_lines: AtomicUsize::new(0),
            stood_at: AtomicUsize::new(usize::MAX),
            passed_at: AtomicUsize::new(usize::MAX),
            awaited: AtomicUsize::new(usize::MAX),
            fewer: Notify::const_new(),
        }
    }

    fn queued(&self, bytes: usize) {
        self.sent_lines.fetch_add(1, Ordering::SeqCst);
        self.unread_bytes.fetch_add(bytes, Ordering::SeqCst);
    }

    fn read(&self, bytes: usize) {
        let lines = self.read_lines.fetch_add(1, Ordering::SeqCst) + 1;
        let before = self.unread_bytes.fetch_sub(bytes, Ordering::SeqCst);
        let few = before > UNREAD_MAX_BYTES && before - bytes <= UNREAD_MAX_BYTES;
        let awaited = lines >= self.awaited.load(Ordering::SeqCst);
        if awaited {
            // Whoever waits for a later line hears of this one, and sets it again.
            self.awaited.store(usize::MAX, Ordering::SeqCst);
        }
        if few || awaited {
            self.fewer.notify_waiters();
        }
    }

    /// Before the first byte of a model request, waits until every line sent so far is written, so
    /// the client hears how a tool call ended before the provider does. The wait ends after
    /// `TOLD_WAIT`. After one that ran out there is no other until the client reads a line.
    pub async fn before_request(&self) {
        let sent = self.sent_lines.load(Ordering::SeqCst);
        let read = || self.read_lines.load(Ordering::SeqCst);
        if read() >= sent || self.passed_at.load(Ordering::SeqCst) == read() {
            return;
        }
        let written = async {
            loop {
                // Hears of every line read from here on.
                let fewer = self.fewer.notified();
                self.awaited.fetch_min(sent, Ordering::SeqCst);
                if read() >= sent {
                    return;
                }
                fewer.await;
            }
        };
        if timeout(TOLD_WAIT, written).await.is_err() {
            self.passed_at.store(read(), Ordering::SeqCst);
        }
    }

    /// Whether the client has read every line sent so far.
    pub fn is_up_to_date(&self) -> bool {
        self.unread_bytes.load(Ordering::SeqCst) == 0
    }

    /// Completes once at most `UNREAD_MAX_BYTES` are unread.
    pub async fn few(&self) {
        loop {
            // Hears of every line read from here on.
            let fewer = self.fewer.notified();
            if self.unread_bytes.load(Ordering::SeqCst) <= UNREAD_MAX_BYTES {
                return;
            }
            fewer.await;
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
        let has_few = || self.unread_bytes.load(Ordering::SeqCst) <= UNREAD_MAX_BYTES;
        let stood_at = self.stood_at.load(Ordering::SeqCst);
        if has_few() || stood_at == self.read_lines.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            () = self.few() => {}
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
    use std::pin::{Pin, pin};
    use std::task::{Context, Waker};
    use std::time::{Duration, Instant};

    use super::Client;
    use crate::limits::{TOLD_WAIT, UNREAD_MAX_BYTES, UNREAD_WAIT};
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

    /// A new timer wakes tokio's loop. Making one outside of a runtime, as here, panics.
    #[test]
    fn a_write_makes_no_timer_while_few_bytes_are_unread() {
        let client = Client::new();
        client.queued(UNREAD_MAX_BYTES);
        let write = Input::parse(tools::find("write"), r#"{"path": "a", "content": ""}"#);
        let cancel = CancelSignal::default();
        let mut call = pin!(client.before_call(&write, &cancel));
        let mut context = Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn a_request_waits_for_the_lines_before_it_and_only_once_for_a_client_that_stands_still() {
        run_test(Duration::from_secs(10), async {
            let client = Client::new();
            let goes = |request: Pin<&mut dyn Future<Output = ()>>| {
                let mut context = Context::from_waker(Waker::noop());
                request.poll(&mut context).is_ready()
            };
            assert!(goes(pin!(client.before_request())), "nothing is unread");

            client.queued(1);
            client.queued(1);
            let mut request = pin!(client.before_request());
            assert!(!goes(request.as_mut()));
            client.queued(1);
            client.read(1);
            assert!(!goes(request.as_mut()), "1 line before it is unread");
            client.read(1);
            assert!(goes(request.as_mut()), "it waits for a later line");

            for _ in 0..2 {
                let start = Instant::now();
                client.before_request().await;
                assert!(start.elapsed() >= TOLD_WAIT);
                assert!(goes(pin!(client.before_request())), "it waits again");
                client.queued(1);
                client.read(1);
            }
        });
    }
}
