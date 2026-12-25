//! The lines that wait until the client reads them. A process has 1 client, so all its sessions
//! share the count.

use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

use crate::limits::{UNREAD_MAX_BYTES, UNREAD_WAIT};

static UNREAD: AtomicUsize = AtomicUsize::new(0);
static FEW: Notify = Notify::const_new();

/// A line that counts as unread until it is dropped.
pub struct Unread(Vec<u8>);

impl Unread {
    pub fn new(line: Vec<u8>) -> Unread {
        UNREAD.fetch_add(line.len(), Ordering::SeqCst);
        Unread(line)
    }
}

impl Deref for Unread {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Unread {
    fn drop(&mut self) {
        let length = self.0.len();
        drop(std::mem::take(&mut self.0));
        let before = UNREAD.fetch_sub(length, Ordering::SeqCst);
        if before > UNREAD_MAX_BYTES && before - length <= UNREAD_MAX_BYTES {
            FEW.notify_waiters();
        }
    }
}

/// Waits until at most `UNREAD_MAX_BYTES` are unread. A call that is about to add a long line does
/// so first, since each line holds the text of a whole file. After `UNREAD_WAIT` it goes on, so a
/// client that no longer reads does not end the work.
pub async fn few() {
    let few = async {
        loop {
            // Hears of every line dropped from here on.
            let fewer = FEW.notified();
            if UNREAD.load(Ordering::SeqCst) <= UNREAD_MAX_BYTES {
                return;
            }
            fewer.await;
        }
    };
    let _ = tokio::time::timeout(UNREAD_WAIT, few).await;
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::{Unread, few};
    use crate::limits::{UNREAD_MAX_BYTES, UNREAD_WAIT};
    use crate::tools::test_support::{Scratch, run_test, text, write_file};
    use crate::tools::{self, CancelSignal, Input};

    /// In 1 test, because all tests share the count.
    #[test]
    fn an_edit_waits_for_the_client_but_not_for_ever_and_not_past_a_cancel() {
        run_test(UNREAD_WAIT * 5, async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            write_file(&scratch.path("a.txt"), "one\n");
            let edit = |old: &str, new: &str| {
                let edits = json!([{"oldText": old, "newText": new}]);
                let arguments = json!({"path": "a.txt", "edits": edits}).to_string();
                Input::parse(tools::find("edit"), &arguments)
            };
            let cancel = CancelSignal::default();
            let long = || Unread::new(vec![0; UNREAD_MAX_BYTES + 1]);
            let soon = Duration::from_millis(50);

            let line = long();
            tokio::task::spawn_blocking(move || {
                std::thread::sleep(soon);
                drop(line);
            });
            let start = Instant::now();
            let output = tools::run(edit("one", "two"), "1", &ctx, &cancel).await;
            assert!(!output.is_error);
            assert!((soon..UNREAD_WAIT).contains(&start.elapsed()));

            let _line = long();
            let start = Instant::now();
            few().await;
            assert!(start.elapsed() >= UNREAD_WAIT);

            let start = Instant::now();
            let waiting = tools::run(edit("two", "three"), "2", &ctx, &cancel);
            let (output, ()) = tokio::join!(waiting, async {
                tokio::time::sleep(soon).await;
                cancel.cancel();
            });
            assert!(start.elapsed() < UNREAD_WAIT);
            assert_eq!(text(&output), "Operation aborted");
            assert_eq!(std::fs::read(scratch.path("a.txt")).unwrap(), b"two\n");
        });
    }
}
