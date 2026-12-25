//! The duel's side of `src/http`, used as cielR uses it.

#![allow(dead_code)]

#[path = "../../shared/duel.rs"]
mod duel;
#[path = "../../../../src/http/mod.rs"]
mod http;
#[path = "../../../../src/identity.rs"]
mod identity;
#[path = "../../../../src/limits.rs"]
mod limits;
#[path = "../../../../src/tls.rs"]
mod tls;

use std::time::Duration;

use duel::{Record, Step};
use http::{Answer, Client, Error, Halted, Request, Unanswered, Upload, Url};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout, timeout_at};

struct Body<'a>(&'a Step, &'a [u8]);

impl http::Body for Body<'_> {
    type Error = Halted;

    async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Halted> {
        for piece in self.1.chunks(duel::PIECE) {
            upload.write(piece).await?;
            if self.0.pause > 0 {
                sleep(Duration::from_millis(self.0.pause)).await;
            }
        }
        Ok(())
    }
}

enum Failed {
    Http(Error),
    Late(&'static str),
}

impl From<Error> for Failed {
    fn from(error: Error) -> Failed {
        Failed::Http(error)
    }
}

async fn open(client: Client, step: &Step, record: &mut Record) -> Result<Answer, Failed> {
    let bytes = step.bytes();
    let method: &'static str = step.method.clone().leak();
    let url = Url::parse(&step.url).map_err(Error::from)?;
    let request = (step.headers.iter()).fold(Request::new(method, url), |request, (name, value)| {
        request.header(name, value)
    });
    if step.body != "stream" {
        return Ok(client.send(request, bytes).await?);
    }
    let connected = timeout(Duration::from_secs_f64(step.connect), client.connect(request));
    let connected = connected.await.map_err(|_| Failed::Late("connect"))??;
    record.connected();
    connected.stream(&Body(step, bytes)).await.map_err(|why| match why {
        Unanswered::Http(error) => Failed::Http(error),
        Unanswered::Body(_) => Failed::Late("body"),
    })
}

async fn ask(client: Client, step: Step) -> Value {
    let mut record = Record::new();
    let deadline = Instant::now() + Duration::from_secs_f64(step.limit);
    let answer = timeout_at(deadline, open(client, &step, &mut record)).await;
    let mut answer = match answer.unwrap_or(Err(Failed::Late("answer"))) {
        Ok(answer) => answer,
        Err(why) => {
            record.error = Some(failed(why));
            return record.json();
        }
    };
    record.head(answer.status(), answer.headers().iter());
    while !record.is_enough(&step) {
        // As `responses::Client::open` reads a refusal.
        let deadline = match answer.is_request_cut() && !answer.is_success() {
            true => deadline.min(Instant::now() + limits::MODEL_REFUSAL_PAUSE),
            false => deadline,
        };
        match timeout_at(deadline, answer.chunk()).await {
            Ok(Ok(Some(chunk))) => record.chunk(chunk),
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
    match why {
        Failed::Late(what) => json!({"late": what}),
        Failed::Http(error) => json!({
            "says": error.to_string(),
            "cause": error.cause(),
            "connect": matches!(error, Error::Connect(..)),
        }),
    }
}

fn main() {
    duel::run(async {
        let model = Client::new().unwrap();
        let mcp = [false, true].map(|tls| Client::direct(tls).unwrap());
        duel::play(|step| {
            let client = match step.client.as_str() {
                "mcp" => &mcp[usize::from(step.url.starts_with("https"))],
                _ => &model,
            };
            ask(client.clone(), step)
        })
        .await;
    });
}
