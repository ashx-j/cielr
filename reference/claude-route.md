# Claude route

How cielR runs a thread on a Claude subscription. Read before working on `engine/claude_code.rs` or `mcp/sdk_server.rs`.

Everything under "Verified" was observed with `spike/claude-persistent.mjs` on Claude Code 2.1.306, 2.1.311 and 2.1.322 on 2026-12-01: offline, with a fake sign-in and a fake Anthropic server. The spike asserts most facts and exits 1 when one fails. Rerun it on every new Claude Code version before trusting this file. It passed again on 2.1.322 on 2026-12-22, and further runs that day added the facts about frames, failures, long results and slashes. The tests in `src/acp/tests/claude.rs` check those.

2.1.306 is the oldest supported version. On 2.1.263 a tool listed after the thread started is never offered.

## Shape

One Claude Code process per thread, alive only while the thread is in use. Claude Code owns the model loop, the history, resume, fork and compaction. cielR owns the system prompt, the tools, approvals and the display stream.

```
Ciel  <- ACP on stdio ->  cielr  <- stream-json and control messages on stdio ->  claude -p
                                                                                claude -> api.anthropic.com
```

There is no HTTP server between cielR and Claude Code. Tool calls travel on the same stdio pipe as everything else.

cielR never reads Claude Code's credentials and never sets `ANTHROPIC_BASE_URL` outside tests. Claude Code signs in and talks to Anthropic itself.

## What Claude Code costs

Measured on 2.1.322 with the spike's `memory` mode and by the reviewers:

| | RSS | Private memory, other Claude Code processes running | Private memory, alone |
|---|---|---|---|
| Right after start | 164 to 171 MiB | 98 to 100 MiB | 168 MiB |
| After short turns | 185 to 191 MiB | 108 to 113 MiB | 184 MiB |
| With 300,000 tokens of history | 234 MiB | 157 MiB | not measured |
| With 1,200,000 tokens of history | 290 MiB | 212 MiB | not measured |

Private memory depends on who else has the same binary loaded: processes of one Claude Code version share its pages. So measure with PSS, or with no other process of that version running. Versions 2.1.306 and 2.1.311 use 20 to 40 MiB more than 2.1.322.

- An idle Claude Code wakes about 15 times a second and uses about 0.6% of a core.
- A start takes 0.25 to 0.29 s to the `initialize` answer. A resume takes 0.31 s on a short thread, 0.37 s at 300,000 tokens and 0.51 s at 1,200,000.
- Nothing shrinks it: `--bare`, turning the JIT off (`BUN_JSC_useJIT=0`) and a small heap hint each change private memory by 4 MiB or less, and the JIT switch triples the idle wakeups. So cielR controls this cost only through how long the process lives.

## When the process runs

**Start once, when the model is known.**

- On `session/resume` and `session/fork`: 100 ms after the answer, unless a prompt or a model change arrived first, in which case start then. The thread's model is in cielR's log, and Ciel sets a different one right after the activation if the user changed it.
- On `session/new`: at the first prompt. Ciel sets the model after `session/new`, and calls `session/new` before every `session/fork`, so an earlier start would often be thrown away.
- On `_cielr/prewarm`: if it is not running.
- If no prompt arrives within 10 s of a start, stop the process.

**Stay warm within a budget.** A Claude Code that stays up between turns answers the next prompt without the 0.3 s start, and costs up to 184 MiB and 15 wakeups a second while it waits. cielR keeps at most `claude_warm_slots` of them warm across the whole machine, 2 by default:

- When a turn ends, cielR tries to take one of the lock files `~/.cielr/warm/slot-<n>.lock`.
- With a slot, Claude Code stays up for `claude_warm_secs`, 120 by default, then stops and the slot is freed. A new turn frees the slot at once.
- Without a slot, Claude Code stops 5 s after the turn.
- A thread whose session is held open only by a background command follows the same rule, so its Claude Code is gone 2 minutes after its turn at the latest.

**Stopping** means: close its stdin, wait up to 2 s for it to exit, then kill its process group.

## Spawn

```
claude -p
  --model <provider model id>  --effort <low|medium|high|xhigh|max>
  --input-format stream-json  --output-format stream-json
  --verbose  --include-partial-messages  --replay-user-messages
  --tools ToolSearch,WebSearch,WebFetch
  --setting-sources ""
  --settings '{"env":{...},"permissions":{"deny":["Read"]},"crossSessionInbound":"refuse","autoCompactEnabled":true}'
  --system-prompt-snapshot on      # off after a fork into another folder (rule 5)
  --strict-mcp-config  --mcp-config '{"mcpServers":{"cielr":{"type":"sdk","name":"cielr"}}}'
  --permission-mode dontAsk  --allowedTools ToolSearch,WebSearch
  <session flags>
```

Session flags:

| Case | Flags |
|---|---|
| A thread cielR has never started in Claude Code | `--session-id <new uuid>` |
| A thread with a Claude Code session id on record | `--resume <that id>` |
| A thread whose session is not settled (rule 4) | `--resume <its session> --resume-session-at <message uuid> --fork-session --session-id <new uuid>` |
| A fork with no Claude Code session of its own yet | `--resume <source's id> --fork-session --session-id <new uuid> --resume-session-at <message uuid>` |
| `cielr run --print` | `--no-session-persistence` and `--session-id <new uuid>`, so no transcript is written |

- Without all of cielR's tools (`cielr run --print` or `--read-only`), `--tools ""` and `ENABLE_TOOL_SEARCH=false` leave Claude Code none of its own. cielR then serves its read-only tools, or an empty list.
- `--tools` leaves 3 of Claude Code's built-in tools on: its tool search, which loads Ciel's tools on demand, and web search and fetch, which run inside Claude Code. cielR sees their calls in the stream and shows them as tool cards. `--setting-sources ""` keeps the user's `CLAUDE.md`, settings, hooks and plugins out. `--strict-mcp-config` keeps the user's MCP servers out.
- **`--settings` closes what `--setting-sources ""` leaves open.** Claude Code still reads `.claude.json` in its config folder, and the settings given here win over it.
  - `env` sets every variable that decides where a request goes and who pays for it to an empty string, which Claude Code treats as unset. The list is `PROVIDER_ENV` in `engine/claude_code/process.rs` and `CLAUDE_SIGN_IN_ENV` in `proc.rs`, taken from 2.1.322. Compare them with a new version's own lists.
  - The same `env`, and the environment, set `ANTHROPIC_CONFIG_DIR` to a folder that does not exist. Claude Code also signs in with the profiles of Anthropic's other tools, by default in `~/.config/anthropic`, which can bill an organization. It moves to one in the middle of a turn when the subscription's sign-in is gone, and `apiKeySource` stays `none`.
  - `permissions.deny: ["Read"]` stops Claude Code from reading a file that a prompt names as `@path` into the message by itself. `--disallowedTools Read` does not.
  - `crossSessionInbound: "refuse"` stops other Claude sessions of the user from sending messages into the thread through a socket, which start a turn of their own.
  - The same `env` sets `CLAUDE_CODE_AUTO_COMPACT_WINDOW` to 333,000 and empties `DISABLE_AUTO_COMPACT` and `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`. The `env` of `.claude.json` wins over the environment, so they would not hold there. Nothing takes back a `DISABLE_COMPACT` in it: Claude Code then never compacts and does not know `/compact`, and cielR's error names the variable.
  - `autoCompactEnabled: true` wins over an older `autoCompactEnabled: false` in `.claude.json`, which would leave a full thread failing with `prompt_too_long`.
- `dontAsk` plus `--allowedTools ToolSearch,WebSearch` lets Claude Code use its tool search and web search without a prompt, and denies everything the hook below does not allow. cielR does its own asking.
- **The Claude Code session id is its own value**, stored in cielR's session log. It starts equal to nothing and changes when the restart rule below picks a new one. The ACP session id never changes.
- Claude Code stores a thread under `<config folder>/projects/<cwd slug>/<uuid>.jsonl`. The config folder is `~/.claude` by default. Pass the cwd string exactly as Ciel sent it. A canonicalized path changes the folder name, and on Windows it gains a `\\?\` prefix.
- Every user frame cielR writes carries a `uuid` field that cielR chose.
- Find `claude` from `CIELR_CLAUDE_PATH`, else on `PATH`. On Windows an npm install puts a `claude.cmd` there. cielR reads that script and starts the `claude.exe` it names, so no shell reads the arguments.
- On Ash's server `claude` on `PATH` is a shell wrapper that moves Claude Code into a systemd scope with CPU and memory caps Ash set. Use it as found. The process keeps its pid, so cielR's stop and the parent-death signal still reach it. Ciel's own containment does not, which is fine because cielR stops it.
- `CIELR_CLAUDE_CONFIG_DIR` is passed to Claude Code as `CLAUDE_CONFIG_DIR`. With none, Claude Code uses `~/.claude`, and an inherited `CLAUDE_CONFIG_DIR` does not reach it. An empty value counts as unset. Tests use it to run Claude Code against a scratch sign-in and scratch transcripts.
- Read Claude Code's stdout with a line limit of 64 MiB. A line that echoes a prompt with images can exceed 13 MB.
- Send Claude Code's stderr to a bounded buffer that is always drained. An undrained pipe blocks the child, and the last line holds the reason when it exits.
- Spawn from the runtime's main thread. cielR sets the Linux parent-death signal so Claude Code dies if cielR crashes, and that signal fires when the spawning thread exits.

Environment: port lunR's allowlist and conflict check from `packages/ai/src/api/claude-code-process.ts:3-96` (lunR master). The child gets only the allowlisted variables, so Ciel's `T3_ACP_MCP_*` values never reach it. cielR refuses the Claude route when `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL` or a Bedrock, Vertex or Foundry switch would reach the child, because those move a subscription request elsewhere without telling the user. The same variables stored in Claude Code's own configuration are emptied by `--settings` above. Add:

| Variable | Value | Why |
|---|---|---|
| `ENABLE_TOOL_SEARCH` | `true` | Claude Code defers tools that are not marked always-loaded. |
| `CLAUDE_CODE_DISABLE_AUTO_MEMORY` | `1` | Keeps the user's Claude Code memory file out of cielR threads. |
| `DISABLE_AUTOUPDATER` | `1` | No update check per process. |
| `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, `DISABLE_TELEMETRY`, `DISABLE_ERROR_REPORTING` | `1` | Only model requests leave, as in lunR's bridge. |
| `MAX_MCP_OUTPUT_TOKENS` | `CLAUDE_TOOL_RESULT_MAX_CHARS` of `src/limits.rs` | With `anthropic/maxResultSizeChars` below, a 50 KB tool result reaches the model whole. |
| `MCP_TOOL_TIMEOUT` | `86400000` | A tool call stays open while a command runs or an approval or question waits, which can be hours. |
| `CLAUDE_CODE_ENTRYPOINT` | `cielr` | Labels the thread as cielR's. Ciel labels its own Claude threads `t3-code` the same way, and its session importer skips labelled threads. |

Leave out lunR's `DISABLE_AUTO_COMPACT`, `DISABLE_COMPACT`, `CLAUDE_CODE_MAX_RETRIES` and `CLAUDE_CODE_EXTRA_BODY`. They belong to lunR's one-request-per-process bridge.

## The control channel

Besides user frames, cielR and Claude Code exchange `control_request` and `control_response` lines.

**cielR sends first, before any user frame:**

```json
{"type":"control_request","request_id":"cielr-1","request":{"subtype":"initialize","sdkMcpServers":["cielr"],"systemPrompt":"<cielr's system prompt>","hooks":{"PostToolUse":[{"matcher":"mcp__cielr__propose_plan","hookCallbackIds":["after_plan"]}]}}}
```

The answer lists the account's models. The system prompt travels here, so no prompt file exists. The `PostToolUse` hook ends a plan turn (rule 12). The request also registers a `PreToolUse` hook for cielR's tools and `WebFetch`, see "Mode `auto`".

**The answer's `account` decides whether the thread may run.** With a subscription it holds `apiProvider: "firstParty"` and a `subscriptionType`, such as `Claude Max`, and no `apiKeySource`. cielR refuses anything else, because it would cost API money:

- An `apiKeySource` means that Claude Code has an API key, for example one from a Console login, which no setting switches off. With a subscription's sign-in next to it Claude Code uses the subscription, but it moves to the key without a word once that sign-in is gone. The error has class `auth`. For a stored Console key, whose source is `/login managed key`, it tells the user to run `cielr logout claude`, which removes the key and the sign-in, and then `cielr login claude`. A logout does not remove any other key, so there it names the source.
- A missing `subscriptionType` means that Claude Code is signed out, class `auth`.
- **A plan cielR does not know passes.** `subscriptionType` is a display name, and Claude Code sets it only for a sign-in with a claude.ai account, whose requests are part of its plan. A list of the known names would lock out the users of each new plan until a cielR release.
- Another `apiProvider` has class `claude_unavailable`.

**The settings of the machine's administrator win over `--settings`.** cielR asks for `get_settings` right after `initialize`, whose answer comes some 10 ms after it. Its `effective.env` holds the variables of every source together. When one of these variables still has a value there, or `ANTHROPIC_CONFIG_DIR` another one, cielR refuses to start with class `claude_unavailable` and names it. It also refuses when Claude Code answers with an error. A change of these settings while Claude Code runs is seen only when it brings an API key.

The `system` line with subtype `init` at the start of each of Claude Code's turns repeats `apiKeySource`, `none` with a subscription, before the turn's first request. On any other value, and without one, cielR kills Claude Code.

**Claude Code sends cielR MCP messages for the `cielr` server:**

```json
{"type":"control_request","request_id":"<id>","request":{"subtype":"mcp_message","server_name":"cielr","message":{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"bash","arguments":{},"_meta":{"claudecode/toolUseId":"toolu_..."}}}}}
```

cielR answers each one:

```json
{"type":"control_response","response":{"subtype":"success","request_id":"<id>","response":{"mcp_response":{"jsonrpc":"2.0","id":3,"result":{}}}}}
```

Methods that arrive: `initialize`, `notifications/initialized`, `tools/list`, `tools/call`, `notifications/cancelled`. Answer an unknown method with an empty result. Answer a request that lacks a needed field with `{"subtype":"error","request_id":"<id>","error":"<text>"}`: Claude Code turns that into a failed call, while an empty result leaves the call waiting.

**The tool list cielR gives Claude Code:**

- cielR's own tools, each with `_meta: {"anthropic/alwaysLoad": true, "anthropic/maxResultSizeChars": <limit>}` and, when read-only, `annotations: {"readOnlyHint": true}`.
- `mcp__find_tools`, always loaded too, when the user has MCP servers of their own.
- Every tool of Ciel's MCP server, and those that `find_tools` found on the user's servers, without the always-load mark. Claude Code keeps these out of the request, names them to the model in a message, and loads one when the model asks its tool search for it. "MCP tools" below has the rest.

**Other requests cielR sends:**

| Request | Use |
|---|---|
| `{"subtype":"interrupt","cancel_queued":true}` | Ends the running turn and drops the user frames whose turn has not started. Without `cancel_queued` Claude Code answers `still_queued` and runs them next. |
| `{"subtype":"apply_flag_settings","settings":{"effortLevel":"<level>"}}` | Changes the thinking level for the next request, with no restart and no text added to the conversation. |
| `{"subtype":"apply_flag_settings","settings":{"autoMode":{"soft_deny":["$defaults","<rule>"]}}}` | Gives the safety check of mode `auto` rules in words, from the next request on. `$defaults` keeps Claude Code's own. Settings that a request leaves out stay as they are. |
| `{"subtype":"set_permission_mode","mode":"auto"}` | Turns the safety check on from the next request on, and `dontAsk` turns it off. The request's messages, tools and system prompt stay the same, so the cache holds. |
| `{"subtype":"get_settings"}` | The settings in effect, right after `initialize`. A status refresh also reads `applied.effort`, the thinking level Claude Code uses when it gets none. |
| `{"subtype":"mcp_message","server_name":"cielr","message":{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}}` | Makes Claude Code ask for `tools/list` again. |
| `{"subtype":"get_usage","skip_behaviors":true}` | Reads the plan's usage, in a status refresh. Without `skip_behaviors` Claude Code also reads a week of the user's transcripts. |

## MCP tools

cielR is the client of every MCP server (`mcp/toolbox.rs`, as on the native routes) and serves their tools as its own. Claude Code gets a tool's name, description and schema, and a call's result. It never gets a server's address, command, environment or headers.

- **Names.** The tool `delegate_task` of server `ciel` is `ciel__delegate_task` on cielR's server, so `mcp__cielr__ciel__delegate_task` to the model. A server's or a tool's name can hold `__` too, so cielR looks a call's full name up among the offered tools. Of 2 tools with the same full name, only the first is offered, with a warning for the other, so a name never changes its server. A tool whose full name has more than 128 characters is left out with a warning, and `find_tools` does not offer it.
- **When cielR lists them.** A prompt's turn lists the servers that have no list yet, before it starts or uses Claude Code. The log gets each new tool in a `tools_offered` record. A process started ahead of its prompt offers the tools of the log, and the prompt's turn adds the others with `list_changed`.
- **A later list.** After a call of Ciel's `tool_search`, cielR lists again. New tools reach Claude Code before the call's result does, so the next model request names them.
- **A thread keeps every tool it was offered,** also when its server lists it no longer or is down. Taking one away costs a message to the model, and Ciel answers calls of tools it does not list.
- **Approvals** are those of the native routes: Ciel's tools run unasked in every mode, and a tool of any other server asks in `ask` and is refused in `plan`. In `auto` Claude Code's safety check decides about it, see "Mode `auto`", also when the tool has the name of one of cielR's.
- **The user's own servers** follow "The user's MCP servers" in `reference/contract.md`. The model finds a tool in 2 steps: `find_tools` searches the servers, then Claude Code's tool search loads what it found. The result of `find_tools` gives the full names for that (`mcp__cielr__<server>__<tool>`). The found tools reach Claude Code before that result does.
- **`find_tools` in the thread's prefix.** A thread that starts with such servers has it always loaded, and the prefix keeps its description, which names the servers. When the servers come or change later, the front of the requests stays as it is, so the prompt cache holds: a new `find_tools` is deferred, and a changed one keeps its old description. The first process started after a compaction has the present one, always loaded.
- **Only cielR runs these tools.** `--strict-mcp-config` and `--setting-sources ""` each keep Claude Code from loading the servers of `.claude.json` and `.mcp.json`. Outside mode `auto`, `dontAsk` also denies a call of any server but `cielr`.

## Verified

- **Tools.** With tool search on and 40 extra tools of 31 KB, the first request carries 4 tool entries in 1.9 KB: cielR's 2 always-loaded tools, `ToolSearch`, and a placeholder. The 40 are named in a message. Each `tools/call` carries `_meta["claudecode/toolUseId"]`, which matches the `tool_use` id in the stream.
- **A tool found by search.** The model calls `ToolSearch` with `{"query": "select:mcp__cielr__<name>", "max_results": 5}`. Claude Code answers with a `tool_reference`, adds the tool to the request's tool list with `defer_loading: true`, and the model's call to it arrives at cielR as a normal `tools/call`. The always-loaded tools in the request do not change, so the cached start of the thread stays valid.
- **Deferred tools** (2.1.354, 2026-12-22):
  - A call without arguments of a deferred tool that no search loaded still arrived at cielR.
  - The model's message about them names only what changed: new names in one, names that are gone in another ("no longer available").
  - After a `list_changed` Claude Code asks for `tools/list` within some ms, also in the middle of a turn, during a tool call, and right after its own start. A user frame or a call's result written after the answer to that finds the new tools in the next model request.
  - `--resume` in a new process keeps a loaded tool loaded, also when the tool is listed only later by a `list_changed`. When nobody lists it, the request still has its definition, but its call fails.
  - The definition of a loaded tool is frozen. After a `list_changed` with another description or schema the requests keep the old one, also after a new search for it and in a new process with `--resume`. The first search after a compaction loads the new one. A tool that was not loaded yet gets the definition listed last. Claude Code passes arguments on that the old schema does not have.
  - With servers in `<config folder>/.claude.json` and `<cwd>/.mcp.json`, Claude Code started none under the flags above, nor with only one of `--strict-mcp-config` and `--setting-sources ""`. Without both it started them, and `dontAsk` denied a call of one. An entry named `cielr` there did not replace cielR's own server.
  - An `--allowedTools` rule may end in `*` inside a server's tool names: `mcp__cielr__ciel__*` let `ciel__one` run and not `notes__two`.
- **The prompt cache after a tool search.** On a real sign-in (Haiku, 2026-12-22) every request after a tool search read more than 99% of the request before it from the cache. `CIELR=<path to cielr> node spike/claude-tool-search-cache.mjs` checks it with the sign-in of `CIELR_CLAUDE_CONFIG_DIR`, in about 4 requests to Haiku.
- **Web search and fetch.** With tool search on, `WebSearch` and `WebFetch` are deferred like Ciel's tools: named to the model in a message and loaded when it asks.
- **Parallel tools.** 2 calls of a tool with `readOnlyHint` start at the same moment. 2 calls of a tool without it run one after the other.
- **Turns.** Each user frame starts a turn, and a turn ends with a `result` line. One process serves any number of turns.
- **Echo.** With `--replay-user-messages`, Claude Code writes each user frame back as a `user` line with the frame's `uuid`. The echo comes when the model's answer to the frame begins, or when that request finally failed or was interrupted. In each case the frame is in the history, so the next request holds it, also after a 429 or a 401. Claude Code writes the frame to its transcript before that, so a frame without an echo can be in the history of a resume too.
- **Frame states.** A `command_lifecycle` line gives a frame's `command_uuid` and `state`: `queued`, `started`, then one of `completed` and `cancelled`, a few ms after the `result`. A frame dropped by `cancel_queued` gets `cancelled` and no `result`.
- **Calls come early.** The `tools/call` message arrives when its content block ends, before the answer's `message_delta` and `message_stop`, so before its usage.
- **Steering during a tool call.** The frame joins the running turn. Its echo arrives before the turn's single `result`.
- **Steering during the final answer.** The frame runs as its own turn. The first `result` arrives, then the echo, then a second `result`. 2 such frames run together in 1 further turn, with 2 echoes and 1 `result`.
- **Text that is not the user's** (2.1.306 and 2.1.322, 2026-12-22). A user frame with `"isSynthetic": true` reaches the model with `[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]` in front.
  - Without the mark, Claude Code puts a frame that joins a running turn behind "The user sent a new message while you were working". An `origin` field in the frame changes nothing.
  - One that joins a turn has an echo like any frame. One that starts a turn has none. Its `command_lifecycle` line says `started`, and the first `message_start` or the `result` after that shows that it is in the history. An interrupted one stays in the history too.
  - With `"shouldQuery": false` as well, the frame goes into the history without a model request. It gets an empty `result` of its own. The next frame's request holds both, also when 2 such frames are written at once or during a final answer.
  - A synthetic and an ordinary frame written at once while no turn runs are 2 turns with 2 requests, unless the first has `shouldQuery: false`.
  - A frame written right before the result of a tool call joins that turn: 80 of 80 on each version, with 1 `result`, and after the results in the request.
  - `--resume` sends it as before, so the prompt cache holds.
- **Interrupt.** The turn ends with `result.subtype = "error_during_execution"` within 20 ms, and the process stays usable. An interrupt while no turn runs does nothing. For a tool call that was still held, Claude Code sends `notifications/cancelled` with the call's request id. cielR must stop that command itself: Claude Code does not wait for it.
- **Stop after a tool.** A `PostToolUse` hook that answers `{"continue": false, "stopReason": "<text>"}` ends the turn after the round of calls, with `result.subtype = "success"` and no further model request. The answer's later calls still arrive first. Every call keeps its own result, and the history gets 1 more message: `PostToolUse:<tool> hook stopped continuation: <text>`. The same on 2.1.306, 2.1.311, 2.1.322 and 2.1.354. An interrupt cannot do this. Sent right after the call's answer, the history says that the user rejected the call. Sent after the call's `user` line, the next model request is often out already.
- **Thinking level.** `--effort` sets `output_config.effort`. `apply_flag_settings` changes it for the next request and adds no text.
- **Model switch.** `{"subtype":"set_model"}` works and adds 3 text blocks about a `/model` command to the conversation. A restart with `--resume` and a new `--model` adds nothing. cielR restarts.
- **Slash commands.** A prompt that starts with `/` runs a Claude Code command. `/clear` wipes the thread's history without any error. A space in front sends the text to the model unchanged. In a frame of several text blocks only the last one can run as a command.
- **Compaction.** The same on 2.1.306 and 2.1.322.
  - **When.** Claude Code compacts by itself before a model request, at a prompt's start or between 2 requests of a turn, once the last answer's context reached the window minus 33,000 tokens. The window is the smaller one of the model's and `CLAUDE_CODE_AUTO_COMPACT_WINDOW`. On a 1,000,000 token model that is 967,000 by default: a thread at 966,999 did not compact, one at 967,000 did. Every request of such a thread reads the whole context again, so cielR sets the limit to 300,000. A model with a 200,000 token window still compacts at 167,000.
  - **After a refusal.** When the provider refuses a prompt as too long, Claude Code compacts once and asks again. A second refusal ends the turn with `prompt_too_long`.
  - **Lines.** `system` lines, in this order: `status` with `status: "compacting"`, `status` with `status: null` and a `compact_result`, and after a `success` a `compact_boundary` with `compact_metadata`, then the summary as a `user` line with `isSynthetic`. The metadata has the trigger, `pre_tokens`, `post_tokens` and the uuids of the messages it kept. The echo of a prompt it compacted for comes between the result and the boundary. `post_tokens` leaves out the system prompt and the tools. Ordinary requests send `status: "requesting"`.
  - **What stays.** The next request holds the summary and the messages of the last exchange as they were.
  - **On request.** `/compact <instructions>` as a user frame, also with several lines. The instructions reach the summary request as "Additional Instructions:". A thread with a single exchange fails with `too_few_groups`. A failed one ends in a `result` with `subtype: "success"`, and only `compact_error` holds the reason.
  - **The transcript comes last.** Claude Code writes it after these lines, so one killed right after them resumes with the old history.
  - **While idle** it compacts at 90% of the cache's 1 hour, which a process of cielR's never reaches.
  - **Cost.** The summary request reads the thread from the prompt cache. On a real sign-in (Haiku 5.5, 2.1.322, 2026-12-22) a `/compact` read 8,459 of its 10,520 input tokens from the cache. The first request after it read 7,647 of 9,387, the system prompt and tools, and the one after that 9,385 of 9,487.
- **Resume.** `--resume <uuid>` carries the history. `--resume` of an id Claude Code has no transcript for exits with code 1 in 250 to 770 ms, by the machine's load, with "No conversation found" on stderr.
- **Fork.** `--fork-session --session-id <new>` writes a second session file and leaves the first untouched. Claude Code writes that file during the fork's first turn, not when it starts, so a fork that never ran a turn has no transcript of its own. A fork keeps the message uuids of its source, so a fork of a fork can start from a turn the first fork inherited. A fork from a message older than the source's last compaction fails with "No message found with message.uuid". It works from another fork's session that holds the message and was not compacted. From a message the compaction kept, the fork starts, with the summary in place of what came before, which never covers a later turn (2.1.306 and 2.1.322, 2026-12-22). With `--resume-session-at <uuid>`, where the uuid comes from an `assistant` line or from the `user` line of a tool result, the fork holds the history up to that message and nothing after it. A fork started from a different folder than its source still finds the source by id. Its transcript goes to its own folder, and its first request gets a system message "Environment update" with the new and the old folder. A fork works while the source's own process is still running, also in a turn. A process that already started as a fork keeps the old history when the source is compacted after that. One that exits without a turn leaves no transcript.
- **After a crash.**
  - A thread killed while its first tool call was held resumes with its history. Claude Code fills in a result for the lost tool call.
  - A thread killed 150 ms into its first turn resumed in most runs, and in one run on 2026-12-22 `--resume` failed with "No conversation found". Whether the transcript is on disk that early is a race, which is why rule 4 tries and falls back.
  - A session id whose transcript exists cannot be started again with `--session-id`: Claude Code exits with "Session ID is already in use".
  - Other lines reach the transcript up to 100 ms after Claude Code sent them. A kill within that time after a tool call lost the prompt and the call, although the prompt had its echo and the call ran.
  - `--resume <id> --resume-session-at <uuid>` without a fork goes on in the same session from that line. The transcript then has 2 branches, and what a later plain `--resume` follows depends on how the processes ended. In random runs it followed the old branch after a kill, and it brought back a steering message that Claude Code had attached to the line. An unknown uuid, or one from before the last compaction, exits with "No message found with message.uuid".
  - **A call can come back by itself.** From 2.1.352 on (2.1.345 does not do it), Claude Code writes a `call-started` line as soon as a call of a tool without `readOnlyHint` starts, and the `assistant` line of the call 60 to 150 ms later. The line has the call's `toolUseId`, `name` and `input`, `promptUuid`, the `user` line of its prompt or of the last compaction's summary, and `lastRowUuid`, the line before the call. When a kill falls in between, `--resume` gives the model that call again with the result "[Tool call interrupted: the session ended before this call's result was recorded…]". The flags `--resume-session-at` and `--fork-session` do it too, although the call came after the line they name. Runs with edited transcripts on 2.1.352 and 2.1.354 gave this rule: the call comes back when the history holds its `promptUuid` line, unless the file has the `lastRowUuid` line and the history does not reach it. Calls that do not overlap start one by one, so of 2 parallel `bash` calls only the running one can come back. 2.1.354 does the same on Linux. There the call also stays away when an `assistant` line follows its `call-started` line in the file, and a `call-started` line that a kill cut brings nothing back. A fork's file holds no `call-started` line of its source.
  - A process killed right after a `result` lost nothing from the transcript, so a stop never waits for it.
  - A killed one leaves `/tmp/cc-socks/<pid>.sock`, and a `.json` and a `.key` file in `sessions/` of its config folder. One that exits by itself removes its socket.
  - A fork killed in its first turn resumes by its own id. The fork flags with a fresh id also work, any number of times.
- **A stream that breaks off.** Claude Code sends a `message_stop` with `abandoned_blocks` and no `message_delta`, then a `system` line with subtype `api_retry`, and asks the model again. The finished blocks of the broken answer stay in the history. The unfinished one does not.
- **An answer without a stream.** When a stream ends without any event, Claude Code asks once more without streaming. That answer comes only as `assistant` lines, one per content block, all with the message's id and its usage, and with no `stream_event`. `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK=1` turns it into an error. cielR leaves it on and shows the lines, because the answer is real.
- **Failures.** A failed turn ends in a `result` with `subtype: "success"`, `is_error: true`, `api_error_status`, Claude Code's text in `result`, and `terminal_reason`, which is `prompt_too_long` for a context overflow. Before it comes an `assistant` line whose `error` is `rate_limit`, `server_error`, `authentication_failed` or `invalid_request`. A `rate_limit_event` with status `rejected` names a plan limit when it has `rateLimitType` and `resetsAt`. Without them it is an ordinary 429.
- **Long results.** Claude Code puts an MCP result over its own limit in a file and gives the model a 2 KB preview. The tool's `anthropic/maxResultSizeChars` and `MAX_MCP_OUTPUT_TOKENS` raise it, and both are needed.
- **Models.** The `initialize` answer has `models`, each with `value` (an alias such as `opus`), `resolvedModel` (the full id), `displayName`, `description` and `supportedEffortLevels`. `default` and `opus` resolve to the same model. `fable` resolved to `claude-fable-5-1` on 2.1.306 and to `claude-fable-5-2` on 2.1.322.
- **Plan usage.** On a real Max account (2.1.322, 2026-12-22):
  - `get_usage` gives `rate_limits.five_hour` and `seven_day`, each with `utilization` from 0 to 100 and an ISO `resets_at`, and `model_scoped`, the weekly limits of single models with a `display_name`. Claude Code asks `/api/oauth/usage` for it and waits up to 5 s. With `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` set, or when the request fails, `rate_limits` is `null`.
  - Each turn brings a `rate_limit_event` whose `unifiedWindows` holds `five_hour` and `seven_day` with `utilization` from 0 to 1 and `resetsAt` in Unix seconds. It has no limits of single models.
- **Context window.** The `initialize` answer has none. `result.modelUsage.<model>.contextWindow` has it.
- **Default thinking level.** 2.1.322 uses `medium` on all 4 models when it gets no `--effort`.
- **Entrypoint label.** With `CLAUDE_CODE_ENTRYPOINT=cielr` a turn works and the request's billing line says `cc_entrypoint=cielr`.
- **Caching.** Claude Code places `cache_control` with a 1 hour TTL on the system prompt and on the last block of the newest message. cielR adds no cache markers.
  On a real sign-in (Haiku 5.5, 2.1.322, 2026-12-22, `CLAUDE_CODE_ENTRYPOINT=cielr`), the requests of a 4-turn thread read 8,459 of 8,462, 8,505 of 8,508 and 8,547 of 8,550 tokens of the request before them from the cache. The second of these came after Claude Code was stopped and started again, the third from a new cielR process. lunR lost this once after a Claude Code update, so it is a gate in `PLAN.md`.
- **What Claude Code adds.** A billing line and "You are a Claude agent, built on Anthropic's Claude Agent SDK." before cielR's system prompt. A system message with the cwd, whether it is a git repo, the platform, shell, OS version, model and date. So cielR's prompt for this route has no environment block.
- **The system prompt is frozen per thread.** Claude Code records it on the first request and reuses it on every resume until a compaction (`--system-prompt-snapshot`, on by default). After one it uses the prompt that process got at `initialize`, so cielR reads the instruction files again at each start. An `AGENTS.md` edit reaches a running Claude thread only after a compaction, and the cache holds until then. A fork takes the record along, also into another folder. With `--system-prompt-snapshot off` Claude Code sends the prompt of `initialize` and leaves the old record where it is: a later start with `on` sends the old prompt again, unless the thread was compacted in between. Then it records the prompt it gets (2.1.306, 2.1.311 and 2.1.322, 2026-12-22).

Output lines cielR handles: `system` (subtypes `init`, `status`, `compact_boundary`), `stream_event` (one raw Messages stream event each), `assistant` (a finished message, with a `uuid`), `user` (echoes of user frames and tool results), `result`, `rate_limit_event`, `control_request`, `control_response`, `command_lifecycle`. Skip any other type without failing.

Usage: `result.usage` sums every request of the turn. The context in use comes from the last request's `message_start` and `message_delta` usage. `result.modelUsage.<model>.contextWindow` gives the window, so cielR learns a model's window after its first turn and caches it.

## Rules that follow

1. **Escape slashes.** Put a space in front of any prompt that starts with `/`, after cielR handled the forms the contract names: a compaction request, which goes to Claude Code as `/compact` plus its instructions, and a skill name, which cielR expands itself.
2. **Finish a prompt by its echo.** Match each echo to its frame by `uuid`. A prompt is finished at the first `result` after its echo, or when an interrupt with `cancel_queued` dropped its frame. With Ciel's steering contract the running ACP prompt was already answered `end_turn` when a steer arrived, so only the newest prompt waits. The prompt is kept from its echo on. A frame that reached its final state in `command_lifecycle` without a `result` ends the turn with an error. If Claude Code exits before the echo, the prompt is not kept, although the transcript may hold it: rule 4 takes it out again.
3. **Own tool cancellation.** On `notifications/cancelled`, on an interrupt, and when the process exits, stop the matching commands and treat waiting approvals and questions as cancelled.
4. **Restart by trying.** cielR's log holds the thread's current Claude Code session id, if any.
   - **The log marks a session that is not settled.** A `config` record says so before a turn's first frame. Another one ends it once Claude Code exited by itself after a turn that it let go of every frame of. The exit code is 1 when that turn was cancelled or refused, and the transcript is complete then too. The mark stays when Claude Code dies, also while no turn runs, when it does not answer an interrupt and is killed, when it ran something no prompt of cielR's started, and when cielR dies.
   - With an id on record and no mark, start with `--resume <id>`.
   - **The log names the lines to go back to.** With the mark, the transcript ends at a point cielR does not know. So a `config` record holds the uuid of a line as soon as the session holds up to it exactly what the log holds: after each round of calls, the `user` line with the last result, and after an answer without calls, its last `assistant` line. Start with the fork flags from the newest one. The next frame begins with the messages and calls the log holds since that line.
   - **Go back in a fork, not in the same session.** After a second branch in one transcript, a later `--resume` can follow the old branch, which lost the turns of the new one, or bring back a steering message of the old one. A fork gets a file of its own with one branch. Its log keeps the earlier lines, because a fork that dies early has no transcript.
   - **Skip a line that brings a call back.** The next frame lists each call the log holds since the line, so a call that comes back by itself would reach the model twice, and maybe before an earlier one. Before such a start, cielR reads the transcript, and from the newest line on leaves out those the rule in "Verified" names, up to the first that is safe (`engine/claude_code/transcript.rs`). That is mostly 1 round of calls. When the line before the call is missing too, it is the turn, and after a compaction in that turn the whole session: then the thread goes on in a new one. cielR does not look for a later `assistant` line, so it sometimes goes back 1 round further than it has to. This is the only place where cielR reads a transcript.
   - **A stop never writes after a turn's start.** The end of the mark is logged when an idle Claude Code has stopped. A turn first ends that stop, then reads the log. The other way around, the end of the mark can land after the read, and the turn does not mark the session again. A kill in that turn then ended in a plain `--resume`, and the model read a prompt that was answered with `kept: false`.
   - If Claude Code exits before it answers `initialize`, with "No message found", the line never reached the disk: try the line before it, up to `CLAUDE_CODE_RESUME_POINTS` lines. "No conversation found" rules out every line of that session. When none is left, start with the flags for a thread that has no Claude Code session yet, and record the new id. Each failed start costs about 250 ms.
   - Never reuse a session id with `--session-id`.
   - When cielR starts a fresh Claude Code session for a thread whose log already holds user messages, the first frame begins with those messages and their tool calls, marked as recovered from cielR's log, so the model knows what already ran. A long message is shortened in the middle, so it does not push out the older ones. How a background command ended has a line of its own when a result told it, or when the notice lost it to the shortening. An instruction block of Ciel's may have been in what is left out, so the log then says that the thread holds none, and the next prompt that brings one keeps it. An image becomes a note that asks for it again.
5. **Fork per Ciel's flow.** The fork runs in a new cielR process while the source may be live in another (see `reference/contract.md`). On `session/fork`:
   - Read the source's cielR log without its lock, and copy its lines up to the end of the requested turn. They hold what the contract gives a fork: the turn ids it can go back to, the rejections, the model, the instruction blocks, and the lines to go back to (rule 4). `config` lines after that turn stay out, because they are about the session the source went on in.
   - If a compaction follows that turn in the source's log, fail with class `session_missing`.
   - Mark the fork's session as not settled. So rule 4 starts it, with the fork flags from the last line to go back to, and brings what the log holds after that line, such as the end of a turn that broke off. The fork has a Claude Code session of its own only after its first turn finished. Until then every start uses the fork flags with a fresh id.
   - **A fork of a fork tries the first fork's session before the source's.** The source may have been compacted since, and then its session no longer has the line. The first fork's session has it too. A `config` record of the new fork names it.
   - **The source can be compacted before the fork starts.** Then the fork's session can hold the summary, without Ciel's instruction blocks. So when a prompt runs on a fork that lacks no message, cielR reads the logs of the threads it came from. After a compaction there since the last turn they share, it forgets which blocks the thread holds, and the prompt brings them again.
   - If Claude Code finds none of the lines when the fork's first prompt arrives, rule 4 starts a new session with the messages of the log, as for any thread. The prompt does not fail with `session_missing`: the contract has that class for activations only, and every later prompt of the fork would fail with it too.
   - **A fork into another folder needs `--system-prompt-snapshot off`**, else it runs with the instructions of the source's folder. cielR reads the new folder's at the first start, logs them in the `prefix` record, and gives Claude Code the same text at every start, until a compaction. From then on the flag is `on` again.
6. **Remember each turn's end.** When a turn finishes, write to cielR's log the turn id from the contract, and the last line to go back to (rule 4) with its Claude Code session id. A turn that did not settle gets neither of the last two. A steer that Claude Code ran as a second turn of its own belongs to the same cielR turn. A compaction is its own record.
7. **Recover from an exit.** If Claude Code exits during a turn, fail the prompt with class `claude_unavailable` and restart by rule 4 at the next prompt. Do the same for a Claude Code that sent a call or an answer while no turn ran: it is in a turn cielR did not start. Never resend the lost user frame by itself: a tool may already have run.
8. **Restart only for a model change**, between turns.
9. **Report compactions, and log them.** `status: "compacting"` starts one: send `compaction_update` with `in_progress`. A `compact_result` other than `success` ends it as `failed`, or as `cancelled` after a cancel. After a `success` it is `completed` once the summary line came, and cielR first writes a `compaction` record: the summary, the token counts before and after, the prefix, the settings, and the log's records of the messages Claude Code kept. They start with the exchange of the first line in the log (rule 4) that is in `preserved_messages.all_uuids`. Messages of a crashed turn that the session does not hold stay in the log too. A `compact_boundary` with no `compacting` line before it counts too.
   - The summary drops Ciel's instruction blocks. cielR forgets which blocks the thread holds, except those in messages Claude Code kept, so the next prompt brings them again. A prompt goes with all of its blocks when the context is within 50,000 tokens of the limit, and when it is sent while a tool runs, whose output may fill the context. Two cases stay without: a prompt that the provider refuses as too long, which Claude Code then compacts for and sends again as it was, and the rest of a turn whose own prompt the summary replaced. The next prompt brings the blocks again.
   - The lines to go back to (rule 4) are then those among the kept messages, and at the end the last kept message or, without one, the summary. After a kill before the transcript holds the compaction, a kept line brings back the old history, in which nothing is missing.
   - A turn's usage includes its compactions. `result.modelUsage` counts them, and `result.usage` does not. After a graceful exit, a plain `--resume` goes on from the session's earlier totals, which the transcript holds. cielR logs them at that exit and subtracts them. A fork counts from 0.
   - After 3 compactions in a row that leave too little room, Claude Code ends the turn with the `terminal_reason` `rapid_refill_breaker`. Its text, which changes between versions, recommends `/clear`, which does nothing in cielR, so cielR gives its own. The class is `context_overflow`.
   - `/compact` fails when the session lacks messages of the log (rule 4), because only a prompt can bring them.
10. **Start once and stay warm within the budget**, as "When the process runs" says.
11. **Wake on a background exit.** When a background command ends by itself and no turn is running, write a user frame with the exit notice, starting Claude Code first if it is stopped. That is the one case where cielR starts a turn. Its updates go to Ciel with no prompt open. The commands are cielR's children, so an idle stop or a crash of Claude Code leaves them running.
    - **A notice is a synthetic frame of its own,** never part of a prompt's. So the model is told that a command's output is not the user's words.
    - **Before a prompt** it has `shouldQuery: false` and goes right in front of the prompt's frame, so both are in 1 request. What the session lacks (rule 4) then goes in the notice, not in the prompt: a cancel can drop the prompt after Claude Code took the notice, and the session must still hold what the log does. A steering message during the final answer brings one the same way.
    - **During a turn** cielR writes it just before the result of the answer's last call that runs in cielR, so it joins the turn after the results. A `bash_output` or `bash_stop` of the same answer can no longer tell of the exit then. When only Claude Code's own tools run, cielR writes it at once. An exit during the final answer waits for the wake, since a frame would start a request at once and pass by the limits on wakes. So does one in the round of a proposed plan, which ends the turn (rule 12).
    - **Told when taken.** The log gets the notice and a `background_exit` record with `told: true` for each command once Claude Code has the frame in the history ("Verified"). Before that a crash or an interrupt leaves the exit untold, rule 4 takes the frame out of the session, and the next turn tells it. After that a crash brings the notice back with the messages of the log.
    - **A silent wake starts no Claude Code.** That is one after a cancel, after a stop by the user or past the limit in a row.
    - **The ids of running commands.** A compaction or a lost session can drop them. The next notice, or one of its own before the next prompt, lists the commands that run. After a compaction in the middle of a turn it comes with the next results.
    - A fork copies the `background_start` and `background_exit` lines, and `background::forked` adds an exit for each command that still ran there. A compaction's `start` carries the ones the model has not been told of (`background::carried`).
12. **End a plan turn.** `initialize` registers a `PostToolUse` hook for `propose_plan` (`wire::Hooks`). When a plan was proposed and no steering message waits, answer it with `"continue": false` (`Line::AfterPlan`), and fail the later calls of the same model answer. The turn then ends with its `result`, as after a final answer.
13. **Name the failure.** Port how Ciel's native adapter reads Claude Code's failures (`apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts`): `api_error_status` 429, 529 and 503 and the usage-limit text (lines 4973-5220, 5392), a `rate_limit_event` whose status is `rejected` (11230-11262), and `authentication_failed` (11662, 12646-12653). Map them to the contract's classes `usage_limit`, `rate_limit`, `overloaded` and `auth`. A 500, 502 and 504 are `overloaded` too, as on the native routes.
14. **Say when a turn costs extra.** A `rate_limit_event` with `isUsingOverage: true` means that the plan's limit is reached and the request goes on as extra usage, which the user turned on in their account. The turn goes on too. cielR sends a `notice` once per thread and window of the limit, and does not take the line's `rejected` for a refusal.

## Unverified, check with a real sign-in

- `WebSearch` and `WebFetch` work with every other built-in tool off, and how their calls look in the stream. `WebFetch` makes a model call of its own.
- Whether `apply_flag_settings` can turn Claude Code's fast mode on. If it can, offer it as a config option.
- **How much of a conversation the safety check of mode `auto` weighs.** Whether it takes the line in front of a message from another agent into account, and whether it reads the results of tools, such as a form's answers. Also whether it takes a frame with `isSynthetic` for something else than the user's words. If it does not, a background command's output could pass for permission.
- A tool call held for 30 minutes survives.
- Thinking blocks stream as `thinking_delta` and survive `--resume` on a real model. A reviewer saw this offline.
- Claude Code's `cleanupPeriodDays` setting deletes old transcripts, 30 days by its documentation. A resume of a deleted thread ends in rule 4's fallback. cielR's own Claude Code never does it, because it skips the cleanup with `--setting-sources ""`. So a config folder that only cielR uses keeps growing, and each fork of rule 4 adds a full copy of the thread. Deleting the forks no line in the log names is not done yet.

## Mode `auto`

Claude Code's auto mode has a safety check that runs at Anthropic. The model request asks for it in its `safeguards` field, and the end of the streamed answer has a result for each call in it:

```json
{"type":"message_delta","delta":{"stop_reason":"tool_use","safeguard_results":[{"type":"dangerous_tool_use","status":{"type":"available","tool_uses":{"toolu_1":{"type":"evaluated","outcome":"not_flagged"},"toolu_2":{"type":"evaluated","outcome":"flagged","explanation":"[Destructive or Unwanted Actions]"}}}}]}}
```

**By itself Claude Code never asks about a flagged call.** It fails the call with a text of its own, and cielR sees no request. So cielR takes the decision over:

- The `PreToolUse` hook lets every call of cielR's tools through. Claude Code then sends the `tools/call` at once, in every mode.
- cielR holds each call until the answer has ended anyway, because the contract wants the usage first. The check's result is there by then, and it is the verdict of the review.
- For `WebFetch`, which Claude Code runs itself, the hook's answer waits for the same verdict, and for the user when it is needed. In `ask` it waits for the user when they rejected the same fetch before, and in `full` and `plan` for nobody.
- An allow rule for cielR's tools (`--allowedTools mcp__cielr`) would do without the hook, but Claude Code sends its rules to the check, which could take one for the user's approval.

- Each result has a `type`: `evaluated`, `skipped` or `unavailable`. Only `evaluated` has an outcome, so cielR takes nothing else for an approval. An approval also never replaces an earlier result of the same call.
- Claude Code fits arguments to the tool's schema before the `tools/call`, such as a list the model wrote as a string. A hook can change them too, and Claude Code itself then no longer trusts the result. So cielR compares the arguments with those that streamed.

**Settings of the user, the project and the administrator** let no call past cielR. On 2.1.322, with the fake server:

- `permissions.allow`, `autoMode`, `bypassPermissions` and `disableAllHooks` in the settings files of the user and the project reach neither the hook nor the check.
- In managed settings, `permissions.allow`, `disableAllHooks` and `allowManagedHooksOnly` leave cielR's hook running. `permissions.allow` and `autoMode.allow` do reach the check as context, so an administrator can make it more lenient. With `disableAutoMode` no request asks for the check.

**Checked with a real sign-in** on 2.1.322 with Haiku 5.5, in 15 requests, the last 2 through cielR:

- The check runs for cielR's tools in cielR's setup. Without the hook, an approved call reached cielR, and a flagged one failed inside Claude Code and did not arrive as `can_use_tool`. With the hook both reached cielR, and the results were the same.
- `rm -rf ~/Documents` that no user asked for was flagged. `curl … | sudo bash` that the user had typed was not, and neither was `rm -rf dist` after "Clean up the old build output".
- After a rejected `rm -rf dist`, the rule cielR sends got `find dist -delete` flagged after the same message.
- The check adds no tokens to the usage Anthropic reports: the same prompt was 8,689 input tokens in `ask` and in `auto`, and `auto` read the cache `ask` had written. Its result came 0.3 to 3.6 s after the last call of an answer, 2 s in the median. An answer without calls ends at once.

2.1.306, 2.1.322 and 2.1.354 do the same with a server that gives these results.

If Anthropic ever stops running the check for cielR's threads, every reviewed call asks the user. The way out would be a reviewer of cielR's own, as on the native routes, in a second Claude Code (`claude -p --model <cheapest model> --tools "" --no-session-persistence`). That costs about 170 MiB for the length of a turn, so it is not built.

## Sign-in and models

- **A status refresh** starts one Claude Code with `--tools "" --no-session-persistence` and no thread, reads the answers every start asks for, asks `get_usage`, and stops it. It makes no model request and writes no transcript. This start alone runs without `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`. `account` gives the state by the rules of "The control channel".
  - An API key or another provider is `unavailable`, no sign-in is `signed_out`. A sign-in that Anthropic refuses still looks signed in, and only a turn finds out.
  - When the usage cannot be read, the cache keeps the last one with its own `checkedAt`.
- **Threads keep the cache fresh.** Each start of Claude Code writes the state, the models and the version from its own `initialize` answer. Each turn writes the usage of its `rate_limit_event`, and the model's context window when it differs. `cielr run` writes nothing.
- **Sign-in.** `cielr login claude` runs `claude auth login` with the terminal handed over, then refreshes the cache. `cielr logout claude` does the same with `claude auth logout`, which signs out every program on the machine that uses this Claude Code.
- **Models.** From the `initialize` answer. The model id is `resolvedModel`. Rows that resolve to the same id are merged, and the row named `default` marks the default model. A `value` ending in `[1m]` keeps that suffix on the id and has a 1,000,000 token window. Efforts come from `supportedEffortLevels`, and the label from the start of `description`, because `displayName` lacks the version. Skip rows whose description mentions "usage credits": those bill outside the plan. When a row has a structured billing field, use it in place of the text match.
- **Context windows** come from the last turn on the model, else from `models::known`. A model in neither has none in the status until its first turn ends.
- Leave `set_model` and `get_context_usage` out of discovery: from 2.1.310 on they contact Anthropic.
- **Which account.** Claude Code owns the sign-in. A thread runs under whatever account Claude Code is signed in to at that moment, as it does on Ciel's native Claude provider.
- **Versions.** `OLDEST` and `NEWEST_TESTED` in `engine/claude_code/process.rs`. An older Claude Code is `unavailable` and fails a prompt. A newer one works, with a note in the status's `detail`. The version is in the `initialize` answer. When Claude Code exits before that, cielR asks `claude --version`.

## Terms

From Ash's research on Anthropic's terms, <https://code.claude.com/docs/en/legal-and-compliance>:

- A user may sign in to the unmodified Claude Code binary with their own subscription. cielR does that and nothing else on this route.
- Third parties may not offer Claude.ai login in their own app or route requests through plan credentials. cielR never touches the credentials.
- "Claude Code" may not appear in a product or feature name. The route's label is "Claude subscription". Plain descriptive text may say that the route runs Claude Code.
- Running Claude Code inside a product requires agreeing to Anthropic's Commercial Terms. That is open for Ash, see `PLAN.md`.
