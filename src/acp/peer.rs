//! The client at the other end of stdio. cielR's lines go out through `Peer`, and the client's
//! answers to cielR's own requests come back through it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;

use super::agent::{AgentNotification, AgentRequest, SessionNotification};
use super::client::Client;
use super::json::{self, Long};
use super::jsonrpc::{
    ErrorResponse, Notification, Request, RequestId, Response, RpcError, Version,
};
use super::session::error_data;
use super::stdio::Out;
use crate::engine::Failure;
use crate::session::record::arrived;

pub struct Peer {
    out: Out,
    /// cielR's next request id. Each process counts from 0.
    next_id: Cell<i64>,
    /// cielR's requests that wait for their answer: the result, or `None` for an error.
    waiting: RefCell<HashMap<i64, oneshot::Sender<Option<Received>>>>,
    pub client: Cell<Client>,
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
            client: Cell::default(),
        }
    }

    /// Answers request `id` with `result`.
    pub fn answer(&self, id: RequestId, result: impl Serialize) {
        self.line(&Response {
            jsonrpc: Version::V2,
            id,
            result,
        });
    }

    /// Answers request `id` with an error. `id` is `None` only for a line cielR could not read
    /// an id from.
    pub fn fail(&self, id: Option<RequestId>, error: RpcError) {
        let error = match error {
            RpcError::Failed(mut data) if !self.client.get().ciel => {
                data.details = Some(data.message.clone());
                data.resets_at.clone_from(&data.reset_at);
                RpcError::Coded(data)
            }
            error => error,
        };
        self.line(&ErrorResponse {
            jsonrpc: Version::V2,
            id,
            error,
        });
    }

    /// Answers request `id` with the failure of a session that is not there or not open.
    pub fn fail_session(&self, id: RequestId, session: &str, failure: &Failure) {
        let mut data = error_data(failure);
        data.session_id = (!self.client.get().ciel).then(|| session.to_owned());
        self.fail(Some(id), RpcError::Failed(data));
    }

    pub fn notify(&self, call: AgentNotification<'_>) {
        let AgentNotification::SessionUpdate(SessionNotification { update, .. }) = &call;
        let jsonrpc = Version::V2;
        let notification = Notification {
            jsonrpc,
            call: &call,
        };
        self.send(&notification, &update.long());
    }

    /// Sends a request and waits for its answer's result. `None` when the client answered with
    /// an error, or the request was dropped unanswered at the end of the process.
    pub async fn request(&self, call: AgentRequest<'_>) -> Option<Received> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let (sender, answer) = oneshot::channel();
        self.waiting.borrow_mut().insert(id, sender);
        self.line(&Request {
            jsonrpc: Version::V2,
            id: RequestId::Number(id),
            call,
        });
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

    /// Completes once the client closed stdout, which shows when cielR next writes a line.
    pub async fn broken(&self) {
        self.out.broken().await;
    }

    /// Writes what is queued, waiting at most `wait`. Lines sent later are dropped.
    pub fn finish(&self, wait: std::time::Duration) {
        self.out.finish(wait);
    }

    fn line(&self, message: &impl Serialize) {
        self.send(message, &Long::default());
    }

    fn send(&self, message: &impl Serialize, long: &Long<'_>) {
        let mut line = json::to_vec(message, long);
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
