//! `bash`: one shell command, contained by `proc.rs`, its output streamed to a file.
//!
//! The full output goes to `<output_dir>/<call id>.log` (mode 0600) as it arrives, up to
//! `limits::COMMAND_OUTPUT_MAX_BYTES`; past that the output is still read, so the command can
//! finish, and dropped. Memory holds only the last `2 * TOOL_RESULT_MAX_BYTES` of output. The
//! result is the last `TOOL_RESULT_MAX_LINES` lines or `TOOL_RESULT_MAX_BYTES`, with non-UTF-8
//! bytes replaced and the file's path when anything was cut. When nothing was cut the file is
//! removed.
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
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use memchr::memchr;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use tokio::process::Command;
use tokio::time::Instant;

use super::background::readable;
use super::output::{Counts, Order, OutputFile, Pipes, push_tail};
use super::saved::output_path;
use super::shell::{self, CommandFile};
use super::{CancelSignal, Content, Show, ToolContext, ToolOutput};
use crate::limits::{BASH_DEFAULT_TIMEOUT, BASH_MAX_TIMEOUT, LIVE_OUTPUT_BYTES, LIVE_OUTPUT_EVERY};
use crate::proc;
use crate::unread;

/// How long the output may stay quiet after the shell exited before the result stops reading,
/// when a process it started in the background still holds the pipes. Each chunk restarts it,
/// as lunR does since pi#5303.
pub const PIPE_GRACE: Duration = Duration::from_millis(200);

/// Bytes read from a command at once, what a pipe on Linux holds unless someone changed its size.
const READ_BYTES: usize = 64 * 1024;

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
        return commands.start(&args.command, timeout, call_id, ctx).await;
    }
    let timeout = timeout.unwrap_or(BASH_DEFAULT_TIMEOUT);
    let output_path = output_path(&ctx.output_dir, call_id);
    let (command, _command_file) = command(&args.command, &ctx.cwd, &output_path).await?;
    let mut sink = Sink {
        file: OutputFile::open(&ctx.output_dir, &output_path).await?,
        tail: VecDeque::new(),
        counts: Counts::default(),
    };
    let mut child = proc::spawn(command).map_err(could_not_start)?;
    let group = child.id();
    let mut pipes = Pipes::of(&mut child, READ_BYTES, Order::InTurns);
    let deadline = tokio::time::sleep(timeout);
    let grace = tokio::time::sleep(PIPE_GRACE);
    let show_due = tokio::time::sleep(LIVE_OUTPUT_EVERY);
    tokio::pin!(deadline, grace, show_due);
    let mut exited = None;
    let mut has_new = false;

    let stop = loop {
        if exited.is_some() && pipes.are_closed() {
            break None;
        }
        tokio::select! {
            bytes = pipes.next(), if !pipes.are_closed() => if let Some(bytes) = bytes {
                sink.push(bytes).await;
                has_new = true;
                grace.as_mut().reset(Instant::now() + PIPE_GRACE);
            },
            status = child.wait(), if exited.is_none() => {
                let status = status.map_err(|e| format!("Could not wait for bash: {e}"))?;
                exited = Some(status);
                grace.as_mut().reset(Instant::now() + PIPE_GRACE);
            }
            () = &mut show_due, if has_new && show.is_some() => {
                // The next one replaces it, so a slow client gets fewer.
                if unread::CLIENT.is_up_to_date() {
                    show.expect("checked above")(&sink.last_lines());
                    has_new = false;
                }
                show_due.as_mut().reset(Instant::now() + LIVE_OUTPUT_EVERY);
            }
            () = &mut grace, if exited.is_some() => break None,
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
    Ok(sink.finish(exited, stop, &output_path).await)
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
    cwd: &Path,
    output_path: &Path,
) -> Result<(Command, CommandFile), String> {
    if !tokio::fs::metadata(cwd).await.is_ok_and(|m| m.is_dir()) {
        return Err(format!(
            "Working directory does not exist: {}\nCannot execute bash commands.",
            cwd.display()
        ));
    }
    let (mut command, file) = shell::command(script, output_path).await?;
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok((command, file))
}

pub fn could_not_start(error: std::io::Error) -> String {
    format!("Could not start bash: {error}")
}

/// Where a command's output goes: the output file, and the tail kept for the result.
struct Sink {
    file: OutputFile,
    tail: VecDeque<u8>,
    counts: Counts,
}

impl Sink {
    async fn push(&mut self, bytes: &[u8]) {
        self.counts.add(bytes);
        self.file.save(bytes).await;
        push_tail(&mut self.tail, bytes);
    }

    /// The last `LIVE_OUTPUT_BYTES`, from the start of a line on if one starts there.
    fn last_lines(&self) -> String {
        let cut = self.tail.len().saturating_sub(LIVE_OUTPUT_BYTES);
        let last: Vec<u8> = self.tail.range(cut..).copied().collect();
        let line = memchr(b'\n', &last).map(|newline| newline + 1);
        let start = line.filter(|start| cut > 0 && *start < last.len());
        readable(&last[start.unwrap_or(0)..])
    }

    /// Builds the result and removes the output file when nothing was cut. `exited` is the
    /// shell's status, `None` when it was killed; `stop` is what cut the reading short.
    async fn finish(
        self,
        exited: Option<ExitStatus>,
        stop: Option<Stop>,
        path: &Path,
    ) -> ToolOutput {
        let (mut text, cut) = self.counts.show(&Vec::from(self.tail), path);
        if !cut {
            drop(self.file);
            let _ = tokio::fs::remove_file(path).await;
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
        if cut {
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
            let call = run(input, "call_1", &ctx, &cancel, None);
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
            assert_eq!(std::fs::read_dir(&ctx.output_dir).unwrap().count(), 0);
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
            let call = run(input, "call_1", &ctx, &cancel, None);
            let interrupt = async {
                shell_exited(&scratch.path("shell")).await;
                // Windows tells cielR of the exit from another thread, so let it read on.
                let output = ctx.output_dir.join("call_1.log");
                let read = || std::fs::metadata(&output).unwrap().len();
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

            // Output that fits is returned whole, and its file is removed.
            let out = call("bash", json!({ "command": "printf 'a\\xffb'" }), &ctx).await;
            assert_eq!(text(&out), "a\u{FFFD}b");
            assert!(!path.exists());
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
