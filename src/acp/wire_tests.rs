//! Checks every exchange in `reference/wire/` against the message types.

use std::collections::HashMap;
use std::error::Error;
use std::fs;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use super::agent::{
    AgentNotification, AgentRequest, ConfigOptionsResponse, InitializeResponse, NewSessionResponse,
    PromptResponse,
};
use super::client::{
    ClientNotification, ClientRequest, ElicitationResponse, RequestPermissionResponse,
};
use super::common::Empty;
use super::jsonrpc::{Envelope, ErrorResponse, Notification, Request, RequestId, Response};

type Check = Result<(), Box<dyn Error>>;

const WIRE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/reference/wire");

/// One fixture line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line<'a> {
    from: Side,
    #[serde(borrow)]
    message: &'a RawValue,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Side {
    Client,
    Agent,
}

/// Each line must be `{"from", "message"}`. Ciel's lines must read into the types cielR
/// receives. cielR's lines must read into the types cielR sends and write back as the same JSON,
/// which catches a field the type lacks or names differently.
#[test]
fn wire_fixtures_match_the_message_types() {
    let mut paths: Vec<_> = fs::read_dir(WIRE_DIR)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "ndjson"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no fixtures in {WIRE_DIR}");

    let mut failures = Vec::new();
    for path in &paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let mut exchange = Exchange::default();
        for (index, line) in fs::read_to_string(path).unwrap().lines().enumerate() {
            if let Err(error) = exchange.check(line) {
                failures.push(format!("{name}:{}: {error}", index + 1));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The open requests of one fixture file, so an answer is read by the method it answers.
#[derive(Default)]
struct Exchange {
    client_requests: HashMap<RequestId, String>,
    agent_requests: HashMap<RequestId, String>,
}

impl Exchange {
    fn check(&mut self, line: &str) -> Check {
        let line: Line = serde_json::from_str(line)?;
        let message = line.message.get();
        let envelope: Envelope = serde_json::from_str(message)?;
        let method = envelope.method.as_deref();
        match (line.from, method, envelope.id) {
            (Side::Client, Some(method), Some(id)) => {
                if method == "initialize" {
                    // A new cielR process: both id counters start again.
                    self.client_requests.clear();
                    self.agent_requests.clear();
                }
                ClientRequest::parse(method, params(&envelope)?)?
                    .ok_or(format!("cielR implements no method {method}"))?;
                self.client_requests.insert(id, method.to_owned());
            }
            (Side::Client, Some(method), None) => {
                ClientNotification::parse(method, params(&envelope)?)?
                    .ok_or(format!("cielR knows no notification {method}"))?;
            }
            (Side::Client, None, Some(id)) => {
                let result = envelope.result.ok_or("the client answered with an error")?;
                match answered(&mut self.agent_requests, id)?.as_str() {
                    "session/request_permission" => {
                        serde_json::from_str::<RequestPermissionResponse>(result.get())?;
                    }
                    "elicitation/create" => {
                        serde_json::from_str::<ElicitationResponse>(result.get())?;
                    }
                    other => return Err(format!("no answer type for {other}").into()),
                }
            }
            (Side::Agent, Some(method), Some(id)) => {
                round_trip::<Request<AgentRequest>>(message)?;
                self.agent_requests.insert(id, method.to_owned());
            }
            (Side::Agent, Some(_), None) => round_trip::<Notification<AgentNotification>>(message)?,
            (Side::Agent, None, Some(id)) => {
                let method = answered(&mut self.client_requests, id)?;
                if envelope.error.is_some() {
                    return round_trip::<ErrorResponse>(message);
                }
                match method.as_str() {
                    "initialize" => round_trip::<Response<InitializeResponse>>(message)?,
                    "session/new" | "session/fork" => {
                        round_trip::<Response<NewSessionResponse>>(message)?
                    }
                    "session/resume" | "session/set_config_option" => {
                        round_trip::<Response<ConfigOptionsResponse>>(message)?
                    }
                    "session/close" => round_trip::<Response<Empty>>(message)?,
                    "session/prompt" => round_trip::<Response<PromptResponse>>(message)?,
                    other => return Err(format!("no answer type for {other}").into()),
                }
            }
            (_, None, None) => return Err("neither a method nor an id".into()),
        }
        Ok(())
    }
}

fn params<'a>(envelope: &Envelope<'a>) -> Result<&'a RawValue, &'static str> {
    envelope.params.ok_or("a request without params")
}

/// The method of the open request `id`, which this answer closes.
fn answered(open: &mut HashMap<RequestId, String>, id: RequestId) -> Result<String, String> {
    open.remove(&id)
        .ok_or(format!("an answer to {}, which is not open", id.0))
}

/// Reads `json` as `T`, writes it back, and fails if the result is not the same JSON.
///
/// Placeholders such as `"<any>"`, `"<session:main>"` and `"<any>/README.md"` need no
/// substitution: every one of them stands where cielR's types hold a string (an id, a path, a
/// version, a time), so the line reads and writes back as written. A placeholder where a type
/// holds a number, bool or object fails this check, and would need a sample value put in first.
fn round_trip<'a, T: Deserialize<'a> + Serialize>(json: &'a str) -> Check {
    let typed: T = serde_json::from_str(json)?;
    let written = serde_json::to_value(&typed)?;
    let expected: Value = serde_json::from_str(json)?;
    if written != expected {
        return Err(format!("writes back as {written}").into());
    }
    Ok(())
}
