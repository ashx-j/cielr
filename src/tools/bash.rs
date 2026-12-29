//! `bash`: one shell command, contained by `proc.rs`.
//!
//! The result is the last `TOOL_RESULT_MAX_LINES` lines or `TOOL_RESULT_MAX_BYTES` of the output,
//! with non-UTF-8 bytes replaced. When that cuts anything, it names a log under `output_dir`
//! (mode 0600), which holds the full output up to `limits::COMMAND_OUTPUT_MAX_BYTES`; past that
//! the output is still read, so the command can finish, and dropped. Memory holds only the last
//! `TAIL_BYTES`. The file is made when they no longer hold all of the output, or at the end of a
//! shorter one that is cut.
//!
//! A timeout (counted from the start) or a cancel kills the command's process group. When the
//! shell exits by itself, processes it left running in the background are not killed, and the
//! result keeps reading their output until it stays quiet for `PIPE_GRACE`, the pipes close, or
//! the timeout or a cancel comes. A timeout or cancel then keeps the shell's exit code and adds
//! a line saying the output was cut short.
//!
//! With `background` the command starts in [`super::background`] and the call returns at once.

use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use memchr::memchr;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use tokio::time::Instant;

use super::background::readable;
use super::output::{Counts, Order, OutputFile, Pipes, TAIL_BYTES, push_tail};
use super::saved::output_path;
use super::shell::{self, CommandFile};
use super::{CancelSignal, Content, Show, ToolContext, ToolOutput};
use crate::engine::on_heap;
use crate::limits::{BASH_DEFAULT_TIMEOUT, BASH_MAX_TIMEOUT, LIVE_OUTPUT_BYTES, LIVE_OUTPUT_EVERY};
use crate::proc;
use crate::unread;

/// How long the output may stay quiet after the shell exited before the result stops reading,
/// when a process it started in the background still holds the pipes. Each chunk restarts it,
/// as lunR does since pi#5303.
pub const PIPE_GRACE: Duration = Duration::from_millis(200);

/// Bytes read from a command at once, what a pipe on Linux holds unless someone changed its size.
const READ_BYTES: usize = 64 * 1024;

// `Sink::push` never drops a byte the file doesn't have.
const _: () = assert!(READ_BYTES <= TAIL_BYTES);

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
}

/// What stopped the reading of a command's output before its pipes closed.
enum Stop {
    /// The timeout, in seconds.
    Timeout(f64),
    Cancel,
}

pub async fn run(
    args: Args,
    call_id: &str,
    ctx: &ToolContext,
    cancel: &CancelSignal,
    show: Show<'_>,
) -> Result<ToolOutput, String> {
    let timeout = time_limit(&args)?;
    if args.background == Some(true) {
        let commands = &ctx.commands;
        // Not a part of the code that every other command runs.
        return on_heap(commands.start(&args.command, timeout, call_id, ctx)).await;
    }
    let timeout = timeout.unwrap_or(BASH_DEFAULT_TIMEOUT);
    let output_path = output_path(&ctx.output_dir, call_id);
    let (command, _command_file) = match command(&args.command, ctx, &output_path).await {
        Ok(command) => command,
        Err(error) => return Ok(launch_error(error)),
    };
    let mut child = match proc::spawn(command) {
        Ok(child) => child,
        Err(error) => return Ok(launch_error(could_not_start(error, &ctx.cwd).await)),
    };
    let mut sink = Sink {
        path: &output_path,
        file: Saved::NotYet,
        tail: VecDeque::new(),
        unsaved: 0,
        counts: Counts::default(),
    };
    let group = child.id();
    let mut pipes = Pipes::of(&mut child, READ_BYTES, Order::InTurns);
    let deadline = tokio::time::sleep(timeout);
    let show_due = tokio::time::sleep(LIVE_OUTPUT_EVERY);
    tokio::pin!(deadline, show_due);
    let mut exited = None;
    let mut quiet_since = Instant::now();
    let mut has_new = false;

    let stop = loop {
        if exited.is_some() && pipes.are_closed() {
            break None;
        }
        tokio::select! {
            bytes = pipes.next(), if !pipes.are_closed() => if let Some(bytes) = bytes {
                sink.push(bytes).await;
                quiet_since = Instant::now();
                has_new = true;
            },
            status = child.wait(), if exited.is_none() => {
                let status = status.map_err(|e| format!("Could not wait for bash: {e}"))?;
                exited = Some(status);
                quiet_since = Instant::now();
            }
            () = &mut show_due, if has_new && show.is_some() => {
                // The next one replaces it, so a slow client gets fewer.
                if unread::CLIENT.is_up_to_date() {
                    show.expect("checked above")(&sink.last_lines());
                    has_new = false;
                }
                show_due.as_mut().reset(Instant::now() + LIVE_OUTPUT_EVERY);
            }
            () = quiet_until(quiet_since + PIPE_GRACE), if exited.is_some() => break None,
            () = &mut deadline => break Some(Stop::Timeout(timeout.as_secs_f64())),
            () = cancel.cancelled() => break Some(Stop::Cancel),
        }
    };
    // Processes the command left running in the background (`&`) differ by platform once the
    // shell exited by itself. On Linux they are not killed: the shell was reaped, so its group
    // id may already name another group. They keep running until they next write, when the
    // closed pipe ends them with SIGPIPE. On Windows dropping `child` closes its job, which ends
    // them.
    if exited.is_none() {
        child.kill_group();
        let _ = child.wait().await;
    }
    drop(child);
    if let Some(group) = group {
        ctx.commands.left(group, &args.command);
    }
    Ok(sink.finish(exited, stop).await)
}

/// Ends at `end`. The timer is made at the first poll, so a wait that is never polled costs none.
async fn quiet_until(end: Instant) {
    tokio::time::sleep_until(end).await;
}

/// The call's `timeout`, if it has one.
fn time_limit(args: &Args) -> Result<Option<Duration>, String> {
    let Some(seconds) = args.timeout.as_ref().and_then(Number::as_f64) else {
        return Ok(None);
    };
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|t| !t.is_zero() && *t <= BASH_MAX_TIMEOUT)
        .map(Some)
        .ok_or_else(|| {
            format!(
                "Invalid timeout: must be more than 0 and at most {} seconds",
                BASH_MAX_TIMEOUT.as_secs()
            )
        })
}

/// `script` as a shell command in `cwd`, with no input and its output piped. Keep the file until
/// the command ended.
pub async fn command(
    script: &str,
    ctx: &ToolContext,
    output_path: &Path,
) -> Result<(Command, CommandFile), String> {
    let (mut command, file) = shell::command(script, output_path).await?;
    command
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if ctx.commands.t3_code() {
        // Its tools come over MCP, where cielR asks before a call.
        let names = std::env::vars_os().map(|(name, _)| name);
        names
            .filter(|name| name.to_str().is_some_and(proc::is_t3_session_env))
            .for_each(|name| {
                command.env_remove(name);
            });
    }
    Ok((command, file))
}

/// Why no shell runs in `cwd`.
pub async fn could_not_start(error: std::io::Error, cwd: &Path) -> String {
    if tokio::fs::metadata(cwd).await.is_ok_and(|m| m.is_dir()) {
        return format!("Could not start bash: {error}");
    }
    format!(
        "Working directory does not exist: {}\nCannot execute bash commands.",
        cwd.display()
    )
}

fn launch_error(message: String) -> ToolOutput {
    ToolOutput {
        raw_output: Some(serde_json::json!({ "exitCode": null })),
        ..super::failure(message)
    }
}

/// The tail kept for the result, and a file for an output that is cut.
struct Sink<'a> {
    path: &'a Path,
    file: Saved,
    tail: VecDeque<u8>,
    /// The last bytes of `tail`, which the file doesn't have.
    unsaved: usize,
    counts: Counts,
}

enum Saved {
    NotYet,
    In(OutputFile),
    /// The file could not be made or written.
    Nowhere,
}

impl Sink<'_> {
    async fn push(&mut self, bytes: &[u8]) {
        self.counts.add(bytes);
        if self.unsaved + bytes.len() > TAIL_BYTES {
            self.save().await;
        }
        push_tail(&mut self.tail, bytes);
        self.unsaved += bytes.len();
    }

    /// Writes what the file doesn't have.
    async fn save(&mut self) {
        if let Saved::NotYet = self.file {
            let opened = OutputFile::open(self.path).await;
            self.file = opened.map_or(Saved::Nowhere, Saved::In);
        }
        if let Saved::In(file) = &mut self.file {
            let tail = self.tail.make_contiguous();
            file.save(&tail[tail.len() - self.unsaved..]).await;
            if file.failed {
                self.file = Saved::Nowhere;
            }
        }
        self.unsaved = 0;
    }

    /// The last `LIVE_OUTPUT_BYTES`, from the start of a line on if one starts there.
    fn last_lines(&self) -> String {
        let cut = self.tail.len().saturating_sub(LIVE_OUTPUT_BYTES);
        let last: Vec<u8> = self.tail.range(cut..).copied().collect();
        let line = memchr(b'\n', &last).map(|newline| newline + 1);
        let start = line.filter(|start| cut > 0 && *start < last.len());
        readable(&last[start.unwrap_or(0)..])
    }

    /// Builds the result. `exited` is the shell's status, `None` when it was killed; `stop` is
    /// what cut the reading short.
    async fn finish(mut self, exited: Option<ExitStatus>, stop: Option<Stop>) -> ToolOutput {
        let (mut text, cut) = self
            .counts
            .show(self.tail.make_contiguous(), Some(self.path));
        if cut {
            self.save().await;
        }
        let path = match &mut self.file {
            Saved::In(file) if cut => Some(file.path.keep()),
            _ => None,
        };
        if cut && path.as_deref() != Some(self.path) {
            (text, _) = self
                .counts
                .show(self.tail.make_contiguous(), path.as_deref());
        }

        let (exit_code, status) = match exited {
            Some(status) => match (status.code(), signal(status)) {
                (Some(0), _) => (Some(0), None),
                (_, Some(signal)) => (None, Some(format!("Command terminated by signal {signal}"))),
                (Some(code), _) => (Some(code), Some(format!("Command exited with code {code}"))),
                (None, None) => (None, Some("Command terminated without an exit code".into())),
            },
            None => (None, None),
        };
        let mut is_error = status.is_some();
        let stopped = match stop {
            Some(Stop::Timeout(seconds)) if exited.is_none() => {
                is_error = true;
                Some(format!("Command timed out after {seconds} seconds"))
            }
            Some(Stop::Timeout(seconds)) => Some(format!(
                "[The command exited, but a process it started in the background kept writing. Output stopped at the {seconds} second timeout.]"
            )),
            Some(Stop::Cancel) => {
                is_error = true;
                Some("Command aborted".into())
            }
            None => None,
        };
        for line in [status, stopped].into_iter().flatten() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&line);
        }
        if text.is_empty() {
            text = "(no output)".into();
        }
        let mut raw_output = serde_json::json!({ "exitCode": exit_code });
        if let Some(path) = path {
            raw_output["outputPath"] = path.display().to_string().into();
        }
        ToolOutput {
            content: vec![Content::Text(text)],
            is_error,
            raw_output: Some(raw_output),
            ..ToolOutput::default()
        }
    }
}

/// The code a shell exited with, `None` when a signal ended it.
pub fn exit_code(status: ExitStatus) -> Option<i32> {
    status.code().filter(|_| signal(status).is_none())
}

#[cfg(unix)]
fn signal(status: ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}

/// Git Bash exits with 256 times the signal that ended it. Its own exit codes stay below 256.
#[cfg(windows)]
fn signal(status: ExitStatus) -> Option<i32> {
    let code = status.code()?;
    (code % 256 == 0 && (1..=64).contains(&(code / 256))).then_some(code / 256)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::json;

    use super::PIPE_GRACE;
    use crate::tools::test_support::{Scratch, call, dead, in_shell, os_pid, run_test, text};
    use crate::tools::{CancelSignal, Input, find, run};

    #[test]
    fn an_interrupt_kills_the_whole_process_group() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let pid_file = scratch.path("grandchild.pid");
            let command = format!(
                "sleep 300 & echo {} > {}; wait",
                os_pid("$!"),
                in_shell(&pid_file)
            );
            let cancel = CancelSignal::default();
            let arguments = json!({ "command": command }).to_string();
            let input = Input::parse(find("bash"), &arguments);
            let call = run(input, "call_1", &ctx, &cancel);
            let interrupt = async {
                while std::fs::read_to_string(&pid_file).map_or(true, |s| !s.ends_with('\n')) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                cancel.cancel();
            };
            let (out, ()) = tokio::join!(call, interrupt);
            assert!(out.is_error);
            assert_eq!(text(&out), "Command aborted");
            assert_eq!(out.raw_output, Some(json!({ "exitCode": null })));

            let grandchild: u32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            while !dead(grandchild) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }

    #[test]
    fn a_timeout_kills_the_command() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let args = json!({ "command": "sleep 30", "timeout": 1 });
            let out = call("bash", args, &scratch.context()).await;
            assert!(out.is_error);
            assert_eq!(text(&out), "Command timed out after 1 seconds");
            assert_eq!(out.raw_output, Some(json!({ "exitCode": null })));
        });
    }

    #[test]
    fn the_timeout_counts_from_the_start_while_output_flows() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let args =
                json!({ "command": "while true; do echo tick; sleep 0.2; done", "timeout": 3 });
            let out = call("bash", args, &scratch.context()).await;
            let end = "tick\n\nCommand timed out after 3 seconds";
            assert!(text(&out).ends_with(end), "{}", text(&out));
        });
    }

    #[test]
    fn a_shell_a_signal_ended_has_no_exit_code() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let args = json!({ "command": "kill -9 $$" });
            let out = call("bash", args, &scratch.context()).await;
            assert_eq!(text(&out), "Command terminated by signal 9");
            assert_eq!(out.raw_output, Some(json!({ "exitCode": null })));
        });
    }

    #[test]
    fn a_long_command_runs_to_its_last_line_and_leaves_no_file() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let line = "0123456789 \\ \"q\" $x\n";
            let body = line.repeat(20_000 / line.len());
            let command = format!("cat >long.txt <<'E'\n{body}E\nwc -c <long.txt; exit 3");
            let out = call("bash", json!({ "command": command }), &ctx).await;
            let expected = format!("{}\n\nCommand exited with code 3", body.len());
            assert_eq!(text(&out).trim_start(), expected);
            let files = std::fs::read_dir(&ctx.output_dir).into_iter().flatten();
            assert_eq!(files.count(), 0);
        });
    }

    #[test]
    fn a_timeout_out_of_range_names_the_range() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            for timeout in [json!(0), json!(-1), json!(2_147_484), json!(1e300)] {
                let args = json!({ "command": "true", "timeout": timeout });
                let out = call("bash", args, &scratch.context()).await;
                assert!(out.is_error);
                assert_eq!(
                    text(&out),
                    "Invalid timeout: must be more than 0 and at most 2147483 seconds"
                );
            }
        });
    }

    /// Waits until cielR has reaped the shell that wrote its process id to `file`.
    async fn shell_exited(file: &Path) {
        let reaped = |pid: &str| {
            let pid = pid.trim().parse().unwrap();
            dead(pid) && !Path::new(&format!("/proc/{pid}")).exists()
        };
        while !std::fs::read_to_string(file).is_ok_and(|pid| pid.ends_with('\n') && reaped(&pid)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    // The loops below never pause: a `sleep` in one can take longer than `PIPE_GRACE` on a busy
    // machine, and then the reading ends.

    #[test]
    fn output_after_the_shell_exits_is_read_while_it_keeps_coming() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let command = format!(
                "(until [ -e go ]; do echo tick; done; echo last) & echo {} > shell",
                os_pid("$$")
            );
            let release = async {
                shell_exited(&scratch.path("shell")).await;
                tokio::time::sleep(PIPE_GRACE * 2).await;
                std::fs::write(scratch.path("go"), "").unwrap();
            };
            let (out, ()) =
                tokio::join!(call("bash", json!({ "command": command }), &ctx), release);
            assert!(!out.is_error, "{}", text(&out));
            assert!(text(&out).contains("tick\nlast"), "{}", text(&out));
        });
    }

    #[test]
    fn the_timeout_ends_the_reading_after_the_shell_exited() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let args = json!({ "command": "(while true; do echo tick; done) &", "timeout": 2 });
            let out = call("bash", args, &scratch.context()).await;
            assert!(!out.is_error, "{}", text(&out));
            assert!(text(&out).ends_with(
                "\n\n[The command exited, but a process it started in the background kept writing. Output stopped at the 2 second timeout.]"
            ));
            assert_eq!(out.raw_output.unwrap()["exitCode"], 0);
        });
    }

    #[test]
    fn a_cancel_after_the_shell_exited_keeps_its_exit_code() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let cancel = CancelSignal::default();
            let command = format!(
                "(while true; do echo tick; done) & echo {} > shell; exit 3",
                os_pid("$$")
            );
            let arguments = json!({ "command": command }).to_string();
            let input = Input::parse(find("bash"), &arguments);
            let call = run(input, "call_1", &ctx, &cancel);
            let interrupt = async {
                shell_exited(&scratch.path("shell")).await;
                // Windows tells cielR of the exit from another thread, so let it read on.
                let output = ctx.output_dir.join("call_1.log");
                let read = || std::fs::metadata(&output).map_or(0, |file| file.len());
                let enough = read() + 256 * 1024;
                while read() < enough {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                cancel.cancel();
            };
            let (out, ()) = tokio::join!(call, interrupt);
            assert!(out.is_error);
            assert!(
                text(&out).ends_with("\n\nCommand exited with code 3\n\nCommand aborted"),
                "{}",
                text(&out)
            );
            assert_eq!(out.raw_output.unwrap()["exitCode"], 3);
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_command_reads_no_stdin() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let args = json!({ "command": "readlink /proc/self/fd/0" });
            let out = call("bash", args, &scratch.context()).await;
            assert_eq!(text(&out), "/dev/null");
        });
    }

    #[test]
    fn a_result_keeps_the_last_2000_lines() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let out = call("bash", json!({ "command": "seq 3000" }), &ctx).await;
            let path = ctx.output_dir.join("call_1.log");
            assert!(text(&out).starts_with("1001\n1002\n"));
            assert!(text(&out).ends_with(&format!(
                "\n3000\n\n[Showing lines 1001-3000 of 3000. Full output: {}]",
                path.display()
            )));
        });
    }

    #[test]
    fn a_last_line_over_100_kb_shows_its_end() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let command = "head -c 204800 /dev/zero | tr '\\0' a; echo";
            let out = call("bash", json!({ "command": command }), &ctx).await;
            let path = ctx.output_dir.join("call_1.log");
            let limit = crate::limits::TOOL_RESULT_MAX_BYTES;
            assert_eq!(
                text(&out),
                format!(
                    "{}\n\n[Showing last 50.0KB of line 1 (line is 200.0KB). Full output: {}]",
                    "a".repeat(limit),
                    path.display()
                )
            );
        });
    }

    #[test]
    fn a_result_over_50_kb_is_cut_and_names_the_full_output() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            // 1,000 lines of 100 bytes: the byte limit is hit before the line limit.
            let args =
                json!({ "command": "for i in $(seq 1000); do printf '%099d\\n' $i; done; exit 3" });
            let out = call("bash", args, &ctx).await;
            let path = ctx.output_dir.join("call_1.log");
            assert!(out.is_error);
            assert!(text(&out).len() < crate::limits::TOOL_RESULT_MAX_BYTES + 300);
            assert!(text(&out).ends_with(&format!(
                "\n\n[Showing lines 489-1000 of 1000 (50.0KB limit). Full output: {}]\n\nCommand exited with code 3",
                path.display()
            )));
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 100_000);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode(&path), 0o600);
                assert_eq!(mode(&ctx.output_dir), 0o700);
            }
            assert_eq!(
                out.raw_output,
                Some(json!({ "exitCode": 3, "outputPath": path.display().to_string() }))
            );

            // Output that fits is returned whole and makes no file.
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let out = call("bash", json!({ "command": "printf 'a\\xffb'" }), &ctx).await;
            assert_eq!(text(&out), "a\u{FFFD}b");
            assert!(!ctx.output_dir.join("call_1.log").exists());
        });
    }

    #[test]
    fn a_file_holds_every_byte_of_an_output_that_memory_does_not() {
        run_test(Duration::from_secs(10), async {
            // `TAIL_BYTES` lie between the first 2.
            for lines in [18_000, 19_000, 60_000] {
                let scratch = Scratch::new();
                let ctx = scratch.context();
                let command = format!("seq {lines} | tee all");
                call("bash", json!({ "command": command }), &ctx).await;
                let [file, all] = [ctx.output_dir.join("call_1.log"), scratch.path("all")]
                    .map(|path| std::fs::read(path).unwrap());
                assert!(file == all, "{lines}");
            }
        });
    }

    #[test]
    fn stderr_cannot_split_a_character_in_the_result_or_file() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            for width in [32767, super::READ_BYTES - 1] {
                let command = format!(r"printf '%0{width}d\303' 0; printf E >&2; printf '\251'");
                let out = call("bash", json!({ "command": command }), &ctx).await;
                assert!(text(&out).contains('é'));
                let file = out.raw_output.as_ref().unwrap()["outputPath"].as_str();
                let all = match file {
                    Some(path) => std::fs::read_to_string(path).unwrap(),
                    None => text(&out).to_owned(),
                };
                assert_eq!(all.len(), width + 3);
                assert_eq!(all.replace('E', ""), format!("{}é", "0".repeat(width)));
            }
        });
    }

    #[test]
    fn failed_writes_keep_the_command_result_without_advertising_a_log() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let path = scratch.path("output.log");
            for fail_early in [false, true] {
                let (_, pending) = crate::tools::saved::create(&path).unwrap();
                let read_only = std::fs::File::open(&path).unwrap();
                let file = super::OutputFile::new(read_only, pending);
                let mut sink = super::Sink {
                    path: &path,
                    file: super::Saved::In(file),
                    tail: Default::default(),
                    unsaved: 0,
                    counts: Default::default(),
                };
                sink.push(&vec![b'\n'; 2001]).await;
                if fail_early {
                    sink.save().await;
                }
                sink.push(b"last").await;
                let out = sink
                    .finish(Some(std::process::ExitStatus::default()), None)
                    .await;
                assert!(!out.is_error);
                assert_eq!(out.raw_output, Some(json!({ "exitCode": 0 })));
                assert!(text(&out).contains("last\n\n[Showing"));
                assert!(text(&out).ends_with("The rest could not be saved.]"));
                assert!(!path.exists());
            }
        });
    }

    #[test]
    fn a_cut_result_without_a_file_says_so() {
        run_test(Duration::from_secs(10), async {
            for (lines, notice) in [
                (3000, "[Showing lines 1001-3000 of 3000."),
                (90_000, "[Showing lines 88001-90000 of 90000."),
            ] {
                let scratch = Scratch::new();
                let ctx = scratch.context();
                std::fs::create_dir_all(ctx.output_dir.join("call_1.log")).unwrap();
                let command = json!({ "command": format!("seq {lines}") });
                let out = call("bash", command, &ctx).await;
                assert!(!out.is_error);
                let end = format!("\n{lines}\n\n{notice} The rest could not be saved.]");
                assert!(text(&out).ends_with(&end), "{}", text(&out));
                assert_eq!(out.raw_output, Some(json!({ "exitCode": 0 })));
            }
        });
    }

    #[test]
    fn a_folder_that_is_gone_is_named() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let mut ctx = scratch.context();
            ctx.cwd = scratch.path("gone");
            for background in [false, true] {
                let args = json!({ "command": "true", "background": background });
                let out = call("bash", args, &ctx).await;
                assert!(out.is_error);
                if !background {
                    assert_eq!(out.raw_output, Some(json!({ "exitCode": null })));
                }
                assert_eq!(
                    std::fs::read_dir(&ctx.output_dir)
                        .into_iter()
                        .flatten()
                        .count(),
                    0
                );
                assert_eq!(
                    text(&out),
                    format!(
                        "Working directory does not exist: {}\nCannot execute bash commands.",
                        ctx.cwd.display()
                    )
                );
            }
        });
    }

    #[test]
    fn output_past_50_mib_is_drained_and_not_saved() {
        run_test(Duration::from_secs(60), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let limit = crate::limits::COMMAND_OUTPUT_MAX_BYTES;
            let command = format!(
                "head -c {} /dev/zero | tr '\\0' 'a'; echo; echo done",
                limit + 1024 * 1024
            );
            let out = call("bash", json!({ "command": command }), &ctx).await;
            assert!(!out.is_error, "{}", text(&out));
            assert!(
                text(&out).starts_with("done\n\n[Showing lines 2-2 of 2 (50.0KB limit)"),
                "{}",
                text(&out)
            );
            assert!(text(&out).ends_with("[The file holds the first 50.0MB only.]"));
            let path = ctx.output_dir.join("call_1.log");
            assert_eq!(std::fs::metadata(path).unwrap().len(), limit);
        });
    }
}
