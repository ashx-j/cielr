//! A stdio MCP server: a child that reads and writes one JSON-RPC message per line.
//!
//! One task per child (`serve`) owns it and its pipes, so a server that reads nothing, writes
//! without end or dies never holds up anything but its own requests. The task ends, and stops
//! the child with everything it started, when:
//!
//! - its `Stdio` lets go of it (`stop`, or a drop),
//! - the child exits or closes its stdout,
//! - a line, what the child wrote since its last answer, or what it has not read yet, grows
//!   past `MCP_ANSWER_MAX_BYTES`.
//!
//! Lines that are no JSON-RPC are skipped: servers print logs there. The child's stderr goes
//! nowhere, since it may hold what the entry's variables do.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio as Pipe;
use std::rc::Rc;
use std::task::{Poll, ready};

use bytes::Bytes;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

use super::blocking;
use super::client::{Failure, Incoming, Kind, RpcError, answer_to_server, cancelled, incoming};
use super::secrets::Secrets;
use crate::http::file_url;
use crate::limits::{MCP_ANSWER_MAX_BYTES, MCP_STOP_WAIT};
use crate::proc;

/// Messages that wait for the task to take them.
const QUEUE: usize = 16;

/// What `read` takes from a child at once.
const READ_BYTES: usize = 16 * 1024;

/// How a stdio server is started. Its variables come on top of cielR's own (`is_withheld`).
pub struct ServerCommand {
    /// An absolute path, or a bare name to look up on `PATH`.
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The folder it starts in.
    pub cwd: PathBuf,
    /// The thread's folder, which it gets when it asks for its roots.
    pub project: PathBuf,
}

/// The folders of the `PATH` in `env`, or else of cielR's own. An empty or relative one means
/// another folder in each project, so it is left out. On Unix the system's folders stand in for
/// a `PATH` with none left, since a shell takes an empty one for the folder it starts in.
fn path(env: &[(String, String)]) -> Vec<PathBuf> {
    let is_path = |name: &str| match cfg!(windows) {
        true => name.eq_ignore_ascii_case("PATH"),
        false => name == "PATH",
    };
    let set = env.iter().rfind(|(name, _)| is_path(name));
    let path = match set {
        Some((_, path)) => path.into(),
        None => std::env::var_os("PATH").unwrap_or_default(),
    };
    let mut folders: Vec<PathBuf> = (std::env::split_paths(&path))
        .filter(|folder| folder.is_absolute())
        .collect();
    if cfg!(unix) && folders.is_empty() {
        folders.extend(["/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    }
    folders
}

/// The program `name` in the first of `folders` that has it. Left to the system, the lookup would
/// also try the folder the server starts in, or cielR's. Blocks on the file system.
fn look_up(name: &Path, folders: &[PathBuf]) -> Option<PathBuf> {
    folders.iter().find_map(|folder| {
        let file = folder.join(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let runs =
                |file: std::fs::Metadata| file.is_file() && file.permissions().mode() & 0o111 != 0;
            file.metadata().is_ok_and(runs).then_some(file)
        }
        #[cfg(windows)]
        {
            let mut with_exe = file.clone().into_os_string();
            with_exe.push(".exe");
            let named = name.extension().is_some().then_some(file);
            // Not `is_file`, which fails for the aliases of apps from the Microsoft Store.
            (named.into_iter().chain([with_exe.into()]))
                .find(|file| file.symlink_metadata().is_ok_and(|file| !file.is_dir()))
        }
    })
}

/// Whether an MCP server never gets cielR's variable `name`: provider keys and sign-in tokens,
/// and what Ciel gave cielR to reach its own thread.
pub fn is_withheld(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    proc::secret_env().any(|secret| secret == name)
        || name == "CIEL_THREAD_ID"
        || name.starts_with("T3_ACP_MCP_")
}

type Answer = Result<Box<RawValue>, RpcError>;

struct Outgoing {
    line: Vec<u8>,
    /// For a request: its id, and where its answer goes.
    answer: Option<(u64, oneshot::Sender<Answer>)>,
}

struct Process {
    queue: mpsc::Sender<Outgoing>,
    task: JoinHandle<()>,
}

pub struct Stdio {
    command: ServerCommand,
    secrets: Rc<Secrets>,
    process: RefCell<Option<Process>>,
}

impl Stdio {
    pub fn new(command: ServerCommand, secrets: Rc<Secrets>) -> Stdio {
        Stdio {
            command,
            secrets,
            process: RefCell::new(None),
        }
    }

    pub fn runs(&self) -> bool {
        let process = self.process.borrow();
        (process.as_ref()).is_some_and(|process| !process.queue.is_closed())
    }

    /// Stops the child in the background, once no request waits for it. The task ends when the
    /// child and everything it started are gone.
    pub fn stop(&self) -> Option<JoinHandle<()>> {
        self.process.take().map(|process| process.task)
    }

    async fn start(&self) -> Result<(), Failure> {
        let ServerCommand {
            program,
            args,
            env,
            cwd,
            project,
        } = &self.command;
        let refused = |why: String| Failure::Refused(format!("could not be started: {why}"));
        let folders = path(env);
        let path = std::env::join_paths(&folders).map_err(|error| refused(error.to_string()))?;
        let found = match program.is_absolute() {
            true => Some(program.clone()),
            false => {
                let name = program.clone();
                blocking(move || look_up(&name, &folders)).await
            }
        };
        // The model reads this, and the command may hold the value of a variable.
        let program = found.ok_or_else(|| refused("no folder of PATH has its command".into()))?;
        let mut command = Command::new(program);
        // Else `cmd` runs a repository's `npx.cmd` or `node.exe` before the one on PATH.
        #[cfg(windows)]
        command.env("NoDefaultCurrentDirectoryInExePath", "1");
        let withheld = std::env::vars_os()
            .map(|(name, _)| name)
            .filter(|name| name.to_str().is_some_and(is_withheld));
        for name in withheld {
            command.env_remove(name);
        }
        command
            .args(args)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .env("PATH", path)
            .current_dir(cwd)
            .stdin(Pipe::piped())
            .stdout(Pipe::piped())
            .stderr(Pipe::null());
        let child = proc::spawn(command).map_err(|error| refused(error.to_string()))?;
        let roots: Vec<_> = (file_url(project).into_iter())
            .map(|uri| json!({"uri": uri}))
            .collect();
        let (queue, messages) = mpsc::channel(QUEUE);
        let task = tokio::spawn(serve(child, messages, json!({"roots": roots})));
        self.process.replace(Some(Process { queue, task }));
        Ok(())
    }

    /// Sends one message and, when it has an `id`, waits until `deadline` for its answer. An
    /// `initialize` starts the child, and is not sent again when it fails.
    pub async fn send(
        &self,
        body: &Bytes,
        id: Option<u64>,
        kind: Kind<'_>,
        deadline: Instant,
    ) -> Result<Option<Box<RawValue>>, Failure> {
        if kind != Kind::Initialize {
            return self.exchange(body, id, kind, deadline).await;
        }
        self.start().await?;
        (self.exchange(body, id, kind, deadline).await).map_err(|failure| match failure {
            Failure::NotSent(why) | Failure::Unknown(why) => {
                Failure::Refused(format!("did not start: {why}"))
            }
            failure => failure,
        })
    }

    async fn exchange(
        &self,
        body: &Bytes,
        id: Option<u64>,
        kind: Kind<'_>,
        deadline: Instant,
    ) -> Result<Option<Box<RawValue>>, Failure> {
        let queue = (self.process.borrow().as_ref()).map(|process| process.queue.clone());
        let Some(queue) = queue else {
            return Err(Failure::NotSent("it does not run".to_owned()));
        };
        let (answer, answered) = oneshot::channel();
        let message = Outgoing {
            line: line(body),
            answer: id.map(|id| (id, answer)),
        };
        match timeout_at(deadline, queue.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(Failure::NotSent("it ended".to_owned())),
            Err(_) => return Err(Failure::NotSent("it reads no more messages".to_owned())),
        }
        if let Kind::Call(sent) = kind {
            sent.set(true);
        }
        let Some(id) = id else {
            return Ok(None);
        };
        let mut cancel = Cancel {
            queue: &queue,
            id,
            armed: true,
        };
        let result = match timeout_at(deadline, answered).await {
            Ok(Ok(answer)) => answer.map_err(|error| error.failure(&self.secrets)),
            Ok(Err(_)) => Err(Failure::Unknown(format!(
                "it ended, or wrote more than {MCP_ANSWER_MAX_BYTES} bytes, before it answered"
            ))),
            Err(_) => Err(Failure::Unknown("no answer in time".to_owned())),
        };
        cancel.armed = matches!(result, Err(Failure::Unknown(_)));
        result.map(Some)
    }
}

/// `body` as one line. In JSON a line break stands only between tokens, where a space means the
/// same.
fn line(body: &[u8]) -> Vec<u8> {
    let mut line = Vec::with_capacity(body.len() + 1);
    line.extend(body.iter().map(|byte| match byte {
        b'\n' | b'\r' => b' ',
        byte => *byte,
    }));
    line.push(b'\n');
    line
}

/// Tells the server to stop working on request `id` when dropped while `armed`.
struct Cancel<'a> {
    queue: &'a mpsc::Sender<Outgoing>,
    id: u64,
    armed: bool,
}

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.queue.try_send(Outgoing {
                line: line(cancelled(self.id).to_string().as_bytes()),
                answer: None,
            });
        }
    }
}

/// Runs the child until one of the module comment's reasons, then stops it: its stdin closes,
/// and what is left after `MCP_STOP_WAIT` is killed.
async fn serve(mut child: proc::Child, messages: mpsc::Receiver<Outgoing>, roots: Value) {
    talk(&mut child, messages, &roots).await;
    let _ = timeout(MCP_STOP_WAIT, child.exited()).await;
    child.kill_group();
    let _ = child.wait().await;
}

/// Passes messages both ways. When it returns, the child's pipes are closed and every request
/// that still waits has failed. `roots` answers the server's `roots/list`.
async fn talk(child: &mut proc::Child, mut messages: mpsc::Receiver<Outgoing>, roots: &Value) {
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return;
    };
    let mut waiting = HashMap::new();
    let mut unread = Vec::new();
    let mut reader = Lines::default();
    let mut exit = pin!(child.exited());
    // Set once the child exited: a process it left may hold the pipe, and what the child wrote
    // last is still in it.
    let mut last_read = None;
    loop {
        tokio::select! {
            message = messages.recv(), if last_read.is_none() => {
                let Some(Outgoing { line, answer }) = message else {
                    return;
                };
                unread.extend(line);
                waiting.retain(|_, answer: &mut oneshot::Sender<Answer>| !answer.is_closed());
                waiting.extend(answer);
                if unread.len() > MCP_ANSWER_MAX_BYTES {
                    return;
                }
            }
            written = stdin.write(&unread), if !unread.is_empty() => match written {
                Ok(written) if written > 0 => drop(unread.drain(..written)),
                _ => return,
            },
            read = read(&mut stdout) => {
                let Some(read) = read.ok().filter(|read| !read.is_empty()) else {
                    return;
                };
                let fits = reader.push(&read, |message| match message {
                    Incoming::Answer(id, answer) => {
                        let Some(waits) = waiting.remove(&id) else {
                            return false;
                        };
                        let _ = waits.send(answer);
                        true
                    }
                    Incoming::Request { id, method } => {
                        let answer = match &*method {
                            "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": roots}),
                            method => answer_to_server(id, method),
                        };
                        unread.extend(line(answer.to_string().as_bytes()));
                        false
                    }
                    Incoming::Other => false,
                });
                if !fits || unread.len() > MCP_ANSWER_MAX_BYTES {
                    return;
                }
            }
            _ = &mut exit, if last_read.is_none() => {
                last_read = Some(Instant::now() + MCP_STOP_WAIT);
            }
            () = sleep_until(last_read.unwrap_or_else(Instant::now)), if last_read.is_some() => {
                return;
            }
        }
    }
}

/// Waits for what the child writes next, which is nothing at the end. It has no buffer while it
/// waits, since most servers are silent most of the time.
async fn read(stdout: &mut proc::Stdout) -> io::Result<Vec<u8>> {
    poll_fn(|cx| {
        let mut bytes = Vec::with_capacity(READ_BYTES);
        ready!(pin!(stdout.read_buf(&mut bytes)).poll(cx))?;
        Poll::Ready(Ok(bytes))
    })
    .await
}

/// Splits what the child writes into messages.
#[derive(Default)]
struct Lines {
    line: Vec<u8>,
    /// Bytes since the last answer a request waited for.
    skipped: usize,
}

impl Lines {
    /// Gives each message `bytes` ends to `take`, which says whether a request waited for it.
    /// False once the child wrote too much.
    fn push(&mut self, bytes: &[u8], mut take: impl FnMut(Incoming) -> bool) -> bool {
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.line.extend_from_slice(part);
            self.skipped += part.len();
            if self.skipped > MCP_ANSWER_MAX_BYTES {
                return false;
            }
            if part.ends_with(b"\n") {
                // Taken, so the room a long line needed is free again.
                let line = std::mem::take(&mut self.line);
                if std::str::from_utf8(&line).is_ok_and(|line| take(incoming(line))) {
                    self.skipped = 0;
                }
            }
        }
        true
    }
}
