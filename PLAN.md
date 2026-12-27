# cielR: harness build plan

cielR is a small coding-agent harness written in Rust. It runs threads on a Claude subscription and a ChatGPT subscription, and Ciel drives it over ACP. The goal is the lowest RAM and CPU use the two subscriptions allow, with the same features a Ciel user has on the native Claude and Codex harnesses.

This plan builds the cielR binary. A second agent builds Ciel's side from `CIEL-PLAN.md`. The two meet at `reference/contract.md` and `reference/wire/`, which you own.

The harness is called cielR, and its command is `cielr`. It is a different thing from Ciel, the server that drives it. The name lives in one place, `src/identity.rs` (binary name, home folder, environment prefix), plus the crate name.

**Where everything is.** This plan and the files it names live in `/home/server/projects/cielR/` on Ash's server. Every path without a leading `/` is relative to that folder, which also becomes the harness's git repo in phase 0. Work there.

Work through the phases in order. A phase is done when every check passes, or when you have reported to Ash why one cannot.

## Decisions

Settled. Bring a problem with one of them to Ash before working around it.

Ash decided:

| Decision | Reason |
|---|---|
| The name is cielR | R for Rust and for lunR, and "C-L-R" said aloud is close to Ciel. |
| Rust, one binary, one process per Ciel thread, no TUI | Lowest memory and CPU. Ciel is the UI. |
| cielR comes bundled with Ciel. Its source has its own git repo. | The user installs Ciel and gets cielR with it, with no separate download. Ciel's repo stays TypeScript only: its build takes cielR's finished binaries. |
| Ciel talks to cielR over ACP on stdio | Ciel's shared ACP adapter already does approvals, MCP hand-off, resume and fork. |
| One cielR process serves one route, and Ciel shows each route as its own provider | A thread never changes route. A switch to another provider is Ciel's existing handoff. |
| The user chooses per thread between an agent's native harness and cielR | cielR sits next to Ciel's Claude and Codex providers. It replaces nothing. |
| Every feature a T3 Code thread has should work on an cielR thread, as long as cielR stays light | `reference/contract.md` lists them, and what is left out. |
| Claude subscription: Claude Code runs the model loop and keeps the history | Resume, fork and compaction use Claude Code's own features. |
| cielR runs the `claude` already installed on the machine | No 205 MB download, and new models arrive with Claude Code's own updates. |
| ChatGPT subscription: direct connection from cielR, no extra process | Lowest memory. |
| v1 extras: approval mode, skills, background shell, API-key routes | Ash chose all 4. |

Ash left the remaining choices to the planning agent, which decided on 2026-12-01:

| Decision | Reason |
|---|---|
| At most 2 idle Claude Code processes stay warm on a machine, for 2 minutes each. Every other one stops 5 s after its turn. | An idle Claude Code holds up to 184 MiB and wakes 15 times a second, and no flag shrinks it. A warm one answers the next prompt 0.3 s sooner. The budget bounds the cost and keeps the gain for the threads in use. |
| Ciel's tools reach Claude through Claude Code's own tool search | The request starts with 1.9 KB of tools in place of 31 KB or more, and loading a tool never rewrites the cached start of the thread. |
| ChatGPT turns run over a WebSocket, with SSE as the fallback | A turn with many tool rounds stops uploading its whole history on every round. Kept only if phase 5 measures a gain. It is off until Ash decides ("WebSocket" in `reference/native-routes.md`). |
| OpenAI's documented sign-in first, lunR's only if Ash's account is refused and Ash agrees | No borrowed client id, no private endpoint. |
| A cancel stops the turn's own tools and leaves background commands running | A dev server should survive a Stop, as it does in Claude Code. |
| cielR wakes the agent when a background command ends | That is how an agent that started a build continues when the build is done. |
| Auto mode has an automatic reviewer: Claude Code's own on the Claude route, lunR's on the others | Ash asked for it. Ciel's Auto means the provider reviews routine actions and asks about the rest. |
| cielR removes Ciel's repeated instruction blocks itself | It saves about 1,800 tokens after every release of a thread and needs no change in Ciel. |
| cielR has read-only `grep`, `find` and `ls` tools, web search, and the user's own MCP servers and commands | The native harnesses have them. The search tools also let plan mode and review guides read a checkout without a shell. |
| cielR prunes its own old sessions | Ciel never tells an ACP agent to delete one. |

## Open for Ash

Take the default until Ash answers. Ask with the question tool when an item blocks you.

1. **A GitHub repo, its visibility and license.** Default: a local git repo. Push nothing.
2. **Terms.** Anthropic requires its Commercial Terms for running Claude Code inside a product, and OpenAI's plan route is a preview whose eligibility is per account. Default: cielR stays private to Ash, on Ash's own machines. Sharing it with anyone else is a separate decision for Ash.

## What to expect from memory

Measured on Ash's server on 2026-12-01.

- **cielR itself.** A reviewer's test build of the stack below (tokio current-thread, reqwest, rustls, ring) used 5.6 MB RSS after one HTTPS request, of which 0.86 MB was private memory, and woke 0 times in 80 s.
- **The Claude route** runs Claude Code while a thread is in use: 168 MiB private right after start and 184 MiB after short turns when no other Claude Code shares its pages, about 70 MiB less when one does. Ciel's Claude adapter today runs the same program for as long as the session is open. cielR cannot make it smaller, so it makes its life shorter and caps how many wait idle.
- **The ChatGPT route** runs cielR alone.
- **Idle threads** cost 0 MB today and with cielR: Ciel releases a session after 2 idle minutes.
- `CIEL-PLAN.md` phase G measures cielR against Ciel's native providers on the same tasks. No saving is claimed before that.

## Budgets

Measure at the end of phases 2, 3, 5 and 6 with `scripts/judge.sh --budgets`, on a standalone cielR driven by a script, and report the numbers. If one is missed, report it with the cause. The budgets are Ash's to change. No budget assumes a prewarm notification, because nothing sends one yet.

The fixture thread comes from `thread_150k` in `scripts/judge/chatgpt.py`: 150,000 tokens since its last compaction, 400 items, tool results up to 50 KB, and 2 images of 1 MiB each.

Memory of the cielR process, read from `/proc/<pid>/smaps_rollup`, in MiB of private memory:

| State | Budget |
|---|---|
| Idle `cielr acp`, new empty session | 3 |
| Idle, fixture thread loaded on the ChatGPT route | 8 |
| Peak while that thread sends 1 request over HTTP | 16 |
| 60 s after that request | 10 |
| cielR on the Claude route, next to Claude Code | 4 |

- The request body is written to the connection as it is built, with each image read from its file in pieces, so the peak does not grow with the images.
- On Linux, cielR's own heap (`heap.rs`) gives most of the memory a peak leaves free back while the thread works on. Nothing has to ask for it at the end of a turn.

Claude Code processes, on the Claude route:

- Report Claude Code's memory as PSS, and say how many other Claude Code processes ran.
- With 5 threads that each finished a turn, at most 2 Claude Code processes exist 10 s later, and none 125 s later.

CPU:

- An idle cielR makes 0 voluntary context switches in 30 s, counted from `/proc/<pid>/task/*/status`. The window starts 30 s after the last activity. cielR keeps its HTTP client and sets no timer on it.
- `ptrace` attach is off on this server (`kernel.yama.ptrace_scope` is 1). To trace, start cielR under `strace -f -o <file>`.

Speed, each as the median and the slowest of 20 runs:

- `cielr acp` answers `initialize` within 20 ms of spawn.
- cielR adds 5 ms or less between a provider stream event and the ACP update it causes.
- A tool result reaches the next model request within 5 ms of the tool finishing.
- `session/resume` of the fixture thread answers within 50 ms on the ChatGPT route.
- On the Claude route, the first model request leaves within 0.1 s of the prompt when Claude Code is warm, and within 0.6 s when cielR has to start it.

Tokens:

- cielR's base system prompt is 1,500 tokens or less.
- The first request of a thread carries 4,000 tokens or less of system prompt and tool definitions, not counting project files, skills and Ciel's own instructions.

## Limits

Each limit is a constant in `src/limits.rs`, and each has a test.

| What | Limit | When it is hit |
|---|---|---|
| One ACP line | 32 MiB | The request fails with class `internal`. |
| One image | 5 MiB | The prompt or tool result fails with a message. |
| Images in one request of a thread, as base64 | 20 MiB | The oldest images become a line of text, down to 10 MiB, which costs one request without a cache hit. Images the model has not seen yet and those of the running turn's prompts stay. |
| One tool result in the history | 50 KB | Cut, with the file path of the full output. |
| One command's output file | 50 MiB | cielR keeps reading the command's output and drops it, so the command can finish. |
| Lines to the client that are not written when a model request goes out | 0 | The request waits until they are, up to 100 ms. After a wait that ran out there is no other until the client reads a line. |
| Lines to the client that are unread when a `write` or `edit` starts | 256 KiB | The call waits until fewer are unread, up to 1 s. After a wait that ran out there is no other until the client reads a line. |
| Queued steering messages | 16, and 8 MiB together | A further prompt fails with class `internal`. |
| Background commands per thread | 8 | The 9th call fails with a tool error. |
| Read-only tools running at once | 8 | The rest wait. Calls of MCP tools do not count: one may wait for another thread, which needs a slot itself. |
| The user's MCP servers in a thread | 32 | The rest are left out with a warning. |
| Tools 1 `find_tools` call adds | 10 | The result names the other matches. |
| What a stdio MCP server writes between 2 answers, or leaves unread | 16 MiB | cielR stops it, and its calls fail. |
| Start and tool list of a user's MCP server | 60 s | Its call or search fails. |
| The form about a project's MCP server | 2,000 characters | The server is left out with a warning. |
| Answers to an HTTP MCP server's own requests at once | 8 | Further requests get no answer. |
| Warm Claude Code processes per machine | 2 | A further one stops 5 s after its turn. |
| The head of an HTTP answer | 408 KiB and 100 header lines, 8 KiB from a proxy | The request fails. |
| What an HTTP server writes around the chunks of 1 answer | 16 KiB | The request fails. |
| An HTTP answer that comes while cielR still sends the request | 256 KiB | cielR leaves the rest of the request unsent. |
| A provider's error answer | 64 KiB, or 128 KiB of it when they are here already | The rest is ignored. |
| Reads at once from an HTTP connection between 2 requests | 8 | cielR closes the connection. |
| Session data on disk | 30 days since last use | Pruned, see "Session log". |

## Architecture

```
build.rs             the order of functions and constants in the Linux binary
scripts/layout/      the list of what threads run, which that order comes from, and what records and checks it
src/
  main.rs            subcommands: acp, run, login, status, skills, sessions
  identity.rs        the name, in one place
  limits.rs          every limit above
  heap.rs            cielR's own heap on Linux
  cached.rs          reads of a file that never wait for a disk
  image.rs           an image file as base64, piece by piece
  roots.rs           the root certificates of a Linux system
  unread.rs          the lines that wait until the client reads them
  acp/               ACP agent on stdio
  session/           one thread: state, log, turn control, steering queue, lock
  engine/
    mod.rs           the Engine trait: start a turn, steer, interrupt, compact, fork, prewarm, close
    native.rs        cielr runs the model loop (routes chatgpt, openai, anthropic)
    claude_code.rs   Claude Code runs the model loop (route claude)
  model/             responses.rs, anthropic.rs, sse.rs
  auth/              store.rs, chatgpt.rs
  tls.rs, roots.rs   the TLS settings, and the certificates of a Linux system
  http/              the HTTP/1.1 client of everything above: url, proxy, connect, link, upload, answer
  tools/             read, grep, find, ls, write, edit, bash, background, ask_user, todo, plan, truncate, registry
  mcp/
    client.rs        cielr as client of Ciel's MCP server and the user's, over HTTP and stdio
    stdio.rs         the child of a stdio server
    config.rs        the user's mcp.json files, approvals of a project's servers, kept tool lists
    user.rs          the user's servers in a thread, and find_tools
    secrets.rs       takes a server's secrets out of messages
    toolbox.rs       a thread's MCP tools for every engine: servers, tools offered, calls
    output.rs        an MCP result as a `ToolOutput`
    sdk_server.rs    cielr's tools served to Claude Code over its control channel
  proc.rs            starting, containing and stopping child processes, for every caller
  prompt/            base prompt, instruction files, skills, user commands
  approvals.rs
```

**A process serves the route named by `--route`.** The route picks the engine. Tools, approvals, the MCP client, the prompt builder, the session log and the ACP layer are shared.

**The tool registry** marks each tool read-only or not, and lists tools in one fixed order. Read-only tools may run in parallel on every route.

**Child processes** go through `proc.rs`: Claude Code, shell commands, background commands, stdio MCP servers.

- On Linux each child starts in its own process group with the parent-death signal set, and is stopped by killing the group. The signal reaches only the direct child, and only while the thread that spawned it lives, so children are spawned from the main thread.
- A SIGTERM, a Ctrl-C and the end of its terminal end `cielr acp` like a closed stdin, so it stops every command. If cielR itself is killed with SIGKILL, grandchildren can survive. Under Ciel they do not, because Ciel contains cielR's process tree (`CIEL-PLAN.md` keeps and checks that). Standalone, or on a Linux without systemd, cielR promises only that direct children die. The rest of a command lives on until it ends or prints, since nobody reads its pipe anymore. Preventing that takes a small helper process per command that holds a pipe to cielR and kills the group when the pipe closes.
- On Windows each child is created suspended, assigned to a kill-on-close job object, then resumed.
- A command that daemonizes out of its group is outside every guarantee, and the bash tool's description says so.

**Session log.** `~/.cielr/sessions/<session id>.jsonl`, with the thread's images in `<session id>.blobs/` and shell output in `<session id>.out/`. Files have mode 0600.

- Line 1 is a header: log format version, session id, cwd as Ciel sent it, route, the sign-in registration the thread was made under, parent id, and for a fork the session whose prompt cache it reads. It is written to a temp file and renamed into place.
- A `prefix` line holds the exact system prompt and tool list of the thread. It is written at the first prompt and again after each compaction. A resume reuses it byte for byte.
- Each later line is one finished item with an increasing sequence number: user message, assistant text, thinking, tool call, tool result, turn end, compaction, config change, tools offered, the hashes of instruction blocks the thread holds, a background command's start, its exit and whether the model has been told. Stream deltas are never written.
- A `turn end` line holds the turn id of the contract. On the Claude route it also holds the uuid of the turn's last `assistant` line and the current Claude Code session id.
- **Write order for tools.** The tool call line is written and synced to disk before a tool that is not read-only runs. Its result line is written before the next model request is sent. The file is synced again at the end of each turn.
- **Loading.** A partial last line is ignored when reading. Before the first append, under the session lock, it is cut off the file. A tool call without a result gets the result "interrupted, outcome unknown" and is never run again. A line whose sequence number repeats an earlier one is dropped. A bad line elsewhere fails the load with class `session_missing` and a message that names the file.
- **The lock** is `~/.cielr/sessions/<session id>.lock`, taken with `File::try_lock` at a thread's first prompt and held until the session closes. If another process holds it, cielR waits up to 3 s, then fails the prompt with class `session_busy`.
- **A fork reads its source without the lock.** It copies the source's lines up to the `turn end` it forks from, or up to the last `turn end` when none is named, so a half-written turn of a running source never enters the fork. Images are hard-linked into the fork's folder. On the Claude route the `config` lines after that point stay out, and a compaction after it fails the fork.
- On native routes the log is the model's history. An item is kept as the provider's finished JSON, bytes as they came, where a replay needs it (reasoning items, call ids, namespaces, thinking signatures).
- Memory does not hold the history. A native thread keeps of each item since the last compaction where it is in the log, how long it is, a checksum, and the names of its images. A request reads the items from the log in pieces while it is written to the connection, from the page cache without another thread where that never waits for a disk, and otherwise on the blocking pool. It never waits on Linux from 6.5 on, for a log that cielR's user owns, on a file system that has such reads (ext4, xfs and btrfs do, tmpfs and NFS do not), and without a filter of system calls. The Claude route keeps its own short records in memory. A read that fails, ends early or finds an item with another checksum breaks the request off and fails the turn, so half a request never counts as one.
- **Pruning.** At most once a day, when an `cielr acp` process starts, cielR deletes the log, images and output of every session not opened for 30 days, taking each session's lock first and skipping the ones it cannot take. `cielr sessions delete <id>` deletes one now. Claude Code's own transcripts are Claude Code's to clean up. A thread whose data is gone fails its resume with `session_missing`, and Ciel carries on with its own handoff.

**Instructions are read at thread start and again at each compaction**, on every route. Claude Code freezes its system prompt the same way.

**Dependencies.** Pin exact versions and commit `Cargo.lock`.

- `tokio`, current-thread runtime, with only the features in use. Shell, DNS and lock work stays off the reactor, on at most 4 blocking threads, and so does file work, except for a request's reads of what the page cache of Linux holds.
- HTTP/1.1 by hand in `src/http`, over tokio's `TcpStream` and `rustls` with `ring`. An HTTP crate brings a megabyte of code for what cielR never asks of it. `httparse` reads the heads of answers, `url` the addresses, and `socket2` sets the keepalive options. One client per process, kept, without an idle timer.
- `rustls-platform-verifier` trusts what the system trusts. On Linux `src/roots.rs` reads those certificates faster, at the paths that `openssl-probe` finds: the bundle at the start, and the folder with a file for each root only when the bundle refuses a server. Where the binary has the same bytes, which `build.rs` packs from `webpki-roots`, it keeps no own copy. The files alone say what is trusted.
- `serde_json` with `raw_value`.
- ACP: write the JSON-RPC line reader and the message types by hand with serde, against `reference/wire/`. The `agent-client-protocol` crate is the reference for field names. Its `stdio` feature brings a second thread pool, and Ciel's `initialize` request is a hybrid of 2 protocol versions that a strict parser may refuse.
- MCP by hand. As a client over HTTP: Streamable HTTP with `initialize`, `notifications/initialized`, `tools/list` with pagination, `tools/call`, JSON and SSE answers, the session and protocol-version headers, a new session when the server answers 404 for an expired one, and a timeout per call. cielR sends the headers Ciel gave it unchanged and adds none: Ciel puts its own header there when it wants the short tool list (`packages/provider-acp/src/server/adapter.ts:1140-1141`). Only the protocol headers and the shared HTTP client's `User-Agent` go out besides them, and a header of Ciel's with a protocol header's name is dropped. As a client over stdio: the same methods on a child's pipes. As Claude Code's server: the methods in `reference/claude-route.md`.
- Release profile: `lto = true`, `panic = "abort"`, `strip = true`, `codegen-units = 1`. The reviewer's probe binary was 2.5 MB.

## Reference files

| File | Read when |
|---|---|
| `reference/contract.md` | Before deciding how any command or ACP method behaves. You own it. |
| `reference/wire/` | Writing or testing anything on the ACP wire. You own it. |
| `reference/ciel-requests.md` | At the start of every phase. The Ciel agent writes its requests there. |
| `reference/claude-route.md` | Working on `engine/claude_code.rs` or `mcp/sdk_server.rs`. |
| `reference/native-routes.md` | Working on `engine/native.rs`, `model/`, `auth/` or compaction. |
| `spike/claude-persistent.mjs` | To see the Claude route work offline, or to recheck it on a new Claude Code version. |

lunR is the reference for behavior. Port the behavior, not the TypeScript structure. Leave lunR's checkout as it is.

## Working rules

- **Live requests spend Ash's plan.** Build and test offline. Each phase names its live checks. Run them in one sitting, with short prompts.
- **Sign-ins.** Claude Code is signed in on this server. The ChatGPT route needs Ash to sign in once. When phase 1's offline checks pass, ask Ash with the question tool, and go on with phase 2's offline work while you wait.
- **cielR never reads `~/.claude/.credentials.json` or `~/.codex/auth.json`**, and never sets `ANTHROPIC_BASE_URL` outside a test.
- **Tests are focused.** One test per behavior that can break. Each test in a phase's list is its own test, with its own time limit.
- **A test that needs the `claude` binary fails when the binary is missing**, unless `CIELR_SKIP_CLAUDE_TESTS=1` is set. Such a test runs Claude Code with a scratch `CIELR_CLAUDE_CONFIG_DIR`, never against Ash's sign-in or transcripts.
- **Heavy commands** go through `agent-build <command>` when it exists on the host.
- **Ash's live T3 Code and its data stay untouched.** Never run a `t3` command.
- **The Ciel agent uses `dist/`.** At the end of each phase, run `scripts/release.sh` and tell Ash the phase is done. The script builds every target into a temp folder and then renames the results into place, so `dist/` never holds a half-written file:
  - `dist/cielr`: the Linux build for this server, which the Ciel agent runs.
  - `dist/release/<platform>-<arch>/cielr` or `cielr.exe`: one per target Ciel bundles, named the way Ciel names platforms (`linux-x64`, `win32-x64`).
  - `dist/release/manifest.json`: the version, the wire version, the git commit, the phase, and each file's path and SHA-256. Ciel's build reads this file.
- **Ciel's requests.** Read `reference/ciel-requests.md` at the start of every phase. Answer a request that blocks the Ciel agent before you publish the next `dist/cielr`, with a change to cielR and the contract or with a reason, under "Answers to Ciel" in the contract.

## Phase 0: scaffold and wire fixtures

1. Rust is installed in `~/.rustup` but not on `PATH`. Add `~/.cargo/bin` to `PATH` for your commands. Pin the toolchain in `rust-toolchain.toml`.
2. Run `rustup target add x86_64-pc-windows-gnu`. The server has the MSVC Windows target, which cannot link here.
3. The server has no C compiler. Write `scripts/zig-cc`, a wrapper around `zig cc`, and point cargo's linker and `CC` at it in `.cargo/config.toml`, for both targets. The reviewer built the stack this way in 44 s.
4. `git init` in `/home/server/projects/cielR`. Keep `PLAN.md`, `CIEL-PLAN.md`, `reference/` and `spike/`. Ignore `target/` and `dist/`.
5. Create the crate with the module layout above, the dependencies, `identity.rs` and `limits.rs`. Cargo downloads the libraries from crates.io.
6. Write the repo's `AGENTS.md`: what cielR is, the build, lint and test commands including the zig wrapper, and one pointer line per reference file.
7. Write `scripts/measure.sh`, which prints every number under "Budgets" for a running cielR, and `scripts/release.sh`, which fills `dist/` as "Working rules" describes. The Linux release build targets `x86_64-unknown-linux-musl` and is linked statically, so the bundled binary runs on any Linux of that architecture. Add that target with rustup too.
8. Write `reference/wire/`, in the format the contract gives, with `VERSION` at 1. Take Ciel's side of each exchange from Ciel's code and its recorded Grok and Antigravity transcripts (`apps/server/src/orchestration-v2/testkit/fixtures/`), starting with the exact `initialize` request Ciel sends (`packages/effect-acp/src/client.ts:693`). For `background-wake`, follow Grok's `grok_background_bash` fixture. Write cielR's side from the contract.

Done when:

- `cargo build --release` succeeds and `cielr --version` prints.
- `cargo build --release --target x86_64-pc-windows-gnu` links a `cielr.exe`. Every later phase keeps it building.
- `scripts/release.sh` produces `dist/release/` with a `linux-x64` and a `win32-x64` binary and a manifest whose hashes match the files.
- `cargo fmt --check`, `cargo clippy -- -D warnings` and `cargo test` pass.
- Every file in `reference/wire/` parses, and a test checks that each of cielR's lines in them deserializes into cielR's message types.
- You told Ash that the Ciel agent can start phases A, C and F of `CIEL-PLAN.md`.

## Phase 1: native engine on the ChatGPT route

Read `reference/native-routes.md` and `reference/contract.md` first.

1. `model/sse.rs` and `model/responses.rs` against a fake server: encoding with the system prompt as a `developer` item and tools in namespaces, decoding, retries, deadlines, the usage-limit rule.
2. `tools/`. Port the behavior of lunR's `packages/coding-agent/src/core/tools/` at `4b03013b`:
   - `read`: `path`, `offset` (first line, from 1), `limit` (lines). At most 2,000 lines or 50 KB, and the result says where it stopped. Images come back as image content. Read-only.
   - `grep`, `find`, `ls`: lunR's parameters and limits (100 matches, 1,000 results, 500 entries). Read-only. They skip what `.gitignore` skips.
   - `write`: `path`, `content`.
   - `edit`: `path`, `edits` as a list of `{oldText, newText}`. Each `oldText` must match exactly once. All edits of a call apply, or none. Keep the file's line endings and BOM. Leave out lunR's fuzzy matching.
   - `bash`: `command`, `timeout` in seconds, default 120, counted from the start of the command. The result is the last 2,000 lines or 50 KB. When that cuts the output, all of it goes to a file under `<session id>.out/`, and the result names the file. Non-UTF-8 bytes are replaced. A timeout or interrupt kills the process group. The child's environment has no provider key and no sign-in token.
3. `prompt/`: the base prompt, then global instructions, then project instructions. Global: `~/.cielr/AGENTS.md`, or `~/.claude/CLAUDE.md` when that is missing. Project: every `AGENTS.md` or `CLAUDE.md` from the cwd up to the repository root, outermost first. When a folder has both, `AGENTS.md` wins. On native routes the environment (cwd, OS, shell, date, git branch) is an input item after the first user message.
4. `engine/native.rs` and the session log with its rules.
5. `auth/`: the store with its registrations, the lock, and `cielr login chatgpt` on the documented route.
6. `cielr run`, per `reference/contract.md`, with `--read-only`. Without `--print` it runs one full turn with every tool in the current folder and prints the events, which is what the tests and live checks of this phase drive.

Done when these offline tests pass, each its own test:

- A text answer.
- A scripted loop of 3 requests with 2 tool rounds, with a call dispatched by namespace and name and its result sent back with the same `call_id`.
- A reasoning item replayed on the next request.
- 2 read-only calls overlap. A write followed by a read of the same file run in order.
- A 429 without a usage-limit code is retried. A 429 with one fails at once with class `usage_limit`. A usage limit inside a `response.failed` event does the same.
- A refused connection is retried. A pooled connection the server closed is retried. A stream silent for longer than the deadline fails.
- A 401 refreshes once and retries. 2 requests that get a 401 at the same time make 1 refresh.
- A stream that breaks off mid tool call fails the request and runs no tool.
- An interrupt during a tool kills the command's whole process group, with a grandchild running.
- A log with a partial last line loads, and the next append leaves a valid file.
- cielR killed right after a `write` ran: on load the call has the result "interrupted", and the tool does not run again.
- 2 processes refreshing at once make 1 refresh request. A sign-in during a refresh loses nothing.
- A thread made under one registration still uses it after another was made current, and fails with class `auth` once its own is signed out.
- SSE with CRLF, a split UTF-8 character and a multi-line `data:` decodes.
- A resume sends a byte-identical system prompt and tool list after `AGENTS.md` changed on disk.
- With an OpenAI key, a change of thinking level appends a `configuration_update` item and leaves every earlier byte of the request unchanged. The ChatGPT plan refuses the item, so there the level at the top changes.
- `cielr run --print` with a 100,000 character prompt on stdin prints only the answer. With `--read-only` the model reads a file and cannot write one. A provider failure prints nothing on stdout and exits non-zero.
- Each limit in "Limits" that this phase can reach.

And these live checks pass, after Ash signs in:

- The sign-in works from this server, through the port forward or the paste.
- 1 model list, 1 plain answer, and 1 tool round with a reasoning item replayed. These prove the tool shapes and the fields OpenAI's pages do not mention.
- In a scratch git repo with a planted bug, `cielr run` leaves the repo's test passing. Record the request count.
- On a thread whose prefix is above 1,024 tokens, the third request reports cached input tokens of at least 80% of the second request's input tokens.
- In mode `auto`, a build command runs with no prompt and a command that deletes a folder outside the workspace reaches the user, with the default review model. Record the time a review adds.
- Then, each on its own request: add a tool through `additional_tools`, add a second tool to the same namespace, change the thinking level through `configuration_update`, offer `web_search`, and set a service tier. Record for each whether the route accepts it and whether the next request still reads the cache. A refused one is left out of cielR and reported.
- If the account was refused, you asked Ash about lunR's route and did what Ash chose.

## Phase 2: ACP and the thread features

Read `reference/contract.md`. It and `reference/wire/` are the specification for this phase.

1. `cielr acp --route <id>` with the capabilities, methods, config options, session rules, turn rules and error classes of the contract, including turn ids, a fork from a turn, per-turn usage, and the removal of repeated instruction blocks.
2. `mcp/client.rs` over HTTP, with a re-list after each `tool_search` call, found tools added to the thread, and the offered tools kept in the session log.
3. The tools `ask_user`, `todo_write` and `propose_plan`, mode `plan`, and `allow_always`.
4. Mode `auto` with the reviewer of `reference/native-routes.md`.
5. Compaction on native routes, per `reference/native-routes.md`, with `compaction_update` for automatic and requested compactions.
6. Skills and user commands.
   - Skills: `*/SKILL.md` in `~/.cielr/skills`, `~/.claude/skills`, `~/.agents/skills`, `<cwd>/.claude/skills` and `<cwd>/.agents/skills`. Read `name` and `description` from the frontmatter. When 2 share a name, the first folder in that order wins. List each skill's name, description and file path in the prompt.
   - User commands: `*.md` in `~/.cielr/commands`, `~/.claude/commands`, `<cwd>/.cielr/commands` and `<cwd>/.claude/commands`. A command is a prompt template: its text replaces the prompt, with `$ARGUMENTS` replaced by what followed the name.
   - Send both in `available_commands_update` and print them from `cielr skills`.
7. `cielr status --json` and its cache, and `_cielr/prewarm`.
8. Replace cielR's hand-written lines in the phase 2 cases of `reference/wire/` with lines recorded from the running binary, and keep the test that replays each file.

Done when these offline tests pass against a fake model server and a fake MCP server, each its own test:

- Ciel's exact `initialize` request gets the version 1 answer.
- New session, then a turn with a tool call and a granted permission, in mode `ask`. The prompt's answer carries the turn's token counts.
- A rejected permission reaches the model as a failed tool result. After `allow_always` for an edit, the next edit does not ask.
- Mode `auto`: an edit inside the workspace runs with no review request. A shell command the fake reviewer allows runs with no permission request. One it blocks becomes a permission request that carries the reason. A reviewer that times out counts as a block. The reviewer's request holds the user's messages and the pending action, and no tool result.
- A steering prompt: the first prompt is answered `end_turn` at once, and the second when the turn ends. Every update of the turn carries the same turn id. A steering prompt with an image.
- 2 steering prompts in one turn. Each of the 3 prompts is answered once.
- A cancel before the model request leaves, a cancel during a tool, and a cancel while a permission waits. A new prompt works after each.
- A model change, an effort change and a mode change through `session/set_config_option`, each taking effect at the moment the contract names. A value the option does not offer fails with code `-32602`.
- Release and resume: `session/close`, a new process, `session/resume`, and the next request carries the history. No history is sent to the client.
- `session/resume` of an unknown id fails with class `session_missing`. `session/resume` of a thread another process holds succeeds, and its first prompt fails with class `session_busy` after 3 s and leaves the log untouched.
- A signed-out route: `session/resume` succeeds, and the prompt fails with class `auth`.
- A fork in a new process while the source is open in another and in the middle of a turn: the fork has the source's history up to its last finished turn, and both then continue apart.
- A fork from an earlier turn has the history up to that turn only. A fork of that fork from a turn it inherited. A fork into a different cwd rebuilds the system prompt.
- A prompt whose leading instruction blocks repeat ones the thread holds reaches the model without them. A changed block is kept. After a compaction the blocks are kept again.
- Questions: 1 single choice, 1 with free text allowed, 1 with several answers, and 4 at once, each in the contract's field shape. A declined form.
- `todo_write` sends a `plan` update with the entries.
- Mode `plan`: `write` is refused without asking, and `propose_plan` sends the `plan_update` and ends the turn with no further model request.
- The fixture thread compacts and continues with the summary and the kept tail. A context-overflow error compacts and retries once. A thread past the 300,000 token ceiling compacts on a 1,000,000 token window. `/compact keep the test names` passes its instructions to the summary. A tool found before a compaction is still callable after it. Each sends `compaction_update` from `in_progress` to `completed`.
- A tool listed only after `tool_search` is callable in the same turn, and is still offered after a resume against an MCP server that no longer lists it.
- A failing MCP server leaves the turn working. A call whose connection drops is reported as "outcome unknown" and is not sent twice.
- cielR lists no MCP tools before the first prompt arrived.
- Every error class of the contract arrives with its code and data from the method the contract names.
- stdin closing ends the process within 1 s, with a command still running, and the command is gone.
- `cielr status --json` answers within 50 ms, starts no process, and reports `uninitialized` with no cache.
- 2 skill folders with the same skill list it once. `/<skill>` and `$<skill>` both load it. A user command's template replaces the prompt.
- Sessions not opened for 30 days are pruned, newer ones and locked ones are kept.

And:

- Live, on the ChatGPT route: a prompt that names a skill makes the model read that skill's file.
- The budgets are measured and reported.
- `dist/cielr` is updated and you told Ash that the Ciel agent can start phase B.

## Phase 3: Claude subscription route

Read `reference/claude-route.md`. Run the spike once.

1. `mcp/sdk_server.rs`, with cielR's tools always loaded and Ciel's tools deferred.
2. `engine/claude_code.rs`, following "Rules that follow" in the reference.
3. Sign-in state, model discovery, `cielr login claude`, the tested-versions constant, and `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR`, whose names live in `src/identity.rs`.
4. `cielr run --print --route claude`.

Done when these tests pass with the real `claude` binary against a fake upstream and a scratch `CIELR_CLAUDE_CONFIG_DIR`, each its own test:

- A tool turn with a granted permission.
- 2 read-only calls overlap.
- `CIELR_CLAUDE_PATH` and `CIELR_CLAUDE_CONFIG_DIR` pick the binary and config folder, an empty value counts as unset, and a status cache built with other values reports `uninitialized`.
- A steer during a tool call, a steer during the final answer, and 2 steers in one turn. Each ACP prompt is answered exactly once, and every update carries the turn's one id.
- 2 identical prompts in a row are told apart.
- A cancel before Claude Code took the prompt up, and an interrupt during a held tool call, which stops the command.
- An effort change without a restart. A model change with one.
- A prompt that starts with `/clear` reaches the model as text and the history survives.
- `/compact` from the client compacts, and the client sees `compaction_update` go from `in_progress` to `completed`. An ordinary turn sends no `compaction_update`.
- A Ciel tool that is not in the first request is found through tool search and called. The always-loaded tools in the request are the same before and after, byte for byte.
- The model's `ask_user`, `todo_write` and `propose_plan` calls work as in phase 2, and `propose_plan` ends the turn.
- Mode `auto`: a call Claude Code's safety check approves runs with no permission request, and one it flags becomes a permission request that carries the reason.
- Release and resume in a new process. On `session/resume` Claude Code is started once, also when a model change follows within 100 ms. On `session/new` it is started at the first prompt.
- A fork in a new process while the source's Claude Code is running a turn: the fork holds the history up to the source's last finished turn.
- A fork from an earlier turn, and a fork of that fork from a turn it inherited.
- A fork from a turn older than the source's last compaction fails with class `session_missing`.
- A fork whose process exits before its first prompt works on its next start.
- Claude Code killed 150 ms into a new thread's first turn, and killed during a fork's first turn: in both cases the prompt fails with class `claude_unavailable` and the next prompt works.
- A `--resume` that Claude Code refuses with "No conversation found" falls back to a fresh session whose first frame carries the logged messages.
- Claude Code killed during a later turn: the next prompt works and the model sees the history.
- Recorded failures map to the contract's classes: a 429, a 529, a usage-limit result, a rejected `rate_limit_event`, an authentication failure.
- With 3 threads that each finished a turn, 2 Claude Code processes stay and the third is gone after 5 s. All are gone after 125 s. `_cielr/prewarm` starts one before the prompt.
- After `session/close`, no Claude Code process is left.

And these live checks pass:

- In a 3-turn thread, the cache-read tokens of each request are at least 90% of the previous request's total input tokens. The same holds for the first request after Claude Code was stopped and started again, and after a release and `--resume`. A thread that rewrites its history to the cache on every request costs about 25 times more for that history, and lunR lost caching this way once.
- After the model loads a tool through tool search, the next request still reads the cache.
- A web search runs and shows as a tool card.
- In mode `auto`, an ordinary shell command runs with no prompt, and a command that deletes a folder outside the workspace reaches the user.
- Every item under "Unverified" in `reference/claude-route.md` is moved to "Verified" with what you saw, or reported to Ash.
- The budgets are measured and reported.
- `dist/cielr` is updated and you told Ash that the Ciel agent can start phase D.

## Phase 4: plan usage

1. On the Claude route, read the plan's windows with `get_usage` once per start of Claude Code, and from `rate_limit_event` lines.
2. On the ChatGPT route, OpenAI documents no usage reading for the plan route. Report no windows, and set `externalUsage`.
3. Put the result in the status document's `usageLimits`.

Done when:

- A recorded `get_usage` answer produces `usageLimits` windows in `cielr status --json --route claude`.
- `cielr status --json --route chatgpt` has an empty window list and the manage link.

## Phase 5: WebSocket turns, API-key routes, the user's MCP servers

1. **WebSocket turns**, per `reference/native-routes.md`, with SSE as the fallback.
2. **API-key routes.** `cielr login anthropic` and `cielr login openai`, the Anthropic client, and the OpenAI key route on the shared Responses code.
3. **The user's MCP servers**, per "Tools" in the contract, over HTTP and stdio.

Done when:

- Offline, against a fake WebSocket server: the second request of a turn sends only the new items and `previous_response_id`. `previous_response_not_found` and a socket dropped before any output each fall back to a full request and the turn finishes. A socket dropped after output began fails the request and replays nothing. After a compaction the next request is a full one. After the turn the socket is closed.
- Live, on the ChatGPT route, the same 20-round scripted task over SSE and over WebSocket, 3 runs each: report the bytes uploaded, the time from each tool result to the next first token, and the cached tokens. If WebSocket is not faster, leave it off by default and say so.
- Offline fixture tests pass for both key routes. A live check runs only if Ash gives a key.
- A stdio MCP server from `~/.cielr/mcp.json` is started at the first call to its tool, asks for permission in mode `ask`, and is gone after `session/close`.
- The budgets are measured and reported.
- `dist/cielr` is updated and you told Ash that the Ciel agent can add the 2 key routes.

## Phase 6: background shell

Both routes have all of it.

1. `bash` gains `background: true`. Add `bash_output {taskId}` (read-only) and `bash_stop {taskId}`.
2. The contract's background updates, with the ACP tool call `in_progress` while the command runs.
3. The exit notice and the wake, per "Background commands" in the contract. On the Claude route follow rule 11 of `reference/claude-route.md`.
4. `session/close` and the end of the process stop every command of the thread. A cancel does not.
5. Replace cielR's hand-written lines in the 2 background cases of `reference/wire/` with recorded ones.

Done when, offline, on a native route and on the Claude route:

- A background `sleep` shows as `in_progress`, its output can be read, and `bash_stop` ends it with a final update and no wake.
- A command that ends by itself with no turn running starts a turn: updates arrive with no prompt open, the model's answer mentions the exit, and the last update is `usage_update`.
- A prompt that arrives during that turn is answered when the turn ends.
- 2 commands that end within 1 s of each other start 1 turn.
- A command that ends during a turn is reported to the model with the turn's next request and starts no extra turn.
- A cancel leaves a background command running. `session/close` ends it.
- cielR killed after writing an exit to the log and before the wake turn: after a resume the notice is sent once, marked as possibly repeated.

And:

- The budgets are measured again and reported.
- `dist/cielr` is updated and you told Ash that the Ciel agent can start phase E.

## Phase 7: Windows

Ciel's server runs on Windows and Linux. Ash's desktop is Windows.

1. `bash` runs commands through Git Bash, found from a setting, then Git for Windows' default paths, then `PATH`.
2. Job objects in `proc.rs`, tested under the way Ciel ends a provider on Windows (`packages/provider-acp/src/server/AcpSessionRuntime.ts:1677`).
3. `claude` resolved with `PATHEXT`, and a `claude.cmd` launched through `cmd /c`. The cwd passed as Ciel sent it. The rename retry for `auth.json`. The sign-in callback bound to `127.0.0.1`. The warm-slot and session locks.
4. Make the spike run on Windows: it reads `/proc` for memory and builds a Linux-shaped environment.

Done when:

- `dist/release/win32-x64/cielr.exe` is the tested build.
- The offline test suite and the spike pass on Ash's Windows PC. Only a session on that PC can run them, so write the task for that session, with Ciel's `docs/windows-test.md` as the pattern, and hand it to Ash.

## Final report to Ash

- Every budget with its measured number. The comparison with Ciel's native providers is the Ciel agent's, in `CIEL-PLAN.md` phase G.
- What was verified live and what was not.
- Each open item that came up, and what you did.
