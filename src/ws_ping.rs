//! `cielr ws-ping`: opens 1 WebSocket to the provider as a thread does, sends 3 pings and no request,
//! and prints when what came, for 6 minutes. A one-off for `climb/websocket`.

use std::process::ExitCode;
use std::time::Duration;

use tokio::time::{Instant, timeout, timeout_at};

use crate::auth::route::SignIn;
use crate::auth::store::Store;
use crate::http::{Request, Upgraded, Url};
use crate::identity;
use crate::model::{Api, Credentials, responses};

const OPEN_FOR: Duration = Duration::from_secs(360);
/// How long nothing comes before the next ping goes out.
const QUIET: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(15),
    Duration::from_secs(90),
];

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
    let token = sign_in
        .credentials(sign_in.current().as_deref())
        .token()
        .await;
    // Its message can name the account.
    let token = token.map_err(|error| format!("no token: class {:?}", error.class))?;
    let url = Url::parse(&responses::url(Api::ChatGpt)?).map_err(|error| error.to_string())?;
    let request = Request::new("GET", url).header("authorization", format!("Bearer {token}"));
    let began = Instant::now();
    let connected = http.connect(request).await.map_err(|error| error.cause())?;
    println!("connected after {} ms", began.elapsed().as_millis());
    let asked = Instant::now();
    let mut socket = match connected.upgrade().await {
        Ok(Upgraded::Socket(socket)) => socket,
        Ok(Upgraded::Refused(answer)) => {
            return Err(format!(
                "the handshake was refused with HTTP {}",
                answer.status()
            ));
        }
        Err(error) => return Err(error.cause()),
    };
    println!(
        "the socket is open, {} ms after it was asked for",
        asked.elapsed().as_millis()
    );

    let opened = Instant::now();
    let mut quiet = QUIET.into_iter();
    let mut next = quiet.next().map(|pause| opened + pause);
    let mut waits: Option<Instant> = None;
    loop {
        let at = |moment: Instant| (moment - opened).as_secs_f64();
        let end = opened + OPEN_FOR;
        let until = next.unwrap_or(end).min(end);
        match timeout_at(until, socket.frame()).await {
            Ok(Ok(Some((kind, len)))) => {
                let now = Instant::now();
                match (kind, waits.take()) {
                    ("pong", Some(sent)) => {
                        println!(
                            "{:7.1} s: pong, {} ms after the ping",
                            at(now),
                            (now - sent).as_millis()
                        );
                        next = quiet.next().map(|pause| now + pause);
                    }
                    (kind, sent) => {
                        println!("{:7.1} s: the server sent a {kind} of {len} bytes", at(now));
                        waits = sent;
                    }
                }
            }
            Ok(Ok(None)) => {
                println!("{:7.1} s: the server closed the socket", at(Instant::now()));
                return Ok(());
            }
            Ok(Err(error)) => {
                println!(
                    "{:7.1} s: the connection broke: {error}",
                    at(Instant::now())
                );
                return Ok(());
            }
            Err(_) if Instant::now() >= end => break,
            Err(_) => {
                let sent = Instant::now();
                println!("{:7.1} s: a ping goes out", at(sent));
                let sending = timeout(Duration::from_secs(10), socket.ping()).await;
                if !matches!(sending, Ok(Ok(()))) {
                    return Err("the ping did not go out".to_owned());
                }
                (waits, next) = (Some(sent), None);
            }
        }
    }
    match waits {
        Some(_) => println!("the last ping got NO PONG"),
        None => println!("6 minutes are over, and the socket was still open"),
    }
    Ok(())
}
