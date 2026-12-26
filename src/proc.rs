//! Starting, containing and stopping child processes, for every caller. See "Architecture" in `PLAN.md`.
//!
//! Every child cielR starts (shell commands, Claude Code, stdio MCP servers) goes through
//! [`spawn`] or [`spawn_apart`], the one place children are made:
//!
//! - On Linux the child leads its own process group, or with [`spawn_apart`] its own session, and
//!   gets the parent-death signal. The signal fires when the thread that spawned the child exits,
//!   so call either from the runtime's thread, which is the main thread in `cielr`.
//!   [`Child::kill_group`] kills the group.
//! - On Windows the child is created suspended, put in a kill-on-close job object, then resumed.
//!   cielR is in such a job itself, so a child it did not get to put in one ends with it too.
//!   [`Child::kill_group`] ends the job, and dropping the [`Child`] closes it, which ends every
//!   process in it.
//! - Provider keys and sign-in tokens never reach a child's environment (`reference/contract.md`,
//!   "Environment").
//!
//! A command that daemonizes out of its group (or job) is outside every guarantee.

use std::io;
#[cfg(unix)]
use std::mem::ManuallyDrop;
use std::process::{Command, ExitStatus};

#[cfg(unix)]
pub use tokio::net::unix::pipe::{Receiver as Stderr, Receiver as Stdout, Sender as Stdin};

/// tokio uses the pipes of a Windows child on the blocking pool, where a read or write that waits
/// for the child holds 1 of the `limits::BLOCKING_THREADS` threads. A named pipe holds none.
#[cfg(windows)]
pub type Stdout = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
pub type Stderr = Stdout;
#[cfg(windows)]
pub type Stdin = Stdout;

/// Claude's sign-ins: the variables of Claude Code 2.1.322 that hold a credential and decide who gets
/// a request and who pays for it. The Claude route empties them too.
pub const CLAUDE_SIGN_IN_ENV: [&str; 11] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_OAUTH_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    // Can hold an `Authorization` header.
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
];

/// Other tokens of Claude Code, and the keys and sign-ins of OpenAI and Codex.
const OTHER_SECRET_ENV: [&str; 14] = [
    "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_CODE_ARTIFACTS_API_TOKEN",
    "CLAUDE_CODE_HFI_BEARER_TOKEN",
    "CLAUDE_CODE_MCP_SERVE_AUTH_TOKEN",
    "CLAUDE_CODE_MEMORY_API_TOKEN",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSIONS_OAUTH_TOKEN",
    "CLAUDE_CODE_SLACK_TAG_TOKEN",
    "CLAUDE_TRUSTED_DEVICE_TOKEN",
    "CODEX_ACCESS_TOKEN",
    "CODEX_API_KEY",
    "CODEX_GITHUB_PERSONAL_ACCESS_TOKEN",
    "OPENAI_ACCESS_TOKEN",
    "OPENAI_API_KEY",
];

/// The provider keys and sign-in tokens removed from every child's environment. A credential of the
/// user's own that is not only for an agent, such as `AWS_BEARER_TOKEN_BEDROCK`, stays.
pub fn secret_env() -> impl Iterator<Item = &'static str> {
    CLAUDE_SIGN_IN_ENV.into_iter().chain(OTHER_SECRET_ENV)
}

/// A running child started by [`spawn`]. Its pipes are taken from the public fields.
///
/// Dropping a child that was never reaped by [`Child::wait`] kills its group, so a caller that
/// gives up on a command (a cancelled future, a failed turn) never leaves it running.
pub struct Child {
    #[cfg(unix)]
    inner: ManuallyDrop<unix::Process>,
    #[cfg(windows)]
    inner: tokio::process::Child,
    pub stdin: Option<Stdin>,
    pub stdout: Option<Stdout>,
    pub stderr: Option<Stderr>,
    reaped: bool,
    #[cfg(windows)]
    job: windows::Job,
    /// What `kill_group` ended and may not be gone yet.
    #[cfg(windows)]
    killed: Vec<std::os::windows::io::OwnedHandle>,
}

/// Starts `command` as a contained child. See the module comment for what that means per
/// platform. On Linux, call it from the main thread.
pub fn spawn(command: Command) -> io::Result<Child> {
    start(command, false)
}

/// `spawn` for a command of the agent. On Linux it gets a session of its own, without the terminal
/// that cielR may run in: a program such as `git`, `ssh` or `sudo` that asks for a password there
/// would wait for an answer nobody gives.
pub fn spawn_apart(command: Command) -> io::Result<Child> {
    start(command, true)
}

fn start(
    mut command: Command,
    #[cfg_attr(windows, expect(unused_variables))] apart: bool,
) -> io::Result<Child> {
    // The parent-death signal fires when the spawning thread exits, not the process. A child
    // spawned from a pool thread would be killed when tokio retires that thread, so only the
    // main thread, which lives as long as cielR, may spawn. Tests run each test on its own
    // thread, which lives for the whole test, and one test spawns from a thread on purpose.
    #[cfg(all(target_os = "linux", not(test)))]
    // SAFETY: gettid and getpid only read the caller's ids.
    debug_assert!(
        unsafe { libc::gettid() == libc::getpid() },
        "proc::spawn must run on the main thread"
    );
    for name in secret_env() {
        command.env_remove(name);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A process that leads a group cannot start a session. The session comes with a group.
        if !(apart && cfg!(target_os = "linux")) {
            command.process_group(0);
        }
        #[cfg(target_os = "linux")]
        {
            let parent = std::process::id();
            // SAFETY: the closure runs between fork and exec and calls only async-signal-safe
            // functions (setsid, prctl, getppid, raise). One that allocates hangs when another
            // thread was in the heap at the fork.
            unsafe {
                command.pre_exec(move || {
                    if apart && libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // The parent died before prctl ran: the signal would never come.
                    if libc::getppid() as u32 != parent {
                        libc::raise(libc::SIGKILL);
                    }
                    Ok(())
                });
            }
        }
    }
    #[cfg(windows)]
    let mut command = tokio::process::Command::from(command);
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    }

    #[cfg(windows)]
    windows::contain_self();
    #[cfg(windows)]
    let job = windows::Job::new()?;
    #[cfg(unix)]
    let mut inner = ManuallyDrop::new(unix::Process::spawn(command)?);
    #[cfg(windows)]
    let mut inner = command.spawn()?;
    #[cfg(windows)]
    {
        if let Err(error) = windows::adopt(&job, &inner) {
            let _ = inner.start_kill();
            return Err(error);
        }
    }
    let (stdin, stdout, stderr) = (inner.stdin.take(), inner.stdout.take(), inner.stderr.take());
    #[cfg(windows)]
    let (stdin, stdout, stderr) = (
        stdin
            .map(|pipe| windows::overlapped(pipe.into_owned_handle()))
            .transpose()?,
        stdout
            .map(|pipe| windows::overlapped(pipe.into_owned_handle()))
            .transpose()?,
        stderr
            .map(|pipe| windows::overlapped(pipe.into_owned_handle()))
            .transpose()?,
    );
    Ok(Child {
        stdin,
        stdout,
        stderr,
        inner,
        reaped: false,
        #[cfg(windows)]
        job,
        #[cfg(windows)]
        killed: Vec::new(),
    })
}

impl Child {
    /// The child's process id, which on Unix is also its process group id.
    pub fn id(&self) -> Option<u32> {
        self.inner.id().filter(|_| !self.reaped)
    }

    /// Waits for the child itself to exit and reaps it. Cancel-safe. Processes it started may
    /// still run in its group afterwards; a reaped child's group is never killed, because its
    /// id may then belong to an unrelated group. On Windows, after [`Child::kill_group`], it
    /// returns once the whole job is gone.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.inner.wait().await?;
        #[cfg(windows)]
        windows::gone(&self.killed).await;
        self.reaped = true;
        Ok(status)
    }

    /// Waits for the child itself to exit and leaves it unreaped, so [`Child::kill_group`] still
    /// reaches what it left running: an unreaped child keeps its group's id taken. Cancel-safe.
    #[cfg(unix)]
    pub async fn exited(&mut self) -> io::Result<()> {
        self.inner.exited().await
    }

    /// Waits for the child itself to exit. Its job still holds what it left running.
    #[cfg(windows)]
    pub async fn exited(&mut self) -> io::Result<()> {
        self.inner.wait().await.map(drop)
    }

    /// Kills the child and every process in its group (on Windows, its job) with no grace
    /// period. Does nothing once [`Child::wait`] has reaped the child.
    pub fn kill_group(&mut self) {
        if self.reaped {
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self.inner.id() {
            // SAFETY: killpg only sends a signal.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
        #[cfg(windows)]
        self.killed.extend(self.job.terminate());
        let _ = self.inner.start_kill();
    }
}

/// Whether a process still runs in the group that the reaped child `group` led. It can be another
/// group once that one is gone and the id was given out again.
#[cfg(unix)]
pub fn group_runs(group: u32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    let found = unsafe { libc::killpg(group as libc::pid_t, 0) } == 0;
    // A process of another user, as `sudo` starts one.
    found || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Dropping the [`Child`] ended everything it started.
#[cfg(windows)]
pub fn group_runs(_group: u32) -> bool {
    false
}

impl Drop for Child {
    fn drop(&mut self) {
        self.kill_group();
        #[cfg(unix)]
        {
            // SAFETY: nothing uses `inner` after this drop.
            let mut inner = unsafe { ManuallyDrop::take(&mut self.inner) };
            // It is not gone yet, and would stay a zombie.
            if !self.reaped
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                runtime.spawn(async move { inner.wait().await });
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::{Command, ExitStatus};
    use std::ptr::null_mut;
    use std::thread;

    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    use super::{Stderr, Stdin, Stdout};
    use crate::limits::THREAD_STACK;

    /// What `tokio::process::Child` is, without the handling of every signal that comes with it.
    pub struct Process {
        child: std::process::Child,
        pub stdin: Option<Stdin>,
        pub stdout: Option<Stdout>,
        pub stderr: Option<Stderr>,
        /// Readable from the child's exit on.
        exit: AsyncFd<OwnedFd>,
    }

    impl Process {
        pub fn spawn(mut command: Command) -> io::Result<Process> {
            // SAFETY: no handler is set. Where cielR inherited that SIGCHLD is ignored, the kernel
            // would reap the children itself, and their ids and exit codes would be lost.
            unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
            let mut child = command.spawn()?;
            let (stdin, stdout, stderr) =
                (child.stdin.take(), child.stdout.take(), child.stderr.take());
            let parts = || {
                Ok((
                    stdin
                        .map(|pipe| Stdin::from_owned_fd(pipe.into()))
                        .transpose()?,
                    stdout
                        .map(|pipe| Stdout::from_owned_fd(pipe.into()))
                        .transpose()?,
                    stderr
                        .map(|pipe| Stderr::from_owned_fd(pipe.into()))
                        .transpose()?,
                    exit_of(child.id())?,
                ))
            };
            match parts() {
                Ok((stdin, stdout, stderr, exit)) => Ok(Process {
                    child,
                    stdin,
                    stdout,
                    stderr,
                    exit,
                }),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(error)
                }
            }
        }

        pub fn id(&self) -> Option<u32> {
            Some(self.child.id())
        }

        pub fn start_kill(&mut self) -> io::Result<()> {
            self.child.kill()
        }

        /// Leaves the child to be reaped by `wait`.
        pub async fn exited(&self) -> io::Result<()> {
            self.exit.readable().await.map(drop)
        }

        pub async fn wait(&mut self) -> io::Result<ExitStatus> {
            loop {
                let mut exit = self.exit.readable().await?;
                if let Some(status) = self.child.try_wait()? {
                    return Ok(status);
                }
                exit.clear_ready();
            }
        }
    }

    /// Becomes readable when the child `pid`, which nobody reaped yet, exits.
    fn exit_of(pid: u32) -> io::Result<AsyncFd<OwnedFd>> {
        // SAFETY: the call takes no pointers.
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let exit = if pidfd >= 0 {
            // SAFETY: the file descriptor is new, so nothing else owns it.
            unsafe { OwnedFd::from_raw_fd(pidfd as i32) }
        } else {
            // Linux before 5.3 lacks the call and some sandboxes refuse it. There a thread waits,
            // and closes its end of a pipe at the exit.
            let (exit, held) = io::pipe()?;
            let wait = move || {
                let _held = held;
                let options = libc::WEXITED | libc::WNOWAIT;
                // SAFETY: Linux takes a null pointer for what the caller does not want to know.
                while unsafe { libc::waitid(libc::P_PID, pid, null_mut(), options) } != 0
                    && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {
                }
            };
            thread::Builder::new()
                .stack_size(THREAD_STACK)
                .spawn(wait)?;
            exit.into()
        };
        // SAFETY: `exit` owns its file descriptor and never changes it.
        Ok(unsafe { AsyncFd::register_with_interest(exit, Interest::READABLE) }?)
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;

    use tokio::net::windows::named_pipe::NamedPipeServer;
    use tokio::time::{Duration, sleep, timeout};
    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenThread, PROCESS_SYNCHRONIZE, ResumeThread,
        THREAD_SUSPEND_RESUME, WaitForSingleObject,
    };

    use crate::limits::KILLED_JOB_WAIT;

    /// A kill-on-close job object that holds one child and everything it starts.
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Job> {
            // SAFETY: plain Win32 calls on a handle this function owns.
            unsafe {
                let handle = CreateJobObjectW(null(), null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Job(handle);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        /// Ends the job's processes, which are not gone yet when this returns, and gives them to
        /// `gone`. The job's own count of them reaches 0 a few ms too early.
        pub fn terminate(&self) -> Vec<OwnedHandle> {
            // `JOBOBJECT_BASIC_PROCESS_ID_LIST`: 2 counts of 4 bytes, then the ids.
            let mut list = [0_usize; 257];
            // SAFETY: the job's handle is open until drop, Windows writes at most `size` bytes, and
            // nothing else owns the handles opened here.
            unsafe {
                let (class, size) = (JobObjectBasicProcessIdList, size_of_val(&list) as u32);
                let into = list.as_mut_ptr().cast();
                QueryInformationJobObject(self.0, class, into, size, null_mut());
                let ids = list[1..].iter().take_while(|id| **id != 0);
                let processes = ids
                    .map(|id| OpenProcess(PROCESS_SYNCHRONIZE, 0, *id as u32))
                    .filter(|process| !process.is_null())
                    .map(|process| OwnedHandle::from_raw_handle(process))
                    .collect();
                TerminateJobObject(self.0, 1);
                processes
            }
        }
    }

    /// Waits until each of `processes` is gone, at most `KILLED_JOB_WAIT`.
    pub async fn gone(processes: &[OwnedHandle]) {
        // SAFETY: the handles are open.
        let runs = |process: &OwnedHandle| unsafe {
            WaitForSingleObject(process.as_raw_handle(), 0) != WAIT_OBJECT_0
        };
        let all = async {
            while processes.iter().any(runs) {
                sleep(Duration::from_millis(1)).await;
            }
        };
        let _ = timeout(KILLED_JOB_WAIT, all).await;
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closing the last handle ends every process in the job.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// cielR's end of a pipe `std` made for a child. It is a named pipe opened for overlapped I/O,
    /// and this fails when a later `std` opens it otherwise.
    pub fn overlapped(pipe: io::Result<OwnedHandle>) -> io::Result<NamedPipeServer> {
        // SAFETY: the handle is an open pipe that nothing else owns.
        unsafe { NamedPipeServer::from_raw_handle(pipe?.into_raw_handle()) }
    }

    /// Puts a child created suspended into `job`, then resumes its threads.
    pub fn adopt(job: &Job, child: &tokio::process::Child) -> io::Result<()> {
        let (Some(process), Some(pid)) = (child.raw_handle(), child.id()) else {
            return Err(io::Error::other("the child exited before it was contained"));
        };
        // SAFETY: plain Win32 calls; every handle opened here is closed here.
        unsafe {
            if AssignProcessToJobObject(job.0, process as HANDLE) == 0 {
                return Err(io::Error::last_os_error());
            }
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        ResumeThread(thread);
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        Ok(())
    }

    /// Puts cielR into a kill-on-close job, once. Its children start inside it. Without it a cielR
    /// killed before `adopt` would leave the suspended child behind for good, with cielR's own
    /// output pipe open in it. Where Windows refuses, only that remains.
    pub fn contain_self() {
        static OWN: OnceLock<Option<Job>> = OnceLock::new();
        OWN.get_or_init(|| {
            let job = Job::new().ok()?;
            // SAFETY: both handles are open, and the job is never closed before cielR ends.
            let assigned = unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) };
            (assigned != 0).then_some(job)
        });
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::limits::BLOCKING_THREADS;
    #[cfg(target_os = "linux")]
    use crate::tools::test_support::dead;
    use crate::tools::test_support::run_test;

    #[test]
    fn provider_keys_do_not_reach_a_child() {
        run_test(Duration::from_secs(10), async {
            // The names are spelled out, not taken from `secret_env`, so a name dropped from it
            // fails the test.
            let names = [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_OAUTH_TOKEN",
                "ANTHROPIC_IDENTITY_TOKEN",
                "ANTHROPIC_AWS_API_KEY",
                "ANTHROPIC_FOUNDRY_API_KEY",
                "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
                "ANTHROPIC_CUSTOM_HEADERS",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
                "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
                "CLAUDE_BRIDGE_OAUTH_TOKEN",
                "CLAUDE_CODE_ARTIFACTS_API_TOKEN",
                "CLAUDE_CODE_HFI_BEARER_TOKEN",
                "CLAUDE_CODE_MCP_SERVE_AUTH_TOKEN",
                "CLAUDE_CODE_MEMORY_API_TOKEN",
                "CLAUDE_CODE_MESSAGING_TOKEN",
                "CLAUDE_CODE_SESSIONS_OAUTH_TOKEN",
                "CLAUDE_CODE_SLACK_TAG_TOKEN",
                "CLAUDE_TRUSTED_DEVICE_TOKEN",
                "OPENAI_API_KEY",
                "CODEX_API_KEY",
                "OPENAI_ACCESS_TOKEN",
                "CODEX_ACCESS_TOKEN",
                "CODEX_GITHUB_PERSONAL_ACCESS_TOKEN",
            ];
            let mut command = Command::new(crate::tools::shell());
            command.args(["-c", "env"]);
            for name in names {
                command.env(name, "leaked");
            }
            command
                .env("CIEL_THREAD_ID", "thread")
                .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock")
                .stdout(Stdio::piped());
            let mut child = super::spawn(command).unwrap();
            let mut out = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut out)
                .await
                .unwrap();
            child.wait().await.unwrap();
            assert!(!out.contains("leaked"), "{out}");
            for kept in ["CIEL_THREAD_ID=thread", "AWS_BEARER_TOKEN_BEDROCK=bedrock"] {
                assert!(out.lines().any(|line| line == kept), "{out}");
            }
        });
    }

    /// Stands for a cielR that is killed between creating a child and putting it into a job.
    #[test]
    #[cfg(windows)]
    #[ignore = "the test below runs it in a process of its own"]
    fn leaves_a_suspended_child() {
        run_test(Duration::from_secs(20), async {
            let shell = crate::tools::shell();
            let mut command = Command::new(shell);
            command.args(["-c", "true"]);
            super::spawn(command).unwrap().wait().await.unwrap();
            let suspended = tokio::process::Command::new(shell)
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
                .spawn()
                .unwrap();
            println!("\nsuspended {}", suspended.id().unwrap());
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
    }

    #[test]
    #[cfg(windows)]
    fn a_child_a_killed_cielr_left_suspended_is_gone() {
        use crate::tools::test_support::dead;
        use tokio::io::{AsyncBufReadExt, BufReader};
        run_test(Duration::from_secs(20), async {
            let mut cielr = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["proc::tests::leaves_a_suspended_child", "--exact"])
                .args(["--ignored", "--nocapture"])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(cielr.stdout.take().unwrap()).lines();
            let pid: u32 = loop {
                let line = lines.next_line().await.unwrap().unwrap();
                if let Some(pid) = line.strip_prefix("suspended ") {
                    break pid.parse().unwrap();
                }
            };
            assert!(!dead(pid));
            cielr.kill().await.unwrap();
            let killed = std::time::Instant::now();
            while !dead(pid) {
                if killed.elapsed() > Duration::from_secs(2) {
                    let pid = pid.to_string();
                    let kill = std::process::Command::new("taskkill")
                        .args(["/PID", &pid, "/F"])
                        .output();
                    panic!("it was left: {kill:?}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }

    #[test]
    fn silent_children_leave_the_blocking_pool_free() {
        run_test(Duration::from_secs(20), async {
            let mut children = Vec::new();
            for _ in 0..=BLOCKING_THREADS {
                let mut command = Command::new(crate::tools::shell());
                command
                    .args(["-c", "read line; echo \"$line\"; echo end >&2"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = super::spawn(command).unwrap();
                let (mut stdout, mut stderr) =
                    (child.stdout.take().unwrap(), child.stderr.take().unwrap());
                let output = tokio::spawn(async move {
                    let (mut out, mut err) = (String::new(), String::new());
                    tokio::try_join!(
                        stdout.read_to_string(&mut out),
                        stderr.read_to_string(&mut err)
                    )
                    .unwrap();
                    (out, err)
                });
                children.push((child, output));
            }
            // Lets every reader start its read.
            tokio::time::sleep(Duration::from_millis(100)).await;
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            // Past what the pipe holds, so the write needs more than one round.
            let line = "a".repeat(200 * 1024);
            for (mut child, output) in children {
                let mut stdin = child.stdin.take().unwrap();
                stdin.write_all(line.as_bytes()).await.unwrap();
                stdin.write_all(b"\n").await.unwrap();
                drop(stdin);
                let (out, err) = output.await.unwrap();
                assert!(out.trim_end() == line, "{} bytes came back", out.len());
                assert_eq!(err, "end\n");
                assert!(child.wait().await.unwrap().success());
            }
        });
    }

    #[test]
    fn children_that_do_not_read_leave_the_blocking_pool_free() {
        run_test(Duration::from_secs(20), async {
            let mut children = Vec::new();
            for _ in 0..=BLOCKING_THREADS {
                let mut command = Command::new(crate::tools::shell());
                command.args(["-c", "sleep 60"]).stdin(Stdio::piped());
                let mut child = super::spawn(command).unwrap();
                let mut stdin = child.stdin.take().unwrap();
                // More than the pipe holds.
                tokio::spawn(async move { stdin.write_all(&[b'a'; 200 * 1024]).await });
                children.push(child);
            }
            // Lets every write fill its pipe.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let free = tokio::task::spawn_blocking(|| ());
            let free = tokio::time::timeout(Duration::from_secs(5), free).await;
            // Also ends a thread that a write still holds, which the runtime would wait for.
            children.clear();
            assert!(free.is_ok(), "the writes hold every blocking thread");
        });
    }

    #[test]
    fn a_child_that_exited_takes_what_it_left_running_with_it() {
        run_test(Duration::from_secs(20), async {
            let mut command = Command::new(crate::tools::shell());
            command
                .args(["-c", "sleep 60 & echo started"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped());
            let mut child = super::spawn(command).unwrap();
            child.exited().await.unwrap();
            child.kill_group();
            // `sleep` holds the pipe, so it ends only when `sleep` does.
            let mut out = String::new();
            let mut stdout = child.stdout.take().unwrap();
            stdout.read_to_string(&mut out).await.unwrap();
            assert_eq!(out, "started\n");
        });
    }

    #[test]
    #[cfg(windows)]
    fn a_killed_child_and_what_it_started_are_gone_when_the_wait_returns() {
        use crate::tools::test_support::{dead, os_pid};
        run_test(Duration::from_secs(60), async {
            let script = format!("sleep 60 & echo {}; wait", os_pid("$!"));
            for round in 0..20 {
                let mut command = Command::new(crate::tools::shell());
                command
                    .args(["-c", &script])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped());
                let mut child = super::spawn(command).unwrap();
                let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
                let line = tokio::io::AsyncBufReadExt::lines(stdout).next_line().await;
                let sleeper = line.unwrap().unwrap().trim().parse().unwrap();
                child.kill_group();
                child.wait().await.unwrap();
                assert!(dead(sleeper), "round {round}");
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_dies_with_the_thread_that_spawned_it() {
        let pid = std::thread::spawn(|| {
            run_test(Duration::from_secs(10), async {
                let mut command = Command::new("sleep");
                command.arg("300");
                let child = super::spawn(command).unwrap();
                let pid = child.id().unwrap();
                // Skips the kill on drop: only the parent-death signal may end the child.
                std::mem::forget(child);
                pid
            })
        })
        .join()
        .unwrap();
        let started = std::time::Instant::now();
        while !dead(pid) {
            if started.elapsed() > Duration::from_secs(5) {
                // SAFETY: killpg only sends a signal.
                unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
                panic!("the child outlived the thread that spawned it");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Has the kernel refuse this thread and its children `pidfd_open`, as a sandbox may.
    #[cfg(target_os = "linux")]
    fn refuse_pidfd_open(errno: i32) {
        // <linux/filter.h>: loads the call's number, which a `seccomp_data` starts with, and
        // answers one of them with an error.
        let step = |code: u32, jt, jf, k| libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        };
        let mut steps = [
            step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
            step(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                0,
                1,
                libc::SYS_pidfd_open as u32,
            ),
            step(
                libc::BPF_RET | libc::BPF_K,
                0,
                0,
                libc::SECCOMP_RET_ERRNO | errno as u32,
            ),
            step(libc::BPF_RET | libc::BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
        ];
        let filter = libc::sock_fprog {
            len: steps.len() as u16,
            filter: steps.as_mut_ptr(),
        };
        // SAFETY: `filter` and the steps it points to live until the calls return.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            let mode = libc::SECCOMP_MODE_FILTER;
            assert_eq!(
                libc::prctl(libc::PR_SET_SECCOMP, mode, &raw const filter),
                0
            );
            assert_eq!(
                libc::syscall(libc::SYS_pidfd_open, std::process::id(), 0),
                -1
            );
        }
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(errno));
    }

    /// Children that exit at once, are killed, run on after another one ended, or are dropped.
    #[cfg(target_os = "linux")]
    fn every_exit_is_seen_once() {
        use std::os::unix::process::ExitStatusExt;
        let start = |script: &str| {
            let mut command = Command::new(crate::tools::shell());
            command.args(["-c", script]);
            super::spawn(command).unwrap()
        };
        run_test(Duration::from_secs(30), async {
            let mut waits = tokio::task::JoinSet::new();
            for code in 0..40 {
                let mut child = start(&format!("exit {code}"));
                waits.spawn(async move {
                    if code % 2 == 0 {
                        child.exited().await.unwrap();
                        child.kill_group();
                    }
                    assert_eq!(child.wait().await.unwrap().code(), Some(code));
                    // The code stays, and the id may be another process's by now.
                    assert_eq!(child.wait().await.unwrap().code(), Some(code));
                    assert_eq!(child.id(), None);
                });
            }
            let mut slow = start("sleep 60");
            while let Some(ended) = waits.join_next().await {
                ended.unwrap();
            }
            let early = tokio::time::timeout(Duration::from_millis(50), slow.exited()).await;
            assert!(early.is_err(), "another child's exit counted as its own");
            slow.kill_group();
            assert_eq!(slow.wait().await.unwrap().signal(), Some(libc::SIGKILL));
            let terminated = start("kill -TERM $$; sleep 60").wait().await.unwrap();
            assert_eq!(terminated.signal(), Some(libc::SIGTERM));

            let dropped = ["true", "sleep 60"].map(|script| start(script).id().unwrap());
            for pid in dropped {
                // A zombie still has its folder.
                while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn every_exit_is_seen_once_through_a_pidfd() {
        every_exit_is_seen_once();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn every_exit_is_seen_once_where_pidfd_open_is_refused() {
        refuse_pidfd_open(libc::EPERM);
        every_exit_is_seen_once();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn every_exit_is_seen_once_where_pidfd_open_is_missing() {
        refuse_pidfd_open(libc::ENOSYS);
        every_exit_is_seen_once();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_starts_with_no_signal_blocked_or_ignored() {
        run_test(Duration::from_secs(10), async {
            let _signals = crate::signals::Signals::handle(&[libc::SIGUSR1]).unwrap();
            let mut command = Command::new("cat");
            command.arg("/proc/self/status").stdout(Stdio::piped());
            let mut child = super::spawn(command).unwrap();
            let mut status = String::new();
            let mut stdout = child.stdout.take().unwrap();
            stdout.read_to_string(&mut status).await.unwrap();
            child.wait().await.unwrap();
            let signals = |name: &str| {
                let line = status.lines().find_map(|line| line.strip_prefix(name));
                u64::from_str_radix(line.unwrap().trim(), 16).unwrap()
            };
            assert_eq!(signals("SigBlk:"), 0);
            let ours = [
                libc::SIGTERM,
                libc::SIGINT,
                libc::SIGCHLD,
                libc::SIGPIPE,
                libc::SIGUSR1,
            ];
            for signal in ours {
                assert_eq!(signals("SigIgn:") >> (signal - 1) & 1, 0, "{signal}");
            }
        });
    }
}
