//! One Claude Code process: its command line and environment ("Spawn" in
//! `reference/claude-route.md`), its pipes, and its end.
//!
//! Tasks move the pipes, so neither side ever waits for the other to read. The reader task
//! answers the MCP messages that need no turn (`initialize`, `tools/list`), so a process
//! started ahead of its prompt is ready when the prompt comes. It hands every other line to
//! `Process::next`. `Offering` changes the tools of a running process.
//!
//! Dropping a `Process` kills its process group.

use std::collections::{HashMap, VecDeque};
#[cfg(any(windows, test))]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::value::RawValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::record::{Prefix, ResumePoint};
use super::wire::{
    self, Account, Answer, AutoMode, Control, EffectiveSettings, FlagSettings, Hooks, Line,
};
use crate::acp::ErrorClass;
use crate::engine::Failure;
use crate::identity::{CLAUDE_CONFIG_DIR_ENV, CLAUDE_PATH_ENV, NAME};
use crate::limits::{
    CLAUDE_CODE_ANSWER_WAIT, CLAUDE_CODE_EXIT_WAIT, CLAUDE_CODE_LINE_MAX_BYTES,
    CLAUDE_CODE_START_TIMEOUT, CLAUDE_CODE_STDERR_MAX_BYTES, CLAUDE_COMPACTION_RESERVE_TOKENS,
    CLAUDE_TOOL_RESULT_MAX_CHARS, COMPACTION_CEILING_TOKENS,
};
use crate::mcp::sdk_server::{self, Asked, TOOL_PREFIX};
use crate::mcp::toolbox::Offers;
use crate::model::Usage;
use crate::proc::{self, Child};
use crate::status::{ClaudeEnv, State};

/// The variables Claude Code needs to run: paths, locale, identity, the session bus, proxies
/// and certificates. lunR's list (`packages/ai/src/api/claude-code-process.ts`). Nothing on it
/// carries a credential or moves a request elsewhere. Everything else stays out, such as
/// Ciel's `T3_ACP_MCP_*` and the variables of a Claude Code that cielR itself runs under.
const PASSED_ENV: [&str; 35] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "TERM",
    "USER",
    "LOGNAME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
    "BROWSER",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// Variables that would send a subscription's request to another account or server. The user
/// has to know, so cielR refuses to start with one set.
const CONFLICTING_ENV: [&str; 9] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "CLAUDE_CODE_EXTRA_BODY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// Variables that decide who gets a request and who pays for it, but for those in
/// `proc::CLAUDE_SIGN_IN_ENV`. From the lists in 2.1.322.
const PROVIDER_ENV: [&str; 23] = [
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_SERVICE_ACCOUNT_ID",
    "ANTHROPIC_PROFILE",
    "AWS_BEARER_TOKEN_BEDROCK",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_HOST_CREDS_FILE",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_API_BASE_URL",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    "CLAUDE_CODE_EXTRA_BODY",
];

/// All variables that decide who gets a request and who pays for it. Claude Code also takes
/// variables from the `env` of `.claude.json` in its config folder, so `settings` empties these,
/// and an empty one counts as unset.
fn provider_env() -> impl Iterator<Item = &'static str> {
    proc::CLAUDE_SIGN_IN_ENV.into_iter().chain(PROVIDER_ENV)
}

/// The oldest Claude Code cielR works with, and the newest one it was tested with.
const OLDEST: [u32; 3] = [2, 1, 306];
pub const NEWEST_TESTED: [u32; 3] = [2, 1, 322];

/// Variables that turn automatic compactions off or move their limit, which `settings` empties too.
const COMPACTION_ENV: [&str; 2] = ["DISABLE_AUTO_COMPACT", "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"];

/// Claude Code also takes a sign-in from the profiles of Anthropic's other tools, by default in
/// `~/.config/anthropic`, and does not say so: `apiKeySource` stays `none`. This folder does not
/// exist, so it finds none.
const PROFILES_ENV: (&str, &str) = ("ANTHROPIC_CONFIG_DIR", "/nonexistent/anthropic");

/// The `apiKeySource` of a key from a Console login, which Claude Code stores itself.
const CONSOLE_KEY: &str = "/login managed key";

/// Claude Code's own tools the thread keeps: its tool search, and web search and fetch.
const BUILT_IN_TOOLS: &str = "ToolSearch,WebSearch,WebFetch";

/// The ones it runs without a question. `Line::Hook` asks about every other tool.
const FREE_TOOLS: &str = "ToolSearch,WebSearch";

/// Claude Code's permission mode while the thread's mode is not `auto`: it refuses what neither
/// `FREE_TOOLS` nor the hook allows.
const UNCHECKED_MODE: &str = "dontAsk";

/// The answer to a request cielR cannot read. The model gets it as the result of a call.
const UNREADABLE: &str = "cielR could not read this request.";

/// Which Claude Code session a process runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionFlags {
    /// `--session-id`: a session with this new id.
    New(String),
    /// `--resume`: the session with this id.
    Resume(String),
    /// `--fork-session`: a new session with this id that starts as another one up to a line. Going
    /// back in the same session would leave 2 branches in its transcript, and Claude Code can
    /// resume the wrong one, or bring back a steering message of the other.
    Fork { id: String, from: ResumePoint },
}

impl SessionFlags {
    pub fn id(&self) -> &str {
        match self {
            SessionFlags::New(id) | SessionFlags::Resume(id) | SessionFlags::Fork { id, .. } => id,
        }
    }
}

/// What a process starts with.
pub struct Spec {
    pub model: String,
    pub effort: Option<String>,
    /// The thread's folder, as Ciel sent it: Claude Code files the transcript under it.
    pub cwd: PathBuf,
    pub session: SessionFlags,
    pub prefix: Prefix,
    /// The `tools/list` result: the prefix's tools and the thread's MCP tools.
    pub tools: Box<RawValue>,
    /// Claude Code writes a transcript, so another process can resume the session.
    pub transcript: bool,
    /// What `Process::used_so_far` starts from.
    pub used_so_far: Usage,
}

/// Why a process did not start.
#[derive(Debug)]
pub enum StartError {
    /// Claude Code has no transcript for the session.
    NoTranscript,
    /// The transcript lacks the line to go back to.
    NoLine,
    /// The user has to change something first. The route has this state until then.
    Refused(State, Failure),
    Failed(Failure),
}

/// What `Process::next` gives.
#[derive(Debug)]
pub enum Output {
    Line(Line),
    /// Stdout closed: Claude Code exited.
    Exited,
    /// A line passed `CLAUDE_CODE_LINE_MAX_BYTES`, and nothing after it is read.
    TooLong,
}

/// What a process did while no turn ran.
#[derive(Debug, PartialEq, Eq)]
pub enum Idle {
    Ready,
    /// It ran a turn no prompt of cielR's started, so the session holds messages the thread
    /// does not.
    Busy,
    Exited,
}

/// The tools a process offers Claude Code, for whoever changes them while it runs.
#[derive(Clone)]
pub struct Offering {
    /// The prefix's tools, which never change.
    own: Arc<RawValue>,
    current: Arc<Mutex<ToolList>>,
    /// The number of the last list Claude Code got. The reader has the sender, so a wait ends with
    /// the process.
    given: watch::Receiver<u64>,
    outbox: mpsc::WeakUnboundedSender<Vec<u8>>,
}

struct ToolList {
    /// Counts the changes.
    number: u64,
    tools: Box<RawValue>,
}

impl Offering {
    /// Offers the MCP tools `offers` holds now, and waits until Claude Code has them, for at most
    /// `CLAUDE_CODE_ANSWER_WAIT`. Its next model request then names the new ones.
    pub fn update<'o>(&'o mut self, offers: &Offers) -> impl Future<Output = ()> + use<'o> {
        let tools = sdk_server::with_offers(&self.own, offers);
        let number = {
            let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
            if current.tools.get() != tools.get() {
                current.number += 1;
                current.tools = tools;
                if let Some(outbox) = self.outbox.upgrade() {
                    let changed = Control::McpMessage {
                        server_name: sdk_server::SERVER,
                        message: sdk_server::LIST_CHANGED,
                    };
                    let id = format!("cielr-tools-{}", current.number);
                    let _ = outbox.send(wire::control(&id, &changed));
                }
            }
            current.number
        };
        async move {
            let listed = self.given.wait_for(|given| *given >= number);
            let _ = timeout(CLAUDE_CODE_ANSWER_WAIT, listed).await;
        }
    }
}

/// See the module's comment.
pub struct Process {
    child: Child,
    /// Lines for stdin. Dropping it closes stdin once they are written.
    outbox: mpsc::UnboundedSender<Vec<u8>>,
    output: mpsc::UnboundedReceiver<Output>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    pipes: [JoinHandle<()>; 2],
    pub model: String,
    /// The thinking level Claude Code was last told.
    effort: Option<String>,
    /// Claude Code was last told to have each call checked.
    checks: bool,
    /// The calls the user rejected, as the check was last told.
    rejected: Vec<String>,
    pub session: SessionFlags,
    /// Claude Code gives the model the system prompt of the thread's first request, and this
    /// one from the thread's next compaction on.
    pub prefix: Prefix,
    pub offering: Offering,
    /// The tokens `ResultLine::used_so_far` last gave. Claude Code goes on from the numbers of the
    /// session's earlier process when that exited by itself.
    pub used_so_far: Usage,
    /// The session lacks messages the log holds, and no prompt has brought them yet: all of
    /// them after `SessionFlags::New`, those after the line after `Fork`.
    pub behind: bool,
    /// The answers to `initialize` and `get_settings`, as one.
    pub about: Answer,
    /// The model's context window in tokens, once a turn ended.
    pub window: Option<u64>,
    /// `idle` found a turn of its own.
    busy: bool,
    /// `stop` saw it exit by itself, so its transcript is complete. Its exit code is 1 after a turn
    /// that was cancelled or refused.
    exited: bool,
    next_request: u32,
}

impl Drop for Process {
    fn drop(&mut self) {
        // The reader and the stderr task end with the pipes. A child that escaped the group and
        // holds a pipe open must not keep them.
        self.pipes.iter().for_each(JoinHandle::abort);
    }
}

impl Process {
    /// Starts Claude Code for a thread and waits until it answered `initialize`. Call it on the
    /// main thread (`proc::spawn`). Dropping the future kills the process.
    pub async fn start(spec: Spec) -> Result<Process, StartError> {
        let claude = ClaudeEnv::from_process();
        let command = command(&spec, &claude)?;
        let process = Process::launch(command, spec, &claude).await?;
        check(&process.about, &claude)?;
        Ok(process)
    }

    async fn launch(
        command: Command,
        spec: Spec,
        claude: &ClaudeEnv,
    ) -> Result<Process, StartError> {
        let mut child = proc::spawn(command).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound if !spec.cwd.is_dir() => StartError::Failed(unavailable(
                format!("The thread's folder {} is missing.", spec.cwd.display()),
            )),
            io::ErrorKind::NotFound => StartError::Refused(
                State::Unavailable,
                unavailable(format!(
                    "cielR found no Claude Code at `{}`. Install it, or set {CLAUDE_PATH_ENV}.",
                    executable(claude).to_string_lossy()
                )),
            ),
            kind => StartError::Failed(Failure {
                // An update writes the program, or the machine is out of processes or memory.
                retryable: matches!(
                    kind,
                    io::ErrorKind::ExecutableFileBusy
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::OutOfMemory
                ),
                ..unavailable(format!("Claude Code did not start: {error}."))
            }),
        })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let failure = Failure::internal("Claude Code started without its pipes");
            return Err(StartError::Failed(failure));
        };
        let (outbox, lines) = mpsc::unbounded_channel();
        tokio::spawn(write(stdin, lines));
        let (sender, output) = mpsc::unbounded_channel();
        let (given, listed) = watch::channel(0);
        let offering = Offering {
            own: spec.prefix.tools.clone().into(),
            current: Arc::new(Mutex::new(ToolList {
                number: 0,
                tools: spec.tools,
            })),
            given: listed,
            outbox: outbox.downgrade(),
        };
        let reader = tokio::spawn(read(
            stdout,
            sender,
            outbox.downgrade(),
            offering.current.clone(),
            given,
        ));
        let kept = Arc::new(Mutex::new(VecDeque::new()));
        let mut process = Process {
            child,
            outbox,
            output,
            stderr: kept.clone(),
            pipes: [reader, tokio::spawn(keep_end(stderr, kept))],
            model: spec.model,
            effort: spec.effort,
            checks: false,
            rejected: Vec::new(),
            behind: !matches!(spec.session, SessionFlags::Resume(_)),
            session: spec.session,
            prefix: spec.prefix,
            offering,
            used_so_far: spec.used_so_far,
            about: Answer::default(),
            window: None,
            busy: false,
            exited: false,
            next_request: 0,
        };
        let initialize = wire::Control::Initialize {
            sdk_mcp_servers: [sdk_server::SERVER],
            system_prompt: &process.prefix.system_prompt.clone(),
            hooks: Hooks::new(),
        };
        process.control(&initialize);
        process.control(&Control::GetSettings);
        match timeout(CLAUDE_CODE_START_TIMEOUT, process.initialized()).await {
            Ok(Ok(about)) => {
                supported(about.version.as_deref())?;
                process.about = about;
                Ok(process)
            }
            // One that is too old may not know a flag.
            Ok(Err(StartError::Failed(failure))) => {
                supported(version(claude).await.as_deref())?;
                Err(StartError::Failed(failure))
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(StartError::Failed(Failure {
                retryable: true,
                ..unavailable("Claude Code did not finish starting in time.".to_owned())
            })),
        }
    }

    /// Waits for the answers to `initialize` and to `get_settings`, which comes some 10 ms after
    /// it.
    async fn initialized(&mut self) -> Result<Answer, StartError> {
        let mut about: Option<Answer> = None;
        loop {
            match self.next().await {
                Output::Line(Line::ControlAnswer { error, answer, .. }) if about.is_some() => {
                    let settings = error.map_or(*answer, |_| Answer::default());
                    return Ok(Answer {
                        effective: settings.effective,
                        applied: settings.applied,
                        ..about.unwrap_or_default()
                    });
                }
                Output::Line(Line::ControlAnswer {
                    error: None,
                    answer,
                    ..
                }) => about = Some(*answer),
                Output::Line(Line::ControlAnswer {
                    error: Some(error), ..
                }) => {
                    return Err(StartError::Failed(unavailable(format!(
                        "Claude Code refused to start: {error}."
                    ))));
                }
                Output::Line(_) => {}
                Output::Exited | Output::TooLong => {
                    let reason = self.exit_reason().await;
                    return Err(if reason.contains("No conversation found") {
                        StartError::NoTranscript
                    } else if reason.contains("No message found") {
                        StartError::NoLine
                    } else {
                        StartError::Failed(Failure {
                            // A broken install ends like this at every start.
                            retryable: about.is_some(),
                            ..exited(&reason)
                        })
                    });
                }
            }
        }
    }

    /// Sends control requests and waits for their answers, in order. One that failed, or that
    /// took longer than `CLAUDE_CODE_ANSWER_WAIT`, has an empty answer.
    async fn ask<const N: usize>(&mut self, requests: [Control<'_>; N]) -> [Answer; N] {
        let ids = requests.map(|request| self.control(&request));
        let mut answers = ids.each_ref().map(|_| None);
        let _ = timeout(CLAUDE_CODE_ANSWER_WAIT, async {
            while answers.iter().any(Option::is_none) {
                match self.next().await {
                    Output::Line(Line::ControlAnswer {
                        request_id, answer, ..
                    }) => {
                        if let Some(index) = ids.iter().position(|id| *id == request_id) {
                            answers[index] = Some(*answer);
                        }
                    }
                    Output::Line(_) => {}
                    Output::Exited | Output::TooLong => return,
                }
            }
        })
        .await;
        answers.map(Option::unwrap_or_default)
    }

    /// The next line, or the end of the process. Cancel-safe.
    pub async fn next(&mut self) -> Output {
        self.output.recv().await.unwrap_or(Output::Exited)
    }

    /// Drops the lines that came while no turn ran, and says what the process did meanwhile.
    pub fn idle(&mut self) -> Idle {
        let mut state = match self.outbox.is_closed() {
            true => Idle::Exited,
            false => Idle::Ready,
        };
        while let Ok(output) = self.output.try_recv() {
            match output {
                Output::Line(line) => self.busy |= is_work(&line),
                Output::Exited | Output::TooLong => state = Idle::Exited,
            }
        }
        match self.busy {
            true => Idle::Busy,
            false => state,
        }
    }

    /// Kills Claude Code, whose end `next` then reports.
    pub fn kill(&mut self) {
        self.child.kill_group();
    }

    /// Queues a line for stdin.
    pub fn send(&self, line: Vec<u8>) {
        // It fails only once the process is gone, which `next` reports.
        let _ = self.outbox.send(line);
    }

    /// Sends a control request and returns its id.
    pub fn control(&mut self, request: &Control<'_>) -> String {
        self.next_request += 1;
        let id = format!("cielr-{}", self.next_request);
        self.send(wire::control(&id, request));
        id
    }

    /// Changes the thinking level from the next model request on, when it differs.
    pub fn set_effort(&mut self, effort: Option<&str>) {
        let Some(level) = effort.filter(|level| self.effort.as_deref() != Some(level)) else {
            return;
        };
        self.control(&Control::ApplyFlagSettings {
            settings: FlagSettings {
                effort_level: Some(level),
                ..FlagSettings::default()
            },
        });
        self.effort = Some(level.to_owned());
    }

    /// From the next model request on, has Claude Code's safety check judge each call, and tells
    /// it what the user `rejected`, or with `None` turns it off.
    pub fn set_checks(&mut self, rejected: Option<Vec<String>>) {
        if self.checks != rejected.is_some() {
            self.checks = rejected.is_some();
            self.control(&Control::SetPermissionMode {
                mode: if self.checks { "auto" } else { UNCHECKED_MODE },
            });
        }
        let Some(rejected) = rejected.filter(|rejected| *rejected != self.rejected) else {
            return;
        };
        let rules = rejected.iter().map(String::as_str);
        self.control(&Control::ApplyFlagSettings {
            settings: FlagSettings {
                auto_mode: Some(AutoMode {
                    soft_deny: std::iter::once("$defaults").chain(rules).collect(),
                }),
                ..FlagSettings::default()
            },
        });
        self.rejected = rejected;
    }

    /// Closes stdin, waits for Claude Code to exit, and ends its group, at once after the exit or
    /// when none came in time. `idle` then says whether it did something to the end.
    pub async fn stop(&mut self) {
        // Replacing the sender drops the only strong one.
        self.outbox = mpsc::unbounded_channel().0;
        let _ = timeout(CLAUDE_CODE_EXIT_WAIT, self.child.exited()).await;
        let status = self.end_group().await;
        let rest = async {
            while let Output::Line(line) = self.output.recv().await.unwrap_or(Output::Exited) {
                self.busy |= is_work(&line);
            }
        };
        let read = timeout(CLAUDE_CODE_EXIT_WAIT, rest).await;
        self.exited = read.is_ok() && status.is_ok_and(|status| status.code().is_some());
    }

    /// Kills what is left of the group and reaps Claude Code. It can leave a command of its own
    /// behind, such as the `rg` that lists the thread's folder.
    async fn end_group(&mut self) -> io::Result<ExitStatus> {
        self.child.kill_group();
        self.child.wait().await
    }

    /// Whether `stop` saw it exit by itself after its last turn.
    pub fn ended_well(&mut self) -> bool {
        self.exited && self.idle() != Idle::Busy
    }

    /// The failure of a process that exited by itself.
    pub async fn exit_failure(&mut self) -> Failure {
        let reason = self.exit_reason().await;
        exited(&reason)
    }

    /// The end of stderr once the process has exited.
    async fn exit_reason(&mut self) -> String {
        let _ = timeout(CLAUDE_CODE_EXIT_WAIT, async {
            let _ = self.child.exited().await;
            let _ = self.end_group().await;
            let _ = (&mut self.pipes[1]).await;
        })
        .await;
        let kept = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes: Vec<u8> = kept.iter().copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }
}

/// What Claude Code says about itself, its sign-in and its models.
pub struct Report {
    pub about: Answer,
    /// The plan's usage. `None` when Claude Code could not read it.
    pub rate_limits: Option<Box<RawValue>>,
    /// The thinking level Claude Code uses when it gets none.
    pub default_effort: Option<String>,
}

/// Starts a Claude Code without a thread in the folder `cwd`, asks it, and stops it. It makes
/// no model request and writes no transcript.
pub async fn report(claude: &ClaudeEnv, cwd: &Path) -> Result<Report, StartError> {
    let mut command = base(claude)?;
    command
        .args(["--tools", "", "--no-session-persistence"])
        // Without it Claude Code does not read the plan's usage.
        .env_remove("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
        .current_dir(cwd);
    let nothing = Spec {
        model: String::new(),
        effort: None,
        cwd: cwd.to_owned(),
        session: SessionFlags::New(String::new()),
        prefix: Prefix {
            system_prompt: String::new(),
            tools: sdk_server::tool_list([]),
            own_tools: false,
            cwd: None,
            replaces: false,
            not_loaded: Vec::new(),
        },
        tools: sdk_server::tool_list([]),
        transcript: false,
        used_so_far: Usage::default(),
    };
    let mut process = Process::launch(command, nothing, claude).await?;
    check(&process.about, claude)?;
    let usage = Control::GetUsage {
        skip_behaviors: true,
    };
    let [usage] = process.ask([usage]).await;
    let about = mem::take(&mut process.about);
    process.stop().await;
    Ok(Report {
        rate_limits: usage.rate_limits,
        default_effort: about.applied.effort.clone(),
        about,
    })
}

/// What `claude --version` prints, such as `2.1.322 (Claude Code)`.
async fn version(claude: &ClaudeEnv) -> Option<String> {
    let mut command = Command::new(executable(claude));
    environment(&mut command, claude);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = proc::spawn(command).ok()?;
    let mut stdout = child.stdout.take()?.take(1024);
    let mut text = String::new();
    timeout(CLAUDE_CODE_EXIT_WAIT, stdout.read_to_string(&mut text))
        .await
        .ok()?
        .ok()?;
    Some(text)
}

/// The numbers at the start of a version text.
pub fn numbers(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split([' ', '-']).next()?.trim().splitn(3, '.');
    let mut next = || parts.next()?.parse().ok();
    Some([next()?, next()?, next()?])
}

/// Refuses a version that is too old. An unknown one passes.
fn supported(version: Option<&str>) -> Result<(), StartError> {
    let Some(found) = version.and_then(numbers).filter(|found| *found < OLDEST) else {
        return Ok(());
    };
    let text = |version: [u32; 3]| version.map(|number| number.to_string()).join(".");
    let message = format!(
        "Claude Code {} is too old. cielR needs {} or newer. Run `claude update`.",
        text(found),
        text(OLDEST)
    );
    Err(StartError::Refused(
        State::Unavailable,
        unavailable(message),
    ))
}

/// Whether a line belongs to a turn.
fn is_work(line: &Line) -> bool {
    matches!(
        line,
        Line::Call { .. } | Line::Hook { .. } | Line::Assistant(_) | Line::Stream(_)
    )
}

/// The failure of a Claude Code whose settings still decide where a request goes or who pays for
/// it. Those of the machine's administrator win over the ones cielR gives. `None` for `settings`
/// when Claude Code did not say them.
fn redirected(settings: Option<&EffectiveSettings>) -> Option<Failure> {
    let Some(settings) = settings else {
        let message = "Claude Code did not say which settings it runs with, so it may not run.";
        return Some(unavailable(message.to_owned()));
    };
    let given = |name: &&str| match settings.env.get(*name) {
        None | Some(serde_json::Value::Null) => false,
        #[cfg(test)]
        Some(serde_json::Value::String(value))
            if std::env::var(crate::identity::TEST_ANTHROPIC_URL_ENV).as_ref() == Ok(value) =>
        {
            false
        }
        Some(value) => value != "",
    };
    let mut names: Vec<&str> = provider_env().filter(given).collect();
    let profiles = settings.env.get(PROFILES_ENV.0);
    names.extend(
        profiles
            .filter(|folder| **folder != PROFILES_ENV.1)
            .map(|_| PROFILES_ENV.0),
    );
    (!names.is_empty()).then(|| {
        unavailable(format!(
            "The Claude Code settings an administrator put on this machine set {}, which would move this subscription's requests elsewhere.",
            names.join(", ")
        ))
    })
}

/// Refuses a sign-in that is not a Claude subscription's, whose requests cost API money.
fn check(about: &Answer, claude: &ClaudeEnv) -> Result<(), StartError> {
    let unknown = Account::default();
    let account = about.account.as_ref().unwrap_or(&unknown);
    if let Some(source) = &account.api_key_source {
        let failure = api_key_failure(Some(source), claude);
        return Err(StartError::Refused(State::Unavailable, failure));
    }
    if let Some(failure) = redirected(about.effective.as_ref()) {
        return Err(StartError::Refused(State::Unavailable, failure));
    }
    match (account.api_provider.as_deref(), &account.subscription_type) {
        (Some("firstParty"), Some(_)) => Ok(()),
        (Some("firstParty"), None) => Err(StartError::Refused(
            State::SignedOut,
            signed_out(format!(
                "Claude Code is not signed in with a Claude subscription. Run `{}`.",
                terminal_command("login", claude)
            )),
        )),
        (provider, _) => Err(StartError::Refused(
            State::Unavailable,
            unavailable(format!(
                "Claude Code would send its requests to {} and not to your Claude subscription. Remove that setting from Claude Code's configuration.",
                provider.unwrap_or("an unknown provider"),
            )),
        )),
    }
}

/// The failure of a Claude Code that has an API key. It uses one also next to a subscription's
/// sign-in, as soon as that is gone. `source` is where the key comes from, `None` when Claude Code
/// did not say.
pub fn api_key_failure(source: Option<&str>, claude: &ClaudeEnv) -> Failure {
    signed_out(match source {
        Some(CONSOLE_KEY) => format!(
            "Claude Code has an API key from a Console login, whose use Anthropic bills on top of your subscription. Run `{}`, then `{}`.",
            terminal_command("logout", claude),
            terminal_command("login", claude)
        ),
        Some(source) => format!(
            "Claude Code has an API key from {source}, whose use Anthropic bills on top of your subscription. Remove it from Claude Code's settings."
        ),
        None => "Claude Code did not say whether it uses an API key, so it may not run.".to_owned(),
    })
}

/// The command that does `action`, `login` or `logout`, on this Claude Code, for the user's
/// terminal, which lacks the variables that name another program or config folder.
fn terminal_command(action: &str, claude: &ClaudeEnv) -> String {
    let named = [
        (CLAUDE_PATH_ENV, &claude.claude_path),
        (CLAUDE_CONFIG_DIR_ENV, &claude.config_dir),
    ];
    let set = named.into_iter().filter_map(|(name, value)| {
        let value = value.as_ref()?;
        Some(match cfg!(windows) {
            true => format!("$env:{name}='{}'; ", value.replace('\'', "''")),
            false => format!("{name}='{}' ", value.replace('\'', r"'\''")),
        })
    });
    set.chain([format!("{NAME} {action} claude")]).collect()
}

fn signed_out(message: String) -> Failure {
    Failure {
        class: ErrorClass::Auth,
        message,
        retryable: false,
        reset_at: None,
    }
}

/// The failure of a Claude Code that does not work until the user changes something.
fn unavailable(message: String) -> Failure {
    Failure {
        class: ErrorClass::ClaudeUnavailable,
        message,
        retryable: false,
        reset_at: None,
    }
}

/// The failure of an exit whose stderr ended in `reason`.
fn exited(reason: &str) -> Failure {
    let message = match reason.lines().next_back() {
        Some(line) => format!("Claude Code exited: {}.", line.trim_end_matches('.')),
        None => "Claude Code exited.".to_owned(),
    };
    Failure {
        retryable: true,
        ..unavailable(message)
    }
}

/// The `claude` to run: `CIELR_CLAUDE_PATH`, else the one on `PATH`.
fn executable(claude: &ClaudeEnv) -> OsString {
    let named = claude.claude_path.as_ref();
    let named = named.map_or("claude".into(), OsString::from);
    #[cfg(windows)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(found) = on_windows(Path::new(&named), &path) {
            return found.into();
        }
    }
    named
}

/// The program Windows would run for `named`, which it looks up in `path` when it has no
/// folder. An npm install puts a `claude.cmd` there. This finds the program that script starts,
/// so no shell reads the arguments.
#[cfg(any(windows, test))]
fn on_windows(named: &Path, path: &OsStr) -> Option<PathBuf> {
    let folders = match named.parent() {
        Some(folder) if folder != Path::new("") => vec![folder.to_owned()],
        _ => std::env::split_paths(path).collect(),
    };
    let name = named.file_name()?;
    let extensions: &[&str] = match named.extension() {
        Some(_) => &[""],
        None => &[".exe", ".cmd"],
    };
    let files = folders.iter().flat_map(|folder| {
        extensions.iter().map(|extension| {
            let mut file = name.to_owned();
            file.push(extension);
            folder.join(file)
        })
    });
    let file = files.into_iter().find(|file| file.is_file())?;
    match file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd"))
    {
        true => behind_script(&file),
        false => Some(file),
    }
}

/// The `.exe` a `.cmd` of npm or pnpm starts, which it names from its own folder:
/// `"%dp0%\node_modules\@anthropic-ai\claude-code\bin\claude.exe" %*`.
#[cfg(any(windows, test))]
fn behind_script(script: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(script).ok()?;
    let named = text.split('"').rev().find_map(|part| {
        let rest = part.strip_prefix("%dp0%").or(part.strip_prefix("%~dp0"))?;
        rest.to_ascii_lowercase().ends_with(".exe").then_some(rest)
    })?;
    let mut program = script.parent()?.to_owned();
    program.extend(named.split('\\').filter(|part| !part.is_empty()));
    program.is_file().then_some(program)
}

/// What `--settings` gives Claude Code, over the user's own configuration.
fn settings() -> String {
    #[allow(unused_mut)]
    let mut env: HashMap<&str, String> = provider_env().map(|name| (name, String::new())).collect();
    env.insert(PROFILES_ENV.0, PROFILES_ENV.1.to_owned());
    env.extend(COMPACTION_ENV.map(|name| (name, String::new())));
    // Its default compacts at 967,000 tokens on a 1,000,000 token window.
    let window = COMPACTION_CEILING_TOKENS + CLAUDE_COMPACTION_RESERVE_TOKENS;
    env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW", window.to_string());
    #[cfg(test)]
    if let Ok(url) = std::env::var(crate::identity::TEST_ANTHROPIC_URL_ENV) {
        env.insert("ANTHROPIC_BASE_URL", url);
    }
    let settings = serde_json::json!({
        "env": env,
        // Claude Code reads each file a prompt names as `@path` into the message by itself.
        "permissions": {"deny": ["Read"]},
        // Other sessions of the user could start turns here that no client asked for.
        "crossSessionInbound": "refuse",
        // `~/.claude.json` can hold an older setting that turns compaction off.
        "autoCompactEnabled": true,
    });
    settings.to_string()
}

/// `claude` as every start of it begins, with its environment and pipes.
fn base(claude: &ClaudeEnv) -> Result<Command, StartError> {
    if let Some(failure) = conflicting_env() {
        return Err(StartError::Refused(State::Unavailable, failure));
    }
    let mut command = Command::new(executable(claude));
    environment(&mut command, claude);
    command
        .arg("-p")
        .args(["--input-format", "stream-json"])
        .args(["--output-format", "stream-json"])
        .arg("--verbose")
        .args(["--setting-sources", ""])
        .args(["--settings", &settings()])
        .arg("--strict-mcp-config")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// The command line of `spec`.
fn command(spec: &Spec, claude: &ClaudeEnv) -> Result<Command, StartError> {
    let mut command = base(claude)?;
    command.args(["--model", &spec.model]);
    if let Some(effort) = &spec.effort {
        command.args(["--effort", effort]);
    }
    let servers = serde_json::json!({"mcpServers": {
        sdk_server::SERVER: {"type": "sdk", "name": sdk_server::SERVER},
    }});
    let own_tools = match spec.prefix.own_tools {
        true => BUILT_IN_TOOLS,
        false => "",
    };
    // Off, Claude Code sends the prompt of `initialize` also when the session holds another one.
    let snapshot = match spec.prefix.replaces {
        true => "off",
        false => "on",
    };
    command
        .arg("--include-partial-messages")
        .arg("--replay-user-messages")
        .args(["--tools", own_tools])
        .args(["--system-prompt-snapshot", snapshot])
        .args(["--mcp-config", &servers.to_string()])
        .args(["--permission-mode", UNCHECKED_MODE])
        .args(["--allowedTools", FREE_TOOLS])
        .current_dir(&spec.cwd);
    if !spec.prefix.own_tools {
        // Nothing is deferred then, and it would add a tool of its own to the request.
        command.env("ENABLE_TOOL_SEARCH", "false");
    }
    if !spec.transcript {
        command.arg("--no-session-persistence");
    }
    match &spec.session {
        SessionFlags::New(id) => command.args(["--session-id", id]),
        SessionFlags::Resume(id) => command.args(["--resume", id]),
        SessionFlags::Fork { id, from } => command
            .args(["--resume", &from.session, "--resume-session-at", &from.line])
            .args(["--fork-session", "--session-id", id]),
    };
    Ok(command)
}

/// Why this Claude Code is too old, if it is, before `claude auth` runs: an old one may not know the
/// command. Blocks.
pub fn too_old(claude: &ClaudeEnv) -> Option<String> {
    let mut command = Command::new(executable(claude));
    environment(&mut command, claude);
    command.arg("--version").stdin(Stdio::null());
    let printed = command.into_std().output().ok()?;
    match supported(Some(&String::from_utf8_lossy(&printed.stdout))) {
        Err(StartError::Refused(_, failure)) => Some(failure.message),
        _ => None,
    }
}

/// The command of Claude Code's own `claude auth <action>`, for a terminal.
pub fn auth_command(action: &str, claude: &ClaudeEnv) -> std::process::Command {
    let mut command = Command::new(executable(claude));
    environment(&mut command, claude);
    command.args(["auth", action]);
    command.into_std()
}

/// The failure when this process has one of `CONFLICTING_ENV`.
fn conflicting_env() -> Option<Failure> {
    let set = |name: &&str| {
        std::env::var_os(name).is_some_and(|value| {
            let value = value.to_string_lossy().to_ascii_lowercase();
            let off = name.starts_with("CLAUDE_CODE_USE_")
                && ["0", "false", "no", "off"].contains(&value.as_str());
            !value.is_empty() && !off
        })
    };
    let conflicts: Vec<&str> = CONFLICTING_ENV.into_iter().filter(set).collect();
    (!conflicts.is_empty()).then(|| {
        unavailable(format!(
            "The environment sets {}, which would move this subscription's requests elsewhere. Unset it.",
            conflicts.join(", ")
        ))
    })
}

/// Gives Claude Code the variables of `PASSED_ENV` and the ones cielR sets.
fn environment(command: &mut Command, claude: &ClaudeEnv) {
    command.env_clear();
    for name in PASSED_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(dir) = &claude.config_dir {
        command.env("CLAUDE_CONFIG_DIR", dir);
    }
    command
        .env(PROFILES_ENV.0, PROFILES_ENV.1)
        // Tools without the always-load mark are deferred.
        .env("ENABLE_TOOL_SEARCH", "true")
        // Keeps the user's Claude Code memory file out.
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_TELEMETRY", "1")
        .env("DISABLE_ERROR_REPORTING", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        // A day: a call stays open while a command runs or an approval waits.
        .env("MCP_TOOL_TIMEOUT", "86400000")
        .env(
            "MAX_MCP_OUTPUT_TOKENS",
            CLAUDE_TOOL_RESULT_MAX_CHARS.to_string(),
        )
        // Labels the thread as cielR's. Ciel's session importer skips labelled threads.
        .env("CLAUDE_CODE_ENTRYPOINT", "cielr");
    #[cfg(test)]
    if std::env::var_os(crate::identity::TEST_ANTHROPIC_URL_ENV).is_some() {
        command
            // Nothing but the fake server can be reached.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1")
            .env("CLAUDE_CODE_MAX_RETRIES", "0");
    }
}

/// Writes the queued lines to stdin, and closes it when the last sender is gone.
async fn write(mut stdin: proc::Stdin, mut lines: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = lines.recv().await {
        if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
    }
}

/// Reads stdout to its end. Answers what needs no turn, and hands on the rest.
async fn read(
    stdout: proc::Stdout,
    output: mpsc::UnboundedSender<Output>,
    outbox: mpsc::WeakUnboundedSender<Vec<u8>>,
    tools: Arc<Mutex<ToolList>>,
    given: watch::Sender<u64>,
) {
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        // Gives back the memory of a line that echoed images.
        line.shrink_to(64 * 1024);
        let limit = CLAUDE_CODE_LINE_MAX_BYTES as u64;
        let end = match (&mut stdout).take(limit).read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => Some(Output::Exited),
            Ok(_) if line.len() as u64 == limit && !line.ends_with(b"\n") => Some(Output::TooLong),
            Ok(_) => None,
        };
        if let Some(end) = end {
            let _ = output.send(end);
            return;
        }
        let mut listed = None;
        let answer = match wire::read(&line) {
            Line::Other => continue,
            Line::Mcp {
                request_id,
                message,
            } => {
                let tools = tools.lock().unwrap_or_else(PoisonError::into_inner);
                match message.asks(&tools.tools) {
                    Asked::Answer(reply) => wire::mcp_answer(&request_id, &reply),
                    Asked::Tools(reply) => {
                        listed = Some(tools.number);
                        wire::mcp_answer(&request_id, &reply)
                    }
                    Asked::Cancelled { rpc_id, answer } => {
                        let _ = output.send(Output::Line(Line::CallCancelled { rpc_id }));
                        wire::mcp_answer(&request_id, &answer)
                    }
                    Asked::Unreadable => wire::failed_answer(&request_id, UNREADABLE),
                    Asked::Call(call) => {
                        let _ = output.send(Output::Line(Line::Call { request_id, call }));
                        continue;
                    }
                }
            }
            // cielR decides about these when the call itself comes.
            Line::Hook { request_id, call } if call.name.starts_with(TOOL_PREFIX) => {
                wire::hook_answer(&request_id, None)
            }
            Line::UnknownRequest { request_id } => wire::empty_answer(&request_id),
            Line::UnreadableRequest { request_id } => wire::failed_answer(&request_id, UNREADABLE),
            line => {
                if output.send(Output::Line(line)).is_err() {
                    return;
                }
                continue;
            }
        };
        if let Some(outbox) = outbox.upgrade() {
            let _ = outbox.send(answer);
        }
        if let Some(number) = listed {
            given.send_replace(number);
        }
    }
}

/// Drains stderr, so Claude Code never blocks on it, and keeps its end.
async fn keep_end(mut stderr: proc::Stderr, kept: Arc<Mutex<VecDeque<u8>>>) {
    let mut buffer = [0; 1024];
    while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.extend(&buffer[..read]);
        let excess = kept.len().saturating_sub(CLAUDE_CODE_STDERR_MAX_BYTES);
        kept.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_runs_the_program_behind_an_npm_script() {
        let scratch = std::env::temp_dir().join(format!("cielr-npm-{}", std::process::id()));
        let bin = scratch.join("node_modules/@anthropic-ai/claude-code/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("claude.exe"), "").unwrap();
        // The script npm 11 writes.
        let script = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\"   %*\r\n";
        std::fs::write(scratch.join("claude.cmd"), script).unwrap();
        let found = [
            on_windows(Path::new("claude"), scratch.as_os_str()),
            on_windows(&scratch.join("claude.cmd"), OsStr::new("")),
        ];
        std::fs::remove_dir_all(&scratch).unwrap();
        assert_eq!(
            found,
            [Some(bin.join("claude.exe")), Some(bin.join("claude.exe"))]
        );
    }
}
