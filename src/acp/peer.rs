//! The client at the other end of stdio. cielR's lines go out through `Peer`, and the client's
//! answers to cielR's own requests come back through it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;

use super::agent::{AgentNotification, AgentRequest};
use super::jsonrpc::{
    ErrorResponse, Notification, Request, RequestId, Response, RpcError, Version,
};
use super::stdio::Out;
use crate::session::record::arrived;

/// Room for a line at first, as `serde_json::to_vec` gives it.
const ROOM: usize = 128;
/// Room for what is around the text a tool call shows.
const ROOM_AROUND: usize = 512;

pub struct Peer {
    out: Out,
    /// cielR's next request id. Each process counts from 0.
    next_id: Cell<i64>,
    /// cielR's requests that wait for their answer: the result, or `None` for an error.
    waiting: RefCell<HashMap<i64, oneshot::Sender<Option<Received>>>>,
    /// The client's `initialize` offered `elicitation.form`, so cielR may ask questions.
    pub forms: Cell<bool>,
}

/// The result of one of cielR's requests.
pub struct Received {
    /// When its line was read, as `Asked::order`.
    pub order: u64,
    pub result: Box<RawValue>,
}

impl Peer {
    pub fn new(out: Out) -> Peer {
        Peer {
            out,
            next_id: Cell::new(0),
            waiting: RefCell::new(HashMap::new()),
            forms: Cell::new(false),
        }
    }

    /// Answers request `id` with `result`.
    pub fn answer(&self, id: RequestId, result: impl Serialize) {
        self.line(
            ROOM,
            &Response {
                jsonrpc: Version::V2,
                id,
                result,
            },
        );
    }

    /// Answers request `id` with an error. `id` is `None` only for a line cielR could not read
    /// an id from.
    pub fn fail(&self, id: Option<RequestId>, error: RpcError) {
        self.line(
            ROOM,
            &ErrorResponse {
                jsonrpc: Version::V2,
                id,
                error,
            },
        );
    }

    pub fn notify(&self, call: AgentNotification<'_>) {
        // The line of a whole file would move each time it doubles. Code becomes a few percent longer
        // as JSON.
        let room = match call.shown() {
            0 => ROOM,
            shown => shown + shown / 16 + ROOM_AROUND,
        };
        self.line(
            room,
            &Notification {
                jsonrpc: Version::V2,
                call,
            },
        );
    }

    /// Sends a request and waits for its answer's result. `None` when the client answered with
    /// an error, or the request was dropped unanswered at the end of the process.
    pub async fn request(&self, call: AgentRequest<'_>) -> Option<Received> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let (sender, answer) = oneshot::channel();
        self.waiting.borrow_mut().insert(id, sender);
        self.line(
            ROOM,
            &Request {
                jsonrpc: Version::V2,
                id: RequestId::Number(id),
                call,
            },
        );
        // The waiter may be dropped first, such as a permission request a cancel settled. Its
        // answer then finds no one and is ignored.
        let _forget = Forget(self, id);
        answer.await.ok().flatten()
    }

    /// Hands the client's answer to request `id` to its waiter. An answer to a request that no
    /// one waits for any more is ignored.
    pub fn answered(&self, id: &RequestId, result: Option<&RawValue>) {
        let RequestId::Number(id) = id else {
            return;
        };
        if let Some(waiter) = self.waiting.borrow_mut().remove(id) {
            let _ = waiter.send(result.map(|result| Received {
                order: arrived(),
                result: result.to_owned(),
            }));
        }
    }

    /// Writes what is queued, waiting at most `wait`. Lines sent later are dropped.
    pub fn finish(&self, wait: std::time::Duration) {
        self.out.finish(wait);
    }

    fn line(&self, room: usize, message: &impl Serialize) {
        let mut line = Vec::with_capacity(room);
        serde_json::to_writer(&mut line, message).expect("cielR's messages serialize");
        line.push(b'\n');
        self.out.send(line);
    }
}

/// Removes a request from `Peer::waiting` when its waiter is gone.
struct Forget<'p>(&'p Peer, i64);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.waiting.borrow_mut().remove(&self.1);
    }
}
