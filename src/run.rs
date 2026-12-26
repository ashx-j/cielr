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
use std::pin::{Pin, pin};
use std::process::ExitCode;

use crate::acp::ErrorClass;
use crate::approvals::{self, Mode};
use crate::auth::route::SignIn;
use crate::auth::store::Store;
use crate::engine::claude_code::{self, ClaudeCode};
use crate::engine::native::{Config, Native};
use crate::engine::{
    Ended, Engine, Event, Failure, Listen, NewThread, Part, Prompt, Settings, Stop, Thread, ToolSet,
};
use crate::identity::{self, NAME};
use crate::limits;
use crate::model::responses::{self, Timing, http_client};
use crate::model::{Api, ModelError};
use crate::prompt::instructions::Homes;
use crate::status::Route;
use crate::tools::Content;
use print::PrintHome;

/// The provider, the network or cielR failed, or the turn did not end with `end_turn`.
const EXIT_FAILED: u8 = 1;
/// The command line is wrong, or stdin held no prompt.
const EXIT_USAGE: u8 = 2;
/// The route or the thread's account is signed out (class `auth`). `cielr login` fixes it.
const EXIT_SIGNED_OUT: u8 = 3;

const USAGE: &str = "usage: cielr run [--print] --route <id> --model <id> [--effort <level>] [--read-only] [--cwd <dir>] [--resume <session id>]";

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
pub fn exit_code(args: &[&str]) -> u8 {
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
    if Route::parse(&options.route).is_none() {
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
    let result = runtime.block_on(async {
        match Api::parse(&options.route) {
            Some(api) => run_native(options, api, home, thread_home, cwd, prompt).await,
            // `claude`, the only route without an `Api`. Its engine runs tasks of its own.
            None => {
                let turn = run_claude(options, thread_home, cwd, prompt);
                tokio::task::LocalSet::new().run_until(turn).await
            }
        }
    });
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

/// Runs the turn on a thread in `thread_home` with Claude Code.
async fn run_claude(
    options: Options,
    thread_home: PathBuf,
    cwd: PathBuf,
    prompt: String,
) -> Result<(), Exit> {
    let internal = |error: io::Error| Exit::new(EXIT_FAILED, error.to_string());
    let stop = pin!(stop_signal().map_err(internal)?);
    let engine = ClaudeCode::new(claude_code::Config {
        home: thread_home,
        homes: Homes::detect().map_err(internal)?,
        timing: claude_code::Timing::default(),
        status: None,
        transcripts: !options.print,
    });
    run_turn(&engine, &options, None, cwd, prompt, stop)
        .await?
        .finish(&options)
}

/// Runs the turn on a thread in `thread_home`, and waits for token refreshes. `home` holds the
/// sign-ins.
async fn run_native(
    options: Options,
    api: Api,
    home: PathBuf,
    thread_home: PathBuf,
    cwd: PathBuf,
    prompt: String,
) -> Result<(), Exit> {
    let internal = |error: io::Error| Exit::new(EXIT_FAILED, error.to_string());
    let stop = pin!(stop_signal().map_err(internal)?);
    let http = http_client().map_err(|error| Exit::new(EXIT_FAILED, error.to_string()))?;
    let sign_in = SignIn::of(api, Store::new(&home), http.clone());
    let config = Config {
        home: thread_home,
        homes: Homes::detect().map_err(internal)?,
        api,
        url: responses::url(api).map_err(|message| Exit::new(EXIT_USAGE, message))?,
        timing: Timing::default(),
    };
    let threads = sign_in.clone();
    let engine = Native::new(config, http, move |registration| {
        threads.credentials(registration)
    });

    let registration = match options.resume {
        Some(_) => None,
        None => sign_in.registration().await?,
    };
    let ran = run_turn(&engine, &options, registration, cwd, prompt, stop).await?;
    sign_in.finish_refreshes().await;
    ran.finish(&options)
}

/// Makes or resumes the thread, runs its turn and closes it. A new thread is made under the
/// sign-in `registration`.
async fn run_turn(
    engine: &impl Engine,
    options: &Options,
    registration: Option<String>,
    cwd: PathBuf,
    prompt: String,
    mut stop: Pin<&mut impl Future<Output = ()>>,
) -> Result<Ran, Exit> {
    let settings = Settings {
        model: options.model.clone(),
        effort: options.effort.clone(),
        tools: match (options.print, options.read_only) {
            (_, true) => ToolSet::ReadOnly,
            (true, false) => ToolSet::None,
            (false, false) => ToolSet::All,
        },
        // `cielr run` asks no one: every tool it offers runs.
        mode: Mode::Full,
    };
    let thread = match &options.resume {
        Some(id) => engine.resume(id, settings).await?,
        None => {
            let thread = NewThread {
                id: crate::engine::new_id(),
                cwd: cwd.to_string_lossy().into_owned(),
                registration,
                settings,
            };
            engine.create(thread).await?
        }
    };
    let id = thread.id().to_owned();
    let prompt = Prompt {
        id: 1,
        asked: approvals::asked(&prompt, ""),
        parts: vec![Part::Text(prompt)],
        held: Vec::new(),
        dropped: Vec::new(),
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
    Ok(Ran {
        stopped,
        result,
        closed: thread.close().await,
    })
}

/// A turn that ended, and its closed thread.
struct Ran {
    /// A signal ended it.
    stopped: bool,
    /// How it ended, with the answer of a `--print` turn.
    result: Result<(Stop, String), Failure>,
    closed: Result<(), Failure>,
}

impl Ran {
    /// Prints the end of the turn, or what went wrong.
    fn finish(self, options: &Options) -> Result<(), Exit> {
        let (stop, answer) = self.result?;
        self.closed?;
        if !options.print {
            say(&format!("end {}\n", stop_name(stop)));
        }
        if self.stopped {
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
}

/// Runs the thread's turn, and interrupts it when `stop` completes first. Returns whether it did.
async fn turn_until<T: Thread>(
    thread: &T,
    prompt: Prompt,
    on_event: impl FnMut(Event<'_>),
    stop: Pin<&mut impl Future<Output = ()>>,
) -> (bool, Ended) {
    let listen = Listen::new(on_event);
    let mut turn = pin!(thread.turn(prompt, &listen));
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

/// The final answer of a `--print` turn: the text since its last call of a tool. Text the model
/// wrote before it called one is dropped when that request's usage arrives. Claude Code asks for
/// the rest of an answer that reached the output limit, so such a request's text stays.
#[derive(Default)]
struct Answer {
    text: String,
    called: bool,
}

impl Answer {
    fn hear(&mut self, event: &Event<'_>) {
        match event {
            Event::Text(delta) => self.text.push_str(delta),
            Event::TextLost { bytes } => {
                let left = self.text.len().saturating_sub(*bytes);
                self.text.truncate(left);
            }
            Event::ToolCall(_) => self.called = true,
            Event::Usage {
                turn_end: false, ..
            } if std::mem::take(&mut self.called) => self.text.clear(),
            // Stdout is for the answer alone.
            Event::Notice { title, description } => {
                eprintln!("{NAME} run: {title}. {description}");
            }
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
        Event::ToolCall(call) => {
            format!("call {} {} {}", call.call_id, call.name, call.input.json())
        }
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
        Event::BackgroundStarted { call_id, task_id } => format!("background {call_id} {task_id}"),
        Event::BackgroundExited(exit) => format!(
            "background {} {}",
            exit.task_id,
            exit.reason.describe(exit.exit_code)
        ),
        Event::Usage { usage, used, .. } => format!(
            "usage input={} cached={} output={} reasoning={} context={used}",
            usage.uncached_input + usage.cached_input,
            usage.cached_input,
            usage.output,
            usage.reasoning
        ),
        Event::Notice { title, description } => format!("notice {title}. {description}"),
        Event::Kept { .. }
        | Event::ToolOutput { .. }
        | Event::UserMessage { .. }
        | Event::UserImage(_)
        | Event::ToolResult { .. }
        | Event::Text(_)
        | Event::TextLost { .. }
        | Event::Thinking(_)
        | Event::Todos(_)
        | Event::PlanProposed { .. }
        | Event::Window { .. }
        | Event::Compaction { .. } => return None,
    })
}

fn stop_name(stop: Stop) -> &'static str {
    match stop {
        Stop::EndTurn => "end_turn",
        Stop::Cancelled => "cancelled",
        Stop::MaxTokens => "max_tokens",
        Stop::Refusal => "refusal",
    }
}

#[cfg(test)]
mod tests;
