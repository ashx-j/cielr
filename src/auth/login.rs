//! `cielr login <route>`, the interactive sign-in in a terminal. Ciel never calls it.
//!
//! `cielr login chatgpt` signs the current account in again, or the first one.
//! `--add` signs in another account, `--list` shows the saved ones, `--use <n>` makes one
//! current for new threads, and `--sign-out` revokes and clears the current one.

use std::io::{self, BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use super::chatgpt::{CALLBACK_PORT, Callback, CallbackError, ChatGpt, Endpoints, SignIn};
use super::store::Store;
use crate::identity::{self, NAME};
use crate::limits;
use crate::model::responses::http_client;

/// What `cielr login chatgpt` was asked to do.
#[derive(Debug, PartialEq)]
enum Action {
    SignIn { add: bool },
    List,
    Use(u32),
    SignOut,
}

/// Runs `cielr login` with the arguments after `login`.
pub fn main(args: &[&str]) -> ExitCode {
    let usage = || {
        eprintln!("usage: {NAME} login chatgpt [--add | --list | --use <n> | --sign-out]");
        ExitCode::from(2)
    };
    let action = match args.split_first() {
        Some((&"chatgpt", flags)) => match parse(flags) {
            Some(action) => action,
            None => return usage(),
        },
        Some((route, _)) if ["claude", "openai", "anthropic"].contains(route) => {
            eprintln!("{NAME} login {route}: not implemented yet");
            return ExitCode::FAILURE;
        }
        _ => return usage(),
    };
    match run(action) {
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

fn run(action: Action) -> Result<(), String> {
    let home = identity::home().map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let http = http_client().map_err(|e| e.to_string())?;
    let chatgpt = ChatGpt::new(Store::new(&home), http, Endpoints::default());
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
            Some(_)
                if !registration
                    .scopes
                    .iter()
                    .any(|s| s == "chatgpt.tokens.use.direct") =>
            {
                "signed in, plan use off"
            }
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
    let callback = loop {
        match next(&events, deadline)? {
            Event::Callback(result) => break result?,
            Event::Line(line) if line.trim().is_empty() => {}
            Event::Line(line) => match sign_in.callback(&line) {
                Ok(callback) => break callback,
                Err(CallbackError::NotOurs(why)) => {
                    eprintln!(
                        "{why}. Paste the full address of the page the browser failed to load."
                    );
                }
                Err(CallbackError::Failed(message)) => return Err(message),
            },
        }
    };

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

fn respond(mut stream: &TcpStream, status: &str, text: &str) {
    let body = format!("<!doctype html><meta charset=utf-8><title>{NAME}</title><p>{text}</p>");
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}
