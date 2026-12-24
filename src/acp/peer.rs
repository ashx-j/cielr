//! The client at the other end of stdio. cielR's lines go out through `Peer`, and the client's
//! answers to cielR's own requests come back through it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;

use super::agent::{AgentNotification, AgentRequest, SessionNotification};
use super::json;
use super::jsonrpc::{
    ErrorResponse, Notification, Request, RequestId, Response, RpcError, Version,
};
use super::stdio::Out;
use crate::session::record::arrived;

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

/// The line of a piece of streamed text, cut where the text goes. The pieces of a turn differ
/// only in their text, so the rest is serialized once.
pub struct ChunkLine {
    before: Vec<u8>,
    /// Ends with the line break.
    after: Vec<u8>,
}

impl ChunkLine {
    /// Cuts the line of `chunk`, whose text is empty.
    pub fn new(chunk: AgentNotification<'_>) -> ChunkLine {
        // No string of the line can hold this, because its quotes would be escaped.
        const EMPTY: &[u8] = br#""text":"""#;
        let (jsonrpc, call) = (Version::V2, chunk);
        let mut before = line(&Notification { jsonrpc, call }, 0);
        let found = before.windows(EMPTY.len()).position(|part| part == EMPTY);
        let end = found.expect("the chunk has an empty text") + EMPTY.len();
        let after = before.split_off(end);
        before.truncate(end - 2);
        ChunkLine { before, after }
    }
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
        self.line(&Response {
            jsonrpc: Version::V2,
            id,
            result,
        });
    }

    /// Answers request `id` with an error. `id` is `None` only for a line cielR could not read
    /// an id from.
    pub fn fail(&self, id: Option<RequestId>, error: RpcError) {
        self.line(&ErrorResponse {
            jsonrpc: Version::V2,
            id,
            error,
        });
    }

    pub fn notify(&self, call: AgentNotification<'_>) {
        let AgentNotification::SessionUpdate(SessionNotification { update, .. }) = &call;
        let long_texts = update.long_texts();
        let jsonrpc = Version::V2;
        self.send(&Notification { jsonrpc, call }, long_texts);
    }

    /// Sends the chunk `line` was cut from, with `text`.
    pub fn chunk(&self, line: &ChunkLine, text: &str) {
        // The text's quotes, and an escape of 2 bytes for each of its bytes.
        let room = 2 + 2 * text.len();
        let mut whole = Vec::with_capacity(line.before.len() + room + line.after.len());
        whole.extend_from_slice(&line.before);
        serde_json::to_writer(&mut whole, text).expect("a string serializes");
        whole.extend_from_slice(&line.after);
        self.out.send(whole);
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

    /// Writes what is queued, waiting at most `wait`. Lines sent later are dropped.
    pub fn finish(&self, wait: std::time::Duration) {
        self.out.finish(wait);
    }

    fn line(&self, message: &impl Serialize) {
        self.send(message, 0);
    }

    /// Writes `message`, whose `json::LongText`s have the length `long_texts`.
    fn send(&self, message: &impl Serialize, long_texts: usize) {
        self.out.send(line(message, long_texts));
    }
}

fn line(message: &impl Serialize, long_texts: usize) -> Vec<u8> {
    let mut line = json::to_vec(message, long_texts);
    line.push(b'\n');
    line
}

/// Removes a request from `Peer::waiting` when its waiter is gone.
struct Forget<'p>(&'p Peer, i64);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.waiting.borrow_mut().remove(&self.1);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::super::agent::{SessionNotification, SessionUpdate};
    use super::super::common::{ContentBlock, SessionId};
    use super::{AgentNotification, ChunkLine, Out, Peer};

    #[test]
    fn a_chunk_is_the_line_of_its_notification() {
        let chunk = |text: &'static str| {
            let text = text.into();
            AgentNotification::SessionUpdate(SessionNotification {
                session_id: SessionId(r#"a "text":"" b"#.into()),
                update: SessionUpdate::AgentThoughtChunk {
                    content: ContentBlock::Text { text },
                },
                meta: None,
            })
        };
        let (sender, lines) = mpsc::channel();
        let peer = Peer::new(Out::to(sender));
        let line = ChunkLine::new(chunk(""));
        for text in [
            "",
            " caf\u{e9}",
            "\"a\\b\"\n\t",
            "\u{0}\u{1b}\u{7f}\u{1f600}</",
        ] {
            peer.chunk(&line, text);
            peer.notify(chunk(text));
            let (cut, whole) = (lines.recv().unwrap(), lines.recv().unwrap());
            assert_eq!(cut[..], whole[..], "{text:?}");
        }
    }
}
