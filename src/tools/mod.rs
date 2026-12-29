//! The tool registry and cielR's own tools. The registry marks each tool read-only or not and lists tools in one fixed order.
//!
//! The engine uses this module in 4 steps:
//!
//! 1. [`TOOLS`] lists the tools in their fixed order, each with the name, description and JSON
//!    schema the model sees. [`find`] looks a call's tool up by name.
//! 2. [`Scheduler::run_in_order`] runs one model answer's calls: consecutive read-only calls at
//!    once, every other call alone, results in the model's order.
//! 3. [`Input::parse`] reads each call's arguments once, and everything that looks at the call
//!    reads that. Each call runs through [`run_within`] with a [`CancelSignal`]. An interrupt calls
//!    [`CancelSignal::cancel`], which kills a running command's process group.
//! 4. The [`ToolOutput`] holds the content blocks for the model and whether the call failed,
//!    plus the ACP `diff` and `rawOutput` for the tool card.
//!
//! Behavior is lunR's `packages/coding-agent/src/core/tools/` at `4b03013b`, with the changes in
//! `PLAN.md` phase 1. File and search work runs on tokio's blocking pool, never on the reactor.
//! Every file tool checks its path against [`private`] and opens what it checked (`open`), and the
//! walks of `grep`, `find` and `ls` leave private paths out.

pub mod background;
mod bash;
mod edit;
mod find;
mod grep;
mod ignore_file;
mod input;
mod ls;
mod open;
mod output;
mod private;
mod read;
mod registry;
mod saved;
mod shell;
mod truncate;
pub mod user;
mod walk;
mod write;

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Number;
use tokio::sync::watch;

use crate::engine::on_heap;
use crate::image::Image;
use crate::tasks;

pub use read::{has_image_end, image_type};
pub use registry::{Lane, Scheduler, TOOLS, Tool, ToolId, find, join_all};

pub use shell::shell;
#[cfg(windows)]
pub use shell::{check_when_idle, remove_command_files};

pub use input::Input;

pub use saved::cut_result;

pub use private::{Private, UNREACHABLE, file_key, leads_out, open_unwaiting, real, same_path};

/// One content block of a tool result.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(String),
    /// An image, at most `limits::IMAGE_MAX_BYTES`. Shared, since it goes to the client and to the
    /// disk at the same time.
    Image {
        mime_type: &'static str,
        data: Arc<Image>,
    },
}

/// The result of one tool call.
#[derive(Debug, Default)]
pub struct ToolOutput {
    /// What the model gets back.
    pub content: Vec<Content>,
    /// Whether the call failed. The model sees a failed tool result, ACP status `failed`.
    pub is_error: bool,
    /// `write` and `edit`: the file's full old and new text, for the ACP `diff` content. Of a replayed
    /// `edit`, each replacement.
    pub diffs: Vec<FileDiff>,
    /// `bash`: the ACP `rawOutput`, `{"exitCode": <n or null>}` plus `"outputPath"` when cut.
    pub raw_output: Option<serde_json::Value>,
    pub background: Option<Background>,
}

/// What a call did with a background command, for the engine to log with its result.
#[derive(Debug)]
pub enum Background {
    /// The call goes on until the command ends.
    Started { task_id: String },
    /// The result says how the command ended, so no notice does.
    Told { task_id: String },
}

/// A file change, as ACP's `diff` content shows it. `old_text` is `None` for a new file.
#[derive(Debug, PartialEq)]
pub struct FileDiff {
    pub path: PathBuf,
    pub old_text: Option<String>,
    pub new_text: String,
}

/// Where a call runs. One per thread; the session layer fills it.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// The thread's working folder. Relative paths in a call resolve against it.
    pub cwd: PathBuf,
    /// Where `bash` writes each command's full output: `<session id>.out/`. Created if missing.
    pub output_dir: PathBuf,
    /// The thread's background commands.
    pub commands: background::Commands,
    /// The output folders of the threads this one was forked from, whose results name files there.
    /// The file tools may read them.
    pub parent_output_dirs: Vec<PathBuf>,
}

/// Tells a running call to stop. Cloned into each call of a turn; the engine calls
/// [`CancelSignal::cancel`] on an interrupt. Once cancelled it stays cancelled.
#[derive(Debug, Clone, Default)]
pub struct CancelSignal(Arc<watch::Sender<bool>>);

impl CancelSignal {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Completes once [`CancelSignal::cancel`] was called.
    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        // The sender lives in `self`, so the channel cannot close while this waits.
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

/// Takes the end of the output of a command that still runs, and replaces what it took before.
pub type Show<'s> = Option<&'s dyn Fn(&str)>;

/// Runs one call with `input`.
///
/// `call_id` names the call's output file under `ctx.output_dir`. A call that fails returns a
/// [`ToolOutput`] with `is_error` set and the reason as text. On `cancel` a read-only call stops
/// at once, `bash` kills its process group, and `write`, `edit` and `bash_stop` finish what they
/// started. A background command keeps running. `show` gets what a foreground one prints. The tools
/// that talk to the user run through [`user::run`] instead. `may` is `change`'s.
pub async fn run_within(
    input: Input,
    may: MayChange,
    call_id: &str,
    ctx: &ToolContext,
    cancel: &CancelSignal,
    show: Show<'_>,
) -> ToolOutput {
    if cancel.is_cancelled() {
        return failure("Operation aborted".into());
    }
    let read_only = matches!(
        input,
        Input::Read(_) | Input::Grep(_) | Input::Find(_) | Input::Ls(_) | Input::BashOutput(_)
    );
    let work = async {
        let (ctx, cancel) = (ctx.clone(), cancel.clone());
        match input {
            Input::Read(args) => blocking(move || read::run(&args, &ctx, &cancel)).await,
            Input::Grep(args) => blocking(move || grep::run(&args, &ctx, &cancel)).await,
            Input::Find(args) => blocking(move || find::run(&args, &ctx, &cancel)).await,
            Input::Ls(args) => blocking(move || ls::run(&args, &ctx, &cancel)).await,
            Input::Bash(args) => bash::run(args, call_id, &ctx, &cancel, show).await,
            // Not a part of the code that every other call runs.
            Input::BashOutput(args) => on_heap(ctx.commands.output(args)).await,
            Input::BashStop(args) => on_heap(ctx.commands.stop(args)).await,
            input @ (Input::Write(_) | Input::Edit(_)) => {
                blocking(move || Ok(change(input, &may, &ctx, &cancel))).await
            }
            Input::Invalid { error, .. } => Err(error),
            Input::AskUser(_) | Input::TodoWrite(_) | Input::ProposePlan(_) | Input::Other(_) => {
                Err("This tool does not run here".into())
            }
        }
    };
    let result = tokio::select! {
        result = work => result,
        () = cancel.cancelled(), if read_only => Err("Operation aborted".into()),
    };
    result.unwrap_or_else(failure)
}

/// Runs a call that may change anything, and shows nobody what it prints.
#[cfg(test)]
pub async fn run(
    input: Input,
    call_id: &str,
    ctx: &ToolContext,
    cancel: &CancelSignal,
) -> ToolOutput {
    run_within(input, MayChange::Anything, call_id, ctx, cancel, None).await
}

/// Runs a `write` or an `edit` as [`run_within`] does, on the caller's thread, which it blocks. It
/// fails when the path leads to a file that it may not change.
pub fn change(
    input: Input,
    may: &MayChange,
    ctx: &ToolContext,
    cancel: &CancelSignal,
) -> ToolOutput {
    if cancel.is_cancelled() {
        return failure("Operation aborted".into());
    }
    let result = match input {
        Input::Write(args) => write::run(args, may, ctx),
        Input::Edit(args) => edit::run(args, may, ctx),
        _ => unreachable!("only a `write` or an `edit` changes a file"),
    };
    result.unwrap_or_else(failure)
}

/// The result of a write whose path led elsewhere once it was approved.
pub const MOVED: &str =
    "The path leads to another file than when this call was approved, so it did not run.";

/// Which file a `write` or `edit` may change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MayChange {
    /// The one at this resolved path, which was approved.
    Only(PathBuf),
    /// Any one, since mode `full` asks about none.
    Anything,
    /// None, as for a call that names no file.
    Nothing,
}

impl MayChange {
    /// Fails when it leaves out the file at the resolved path `real`.
    fn permit(&self, real: &Path) -> Result<(), String> {
        match self {
            MayChange::Only(target) if file_key(real) == file_key(target) => Ok(()),
            MayChange::Only(_) => Err(MOVED.to_owned()),
            MayChange::Anything => Ok(()),
            MayChange::Nothing => {
                Err("No file was approved for this call, so it did not run.".into())
            }
        }
    }
}

/// Whether the JSON `text` is an object. serde also reads a struct from an array of its fields.
pub fn is_object(text: &str) -> bool {
    text.trim_start().starts_with('{')
}

/// A failed result with `message` as its only content.
pub fn failure(message: String) -> ToolOutput {
    ToolOutput {
        content: vec![Content::Text(message)],
        is_error: true,
        ..ToolOutput::default()
    }
}

/// A successful result with `text` as its only content.
pub fn text_output(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![Content::Text(text)],
        ..ToolOutput::default()
    }
}

/// Resolves a literal path against `cwd`, with `~` for home and Git Bash paths on Windows.
fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let home = || std::env::home_dir().unwrap_or_default();
    if path == "~" {
        return home();
    }
    let in_home = path.strip_prefix("~/").or_else(|| {
        let rest = path.strip_prefix(r"~\");
        rest.filter(|_| cfg!(windows))
    });
    if let Some(rest) = in_home {
        return join(&home(), Path::new(rest));
    }
    let path = match from_git_bash(path) {
        Some(path) if cfg!(windows) => path,
        _ => join(cwd, Path::new(path)),
    };
    // Keep an overlong spelling intact for the check in `private::absolute`.
    if private::too_long(&path) {
        return path;
    }
    // `components` drops `.` parts, so "." resolves to the cwd itself.
    path.components().collect()
}

fn join(base: &Path, path: &Path) -> PathBuf {
    // Joining onto a verbatim Windows base can drop parts before the length check.
    if cfg!(windows)
        && !path.has_root()
        && base.as_os_str().len() + path.as_os_str().len() >= crate::limits::PATH_MAX_BYTES
    {
        let mut joined = base.join("");
        joined.as_mut_os_string().push(path);
        if private::too_long(&joined) {
            return joined;
        }
    }
    base.join(path)
}

/// `C:\x` for Git Bash's `/c/x`, and the temp folder for its `/tmp`. Windows would read `/c/x` as
/// `C:\c\x`, so a `write` would make that folder.
pub fn from_git_bash(path: &str) -> Option<PathBuf> {
    let (first, rest) = match path.strip_prefix('/')?.split_once('/') {
        Some((first, rest)) => (first, rest),
        None => (&path[1..], ""),
    };
    match first.as_bytes() {
        [drive] if drive.is_ascii_alphabetic() => {
            let drive = drive.to_ascii_uppercase() as char;
            Some(format!("{drive}:\\{rest}").into())
        }
        b"tmp" => Some(join(&std::env::temp_dir(), Path::new(rest))),
        _ => None,
    }
}

/// A path under `root` as the search tools print it: relative, with `/` between parts.
fn relative(root: &Path, path: &Path) -> String {
    search_path(path.strip_prefix(root).unwrap_or(path).as_os_str())
}

fn search_path(path: &std::ffi::OsStr) -> String {
    let Some(text) = path.to_str() else {
        return format!("[non-Unicode path: {path:?}]");
    };
    let text = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    };
    if text == "~" || text.starts_with("~/") {
        format!("./{text}")
    } else {
        text
    }
}

/// A glob with `/` between folders. On Windows a model also writes `\`, which elsewhere escapes
/// the next character.
fn with_slashes(glob: &str) -> Cow<'_, str> {
    match cfg!(windows) {
        true => windows_glob_with_slashes(glob).into(),
        false => glob.into(),
    }
}

/// A `\` before a bracket stays the escape it is in `app/\[id\]/*.tsx`. Before a brace it is one
/// only when the closing brace has one too, since `src\{a,b}\*.rs` names folders.
fn windows_glob_with_slashes(glob: &str) -> String {
    let braces = glob.contains(r"\}");
    let next = glob.chars().skip(1).chain(std::iter::once(' '));
    (glob.chars().zip(next))
        .map(|pair| match pair {
            ('\\', '[' | ']') => '\\',
            ('\\', '{' | '}') if braces => '\\',
            ('\\', _) => '/',
            (other, _) => other,
        })
        .collect()
}

/// Ends a search tool's text with lunR's notice line, `[first. second]`, when there are notices.
fn with_notices(mut text: String, notices: &[String]) -> String {
    if !notices.is_empty() {
        text.push_str("\n\n[");
        text.push_str(&notices.join(". "));
        text.push(']');
    }
    text
}

/// Runs file work on tokio's blocking pool, off the reactor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tasks::spawn_blocking(work)
        .await
        .map_err(|e| format!("Tool task failed: {e}"))?
}

/// A number argument the model may send as an integer or a float. Negative and fractional
/// values are clamped to the whole number below, at least 0.
fn count(value: Option<&Number>) -> Option<usize> {
    value.and_then(Number::as_f64).map(|v| {
        if v.is_finite() && v > 0.0 {
            v as usize
        } else {
            0
        }
    })
}

#[cfg(test)]
mod tests {
    use super::test_support::{Scratch, call, run_test, text, write_file};
    use super::{from_git_bash, windows_glob_with_slashes};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn listed_paths_read_the_entry_with_that_name() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let names = [
                "a b",
                "a\u{a0}b",
                "notes",
                "@notes",
                #[cfg(unix)]
                r"trailing\",
            ];
            for name in names {
                write_file(&scratch.path(name), name);
            }
            let listed = call("ls", json!({}), &ctx).await;
            for name in names {
                assert!(text(&listed).lines().any(|entry| entry == name));
                let read = call("read", json!({"path": name}), &ctx).await;
                assert_eq!(text(&read), name);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn search_keeps_a_literal_backslash_in_a_unix_path() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            std::fs::create_dir(scratch.path("a")).unwrap();
            write_file(&scratch.path("a/b.txt"), "nested");
            write_file(&scratch.path(r"a\b.txt"), "needle");
            let found = call("find", json!({"pattern": "*.txt"}), &ctx).await;
            let mut paths: Vec<_> = text(&found).lines().collect();
            paths.sort();
            assert_eq!(paths, ["a/b.txt", r"a\b.txt"]);
            let hit = call("grep", json!({"pattern": "needle"}), &ctx).await;
            let path = text(&hit).split_once(':').unwrap().0;
            assert_eq!(path, r"a\b.txt");
            let read = call("read", json!({"path": path}), &ctx).await;
            assert_eq!(text(&read), "needle");
        });
    }

    #[test]
    fn search_marks_a_path_that_is_not_unicode() {
        use std::ffi::OsString;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt;
        #[cfg(windows)]
        use std::os::windows::ffi::OsStringExt;

        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            #[cfg(unix)]
            let name = OsString::from_vec(vec![0xff]);
            #[cfg(windows)]
            let name = OsString::from_wide(&[0xd800]);
            write_file(&scratch.0.join(name), "needle");
            write_file(&scratch.path("\u{fffd}"), "sibling");
            for (tool, args) in [
                ("ls", json!({})),
                ("find", json!({"pattern": "*"})),
                ("grep", json!({"pattern": "needle"})),
            ] {
                let out = call(tool, args, &ctx).await;
                let result = text(&out);
                assert!(result.contains("non-Unicode path"), "{tool}: {result}");
                assert_eq!(
                    result.matches('\u{fffd}').count(),
                    usize::from(tool != "grep")
                );
            }
        });
    }

    #[test]
    fn a_backslash_in_a_windows_glob_is_a_slash_unless_it_escapes_a_bracket() {
        for (glob, expected) in [
            (r"src\**\*.rs", "src/**/*.rs"),
            (r"app/\[id\]/*.tsx", r"app/\[id\]/*.tsx"),
            (r"src\{a,b}\*.rs", "src/{a,b}/*.rs"),
            (r"src/\{a\}\*.rs", r"src/\{a\}/*.rs"),
        ] {
            assert_eq!(windows_glob_with_slashes(glob), expected);
        }
    }

    #[test]
    fn git_bash_paths_become_windows_paths() {
        let windows = |path| from_git_bash(path).map(|path| path.to_str().unwrap().to_owned());
        assert_eq!(
            windows("/c/Users/a.txt").as_deref(),
            Some(r"C:\Users/a.txt")
        );
        assert_eq!(windows("/d").as_deref(), Some(r"D:\"));
        assert_eq!(
            from_git_bash("/tmp/x"),
            Some(std::env::temp_dir().join("x"))
        );
        for other in ["c/x", "/code/x", "//c/x", "/", "/tmpx", "/é/x"] {
            assert_eq!(windows(other), None, "{other}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_path_resolves_the_same_from_every_way_to_write_it() {
        use std::path::{Path, PathBuf};

        use super::resolve;
        let cwd = Path::new(r"C:\work");
        for path in [
            "src/a.rs",
            r"src\a.rs",
            "/c/work/src/a.rs",
            "C:/work/./src/a.rs",
        ] {
            assert_eq!(
                resolve(cwd, path),
                PathBuf::from(r"C:\work\src\a.rs"),
                "{path}"
            );
        }
        let home = std::env::home_dir().unwrap();
        assert_eq!(resolve(cwd, r"~\a"), home.join("a"));

        let verbatim = Path::new(r"\\?\C:\work");
        let room = crate::limits::PATH_MAX_BYTES - verbatim.as_os_str().len() - 1;
        let name = "./".repeat((room - 1) / 2) + &"x".repeat(1 + (room - 1) % 2);
        assert_eq!(name.len(), room);
        assert!(!super::private::too_long(&resolve(verbatim, &name)));
        assert!(super::private::too_long(&resolve(verbatim, &(name + "x"))));
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{CancelSignal, ToolContext, ToolOutput};

    /// Runs `test` on a runtime built like cielR's, and fails it after `limit`.
    pub fn run_test<F: Future>(limit: Duration, test: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(crate::limits::BLOCKING_THREADS)
            .build()
            .unwrap()
            .block_on(async { tokio::time::timeout(limit, test).await })
            .expect("the test ran past its time limit")
    }

    /// A scratch folder that is removed when dropped.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("cielr-test-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        pub fn context(&self) -> ToolContext {
            ToolContext {
                cwd: self.0.clone(),
                output_dir: self.0.join("session.out"),
                commands: super::background::Commands::default(),
                parent_output_dirs: Vec::new(),
            }
        }

        pub fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs the tool named `name` in `ctx` with `arguments`.
    pub async fn call(name: &str, arguments: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        super::run(
            super::Input::parse(super::find(name), &arguments.to_string()),
            "call_1",
            ctx,
            &CancelSignal::default(),
        )
        .await
    }

    /// The text of a result's first content block.
    pub fn text(output: &ToolOutput) -> &str {
        match &output.content[0] {
            super::Content::Text(text) => text,
            super::Content::Image { .. } => panic!("expected text, got an image"),
        }
    }

    pub fn write_file(path: &Path, bytes: impl AsRef<[u8]>) {
        std::fs::write(path, bytes).unwrap();
    }

    /// Makes a pipe at `path`.
    #[cfg(unix)]
    pub fn make_pipe(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` ends with a NUL and outlives the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    /// What `work` returns, on a thread of its own, since nothing can stop one that waits for a pipe.
    #[cfg(unix)]
    pub fn in_time<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(work());
        });
        result
            .recv_timeout(Duration::from_secs(20))
            .expect("the work took too long")
    }

    /// The process id the OS knows a shell's `$$` or `$!` by, as shell text.
    pub fn os_pid(shell_pid: &str) -> String {
        match cfg!(windows) {
            true => format!("$(cat /proc/{shell_pid}/winpid)"),
            false => shell_pid.to_owned(),
        }
    }

    /// `path` as a shell command can name it without quotes.
    pub fn in_shell(path: &Path) -> String {
        path.to_str().unwrap().replace('\\', "/")
    }

    /// `path` as a JSON string holds it.
    pub fn in_json(path: &Path) -> String {
        path.to_str().unwrap().replace('\\', r"\\")
    }

    /// Makes `link` lead to `target`. `false` when Windows does not let this user make links.
    #[cfg(windows)]
    pub fn make_link(target: &Path, link: &Path) -> bool {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
        let made = match link.parent().unwrap().join(target).is_dir() {
            true => symlink_dir(target, link),
            false => symlink_file(target, link),
        };
        match made {
            Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                println!("skipped, since this user may not make links");
                false
            }
            made => made.is_ok() || panic!("{made:?}"),
        }
    }

    /// `path`, which is on a drive, by the drive's network share on this PC.
    #[cfg(windows)]
    pub fn over_network(path: &Path) -> PathBuf {
        let (drive, rest) = path.to_str().unwrap().split_at(2);
        format!(r"\\localhost\{}${rest}", &drive[..1]).into()
    }

    /// Makes `link` lead to the folder `target`. On Windows a junction, which any user may make.
    pub fn link_folder(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            // `mklink` takes a `/` for a switch.
            let [link, target] = [link, target].map(|path| path.components().collect::<PathBuf>());
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    /// Whether `pid` is gone.
    #[cfg(windows)]
    pub fn dead(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: plain Win32 calls on a handle this function owns.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if process.is_null() {
                return true;
            }
            let ended = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
            CloseHandle(process);
            ended
        }
    }

    /// When `pid` started, in 100 ns steps from 1601. `None` when it is gone or not ours to ask.
    #[cfg(windows)]
    pub fn created(pid: u32) -> Option<u64> {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let mut times = [FILETIME::default(); 4];
        let [created, ended, kernel, user] = &mut times;
        // SAFETY: plain Win32 calls on a handle this function owns.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            GetProcessTimes(process, created, ended, kernel, user);
            CloseHandle(process);
        }
        Some(u64::from(times[0].dwHighDateTime) << 32 | u64::from(times[0].dwLowDateTime))
    }

    /// Whether `pid` is gone or a zombie waiting to be reaped.
    #[cfg(unix)]
    pub fn dead(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit(") ")
                .next()
                .is_some_and(|rest| rest.starts_with('Z')),
        }
    }

    /// Waits until `pid` is gone, for a process whose group was killed: only the group's leader is
    /// waited for, and the others still need a processor to end.
    pub async fn gone(pid: u32) {
        let ends = async {
            while !dead(pid) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(5), ends).await;
        assert!(ended.is_ok(), "process {pid} still runs");
    }

    /// Numbers that are the same in every run.
    pub struct Numbers(pub u64);

    impl Numbers {
        pub fn below(&mut self, end: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as usize % end
        }

        pub fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.below(from.len())]
        }
    }
}
