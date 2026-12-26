//! `cielr ws-ping`: opens 4 WebSockets to the provider as a thread does and prints what the server
//! does to each while it is quiet, for 6 minutes. A one-off for `climb/websocket`.
//!
//! - A: no request, and it answers the server's pings.
//! - B: as A, with a ping of its own every 8 s.
//! - C: 1 small request, then as A. It is the only one that any run may send: a file in cielR's
//!   folder says that it went out.
//! - D: as A, but it leaves the server's pings unanswered.
//!
//! It prints times, kinds, lengths, close codes and error codes, and no header, token, account or
//! text.

use std::fs::OpenOptions;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

use crate::auth::route::SignIn;
use crate::auth::store::Store;
use crate::http::{self, Body, Halted, Request, Socket, Upgraded, Upload, Url};
use crate::identity;
use crate::model::{Api, Credentials, responses};

const OPEN_FOR: Duration = Duration::from_secs(360);
const PING_EVERY: Duration = Duration::from_secs(8);
/// Made before the one request, so that no run sends another.
const SENT: &str = "ws-ping-sent";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Quiet,
    Pings,
    Asks,
    Mute,
}

/// The one request.
struct Create;

impl Body for Create {
    type Error = Halted;

    async fn write_to(&self, upload: &mut Upload<'_>) -> Result<(), Halted> {
        let prefix = responses::encode_prefix(
            Api::ChatGpt,
            &responses::Prefix {
                model: "gpt-6-luna",
                effort: Some("low"),
                prompt_cache_key: None,
                system_prompt: "Answer with ok.",
                tools: &[],
                uncached: false,
            },
        );
        let prefix = String::from_utf8(prefix).expect("JSON is UTF-8");
        let body = prefix
            .replacen('{', "{\"type\":\"response.create\",", 1)
            .replacen("\"stream\":true,", "", 1);
        let end = ",{\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"ok\"}]}]}";
        upload.write_last(format!("{body}{end}").as_bytes()).await
    }
}

pub fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the runtime builds");
    match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let home = identity::home().map_err(|error| error.to_string())?;
    let http = responses::http_client().map_err(|error| error.to_string())?;
    let sign_in = SignIn::of(Api::ChatGpt, Store::new(&home), http.clone());
    let credentials = sign_in.credentials(sign_in.current().as_deref());
    // Its message can name the account.
    let token = credentials.token().await;
    let token = token.map_err(|error| format!("no token: class {:?}", error.class))?;
    let url = Url::parse(&responses::url(Api::ChatGpt)?).map_err(|error| error.to_string())?;

    // A connection of its own, since the client does not say how long each step took.
    let began = Instant::now();
    let host = (url.host().to_owned(), url.port());
    let found = tokio::task::spawn_blocking(move || host.to_socket_addrs().map(Vec::from_iter));
    let addresses = found.await.map_err(|error| error.to_string())?;
    let looked_up = began.elapsed().as_millis();
    if let Some(address) = addresses.ok().and_then(|found| found.first().copied()) {
        let began = Instant::now();
        let connected = TcpStream::connect(address).await.is_ok();
        let took = began.elapsed().as_millis();
        println!("name lookup {looked_up} ms, TCP {took} ms, connected: {connected}");
    }

    // The first one alone, since the provider may take longer to check a token it has not seen.
    let start = Instant::now();
    let a = open("A", &http, &url, &token).await?;
    let (b, c, d) = tokio::join!(
        open("B", &http, &url, &token),
        open("C", &http, &url, &token),
        open("D", &http, &url, &token),
    );
    tokio::join!(
        watch("A", Kind::Quiet, Ok(a), start, &home),
        watch("B", Kind::Pings, b, start, &home),
        watch("C", Kind::Asks, c, start, &home),
        watch("D", Kind::Mute, d, start, &home),
    );
    Ok(())
}

async fn open(
    name: &str,
    http: &http::Client,
    url: &Url,
    token: &str,
) -> Result<(Box<Socket>, Instant), String> {
    // A client of its own, so that no 2 share a connection.
    let http = http.apart();
    let request = Request::new("GET", url.clone());
    let request = request.header("authorization", format!("Bearer {token}"));
    let began = Instant::now();
    let connected = http.connect(request).await.map_err(|error| error.cause())?;
    let connecting = began.elapsed().as_millis();
    let asked = Instant::now();
    match connected.upgrade().await {
        Ok(Upgraded::Socket(socket)) => {
            let took = asked.elapsed().as_millis();
            println!("{name}: lookup, TCP and TLS {connecting} ms, then the 101 {took} ms");
            Ok((socket, Instant::now()))
        }
        Ok(Upgraded::Refused(answer)) => Err(format!(
            "{name}: the handshake was refused with HTTP {}",
            answer.status()
        )),
        Err(error) => Err(format!("{name}: {}", error.cause())),
    }
}

async fn watch(
    name: &str,
    kind: Kind,
    opened: Result<(Box<Socket>, Instant), String>,
    start: Instant,
    home: &Path,
) {
    let (mut socket, opened) = match opened {
        Ok(opened) => opened,
        Err(why) => return println!("{why}"),
    };
    // Since it was opened, and since the last frame but a ping or a pong went either way.
    let mut last = opened;
    let say = |last: Instant, what: String| {
        let now = Instant::now();
        println!(
            "{:7.1} s {name}: {what} (open for {:.1} s, quiet for {:.1} s)",
            (now - start).as_secs_f64(),
            (now - opened).as_secs_f64(),
            (now - last).as_secs_f64(),
        );
    };
    if kind == Kind::Asks {
        let file = home.join(SENT);
        if OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)
            .is_err()
        {
            return println!("{name}: the one request went out before, so it sends none");
        }
        if socket.send(&Create).await.is_err() {
            return say(last, "the request did not go out".to_owned());
        }
        last = Instant::now();
        say(last, "the request goes out".to_owned());
    }
    let end = opened + OPEN_FOR;
    let mut ping_at = (kind == Kind::Pings).then(|| opened + PING_EVERY);
    let mut pinged = None;
    let mut began = false;
    loop {
        let until = ping_at.unwrap_or(end).min(end);
        let (frame, content) = match timeout_at(until, socket.frame(kind != Kind::Mute)).await {
            Ok(Ok(Some(frame))) => frame,
            Ok(Ok(None)) => {
                return say(last, "the server ended the connection in order".to_owned());
            }
            Ok(Err(error)) => return say(last, format!("the connection broke: {error}")),
            Err(_) if Instant::now() >= end => return say(last, "still open".to_owned()),
            Err(_) => {
                pinged = Some(Instant::now());
                ping_at = pinged.map(|at| at + PING_EVERY);
                let sent = timeout(Duration::from_secs(5), socket.ping()).await;
                if !matches!(sent, Ok(Ok(()))) {
                    return say(last, "a ping did not go out".to_owned());
                }
                continue;
            }
        };
        match frame {
            "pong" => {
                let took = pinged
                    .take()
                    .map_or(0, |at: Instant| at.elapsed().as_millis());
                say(last, format!("pong after {took} ms"));
            }
            "ping" => say(
                last,
                format!("the server's ping of {} bytes", content.len()),
            ),
            "close" => {
                let code = content.first_chunk().map(|code| u16::from_be_bytes(*code));
                let reason = content.len().saturating_sub(2);
                say(
                    last,
                    format!("a close frame, code {code:?}, a reason of {reason} bytes"),
                );
            }
            _ => {
                let event: Value = serde_json::from_slice(&content).unwrap_or_default();
                let what = event["type"].as_str().unwrap_or("no type").to_owned();
                let ends = matches!(
                    &*what,
                    "response.completed" | "response.failed" | "response.incomplete" | "error"
                );
                if ends || !began {
                    let code = event
                        .pointer("/error/code")
                        .or(event.pointer("/response/error/code"));
                    let code = code.and_then(Value::as_str).unwrap_or("none");
                    say(last, format!("{what}, error code {code}"));
                }
                (began, last) = (true, Instant::now());
            }
        }
    }
}
