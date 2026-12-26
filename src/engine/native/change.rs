//! A `write` or `edit` that no review and no user saw, in 1 trip to the blocking pool.

use std::io;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::OwnedMutexGuard;

use super::bodies::output_record;
use super::{Call, Log, Place, ResultOf, Turn, lock, log_failure};
use crate::engine::changed::{Changes, Earlier, Granted, Unseen};
use crate::engine::log::{blocking, read_failure};
use crate::engine::{Failure, Sink};
use crate::model::{Credentials, ReadStored, Stored};
use crate::tools::{self, Private, ToolOutput, failure};

/// A call that ran.
struct Ran {
    unseen: Unseen,
    output: ToolOutput,
    logged: Taken,
}

/// Whether the log took the result of a call, with the sign-in for the next request. `None` when
/// nobody tried.
pub(super) type Taken = Option<Result<Option<Stored>, Failure>>;

/// Puts the result of a call in the log at the end of the call's own job on the blocking pool.
pub(super) struct Logging {
    log: Arc<Mutex<Log>>,
    order: Arc<tokio::sync::Mutex<()>>,
    /// Gone once the turn was dropped.
    turn: Weak<()>,
    result_of: ResultOf,
    is_next: bool,
    /// Set for the last call of the round.
    sign_in: Option<ReadStored>,
}

impl Logging {
    /// The log's place in `NativeThread::with_log`'s order, if it is free. Never waits, since the one
    /// that holds it may need this thread of the pool. A later turn may read the log once this one was
    /// dropped, and nothing may be added to it then.
    fn hold(&self) -> Option<OwnedMutexGuard<()>> {
        let order = self.order.clone().try_lock_owned().ok();
        order.filter(|_| self.turn.strong_count() > 0)
    }

    /// Appends the result, unless an earlier call of the round has none yet or the log is busy.
    pub(super) fn append(self, output: &ToolOutput) -> Taken {
        let _order = self.is_next.then(|| self.hold()).flatten()?;
        let mut log = lock(&self.log);
        let mut append = || {
            let record = output_record(&self.result_of, output, log.writer()?)?;
            log.append(vec![record], false)
        };
        let written: io::Result<()> = append();
        let written = written.map(|()| self.sign_in.and_then(|read| read()));
        Some(written.map_err(log_failure))
    }
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// What the job of a call needs to log its result. `alive` has to live as long as the turn waits
    /// for the job.
    pub(super) fn logging(&self, Place { round, index }: Place<'_>, alive: &Arc<()>) -> Logging {
        let is_last = index + 1 == round.calls.len();
        Logging {
            log: self.thread.log.clone(),
            order: self.thread.log_order.clone(),
            turn: Arc::downgrade(alive),
            result_of: round.calls[index].clone(),
            is_next: round.appended.get() == index,
            sign_in: is_last.then(|| self.thread.client.stored_sign_in()),
        }
    }

    /// Notes what `Logging::append` gave. The value is `run_call`'s second one, where `None` leaves
    /// the result to `append_results`.
    pub(super) fn note(
        &self,
        Place { round, index }: Place<'_>,
        logged: Taken,
    ) -> Option<Result<(), Failure>> {
        logged.map(|logged| {
            round.appended.set(index + 1);
            logged.map(|sign_in| round.sign_in.set(sign_in))
        })
    }

    /// Does what `run_changing` and `append_results` do for such a call, in the same order. It
    /// continues with a call it leaves to them. The second value is `run_call`'s.
    pub(super) async fn change(
        &self,
        call: Call,
        granted: &Granted,
        place: Place<'_>,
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
        let (log, path) = (thread.log.clone(), target.path.clone());
        let (context, cancel) = (thread.context.clone(), self.cancel.clone());
        let alive = Arc::new(());
        let logging = self.logging(place, &alive);
        let work = move || {
            let history = lock(&log).history.clone();
            let unseen = Unseen::read(&history, path, &Private::of(&context));
            drop(history);
            let mut unseen = unseen.map_err(read_failure)?;
            {
                let Some(_order) = logging.hold() else {
                    return Ok(Err(call));
                };
                if let Some(record) = unseen.record.take() {
                    let written = lock(&log).append(vec![record], false);
                    written.map_err(log_failure)?;
                }
            }
            let output = tools::change(call.input, &context, &cancel);
            let logged = match output.is_error {
                true => None,
                false => logging.append(&output),
            };
            Ok(Ok(Ran {
                unseen,
                output,
                logged,
            }))
        };
        let writes = self.writes().add(&target.path, *covered);
        let ran = blocking(move || Ok(work())).await;
        drop(alive);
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
        ControlFlow::Break((output, self.note(place, logged)))
    }
}
