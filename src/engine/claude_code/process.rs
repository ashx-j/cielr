//! One Claude Code process: its command line and environment ("Spawn" in
//! `reference/claude-route.md`), its pipes, and its end.
//!
//! Tasks move the pipes, so neither side ever waits for the other to read. The reader task
//! answers the MCP messages that need no turn (`initialize`, `tools/list`), so a process
//! started ahead of its prompt is ready when the prompt comes. It hands every other line to
//! `Process::next`.
//!
//! Dropping a `Process` kills its process group.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::value::RawValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::wire::{self, Control, FlagSettings, Line};
use crate::acp::ErrorClass;
use crate::engine::Failure;
use crate::identity::CLAUDE_PATH_ENV;
use crate::limits::{
    CLAUDE_CODE_EXIT_WAIT, CLAUDE_CODE_LINE_MAX_BYTES, CLAUDE_CODE_START_TIMEOUT,
    CLAUDE_CODE_STDERR_MAX_BYTES, CLAUDE_TOOL_RESULT_MAX_CHARS,
};
use crate::mcp::sdk_server::{self, Asked};
use crate::proc::{self, Child};
use crate::status::ClaudeEnv;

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

/// Claude Code's own tools the thread keeps: its tool search, and web search and fetch.
const BUILT_IN_TOOLS: &str = "ToolSearch,WebSearch,WebFetch";

/// Which Claude Code session a process runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionFlags {
    /// `--session-id`: a session with this new id.
    New(String),
    /// `--resume`: the session with this id.
    Resume(String),
}

impl SessionFlags {
    pub fn id(&self) -> &str {
        match self {
            SessionFlags::New(id) | SessionFlags::Resume(id) => id,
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
    pub system_prompt: String,
    /// The `tools/list` result (`sdk_server::tool_list`).
    pub tools: Box<RawValue>,
}

/// Why a process did not start.
#[derive(Debug)]
pub enum StartError {
    /// Claude Code has no transcript for the id of `SessionFlags::Resume`.
    NoTranscript,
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
    pub session: SessionFlags,
    /// Claude Code has taken no prompt into the session yet.
    pub empty: bool,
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
    /// Starts Claude Code and waits until it answered `initialize`. Call it on the main thread
    /// (`proc::spawn`). Dropping the future kills the process.
    pub async fn start(spec: Spec) -> Result<Process, StartError> {
        let command = command(&spec).map_err(StartError::Failed)?;
        let mut child = proc::spawn(command).map_err(|error| {
            StartError::Failed(unavailable(match error.kind() {
                io::ErrorKind::NotFound if !spec.cwd.is_dir() => {
                    format!("The thread's folder {} is missing.", spec.cwd.display())
                }
                io::ErrorKind::NotFound => format!(
                    "cielR found no Claude Code at `{}`. Install it, or set {CLAUDE_PATH_ENV}.",
                    executable().to_string_lossy()
                ),
                _ => format!("Claude Code did not start: {error}."),
            }))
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
        let reader = tokio::spawn(read(stdout, sender, outbox.downgrade(), spec.tools));
        let kept = Arc::new(Mutex::new(VecDeque::new()));
        let mut process = Process {
            child,
            outbox,
            output,
            stderr: kept.clone(),
            pipes: [reader, tokio::spawn(keep_end(stderr, kept))],
            model: spec.model,
            effort: spec.effort,
            empty: matches!(spec.session, SessionFlags::New(_)),
            session: spec.session,
            next_request: 0,
        };
        process.control(&Control::Initialize {
            sdk_mcp_servers: [sdk_server::SERVER],
            system_prompt: &spec.system_prompt,
        });
        match timeout(CLAUDE_CODE_START_TIMEOUT, process.initialized()).await {
            Ok(Ok(())) => Ok(process),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(StartError::Failed(unavailable(
                "Claude Code did not finish starting in time.".to_owned(),
            ))),
        }
    }

    /// Waits for the answer to `initialize`, the first control request.
    async fn initialized(&mut self) -> Result<(), StartError> {
        loop {
            match self.next().await {
                Output::Line(Line::ControlAnswer { error: None }) => return Ok(()),
                Output::Line(Line::ControlAnswer { error: Some(error) }) => {
                    return Err(StartError::Failed(unavailable(format!(
                        "Claude Code refused to start: {error}."
                    ))));
                }
                Output::Line(_) => {}
                Output::Exited | Output::TooLong => {
                    let reason = self.exit_reason().await;
                    if matches!(self.session, SessionFlags::Resume(_))
                        && reason.contains("No conversation found")
                    {
                        return Err(StartError::NoTranscript);
                    }
                    return Err(StartError::Failed(exited(&reason)));
                }
            }
        }
    }

    /// The next line, or the end of the process. Cancel-safe.
    pub async fn next(&mut self) -> Output {
        self.output.recv().await.unwrap_or(Output::Exited)
    }

    /// Drops the lines that came while no turn ran, and returns whether the process still runs.
    pub fn drain(&mut self) -> bool {
        loop {
            match self.output.try_recv() {
                Ok(Output::Line(_)) => {}
                Ok(Output::Exited | Output::TooLong)
                | Err(mpsc::error::TryRecvError::Disconnected) => return false,
                Err(mpsc::error::TryRecvError::Empty) => return true,
            }
        }
    }

    /// Queues a line for stdin.
    pub fn send(&self, line: Vec<u8>) {
        // It fails only once the process is gone, which `next` reports.
        let _ = self.outbox.send(line);
    }

    pub fn control(&mut self, request: &Control<'_>) {
        self.next_request += 1;
        let id = format!("cielr-{}", self.next_request);
        self.send(wire::control(&id, request));
    }

    /// Changes the thinking level from the next model request on, when it differs.
    pub fn set_effort(&mut self, effort: Option<&str>) {
        let Some(level) = effort.filter(|level| self.effort.as_deref() != Some(level)) else {
            return;
        };
        self.control(&Control::ApplyFlagSettings {
            settings: FlagSettings {
                effort_level: level,
            },
        });
        self.effort = Some(level.to_owned());
    }

    /// Closes stdin, waits for Claude Code to exit, and kills its group when it does not in
    /// time.
    pub async fn stop(mut self) {
        // Replacing the sender drops the only strong one.
        self.outbox = mpsc::unbounded_channel().0;
        if timeout(CLAUDE_CODE_EXIT_WAIT, self.child.wait())
            .await
            .is_err()
        {
            self.child.kill_group();
            let _ = self.child.wait().await;
        }
    }

    /// The failure of a process that exited by itself.
    pub async fn exit_failure(&mut self) -> Failure {
        let reason = self.exit_reason().await;
        exited(&reason)
    }

    /// The end of stderr once the process has exited.
    async fn exit_reason(&mut self) -> String {
        let _ = timeout(CLAUDE_CODE_EXIT_WAIT, async {
            let _ = self.child.wait().await;
            let _ = (&mut self.pipes[1]).await;
        })
        .await;
        let kept = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes: Vec<u8> = kept.iter().copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }
}

fn unavailable(message: String) -> Failure {
    Failure {
        class: ErrorClass::ClaudeUnavailable,
        message,
        retryable: true,
        reset_at: None,
    }
}

/// The failure of an exit whose stderr ended in `reason`.
fn exited(reason: &str) -> Failure {
    unavailable(match reason.lines().next_back() {
        Some(line) => format!("Claude Code exited: {}.", line.trim_end_matches('.')),
        None => "Claude Code exited.".to_owned(),
    })
}

/// The `claude` to run: `CIELR_CLAUDE_PATH`, else the one on `PATH`.
fn executable() -> OsString {
    let path = ClaudeEnv::from_process().claude_path;
    path.map_or("claude".into(), OsString::from)
}

/// The command line of `spec`, with the environment Claude Code gets.
fn command(spec: &Spec) -> Result<Command, Failure> {
    let mut command = Command::new(executable());
    command.arg("-p").args(["--model", &spec.model]);
    if let Some(effort) = &spec.effort {
        command.args(["--effort", effort]);
    }
    let servers = serde_json::json!({"mcpServers": {
        sdk_server::SERVER: {"type": "sdk", "name": sdk_server::SERVER},
    }});
    command
        .args(["--input-format", "stream-json"])
        .args(["--output-format", "stream-json"])
        .args(["--verbose", "--include-partial-messages"])
        .arg("--replay-user-messages")
        .args(["--tools", BUILT_IN_TOOLS])
        .args(["--setting-sources", ""])
        .args(["--strict-mcp-config", "--mcp-config", &servers.to_string()])
        .args(["--permission-mode", "dontAsk"])
        .arg("--allowedTools")
        .arg(format!("mcp__{},{BUILT_IN_TOOLS}", sdk_server::SERVER));
    match &spec.session {
        SessionFlags::New(id) => command.args(["--session-id", id]),
        SessionFlags::Resume(id) => command.args(["--resume", id]),
    };
    environment(&mut command)?;
    command
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// Gives Claude Code the variables of `PASSED_ENV` and the ones cielR sets. Fails when this
/// process has one of `CONFLICTING_ENV`.
fn environment(command: &mut Command) -> Result<(), Failure> {
    let set = |name: &&str| {
        std::env::var_os(name).is_some_and(|value| {
            let value = value.to_string_lossy().to_ascii_lowercase();
            let off = name.starts_with("CLAUDE_CODE_USE_")
                && ["0", "false", "no", "off"].contains(&value.as_str());
            !value.is_empty() && !off
        })
    };
    let conflicts: Vec<&str> = CONFLICTING_ENV.into_iter().filter(set).collect();
    if !conflicts.is_empty() {
        return Err(unavailable(format!(
            "The environment sets {}, which would move this subscription's requests elsewhere. Unset it.",
            conflicts.join(", ")
        )));
    }
    command.env_clear();
    for name in PASSED_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(dir) = ClaudeEnv::from_process().config_dir {
        command.env("CLAUDE_CONFIG_DIR", dir);
    }
    command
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
    if let Some(url) = std::env::var_os(crate::identity::TEST_ANTHROPIC_URL_ENV) {
        command
            .env("ANTHROPIC_BASE_URL", url)
            // Nothing but the fake server can be reached.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1")
            .env("CLAUDE_CODE_MAX_RETRIES", "0");
    }
    Ok(())
}

/// Writes the queued lines to stdin, and closes it when the last sender is gone.
async fn write(mut stdin: ChildStdin, mut lines: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = lines.recv().await {
        if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
    }
}

/// Reads stdout to its end. Answers what needs no turn, and hands on the rest.
async fn read(
    stdout: ChildStdout,
    output: mpsc::UnboundedSender<Output>,
    outbox: mpsc::WeakUnboundedSender<Vec<u8>>,
    tools: Box<RawValue>,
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
        let answer = match wire::read(&line) {
            Line::Other => continue,
            Line::Mcp {
                request_id,
                message,
            } => match message.asks(&tools) {
                Asked::Answer(reply) => wire::mcp_answer(&request_id, &reply),
                Asked::Cancelled { rpc_id, answer } => {
                    let _ = output.send(Output::Line(Line::CallCancelled { rpc_id }));
                    wire::mcp_answer(&request_id, &answer)
                }
                Asked::Call(call) => {
                    let _ = output.send(Output::Line(Line::Call { request_id, call }));
                    continue;
                }
            },
            Line::UnknownRequest { request_id } => wire::empty_answer(&request_id),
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
    }
}

/// Drains stderr, so Claude Code never blocks on it, and keeps its end.
async fn keep_end(mut stderr: ChildStderr, kept: Arc<Mutex<VecDeque<u8>>>) {
    let mut buffer = [0; 1024];
    while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.extend(&buffer[..read]);
        let excess = kept.len().saturating_sub(CLAUDE_CODE_STDERR_MAX_BYTES);
        kept.drain(..excess);
    }
}
