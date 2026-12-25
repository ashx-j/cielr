//! The duel's side of reqwest, built and used as release 0.1.0 does.

#![allow(dead_code)]

#[path = "../../shared/duel.rs"]
mod duel;
#[path = "../../../../src/identity.rs"]
mod identity;

use std::error::Error as _;
use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use duel::{Record, Step};
use http_body::Frame;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout_at};

enum Piece {
    Data(Bytes),
    End,
}

/// `ChannelBody` of the release.
struct ChannelBody {
    rx: mpsc::Receiver<Piece>,
    polled: Arc<AtomicBool>,
}

impl http_body::Body for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.polled.store(true, Ordering::Relaxed);
        self.rx.poll_recv(cx).map(|piece| match piece {
            Some(Piece::Data(bytes)) => Some(Ok(Frame::data(bytes))),
            Some(Piece::End) => None,
            None => Some(Err(std::io::Error::other("the request body was cut short"))),
        })
    }
}

async fn produce(tx: mpsc::Sender<Piece>, step: &Step, bytes: &'static [u8]) {
    for piece in bytes.chunks(duel::PIECE) {
        if tx.send(Piece::Data(Bytes::copy_from_slice(piece))).await.is_err() {
            return;
        }
        if step.pause > 0 {
            sleep(Duration::from_millis(step.pause)).await;
        }
    }
    let _ = tx.send(Piece::End).await;
}

enum Failed {
    Http(reqwest::Error),
    Late(&'static str),
}

async fn open(
    client: reqwest::Client,
    step: &Step,
    deadline: Instant,
    record: &mut Record,
) -> Result<reqwest::Response, Failed> {
    let bytes = step.bytes();
    let method = step.method.parse().unwrap();
    let request = (step.headers.iter())
        .fold(client.request(method, &step.url), |request, (name, value)| {
            request.header(name, value)
        });
    if step.body != "stream" {
        let request = match bytes.len() {
            0 => request,
            _ => request.body(Bytes::from_static(bytes)),
        };
        return match timeout_at(deadline, request.send()).await {
            Ok(sent) => sent.map_err(Failed::Http),
            Err(_) => Err(Failed::Late("answer")),
        };
    }
    let polled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel(2);
    let body = ChannelBody {
        rx,
        polled: polled.clone(),
    };
    let mut send = pin!(request.body(reqwest::Body::wrap(body)).send());
    let mut produce = pin!(produce(tx, step, bytes));
    let mut connect = pin!(sleep(Duration::from_secs_f64(step.connect)));
    let mut first = pin!(tokio::time::sleep_until(deadline));
    let mut produced = false;
    poll_fn(|cx| {
        if !produced {
            produced = produce.as_mut().poll(cx).is_ready();
        }
        if let Poll::Ready(result) = send.as_mut().poll(cx) {
            return Poll::Ready(result.map_err(Failed::Http));
        }
        let is_connected = polled.load(Ordering::Relaxed);
        if is_connected && record.connected.is_none() {
            record.connected();
        }
        if !is_connected && connect.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(Failed::Late("connect")));
        }
        if first.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(Failed::Late("answer")));
        }
        Poll::Pending
    })
    .await
}

async fn ask(client: reqwest::Client, step: Step) -> Value {
    let mut record = Record::new();
    let deadline = Instant::now() + Duration::from_secs_f64(step.limit);
    let mut answer = match open(client, &step, deadline, &mut record).await {
        Ok(answer) => answer,
        Err(why) => {
            record.error = Some(failed(why));
            return record.json();
        }
    };
    let headers = answer.headers().iter();
    record.head(
        answer.status().as_u16(),
        headers.map(|(name, value)| (name.as_str(), value.as_bytes())),
    );
    while !record.is_enough(&step) {
        match timeout_at(deadline, answer.chunk()).await {
            Ok(Ok(Some(chunk))) => record.chunk(&chunk),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                record.error = Some(failed(Failed::Http(error)));
                break;
            }
            Err(_) => {
                record.error = Some(failed(Failed::Late("end")));
                break;
            }
        }
    }
    drop(answer);
    record.json()
}

fn failed(why: Failed) -> Value {
    let error = match why {
        Failed::Late(what) => return json!({"late": what}),
        Failed::Http(error) => error,
    };
    // `root_cause` of the release.
    let mut cause: &dyn std::error::Error = &error;
    while let Some(deeper) = cause.source() {
        cause = deeper;
    }
    let chain = std::iter::successors(error.source(), |error| (*error).source());
    json!({
        "says": error.to_string(),
        "cause": cause.to_string(),
        "connect": error.is_connect(),
        "chain": chain.map(ToString::to_string).collect::<Vec<_>>(),
    })
}

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .pool_idle_timeout(None)
        .user_agent(format!("{}/{}", identity::NAME, identity::VERSION))
        .redirect(reqwest::redirect::Policy::none())
}

fn main() {
    rustls::crypto::ring::default_provider().install_default().unwrap();
    duel::run(async {
        let model = builder().build().unwrap();
        let plain = builder().no_proxy().tls_certs_only([]).build().unwrap();
        let secure = builder().no_proxy().build().unwrap();
        duel::play(|step| {
            let client = match (step.client.as_str(), step.url.starts_with("https")) {
                ("mcp", false) => &plain,
                ("mcp", true) => &secure,
                _ => &model,
            };
            ask(client.clone(), step)
        })
        .await;
    });
}
