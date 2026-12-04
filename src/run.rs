//! `cielr run`: one turn from the command line, with the prompt read from stdin until it
//! closes. See the `cielr run --print` row of "Commands" in `reference/contract.md`.
//!
//! ```text
//! cielr run --print --route <id> --model <id> [--effort <level>] [--read-only] [--cwd <dir>]
//! cielr run --route <id> --model <id> [--effort <level>] [--read-only] [--cwd <dir>] [--resume <session id>]
//! ```
//!
//! `--print` is what Ciel calls for titles, commit messages, PR descriptions and review guides.
//! It prints only the final answer on stdout. Without `--read-only` the model gets no tools and
//! a short system prompt with no instruction files, with it the read-only ones. The engine keeps
//! every thread in a session log, so `--print` keeps its own in a folder of its own
//! (`print::PrintHome`) and deletes it when the turn ends. A killed run's folder goes at the next
//! `--print` start.
//!
//! Without `--print`, the turn gets every tool (or the read-only ones), keeps its session
//! under `CIELR_HOME` so `--resume <id>` can continue it, and prints its events on stdout,
//! one per line. Each line starts with a word, and a text that spans lines continues on lines
//! indented by 2 spaces:
//!
//! ```text
//! session <session id>
//! turn <turn id>
//! thinking <text>
//! text <text>
//! call <call id> <tool name> <arguments as JSON>
//! running <call id>
//! done <call id> ok|failed <bytes> bytes: <first line of the result>
//! usage input=<n> cached=<n> output=<n> reasoning=<n> context=<n>
//! end end_turn|cancelled|max_tokens|refusal
//! ```
//!
//! A resumed thread keeps the model, thinking level, tools and folder its first prompt fixed.
//! It takes `--model` and `--effort` only when it never had a prompt, and `--resume` with
//! `--read-only` or `--cwd` is a usage error.
//!
//! SIGTERM and SIGINT (Ctrl-C on Windows) interrupt the turn. The run then ends as it would
//! after a failed turn: it waits for token refreshes, deletes a `--print` folder and exits 1.
//! A second signal while it waits exits 1 at once.
//!
//! A failure prints one line on stderr, `cielr run: <message>`, and exits with one of the
//! codes below. A turn that ends for any reason other than `end_turn` is a failure too.

mod print;

use std::future::Future;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::pin::pin;
use std::process::ExitCode;

use crate::acp::ErrorClass;
use crate::auth::chatgpt::{ChatGpt, Endpoints, ThreadCredentials};
use crate::auth::store::Store;
use crate::engine::native::{Config, Native};
use crate::engine::{
    Ended, Engine, Event, Failure, NewThread, Part, Prompt, Settings, Stop, Thread, ToolSet,
};
use crate::identity::{self, NAME};
use crate::limits;
use crate::model::responses::{Timing, http_client};
use crate::model::{Credentials, ModelError};
use crate::prompt::instructions::Homes;
use crate::tools::Content;
use print::PrintHome;

/// The provider, the network or cielR failed, or the turn did not end with `end_turn`.
const EXIT_FAILED: u8 = 1;
/// The command line is wrong, or stdin held no prompt.
const EXIT_USAGE: u8 = 2;
/// The route or the thread's account is signed out (class `auth`). `cielr login` fixes it.
const EXIT_SIGNED_OUT: u8 = 3;

const USAGE: &str = "usage: cielr run [--print] --route <id> --model <id> [--effort <level>] [--read-only] [--cwd <dir>] [--resume <session id>]";

/// The routes of the contract. Only `chatgpt` runs so far.
const ROUTES: [&str; 4] = ["claude", "chatgpt", "anthropic", "openai"];

/// Characters of a tool result's first line that a `done` line shows.
const RESULT_LINE_CHARS: usize = 120;

/// What the command line asked for.
#[derive(Debug, Default, PartialEq)]
struct Options {
    print: bool,
    route: String,
    model: String,
    effort: Option<String>,
    read_only: bool,
    cwd: Option<PathBuf>,
    resume: Option<String>,
}

/// Why `cielr run` failed: its message and exit code.
struct Exit {
    code: u8,
    message: String,
}

impl Exit {
    fn new(code: u8, message: impl Into<String>) -> Exit {
        Exit {
            code,
            message: message.into(),
        }
    }
}

impl From<Failure> for Exit {
    fn from(failure: Failure) -> Exit {
        let code = match failure.class {
            ErrorClass::Auth => EXIT_SIGNED_OUT,
            _ => EXIT_FAILED,
        };
        Exit::new(code, failure.message)
    }
}

impl From<ModelError> for Exit {
    fn from(error: ModelError) -> Exit {
        Failure::from(error).into()
    }
}

/// Runs `cielr run` with the arguments after `run`.
pub fn main(args: &[&str]) -> ExitCode {
    ExitCode::from(exit_code(args))
}

/// `main`, with the exit code as a number for the tests' child process.
fn exit_code(args: &[&str]) -> u8 {
    let result = parse(args)
        .map_err(|message| Exit::new(EXIT_USAGE, format!("{message}\n{USAGE}")))
        .and_then(run);
    // A failed flush is a closed stdout, which nobody reads any more.
    let _ = io::stdout().flush();
    match result {
        Ok(()) => 0,
        Err(exit) => {
            // One line, also when a path or a provider's words held a line break. The usage
            // text is the exception, as in every other command.
            let message = match exit.code {
                EXIT_USAGE => exit.message,
                _ => exit.message.replace(['\r', '\n'], " "),
            };
            let _ = writeln!(io::stderr(), "{NAME} run: {message}");
            exit.code
        }
    }
}

/// Writes `text` to stdout. A closed stdout is not an error: nobody reads it any more, and the
/// turn still ends the same way.
fn say(text: &str) {
    let _ = io::stdout().write_all(text.as_bytes());
}

fn parse(args: &[&str]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(&flag) = args.next() {
        let mut value = || {
            args.next()
                .map(|value| (*value).to_owned())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--print" => options.print = true,
            "--read-only" => options.read_only = true,
            "--route" => options.route = value()?,
            "--model" => options.model = value()?,
            "--effort" => options.effort = Some(value()?),
            "--cwd" => options.cwd = Some(value()?.into()),
            "--resume" => options.resume = Some(value()?),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    if options.route.is_empty() || options.model.is_empty() {
        return Err("--route and --model are required".to_owned());
    }
    if !ROUTES.contains(&options.route.as_str()) {
        return Err(format!("no route {}", options.route));
    }
    if options.print && options.resume.is_some() {
        return Err("--print keeps no session, so it cannot --resume one".to_owned());
    }
    if options.resume.is_some() && (options.read_only || options.cwd.is_some()) {
        return Err("a resumed thread keeps its own tools and folder, so --resume takes no --read-only or --cwd".to_owned());
    }
    Ok(options)
}

fn run(options: Options) -> Result<(), Exit> {
    if options.route != "chatgpt" {
        return Err(Exit::new(
            EXIT_FAILED,
            format!("route {} is not built yet", options.route),
        ));
    }
    let prompt = read_prompt()?;
    let internal = |error: io::Error| Exit::new(EXIT_FAILED, error.to_string());
    let cwd = match &options.cwd {
        Some(cwd) => std::path::absolute(cwd).map_err(internal)?,
        None => std::env::current_dir().map_err(internal)?,
    };
    if !cwd.is_dir() {
        return Err(Exit::new(
            EXIT_USAGE,
            format!("{} is not a folder", cwd.display()),
        ));
    }
    let home = identity::home().map_err(internal)?;
    let print_home = match options.print {
        true => Some(PrintHome::take(&home).map_err(internal)?),
        false => None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(limits::BLOCKING_THREADS)
        .build()
        .map_err(internal)?;
    let thread_home = print_home
        .as_ref()
        .map_or(home.as_path(), |print| print.dir())
        .to_owned();
    let result = runtime.block_on(run_turn(options, home, thread_home, cwd, prompt));
    // A blocking task can outlive the turn, such as a token refresh that waits for another
    // process's lock. Dropping the runtime would wait for it without end.
    runtime.shutdown_timeout(limits::RUN_SHUTDOWN_WAIT);
    if let Some(print_home) = print_home {
        print_home.remove();
    }
    result
}

/// Stdin until it closes, at most `limits::RUN_PROMPT_MAX_BYTES`. Bytes that are not UTF-8
/// become U+FFFD.
fn read_prompt() -> Result<String, Exit> {
    let max = limits::RUN_PROMPT_MAX_BYTES;
    let mut bytes = Vec::new();
    io::stdin()
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Exit::new(EXIT_FAILED, format!("reading stdin failed: {error}")))?;
    if bytes.len() > max {
        return Err(Exit::new(
            EXIT_FAILED,
            format!("the prompt on stdin is longer than {max} bytes"),
        ));
    }
    let prompt = String::from_utf8_lossy(&bytes).into_owned();
    if prompt.trim().is_empty() {
        return Err(Exit::new(EXIT_USAGE, "stdin held no prompt"));
    }
    Ok(prompt)
}

/// Makes or resumes the thread in `thread_home`, runs its turn, closes it, and waits for token
/// refreshes. `home` holds the sign-ins.
async fn run_turn(
    options: Options,
    home: PathBuf,
    thread_home: PathBuf,
    cwd: PathBuf,
    prompt: String,
) -> Result<(), Exit> {
    let internal = |error: io::Error| Exit::new(EXIT_FAILED, error.to_string());
    let mut stop = pin!(stop_signal().map_err(internal)?);
    let http = http_client().map_err(|error| Exit::new(EXIT_FAILED, error.to_string()))?;
    let chatgpt = ChatGpt::new(Store::new(&home), http.clone(), oauth_endpoints());
    let config = Config {
        home: thread_home,
        homes: Homes::detect().map_err(internal)?,
        route: options.route.clone(),
        url: responses_url()?,
        timing: Timing::default(),
    };
    let signed_in = chatgpt.clone();
    let engine = Native::new(config, http, move |registration| {
        SignIn::of(&signed_in, registration)
    });

    let settings = Settings {
        model: options.model.clone(),
        effort: options.effort.clone(),
        tools: match (options.print, options.read_only) {
            (_, true) => ToolSet::ReadOnly,
            (true, false) => ToolSet::None,
            (false, false) => ToolSet::All,
        },
    };
    let thread = match &options.resume {
        Some(id) => engine.resume(id, settings).await?,
        None => {
            let registration = chatgpt.current_registration().await?;
            let thread = NewThread {
                id: crate::engine::new_id(),
                cwd: cwd.to_string_lossy().into_owned(),
                registration: Some(registration.to_string()),
                settings,
            };
            engine.create(thread).await?
        }
    };
    let id = thread.id().to_owned();
    let prompt = Prompt {
        id: 1,
        parts: vec![Part::Text(prompt)],
    };

    let (stopped, result) = if options.print {
        let mut answer = Answer::default();
        let (stopped, ended) =
            turn_until(&thread, prompt, |event| answer.hear(&event), stop.as_mut()).await;
        (stopped, ended.result.map(|stop| (stop, answer.text)))
    } else {
        say(&format!("session {id}\n"));
        let mut printer = Printer::default();
        let (stopped, ended) =
            turn_until(&thread, prompt, |event| printer.hear(&event), stop.as_mut()).await;
        printer.flush_text();
        (stopped, ended.result.map(|stop| (stop, String::new())))
    };
    let closed = thread.close().await;
    chatgpt.finish_refreshes().await;

    let (stop, answer) = result?;
    closed?;
    if !options.print {
        say(&format!("end {}\n", stop_name(stop)));
    }
    if stopped {
        return Err(Exit::new(EXIT_FAILED, "stopped by a signal"));
    }
    match stop {
        Stop::EndTurn => {
            if options.print {
                say(&answer);
            }
            Ok(())
        }
        Stop::MaxTokens => Err(Exit::new(
            EXIT_FAILED,
            "the model stopped at its output limit before it finished",
        )),
        Stop::Refusal => Err(Exit::new(EXIT_FAILED, "the model refused to answer")),
        Stop::Cancelled => Err(Exit::new(EXIT_FAILED, "the turn was cancelled")),
    }
}

/// Runs the thread's turn, and interrupts it when `stop` completes first. Returns whether it did.
async fn turn_until<T: Thread>(
    thread: &T,
    prompt: Prompt,
    on_event: impl FnMut(Event<'_>),
    stop: std::pin::Pin<&mut impl Future<Output = ()>>,
) -> (bool, Ended) {
    let mut turn = pin!(thread.turn(prompt, on_event));
    tokio::select! {
        // The turn goes first, so it has started when a signal that came early interrupts it.
        biased;
        ended = &mut turn => (false, ended),
        () = stop => {
            thread.interrupt();
            (true, turn.await)
        }
    }
}

/// Completes at the first SIGTERM or SIGINT, and from then on, while the runtime runs, the
/// next one calls `exit_at_second_signal`. Registered when called, so a signal that comes
/// before the turn starts still interrupts it.
#[cfg(unix)]
fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        tokio::spawn(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            exit_at_second_signal();
        });
    })
}

/// Completes at the first Ctrl-C, and from then on, while the runtime runs, the next one
/// calls `exit_at_second_signal`. Registered when called, so one that comes before the turn
/// starts still interrupts it.
#[cfg(windows)]
fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        ctrl_c.recv().await;
        tokio::spawn(async move {
            ctrl_c.recv().await;
            exit_at_second_signal();
        });
    })
}

/// Exits 1 at once, without waiting for token refreshes or the interrupted turn. A `--print`
/// folder stays for the next `--print` start to delete.
fn exit_at_second_signal() -> ! {
    let _ = writeln!(io::stderr(), "{NAME} run: stopped by a second signal");
    std::process::exit(EXIT_FAILED.into());
}

/// The ChatGPT credentials of a thread, from the registration its header names. The engine and
/// the session log keep a registration as text, because routes without numbered sign-ins
/// share them, and `auth` numbers registrations. A header without a number this route can read
/// fails every request with class `auth`.
enum SignIn {
    Registered(ThreadCredentials),
    Unreadable(String),
}

impl SignIn {
    fn of(chatgpt: &ChatGpt, registration: Option<&str>) -> SignIn {
        match registration.and_then(|text| text.parse().ok()) {
            Some(id) => SignIn::Registered(chatgpt.credentials(id)),
            None => SignIn::Unreadable(crate::auth::chatgpt::login_command()),
        }
    }

    fn unreadable(login: &str) -> ModelError {
        let mut error = ModelError::new(
            ErrorClass::Auth,
            false,
            format!(
                "This thread names no ChatGPT account it was made under; start a new thread after `{login}`"
            ),
        );
        error.before_stream = true;
        error
    }
}

impl Credentials for SignIn {
    async fn token(&self) -> Result<String, ModelError> {
        match self {
            SignIn::Registered(credentials) => credentials.token().await,
            SignIn::Unreadable(login) => Err(SignIn::unreadable(login)),
        }
    }

    async fn refresh(&self, failed: &str) -> Result<String, ModelError> {
        match self {
            SignIn::Registered(credentials) => credentials.refresh(failed).await,
            SignIn::Unreadable(login) => Err(SignIn::unreadable(login)),
        }
    }

    fn login_command(&self) -> &str {
        match self {
            SignIn::Registered(credentials) => credentials.login_command(),
            SignIn::Unreadable(login) => login,
        }
    }
}

/// The final answer of a `--print` turn: the text of its last model request. Text the model
/// wrote before it called a tool is dropped when that request's usage arrives.
#[derive(Default)]
struct Answer {
    text: String,
}

impl Answer {
    fn hear(&mut self, event: &Event<'_>) {
        match event {
            Event::Text(delta) => self.text.push_str(delta),
            Event::Usage {
                turn_end: false, ..
            } => self.text.clear(),
            _ => {}
        }
    }
}

/// Prints a turn's events in the format of this module's comment. Text and thinking arrive in
/// pieces and are printed as one event once something else follows.
#[derive(Default)]
struct Printer {
    /// The word and text of the event being collected.
    pending: Option<(&'static str, String)>,
}

impl Printer {
    fn hear(&mut self, event: &Event<'_>) {
        let (word, delta) = match event {
            Event::Text(delta) => ("text", *delta),
            Event::Thinking(delta) => ("thinking", *delta),
            _ => {
                self.flush_text();
                if let Some(line) = line_of(event) {
                    say(&format!("{line}\n"));
                }
                return;
            }
        };
        match &mut self.pending {
            Some((pending, text)) if *pending == word => text.push_str(delta),
            _ => {
                self.flush_text();
                self.pending = Some((word, delta.to_owned()));
            }
        }
    }

    fn flush_text(&mut self) {
        if let Some((word, text)) = self.pending.take() {
            say(&format!(
                "{word} {}\n",
                text.trim_end().replace('\n', "\n  ")
            ));
        }
    }
}

/// The line of an event other than text and thinking. `None` for one this format leaves out.
fn line_of(event: &Event<'_>) -> Option<String> {
    Some(match event {
        Event::TurnStarted { turn_id } => format!("turn {turn_id}"),
        Event::ToolCall(call) => format!(
            "call {} {} {}",
            call.call_id,
            call.name,
            compact(call.arguments)
        ),
        Event::ToolRunning { call_id } => format!("running {call_id}"),
        Event::ToolDone { call_id, output } => {
            let text: String = output
                .content
                .iter()
                .filter_map(|content| match content {
                    Content::Text(text) => Some(text.as_str()),
                    Content::Image { .. } => None,
                })
                .collect();
            let first: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(RESULT_LINE_CHARS)
                .collect();
            let status = if output.is_error { "failed" } else { "ok" };
            format!("done {call_id} {status} {} bytes: {first}", text.len())
        }
        Event::Usage { usage, used, .. } => format!(
            "usage input={} cached={} output={} reasoning={} context={used}",
            usage.uncached_input + usage.cached_input,
            usage.cached_input,
            usage.output,
            usage.reasoning
        ),
        Event::Kept { .. } | Event::Text(_) | Event::Thinking(_) => return None,
    })
}

/// A call's arguments as JSON on one line. Arguments that are not JSON become a JSON string.
fn compact(arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) => value.to_string(),
        Err(_) => serde_json::Value::from(arguments).to_string(),
    }
}

fn stop_name(stop: Stop) -> &'static str {
    match stop {
        Stop::EndTurn => "end_turn",
        Stop::Cancelled => "cancelled",
        Stop::MaxTokens => "max_tokens",
        Stop::Refusal => "refusal",
    }
}

/// The Responses endpoint. Test builds read it from `identity::TEST_RESPONSES_URL_ENV` and
/// have no default, so no test reaches OpenAI.
#[cfg(not(test))]
fn responses_url() -> Result<String, Exit> {
    Ok(crate::model::responses::URL.to_owned())
}

#[cfg(test)]
fn responses_url() -> Result<String, Exit> {
    let name = identity::TEST_RESPONSES_URL_ENV;
    std::env::var(name).map_err(|_| Exit::new(EXIT_USAGE, format!("{name} is not set")))
}

/// OpenAI's sign-in server, which a token refresh calls. Test builds point it at a closed
/// local port, so no test reaches OpenAI.
fn oauth_endpoints() -> Endpoints {
    if cfg!(test) {
        let closed = "http://127.0.0.1:0/".to_owned();
        Endpoints {
            authorize: closed.clone(),
            token: closed.clone(),
            discovery: closed,
        }
    } else {
        Endpoints::default()
    }
}

#[cfg(test)]
mod tests;
