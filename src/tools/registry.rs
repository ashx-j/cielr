//! The tool list the model sees, in one fixed order, and the scheduler that runs one model
//! answer's calls.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use tokio::sync::Semaphore;

use super::{Input, Started, ToolContext};
use crate::limits;

/// Which tool a [`Tool`] is. The engine matches on it where a tool needs special handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolId {
    Read,
    Bash,
    BashOutput,
    BashStop,
    Edit,
    Write,
    Grep,
    Find,
    Ls,
    AskUser,
    TodoWrite,
    ProposePlan,
}

/// One of cielR's own tools, as the model sees it.
#[derive(Debug)]
pub struct Tool {
    pub id: ToolId,
    pub name: &'static str,
    pub description: &'static str,
    /// JSON schema of the arguments, as text. Sent byte for byte, so a thread's prefix stays
    /// cacheable.
    pub parameters: &'static str,
    /// Read-only calls may run at the same time as each other.
    pub read_only: bool,
    /// The ACP tool call `kind` (`reference/contract.md`, "Tool calls").
    pub kind: &'static str,
}

/// Every tool, in the fixed order requests list them. The numbers in the descriptions are the
/// constants in `limits.rs`.
pub static TOOLS: [Tool; 12] = [
    Tool {
        id: ToolId::Read,
        name: "read",
        description: "Read a file. png, jpeg, gif and webp images come back as images. Text stops at 2000 lines or 50KB and says where; continue with offset.",
        parameters: r#"{"type":"object","properties":{"path":{"type":"string","description":"File path, relative or absolute"},"offset":{"type":"integer","description":"First line to read, from 1"},"limit":{"type":"integer","description":"Number of lines to read"}},"required":["path"]}"#,
        read_only: true,
        kind: "read",
    },
    Tool {
        id: ToolId::Bash,
        name: "bash",
        description: "Run a bash command in the working folder. Returns stdout and stderr: the last 2000 lines or 50KB, and the full output's file path when cut. A timeout or interrupt kills the command's process group; a process that daemonizes out of its group is not stopped. With background it returns at once with a task id and the command runs on, also after your turn: for servers, watchers and long jobs. You get a notice when it ends, so never wait or poll for it. It ends when its shell does, and then everything it left running is stopped, so do not add '&'.",
        parameters: r#"{"type":"object","properties":{"command":{"type":"string","description":"Bash command"},"timeout":{"type":"number","description":"Seconds from the start, default 120, or none with background"},"background":{"type":"boolean","description":"Run it in the background"}},"required":["command"]}"#,
        read_only: false,
        kind: "execute",
    },
    Tool {
        id: ToolId::BashOutput,
        name: "bash_output",
        description: "Read what a background command printed so far: the last 2000 lines or 50KB, and how it ended if it has.",
        parameters: r#"{"type":"object","properties":{"taskId":{"type":"string"}},"required":["taskId"]}"#,
        read_only: true,
        kind: "read",
    },
    Tool {
        id: ToolId::BashStop,
        name: "bash_stop",
        description: "Stop a background command and everything it started.",
        parameters: r#"{"type":"object","properties":{"taskId":{"type":"string"}},"required":["taskId"]}"#,
        read_only: false,
        kind: "execute",
    },
    Tool {
        id: ToolId::Edit,
        name: "edit",
        description: "Edit a file by exact text replacement. Each edits[].oldText must match exactly once in the original file, and edits must not overlap. Either every edit applies or none does.",
        parameters: r#"{"type":"object","properties":{"path":{"type":"string","description":"File path, relative or absolute"},"edits":{"type":"array","description":"Replacements, each matched against the original file","items":{"type":"object","properties":{"oldText":{"type":"string","description":"Exact text to replace, unique in the file"},"newText":{"type":"string","description":"Replacement text"}},"required":["oldText","newText"]}}},"required":["path","edits"]}"#,
        read_only: false,
        kind: "edit",
    },
    Tool {
        id: ToolId::Write,
        name: "write",
        description: "Write a file, replacing it if it exists. Creates missing parent folders.",
        parameters: r#"{"type":"object","properties":{"path":{"type":"string","description":"File path, relative or absolute"},"content":{"type":"string","description":"The whole file"}},"required":["path","content"]}"#,
        read_only: false,
        kind: "edit",
    },
    Tool {
        id: ToolId::Grep,
        name: "grep",
        description: "Search file contents for a regex. Returns path:line: text. Skips what .gitignore skips. Stops at limit matches (default 100) or 50KB; lines are cut at 500 characters.",
        parameters: r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Regex, or text with literal"},"path":{"type":"string","description":"Folder or file to search, default the working folder"},"glob":{"type":"string","description":"Only files matching this glob, e.g. '*.ts'"},"ignoreCase":{"type":"boolean"},"literal":{"type":"boolean","description":"Match pattern as plain text"},"context":{"type":"integer","description":"Lines to show before and after each match"},"limit":{"type":"integer","description":"Most matches to return"}},"required":["pattern"]}"#,
        read_only: true,
        kind: "search",
    },
    Tool {
        id: ToolId::Find,
        name: "find",
        description: "Find files by glob, e.g. '*.ts' or 'src/**/*.json'. Returns paths relative to the search folder. Skips what .gitignore skips. Stops at limit results (default 1000) or 50KB.",
        parameters: r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Glob; without a '/' it matches file names"},"path":{"type":"string","description":"Folder to search, default the working folder"},"limit":{"type":"integer","description":"Most results to return"}},"required":["pattern"]}"#,
        read_only: true,
        kind: "search",
    },
    Tool {
        id: ToolId::Ls,
        name: "ls",
        description: "List a folder, sorted, folders marked with '/'. Includes dotfiles and skips what .gitignore skips. Stops at limit entries (default 500) or 50KB.",
        parameters: r#"{"type":"object","properties":{"path":{"type":"string","description":"Folder, default the working folder"},"limit":{"type":"integer","description":"Most entries to return"}}}"#,
        read_only: true,
        kind: "search",
    },
    Tool {
        id: ToolId::AskUser,
        name: "ask_user",
        description: concat!(
            "Ask the user 1 to ",
            limits::ask_user_max_questions!(),
            " questions in one form and wait for the answers. Each question has ",
            limits::ask_user_min_options!(),
            " to ",
            limits::ask_user_max_options!(),
            " options, or none when it takes free text only. Ask only what you cannot find out yourself."
        ),
        parameters: concat!(
            r#"{"type":"object","properties":{"questions":{"type":"array","description":"1 to "#,
            limits::ask_user_max_questions!(),
            r#" questions, shown together","items":{"type":"object","properties":{"question":{"type":"string","description":"The full question"},"header":{"type":"string","description":"A label of at most 12 characters"},"options":{"type":"array","description":""#,
            limits::ask_user_min_options!(),
            " to ",
            limits::ask_user_max_options!(),
            r#" choices, or none for a free-text question","items":{"type":"object","properties":{"label":{"type":"string","description":"What the user sees"},"value":{"type":"string","description":"What the answer holds"}},"required":["label","value"]}},"multiSelect":{"type":"boolean","description":"The user may pick several options"},"allowOther":{"type":"boolean","description":"The user may type an answer of their own"}},"required":["question","header","options","multiSelect","allowOther"]}}},"required":["questions"]}"#
        ),
        read_only: false,
        kind: "think",
    },
    Tool {
        id: ToolId::TodoWrite,
        name: "todo_write",
        description: "Replace the todo list the user sees with this one. Send the whole list each time; an empty list clears it. Keep at most one item in_progress.",
        parameters: r#"{"type":"object","properties":{"todos":{"type":"array","items":{"type":"object","properties":{"content":{"type":"string","description":"What to do, in one line"},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["content","status"]}}},"required":["todos"]}"#,
        read_only: false,
        kind: "think",
    },
    Tool {
        id: ToolId::ProposePlan,
        name: "propose_plan",
        description: "In Plan mode only: show the user your finished implementation plan, in markdown. This ends your turn; the user answers in their next message.",
        parameters: r#"{"type":"object","properties":{"plan":{"type":"string","description":"The plan, in markdown"}},"required":["plan"]}"#,
        read_only: false,
        kind: "think",
    },
];

impl Tool {
    /// `ask_user`, `todo_write` and `propose_plan`, which only talk to the user. They run in
    /// every mode without asking or a review.
    pub fn talks_to_user(&self) -> bool {
        matches!(
            self.id,
            ToolId::AskUser | ToolId::TodoWrite | ToolId::ProposePlan
        )
    }
}

/// The tool named `name`, if cielR has one.
pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// How a call runs among the other calls of its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// After every call before it, and before any call after it.
    Alone,
    /// Next to other read-only calls, in one of the process's slots.
    Read,
    /// Next to other read-only calls, with no slot: it waits on a server, perhaps for as long as
    /// another thread of this process works, which may need the slots itself.
    Remote,
}

/// Runs the tool calls of one model answer. The engine keeps one per process, so at most
/// `limits::READ_ONLY_TOOLS_AT_ONCE` calls in `Lane::Read` run at once across its threads.
pub struct Scheduler {
    read_only_slots: Semaphore,
    early_slots: Arc<Semaphore>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Scheduler {
            read_only_slots: Semaphore::new(limits::READ_ONLY_TOOLS_AT_ONCE),
            early_slots: Arc::new(Semaphore::new(limits::EARLY_READS_AT_ONCE)),
        }
    }
}

impl Scheduler {
    /// Starts a call of an answer that is not whole yet, if it only reads files and there is room.
    /// Every call before it in the answer has to be such a call too.
    pub fn start_early(&self, input: &Input, ctx: &ToolContext) -> Option<Started> {
        Started::new(input, ctx, &self.early_slots)
    }

    /// Runs `calls` in the model's order and returns their outputs in that order. Each call is
    /// `(lane, future)`; a future does nothing until it is polled, so the caller builds
    /// them all up front. A run of consecutive read-only calls runs at once; any other call runs
    /// alone, after every call before it finished and before any call after it starts. So a
    /// write followed by a read of the same file runs in order.
    pub async fn run_in_order<F: Future>(&self, calls: Vec<(Lane, F)>) -> Vec<F::Output> {
        let mut outputs = Vec::with_capacity(calls.len());
        let mut calls = calls.into_iter().peekable();
        while let Some((lane, call)) = calls.next() {
            if lane == Lane::Alone {
                outputs.push(call.await);
                continue;
            }
            let mut group = vec![(lane, call)];
            while let Some(call) = calls.next_if(|(lane, _)| *lane != Lane::Alone) {
                group.push(call);
            }
            let slotted = group.into_iter().map(|(lane, call)| async move {
                let _slot = match lane {
                    Lane::Read => Some(self.read_only_slots.acquire().await),
                    Lane::Alone | Lane::Remote => None,
                };
                call.await
            });
            outputs.extend(join_all(slotted).await);
        }
        outputs
    }
}

/// Polls every future until all are done; outputs in input order.
pub async fn join_all<F: Future>(futures: impl Iterator<Item = F>) -> Vec<F::Output> {
    let mut futures: Vec<Pin<Box<F>>> = futures.map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    poll_fn(|cx| {
        let mut pending = false;
        for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => *output = Some(value),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Duration;

    use tokio::sync::Barrier;

    use super::*;
    use crate::tools::test_support::run_test;

    #[test]
    fn two_read_only_calls_overlap() {
        run_test(Duration::from_secs(5), async {
            // Each call finishes only once both are running at the same time.
            let barrier = Barrier::new(2);
            let calls = (0..2)
                .map(|_| {
                    (Lane::Read, async {
                        barrier.wait().await;
                        true
                    })
                })
                .collect();
            assert_eq!(Scheduler::default().run_in_order(calls).await, [true, true]);
        });
    }

    #[test]
    fn a_write_then_a_read_of_the_same_file_run_in_order() {
        run_test(Duration::from_secs(5), async {
            let written = Cell::new(false);
            let call = |lane: Lane, writes: bool| {
                let written = &written;
                (lane, async move {
                    if writes {
                        // Yields to the scheduler, which must not start the read meanwhile.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        written.set(true);
                    }
                    written.get()
                })
            };
            let outputs = Scheduler::default()
                .run_in_order(vec![call(Lane::Alone, true), call(Lane::Read, false)])
                .await;
            assert_eq!(outputs, [true, true]);
        });
    }

    #[test]
    fn calls_that_wait_on_a_server_leave_the_slots_to_reads() {
        run_test(Duration::from_secs(5), async {
            // Every call waits for the last one, a read.
            let calls = limits::READ_ONLY_TOOLS_AT_ONCE + 1;
            let barrier = Barrier::new(calls);
            let lane = |index| match index + 1 == calls {
                true => Lane::Read,
                false => Lane::Remote,
            };
            let runs = (0..calls).map(|index| (lane(index), barrier.wait()));
            let ended = Scheduler::default().run_in_order(runs.collect()).await;
            assert_eq!(ended.len(), calls);
        });
    }

    #[test]
    fn at_most_8_read_only_calls_run_at_once() {
        run_test(Duration::from_secs(5), async {
            let (running, most) = (Cell::new(0), Cell::new(0));
            let calls = (0..12)
                .map(|i| {
                    let (running, most) = (&running, &most);
                    (Lane::Read, async move {
                        running.set(running.get() + 1);
                        most.set(most.get().max(running.get()));
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        running.set(running.get() - 1);
                        i
                    })
                })
                .collect();
            let outputs = Scheduler::default().run_in_order(calls).await;
            assert_eq!(outputs, (0..12).collect::<Vec<_>>());
            assert_eq!(most.get(), limits::READ_ONLY_TOOLS_AT_ONCE);
        });
    }
}
