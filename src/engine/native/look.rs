//! The only call of an answer, when it reads files, with its result in the log in 1 trip to the
//! blocking pool.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Call, Place, Turn};
use crate::engine::{Failure, Sink};
use crate::model::Credentials;
use crate::tools::{self, Content, Input, ToolOutput, failure};

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// Does what `tools::run` and `append_results` do for such a call, in the same order. It continues
    /// with a call it leaves to them. The second value is `run_call`'s.
    pub(super) async fn look(
        &self,
        call: Call,
        place: Place<'_>,
    ) -> ControlFlow<(ToolOutput, Option<Result<(), Failure>>), Call> {
        let reads = matches!(
            call.input,
            Input::Read(_) | Input::Grep(_) | Input::Find(_) | Input::Ls(_)
        );
        if !reads || place.round.calls.len() > 1 || self.cancel.is_cancelled() {
            return ControlFlow::Continue(call);
        }
        let (context, cancel) = (self.thread.context.clone(), self.cancel.clone());
        let alive = Arc::new(());
        let logging = self.logging(place, &alive);
        // Whoever sets it first gives the call its result: the job, or a stop.
        let ended = Arc::new(AtomicBool::new(false));
        let ends = ended.clone();
        let work = move || {
            let output = tools::look(&call.input, &context, &cancel);
            if ends.swap(true, Ordering::AcqRel) {
                return None;
            }
            let has_image =
                (output.content.iter()).any(|part| matches!(part, Content::Image { .. }));
            // The file of an image takes long, and `append_results` writes it once the client has it.
            let logged = match has_image {
                true => None,
                false => logging.append(&output),
            };
            Some((output, logged))
        };
        let mut job = tokio::task::spawn_blocking(work);
        let ran = tokio::select! {
            ran = &mut job => ran,
            () = self.cancel.cancelled() => {
                if !ended.swap(true, Ordering::AcqRel) {
                    return ControlFlow::Break((failure("Operation aborted".to_owned()), None));
                }
                job.await
            }
        };
        ControlFlow::Break(match ran {
            Ok(ran) => {
                let (output, logged) = ran.expect("only a stop ends the call before its job");
                (output, self.note(place, logged))
            }
            Err(error) => (failure(format!("Tool task failed: {error}")), None),
        })
    }
}
