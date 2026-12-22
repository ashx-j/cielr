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

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Number;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use super::saved::output_path;
use super::shell;
use super::truncate::{self, format_size};
use super::{CancelSignal, Content, ToolContext, ToolOutput};
use crate::limits::{
    BASH_DEFAULT_TIMEOUT, BASH_MAX_TIMEOUT, COMMAND_OUTPUT_MAX_BYTES, TOOL_RESULT_MAX_BYTES,
    TOOL_RESULT_MAX_LINES,
};
use crate::{proc, session};

/// How long the output may stay quiet after the shell exited before the result stops reading,
/// when a process it started in the background still holds the pipes. Each chunk restarts it,
/// as lunR does since pi#5303.
const PIPE_GRACE: Duration = Duration::from_millis(200);

/// Output kept in memory to build the result from.
const TAIL_BYTES: usize = 2 * TOOL_RESULT_MAX_BYTES;

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Number>,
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
) -> Result<ToolOutput, String> {
    let timeout = match args.timeout.as_ref().and_then(Number::as_f64) {
        None => BASH_DEFAULT_TIMEOUT,
        Some(seconds) => Duration::try_from_secs_f64(seconds)
            .ok()
            .filter(|t| !t.is_zero() && *t <= BASH_MAX_TIMEOUT)
            .ok_or_else(|| {
                format!(
                    "Invalid timeout: must be more than 0 and at most {} seconds",
                    BASH_MAX_TIMEOUT.as_secs()
                )
            })?,
    };
    if !tokio::fs::metadata(&ctx.cwd)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return Err(format!(
            "Working directory does not exist: {}\nCannot execute bash commands.",
            ctx.cwd.display()
        ));
    }
    let output_path = output_path(&ctx.output_dir, call_id);
    let (mut command, _command_file) = shell::command(&args.command, &output_path).await?;
    let mut sink = Sink::open(&ctx.output_dir, &output_path).await?;

    command
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = proc::spawn(command).map_err(|e| format!("Could not start bash: {e}"))?;
    let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
    let (mut out_buffer, mut err_buffer) = (vec![0; 32 * 1024], vec![0; 32 * 1024]);
    let deadline = tokio::time::sleep(timeout);
    let grace = tokio::time::sleep(PIPE_GRACE);
    tokio::pin!(deadline, grace);
    let mut exited = None;

    let stop = loop {
        if let (Some(_), None, None) = (exited, &stdout, &stderr) {
            break None;
        }
        tokio::select! {
            n = read(&mut stdout, &mut out_buffer), if stdout.is_some() => match n {
                0 => stdout = None,
                n => {
                    sink.push(&out_buffer[..n]).await;
                    grace.as_mut().reset(Instant::now() + PIPE_GRACE);
                }
            },
            n = read(&mut stderr, &mut err_buffer), if stderr.is_some() => match n {
                0 => stderr = None,
                n => {
                    sink.push(&err_buffer[..n]).await;
                    grace.as_mut().reset(Instant::now() + PIPE_GRACE);
                }
            },
            status = child.wait(), if exited.is_none() => {
                let status = status.map_err(|e| format!("Could not wait for bash: {e}"))?;
                exited = Some(status);
                grace.as_mut().reset(Instant::now() + PIPE_GRACE);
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
    Ok(sink.finish(exited, stop, &output_path).await)
}

/// Reads from a pipe that is still open; 0 at its end or on an error.
async fn read(pipe: &mut Option<impl AsyncRead + Unpin>, buffer: &mut [u8]) -> usize {
    match pipe {
        Some(pipe) => pipe.read(buffer).await.unwrap_or(0),
        None => 0,
    }
}

/// Where a command's output goes: the output file, and the tail kept for the result.
struct Sink {
    file: tokio::fs::File,
    saved: u64,
    tail: VecDeque<u8>,
    total: u64,
    newlines: u64,
    ends_with_newline: bool,
    /// Bytes of the line not yet ended by a newline.
    open_line: u64,
    /// Bytes of the line the last newline ended.
    ended_line: u64,
}

impl Sink {
    /// Makes `dir` (mode 0700) and opens the output file at `path` (mode 0600).
    async fn open(dir: &Path, path: &Path) -> Result<Sink, String> {
        let fail = |e: std::io::Error| format!("Could not create {}: {e}", path.display());
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || session::private_dir(&dir))
            .await
            .map_err(|e| fail(e.into()))?
            .map_err(fail)?;
        let mut options = tokio::fs::OpenOptions::from(session::private_file());
        options.write(true).create(true).truncate(true);
        Ok(Sink {
            file: options.open(path).await.map_err(fail)?,
            saved: 0,
            tail: VecDeque::with_capacity(TAIL_BYTES),
            total: 0,
            newlines: 0,
            ends_with_newline: false,
            open_line: 0,
            ended_line: 0,
        })
    }

    async fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.newlines += bytes.iter().filter(|&&b| b == b'\n').count() as u64;
        self.ends_with_newline = bytes.last() == Some(&b'\n');
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(last) => {
                self.ended_line = match bytes[..last].iter().rposition(|&b| b == b'\n') {
                    Some(before) => (last - before - 1) as u64,
                    None => self.open_line + last as u64,
                };
                self.open_line = (bytes.len() - last - 1) as u64;
            }
            None => self.open_line += bytes.len() as u64,
        }
        let room = COMMAND_OUTPUT_MAX_BYTES.saturating_sub(self.saved);
        let keep = &bytes[..bytes.len().min(room as usize)];
        if !keep.is_empty() && self.file.write_all(keep).await.is_ok() {
            self.saved += keep.len() as u64;
        }
        self.tail.extend(bytes);
        if self.tail.len() > TAIL_BYTES {
            self.tail.drain(..self.tail.len() - TAIL_BYTES);
        }
    }

    /// Builds the result and removes the output file when nothing was cut. `exited` is the
    /// shell's status, `None` when it was killed; `stop` is what cut the reading short.
    async fn finish(
        mut self,
        exited: Option<ExitStatus>,
        stop: Option<Stop>,
        path: &Path,
    ) -> ToolOutput {
        let _ = self.file.flush().await;
        let tail = Vec::from(std::mem::take(&mut self.tail));
        // When older output fell out of memory, start at the first whole line kept. When the
        // last line alone fills memory, only its final newline (if any) is in the tail, and the
        // whole tail is kept: the result shows only its last `TOOL_RESULT_MAX_BYTES`.
        let lost_front = self.total > tail.len() as u64;
        let start = if lost_front {
            let body = &tail[..tail.len() - usize::from(self.ends_with_newline)];
            body.iter()
                .position(|&b| b == b'\n')
                .map_or(0, |newline| newline + 1)
        } else {
            0
        };
        let decoded = String::from_utf8_lossy(&tail[start..]);
        let cut = truncate::tail(&decoded, TOOL_RESULT_MAX_LINES, TOOL_RESULT_MAX_BYTES);
        let total_lines = self.newlines + u64::from(self.total > 0 && !self.ends_with_newline);

        let mut text = cut.text.strip_suffix('\n').unwrap_or(cut.text).to_owned();
        let mut output_path = None;
        if cut.truncated || lost_front {
            let full = PathBuf::from(path);
            let shown = full.display();
            let first = total_lines + 1 - cut.output_lines as u64;
            let notice = if cut.last_line_partial {
                let line = if self.ends_with_newline {
                    self.ended_line
                } else {
                    self.open_line
                };
                format!(
                    "[Showing last {} of line {total_lines} (line is {}). Full output: {shown}]",
                    format_size(cut.text.len()),
                    format_size(line as usize)
                )
            } else if cut.by_bytes || (lost_front && !cut.truncated) {
                format!(
                    "[Showing lines {first}-{total_lines} of {total_lines} ({} limit). Full output: {shown}]",
                    format_size(TOOL_RESULT_MAX_BYTES)
                )
            } else {
                format!(
                    "[Showing lines {first}-{total_lines} of {total_lines}. Full output: {shown}]"
                )
            };
            text.push_str("\n\n");
            text.push_str(&notice);
            if self.total > COMMAND_OUTPUT_MAX_BYTES {
                text.push_str(&format!(
                    "\n[The file holds the first {} only.]",
                    format_size(COMMAND_OUTPUT_MAX_BYTES as usize)
                ));
            }
            output_path = Some(full);
        } else {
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
        if let Some(path) = output_path {
            raw_output["outputPath"] = path.display().to_string().into();
        }
        ToolOutput {
            content: vec![Content::Text(text)],
            is_error,
            diff: None,
            raw_output: Some(raw_output),
        }
    }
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
    use std::time::{Duration, Instant};

    use serde_json::json;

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
            let started = Instant::now();
            let args = json!({ "command": "echo started; sleep 30", "timeout": 1 });
            let out = call("bash", args, &scratch.context()).await;
            assert!(started.elapsed() < Duration::from_secs(5));
            assert!(out.is_error);
            assert_eq!(text(&out), "started\n\nCommand timed out after 1 seconds");
            assert_eq!(out.raw_output, Some(json!({ "exitCode": null })));
        });
    }

    #[test]
    fn the_timeout_counts_from_the_start_while_output_flows() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let started = Instant::now();
            let args =
                json!({ "command": "while true; do echo tick; sleep 0.2; done", "timeout": 1 });
            let out = call("bash", args, &scratch.context()).await;
            assert!(started.elapsed() < Duration::from_secs(4));
            assert!(text(&out).ends_with("\n\nCommand timed out after 1 seconds"));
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

    #[test]
    fn output_after_the_shell_exits_is_read_while_it_keeps_coming() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            // The shell exits at once; a background loop writes every 50 ms, past the 200 ms grace.
            let command =
                "echo head; (for i in 1 2 3 4 5 6 7 8; do sleep 0.05; echo tick$i; done) &";
            let out = call("bash", json!({ "command": command }), &ctx).await;
            assert!(!out.is_error, "{}", text(&out));
            assert_eq!(
                text(&out),
                "head\ntick1\ntick2\ntick3\ntick4\ntick5\ntick6\ntick7\ntick8"
            );

            // The timeout still ends the reading, even while output keeps coming.
            let started = Instant::now();
            let command = "(for i in $(seq 60); do echo tick$i; sleep 0.05; done) &";
            let out = call("bash", json!({ "command": command, "timeout": 1 }), &ctx).await;
            assert!(started.elapsed() < Duration::from_millis(2500));
            assert!(!out.is_error, "{}", text(&out));
            assert!(text(&out).starts_with("tick1\n"));
            assert!(!text(&out).contains("tick60"));
            assert!(text(&out).ends_with(
                "\n\n[The command exited, but a process it started in the background kept writing. Output stopped at the 1 second timeout.]"
            ));
            assert_eq!(out.raw_output, Some(json!({ "exitCode": 0 })));
        });
    }

    #[test]
    fn a_cancel_after_the_shell_exited_keeps_its_exit_code() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let cancel = CancelSignal::default();
            let command = "(while true; do echo tick; sleep 0.05; done) & exit 3";
            let arguments = json!({ "command": command }).to_string();
            let input = Input::parse(find("bash"), &arguments);
            let call = run(input, "call_1", &ctx, &cancel);
            let interrupt = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                cancel.cancel();
            };
            let (out, ()) = tokio::join!(call, interrupt);
            assert!(out.is_error);
            assert!(
                text(&out).ends_with("tick\n\nCommand exited with code 3\n\nCommand aborted"),
                "{}",
                text(&out)
            );
            assert_eq!(out.raw_output, Some(json!({ "exitCode": 3 })));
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
