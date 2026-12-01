# Contract between cielR and Ciel

The interface the two plans meet at. `PLAN.md` builds cielR's side. `CIEL-PLAN.md` builds Ciel's side. Read it before deciding how any command or ACP method behaves.

The harness agent owns this file and `reference/wire/`. When cielR has to differ from the contract, change the file in the same commit. The Ciel agent never edits it. It writes what it needs in `reference/ciel-requests.md`, which only the Ciel agent edits.

Facts about Ciel's adapter were read at Ciel commit `9553d19`. The ACP wire types are `agent-client-protocol-schema` 1.22.0, which Ciel mirrors in `packages/effect-acp/src/_generated/schema-v1.gen.ts`.

## Routes

A route is one way to reach a model. cielR has 4: `claude` (Claude subscription), `chatgpt` (ChatGPT subscription), `anthropic` (API key) and `openai` (API key).

**One cielR process serves one route**, named on its command line. Ciel shows each route as its own provider, next to its native Claude and Codex providers. A thread never changes route. When the user picks a model of another provider, Ciel hands the thread off, the same way it moves a thread from Claude to Codex today.

## Features

What a Ciel user gets on an cielR thread, and where the contract defines it.

| Feature | Section |
|---|---|
| Streaming text and thinking, tool cards, images in prompts, token use per turn | "A turn" |
| Approvals in every runtime mode, once or for the session, and Auto with an automatic reviewer | "Modes and permissions" |
| Steering, Stop, queued messages | "A turn" |
| Release after idle and resume without replay | "Sessions" |
| Fork from the head or from an earlier turn, rollback to a turn | "Sessions" |
| Compaction, by request and automatic | "A turn" |
| Questions to the user, up to 4 at once | "Questions" |
| Plan mode and a proposed plan, todo lists | "Plans and todos" |
| Background commands that wake the agent when they end | "Background commands" |
| Web search | "Tools" |
| Ciel's own tools: delegation, scheduled tasks, preview browser, PR linking | "Tools" |
| The user's own MCP servers | "Tools" |
| Skills and the user's own commands in the composer | "Commands" |
| Remaining plan usage | "Commands", status document |
| Titles, commit messages, PR descriptions, review guides | "Commands", `cielr run` |

Not offered, with the reason:

- **An OS sandbox.** cielR runs tools with the user's rights. Ciel says so where the user picks a mode.
- **Native goals.** Ciel routes them to 2 hard-coded drivers (`apps/server/src/orchestration-v2/Orchestrator.ts:1705-1716`), and cielR has no goal feature.
- **Idle compaction on return.** Only Ciel's Claude adapter has it, through a dialog of its own (`ClaudeAdapterV2.ts:13386`).
- **Native subagents.** cielR delegates through Ciel's `delegate_task`, so a subagent is a Ciel thread with its own cielR process.
- **Claude Code's hooks and plugins, and the sign-in flow of a provider-hosted MCP server.** cielR keeps Claude Code's own settings out.
- **Image generation.** OpenAI's plan route excludes it.
- **Waiting on or stopping one background command from Ciel's UI.** The ACP path has no call for either. The model has `bash_output` and `bash_stop`.

## How Ciel gets cielR

cielR is bundled with Ciel. The user installs nothing extra.

- cielR's repo produces `dist/release/`: one binary per platform and a `manifest.json` with the version, the wire version and each file's SHA-256 (`PLAN.md`, "Working rules").
- Ciel's repo pins one cielR release in a lock file, by version and by the hash of each platform's binary. Ciel's build copies those binaries into the server it packages and refuses a file whose hash differs.
- At run time Ciel starts the first of these that exists: the path in the provider's `binaryPath` setting, the path in `CIEL_CIELR_PATH`, the bundled binary for the machine's platform, and last `cielr` on `PATH`, which only a development checkout needs.
- Claude Code is not bundled. The Claude route uses the `claude` the user installed, as Ciel's native Claude provider does.

## Commands

Every command except `--version` and `login` takes `--route <id>`.

| Command | Behavior |
|---|---|
| `cielr --version` | Prints `cielr <version>` and exits 0. |
| `cielr acp --route <id>` | An ACP agent on stdio. One process per Ciel provider session. |
| `cielr status --json --route <id>` | Prints the status document from cielR's cache. It never starts a process and never calls the network. It answers within 50 ms. |
| `cielr status --json --route <id> --refresh` | Rebuilds the cache first. May start Claude Code and call the network, and may take seconds. Two refreshes at once do the work once. |
| `cielr skills --json --route <id> --cwd <dir>` | Lists the skills and commands a thread in that folder would have. Reads files only. |
| `cielr run --print --route <id> --model <id> [--effort <level>] [--read-only --cwd <dir>]` | Reads the prompt from stdin until it closes. No session and no MCP. Without `--read-only` it makes one model request with no tools. With it, the model may use the read-only tools in that folder. Prints only the final answer text on stdout and exits 0. On failure it prints one line on stderr and exits non-zero. For titles, commit messages and PR descriptions, whose prompts reach 92,000 characters, and for review guides, which need to read the checkout. |
| `cielr login <route>` | Interactive sign-in in a terminal. Not called by Ciel. |

**Who fills the cache.** `cielr login`, `--refresh`, and each `cielr acp` process on the Claude route, which learns the models when it starts Claude Code. Nothing else.

Status document:

```json
{
  "name": "cielr",
  "version": "0.1.0",
  "wireVersion": 1,
  "route": "claude",
  "label": "Claude subscription",
  "state": "ready",
  "detail": "",
  "checkedAt": "2026-12-01T12:00:00Z",
  "models": [
    {
      "id": "claude-sonnet-5-5",
      "label": "Claude Sonnet 5.5",
      "default": true,
      "contextWindow": 200000,
      "efforts": ["low", "medium", "high", "xhigh", "max"],
      "defaultEffort": "high",
      "images": true
    }
  ],
  "usageLimits": {
    "checkedAt": "2026-12-01T11:58:00Z",
    "windows": [
      { "id": "session", "kind": "session", "label": "5 hour limit", "usedPercent": 41, "resetsAt": "2026-12-01T15:00:00Z" }
    ],
    "manageUrl": "https://chatgpt.com/settings/usage"
  }
}
```

- `name` is always `cielr`. Ciel checks it, so a different program that happens to be found under that name is reported and not run as a harness.
- `wireVersion` is the number in `reference/wire/VERSION`. Ciel knows which one it was built against, and reports the provider as unavailable when the binary it found has another, which can only happen with an override or a development checkout.
- `state`:
  - `ready`.
  - `uninitialized`: no cache yet. Ciel calls `--refresh` once.
  - `signed_out`: the user must run `cielr login <route>`. `detail` says so. Ciel calls `--refresh` at most every 30 minutes in this state, because the user may have signed in with Claude Code's own command.
  - `unavailable`: for example Claude Code is missing or older than the oldest supported version, or the account is signed in without plan use. `detail` says which.
- A state other than `ready` lists the models of the last good cache, which may be empty. Ciel does not offer them for new threads.
- **Model ids are the provider's own full ids**, never an alias. On the Claude route that is Claude Code's `resolvedModel` (`claude-opus-5-5`, not `opus`), so a Claude Code update cannot change what a thread runs. On the ChatGPT route it is the `slug`. Exactly 1 model has `default: true`.
- A field cielR does not know is left out, never guessed. Ciel treats a missing `contextWindow` as unknown.
- `usageLimits` follows Ciel's `packages/contracts/src/providerUsageLimits.ts:46-53`. `windows` is empty when cielR knows none. `manageUrl` is set on the ChatGPT route.

`cielr skills` prints `{"skills": [{"name", "description", "path"}], "commands": [{"name", "description"}]}`. Commands are `compact` and the user's own command files.

## Environment

- Ciel sets `CIEL_THREAD_ID` and `T3_ACP_MCP_*` on the cielR process. cielR passes them to every command its `bash` tool runs, so a script can reach its own thread. That is Ciel's intent for an ACP agent's shell (`packages/provider-acp/src/server/adapter.ts:1146-1158`). cielR does not pass them to Claude Code or to a model provider, and removes provider keys and sign-in tokens from every child's environment.
- `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` supply the key for the 2 key routes.
- `CIELR_HOME` moves cielR's folder from `~/.cielr`. `acp`, `status`, `skills` and `run` of one provider instance must get the same value, and the same route.

## ACP: initialize

Ciel sends one `initialize` request that carries `protocolVersion: 2` together with the version 1 fields, and tells the generation from the shape of the answer (`packages/effect-acp/src/client.ts:693, 1101`). cielR answers in the version 1 shape with `protocolVersion: 1`, whatever version was asked for.

| Capability | Value | Effect in Ciel |
|---|---|---|
| `loadSession` | `false` | Ciel reactivates a released thread with `session/resume`. With `loadSession` it would call `session/load`, and cielR would replay the whole thread after every release. |
| `sessionCapabilities.resume`, `.fork`, `.close` | set | |
| `mcpCapabilities.http` | `true` | Ciel sends its HTTP MCP server. cielR advertises nothing else, because Ciel sends exactly 1 server list: ACP servers when `acp` is true, else HTTP servers, else a stdio bridge. |
| `promptCapabilities.image` | `true` | |
| `authMethods` | empty | Sign-in happens in a terminal. |

From `mcpServers`, cielR uses HTTP servers and ignores any other kind with a warning on stderr. That is narrower than the ACP specification asks of an agent, and it is all Ciel needs.

cielR sends `compaction_update` only when the client's capabilities include `session.compaction`, and asks questions only when they include `elicitation.form`. Ciel advertises both (`packages/provider-acp/src/server/AcpSessionRuntime.ts:1887-1900`, `adapter.ts:3059`).

Methods cielR implements: `initialize`, `session/new`, `session/resume`, `session/fork`, `session/close`, `session/prompt`, `session/cancel`, `session/set_config_option`. It does not implement `session/load`, `session/set_model` or `session/set_mode`.

## ACP: config options

`session/new`, `session/resume` and `session/fork` return `configOptions`. A new session starts in mode `ask`.

A change the client asked for with `session/set_config_option` is answered in the response only. cielR sends `config_option_update` only for a change it makes itself, such as a route's model list that changed.

| id | category | Choices | A change takes effect |
|---|---|---|---|
| `model` | `model` | The route's models, in the route's own order | At the next turn |
| `reasoningEffort` | `thought_level` | The efforts of the current model | At the next model request |
| `mode` | `mode` | `ask`, `auto`, `full`, `plan` | At the next tool call |

- Setting a value the option does not offer fails with JSON-RPC code `-32602`. Ciel treats that code on a model change as a clean refusal that keeps the session (`adapter.ts:355-356, 8396-8398`). Ciel checks the offered values itself first, so in practice this happens only for a custom model id the user configured, which Ciel passes through unchecked (`adapter.ts:8408-8423`).
- A change during a turn is accepted and answered with its effective value.
- A route may add options of its own, such as a service tier or fast mode, when a live check showed the provider accepts them. Ciel shows any select option an agent advertises (`packages/provider-acp/src/server/sessionConfig.ts:60-110`).

## ACP: sessions

- A session id is a UUID. It stays the same across release and `session/resume`.
- `session/resume` restores the thread without sending any history to the client.
- **Activation fails for one reason only: `session_missing`**, when cielR has no readable thread for that id. Ciel answers any failed resume by starting a fresh session and handing the history over as text (`apps/server/src/orchestration-v2/ProviderTurnStartService.ts:1794-1830`), and that is the right recovery for a missing thread and the wrong one for everything else. So `session/resume` and `session/fork` do no work that can fail for another reason: they do not take the session lock, do not check the sign-in, and do not wait for Claude Code. Those happen at the first `session/prompt`, whose failure keeps the thread.
- **Turn ids.** Every `session/update` notification of a turn carries `_meta: {"cielr": {"turnId": "<id>"}}` on the notification's params, next to `sessionId` and `update`. A turn keeps one id from its first update to its last, across steering prompts. The id names a point in the thread that a fork can start from.
- `session/fork` follows Ciel's real flow: Ciel starts a **new** cielR process for the fork, calls `session/new` there, may set options, and then calls `session/fork` with the source's id (`ProviderTurnStartService.ts:1029-1046, 1484`, `adapter.ts:8655, 11238`). The source may be open in another cielR process at that moment. So:
  - A fork reads the source's stored thread and does not need the source to be closed or idle.
  - Without `_meta`, the fork holds the source's history up to its last finished turn. With `_meta: {"cielr": {"turnId": "<id>"}}` on the request, it holds the history up to the end of that turn.
  - The unprompted session from `session/new` is dropped.
  - The fork's `cwd` comes from the `session/fork` request and may differ from the source's.
  - The fork inherits no running command of the source.
  - If the fork fails, the source is unchanged.
  - A fork of a fork works, also from a turn the first fork inherited.
- **On the Claude route a fork can start from any turn since the thread's last compaction.** Claude Code forgets message ids from before a compaction. A fork from an older turn fails with `session_missing`, and Ciel then falls back to its own handoff (`ProviderTurnStartService.ts:1498-1512`). The other routes can fork from any turn.
- **Rollback is a fork.** To roll a thread back to a turn, Ciel forks from that turn and carries on in the fork. See `CIEL-PLAN.md` phase F.
- Every activation (`new`, `resume`, `fork`) carries `mcpServers`. cielR uses the newest URL and headers each time, sends those headers unchanged, and never stores them.
- `session/close` stops the thread's model process and its background commands, and releases the session.

**Ciel's instructions, once.** Ciel puts its own instruction blocks at the front of a thread's first prompt, after a compaction, and after a change of interaction mode. It records them as delivered only when the prompt ends without `cancelled` or an error, and it forgets them when a session is released, so it sends them again after every release, cancel and failed prompt (`adapter.ts:9356-9408, 9524-9531`, `orchestrationInstructions.ts:83-105`). cielR removes the repeats before a prompt reaches the model:

- In each text content block of a prompt, the leading `<name>...</name>` blocks, except the last tagged block of that content block, are candidates.
- A candidate is dropped when it exactly equals the latest block of the same name that the thread holds since its last compaction. A block the thread holds under that name with other text, or none at all, keeps the candidate. So a switch from Ciel's plan mode back to default mode keeps the default-mode block, although the thread held it earlier.
- A block counts as held once a user message containing it was written to the thread's log. That includes the message of a cancelled or failed prompt.
- The last tagged block of a content block is never dropped. That is Ciel's `<user_request>`, or the last block of Ciel's runtime instructions (`runtimeInstructions.ts:38-50`), so a request the user repeats word for word reaches the model.
- cielR knows no tag names. It reads a block's name only to compare the block with earlier blocks of that name.

## ACP: a turn

`session/prompt` content may hold text, images and resource links. A resource link reaches the model as its URI in text. A steering prompt may hold images too.

| Update | When |
|---|---|
| `agent_message_chunk`, `agent_thought_chunk` | As text and thinking stream. |
| `tool_call` | When a tool call starts: `toolCallId` (stable for the call's life), `title`, `kind`, `status`, `locations`, `rawInput`. |
| `tool_call_update` | Status changes, `content` and `rawOutput`. |
| `usage_update` | When each model request's stream ends, before any tool of that response runs. It is also the last update of every reply, a cancelled one included, so a reply whose last step was not a model request ends with one more. `used` is the tokens now in the context window, `size` the model's window, or 0 when cielR does not know it. No cost. |
| `config_option_update` | See above. |
| `compaction_update` | `{"sessionUpdate": "compaction_update", "compactionId": "<id>", "status": "in_progress"}`, then the same id with `completed`, `failed` or `cancelled`. `summary` is an optional list of content blocks and `error` an optional text. Sent for every compaction, automatic ones too. Ciel resends its own instructions only after it sees `completed` (`adapter.ts:2452-2477, 7386-7391`). |
| `plan`, `plan_update` | The todo list and a proposed plan, see "Plans and todos". |
| `available_commands_update` | Once per activation: the thread's skills and commands. |

The answer to `session/prompt` carries the stop reason and `usage`, summed over model requests: `totalTokens`, `inputTokens` (cached reads included), `cachedReadTokens`, `outputTokens` (thought tokens included) and `thoughtTokens`. Each answer counts only the requests since the previous answer of the same turn, because Ciel adds up the answers of a steered turn (`addAcpUsage`, `adapter.ts:359-379`).

Tool kinds and locations:

| Tool | `kind` | `locations` |
|---|---|---|
| `read`, `grep`, `find`, `ls`, `bash_output` | `read` or `search` | the absolute path |
| `write`, `edit` | `edit` | the absolute path |
| `bash`, `bash_stop` | `execute` | none |
| `ask_user`, `todo_write`, `propose_plan` | `think` | none |
| Web search and fetch | `fetch` | none |
| MCP tools | `other` | none |

Ciel's approval policy treats only `edit`, `delete` and `move` as file changes (`packages/provider-acp/src/server/clientPolicy.ts:187`), which is why `write` reports `edit`.

`rawInput` is the model's input in the tool shapes of `PLAN.md` phase 1. For `edit` that is `{"path", "edits": [{"oldText", "newText"}]}`.

Stop reasons: `end_turn`, `cancelled`, `max_tokens`, `refusal`.

**Steering.** A second `session/prompt` during a turn is a steering message. cielR answers the running prompt with `end_turn` at once and carries the turn on under the new prompt, leaving running tools alone. The new prompt is answered when the turn ends. Every prompt is answered exactly once. This is what Ciel's `steersWithPrompt` expects (`adapter.ts:620-626`).

**Compaction on request.** A prompt whose trimmed text is `/compact`, or `/compact` followed by whitespace and instructions, with no attachments, asks for a compaction. Ciel reads the same pattern (`adapter.ts:1018-1021`). Ciel's own compact action sends bare `/compact` (`adapter.ts:10586-10592`). The form with instructions is for any client.

**Other text that starts with `/` or `$`.** `/<name>` or `$<name>` where a skill or a user command has that name runs it. Anything else reaches the model as plain text. Ciel sends its own instructions with no prompt that starts with `/` (`packages/provider-core/src/server/orchestrationInstructions.ts:83`).

**Cancel.** On `session/cancel` cielR interrupts the model request, stops the tools the turn is running, treats every waiting permission request and question as cancelled, and answers the prompt with `cancelled`. Background commands keep running. cielR then accepts a new prompt.

- A permission request answered `cancelled` ends the turn the same way. Ciel answers a waiting permission request `cancelled` first and sends `session/cancel` after it (`adapter.ts:10972, 11001`). Another ACP client may send them the other way round.
- An answer to a request cielR already treated as cancelled is ignored. A `session/cancel` that arrives while no turn runs does nothing.
- A form answered `cancel` does not end the turn. Ciel sends `cancel` for a form the user dismissed (`adapter.ts:7866-7870, 11082`).

## ACP: modes and permissions

cielR has no sandbox. A tool runs with the rights of the user who started cielR.

| cielR mode | Behavior |
|---|---|
| `full` | Every tool runs. cielR asks nothing. |
| `ask` | cielR sends `session/request_permission` before every `bash`, `bash_stop`, `write` and `edit` call and before every call to a user MCP server, with the tool call's `kind` and `locations` and the options `allow_once`, `allow_always` and `reject_once`. The read-only tools, web search, and Ciel's own MCP tools never ask. A rejected call reaches the model as a failed tool result. |
| `auto` | A reviewer decides, see below. cielR sends `session/request_permission` only for a call the reviewer did not approve. |
| `plan` | `write`, `edit`, `bash` with `background`, `bash_stop` and user MCP tools are refused without asking. `bash` asks, as in `ask`. The model gets the `propose_plan` tool. |

`allow_always` lasts for the session: for `write` and `edit` it covers every later file change, and for `bash` the same command text.

**Auto.** Ciel's Auto mode "uses the provider's automatic review to approve routine actions and ask about others" (`docs/user/permission-modes.md`). On cielR:

- These run without review: the read-only tools, `todo_write`, `ask_user`, Ciel's own MCP tools, and a `write` or `edit` of a file inside the workspace whose path has no hidden folder or dotfile in it.
- Everything else is reviewed before it runs: `bash`, `bash_stop`, file changes outside the workspace or to hidden paths, web fetches, and user MCP tools.
- An approved call runs at once. A call the reviewer did not approve goes to the user as a `session/request_permission` whose `toolCall.title` is the call's title followed by ` (not approved by the reviewer: <reason>)`. If the user rejects it, the model gets a failed result with that reason.
- A reviewer that fails, times out after 30 s or answers something cielR cannot read counts as "not approved".
- On the Claude route the reviewer is Claude Code's own auto mode. On the other routes it is a model request cielR makes, see `reference/native-routes.md`.

What Ciel does with a request is Ciel's policy (`packages/provider-acp/src/server/clientPolicy.ts:105-194`). The flavor in `CIEL-PLAN.md` maps Ciel's runtime modes to cielR's modes, and in Auto it shows every request cielR sends to the user, because such a request is one the reviewer refused.

## ACP: questions

The model's `ask_user` tool takes 1 to 4 questions, each with a short header, 2 to 4 options, a flag for several answers, and a flag for free text. cielR sends one `elicitation/create` with `mode: "form"`, the tool call's `toolCallId`, and one field per question in `requestedSchema`, named `q1` to `q4` in question order, in the shapes Ciel parses (`packages/provider-acp/src/server/elicitationForm.ts:81-245`). A field's `title` is the header and its `description` is the question, which is how Ciel shows them (`elicitationForm.ts:229-230`).

| Question | Field |
|---|---|
| One answer | `{"type": "string", "title": "<header>", "description": "<question>", "oneOf": [{"const": "<value>", "title": "<label>"}]}` |
| Several answers | `{"type": "array", "title": "<header>", "description": "<question>", "items": {"anyOf": [{"const": "<value>", "title": "<label>"}]}}`, with no `type` inside `items` |
| Free text | `{"type": "string", "title": "<header>", "description": "<question>"}` |

- When any question allows free text, cielR puts `"_meta": {"cognition.ai/allowOther": true}` on the `elicitation/create` params. Ciel reads it there and then allows the user's own text on every single-choice field of that form (`adapter.ts:7855-7857`, `elicitationForm.ts:235`).
- Every field is listed in `required`. Ciel then asks for an answer to each choice and free-text question, and still lets a several-answers field be answered with none (`elicitationForm.ts:240-243`). If a required field has no valid answer, Ciel answers the whole form `cancel` (`elicitationForm.ts:265`, `adapter.ts:7866-7870`).

The answers become the tool's result. A declined or cancelled form reaches the model as "the user did not answer".

## ACP: plans and todos

- **Todo list.** The model's `todo_write` tool replaces the thread's list. cielR sends a `plan` update with `entries: [{"content", "priority", "status"}]`, where status is `pending`, `in_progress` or `completed`. `priority` is always `"medium"`, because the schema requires it and the tool has none.
- **Proposed plan.** In mode `plan`, the model ends its work by calling `propose_plan` with markdown. cielR sends a `plan_update` whose `plan` is `{"type": "markdown", "planId": "<id>", "content": "<markdown>"}` (`PlanUpdateContent` in the schema file), and then ends the turn itself with `end_turn`. It sends no further model request in that turn. Ciel reads this update although it does not advertise the `plan` capability (`packages/provider-acp/src/server/runtimeModel.ts:1494-1525`).

## ACP: background commands

- A `bash` call with `background: true` gives the model its result at once (the task id). Its ACP tool call stays `in_progress` while the command runs, with `rawOutput: {"type": "background_started", "taskId": "<id>"}`.
- The command does not hold the prompt open. The prompt is answered when the model's turn ends.
- When the command ends, for any reason, cielR sends a final `tool_call_update` on the same `toolCallId` with `rawOutput: {"type": "background_exited", "taskId": "<id>", "exitCode": <n or null>, "reason": "exited" | "stopped" | "timed_out"}` and the last 2 KB of output as `content`. Its status is `completed` for `exited` with code 0 and for `stopped` (by `bash_stop` or `session/close`), and `failed` for `exited` with any other code and for `timed_out`. The update carries the turn id of the turn running when it is sent, which in a wake is the wake turn.
- **Waking the agent.** If a command ends by itself while no turn is running, cielR starts a turn itself, with the exit notice as its input. It sends that turn's updates with no prompt open and ends them with `usage_update`. This is how an ACP agent continues in Ciel: a continuation run takes in the agent's own output and sends no prompt (`adapter.ts:9834-9860`, `apps/server/src/orchestration-v2/ProviderContinuationRequests.ts:26`). A `session/prompt` that arrives during such a turn joins it as a steering message and is answered when the turn ends.
- Several commands that end close together start 1 turn. A command the model stopped with `bash_stop` wakes nobody.
- If a command ends while a turn is running, the notice reaches the model with the turn's next tool result. If the turn ends first, the wake rule applies.
- The exit is written to the thread's log before the notice is sent. After a crash, a notice that may not have reached the model is sent again, marked as possibly repeated.
- A cancel leaves background commands running. `bash_stop`, `session/close` and the end of the process stop them.
- A wake can follow a cancel, so Ciel's cielR flavor must accept a wake turn's updates after a cancel. Ciel's runtime drops assistant text and thinking after a cancel it drained, until the next prompt (`AcpSessionRuntime.ts:1872-1878, 2594-2596, 2658, 2881`). See "Answers to Ciel".

## ACP: errors

A failed request carries JSON-RPC error code `-32000` and the data `{"class": "<class>", "message": "<one sentence>", "retryable": <bool>, "resetAt": "<ISO 8601 time, optional>"}`. The one exception is a value an option does not offer, which is `-32602`.

| Class | Meaning | Comes from |
|---|---|---|
| `session_missing` | cielR has no readable thread for the id, or the turn to fork from is gone. | `session/resume`, `session/fork` |
| `session_busy` | Another cielR process holds the thread. cielR waited 3 s first. | `session/prompt` |
| `usage_limit` | The plan's limit is reached. `resetAt` only when the provider gave one. | `session/prompt` |
| `auth` | The route is signed out, the sign-in was revoked, or the account this thread was made under is no longer signed in. The message names the `cielr login` command. | `session/prompt` |
| `rate_limit`, `overloaded` | The provider refused after cielR's own retries. | `session/prompt` |
| `context_overflow` | The request does not fit even after compaction. | `session/prompt` |
| `claude_unavailable` | Claude Code is missing, too old, or exited and could not be restarted. | `session/prompt` |
| `internal` | Anything else. | any |

A failed prompt keeps the thread. The next prompt is a normal turn.

## Tools

cielR offers the model its own tools, web search, the tools of Ciel's MCP server, and the tools of the user's own MCP servers.

**Ciel's tools.** cielR connects to Ciel's HTTP MCP server as a client. How the tool list stays small differs by route, because each route has its own way to load a tool late without rewriting the cached start of the thread:

| Route | Ciel's flavor | cielR |
|---|---|---|
| `claude` | `deferMcpTools` off: Ciel lists all its tools | cielR passes them all to Claude Code marked as deferred. Claude Code's own tool search names them to the model in a message and loads a tool's schema when the model asks. The model's request starts with cielR's own tools only. |
| `chatgpt`, `openai` | `deferMcpTools` on: Ciel lists 4 tools and adds more after a `tool_search` call | cielR lists tools again after each of its own `tool_search` calls and adds a found tool to the thread as an `additional_tools` item at that point. |
| `anthropic` | `deferMcpTools` off | cielR sends the full list with the Messages API's deferred loading and its tool search tool. |

- cielR remembers which tools it offered a thread and keeps offering them after a resume. Ciel forgets its per-session list when it restarts, and it never refuses a call to an unlisted tool (`apps/server/src/mcp/McpHttpServer.ts:1318-1320`).
- cielR holds no open stream to Ciel between calls, and lists tools after the first prompt arrived, never before answering an activation.
- If the connection fails, cielR writes a warning on stderr and runs the turn without those tools.
- A tool call whose connection drops after the call was sent is reported to the model as "outcome unknown" and is never sent again.

**The user's MCP servers.** cielR reads `~/.cielr/mcp.json` and `<cwd>/.cielr/mcp.json`, in the format of Claude Code's `.mcp.json`, with HTTP and stdio servers. Their tools are deferred the same way as Ciel's. A stdio server is started at the first call to one of its tools and stopped with the session.

**Web search.** On the Claude route, Claude Code's own `WebSearch` and `WebFetch` tools. On the ChatGPT and OpenAI routes, the provider's `web_search` tool, when a live check showed the route accepts it. cielR shows their calls as tool cards.

## Extension: prewarm

`_cielr/prewarm` is a notification with `{"sessionId"}`. It tells cielR a prompt is likely soon, for example because the user started typing. On the Claude route cielR starts Claude Code if it is not running. On the other routes cielR opens its provider connection. Nothing sends it today, because Ciel has no client yet, and nothing breaks without it.

## Wire fixtures

`reference/wire/<case>.ndjson` holds one exchange per case, one JSON object per line: `{"from": "client" | "agent", "message": {...}}` in the order the lines travel.

- Request ids are concrete numbers. Ciel's start at 2^30 in each process (`packages/effect-acp/src/protocol.ts:298`), cielR's at 0. Every request is answered exactly once.
- A second `initialize` in a file starts a new cielR process with the same `CIELR_HOME`. Both id counters start again.
- `"<any>"` as a whole value matches any value that nothing refers to again.
- A named placeholder `"<kind:label>"` as a whole value, such as `"<session:src>"`, `"<turn:1>"`, `"<tool:build>"`, `"<task:build>"` or `"<compaction:auto>"`, binds to the value at its first occurrence in the file. Every later occurrence must equal the bound value, and 2 different labels of the same kind must have different values. Every session id, turn id, `toolCallId`, task id and compaction id that occurs more than once in a file is a named placeholder.
- Inside a longer string, `<any>` matches any run of characters, and the whole string must match, anchored at both ends: `"<any>/README.md"` matches a path that ends in `/README.md`.

| Cases | cielR's lines written by hand | cielR's lines recorded from the binary |
|---|---|---|
| `initialize`, `new-and-prompt`, `permission-granted`, `permission-rejected`, `permission-always`, `auto-approved`, `auto-escalated`, `steer`, `cancel`, `set-config-option`, `close-and-resume`, `resume-missing`, `fork`, `fork-from-turn`, `prompt-error`, `question`, `todo`, `plan-mode`, `compaction`, `repeated-instructions` | phase 0 | phase 2 |
| `background`, `background-wake` | phase 0 | phase 6 |

Both agents test against these files. When the contract changes, the fixture changes in the same commit. Once a cielR release has shipped, `reference/wire/VERSION` also goes up by 1 with each such change.

## Answers to Ciel

The harness agent answers each entry of `reference/ciel-requests.md` here, with the date.

**2026-12-01: wake turns after a cancel.** Not a request from Ciel, but Ciel needs to act on it. cielR can start a wake turn after a cancel, when a background command ends while no turn runs. Ciel's runtime drops `agent_message_chunk` and `agent_thought_chunk` after a cancel it drained until the next prompt (`AcpSessionRuntime.ts:1872-1878, 2594-2596, 2658, 2881`), so it would drop the wake turn's text. Ciel's cielR flavor must accept a wake turn's updates after a cancel. cielR keeps its behavior.
