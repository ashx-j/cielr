//! A thread's mode and what `allow_always` covers ("ACP: modes and permissions" in
//! `reference/contract.md`).
//!
//! The engine keeps a thread's `Mode` in its settings and log. The ACP layer keeps an `Allowed`
//! per session, and calls `Allowed::decide` each time the engine asks whether a call of a tool
//! that is not read-only may run, so a mode change takes effect at the next tool call.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::tools::{Tool, ToolId};

/// The `mode` config option. A new session starts in `Ask`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Asks before every `bash`, `write` and `edit` call.
    #[default]
    Ask,
    /// A reviewer decides. Until the reviewer is wired in, it asks like `Ask`, and the ACP
    /// layer marks each request as not approved by the reviewer.
    Auto,
    /// Every tool runs.
    Full,
    /// File changes are refused without asking, and `bash` asks. `propose_plan` comes with the
    /// plan tools.
    Plan,
}

impl Mode {
    /// The modes in the order the option lists them.
    pub const ALL: [Mode; 4] = [Mode::Ask, Mode::Auto, Mode::Full, Mode::Plan];

    /// The option value.
    pub fn id(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::Auto => "auto",
            Mode::Full => "full",
            Mode::Plan => "plan",
        }
    }

    /// The name Ciel shows.
    pub fn label(self) -> &'static str {
        match self {
            Mode::Ask => "Ask",
            Mode::Auto => "Auto",
            Mode::Full => "Full access",
            Mode::Plan => "Plan",
        }
    }

    pub fn parse(id: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|mode| mode.id() == id)
    }
}

/// What `allow_always` allowed for the rest of a session: every file change after one for
/// `write` or `edit`, and the same command text for `bash`.
#[derive(Debug, Default)]
pub struct Allowed {
    files: bool,
    commands: HashSet<String>,
}

/// What `Allowed::decide` says about one call.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Send `session/request_permission` and wait for the user.
    Ask,
    /// Fail the call without asking. The model gets this text as its result.
    Refuse(&'static str),
}

impl Allowed {
    /// Whether a call of `tool` with the model's `arguments` runs in `mode`.
    pub fn decide(&self, mode: Mode, tool: &Tool, arguments: &str) -> Decision {
        let changes_files = matches!(tool.id, ToolId::Write | ToolId::Edit);
        match mode {
            _ if tool.read_only => Decision::Allow,
            Mode::Full => Decision::Allow,
            Mode::Plan if changes_files => Decision::Refuse("Plan mode does not change files."),
            Mode::Ask | Mode::Auto | Mode::Plan => {
                let allowed = match tool.id {
                    ToolId::Write | ToolId::Edit => self.files,
                    ToolId::Bash => command(arguments).is_some_and(|c| self.commands.contains(&c)),
                    _ => false,
                };
                if allowed {
                    Decision::Allow
                } else {
                    Decision::Ask
                }
            }
        }
    }

    /// Records the user's `allow_always` for a call of `tool` with `arguments`.
    pub fn allow_always(&mut self, tool: &Tool, arguments: &str) {
        match tool.id {
            ToolId::Write | ToolId::Edit => self.files = true,
            ToolId::Bash => self.commands.extend(command(arguments)),
            _ => {}
        }
    }
}

/// The `command` of a `bash` call.
fn command(arguments: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Args {
        command: String,
    }
    serde_json::from_str::<Args>(arguments)
        .ok()
        .map(|args| args.command)
}

#[cfg(test)]
mod tests {
    use super::{Allowed, Decision, Mode};
    use crate::tools::find;

    #[test]
    fn allow_always_covers_every_file_change_and_the_same_command_only() {
        let (write, edit, bash) = (
            find("write").unwrap(),
            find("edit").unwrap(),
            find("bash").unwrap(),
        );
        let mut allowed = Allowed::default();
        let test = r#"{"command":"cargo test"}"#;
        assert_eq!(allowed.decide(Mode::Ask, edit, "{}"), Decision::Ask);
        allowed.allow_always(write, r#"{"path":"a"}"#);
        assert_eq!(allowed.decide(Mode::Ask, edit, "{}"), Decision::Allow);
        allowed.allow_always(bash, test);
        assert_eq!(allowed.decide(Mode::Ask, bash, test), Decision::Allow);
        let other = r#"{"command":"cargo test --all"}"#;
        assert_eq!(allowed.decide(Mode::Ask, bash, other), Decision::Ask);
    }

    #[test]
    fn plan_mode_refuses_file_changes_and_asks_for_commands() {
        let allowed = Allowed::default();
        let write = find("write").unwrap();
        assert!(matches!(
            allowed.decide(Mode::Plan, write, "{}"),
            Decision::Refuse(_)
        ));
        let bash = find("bash").unwrap();
        assert_eq!(allowed.decide(Mode::Plan, bash, "{}"), Decision::Ask);
        assert_eq!(allowed.decide(Mode::Full, bash, "{}"), Decision::Allow);
        assert_eq!(
            allowed.decide(Mode::Ask, find("read").unwrap(), "{}"),
            Decision::Allow
        );
    }
}
