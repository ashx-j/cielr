//! Calls that only read files, started while the model still writes the rest of its answer. The
//! engine reports, logs and uses them as if they had started after the answer.

use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use super::{CancelSignal, Input, ToolContext, ToolOutput, failure, read_files};

/// A started `read`, `grep`, `find` or `ls`. Dropping it stops the call.
pub struct Started {
    stop: CancelSignal,
    output: JoinHandle<Result<ToolOutput, String>>,
}

impl Started {
    /// Starts the call with `input` on the blocking pool, unless it does more than read files or
    /// `slots` are taken.
    pub(super) fn new(input: &Input, ctx: &ToolContext, slots: &Arc<Semaphore>) -> Option<Started> {
        if !input.only_reads() {
            return None;
        }
        let slot = slots.clone().try_acquire_owned().ok()?;
        let (input, ctx, stop) = (input.clone(), ctx.clone(), CancelSignal::default());
        let stopped = stop.clone();
        let output = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            read_files(&input, &ctx, &stopped)
        });
        Some(Started { stop, output })
    }

    /// The call's result, as `run` gives it. Never ready at once, so every call of an answer that
    /// runs at the same time is reported as running before the first is reported as done.
    pub async fn output(mut self, cancel: &CancelSignal) -> ToolOutput {
        tokio::task::yield_now().await;
        let result = tokio::select! {
            result = &mut self.output => result.unwrap_or_else(|e| Err(format!("Tool task failed: {e}"))),
            () = cancel.cancelled() => Err("Operation aborted".into()),
        };
        result.unwrap_or_else(failure)
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        self.stop.cancel();
        // One that still waits for a thread never starts.
        self.output.abort();
    }
}
