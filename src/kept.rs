//! The memory that a turn of a native route keeps for its next tool call and request.

use crate::HEAP;

/// While a turn has one, the heap keeps free pages that it would give back otherwise.
pub struct RunningTurn(());

impl RunningTurn {
    pub fn begin() -> RunningTurn {
        HEAP.hold();
        RunningTurn(())
    }
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        HEAP.release();
    }
}

/// Gives back what a running turn keeps, and has the heap keep nothing for it until it is dropped.
/// Have one while a turn waits for anything outside of cielR, such as a command, the user, an MCP
/// server or another process, since that can take hours. The model and local files need none: a turn
/// waits for them all the time, and without the pages each of those waits would cost page faults.
pub struct Waiting(());

impl Waiting {
    pub fn begin() -> Waiting {
        HEAP.release();
        Waiting(())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        HEAP.hold();
    }
}

/// Waits for `work` with a `Waiting`, which begins once `work` has.
pub async fn waiting<T>(work: impl Future<Output = T>) -> T {
    let (done, _waiting) = tokio::join!(biased; work, async { Waiting::begin() });
    done
}
