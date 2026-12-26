//! A `write` or `edit` that no review and no user saw, in 1 trip to the blocking pool.

use std::io;
use std::ops::ControlFlow;
use std::sync::{Arc, Weak};

use super::bodies::output_record;
use super::{Call, Place, Turn, lock, log_failure};
use crate::engine::changed::{Changes, Earlier, Granted, Unseen};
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
    /// Does what `run_changing` and `append_results` do for such a call, in the same order. It
    /// continues with a call it leaves to them. The second value is `run_call`'s, and `None` leaves
    /// the result to `append_results`.
    pub(super) async fn change(
        &self,
        call: Call,
        granted: &Granted,
        Place { round, index }: Place<'_>,
    ) -> ControlFlow<(ToolOutput, Option<Result<(), Failure>>), Call> {
        let Granted {
            target: Some(target),
            approved: false,
            judged: None,
            covered,
            ..
        } = granted
        else {
            return ControlFlow::Continue(call);
        };
        let thread = self.thread;
        let is_next = round.appended.get() == index;
        let is_last = index + 1 == round.calls.len();
        let sign_in = is_last.then(|| thread.client.stored_sign_in());
        let (log, order) = (thread.log.clone(), thread.log_order.clone());
        let (context, cancel) = (thread.context.clone(), self.cancel.clone());
        let (result_of, path) = (round.calls[index].clone(), target.path.clone());
        let only = granted.only();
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
                    return Ok(Err(call));
                };
                if let Some(record) = unseen.record.take() {
                    let written = lock(&log).append(vec![record], false);
                    written.map_err(log_failure)?;
                }
            }
            let output = tools::change(call.input, only.as_deref(), &context, &cancel);
            let order = (is_next && !output.is_error).then(hold).flatten();
            let logged = order.map(|_order| {
                let mut log = lock(&log);
                // A `write` and an `edit` give no image.
                let record = output_record(&result_of, &output, &[]);
                let written = log.append(vec![record], false);
                written.map(|()| sign_in.and_then(|read| read()))
            });
            Ok(Ok(Ran {
                unseen,
                output,
                logged: logged.map(|logged: io::Result<_>| logged.map_err(log_failure)),
            }))
        };
        let writes = self.writes().add(&target.path, *covered);
        let ran = blocking(move || Ok(work())).await;
        drop(turn);
        if !matches!(ran, Ok(Ok(Ok(_)))) {
            self.writes().undo(&target.path, writes);
        }
        let Ran {
            unseen,
            output,
            logged,
        } = match ran.and_then(|ran| ran) {
            Ok(Ok(ran)) => ran,
            Ok(Err(call)) => return ControlFlow::Continue(call),
            // The log cannot say what the call would do, so it did not run.
            Err(broken) => return ControlFlow::Break((failure(broken.message), None)),
        };
        self.wrote.set(true);
        if output.is_error {
            let earlier = Earlier {
                state: unseen.state,
                hash: unseen.hash,
                writes,
            };
            // Without the line the file counts as changed.
            let _ = self.log_failed(&target.path, earlier).await;
        }
        let logged = logged.map(|logged| {
            round.appended.set(index + 1);
            logged.map(|sign_in| round.sign_in.set(sign_in))
        });
        ControlFlow::Break((output, logged))
    }
}
