//! Every limit of the "Limits" table in `PLAN.md`. Code that enforces a limit reads it from
//! here, and each limit gets a test when its behavior is built.
#![expect(dead_code, reason = "each limit is used once its behavior is built")]

use std::time::Duration;

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// One ACP line, read or written. Past it the request fails with class `internal`.
pub const ACP_LINE_MAX_BYTES: usize = 32 * MIB;

/// One server-sent event from a model provider, while it arrives. Past it the model request
/// fails with class `internal`.
pub const SSE_EVENT_MAX_BYTES: usize = 16 * MIB;

/// One image in a prompt or tool result. Past it the prompt or tool result fails with a message.
pub const IMAGE_MAX_BYTES: usize = 5 * MIB;

/// Image bytes a thread keeps in its history. Past it the oldest images become a line of text.
pub const HISTORY_IMAGES_MAX_BYTES: usize = 20 * MIB;

/// One tool result in the history. Past it the result is cut and names the file with the full output.
pub const TOOL_RESULT_MAX_BYTES: usize = 50 * KIB;

/// One command's output file. Past it cielR keeps reading the output and drops it, so the command can finish.
pub const COMMAND_OUTPUT_MAX_BYTES: u64 = 50 * MIB as u64;

/// Queued steering messages of a thread. A further prompt fails with class `internal`.
pub const STEERING_QUEUE_MAX_MESSAGES: usize = 16;

/// Bytes of all queued steering messages together. A further prompt fails with class `internal`.
pub const STEERING_QUEUE_MAX_BYTES: usize = 8 * MIB;

/// Background commands per thread. The next call fails with a tool error.
pub const BACKGROUND_COMMANDS_PER_THREAD: usize = 8;

/// Read-only tools running at once. The rest wait.
pub const READ_ONLY_TOOLS_AT_ONCE: usize = 8;

/// Idle Claude Code processes kept warm on a machine.
pub const WARM_CLAUDE_CODE_PER_MACHINE: usize = 2;

/// How long after its turn a Claude Code process that found no warm slot stops.
pub const COLD_CLAUDE_CODE_STOP_AFTER: Duration = Duration::from_secs(5);

/// How long an idle Claude Code process stays warm before it stops ("Decisions" in `PLAN.md`).
pub const WARM_CLAUDE_CODE_IDLE: Duration = Duration::from_secs(120);

/// Session data not opened for this long is pruned.
pub const SESSION_MAX_IDLE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long a prompt waits for a session lock another process holds before it fails with
/// class `session_busy`.
pub const SESSION_LOCK_WAIT: Duration = Duration::from_secs(3);

/// How often `cielr acp` prunes old sessions when it starts.
pub const SESSION_PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Time to connect to a model provider, TLS included. Past it the attempt fails as a broken
/// connection, which is retried.
pub const MODEL_CONNECT: Duration = Duration::from_secs(10);

/// Time from the start of a model request until its first event. Past it the attempt fails as
/// a broken connection.
pub const MODEL_FIRST_EVENT: Duration = Duration::from_secs(120);

/// Time a model stream may go without an event. Past it the attempt fails as a broken
/// connection.
pub const MODEL_BETWEEN_EVENTS: Duration = Duration::from_secs(300);

/// Retries of one model request, all before its first output event. Past them it fails.
pub const MODEL_RETRIES: u32 = 3;

/// The first wait before a model request is retried. Each later one is twice the one before.
pub const MODEL_BACKOFF: Duration = Duration::from_secs(1);

/// The longest wait a provider's `retry-after` header can ask for. A longer ask waits this long.
pub const RETRY_AFTER_MAX: Duration = Duration::from_secs(60);

/// Bytes of a provider's error answer that are read. The rest is ignored.
pub const ERROR_BODY_MAX_BYTES: usize = 64 * KIB;

/// Characters of a provider's own words kept in an error message. Longer words are cut.
pub const PROVIDER_WORDS_MAX_CHARS: usize = 200;
