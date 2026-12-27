//! Every limit of the "Limits" table in `PLAN.md`. Code that enforces a limit reads it from
//! here, and each limit gets a test when its behavior is built.

use std::time::Duration;

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// One ACP line, read or written. Past it the request fails with class `internal`.
pub const ACP_LINE_MAX_BYTES: usize = 32 * MIB;

/// What is kept of a line past `ACP_LINE_MAX_BYTES`, to answer it by its id. ACP's clients write the
/// id before the params.
pub const ACP_LONG_LINE_START_BYTES: usize = 256;

/// A line of this many bytes is read without the images in it, which are taken out before. A
/// shorter one has no image worth that.
pub const ACP_IMAGES_CUT_FROM_BYTES: usize = 64 * KIB;

/// Bytes of the lines to the client that may still be unread when a `write` or `edit` starts. Its
/// own line holds the whole file twice, and without the wait those of several calls pile up.
pub const UNREAD_MAX_BYTES: usize = 256 * KIB;

/// How long a `write` or `edit` waits for that, in case the client stopped reading.
/// After such a wait there is no other until the client reads a line.
pub const UNREAD_WAIT: Duration = Duration::from_secs(1);

/// How long a model request waits until the lines before it are written, in case the client stopped
/// reading. After such a wait there is no other until the client reads a line.
pub const TOLD_WAIT: Duration = Duration::from_millis(100);

/// How long `cielr acp` waits, once stdin closed, for its turns to end and its sessions to
/// close, then for its last lines to be written, then for blocking work still running. A
/// cancelled turn kills its commands at once, so the process is gone within 1 s.
pub const ACP_EXIT_WAIT: Duration = Duration::from_millis(300);

/// One server-sent event from a model provider or an MCP server, while it arrives. Past it
/// the model request fails with class `internal`, and the MCP request fails.
pub const SSE_EVENT_MAX_BYTES: usize = 16 * MIB;

/// One image in a prompt or tool result. Past it the prompt or tool result fails with a message.
pub const IMAGE_MAX_BYTES: usize = 5 * MIB;

/// Images in one request of a thread, as the base64 it sends. Past it the oldest images become a
/// line of text in every later request, down to `HISTORY_IMAGES_KEEP_BYTES`.
pub const HISTORY_IMAGES_MAX_BYTES: usize = 20 * MIB;
pub const HISTORY_IMAGES_KEEP_BYTES: usize = 10 * MIB;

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

/// Bytes of a background command's last output in its final ACP update and in the model's notice.
pub const BACKGROUND_EXIT_OUTPUT_BYTES: usize = 2 * KIB;

/// How long after a background command ended cielR wakes an idle thread, so commands that end
/// close together start 1 turn.
pub const BACKGROUND_WAKE_WAIT: Duration = Duration::from_secs(1);

/// The longest wait between 2 turns that cielR starts by itself. Turn number n in a row begins no
/// sooner than 2^n seconds after the one before it began.
pub const BACKGROUND_WAKE_GAP_MAX: Duration = Duration::from_secs(5 * 60);

/// Turns in a row that cielR starts by itself. After them it waits for a message.
pub const BACKGROUND_WAKES_IN_A_ROW: u32 = 50;

/// Characters of a background command's text in a notice to the model. A longer one is cut.
pub const BACKGROUND_NOTICE_COMMAND_MAX_CHARS: usize = 200;

/// Ended background commands of a thread whose output `bash_output` still finds, the latest
/// ones, besides those the model has not been told of.
pub const BACKGROUND_ENDED_KEPT: usize = 8;

/// Read-only tools running at once, without MCP tools (`tools::Lane`). The rest wait.
pub const READ_ONLY_TOOLS_AT_ONCE: usize = 8;

/// Idle Claude Code processes kept warm on a machine.
pub const WARM_CLAUDE_CODE_PER_MACHINE: usize = 2;

/// How long after its turn a Claude Code process that found no warm slot stops.
pub const COLD_CLAUDE_CODE_STOP_AFTER: Duration = Duration::from_secs(5);

/// How long an idle Claude Code process stays warm before it stops ("Decisions" in `PLAN.md`).
pub const WARM_CLAUDE_CODE_IDLE: Duration = Duration::from_secs(120);

/// How long after `session/resume` Claude Code starts by itself. A prompt or a model change
/// that comes first starts it then, so a model the client sets right after the activation
/// costs no second start.
pub const CLAUDE_CODE_START_AFTER_RESUME: Duration = Duration::from_millis(100);

/// How long a Claude Code process started ahead of a prompt waits for one before it stops.
pub const UNUSED_CLAUDE_CODE_STOP_AFTER: Duration = Duration::from_secs(10);

/// How long Claude Code may take to exit once its stdin closed. Past it its group is killed.
pub const CLAUDE_CODE_EXIT_WAIT: Duration = Duration::from_secs(2);

/// How long Claude Code may take from its spawn to its `initialize` answer. Past it the prompt
/// fails with class `claude_unavailable`.
pub const CLAUDE_CODE_START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a status refresh waits for the plan's usage. Claude Code gives its own request for
/// it 5 s.
pub const CLAUDE_CODE_ANSWER_WAIT: Duration = Duration::from_secs(8);

/// How many lines of a thread's Claude Code session cielR tries to go back to after a crash, from
/// the newest on. Claude Code writes its transcript up to 100 ms late, so the newest can be missing.
pub const CLAUDE_CODE_RESUME_POINTS: usize = 4;

/// How long Claude Code may take to end a turn cielR interrupted. Past it the process is
/// killed, and the next prompt starts another.
pub const CLAUDE_CODE_INTERRUPT_WAIT: Duration = Duration::from_secs(5);

/// One line of Claude Code's stdout. Past it the turn fails. A line that echoes a prompt with
/// images can be over 13 MB.
pub const CLAUDE_CODE_LINE_MAX_BYTES: usize = 64 * MIB;

/// The end of Claude Code's stderr cielR keeps, which holds the reason when it exits.
pub const CLAUDE_CODE_STDERR_MAX_BYTES: usize = 4 * KIB;

/// The longest result of a cielR tool that Claude Code gives the model whole, in characters
/// and in tokens. Above every result cielR makes (`TOOL_RESULT_MAX_BYTES` and its notices), so
/// Claude Code never cuts one a second time.
pub const CLAUDE_TOOL_RESULT_MAX_CHARS: usize = 2 * TOOL_RESULT_MAX_BYTES;

/// Bytes of a thread's logged messages and calls that a fresh Claude Code session gets when
/// Claude Code lost the thread's transcript. Past it the oldest are left out.
pub const CLAUDE_RECOVERED_MAX_BYTES: usize = 200 * KIB;

/// Characters of one message or call among them. Past it the middle is left out, so one large
/// message does not push out every older one.
pub const CLAUDE_RECOVERED_MESSAGE_MAX_CHARS: usize = 20_000;

/// Threads on one page of `session/list`.
pub const SESSIONS_PAGE: usize = 50;

/// How much of the end of a thread's log `session/list` reads, for the end of its last turn. What
/// comes after that, such as a changed setting, is short.
pub const SESSION_END_READ_BYTES: u64 = 8 * KIB as u64;

/// Characters of a thread's title.
pub const SESSION_TITLE_MAX_CHARS: usize = 80;

/// How much of a thread's log `session/load` reads at once.
pub const REPLAY_READ_BYTES: usize = 256 * KIB;

/// Session data not opened for this long is pruned.
pub const SESSION_MAX_IDLE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Threads tokio may use for blocking work: shell, file, DNS and lock work ("Dependencies" in
/// `PLAN.md`). The runtime is built with this as its `max_blocking_threads`.
pub const BLOCKING_THREADS: usize = 4;

/// The stack of each thread that `cielr acp` starts. A mapping of 2 MiB, the usual size, can get a huge
/// page, and then its first byte takes 2 MiB of memory where Linux uses huge pages on its own. Linux
/// joins a stack with a large block of the heap right above it, so it is smaller by more than a page.
pub const THREAD_STACK: usize = 1536 * KIB;

/// Lines of one tool result. `read` stops there and `bash` keeps the last ones, like the 50 KB
/// of `TOOL_RESULT_MAX_BYTES`, whichever is hit first.
pub const TOOL_RESULT_MAX_LINES: usize = 2000;

/// Default `limit` of the `grep` tool, in matches.
pub const GREP_DEFAULT_MATCHES: usize = 100;

/// Characters of one line `grep` shows. Past it the line is cut and marked.
pub const GREP_MAX_LINE_CHARS: usize = 500;

/// Bytes of one line `grep` reads and matches. Past it the rest of the line is skipped, so a
/// huge minified or generated file costs no more memory than this.
pub const GREP_LINE_MAX_BYTES: usize = MIB;

/// Most `context` lines `grep` shows around a match. A larger value is lowered to this.
pub const GREP_MAX_CONTEXT_LINES: usize = 50;

/// Bytes of an ignore file. A larger one counts as missing. To compile the rules of 1 file takes up to
/// 0.6 s and 200 MiB with this.
pub const IGNORE_FILE_MAX_BYTES: usize = 256 * KIB;

/// Bytes of 1 of git's own files, such as `HEAD`. A larger one counts as missing.
pub const GIT_FILE_MAX_BYTES: usize = MIB;

/// Bytes of the first line of a repository's `HEAD`. With a longer one the branch is unknown.
pub const GIT_HEAD_MAX_BYTES: usize = KIB;

/// Bytes of 1 `.gitignore` or the like whose lines a search compiles one by one, as it needs them. It
/// compiles all rules of a larger file at once.
pub const IGNORE_FILE_BYTES: usize = 16 * KIB;

/// The same for its rules with a wildcard, whose names a search looks through for each entry.
pub const IGNORE_FILE_WILD_RULES: usize = 100;

/// How often a search compares the start of a name in the time in which the compiled rules of an ignore
/// file answer for 1 entry.
pub const IGNORE_QUESTION_LOOKS: usize = 16;

/// Such looks that a search spends for each rule of an ignore file before it compiles them all at once.
/// To compile 1 takes as long as 500 to 10,000.
pub const IGNORE_RULE_LOOKS: usize = 500;

/// Default `limit` of the `find` tool, in paths.
pub const FIND_DEFAULT_RESULTS: usize = 1000;

/// Default `limit` of the `ls` tool, in entries.
pub const LS_DEFAULT_ENTRIES: usize = 500;

/// How long 1 of the 6 starts may take with which cielR compares Git's launcher and its own way to
/// start bash.
#[cfg(windows)]
pub const LAUNCHER_CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// Comparisons without a result, after which cielR leaves a launcher alone.
#[cfg(windows)]
pub const LAUNCHER_CHECK_TRIES: u32 = 3;

/// Default `timeout` of the `bash` tool, counted from the start of the command.
pub const BASH_DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// How often the output of a running `bash` call goes to a client that wants it, and the bytes of its
/// end that go.
pub const LIVE_OUTPUT_EVERY: Duration = Duration::from_secs(1);
pub const LIVE_OUTPUT_BYTES: usize = 2 * KIB;

/// Largest `timeout` of the `bash` tool, lunR's (the largest Node.js timer). A larger value
/// fails the call.
pub const BASH_MAX_TIMEOUT: Duration = Duration::from_secs(2_147_483);

/// How long a prompt waits for a session lock another process holds before it fails with
/// class `session_busy`.
pub const SESSION_LOCK_WAIT: Duration = Duration::from_secs(3);

/// How long the answer to a client that opens a thread waits for the size of its context, which other
/// work on the log may hold up.
pub const CONTEXT_SIZE_WAIT: Duration = Duration::from_millis(500);

/// How long a read of the session log waits on Windows while another program has the bytes locked.
#[cfg(windows)]
pub const LOG_LOCKED_WAIT: Duration = Duration::from_secs(2);

/// How often `cielr acp` prunes old sessions when it starts.
pub const SESSION_PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// A ChatGPT token is refreshed when it expires within this long, but never before the
/// `earliest_refresh_at` OpenAI gave with it.
pub const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);

/// A request reads the sign-in file again when it was read longer ago than this, since another
/// process may have changed it.
pub const STORED_SIGN_IN_MAX_AGE: Duration = Duration::from_millis(10);

/// The prompt `cielr run` reads from stdin. Past it the run fails before it sends anything.
pub const RUN_PROMPT_MAX_BYTES: usize = 8 * MIB;

/// How old a `cielr run --print` lock file with no run folder must be before a `--print` start
/// deletes it. A younger one may belong to a run between creating the file and locking it.
pub const PRINT_ORPHAN_LOCK_AGE: Duration = Duration::from_secs(60 * 60);

/// Symlinks cielR follows to find where a path lands. A path with more is refused, as Linux
/// does after 40.
pub const SYMLINK_HOPS: usize = 40;

/// Bytes of a path a file tool takes, and of the path it leads to: Linux's own limit of 4,096
/// without the zero byte at the end.
pub const PATH_MAX_BYTES: usize = 4095;

/// How many folders a walk keeps open, the innermost ones. A process may have 1,024 files open, and
/// several walks run at once.
pub const WALK_OPEN_FOLDERS: usize = 32;

/// The longest path of a folder that a walk goes into, which is the longest that the system takes:
/// in bytes on Linux, in UTF-16 units on Windows.
pub const WALK_PATH_MAX: usize = if cfg!(windows) {
    32_767
} else {
    PATH_MAX_BYTES
};

/// How much of a folder's listing Windows gives at once, about 150 names.
#[cfg(windows)]
pub const FOLDER_LISTING_BYTES: usize = 16 * KIB;

/// How long `cielr run` waits at exit for blocking work still running after its turn, such as
/// a token refresh stuck on another process's lock past `REFRESH_WAIT_AT_EXIT`. Then it exits.
pub const RUN_SHUTDOWN_WAIT: Duration = Duration::from_secs(1);

/// One request to OpenAI's sign-in server (token, discovery, keys, revocation), from send to
/// the end of its answer. Past it the request fails as a connection error.
pub const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a process that is about to exit waits for its token refreshes to finish. A
/// refresh may wait for another process's refresh to release the lock, then makes its own
/// request: 2 sign-in requests.
pub const REFRESH_WAIT_AT_EXIT: Duration = Duration::from_secs(2 * OAUTH_REQUEST_TIMEOUT.as_secs());

/// One request for a route's model list, from send to the end of its answer. Past it
/// `cielr status --refresh` fails and keeps the cache it had.
pub const MODELS_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// One model list answer. Past it the list counts as unreadable.
pub const MODELS_ANSWER_MAX_BYTES: usize = 4 * MIB;

/// A whole `cielr status --refresh`, from its start to its cache write, including the wait for
/// another refresh's lock, a token refresh and the model list. Past it the refresh fails and
/// keeps the cache it had. With `STATUS_TOKEN_SAVE_WAIT` after it that is 55 s, below Ciel's 60 s
/// limit on the command.
pub const STATUS_REFRESH_DEADLINE: Duration = Duration::from_secs(50);

/// The same in a process that serves a native route. A `session/new` without a list of models waits
/// for it.
pub const MODELS_REFRESH_DEADLINE: Duration = Duration::from_secs(10);

/// How long `cielr status --refresh` past its deadline still waits until a token refresh saved its
/// tokens.
pub const STATUS_TOKEN_SAVE_WAIT: Duration = Duration::from_secs(5);

/// A native route's list of models older than this is asked for again when a thread opens.
pub const MODELS_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The largest file whose text the permission request of a `write` or `edit` shows.
pub const ASKED_OLD_TEXT_MAX_BYTES: u64 = 256 * KIB as u64;

/// How often a refresh that waits for another one's lock tries it again.
pub const STATUS_LOCK_POLL: Duration = Duration::from_millis(100);

/// How long a running thread waits for that lock to note something in the cache.
pub const STATUS_UPDATE_WAIT: Duration = Duration::from_secs(2);

/// A route's status cache file. A larger one, or one that is not a regular file, counts as no
/// cache, so `cielr status` never reads more than this.
pub const STATUS_CACHE_MAX_BYTES: u64 = MIB as u64;

/// One answer from OpenAI's sign-in server. Past it the answer counts as malformed.
pub const OAUTH_ANSWER_MAX_BYTES: usize = MIB;

/// Revocation attempts at `cielr login chatgpt --sign-out` when the server fails or cannot be
/// reached. After the last one the tokens are cleared and the user is told revocation was
/// not confirmed.
pub const REVOKE_ATTEMPTS: u32 = 3;

/// How long `cielr login chatgpt` waits for the browser's callback or a pasted address.
pub const SIGN_IN_WAIT: Duration = Duration::from_secs(15 * 60);

/// The longest API key `cielr login` takes. The providers' keys are under 200 bytes.
pub const API_KEY_MAX_BYTES: usize = KIB;

/// How long a write of `auth.json`, a status cache, a new session log or an MCP server's
/// approval or tool list retries its rename while Windows refuses it because another process has
/// the file open.
pub const AUTH_RENAME_RETRY: Duration = Duration::from_secs(1);

/// One instruction file (`AGENTS.md`, `CLAUDE.md`) in the system prompt. Past it the file is
/// cut, and the prompt says so and names the file.
pub const INSTRUCTION_FILE_MAX_BYTES: usize = 64 * KIB;

/// All instruction files of a system prompt together, about 32,000 tokens. Past it the file
/// that crosses it is cut and the files after it keep only their paths. The prompt says so in
/// each of them.
pub const INSTRUCTION_FILES_MAX_BYTES: usize = 128 * KIB;

/// The instruction and skill files left out of a system prompt that the user is told of.
pub const NOT_LOADED_MAX: usize = 20;

/// The shortest of Ciel's instruction blocks the repeat check compares, tags included. A
/// shorter tagged text, such as one a user types, always reaches the model.
pub const REPEAT_BLOCK_MIN_BYTES: usize = KIB;

/// How much of a file of root certificates is read at once, a few certificates.
#[cfg(target_os = "linux")]
pub const ROOTS_READ_BYTES: usize = 32 * KIB;

/// Time to connect to a model provider, TLS included. Past it the attempt fails as a broken
/// connection, which is retried.
pub const MODEL_CONNECT: Duration = Duration::from_secs(10);

/// Time from the start of a model request until its first event. Past it the attempt fails as
/// a broken connection.
pub const MODEL_FIRST_EVENT: Duration = Duration::from_secs(120);

/// Time a model stream may go without an event. Past it the attempt fails as a broken
/// connection.
pub const MODEL_BETWEEN_EVENTS: Duration = Duration::from_secs(300);

/// Text or thinking events that came together go to the client in 1 piece, and in more than 1 past
/// this. It keeps the first of them from waiting for the last.
pub const MODEL_PIECE_BYTES: usize = 256;

/// Retries of one model request, all before its first output event. Past them it fails.
pub const MODEL_RETRIES: u32 = 3;

/// Retries of one model request on a key route after the provider had all of it and may have
/// worked on it, such as after a stream that broke. They count towards `MODEL_RETRIES`. Also how often
/// in a row an answer is asked for again whose call does not fit its strict tool.
pub const MODEL_PAID_RESENDS: u32 = 1;

/// The output of one answer on route `anthropic`, thinking included, which each request has to
/// name. Every model there takes it. Past it the turn ends with `max_tokens`.
pub const ANTHROPIC_MAX_TOKENS: u32 = 64_000;

/// Pauses in a row, on route `anthropic`, after which the model goes on with its answer. Each
/// costs a request. Past them the turn fails.
pub const ANTHROPIC_PAUSES_MAX: u32 = 5;

/// The head of an answer. A longer one fails the request.
pub const HTTP_HEAD_MAX_BYTES: usize = 408 * KIB;

/// What cielR keeps of an answer that comes while it still sends the request. More, and it leaves
/// the rest of the request unsent.
pub const HTTP_EARLY_ANSWER_MAX_BYTES: usize = 256 * KIB;

/// Reads that cielR does at once from a connection between 2 requests. A server has nothing to say
/// then but a few TLS session tickets, so cielR closes a connection with more to read.
pub const HTTP_IDLE_READS_MAX: usize = 8;

/// Header lines of an answer, and lines after its last chunk. More fail the request.
pub const HTTP_HEADERS_MAX: usize = 100;

/// What a server may write around the chunks of 1 answer: their extensions, and as much again
/// after the last one. More fails the request.
pub const HTTP_CHUNK_EXTRA_MAX_BYTES: usize = 16 * KIB;

/// The answer of a proxy to `CONNECT`. A longer one fails the request.
pub const HTTP_TUNNEL_HEAD_MAX_BYTES: usize = 8 * KIB;

/// Reads for the rest of an answer that nobody wants. A server that sends without a pause must not
/// hold up whoever drops it.
pub const HTTP_READS_AT_DROP_MAX: usize = 4;

/// How long the addresses of a host's preferred kind, IPv6 or IPv4, are tried alone.
pub const HTTP_OTHER_FAMILY_AFTER: Duration = Duration::from_millis(300);

/// How old a connection that was opened before its request may get without an answer until the
/// request opens another one beside it.
pub const HTTP_AHEAD_ALONE: Duration = Duration::from_millis(200);

/// The system asks a silent peer whether it is still there after this long, and again after the
/// same time while it hears nothing. `HTTP_KEEPALIVE_PROBES` unanswered questions end the
/// connection.
pub const HTTP_KEEPALIVE: Duration = Duration::from_secs(15);
#[cfg(not(windows))]
pub const HTTP_KEEPALIVE_PROBES: u32 = 3;

/// How long sent bytes may go unacknowledged before the system ends the connection.
#[cfg(target_os = "linux")]
pub const HTTP_UNACKNOWLEDGED_MAX: Duration = Duration::from_secs(30);

/// Time a model provider has to accept a WebSocket on an open connection. No request waits for it.
pub const SOCKET_HANDSHAKE: Duration = Duration::from_secs(3);

/// How long the server of a WebSocket may be quiet until a request asks it first whether it is still
/// there. Shorter, and a request during a turn would wait for that.
pub const SOCKET_QUIET: Duration = Duration::from_secs(10);

/// Time that server has to answer. Past it the socket counts as broken.
pub const SOCKET_ANSWERS: Duration = Duration::from_secs(2);

/// How long a WebSocket stays open without a request. OpenAI pings it every 20 s, and each ping wakes
/// the thread.
pub const SOCKET_IDLE: Duration = Duration::from_secs(5 * 60);

/// No request goes out on an older WebSocket. OpenAI closes them after 60 minutes, also in the
/// middle of an answer.
pub const SOCKET_AGE_MAX: Duration = Duration::from_secs(45 * 60);

/// WebSockets in a row that may break before they gave a whole answer. After that none
/// opens for `SOCKET_PAUSE`.
pub const SOCKET_BREAKS_MAX: u32 = 2;

/// How long no thread opens a WebSocket after one did not open while HTTP worked. Each pause
/// is twice the one before, up to `SOCKET_PAUSE_MAX`, until a socket works.
pub const SOCKET_PAUSE: Duration = Duration::from_secs(60);
pub const SOCKET_PAUSE_MAX: Duration = Duration::from_secs(60 * 60);

/// Servers a client can resume TLS sessions with. A further one takes the place of the oldest.
pub const TLS_SERVERS_REMEMBERED: usize = 32;

/// Sessions a client can resume with 1 server. A further one takes the place of the oldest.
pub const TLS_TICKETS_PER_SERVER: usize = 8;

/// The first wait before a model request is retried. Each later one is twice the one before.
pub const MODEL_BACKOFF: Duration = Duration::from_secs(1);

/// The longest wait a provider's `retry-after` header can ask for. A longer ask waits this long.
pub const RETRY_AFTER_MAX: Duration = Duration::from_secs(60);

/// How long a request's upload stops after each part of an early answer that refuses it. When no
/// more comes meanwhile it goes on, for a provider that reads the whole request before it says why.
pub const MODEL_REFUSAL_PAUSE: Duration = Duration::from_millis(500);

/// Bytes of a provider's or MCP server's error answer that are waited for. The rest is ignored.
pub const ERROR_BODY_MAX_BYTES: usize = 64 * KIB;

/// Bytes of a provider's error answer that are read when they are here already, so the words of one
/// a little over `ERROR_BODY_MAX_BYTES` count, and an endless one holds nothing up.
pub const ERROR_BODY_ARRIVED_MAX_BYTES: usize = 128 * KIB;

/// Characters of a provider's or MCP server's own words kept in an error message. Longer words
/// are cut.
pub const PROVIDER_WORDS_MAX_CHARS: usize = 200;

/// One request to an MCP server other than `tools/call` (`initialize`, its notification, one
/// page of `tools/list`), from send to its answer. Past it the request fails.
pub const MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// One `tools/call` to an MCP server, from send to its answer. Ciel's tools can wait on other
/// threads, and its `request_secret` waits up to 60 minutes for the user, so it is longer.
/// Past it the call's outcome is unknown.
pub const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(65 * 60);

/// How long an event stream of an MCP server has to end after its answer, so that the next request
/// can have the connection. Past it cielR closes the connection.
pub const MCP_STREAM_END_WAIT: Duration = Duration::from_secs(1);

/// All a turn waits for one MCP server to list its tools: the handshake and every page. Past it
/// the turn runs without that server's new tools, and a later list tries again.
pub const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(10);

/// All a search or a first call waits for one of the user's MCP servers to list its tools: the
/// start of its child, the handshake and every page. A child may first download itself.
pub const MCP_START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long cielR waits on Windows for the processes of a killed command to be gone. They take a few
/// ms, and one that hangs in a driver must not hold up a stop.
#[cfg(windows)]
pub const KILLED_JOB_WAIT: Duration = Duration::from_millis(500);

/// How long a stdio MCP server has to end by itself once its stdin closed, before cielR kills it
/// with everything it started. It is part of `MCP_CLOSE_TIMEOUT`.
pub const MCP_STOP_WAIT: Duration = Duration::from_millis(100);

/// Answers to an MCP server's own requests cielR posts at once. Further ones are left out, so a
/// server that pings without end opens no more connections.
pub const MCP_ANSWERS_AT_ONCE: usize = 8;

/// Lists tried after one `tool_search`, one after each round of calls, until one works. After
/// that the next turn tries.
pub const MCP_LIST_TRIES: u32 = 3;

/// All a closing thread waits for its MCP servers to end their sessions. It is part of
/// `ACP_EXIT_WAIT` when stdin closed.
pub const MCP_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

/// Characters of an MCP server's JSON-RPC error that are kept. The model reads it: Ciel answers
/// bad arguments with one that names the arguments the tool takes. A longer one is cut.
pub const MCP_ERROR_MAX_CHARS: usize = 4_000;

/// The longest name of an MCP tool, the Responses API's limit. A tool with a longer one is left
/// out, since it would fail every request that offers it.
pub const MCP_TOOL_NAME_MAX_BYTES: usize = 128;

/// The longest hint about a schema keyword the Responses API does not take, such as `pattern`,
/// that goes into a property's description. A longer one is dropped with its keyword.
pub const SCHEMA_HINT_MAX_BYTES: usize = 200;

/// An MCP tool's input schema, as the server sent it and as it goes to the model. Past it the
/// tool is left out, since a schema stays in every later request of its thread.
pub const SCHEMA_MAX_BYTES: usize = 256 * 1024;

/// The `$ref`s and union branches one schema rewrite follows. Past it the tool is left out,
/// since a small schema can lead to itself along millions of paths.
pub const SCHEMA_MAX_STEPS: usize = 1_000;

/// How many credentials of an MCP server a tool's result is searched for one after the other, before
/// an automaton that finds them all at once and stays in memory is worth it.
pub const MCP_SECRETS_ONE_BY_ONE: usize = 8;

/// Pages of one `tools/list`. Past it the list fails, so a server whose cursor never ends
/// cannot hold a turn.
pub const MCP_LIST_MAX_PAGES: usize = 100;

/// Bytes of tool definitions one MCP server lists. Past it the list fails.
pub const MCP_LIST_MAX_BYTES: usize = 4 * MIB;

/// One `mcp.json`. A larger one is left out.
pub const MCP_CONFIG_MAX_BYTES: usize = MIB;

/// Servers of the user's a thread has. The rest are left out.
pub const MCP_SERVERS_MAX: usize = 32;

/// Characters of the question whether a project's MCP server may start. A server that needs a
/// longer one is left out, since the user could not see all of it.
pub const MCP_QUESTION_MAX_CHARS: usize = 2_000;

/// Tools one `find_tools` call gives the thread. The result only names the other matches, since
/// a tool stays in every later request.
pub const MCP_SEARCH_MAX_TOOLS: usize = 10;

/// Further matches, or tools without a match, a `find_tools` result names.
pub const MCP_SEARCH_MAX_NAMES: usize = 100;

/// Characters of a tool's description in a `find_tools` result. The definition has all of it.
pub const MCP_SEARCH_DESCRIPTION_MAX_CHARS: usize = 200;

/// One JSON answer from an MCP server, one line of a stdio server, and what a stdio server
/// writes between 2 answers. Past it the request fails, and a `tools/call` reports
/// its outcome as unknown. An event-stream answer is held to `SSE_EVENT_MAX_BYTES` per event
/// instead, and the events before the answer do not count.
pub const MCP_ANSWER_MAX_BYTES: usize = 16 * MIB;

/// The start of a skill's `SKILL.md` or a user command's file that is read to list it. Its
/// frontmatter must end within it, or the file is listed as having none.
pub const FRONTMATTER_MAX_BYTES: usize = 8 * KIB;

/// Characters of one skill's or command's description that are listed. Longer ones are cut.
pub const DESCRIPTION_MAX_CHARS: usize = 1024;

/// Skills listed in a thread's system prompt and commands. Past it the rest are left out, and
/// the system prompt says so.
pub const SKILLS_MAX: usize = 100;

/// Bytes of the skill lines in a thread's system prompt. Past it the rest of the skills are left
/// out of the prompt, which says so. They stay in the commands.
pub const SKILLS_LIST_MAX_BYTES: usize = 16 * KIB;

/// User command files a thread offers. Past it the rest are left out.
pub const COMMANDS_MAX: usize = 200;

/// Entries of one skill or command folder that are read. Past it the rest of the folder is left
/// out, and which entries are read depends on the order the system lists them.
pub const FOLDER_ENTRIES_MAX: usize = 1000;

/// One skill or command file that a prompt loads with `/<name>` or `$<name>`: a skill's text
/// or a command's template. Past it the text is cut, and the prompt says so and names the file.
pub const LOADED_FILE_MAX_BYTES: usize = 64 * KIB;

/// The text of 1 file or selection that a client attached to a prompt. Past it the text is cut, and
/// the prompt says so.
pub const ATTACHED_TEXT_MAX_BYTES: usize = 64 * KIB;

/// The user's latest prompts the Auto reviewer sees. Older ones are left out.
pub const REVIEW_USER_MESSAGES: usize = 8;

/// Characters of a prompt's typed text, and of its other text, that the Auto reviewer sees. A
/// longer one keeps its start and end.
pub const REVIEW_USER_MESSAGE_MAX_CHARS: usize = 1500;

/// Characters of a text the user typed that its `Asked` record holds. A longer one keeps its
/// start and end. Above what a compaction shows of 1 message, so its own cut takes this one out.
pub const ASKED_TYPED_MAX_CHARS: usize = 25_000;

/// The turn's other actions the Auto reviewer sees: the latest ones before the pending one, then
/// the next ones after it.
pub const REVIEW_OTHER_ACTIONS: usize = 20;

/// The session's latest rejected calls the Auto reviewer sees.
pub const REVIEW_REJECTIONS: usize = 10;

/// Characters of one other or rejected action the Auto reviewer sees. A longer one keeps its
/// start and end.
pub const REVIEW_OTHER_ACTION_MAX_CHARS: usize = 500;

/// Characters of the pending action the Auto reviewer sees. A longer one goes to the user
/// without a review.
pub const REVIEW_ACTION_MAX_CHARS: usize = 6000;

/// Characters of the changed files in 1 Auto review, about 10,000 tokens. What does not fit is
/// listed by path as not shown.
pub const REVIEW_FILES_MAX_CHARS: usize = 40_000;

/// Changed files an Auto review lists by path alone, once for the ones it does not show and
/// once for the ones an earlier review saw. The rest are only counted.
pub const REVIEW_FILES_LISTED: usize = 20;

/// Changed files the title of a permission request names. The rest are only counted.
pub const TITLE_FILES: usize = 3;

/// Lines around a changed line that the Auto reviewer sees.
pub const REVIEW_FILE_CONTEXT_LINES: usize = 2;

/// Characters of each such line.
pub const REVIEW_FILE_CONTEXT_LINE_MAX_CHARS: usize = 200;

/// The least part of a changed file worth showing. With less room left, an Auto review reads no
/// further file that the command does not name.
pub const REVIEW_FILE_PART_MIN_CHARS: usize = 1000;

/// Bytes of a changed file that cielR reads for the Auto reviewer. A longer one is not shown.
pub const REVIEW_FILE_MAX_BYTES: u64 = MIB as u64;

/// A changed file is hashed in pieces of this size, which fit in a processor's first cache.
pub const FILE_HASH_PIECE_BYTES: usize = 16 * KIB;

/// Characters of the project's instruction files the Auto reviewer sees. Longer text keeps its
/// start and end.
pub const REVIEW_INSTRUCTIONS_MAX_CHARS: usize = 4000;

/// Characters of an MCP tool's description, its server's own words, that the Auto reviewer sees. A
/// longer one keeps its start and end.
pub const REVIEW_TOOL_DESCRIPTION_MAX_CHARS: usize = 1000;

/// Characters of a block reason, the reviewer's or a failed request's. It lands in the
/// permission title and the session log, and a longer one is cut.
pub const REVIEW_REASON_MAX_CHARS: usize = 300;

/// How long an Auto review waits for the first words of the answer before it sends the request a
/// second time, on another connection. A review takes 1 to 2 s, and in one live thread some took
/// 29.6 s and more.
pub const REVIEW_SECOND_REQUEST: Duration = Duration::from_secs(8);

/// One Auto review, from send to the end of the answer, retries included. Past it the call
/// counts as not approved.
pub const REVIEW_TIMEOUT: Duration = Duration::from_secs(30);

/// Tokens a compaction keeps free below a model's context window: a thread compacts when its
/// context passes the window less this. At most `COMPACTION_RESERVE_MAX_PERCENT` of the window.
pub const COMPACTION_RESERVE_TOKENS: u64 = 16_384;

/// The largest share of a small context window, in percent, that the compaction reserve takes.
pub const COMPACTION_RESERVE_MAX_PERCENT: u64 = 25;

/// Tokens of the newest history a compaction keeps as it is, about. At most
/// `COMPACTION_KEEP_MAX_PERCENT` of the window.
pub const COMPACTION_KEEP_TOKENS: u64 = 20_000;

/// The largest share of a small context window, in percent, that a compaction keeps.
pub const COMPACTION_KEEP_MAX_PERCENT: u64 = 40;

/// Tokens of the user's own messages that a compaction keeps word for word next to the summary.
/// At most `COMPACTION_WORDS_MAX_PERCENT` of the window, and half of the room the rest leaves.
pub const COMPACTION_WORDS_TOKENS: u64 = 10_000;

/// The largest share of a small context window, in percent, that these messages take.
pub const COMPACTION_WORDS_MAX_PERCENT: u64 = 10;

/// The context past which a thread compacts whatever its model's window, so a 1,000,000 token
/// window does not make every later request 3 times larger.
pub const COMPACTION_CEILING_TOKENS: u64 = 300_000;

/// How far below the window it is given Claude Code compacts, on every model whose answers may
/// be 20,000 tokens or longer.
pub const CLAUDE_COMPACTION_RESERVE_TOKENS: u64 = 33_000;

/// A prompt that brings a Claude thread this close to a compaction is sent with every
/// instruction block it came with. Claude Code decides by an estimate of its own.
pub const CLAUDE_COMPACTION_NEAR_TOKENS: u64 = 50_000;

/// Tokens the context grows after a failed summary before a thread past only the ceiling tries
/// one again.
pub const COMPACTION_RETRY_TOKENS: u64 = 20_000;

/// The same for a thread in the reserve below its model's window, as a share of the reserve in
/// percent, so it tries again before the window is full.
pub const COMPACTION_RETRY_RESERVE_PERCENT: u64 = 50;

/// Characters of one tool result in a summary request. A longer one keeps its first and last
/// half of this.
pub const COMPACTION_SUMMARY_RESULT_MAX_CHARS: usize = 2_000;

/// The fewest characters a summary request that overflows on one item shortens the item to. An
/// overflow past that fails the compaction.
pub const COMPACTION_SUMMARY_ITEM_MIN_CHARS: usize = 2_000;

/// How much of a session log is read at once, while no line is longer.
pub const LOG_READ_BYTES: usize = 64 * KIB;

/// The longest line of a session log, since a `LogItem` has 32 bits for its length. Tests have a
/// lower one, so that they need no 4 GiB.
pub const LOG_LINE_MAX_BYTES: usize = match cfg!(test) {
    true => 16 << 20,
    false => u32::MAX as usize,
};

/// The entries of a native thread's history that may take memory in vain, for a compaction that
/// follows in the log.
pub const LOG_ENTRIES_IN_VAIN: usize = 2048;

/// How much of the session log a compaction reads at once, while no item is longer.
pub const LOG_READ_AHEAD_BYTES: u64 = 256 * KIB as u64;

/// Bytes of one tool result in the tail a compaction keeps. A longer one keeps the first and
/// last `COMPACTION_SUMMARY_RESULT_MAX_CHARS / 2` characters of each text.
pub const COMPACTION_TAIL_RESULT_MAX_BYTES: usize = 20 * KIB;

// The `ask_user` numbers are macros as well, so `concat!` can put them in the tool's description.
macro_rules! ask_user_max_questions {
    () => {
        4
    };
}
macro_rules! ask_user_min_options {
    () => {
        2
    };
}
macro_rules! ask_user_max_options {
    () => {
        4
    };
}
pub(crate) use {ask_user_max_options, ask_user_max_questions, ask_user_min_options};

/// Questions of one `ask_user` call, from 1. More fail the call.
pub const ASK_USER_MAX_QUESTIONS: usize = ask_user_max_questions!();

/// The fewest options of an `ask_user` question that has any. Fewer fail the call.
pub const ASK_USER_MIN_OPTIONS: usize = ask_user_min_options!();

/// Options of one `ask_user` question. More fail the call.
pub const ASK_USER_MAX_OPTIONS: usize = ask_user_max_options!();
