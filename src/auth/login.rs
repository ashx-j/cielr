//! `cielr login <route>`, the interactive sign-in in a terminal. Ciel never calls it.
//!
//! `cielr login chatgpt` signs the current account in again, or the first one.
//! `--add` signs in another account, `--list` shows the saved ones, `--use <n>` makes one
//! current for new threads, and `--sign-out`, or `cielr logout chatgpt`, revokes and clears the
//! current one. The key routes are in `key_login`.
//!
//! `cielr login claude` and `cielr logout claude` hand the terminal to Claude Code's own sign-in.

use std::io::{self, BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use super::chatgpt::{
    CALLBACK_PORT, Callback, CallbackError, ChatGpt, Endpoints, SignIn, has_plan_use,
};
use super::key::KeyRoute;
use super::key_login;
use super::store::Store;
use crate::engine::claude_code::process::{auth_command, too_old};
use crate::identity::{self, NAME};
use crate::limits;
use crate::model::Api;
use crate::model::responses::http_client;
use crate::status;

/// What `cielr login chatgpt` was asked to do.
#[derive(Debug, PartialEq)]
enum Action {
    SignIn { add: bool },
    List,
    Use(u32),
    SignOut,
}

/// `cielr login claude` and `cielr logout claude`. Claude Code does both in this terminal and
/// keeps the sign-in, which every program on the machine that uses Claude Code shares.
fn claude(action: &str, home: &Path, sources: &status::Sources) -> Result<(), String> {
    let claude = status::ClaudeEnv::from_process();
    if let Some(message) = too_old(&claude) {
        return Err(message);
    }
    let mut command = auth_command(action, &claude);
    let program = command.get_program().to_string_lossy().into_owned();
    let ended = command
        .status()
        .map_err(|error| format!("Claude Code did not start at `{program}`: {error}."))?;
    if !ended.success() {
        return Err(format!("`claude auth {action}` did not finish."));
    }
    let cache = status::refresh_changed(home, status::Route::Claude, &claude, sources)?;
    match (cache.state, action) {
        (status::State::Ready, _) => {
            let plan = cache.plan.unwrap_or_default();
            println!("{NAME}'s Claude route is ready ({plan}).");
            Ok(())
        }
        (status::State::SignedOut, "logout") => Ok(()),
        _ => Err(cache.detail),
    }
}

/// Runs `cielr login` with the arguments after `login`.
pub fn main(args: &[&str]) -> ExitCode {
    let usage = || {
        eprintln!(
            "usage: {NAME} login chatgpt [--add | --list | --use <n> | --sign-out]\n       {NAME} login <claude|openai|anthropic>"
        );
        ExitCode::from(2)
    };
    let sources = status::Sources::default();
    let ran = match args {
        ["chatgpt", flags @ ..] => match parse(flags) {
            Some(action) => in_home(|home| run(action, home, &sources)),
            None => return usage(),
        },
        [route, rest @ ..] if let Some(route) = KeyRoute::parse(route) => {
            // An argument here may be the key, so it is never repeated.
            if !rest.is_empty() {
                eprintln!(
                    "{NAME} login {}: takes no argument. It asks for the key, or reads it from stdin.",
                    route.id()
                );
                return ExitCode::from(2);
            }
            in_home(|home| {
                key_login::login(route, home, &sources)?;
                refresh_status(route.api(), home, &sources);
                Ok(())
            })
        }
        ["claude"] => in_home(|home| claude("login", home, &sources)),
        _ => return usage(),
    };
    exit_code(ran)
}

/// Runs `cielr logout` with the arguments after `logout`.
pub fn logout(args: &[&str]) -> ExitCode {
    let sources = status::Sources::default();
    let ran = match args {
        ["chatgpt"] => in_home(|home| run(Action::SignOut, home, &sources)),
        [route] if let Some(route) = KeyRoute::parse(route) => in_home(|home| {
            key_login::logout(route, home)?;
            refresh_status(route.api(), home, &sources);
            Ok(())
        }),
        ["claude"] => in_home(|home| claude("logout", home, &sources)),
        _ => {
            eprintln!("usage: {NAME} logout <claude|chatgpt|openai|anthropic>");
            return ExitCode::from(2);
        }
    };
    exit_code(ran)
}

fn in_home(work: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let home = identity::home().map_err(|e| e.to_string())?;
    work(&home)
}

fn exit_code(ran: Result<(), String>) -> ExitCode {
    match ran {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn parse(flags: &[&str]) -> Option<Action> {
    match flags {
        [] => Some(Action::SignIn { add: false }),
        ["--add"] => Some(Action::SignIn { add: true }),
        ["--list"] => Some(Action::List),
        ["--sign-out"] => Some(Action::SignOut),
        ["--use", n] => n.parse().ok().map(Action::Use),
        _ => None,
    }
}

/// Runs `action` on the sign-ins in cielR's home `home`, reaching OpenAI at `sources`. A change
/// to the saved accounts then refreshes the route's status cache, which the contract has
/// `cielr login` fill ("Who fills the cache").
fn run(action: Action, home: &Path, sources: &status::Sources) -> Result<(), String> {
    let changes_accounts = action != Action::List;
    act(action, home, sources.oauth.clone())?;
    if changes_accounts {
        refresh_status(Api::ChatGpt, home, sources);
    }
    Ok(())
}

fn refresh_status(api: Api, home: &Path, sources: &status::Sources) {
    let route = api.route();
    let claude = status::ClaudeEnv::from_process();
    if let Err(message) = status::refresh_changed(home, route, &claude, sources) {
        eprintln!(
            "{NAME} could not update the status of route {}: {message}",
            route.id()
        );
    }
}

/// Does `action` on the sign-ins in cielR's home `home`, with OpenAI's sign-in server at
/// `endpoints`.
fn act(action: Action, home: &Path, endpoints: Endpoints) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let http = http_client().map_err(|e| e.to_string())?;
    let chatgpt = ChatGpt::new(Store::new(home), http, endpoints);
    match action {
        Action::SignIn { add } => sign_in(&chatgpt, &runtime, add),
        Action::List => list(chatgpt.store()),
        Action::Use(id) => {
            let account = chatgpt.use_registration(id)?;
            println!("New threads use {account}.");
            Ok(())
        }
        Action::SignOut => {
            let out = runtime.block_on(chatgpt.sign_out())?;
            if out.revoked {
                println!("Signed out {}.", out.account);
            } else {
                println!(
                    "Signed out {} on this machine. OpenAI did not confirm the revocation, so disconnect {} in ChatGPT's settings to end it there.",
                    out.account,
                    identity::DISPLAY_NAME
                );
            }
            Ok(())
        }
    }
}

/// Prints the saved accounts, the current one marked with `*`.
fn list(store: &Store) -> Result<(), String> {
    let file = store.read().map_err(|e| e.to_string())?;
    let Some(route) = file.chatgpt.filter(|r| !r.registrations.is_empty()) else {
        println!("No ChatGPT account is saved. Run `{NAME} login chatgpt`.");
        return Ok(());
    };
    for registration in &route.registrations {
        let mark = if route.current == Some(registration.id) {
            '*'
        } else {
            ' '
        };
        let state = match &registration.tokens {
            None => "signed out",
            Some(_) if !has_plan_use(registration) => "signed in, plan use off",
            Some(_) => "signed in",
        };
        println!(
            "{mark} {}  {}  {state}",
            registration.id,
            registration.account()
        );
    }
    Ok(())
}

/// What the sign-in waits for: the listener's callback or a line typed in the terminal.
enum Event {
    Callback(Result<Callback, String>),
    Line(String),
}

fn sign_in(chatgpt: &ChatGpt, runtime: &tokio::runtime::Runtime, add: bool) -> Result<(), String> {
    // Bound before the address is printed, so a port forward made from it finds the port.
    let listener = TcpListener::bind(("127.0.0.1", CALLBACK_PORT))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        .map_err(|e| format!("cielR could not listen for the sign-in callback: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let sign_in = Arc::new(chatgpt.begin(port, add).map_err(|e| e.to_string())?);

    let (send, events) = mpsc::channel();
    let (listening, sign_in_listening) = (send.clone(), sign_in.clone());
    std::thread::spawn(move || listen(&listener, &sign_in_listening, &listening));
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if send.send(Event::Line(line)).is_err() {
                return;
            }
        }
    });

    let whom = match sign_in.renews() {
        Some(account) => format!("Signing in {account} again."),
        None if add => "Signing in another ChatGPT account.".to_owned(),
        None => "Signing in to ChatGPT.".to_owned(),
    };
    println!(
        "{whom} Open this address in a browser:\n\n  {url}\n\n\
         On a server without a browser, do one of these:\n  \
         1. On the computer with the browser, forward the port, then open the address there:\n       \
         ssh -o ExitOnForwardFailure=yes -N -L {port}:127.0.0.1:{port} <this server>\n  \
         2. Open the address on any computer. When the browser fails to load the 127.0.0.1 page, \
         copy that page's full address and paste it here.\n",
        url = sign_in.url()
    );

    let deadline = Instant::now() + limits::SIGN_IN_WAIT;
    let callback = wait_for_callback(&sign_in, &events, deadline)?;

    let granted = runtime.block_on(chatgpt.finish(&sign_in, callback))?;
    if chatgpt
        .is_new_account(&sign_in, &granted)
        .map_err(|e| e.to_string())?
    {
        print!(
            "Add {} as another ChatGPT account and make it current? [y/N] ",
            granted.account()
        );
        let _ = io::stdout().flush();
        let yes = loop {
            if let Event::Line(line) = next(&events, deadline)? {
                break matches!(line.trim(), "y" | "Y" | "yes");
            }
        };
        if !yes {
            return Err("Nothing was saved.".into());
        }
    }
    let saved = chatgpt.save(&sign_in, granted)?;
    let done = if saved.renewed { "Signed in" } else { "Added" };
    println!(
        "{done} {} as account {}. New threads use it.",
        saved.account, saved.id
    );
    if !saved.plan_use {
        println!(
            "ChatGPT plan use is off for this account, so it cannot send prompts yet. `{NAME} login chatgpt` asks for it again."
        );
    }
    Ok(())
}

/// Waits for the listener's callback or a pasted address. A pasted address that is not this
/// sign-in's callback is explained and the wait goes on.
fn wait_for_callback(
    sign_in: &SignIn,
    events: &Receiver<Event>,
    deadline: Instant,
) -> Result<Callback, String> {
    loop {
        match next(events, deadline)? {
            Event::Callback(result) => return result,
            Event::Line(line) if line.trim().is_empty() => {}
            Event::Line(line) => match sign_in.callback(&line) {
                Ok(callback) => return Ok(callback),
                Err(CallbackError::NotOurs(why)) => {
                    eprintln!(
                        "{why}. Paste the full address of the page the browser failed to load."
                    );
                }
                Err(CallbackError::Failed(message)) => return Err(message),
            },
        }
    }
}

fn next(events: &Receiver<Event>, deadline: Instant) -> Result<Event, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    events
        .recv_timeout(left)
        .map_err(|_| "The sign-in timed out, so nothing was saved.".to_owned())
}

/// Answers the browser's requests until one is this sign-in's callback. Other paths, and a
/// callback for another `state`, get a 404 and the listener keeps waiting.
fn listen(listener: &TcpListener, sign_in: &SignIn, events: &Sender<Event>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let Some(target) = request_target(&stream) else {
            continue;
        };
        let address = format!("http://127.0.0.1:{}{target}", sign_in.port());
        let (status, page, result) = match sign_in.callback(&address) {
            Err(CallbackError::NotOurs(_)) => {
                respond(&stream, "404 Not Found", "Not found.");
                continue;
            }
            Ok(callback) => (
                "200 OK",
                format!(
                    "{} got the sign-in. You can close this tab.",
                    identity::DISPLAY_NAME
                ),
                Ok(callback),
            ),
            Err(CallbackError::Failed(message)) => {
                ("400 Bad Request", message.clone(), Err(message))
            }
        };
        respond(&stream, status, &page);
        let _ = events.send(Event::Callback(result));
        return;
    }
}

/// The target of an HTTP request line, such as `/auth/callback?code=...`. Reads the head
/// through its blank line, so the answer is not cut off by unread bytes.
fn request_target(stream: &TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = io::BufReader::new(stream.take(64 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let target = line.split_whitespace().nth(1)?.to_owned();
    let mut header = String::new();
    while reader.read_line(&mut header).ok()? > 2 {
        header.clear();
    }
    Some(target)
}

/// Answers with `text` in a small page. `text` can carry words from the callback address, so
/// it is escaped.
fn respond(mut stream: &TcpStream, status: &str, text: &str) {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    let body = format!("<!doctype html><meta charset=utf-8><title>{NAME}</title><p>{escaped}</p>");
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::testkit::TempHome;
    use crate::model::testkit::run;

    const LIMIT: Duration = Duration::from_secs(20);

    /// A first sign-in whose callback goes to `port`, and its `state`.
    fn sign_in(home: &TempHome, port: u16) -> (SignIn, String) {
        let chatgpt = ChatGpt::new(
            Store::new(&home.0),
            run(LIMIT, async { http_client().unwrap() }),
            Endpoints::default(),
        );
        let sign_in = chatgpt.begin(port, false).unwrap();
        let state = reqwest::Url::parse(sign_in.url())
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        (sign_in, state)
    }

    #[test]
    fn a_change_to_the_accounts_refreshes_the_chatgpt_status() {
        // `main` installs it in cielR; the HTTP client needs it.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let home = TempHome::new();
        status::tests::sign_in(&home.0, &["openid"]);
        // Without plan use a refresh writes `unavailable` and asks for nothing, so one after
        // `--list` would show. The account has no refresh token to revoke, and a signed-out
        // route asks for nothing either, so no request leaves the test.
        let sources = status::tests::offline_sources();
        let state = || {
            let doc = status::document(&home.0, status::Route::ChatGpt, &Default::default());
            serde_json::from_str::<serde_json::Value>(&doc).unwrap()["state"].clone()
        };

        super::run(Action::List, &home.0, &sources).unwrap();
        assert_eq!(state(), "uninitialized", "--list changes no account");
        super::run(Action::SignOut, &home.0, &sources).unwrap();
        assert_eq!(state(), "signed_out");
    }

    #[test]
    fn flags_parse_into_one_action() {
        assert_eq!(parse(&[]), Some(Action::SignIn { add: false }));
        assert_eq!(parse(&["--add"]), Some(Action::SignIn { add: true }));
        assert_eq!(parse(&["--list"]), Some(Action::List));
        assert_eq!(parse(&["--sign-out"]), Some(Action::SignOut));
        assert_eq!(parse(&["--use", "2"]), Some(Action::Use(2)));
        for wrong in [
            &["--use"][..],
            &["--use", "two"],
            &["--add", "--list"],
            &["--bogus"],
        ] {
            assert_eq!(parse(wrong), None, "{wrong:?}");
        }
    }

    #[test]
    fn a_pasted_address_that_is_not_the_callback_keeps_the_wait_going() {
        let home = TempHome::new();
        let (sign_in, state) = sign_in(&home, 1455);
        let deadline = Instant::now() + LIMIT;
        let (send, events) = mpsc::channel();
        let callback =
            format!("http://127.0.0.1:1455/auth/callback?code=c&client_id=oaiapp_1&state={state}");
        for line in [
            "".to_owned(),
            "http://127.0.0.1:1455/favicon.ico".to_owned(),
            "http://127.0.0.1:1455/auth/callback?code=c&client_id=oaiapp_1&state=old".to_owned(),
            format!("  {callback}  "),
        ] {
            send.send(Event::Line(line)).unwrap();
        }
        assert!(wait_for_callback(&sign_in, &events, deadline).is_ok());

        let declined =
            format!("http://127.0.0.1:1455/auth/callback?error=access_denied&state={state}");
        send.send(Event::Line(declined)).unwrap();
        let error = wait_for_callback(&sign_in, &events, deadline).unwrap_err();
        assert!(error.contains("declined"), "{error}");
    }

    #[test]
    fn the_listener_skips_other_requests_and_escapes_the_callback_error() {
        let home = TempHome::new();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sign_in, state) = sign_in(&home, port);
        let get = |target: &str| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(stream, "GET {target} HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            answer
        };
        let (send, events) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| listen(&listener, &sign_in, &send));
            assert!(get("/favicon.ico").starts_with("HTTP/1.1 404"));
            let page = get(&format!(
                "/auth/callback?error=%3Cscript%3Ex%3C%2Fscript%3E&state={state}"
            ));
            assert!(page.starts_with("HTTP/1.1 400"), "{page}");
            assert!(
                page.contains("&lt;script&gt;") && !page.contains("<script>"),
                "{page}"
            );
        });
        assert!(matches!(events.recv().unwrap(), Event::Callback(Err(_))));
    }
}
