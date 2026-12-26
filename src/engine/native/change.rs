//! A `write` or `edit` that no review and no user saw, in 1 trip to the blocking pool.

use std::io;
use std::sync::{Arc, Weak};

use super::bodies::output_record;
use super::{Call, Place, Turn, lock, log_failure};
use crate::engine::changed::{Changes, Granted, Unseen};
use crate::engine::log::{blocking, read_failure};
use crate::engine::{Failure, Sink};
use crate::model::{Credentials, Stored};
use crate::tools::{self, Private, ToolOutput, failure};

/// A call that ran.
struct Ran {
    unseen: Unseen,
    output: ToolOutput,
    /// Whether the log took its result, with the sign-in for the next request. `None` when nobody
    /// tried.
    logged: Option<Result<Option<Stored>, Failure>>,
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// Does what `run_changing` and `append_results` do for such a call, in the same order. `None`
    /// leaves the call to them. The second value is `run_call`'s, and `None` leaves the result to
    /// `append_results`.
    pub(super) async fn change(
        &self,
        call: &Call,
        granted: &Granted,
        Place { round, index }: Place<'_>,
    ) -> Option<(ToolOutput, Option<Result<(), Failure>>)> {
        let Granted {
            target: Some(target),
            approved: false,
            judged: None,
            covered,
            ..
        } = granted
        else {
            return None;
        };
        let thread = self.thread;
        let is_next = round.appended.get() == index;
        let is_last = index + 1 == round.calls.len();
        let sign_in = is_last.then(|| thread.client.stored_sign_in());
        let (log, order) = (thread.log.clone(), thread.log_order.clone());
        let (context, cancel) = (thread.context.clone(), self.cancel.clone());
        let (call, path) = (call.clone(), target.path.clone());
        let turn = Arc::new(());
        let of_turn = Arc::downgrade(&turn);
        // Never waits, since the one that holds the log may need this thread of the pool. A later
        // turn may read the log once this one was dropped, and nothing may be added to it then.
        let hold = move || {
            let order = order.clone().try_lock_owned().ok();
            order.filter(|_| Weak::strong_count(&of_turn) > 0)
        };
        let work = move || {
            let history = lock(&log).history.clone();
            let unseen = Unseen::read(&history, path, &Private::of(&context));
            drop(history);
            let mut unseen = unseen.map_err(read_failure)?;
            {
                let Some(_order) = hold() else {
                    return Ok(None);
                };
                if let Some(record) = unseen.record.take() {
                    let written = lock(&log).append(vec![record], false);
                    written.map_err(log_failure)?;
                }
            }
            let output = tools::change(call.input.clone(), &context, &cancel);
            let order = (is_next && !output.is_error).then(hold).flatten();
            let logged = order.map(|_order| {
                let mut log = lock(&log);
                let written = output_record(&call, &output, log.writer()?)
                    .and_then(|record| log.append(vec![record], false));
                written.map(|()| sign_in.and_then(|read| read()))
            });
            Ok(Some(Ran {
                unseen,
                output,
                logged: logged.map(|logged: io::Result<_>| logged.map_err(log_failure)),
            }))
        };
        let ran = blocking(move || Ok(work())).await;
        drop(turn);
        let Ran {
            unseen,
            output,
            logged,
        } = match ran.and_then(|ran| ran) {
            Ok(ran) => ran?,
            // The log cannot say what the call would do, so it did not run.
            Err(broken) => return Some((failure(broken.message), None)),
        };
        self.wrote.set(true);
        let earlier = self.count(&target.path, *covered, unseen.state, unseen.hash);
        if output.is_error {
            // Without the line the file counts as changed.
            let _ = self.log_failed(&target.path, earlier).await;
        }
        let logged = logged.map(|logged| {
            round.appended.set(index + 1);
            logged.map(|sign_in| round.sign_in.set(sign_in))
        });
        Some((output, logged))
    }
}
